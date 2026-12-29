//! Canonical Biome Catalog & Resolved Palette adapter backed directly by
//! `spec/packs/biomes/*/biome.json` (`CHARTER.md` §5, `#589`).
//!
//! Single Rust source of truth for shipped biome metadata and `BiomePack` -> RGBA8 palette
//! resolution so zero downstream crate duplicates hardcoded biome color tables or CSS parsers.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::color::{parse_color, Rgba};
use crate::error::PackError;
use crate::model::{BiomeMode, BiomePack, ChromeStyle, PackManifest};
use crate::validate::parse_manifest_str;

/// Default canonical minimal biome slug (`CHARTER.md` §5).
pub const DEFAULT_BIOME_ID: &str = "slate-dark";

/// Packed 8-bit sRGBA color token resolved from a `BiomePack` manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rgba8 {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba8 {
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    #[must_use]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    #[must_use]
    pub const fn to_rgb8(self) -> (u8, u8, u8) {
        (self.r, self.g, self.b)
    }

    #[must_use]
    pub const fn to_array(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }

    /// Returns `true` when perceptual BT.601 luminance is light (`>= 128`).
    #[must_use]
    pub const fn is_light(self) -> bool {
        (self.r as u32) * 299 + (self.g as u32) * 587 + (self.b as u32) * 114 >= 128_000
    }
}

impl From<Rgba> for Rgba8 {
    fn from(c: Rgba) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
            a: c.alpha_u8(),
        }
    }
}

/// Complete resolved RGBA8 token set for any built-in or custom `BiomePack`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResolvedBiomePalette {
    pub bg: Rgba8,
    pub surface: Rgba8,
    pub panel: Rgba8,
    pub panel2: Rgba8,
    pub chrome: Rgba8,
    pub term_bg: Rgba8,
    pub border: Rgba8,
    pub border_hi: Rgba8,
    pub text: Rgba8,
    pub muted: Rgba8,
    pub accent: Rgba8,
    pub accent2: Rgba8,
    pub ok: Rgba8,
    pub warn: Rgba8,
    pub err: Rgba8,
    pub idle: Rgba8,
    pub swatch: Rgba8,
    pub glow: Rgba8,
    pub border_px: u8,
    pub is_light: bool,
}

/// Canonical metadata + resolved palette for a shipped or custom user biome pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BiomeDescriptor {
    pub id: String,
    pub name: String,
    pub short_label: String,
    pub tag: String,
    pub mode: BiomeMode,
    pub chrome_style: ChromeStyle,
    pub show_habitat: bool,
    pub palette: ResolvedBiomePalette,
}

const FALLBACK_OK: Rgba8 = Rgba8::rgb(0x34, 0xD3, 0x99);
const FALLBACK_WARN: Rgba8 = Rgba8::rgb(0xF5, 0x9E, 0x0B);
const FALLBACK_ERR: Rgba8 = Rgba8::rgb(0xF8, 0x71, 0x71);

const BUILTIN_MINIMAL_MANIFESTS: &[&str] = &[
    include_str!("../../../spec/packs/biomes/slate-dark/biome.json"),
    include_str!("../../../spec/packs/biomes/graphite/biome.json"),
    include_str!("../../../spec/packs/biomes/paper-light/biome.json"),
    include_str!("../../../spec/packs/biomes/nord-clean/biome.json"),
    include_str!("../../../spec/packs/biomes/high-contrast/biome.json"),
];

const BUILTIN_PIXEL_MANIFESTS: &[&str] = &[
    include_str!("../../../spec/packs/biomes/ancient-temple/biome.json"),
    include_str!("../../../spec/packs/biomes/christmas/biome.json"),
    include_str!("../../../spec/packs/biomes/cozy-studio/biome.json"),
    include_str!("../../../spec/packs/biomes/cyber-arcade/biome.json"),
    include_str!("../../../spec/packs/biomes/deep-ocean/biome.json"),
    include_str!("../../../spec/packs/biomes/enchanted-forest/biome.json"),
    include_str!("../../../spec/packs/biomes/fourth-of-july/biome.json"),
    include_str!("../../../spec/packs/biomes/halloween/biome.json"),
    include_str!("../../../spec/packs/biomes/sakura-shrine/biome.json"),
    include_str!("../../../spec/packs/biomes/space/biome.json"),
];

