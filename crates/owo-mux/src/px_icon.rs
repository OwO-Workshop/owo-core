//! Variant `#16` pixel-art icon atlas, biome icons, biome status pips, and buddy hats/accessories
//! (`OwO-Workshop/owo-core-v2#72`, ported verbatim from `prototype-16.html`).
//!
//! Every icon is rasterized on a crisp logical pixel grid into a cached `Arc<Vec<u8>>` RGBA8 buffer
//! so repeated draws incur zero per-frame allocations.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use crate::render_target::{ColorRgba, Rect, RenderScene, SceneSprite};

const CUTOUT_DARK: ColorRgba = ColorRgba::rgb(0x0b, 0x0d, 0x12);
const DEFAULT_FG: ColorRgba = ColorRgba::rgb(0xf6, 0xee, 0xdc);
const MAX_TINT_CACHE_ENTRIES: usize = 512;

/// Complete Variant `#16` crisp pixel-art icon set (`UI` + all `10` multi-color biome icons).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PxIcon {
    Brand,
    Cmd,
    Close,
    Search,
    Folder,
    FolderOpen,
    Ticket,
    Mic,
    Files,
    Terminal,
    Buddy,
    Hardware,
    Gear,
    Macros,
    Pixel,
    Engine,
    Print,
    Maker,
    ChevronLeft,
    ChevronRight,
    ChevronDown,
    ChevronUp,
    ArrowUpDown,
    ArrowLeft,
    ArrowUp,
    ArrowDown,
    Plus,
    Alert,
    Check,
    StatusOk,
    StatusWarn,
    StatusIdle,
    StatusErr,
    Plug,
    Replay,
    Pause,
    Play,
    KeycapCharm,
    Enter,
    Helper,
    Panel,
    Insert,
    BiomeAncientTemple,
    BiomeSpace,
    BiomeChristmas,
    BiomeCozyStudio,
    BiomeDeepOcean,
    BiomeSakuraShrine,
    BiomeCyberArcade,
    BiomeEnchantedForest,
    BiomeFourthOfJuly,
    BiomeHalloween,
}

impl PxIcon {
    /// Every defined [`PxIcon`] variant in deterministic order.
    pub const ALL: &'static [Self] = &[
        Self::Brand,
        Self::Cmd,
        Self::Close,
        Self::Search,
        Self::Folder,
        Self::FolderOpen,
        Self::Ticket,
        Self::Mic,
        Self::Files,
        Self::Terminal,
        Self::Buddy,
        Self::Hardware,
        Self::Gear,
        Self::Macros,
        Self::Pixel,
        Self::Engine,
        Self::Print,
        Self::Maker,
        Self::ChevronLeft,
        Self::ChevronRight,
        Self::ChevronDown,
        Self::ChevronUp,
        Self::ArrowUpDown,
        Self::ArrowLeft,
        Self::ArrowUp,
        Self::ArrowDown,
        Self::Plus,
        Self::Alert,
        Self::Check,
        Self::StatusOk,
        Self::StatusWarn,
        Self::StatusIdle,
        Self::StatusErr,
        Self::Plug,
        Self::Replay,
        Self::Pause,
        Self::Play,
        Self::KeycapCharm,
        Self::Enter,
        Self::Helper,
        Self::Panel,
        Self::Insert,
        Self::BiomeAncientTemple,
        Self::BiomeSpace,
        Self::BiomeChristmas,
        Self::BiomeCozyStudio,
        Self::BiomeDeepOcean,
        Self::BiomeSakuraShrine,
        Self::BiomeCyberArcade,
        Self::BiomeEnchantedForest,
        Self::BiomeFourthOfJuly,
        Self::BiomeHalloween,
    ];

    /// Maps an optional canonical session preset icon slug to its crisp [`PxIcon`].
    /// Falls back to [`PxIcon::Terminal`] when `None` or unrecognized.
    #[must_use]
    pub fn from_preset_icon_slug(slug: Option<&str>) -> Self {
        match slug {
            Some("helper") => Self::Helper,
            Some("buddy") => Self::Buddy,
            Some("folder") => Self::Folder,
            Some("files") => Self::Files,
            Some("ticket") => Self::Ticket,
            Some("gear") => Self::Gear,
            Some("hardware") => Self::Hardware,
            Some("macros") => Self::Macros,
            Some("plug") => Self::Plug,
            _ => Self::Terminal,
        }
    }

    /// Maps a canonical Fun biome slug to its multi-color `12x12` pixel-art biome icon.
    #[must_use]
    pub fn for_biome(biome_id: &str) -> Self {
        match biome_id {
            "space" => Self::BiomeSpace,
            "christmas" => Self::BiomeChristmas,
            "cozy-studio" => Self::BiomeCozyStudio,
            "deep-ocean" => Self::BiomeDeepOcean,
            "sakura-shrine" => Self::BiomeSakuraShrine,
            "cyber-arcade" => Self::BiomeCyberArcade,
            "enchanted-forest" => Self::BiomeEnchantedForest,
            "fourth-of-july" => Self::BiomeFourthOfJuly,
            "halloween" => Self::BiomeHalloween,
            _ => Self::BiomeAncientTemple,
        }
    }

    #[must_use]
    pub const fn is_multicolor(self) -> bool {
        matches!(
            self,
            Self::BiomeAncientTemple
                | Self::BiomeSpace
                | Self::BiomeChristmas
                | Self::BiomeCozyStudio
                | Self::BiomeDeepOcean
                | Self::BiomeSakuraShrine
                | Self::BiomeCyberArcade
                | Self::BiomeEnchantedForest
                | Self::BiomeFourthOfJuly
                | Self::BiomeHalloween
        )
    }

    #[must_use]
    pub const fn grid_size(self) -> (u32, u32) {
        match self {
            Self::ChevronLeft
            | Self::ChevronRight
            | Self::ChevronDown
            | Self::ChevronUp
            | Self::ArrowUp
            | Self::ArrowDown
            | Self::StatusOk
            | Self::StatusWarn
            | Self::StatusIdle
            | Self::StatusErr => (8, 8),
            Self::Plus | Self::Close | Self::Alert | Self::Check => (10, 10),
            Self::ArrowUpDown => (11, 11),
            _ => (12, 12),
        }
    }
}

/// Equippable pixel-art Buddy Hat overlays (`htmlBuddyHat` + extended wardrobe).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BuddyHat {
    #[default]
    None,
    Auto,
    Crown,
    Wizard,
    Santa,
    Scuba,
    Witch,
    Cap,
    Headphones,
    Tophat,
    Propeller,
    Halo,
    Beanie,
}

impl BuddyHat {
    pub const ALL: &'static [Self] = &[
        Self::None,
        Self::Auto,
        Self::Crown,
        Self::Wizard,
        Self::Santa,
        Self::Scuba,
        Self::Witch,
        Self::Cap,
        Self::Headphones,
        Self::Tophat,
        Self::Propeller,
        Self::Halo,
        Self::Beanie,
    ];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Auto => "auto",
            Self::Crown => "crown",
            Self::Wizard => "wizard",
            Self::Santa => "santa",
            Self::Scuba => "scuba",
            Self::Witch => "witch",
            Self::Cap => "cap",
            Self::Headphones => "headphones",
            Self::Tophat => "tophat",
            Self::Propeller => "propeller",
            Self::Halo => "halo",
            Self::Beanie => "beanie",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Auto => "Biome Auto",
            Self::Crown => "Crown",
            Self::Wizard => "Wizard",
            Self::Santa => "Santa",
            Self::Scuba => "Scuba",
            Self::Witch => "Witch",
            Self::Cap => "Cap",
            Self::Headphones => "Headphones",
            Self::Tophat => "Top Hat",
            Self::Propeller => "Propeller",
            Self::Halo => "Halo",
            Self::Beanie => "Beanie",
        }
    }

    #[must_use]
    pub fn from_id(id: &str) -> Self {
        match id {
            "auto" => Self::Auto,
            "crown" => Self::Crown,
            "wizard" => Self::Wizard,
            "santa" | "christmas" => Self::Santa,
            "scuba" | "deep-ocean" => Self::Scuba,
            "witch" | "halloween" => Self::Witch,
            "cap" => Self::Cap,
            "headphones" => Self::Headphones,
            "tophat" => Self::Tophat,
            "propeller" => Self::Propeller,
            "halo" => Self::Halo,
            "beanie" => Self::Beanie,
            _ => Self::None,
        }
    }
}

/// Equippable pixel-art Buddy Accessory overlays (`htmlBuddyAccItem` + extended wardrobe).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BuddyAccessory {
    #[default]
    None,
    Coffee,
    Laptop,
    Sword,
    Sparkles,
    Heart,
    Shades,
    Scarf,
    Bowtie,
    Halo,
    Cape,
    Headphones,
}

impl BuddyAccessory {
    pub const ALL: &'static [Self] = &[
        Self::None,
        Self::Coffee,
        Self::Laptop,
        Self::Sword,
        Self::Sparkles,
        Self::Heart,
        Self::Shades,
        Self::Scarf,
        Self::Bowtie,
        Self::Halo,
        Self::Cape,
        Self::Headphones,
    ];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Coffee => "coffee",
            Self::Laptop => "laptop",
            Self::Sword => "sword",
            Self::Sparkles => "sparkles",
            Self::Heart => "heart",
            Self::Shades => "shades",
            Self::Scarf => "scarf",
            Self::Bowtie => "bowtie",
            Self::Halo => "halo",
            Self::Cape => "cape",
            Self::Headphones => "headphones",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Coffee => "Coffee",
            Self::Laptop => "Laptop",
            Self::Sword => "Sword",
            Self::Sparkles => "Sparkles",
            Self::Heart => "Heart",
            Self::Shades => "Shades",
            Self::Scarf => "Scarf",
            Self::Bowtie => "Bowtie",
            Self::Halo => "Halo",
            Self::Cape => "Cape",
            Self::Headphones => "Phones",
        }
    }

    #[must_use]
    pub fn from_id(id: &str) -> Self {
        match id {
            "coffee" => Self::Coffee,
            "laptop" => Self::Laptop,
            "sword" => Self::Sword,
            "sparkles" => Self::Sparkles,
            "heart" => Self::Heart,
            "shades" => Self::Shades,
            "scarf" => Self::Scarf,
            "bowtie" => Self::Bowtie,
            "halo" => Self::Halo,
            "cape" => Self::Cape,
            "headphones" => Self::Headphones,
            _ => Self::None,
        }
    }
}

/// Session/ticket semantic status lamp state (Figma 01 `5:189-243`, `prototype-16.html`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatusPipKind {
    Ok,
    Thinking,
    Happy,
    Warn,
    Idle,
    Sleeping,
    Err,
}

impl StatusPipKind {
    /// Canonical 6-state semantic lamp set (`Ok`, `Thinking`, `Happy`, `Warn`, `Sleeping`, `Err`).
    pub const SEMANTIC_SIX: [Self; 6] = [
        Self::Ok,
        Self::Thinking,
        Self::Happy,
        Self::Warn,
        Self::Sleeping,
        Self::Err,
    ];
}

/// Tiny crisp pixel canvas builder shared by `px_icon` and `biome_art`.
pub(crate) struct PixelCanvas {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
}