/// Converts any validated [`BiomePack`] (shipped or custom user pack) into a
/// [`BiomeDescriptor`] with resolved RGBA8 tokens, `chrome_style`, `show_habitat`, and labels.
pub fn resolve_biome_descriptor(biome: &BiomePack) -> Result<BiomeDescriptor, PackError> {
    let p = &biome.palette;
    let parse_req = |field: &str, raw: &str| -> Result<Rgba8, PackError> {
        parse_color(field, raw).map(Rgba8::from)
    };
    let parse_opt = |field: &str, opt: &Option<String>, fallback: Rgba8| -> Result<Rgba8, PackError> {
        match opt {
            Some(raw) => parse_req(field, raw),
            None => Ok(fallback),
        }
    };

    let bg = parse_req("palette.bg", &p.bg)?;
    let surface = parse_req("palette.surface", &p.surface)?;
    let panel = parse_opt("palette.panel", &p.panel, surface)?;
    let chrome = parse_req("palette.chrome", &p.chrome)?;
    let panel2 = parse_opt("palette.panel2", &p.panel2, chrome)?;
    let term_bg = parse_opt("palette.term_bg", &p.term_bg, bg)?;
    let border = parse_req("palette.border", &p.border)?;
    let accent = parse_req("palette.accent", &p.accent)?;
    let border_hi = parse_opt("palette.border_hi", &p.border_hi, accent)?;
    let text = parse_req("palette.text", &p.text)?;
    let muted = parse_req("palette.muted", &p.muted)?;
    let accent2 = parse_opt("palette.accent2", &p.accent2, accent)?;
    let ok = parse_opt("palette.ok", &p.ok, FALLBACK_OK)?;
    let warn = parse_opt("palette.warn", &p.warn, FALLBACK_WARN)?;
    let err = parse_opt("palette.err", &p.err, FALLBACK_ERR)?;
    let idle = parse_opt("palette.idle", &p.idle, muted)?;
    let glow = parse_req("palette.glow", &p.glow)?;

    let chrome_style = biome.effective_chrome_style();
    let show_habitat = biome.effective_show_habitat();
    let is_pixel = chrome_style == ChromeStyle::Pixel;
    let border_px = biome
        .frame_style
        .as_ref()
        .and_then(|f| f.border_width)
        .map(|w| w.clamp(1, 4) as u8)
        .unwrap_or(if is_pixel { 2 } else { 1 });

    let tag = biome.tag.clone().unwrap_or_else(|| {
        biome
            .backdrop_fx
            .as_ref()
            .map(|fx| format!("{:?}", fx.preset).to_ascii_uppercase())
            .unwrap_or_else(|| {
                if is_pixel {
                    "CUSTOM BIOME".to_owned()
                } else {
                    "CUSTOM MINIMAL".to_owned()
                }
            })
    });

    let short_label = biome
        .short_label
        .clone()
        .unwrap_or_else(|| biome.name.clone());

    Ok(BiomeDescriptor {
        id: biome.id.clone(),
        name: biome.name.clone(),
        short_label,
        tag,
        mode: biome.mode,
        chrome_style,
        show_habitat,
        palette: ResolvedBiomePalette {
            bg,
            surface,
            panel,
            panel2,
            chrome,
            term_bg,
            border,
            border_hi,
            text,
            muted,
            accent,
            accent2,
            ok,
            warn,
            err,
            idle,
            swatch: accent,
            glow,
            border_px,
            is_light: bg.is_light(),
        },
    })
}

fn parse_embedded_manifests(manifests: &[&str]) -> Vec<BiomeDescriptor> {
    let mut out = Vec::with_capacity(manifests.len());
    for raw in manifests {
        if let Ok(PackManifest::Biome(pack)) = parse_manifest_str(raw, true) {
            if let Ok(desc) = resolve_biome_descriptor(&pack) {
                out.push(desc);
            }
        }
    }
    out
}

/// Returns the 5 canonical minimal biome descriptors (`slate-dark`, `graphite`, `paper-light`,
/// `nord-clean`, `high-contrast`) parsed directly from `spec/packs/biomes/*/biome.json`.
#[must_use]
pub fn builtin_minimal_biomes() -> &'static [BiomeDescriptor] {
    static MINIMAL: OnceLock<Vec<BiomeDescriptor>> = OnceLock::new();
    MINIMAL.get_or_init(|| parse_embedded_manifests(BUILTIN_MINIMAL_MANIFESTS))
}