impl PixelCanvas {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            rgba: vec![0u8; (width as usize) * (height as usize) * 4],
        }
    }

    pub(crate) fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: ColorRgba) {
        if w <= 0 || h <= 0 || color.a == 0 {
            return;
        }
        let x0 = x.max(0).min(self.width as i32);
        let y0 = y.max(0).min(self.height as i32);
        let x1 = (x + w).max(0).min(self.width as i32);
        let y1 = (y + h).max(0).min(self.height as i32);
        let stride = (self.width as usize) * 4;
        for py in y0..y1 {
            let row = (py as usize) * stride;
            for px in x0..x1 {
                let idx = row + (px as usize) * 4;
                if color.a == 255 || self.rgba[idx + 3] == 0 {
                    self.rgba[idx] = color.r;
                    self.rgba[idx + 1] = color.g;
                    self.rgba[idx + 2] = color.b;
                    self.rgba[idx + 3] = color.a;
                } else {
                    let sa = u16::from(color.a);
                    let inv = 255 - sa;
                    self.rgba[idx] =
                        ((u16::from(color.r) * sa + u16::from(self.rgba[idx]) * inv + 127) / 255)
                            as u8;
                    self.rgba[idx + 1] =
                        ((u16::from(color.g) * sa + u16::from(self.rgba[idx + 1]) * inv + 127)
                            / 255) as u8;
                    self.rgba[idx + 2] =
                        ((u16::from(color.b) * sa + u16::from(self.rgba[idx + 2]) * inv + 127)
                            / 255) as u8;
                    self.rgba[idx + 3] =
                        (sa + (u16::from(self.rgba[idx + 3]) * inv + 127) / 255).min(255) as u8;
                }
            }
        }
    }

    pub(crate) fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: ColorRgba) {
        self.rect(x, y, w, 1, color);
        if h > 1 {
            self.rect(x, y + h - 1, w, 1, color);
        }
        if h > 2 {
            self.rect(x, y + 1, 1, h - 2, color);
            if w > 1 {
                self.rect(x + w - 1, y + 1, 1, h - 2, color);
            }
        }
    }

    pub(crate) fn into_arc(self) -> Arc<Vec<u8>> {
        Arc::new(self.rgba)
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> ColorRgba {
    ColorRgba::rgb(r, g, b)
}

const fn rgba(r: u8, g: u8, b: u8, a: u8) -> ColorRgba {
    ColorRgba::rgba(r, g, b, a)
}

fn with_alpha(c: ColorRgba, alpha: u8) -> ColorRgba {
    let a = ((u16::from(c.a) * u16::from(alpha) + 127) / 255) as u8;
    ColorRgba::rgba(c.r, c.g, c.b, a)
}

type IconCacheKey = (PxIcon, Option<[u8; 4]>);

fn icon_cache() -> &'static RwLock<HashMap<IconCacheKey, Arc<Vec<u8>>>> {
    static CACHE: OnceLock<RwLock<HashMap<IconCacheKey, Arc<Vec<u8>>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Returns `(tex_w, tex_h, rgba_pixels)` for `icon` with optional monochrome `tint`, cached globally.
#[must_use]
pub fn px_icon_rgba(icon: PxIcon, tint: Option<ColorRgba>) -> (u32, u32, Arc<Vec<u8>>) {
    let (w, h) = icon.grid_size();
    let effective_tint = if icon.is_multicolor() {
        None
    } else {
        Some(tint.unwrap_or(DEFAULT_FG))
    };
    let key: IconCacheKey = (icon, effective_tint.map(|c| [c.r, c.g, c.b, c.a]));

    if let Ok(guard) = icon_cache().read() {
        if let Some(hit) = guard.get(&key) {
            return (w, h, Arc::clone(hit));
        }
    }

    let rendered = rasterize_px_icon(icon, effective_tint.unwrap_or(DEFAULT_FG));
    if let Ok(mut guard) = icon_cache().write() {
        if guard.len() >= MAX_TINT_CACHE_ENTRIES {
            guard.clear();
        }
        guard.insert(key, Arc::clone(&rendered));
    }
    (w, h, rendered)
}

/// Builds a crisp nearest-neighbor [`SceneSprite`] for `icon` at `(x, y, size, size)`.
#[must_use]
pub fn px_icon_sprite(
    id: &str,
    icon: PxIcon,
    x: f64,
    y: f64,
    size: f64,
    tint: Option<ColorRgba>,
    z_layer: u8,
) -> SceneSprite {
    let (tex_w, tex_h, rgba_pixels) = px_icon_rgba(icon, tint);
    SceneSprite::new(id, Rect::new(x, y, size, size), tex_w, tex_h, rgba_pixels)
        .with_z_layer(z_layer)
}

/// Pushes a crisp [`PxIcon`] directly onto `scene` inside `rect`.
pub fn push_px_icon(
    scene: &mut RenderScene,
    id: &str,
    icon: PxIcon,
    rect: Rect,
    tint: Option<ColorRgba>,
    z_layer: u8,
) {
    let (tex_w, tex_h, rgba_pixels) = px_icon_rgba(icon, tint);
    scene.push_sprite(SceneSprite::new(id, rect, tex_w, tex_h, rgba_pixels).with_z_layer(z_layer));
}

fn rasterize_px_icon(icon: PxIcon, fg: ColorRgba) -> Arc<Vec<u8>> {
    let (w, h) = icon.grid_size();
    let mut c = PixelCanvas::new(w, h);
    let cut = CUTOUT_DARK;

    match icon {
        PxIcon::Brand => {
            c.rect(2, 2, 8, 8, fg);
            c.rect(3, 3, 6, 6, with_alpha(fg, 220));
            c.rect(4, 4, 2, 2, rgb(0xff, 0xff, 0xff));
        }
        PxIcon::Cmd => {
            c.rect(1, 1, 4, 1, fg);
            c.rect(1, 1, 1, 4, fg);
            c.rect(7, 1, 4, 1, fg);
            c.rect(10, 1, 1, 4, fg);
            c.rect(1, 10, 4, 1, fg);
            c.rect(1, 7, 1, 4, fg);
            c.rect(7, 10, 4, 1, fg);
            c.rect(10, 7, 1, 4, fg);
            c.rect(4, 1, 1, 10, fg);
            c.rect(7, 1, 1, 10, fg);
            c.rect(1, 4, 10, 1, fg);
            c.rect(1, 7, 10, 1, fg);
        }
        PxIcon::Enter => {
            c.rect(9, 2, 2, 6, fg);
            c.rect(4, 6, 7, 2, fg);
            c.rect(2, 6, 2, 2, fg);
            c.rect(3, 5, 2, 4, fg);
            c.rect(4, 4, 1, 6, fg);
        }
        PxIcon::Gear => {
            c.rect(5, 1, 2, 2, fg);
            c.rect(5, 9, 2, 2, fg);
            c.rect(1, 5, 2, 2, fg);
            c.rect(9, 5, 2, 2, fg);
            c.rect(2, 2, 2, 2, fg);
            c.rect(8, 2, 2, 2, fg);
            c.rect(2, 8, 2, 2, fg);
            c.rect(8, 8, 2, 2, fg);
            c.rect(3, 3, 6, 6, fg);
            c.rect(5, 5, 2, 2, cut);
        }
        PxIcon::ChevronLeft => {
            c.rect(5, 1, 1, 1, fg);
            c.rect(4, 2, 1, 1, fg);
            c.rect(3, 3, 1, 2, fg);
            c.rect(4, 5, 1, 1, fg);
            c.rect(5, 6, 1, 1, fg);
        }
        PxIcon::ChevronRight => {
            c.rect(2, 1, 1, 1, fg);
            c.rect(3, 2, 1, 1, fg);
            c.rect(4, 3, 1, 2, fg);
            c.rect(3, 5, 1, 1, fg);
            c.rect(2, 6, 1, 1, fg);
        }
        PxIcon::ChevronDown => {
            c.rect(1, 2, 1, 1, fg);
            c.rect(2, 3, 1, 1, fg);
            c.rect(3, 4, 2, 1, fg);
            c.rect(5, 3, 1, 1, fg);
            c.rect(6, 2, 1, 1, fg);
        }
        PxIcon::ChevronUp => {
            c.rect(1, 5, 1, 1, fg);
            c.rect(2, 4, 1, 1, fg);
            c.rect(3, 3, 2, 1, fg);
            c.rect(5, 4, 1, 1, fg);
            c.rect(6, 5, 1, 1, fg);
        }
        PxIcon::ArrowUpDown => {
            c.rect(5, 0, 1, 1, fg);
            c.rect(4, 1, 3, 1, fg);
            c.rect(5, 2, 1, 7, fg);
            c.rect(4, 9, 3, 1, fg);
            c.rect(5, 10, 1, 1, fg);
            c.rect(0, 5, 1, 1, fg);
            c.rect(1, 4, 1, 3, fg);
            c.rect(2, 5, 7, 1, fg);
            c.rect(9, 4, 1, 3, fg);
            c.rect(10, 5, 1, 1, fg);
        }
        PxIcon::ArrowLeft => {
            c.rect(2, 5, 8, 2, fg);
            c.rect(3, 4, 2, 4, fg);
            c.rect(4, 3, 1, 6, fg);
        }
        PxIcon::ArrowUp => {
            c.rect(3, 2, 2, 5, fg);
            c.rect(2, 3, 4, 1, fg);
            c.rect(1, 4, 6, 1, fg);
        }
        PxIcon::ArrowDown => {
            c.rect(3, 1, 2, 5, fg);
            c.rect(2, 4, 4, 1, fg);
            c.rect(1, 3, 6, 1, fg);
        }
        PxIcon::Plus => {
            c.rect(4, 1, 2, 8, fg);
            c.rect(1, 4, 8, 2, fg);
        }
        PxIcon::Close => {
            c.rect(1, 1, 2, 2, fg);
            c.rect(3, 3, 4, 4, fg);
            c.rect(7, 1, 2, 2, fg);
            c.rect(1, 7, 2, 2, fg);
            c.rect(7, 7, 2, 2, fg);
        }
        PxIcon::Alert => {
            c.rect(4, 1, 2, 5, fg);
            c.rect(4, 7, 2, 2, fg);
        }
        PxIcon::Check => {
            c.rect(1, 5, 2, 2, fg);
            c.rect(3, 7, 2, 2, fg);
            c.rect(5, 5, 2, 2, fg);
            c.rect(7, 3, 2, 2, fg);
            c.rect(8, 2, 1, 2, fg);
        }
        PxIcon::Terminal => {
            c.stroke_rect(1, 2, 10, 8, fg);
            c.rect(3, 4, 1, 1, fg);
            c.rect(4, 5, 1, 1, fg);
            c.rect(3, 6, 1, 1, fg);
            c.rect(6, 7, 3, 1, fg);
        }
        PxIcon::Helper => {
            c.rect(5, 1, 2, 1, fg);
            c.rect(2, 3, 8, 7, fg);
            c.rect(3, 5, 2, 2, cut);
            c.rect(7, 5, 2, 2, cut);
            c.rect(4, 8, 4, 1, cut);
            c.rect(1, 5, 1, 3, fg);
            c.rect(10, 5, 1, 3, fg);
        }
        PxIcon::Ticket => {
            c.rect(1, 2, 10, 8, fg);
            c.rect(1, 5, 1, 2, cut);
            c.rect(10, 5, 1, 2, cut);
            c.rect(4, 4, 4, 1, cut);
            c.rect(4, 7, 4, 1, cut);
        }
        PxIcon::Mic => {
            c.rect(4, 1, 4, 6, fg);
            c.rect(2, 5, 1, 3, fg);
            c.rect(9, 5, 1, 3, fg);
            c.rect(3, 8, 6, 1, fg);
            c.rect(5, 9, 2, 2, fg);
            c.rect(3, 11, 6, 1, fg);
        }
        PxIcon::Files => {
            c.rect(2, 1, 6, 10, fg);
            c.rect(8, 3, 2, 8, fg);
            c.rect(7, 2, 2, 2, fg);
            c.rect(4, 4, 4, 1, cut);
            c.rect(4, 6, 4, 1, cut);
            c.rect(4, 8, 3, 1, cut);
        }
        PxIcon::Folder => {
            c.rect(1, 2, 4, 2, fg);
            c.rect(1, 4, 10, 7, fg);
            c.rect(2, 5, 8, 1, with_alpha(cut, 115));
        }
        PxIcon::FolderOpen => {
            c.rect(1, 2, 4, 2, fg);
            c.rect(1, 4, 9, 2, with_alpha(fg, 180));
            c.rect(2, 6, 9, 5, fg);
            c.rect(1, 5, 1, 6, fg);
        }
        PxIcon::Panel => {
            c.rect(1, 2, 10, 8, fg);
            c.rect(2, 3, 5, 6, cut);
            c.rect(8, 3, 2, 6, fg);
        }
        PxIcon::Insert => {
            c.rect(1, 2, 2, 8, fg);
            c.rect(1, 2, 4, 2, fg);
            c.rect(1, 8, 4, 2, fg);
            c.rect(5, 5, 6, 2, fg);
            c.rect(6, 4, 2, 4, fg);
            c.rect(7, 3, 1, 6, fg);
        }
        PxIcon::Search => {
            c.rect(3, 1, 4, 1, fg);
            c.rect(2, 2, 1, 4, fg);
            c.rect(7, 2, 1, 4, fg);
            c.rect(3, 6, 4, 1, fg);
            c.rect(7, 7, 2, 2, fg);
            c.rect(9, 9, 2, 2, fg);
        }
        PxIcon::Buddy => {
            c.rect(5, 1, 2, 10, fg);
            c.rect(1, 5, 10, 2, fg);
            c.rect(3, 3, 6, 6, fg);
            c.rect(5, 5, 2, 2, cut);
        }
        PxIcon::Pixel => {
            c.rect(1, 1, 4, 4, fg);
            c.rect(7, 1, 4, 4, with_alpha(fg, 140));
            c.rect(1, 7, 4, 4, with_alpha(fg, 140));
            c.rect(7, 7, 4, 4, fg);
            c.rect(5, 5, 2, 2, fg);
        }
        PxIcon::Engine => {
            c.rect(1, 3, 10, 6, fg);
            c.rect(3, 4, 1, 4, cut);
            c.rect(2, 5, 3, 2, cut);
            c.rect(7, 4, 1, 1, cut);
            c.rect(9, 6, 1, 1, cut);
        }
        PxIcon::Hardware => {
            c.stroke_rect(1, 2, 10, 8, fg);
            c.rect(3, 4, 2, 2, fg);
            c.rect(7, 4, 2, 2, fg);
            c.rect(3, 7, 2, 2, fg);
            c.rect(7, 7, 2, 2, fg);
        }
        PxIcon::Print => {
            c.rect(1, 1, 10, 2, fg);
            c.rect(1, 1, 1, 10, fg);
            c.rect(10, 1, 1, 10, fg);
            c.rect(4, 3, 4, 2, fg);
            c.rect(5, 5, 2, 1, fg);
            c.rect(3, 8, 6, 3, fg);
        }
        PxIcon::Macros => {
            c.rect(1, 2, 3, 3, fg);
            c.rect(5, 2, 3, 3, fg);
            c.rect(9, 2, 2, 3, fg);
            c.rect(1, 7, 3, 3, fg);
            c.rect(5, 7, 6, 3, fg);
        }
        PxIcon::Maker => {
            c.rect(5, 1, 2, 1, fg);
            c.rect(3, 2, 6, 1, fg);
            c.rect(2, 3, 8, 1, fg);
            c.rect(2, 4, 1, 5, fg);
            c.rect(9, 4, 1, 5, fg);
            c.rect(5, 4, 2, 6, fg);
            c.rect(3, 9, 6, 1, fg);
        }
        PxIcon::StatusOk => {
            c.rect(1, 1, 6, 6, fg);
        }
        PxIcon::StatusWarn => {
            c.rect(3, 0, 2, 8, fg);
            c.rect(1, 2, 6, 4, fg);
        }
        PxIcon::StatusIdle => {
            c.stroke_rect(1, 1, 6, 6, fg);
        }
        PxIcon::StatusErr => {
            c.rect(1, 1, 2, 2, fg);
            c.rect(5, 1, 2, 2, fg);
            c.rect(3, 3, 2, 2, fg);
            c.rect(1, 5, 2, 2, fg);
            c.rect(5, 5, 2, 2, fg);
        }
        PxIcon::Plug => {
            c.rect(3, 1, 2, 3, fg);
            c.rect(7, 1, 2, 3, fg);
            c.rect(2, 4, 8, 4, fg);
            c.rect(4, 8, 4, 2, fg);
            c.rect(5, 10, 2, 2, fg);
        }
        PxIcon::Replay => {
            c.rect(3, 2, 6, 2, fg);
            c.rect(8, 4, 2, 4, fg);
            c.rect(3, 8, 6, 2, fg);
            c.rect(2, 5, 2, 3, fg);
            c.rect(2, 1, 2, 3, fg);
            c.rect(1, 2, 2, 2, fg);
        }
        PxIcon::Pause => {
            c.rect(2, 2, 3, 8, fg);
            c.rect(7, 2, 3, 8, fg);
        }
        PxIcon::Play => {
            c.rect(3, 2, 2, 8, fg);
            c.rect(5, 3, 2, 6, fg);
            c.rect(7, 4, 2, 4, fg);
            c.rect(9, 5, 1, 2, fg);
        }
        PxIcon::KeycapCharm => {
            c.rect(5, 0, 2, 3, fg);
            c.stroke_rect(2, 3, 8, 8, fg);
            c.rect(4, 5, 4, 4, fg);
        }
        // ---- 10 Multi-Color Biome Icons (prototype-16.html:5457-5533) ----
        PxIcon::BiomeAncientTemple => {
            c.rect(5, 1, 2, 2, rgb(0xff, 0xf3, 0xb0));
            c.rect(4, 3, 4, 3, rgb(0xff, 0x9f, 0x1c));
            c.rect(4, 6, 4, 2, rgb(0x71, 0x71, 0x7a));
            c.rect(5, 8, 2, 3, rgb(0x9a, 0x5f, 0x3b));
        }
        PxIcon::BiomeSpace => {
            c.rect(4, 3, 4, 6, rgb(0x38, 0xbd, 0xf8));
            c.rect(3, 4, 6, 4, rgb(0x38, 0xbd, 0xf8));
            c.rect(1, 6, 10, 1, rgb(0xe0, 0xf2, 0xfe));
            c.rect(2, 2, 1, 1, rgb(0xfd, 0xe0, 0x47));
            c.rect(9, 9, 1, 1, rgb(0xfd, 0xe0, 0x47));
        }
        PxIcon::BiomeChristmas => {
            c.rect(5, 1, 2, 2, rgb(0xfb, 0xbf, 0x24));
            c.rect(4, 3, 4, 2, rgb(0x22, 0xc5, 0x5e));
            c.rect(3, 5, 6, 2, rgb(0x16, 0xa3, 0x4a));
            c.rect(2, 7, 8, 2, rgb(0x15, 0x80, 0x3d));
            c.rect(5, 9, 2, 2, rgb(0x92, 0x40, 0x0e));
            c.rect(4, 6, 1, 1, rgb(0xf8, 0x71, 0x71));
            c.rect(7, 7, 1, 1, rgb(0x60, 0xa5, 0xfa));
        }
        PxIcon::BiomeCozyStudio => {
            c.rect(2, 2, 8, 8, rgb(0xf5, 0x9e, 0x0b));
            c.rect(3, 3, 6, 5, rgb(0xfe, 0xf3, 0xc7));
            c.rect(5, 4, 2, 3, rgb(0x29, 0x25, 0x24));
        }
        PxIcon::BiomeDeepOcean => {
            c.rect(1, 4, 3, 2, rgb(0x2d, 0xd4, 0xbf));
            c.rect(4, 3, 4, 2, rgb(0x5e, 0xea, 0xd4));
            c.rect(8, 4, 3, 2, rgb(0x2d, 0xd4, 0xbf));
            c.rect(2, 7, 4, 2, rgb(0x0e, 0xa5, 0xe9));
            c.rect(6, 8, 4, 2, rgb(0x38, 0xbd, 0xf8));
        }
        PxIcon::BiomeSakuraShrine => {
            c.rect(5, 1, 2, 3, rgb(0xf9, 0xa8, 0xd4));
            c.rect(5, 8, 2, 3, rgb(0xf9, 0xa8, 0xd4));
            c.rect(1, 5, 3, 2, rgb(0xf4, 0x72, 0xb6));
            c.rect(8, 5, 3, 2, rgb(0xf4, 0x72, 0xb6));
            c.rect(3, 3, 6, 6, rgb(0xfb, 0xcf, 0xe8));
            c.rect(5, 5, 2, 2, rgb(0xfb, 0xbf, 0x24));
        }
        PxIcon::BiomeCyberArcade => {
            c.rect(2, 2, 3, 3, rgb(0xe8, 0x79, 0xf9));
            c.rect(7, 2, 3, 3, rgb(0xe8, 0x79, 0xf9));
            c.rect(1, 4, 10, 3, rgb(0xf0, 0xab, 0xfc));
            c.rect(2, 7, 8, 2, rgb(0x22, 0xd3, 0xee));
            c.rect(4, 9, 4, 2, rgb(0x22, 0xd3, 0xee));
        }
        PxIcon::BiomeEnchantedForest => {
            c.rect(3, 2, 6, 2, rgb(0x84, 0xcc, 0x16));
            c.rect(2, 4, 8, 3, rgb(0x4a, 0xde, 0x80));
            c.rect(4, 4, 2, 1, rgb(0xfe, 0xf0, 0x8a));
            c.rect(7, 5, 2, 1, rgb(0xfe, 0xf0, 0x8a));
            c.rect(5, 7, 2, 4, rgb(0xfe, 0xf3, 0xc7));
        }
        PxIcon::BiomeFourthOfJuly => {
            c.rect(5, 1, 2, 2, rgb(0xf4, 0x3f, 0x5e));
            c.rect(5, 9, 2, 2, rgb(0x60, 0xa5, 0xfa));
            c.rect(1, 5, 2, 2, rgb(0x60, 0xa5, 0xfa));
            c.rect(9, 5, 2, 2, rgb(0xf4, 0x3f, 0x5e));
            c.rect(3, 3, 2, 2, rgb(0xfb, 0xbf, 0x24));
            c.rect(7, 3, 2, 2, rgb(0xf8, 0xfa, 0xfc));
            c.rect(3, 7, 2, 2, rgb(0xf8, 0xfa, 0xfc));
            c.rect(7, 7, 2, 2, rgb(0xfb, 0xbf, 0x24));
            c.rect(5, 5, 2, 2, rgb(0xff, 0xff, 0xff));
        }
        PxIcon::BiomeHalloween => {
            c.rect(5, 1, 2, 2, rgb(0x4a, 0xde, 0x80));
            c.rect(2, 3, 8, 7, rgb(0xf9, 0x73, 0x16));
            c.rect(1, 4, 10, 5, rgb(0xfb, 0x92, 0x3c));
            c.rect(3, 5, 2, 2, rgb(0xfe, 0xf0, 0x8a));
            c.rect(7, 5, 2, 2, rgb(0xfe, 0xf0, 0x8a));
            c.rect(3, 8, 6, 1, rgb(0xfe, 0xf0, 0x8a));
            c.rect(5, 8, 2, 1, rgb(0x9a, 0x34, 0x12));
        }
    }

    c.into_arc()
}

// =========================================================================
// Biome-Native 8x8 Status Pips (prototype-16.html:6138-6211)
// =========================================================================

/// Builds a crisp `8x8` biome-native 6-state semantic lamp sprite (`Ok`, `Thinking`, `Happy`,
/// `Warn`, `Sleeping`, `Err`, plus `Idle`) with distinct `8x8` silhouettes per state.
#[must_use]
pub fn status_pip_sprite(
    id: &str,
    biome_id: &str,
    kind: StatusPipKind,
    rect: Rect,
    fg: ColorRgba,
    z_layer: u8,
) -> SceneSprite {
    let mut c = PixelCanvas::new(8, 8);
    let is_hollow = matches!(kind, StatusPipKind::Idle | StatusPipKind::Sleeping);
    // Sleeping dims to 62% luminance (`Figma 5:243`: `--v16-idle (62%)`).
    let base_opacity = if kind == StatusPipKind::Sleeping {
        ((u16::from(fg.a) * 158 + 127) / 255) as u8
    } else {
        fg.a
    };
    let fg = ColorRgba::rgb(fg.r, fg.g, fg.b);
    let dim_fg = with_alpha(fg, 172);
    let glint = rgb(0xff, 0xff, 0xff);

    let bg_cut = match biome_id {
        "ancient-temple" => {
            c.rect(3, 0, 2, 8, fg);
            c.rect(1, 2, 6, 4, fg);
            rgb(0x14, 0x10, 0x0d)
        }
        "sakura-shrine" => {
            c.rect(3, 0, 2, 2, fg);
            c.rect(3, 6, 2, 2, fg);
            c.rect(0, 3, 2, 2, fg);
            c.rect(6, 3, 2, 2, fg);
            if !is_hollow {
                c.rect(2, 2, 4, 4, fg);
                c.rect(3, 3, 2, 2, rgb(0xfd, 0xf2, 0xf8));
            }
            rgb(0x17, 0x0d, 0x12)
        }
        "cyber-arcade" => {
            match kind {
                StatusPipKind::Warn => {
                    c.rect(3, 1, 2, 6, fg);
                    c.rect(1, 3, 6, 2, fg);
                }
                StatusPipKind::Idle | StatusPipKind::Sleeping => {
                    c.rect(1, 1, 6, 6, fg);
                    c.rect(2, 2, 4, 4, rgb(0x0b, 0x06, 0x14));
                }
                StatusPipKind::Thinking => {
                    c.rect(0, 3, 2, 2, fg);
                    c.rect(3, 3, 2, 2, dim_fg);
                    c.rect(6, 3, 2, 2, fg);
                }
                StatusPipKind::Happy => {
                    c.rect(3, 0, 2, 8, fg);
                    c.rect(0, 3, 8, 2, fg);
                    c.rect(2, 2, 4, 4, fg);
                }
                StatusPipKind::Ok | StatusPipKind::Err => {
                    c.rect(1, 1, 2, 2, fg);
                    c.rect(5, 1, 2, 2, fg);
                    c.rect(0, 2, 8, 2, fg);
                    c.rect(1, 4, 6, 1, fg);
                    c.rect(2, 5, 4, 1, fg);
                    c.rect(3, 6, 2, 1, fg);
                }
            }
            rgb(0x0b, 0x06, 0x14)
        }
        "deep-ocean" => {
            c.stroke_rect(0, 0, 8, 8, with_alpha(fg, 140));
            c.rect(2, 2, 4, 4, fg);
            rgb(0x04, 0x13, 0x1a)
        }
        "fourth-of-july" => {
            c.rect(3, 0, 2, 8, fg);
            c.rect(0, 3, 8, 2, fg);
            c.rect(2, 2, 4, 4, fg);
            rgb(0x0b, 0x11, 0x24)
        }
        "halloween" => {
            if is_hollow {
                c.rect(2, 1, 4, 5, fg);
                c.rect(1, 2, 6, 4, fg);
                c.rect(1, 6, 2, 1, fg);
                c.rect(5, 6, 2, 1, fg);
                c.rect(2, 3, 1, 1, rgb(0x12, 0x0c, 0x1a));
                c.rect(5, 3, 1, 1, rgb(0x12, 0x0c, 0x1a));
            } else {
                c.rect(3, 0, 2, 2, rgb(0xa3, 0xe6, 0x35));
                c.rect(1, 2, 6, 5, fg);
                c.rect(2, 3, 1, 1, rgb(0x12, 0x0c, 0x1a));
                c.rect(5, 3, 1, 1, rgb(0x12, 0x0c, 0x1a));
                c.rect(2, 5, 4, 1, rgb(0x12, 0x0c, 0x1a));
            }
            rgb(0x12, 0x0c, 0x1a)
        }
        "space" => {
            // Orbital beacon silhouette with diagonal solar wings.
            c.rect(3, 0, 2, 1, fg);
            c.rect(2, 2, 4, 4, fg);
            c.rect(1, 3, 6, 2, fg);
            c.rect(0, 5, 2, 2, with_alpha(fg, 185));
            c.rect(6, 1, 2, 2, with_alpha(fg, 185));
            rgb(0x06, 0x0b, 0x16)
        }
        "christmas" => {
            // Holiday bauble ornament with brass hanger cap.
            c.rect(3, 0, 2, 1, rgb(0xfb, 0xbf, 0x24));
            c.rect(2, 1, 4, 1, fg);
            c.rect(1, 2, 6, 4, fg);
            c.rect(2, 6, 4, 2, fg);
            c.rect(2, 3, 1, 2, with_alpha(glint, 160));
            rgb(0x0d, 0x17, 0x12)
        }
        "cozy-studio" => {
            // Sculpted desk-lamp shade / keycap silhouette.
            c.rect(2, 0, 4, 1, fg);
            c.rect(1, 1, 6, 4, fg);
            c.rect(0, 5, 8, 2, with_alpha(fg, 200));
            c.rect(2, 7, 4, 1, dim_fg);
            c.rect(2, 2, 2, 1, with_alpha(glint, 128));
            rgb(0x1b, 0x14, 0x0f)
        }
        "enchanted-forest" => {
            // Glowing toadstool mushroom cap + pale stem.
            c.rect(2, 0, 4, 1, fg);
            c.rect(1, 1, 6, 2, fg);
            c.rect(0, 3, 8, 2, fg);
            c.rect(2, 2, 1, 1, with_alpha(glint, 190));
            c.rect(5, 1, 1, 1, with_alpha(glint, 190));
            c.rect(3, 5, 2, 3, rgb(0xfe, 0xf3, 0xc7));
            rgb(0x0a, 0x16, 0x0e)
        }
        _ => {
            match kind {
                StatusPipKind::Ok => {
                    c.rect(1, 1, 6, 6, fg);
                    c.rect(2, 2, 2, 2, with_alpha(glint, 96));
                }
                StatusPipKind::Thinking => {
                    c.rect(0, 3, 2, 2, fg);
                    c.rect(3, 3, 2, 2, dim_fg);
                    c.rect(6, 3, 2, 2, fg);
                    c.rect(3, 1, 2, 1, dim_fg);
                }
                StatusPipKind::Happy => {
                    c.rect(3, 0, 2, 8, fg);
                    c.rect(0, 3, 8, 2, fg);
                    c.rect(2, 2, 4, 4, fg);
                    c.rect(3, 3, 2, 2, glint);
                }
                StatusPipKind::Warn => {
                    c.rect(3, 0, 2, 8, fg);
                    c.rect(1, 2, 6, 4, fg);
                    c.rect(3, 2, 2, 2, glint);
                }
                StatusPipKind::Idle => {
                    c.stroke_rect(1, 1, 6, 6, fg);
                }
                StatusPipKind::Sleeping => {
                    c.stroke_rect(1, 2, 6, 4, fg);
                    c.rect(2, 4, 4, 1, fg);
                }
                StatusPipKind::Err => {
                    c.rect(1, 1, 2, 2, fg);
                    c.rect(5, 1, 2, 2, fg);
                    c.rect(3, 3, 2, 2, fg);
                    c.rect(1, 5, 2, 2, fg);
                    c.rect(5, 5, 2, 2, fg);
                }
            }
            CUTOUT_DARK
        }
    };

    // Semantic micro-cues overlaid on biome-specific shapes so all 6 states remain distinct.
    let is_named_biome = matches!(
        biome_id,
        "ancient-temple"
            | "space"
            | "christmas"
            | "cozy-studio"
            | "sakura-shrine"
            | "cyber-arcade"
            | "deep-ocean"
            | "enchanted-forest"
            | "fourth-of-july"
            | "halloween"
    );
    if is_named_biome {
        match kind {
            StatusPipKind::Ok => {}
            StatusPipKind::Thinking => {
                c.rect(1, 3, 1, 2, bg_cut);
                c.rect(6, 3, 1, 2, bg_cut);
                c.rect(3, 3, 2, 2, glint);
            }
            StatusPipKind::Happy => {
                c.rect(3, 3, 2, 2, glint);
                c.rect(0, 0, 1, 1, glint);
                c.rect(7, 0, 1, 1, glint);
            }
            StatusPipKind::Warn => {
                c.rect(3, 1, 2, 3, glint);
                c.rect(3, 5, 2, 1, bg_cut);
            }
            StatusPipKind::Idle => {
                c.rect(3, 3, 2, 2, bg_cut);
            }
            StatusPipKind::Sleeping => {
                c.rect(2, 3, 4, 1, bg_cut);
                c.rect(2, 4, 4, 1, fg);
            }
            StatusPipKind::Err => {
                c.rect(2, 2, 1, 1, bg_cut);
                c.rect(5, 2, 1, 1, bg_cut);
                c.rect(2, 5, 1, 1, bg_cut);
                c.rect(5, 5, 1, 1, bg_cut);
                c.rect(3, 3, 2, 2, glint);
            }
        }
    }

    if base_opacity < 255 {
        for px in c.rgba.as_chunks_mut::<4>().0 {
            px[3] = ((u16::from(px[3]) * u16::from(base_opacity) + 127) / 255) as u8;
        }
    }

    SceneSprite::new(id, rect, 8, 8, c.into_arc()).with_z_layer(z_layer)
}

// =========================================================================
// Buddy Hats & Accessories (prototype-16.html:4960-5206 + extended set)
// =========================================================================

fn resolve_effective_hat(hat: BuddyHat, biome_id: &str) -> BuddyHat {
    match hat {
        BuddyHat::Auto => match biome_id {
            "christmas" => BuddyHat::Santa,
            "deep-ocean" => BuddyHat::Scuba,
            "halloween" => BuddyHat::Witch,
            _ => BuddyHat::None,
        },
        other => other,
    }
}

fn draw_hat_body(c: &mut PixelCanvas, hat: BuddyHat, dy: i32) {
    match hat {
        BuddyHat::None | BuddyHat::Auto => {}
        BuddyHat::Santa => {
            // Red cap dome
            c.rect(4, -1 + dy, 6, 2, rgb(0xdc, 0x26, 0x26));
            c.rect(3, 1 + dy, 9, 2, rgb(0xef, 0x44, 0x44));
            // Drooping right-side red tail
            c.rect(10, dy, 3, 2, rgb(0xb9, 0x1c, 0x1c));
            c.rect(12, 1 + dy, 2, 3, rgb(0xdc, 0x26, 0x26));
            c.rect(13, 3 + dy, 2, 2, rgb(0xb9, 0x1c, 0x1c));
            // Fluffy white brim
            c.rect(2, 3 + dy, 11, 2, rgb(0xf8, 0xfa, 0xfc));
            c.rect(2, 4 + dy, 11, 1, rgb(0xcb, 0xd5, 0xe1));
            // Drooping right-side white pom-pom tail tip
            c.rect(13, 4 + dy, 3, 3, rgb(0xf8, 0xfa, 0xfc));
            c.rect(13, 6 + dy, 3, 1, rgb(0xcb, 0xd5, 0xe1));
        }
        BuddyHat::Scuba => {
            c.rect(4, dy, 8, 1, rgb(0x67, 0xe8, 0xf9));
            c.rect(2, 1 + dy, 2, 1, rgb(0x67, 0xe8, 0xf9));
            c.rect(12, 1 + dy, 2, 1, rgb(0x67, 0xe8, 0xf9));
            c.rect(1, 2 + dy, 1, 8, rgb(0x22, 0xd3, 0xee));
            c.rect(14, 2 + dy, 1, 8, rgb(0x22, 0xd3, 0xee));
            c.rect(2, 2 + dy, 12, 8, rgba(0x38, 0xbd, 0xf8, 41));
            c.rect(3, 2 + dy, 3, 1, rgb(0xec, 0xfe, 0xff));
            c.rect(3, 3 + dy, 1, 2, rgb(0xcf, 0xfa, 0xfe));
            c.rect(2, 10 + dy, 12, 2, rgb(0x0e, 0x74, 0x90));
            c.rect(3, 10 + dy, 10, 1, rgb(0x67, 0xe8, 0xf9));
            c.rect(13, -2 + dy, 2, 2, rgb(0xa5, 0xf3, 0xfc));
            c.rect(14, -2 + dy, 1, 1, rgb(0xff, 0xff, 0xff));
        }
        BuddyHat::Crown => {
            c.rect(3, dy, 2, 2, rgb(0xfa, 0xcc, 0x15));
            c.rect(7, -1 + dy, 2, 3, rgb(0xfd, 0xe0, 0x47));
            c.rect(11, dy, 2, 2, rgb(0xfa, 0xcc, 0x15));
            c.rect(3, 2 + dy, 10, 2, rgb(0xea, 0xb3, 0x08));
            c.rect(3, 4 + dy, 10, 1, rgb(0xca, 0x8a, 0x04));
            c.rect(7, 2 + dy, 2, 1, rgb(0xef, 0x44, 0x44));
            c.rect(4, 3 + dy, 1, 1, rgb(0x38, 0xbd, 0xf8));
            c.rect(11, 3 + dy, 1, 1, rgb(0x38, 0xbd, 0xf8));
        }
        BuddyHat::Witch => {
            c.rect(8, -3 + dy, 2, 1, rgb(0x58, 0x1c, 0x87));
            c.rect(6, -2 + dy, 4, 2, rgb(0x6b, 0x21, 0xa8));
            c.rect(5, dy, 6, 2, rgb(0x7e, 0x22, 0xce));
            c.rect(4, 2 + dy, 8, 1, rgb(0x3b, 0x07, 0x64));
            c.rect(7, 2 + dy, 2, 1, rgb(0xfa, 0xcc, 0x15));
            c.rect(1, 3 + dy, 14, 2, rgb(0x58, 0x1c, 0x87));
            c.rect(2, 4 + dy, 12, 1, rgb(0x3b, 0x07, 0x64));
        }
        BuddyHat::Wizard => {
            c.rect(8, -3 + dy, 2, 1, rgb(0x1d, 0x4e, 0xd8));
            c.rect(6, -2 + dy, 4, 2, rgb(0x25, 0x63, 0xeb));
            c.rect(5, dy, 6, 2, rgb(0x3b, 0x82, 0xf6));
            c.rect(7, dy, 1, 1, rgb(0xfd, 0xe0, 0x47));
            c.rect(4, 2 + dy, 8, 1, rgb(0x1e, 0x3a, 0x8a));
            c.rect(7, 2 + dy, 2, 1, rgb(0xfb, 0xbf, 0x24));
            c.rect(1, 3 + dy, 14, 2, rgb(0x1d, 0x4e, 0xd8));
            c.rect(2, 4 + dy, 12, 1, rgb(0x1e, 0x3a, 0x8a));
        }
        BuddyHat::Tophat => {
            c.rect(4, -3 + dy, 8, 1, rgb(0x3f, 0x3f, 0x46));
            c.rect(4, -2 + dy, 8, 4, rgb(0x18, 0x18, 0x1b));
            c.rect(5, -2 + dy, 2, 4, rgb(0x27, 0x27, 0x2a));
            c.rect(4, 2 + dy, 8, 1, rgb(0xdc, 0x26, 0x26));
            c.rect(2, 3 + dy, 12, 2, rgb(0x18, 0x18, 0x1b));
            c.rect(2, 3 + dy, 12, 1, rgb(0x27, 0x27, 0x2a));
        }
        BuddyHat::Propeller => {
            c.rect(4, -2 + dy, 8, 1, rgb(0x38, 0xbd, 0xf8));
            c.rect(7, -2 + dy, 2, 1, rgb(0xfa, 0xcc, 0x15));
            c.rect(7, -1 + dy, 2, 1, rgb(0xcb, 0xd5, 0xe1));
            c.rect(5, dy, 6, 1, rgb(0xfa, 0xcc, 0x15));
            c.rect(4, 1 + dy, 3, 2, rgb(0xef, 0x44, 0x44));
            c.rect(7, 1 + dy, 2, 2, rgb(0xfa, 0xcc, 0x15));
            c.rect(9, 1 + dy, 3, 2, rgb(0x3b, 0x82, 0xf6));
            c.rect(3, 3 + dy, 10, 2, rgb(0x1e, 0x3a, 0x8a));
            c.rect(3, 3 + dy, 10, 1, rgb(0x25, 0x63, 0xeb));
        }
        BuddyHat::Cap => {
            c.rect(4, dy, 8, 2, rgb(0x25, 0x63, 0xeb));
            c.rect(3, 2 + dy, 10, 2, rgb(0x3b, 0x82, 0xf6));
            c.rect(5, 1 + dy, 3, 1, rgb(0x93, 0xc5, 0xfd));
            c.rect(3, 3 + dy, 12, 2, rgb(0x1d, 0x4e, 0xd8));
        }
        BuddyHat::Beanie => {
            c.rect(7, -1 + dy, 2, 1, rgb(0xfb, 0x92, 0x3c));
            c.rect(4, dy, 8, 3, rgb(0xea, 0x58, 0x0c));
            c.rect(3, 2 + dy, 10, 2, rgb(0xf9, 0x73, 0x16));
            c.rect(3, 3 + dy, 10, 2, rgb(0xfe, 0xd7, 0xaa));
            c.rect(5, 3 + dy, 1, 2, rgb(0xc2, 0x41, 0x0c));
            c.rect(9, 3 + dy, 1, 2, rgb(0xc2, 0x41, 0x0c));
        }
        BuddyHat::Headphones => {
            draw_accessory_body(c, BuddyAccessory::Headphones, dy);
        }
        BuddyHat::Halo => {
            draw_accessory_body(c, BuddyAccessory::Halo, dy);
        }
    }
}

fn draw_accessory_body(c: &mut PixelCanvas, acc: BuddyAccessory, dy: i32) {
    match acc {
        BuddyAccessory::None => {}
        BuddyAccessory::Shades => {
            c.rect(2, 6 + dy, 12, 1, rgb(0x0f, 0x17, 0x2a));
            c.rect(3, 7 + dy, 4, 2, rgb(0x0f, 0x17, 0x2a));
            c.rect(9, 7 + dy, 4, 2, rgb(0x0f, 0x17, 0x2a));
            c.rect(4, 7 + dy, 2, 1, rgb(0x38, 0xbd, 0xf8));
            c.rect(10, 7 + dy, 2, 1, rgb(0x38, 0xbd, 0xf8));
            c.rect(4, 7 + dy, 1, 1, rgb(0xf8, 0xfa, 0xfc));
            c.rect(10, 7 + dy, 1, 1, rgb(0xf8, 0xfa, 0xfc));
        }
        BuddyAccessory::Bowtie => {
            c.rect(5, 10 + dy, 2, 3, rgb(0xdc, 0x26, 0x26));
            c.rect(9, 10 + dy, 2, 3, rgb(0xdc, 0x26, 0x26));
            c.rect(5, 10 + dy, 1, 2, rgb(0xef, 0x44, 0x44));
            c.rect(10, 10 + dy, 1, 2, rgb(0xef, 0x44, 0x44));
            c.rect(7, 11 + dy, 2, 2, rgb(0x99, 0x1b, 0x1b));
            c.rect(7, 11 + dy, 2, 1, rgb(0xfa, 0xcc, 0x15));
        }
        BuddyAccessory::Scarf => {
            c.rect(3, 10 + dy, 10, 2, rgb(0xe1, 0x1d, 0x48));
            c.rect(5, 10 + dy, 2, 2, rgb(0xfb, 0xbf, 0x24));
            c.rect(9, 10 + dy, 2, 2, rgb(0xfb, 0xbf, 0x24));
            c.rect(10, 12 + dy, 2, 3, rgb(0xe1, 0x1d, 0x48));
            c.rect(10, 13 + dy, 2, 1, rgb(0xfb, 0xbf, 0x24));
            c.rect(10, 15 + dy, 2, 1, rgb(0x9f, 0x12, 0x39));
        }
        BuddyAccessory::Halo => {
            c.rect(4, -2 + dy, 8, 1, rgb(0xfe, 0xf0, 0x8a));
            c.rect(3, -1 + dy, 2, 1, rgb(0xfa, 0xcc, 0x15));
            c.rect(11, -1 + dy, 2, 1, rgb(0xfa, 0xcc, 0x15));
            c.rect(4, dy, 8, 1, rgb(0xea, 0xb3, 0x08));
            c.rect(6, -2 + dy, 4, 1, rgb(0xff, 0xff, 0xff));
        }
        BuddyAccessory::Cape => {
            c.rect(2, 9 + dy, 2, 1, rgb(0xfa, 0xcc, 0x15));
            c.rect(12, 9 + dy, 2, 1, rgb(0xfa, 0xcc, 0x15));
            c.rect(1, 10 + dy, 2, 5, rgb(0xdc, 0x26, 0x26));
            c.rect(13, 10 + dy, 2, 5, rgb(0xdc, 0x26, 0x26));
            c.rect(0, 12 + dy, 1, 3, rgb(0x99, 0x1b, 0x1b));
            c.rect(15, 12 + dy, 1, 3, rgb(0x99, 0x1b, 0x1b));
            c.rect(1, 14 + dy, 2, 1, rgb(0xb9, 0x1c, 0x1c));
            c.rect(13, 14 + dy, 2, 1, rgb(0xb9, 0x1c, 0x1c));
        }
        BuddyAccessory::Sparkles => {
            c.rect(1, 1 + dy, 1, 3, rgb(0xfe, 0xf0, 0x8a));
            c.rect(0, 2 + dy, 3, 1, rgb(0xfe, 0xf0, 0x8a));
            c.rect(1, 2 + dy, 1, 1, rgb(0xff, 0xff, 0xff));
            c.rect(14, 2 + dy, 1, 3, rgb(0x38, 0xbd, 0xf8));
            c.rect(13, 3 + dy, 3, 1, rgb(0x38, 0xbd, 0xf8));
            c.rect(14, 3 + dy, 1, 1, rgb(0xff, 0xff, 0xff));
            c.rect(1, 10 + dy, 1, 2, rgb(0xf4, 0x72, 0xb6));
            c.rect(0, 11 + dy, 3, 1, rgb(0xf4, 0x72, 0xb6));
            c.rect(13, 11 + dy, 2, 2, rgb(0xfd, 0xe0, 0x47));
            c.rect(14, 11 + dy, 1, 1, rgb(0xff, 0xff, 0xff));
        }
        BuddyAccessory::Headphones => {
            c.rect(3, 1 + dy, 10, 1, rgb(0x64, 0x74, 0x8b));
            c.rect(2, 2 + dy, 2, 2, rgb(0x47, 0x55, 0x69));
            c.rect(12, 2 + dy, 2, 2, rgb(0x47, 0x55, 0x69));
            c.rect(1, 4 + dy, 2, 4, rgb(0x0f, 0x17, 0x2a));
            c.rect(13, 4 + dy, 2, 4, rgb(0x0f, 0x17, 0x2a));
            c.rect(1, 5 + dy, 1, 2, rgb(0x38, 0xbd, 0xf8));
            c.rect(14, 5 + dy, 1, 2, rgb(0x38, 0xbd, 0xf8));
            c.rect(2, 5 + dy, 1, 2, rgb(0x94, 0xa3, 0xb8));
            c.rect(13, 5 + dy, 1, 2, rgb(0x94, 0xa3, 0xb8));
        }
        BuddyAccessory::Coffee => {
            c.rect(12, 6 + dy, 1, 2, rgb(0xe7, 0xe5, 0xe4));
            c.rect(14, 5 + dy, 1, 2, rgb(0xd6, 0xd3, 0xd1));
            c.rect(11, 9 + dy, 4, 5, rgb(0xfe, 0xf3, 0xc7));
            c.rect(12, 10 + dy, 2, 1, rgb(0x78, 0x35, 0x0f));
            c.rect(15, 10 + dy, 1, 3, rgb(0xf5, 0x9e, 0x0b));
        }
        BuddyAccessory::Laptop => {
            c.rect(3, 9 + dy, 10, 5, rgb(0x47, 0x55, 0x69));
            c.rect(4, 10 + dy, 8, 3, rgb(0x0f, 0x17, 0x2a));
            c.rect(5, 11 + dy, 4, 1, rgb(0x38, 0xbd, 0xf8));
            c.rect(2, 14 + dy, 12, 2, rgb(0x94, 0xa3, 0xb8));
        }
        BuddyAccessory::Sword => {
            c.rect(13, 2 + dy, 2, 8, rgb(0xe2, 0xe8, 0xf0));
            c.rect(14, 2 + dy, 1, 8, rgb(0xff, 0xff, 0xff));
            c.rect(12, 10 + dy, 4, 1, rgb(0xfb, 0xbf, 0x24));
            c.rect(13, 11 + dy, 2, 3, rgb(0x92, 0x40, 0x0e));
        }
        BuddyAccessory::Heart => {
            c.rect(11, 2 + dy, 2, 2, rgb(0xf4, 0x3f, 0x5e));
            c.rect(14, 2 + dy, 2, 2, rgb(0xf4, 0x3f, 0x5e));
            c.rect(10, 3 + dy, 6, 2, rgb(0xfb, 0x71, 0x85));
            c.rect(11, 5 + dy, 4, 1, rgb(0xf4, 0x3f, 0x5e));
            c.rect(12, 6 + dy, 2, 1, rgb(0xe1, 0x1d, 0x48));
        }
    }
}

fn draw_none_slash(c: &mut PixelCanvas) {
    c.rect(3, 3, 10, 1, rgb(0x64, 0x74, 0x8b));
    c.rect(3, 12, 10, 1, rgb(0x64, 0x74, 0x8b));
    c.rect(3, 4, 1, 8, rgb(0x64, 0x74, 0x8b));
    c.rect(12, 4, 1, 8, rgb(0x64, 0x74, 0x8b));
    c.rect(5, 10, 2, 1, rgb(0x94, 0xa3, 0xb8));
    c.rect(7, 8, 2, 2, rgb(0x94, 0xa3, 0xb8));
    c.rect(9, 6, 2, 2, rgb(0x94, 0xa3, 0xb8));
}

/// Builds an equippable Buddy Hat overlay sprite positioned directly over a buddy box `rect`.
#[must_use]
pub fn buddy_hat_sprite(
    id: &str,
    hat: BuddyHat,
    biome_id: &str,
    rect: Rect,
    flip_x: bool,
    z_layer: u8,
) -> Option<SceneSprite> {
    let effective = resolve_effective_hat(hat, biome_id);
    if effective == BuddyHat::None {
        return None;
    }
    // 16x20 canvas with +4 vertical headroom so tall hats (witch/tophat/santa) never clip.
    let mut c = PixelCanvas::new(16, 20);
    draw_hat_body(&mut c, effective, 4);
    let top_pad = rect.height * (4.0 / 16.0);
    let total_h = rect.height * (20.0 / 16.0);
    Some(
        SceneSprite::new(
            id,
            Rect::new(rect.x, rect.y - top_pad, rect.width, total_h),
            16,
            20,
            c.into_arc(),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z_layer),
    )
}

/// Builds a centered `16x16` preview icon for the Buddy Customizer Hat tab (`htmlBuddyHatPreview`).
#[must_use]
pub fn buddy_hat_preview_sprite(
    id: &str,
    hat: BuddyHat,
    biome_id: &str,
    x: f64,
    y: f64,
    size: f64,
    z_layer: u8,
) -> SceneSprite {
    let mut c = PixelCanvas::new(16, 16);
    match hat {
        BuddyHat::None => draw_none_slash(&mut c),
        BuddyHat::Auto => {
            let eff = resolve_effective_hat(BuddyHat::Auto, biome_id);
            if eff != BuddyHat::None {
                let dy = if eff == BuddyHat::Scuba { 2 } else { 5 };
                draw_hat_body(&mut c, eff, dy);
                c.rect(1, 1, 1, 3, rgb(0xfa, 0xcc, 0x15));
                c.rect(0, 2, 3, 1, rgb(0xfa, 0xcc, 0x15));
            } else {
                c.rect(7, 2, 2, 12, rgb(0xfa, 0xcc, 0x15));
                c.rect(2, 7, 12, 2, rgb(0xfa, 0xcc, 0x15));
                c.rect(5, 5, 6, 6, rgb(0xfe, 0xf0, 0x8a));
                c.rect(7, 7, 2, 2, rgb(0xff, 0xff, 0xff));
            }
        }
        other => {
            let dy = match other {
                BuddyHat::Scuba => 2,
                BuddyHat::Headphones => 3,
                BuddyHat::Halo => 8,
                _ => 6,
            };
            draw_hat_body(&mut c, other, dy);
        }
    }
    SceneSprite::new(id, Rect::new(x, y, size, size), 16, 16, c.into_arc()).with_z_layer(z_layer)
}

/// Builds an equippable Buddy Accessory overlay sprite positioned over a buddy box `rect`.
#[must_use]
pub fn buddy_accessory_sprite(
    id: &str,
    acc: BuddyAccessory,
    rect: Rect,
    flip_x: bool,
    z_layer: u8,
) -> Option<SceneSprite> {
    if acc == BuddyAccessory::None {
        return None;
    }
    let mut c = PixelCanvas::new(16, 20);
    draw_accessory_body(&mut c, acc, 4);
    let top_pad = rect.height * (4.0 / 16.0);
    let total_h = rect.height * (20.0 / 16.0);
    Some(
        SceneSprite::new(
            id,
            Rect::new(rect.x, rect.y - top_pad, rect.width, total_h),
            16,
            20,
            c.into_arc(),
        )
        .with_flip_x(flip_x)
        .with_z_layer(z_layer),
    )
}

/// Builds a centered `16x16` preview icon for the Buddy Customizer Accessory tab (`htmlBuddyAccPreview`).
#[must_use]
pub fn buddy_accessory_preview_sprite(
    id: &str,
    acc: BuddyAccessory,
    x: f64,
    y: f64,
    size: f64,
    z_layer: u8,
) -> SceneSprite {
    let mut c = PixelCanvas::new(16, 16);
    match acc {
        BuddyAccessory::None => draw_none_slash(&mut c),
        other => {
            let dy = match other {
                BuddyAccessory::Halo => 8,
                BuddyAccessory::Bowtie | BuddyAccessory::Scarf => -3,
                BuddyAccessory::Cape => -4,
                BuddyAccessory::Headphones => 3,
                BuddyAccessory::Laptop => -4,
                BuddyAccessory::Coffee => -2,
                _ => 0,
            };
            draw_accessory_body(&mut c, other, dy);
        }
    }
    SceneSprite::new(id, Rect::new(x, y, size, size), 16, 16, c.into_arc()).with_z_layer(z_layer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn preset_icon_slugs_map_to_distinct_px_icons() {
        let mut seen = HashSet::new();
        for (slug, _) in crate::session_presets::PRESET_ICON_SLUGS {
            let icon = PxIcon::from_preset_icon_slug(Some(slug));
            assert!(
                seen.insert(icon),
                "preset icon slug '{slug}' mapped to duplicate PxIcon {icon:?}"
            );
            assert!(
                !icon.is_multicolor(),
                "preset tile icon '{slug}' should be monochrome for theme tinting"
            );
        }
        assert_eq!(PxIcon::from_preset_icon_slug(None), PxIcon::Terminal);
        assert_eq!(
            PxIcon::from_preset_icon_slug(Some("unknown")),
            PxIcon::Terminal
        );
    }
}