/// Returns all 15 canonical shipped biome descriptors (5 minimal followed by 10 sorted pixel
/// biomes) parsed directly from `spec/packs/biomes/*/biome.json` (metadata only; zero PNGs).
#[must_use]
pub fn builtin_all_biomes() -> &'static [BiomeDescriptor] {
    static ALL: OnceLock<Vec<BiomeDescriptor>> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut out = builtin_minimal_biomes().to_vec();
        out.extend(parse_embedded_manifests(BUILTIN_PIXEL_MANIFESTS));
        out
    })
}

/// Looks up a canonical shipped biome descriptor by ID (case-insensitive, trimmed).
#[must_use]
pub fn builtin_biome_by_id(id: &str) -> Option<&'static BiomeDescriptor> {
    let norm = id.trim();
    builtin_all_biomes()
        .iter()
        .find(|d| d.id.eq_ignore_ascii_case(norm))
}

/// Returns `true` iff `id` matches one of the canonical minimal biome packs.
#[must_use]
pub fn is_builtin_minimal_biome(id: &str) -> bool {
    let norm = id.trim();
    builtin_minimal_biomes()
        .iter()
        .any(|d| d.id.eq_ignore_ascii_case(norm))
}

/// Resolves the canonical `slate-dark` fallback descriptor without panicking.
#[must_use]
pub fn default_biome_descriptor() -> BiomeDescriptor {
    if let Some(slate) = builtin_biome_by_id(DEFAULT_BIOME_ID) {
        return slate.clone();
    }
    BiomeDescriptor {
        id: DEFAULT_BIOME_ID.to_owned(),
        name: "Slate Dark".to_owned(),
        short_label: "Slate Dark".to_owned(),
        tag: "DEFAULT DARK".to_owned(),
        mode: BiomeMode::Boring,
        chrome_style: ChromeStyle::Minimal,
        show_habitat: false,
        palette: ResolvedBiomePalette {
            bg: Rgba8::rgb(0x0F, 0x11, 0x17),
            surface: Rgba8::rgb(0x12, 0x15, 0x1D),
            panel: Rgba8::rgb(0x16, 0x19, 0x22),
            panel2: Rgba8::rgb(0x1E, 0x22, 0x2E),
            chrome: Rgba8::rgb(0x1A, 0x1E, 0x29),
            term_bg: Rgba8::rgb(0x0C, 0x0E, 0x13),
            border: Rgba8::rgb(0x2B, 0x32, 0x42),
            border_hi: Rgba8::rgb(0x42, 0x4D, 0x66),
            text: Rgba8::rgb(0xE6, 0xEA, 0xF2),
            muted: Rgba8::rgb(0x8B, 0x95, 0xA8),
            accent: Rgba8::rgb(0x5B, 0x8D, 0xEF),
            accent2: Rgba8::rgb(0x38, 0xBD, 0xF8),
            ok: FALLBACK_OK,
            warn: FALLBACK_WARN,
            err: FALLBACK_ERR,
            idle: Rgba8::rgb(0x6B, 0x72, 0x80),
            swatch: Rgba8::rgb(0x5B, 0x8D, 0xEF),
            glow: Rgba8::rgba(0x5B, 0x8D, 0xEF, 0x2E),
            border_px: 1,
            is_light: false,
        },
    }
}

/// Resolves a biome palette with precedence:
/// 1. Runtime-loaded `BiomePack` (gives custom user packs full fidelity on every surface).
/// 2. Canonical shipped descriptor from `spec/packs/biomes/*/biome.json`.
/// 3. Default `slate-dark` fallback descriptor.
#[must_use]
pub fn resolve_biome_palette(biome_id: &str, loaded_pack: Option<&BiomePack>) -> BiomeDescriptor {
    if let Some(pack) = loaded_pack {
        if let Ok(desc) = resolve_biome_descriptor(pack) {
            return desc;
        }
    }
    if let Some(builtin) = builtin_biome_by_id(biome_id) {
        return builtin.clone();
    }
    default_biome_descriptor()
}
