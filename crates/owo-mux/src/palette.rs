//! Variant `#16` Boring (`clean-studio`) and Fun (`pixel-biome`) color palette registry
//! (`OwO-Workshop/owo-core-v2#10`, `CHARTER.md` §5).
//!
//! Base `owo-mux` ships 100% Boring with `0` Fun sprites, biomes, or audio files loaded.
//! Fun biome entries here carry pure color tokens only; animated sprites and chrome live
//! strictly behind [`crate::render_target::MuxSlotBridge`] (Wave 5 `#11`).

use std::error::Error;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::headless::{DEFAULT_BORING_SKIN, DEFAULT_FUN_SKIN};
use crate::render_target::ColorRgba;
use crate::{DisplayMode, resolve_display_mode};

/// Default Boring corporate color palette matching Variant `#16` (`clean-studio`).
pub const DEFAULT_BORING_PALETTE: &str = "slate-dark";

/// Default Fun biome color palette slug (pure color tokens; zero Fun assets loaded in base).
pub const DEFAULT_FUN_BIOME: &str = "ancient-temple";

/// Whether a palette entry targets Boring (`clean-studio`) or Fun (`pixel-biome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaletteKind {
    Boring,
    Fun,
}

/// Exact Variant `#16` CSS token set (`prototype-16.html`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaletteTokens {
    pub bg: ColorRgba,
    pub panel: ColorRgba,
    pub panel_2: ColorRgba,
    pub term_bg: ColorRgba,
    pub border: ColorRgba,
    pub border_hi: ColorRgba,
    pub text: ColorRgba,
    pub muted: ColorRgba,
    pub accent: ColorRgba,
    pub accent_2: ColorRgba,
    pub ok: ColorRgba,
    pub warn: ColorRgba,
    pub err: ColorRgba,
    pub idle: ColorRgba,
    pub surface: ColorRgba,
    pub chrome: ColorRgba,
    pub swatch: ColorRgba,
    pub glow: ColorRgba,
    pub border_px: f64,
    pub shadow_dx: f64,
    pub shadow_dy: f64,
    pub shadow_alpha: u8,
}

/// Metadata + color tokens for a single registered palette or biome.
#[derive(Debug, Clone, PartialEq)]
pub struct PaletteDescriptor {
    pub id: String,
    pub short_label: String,
    pub label: String,
    pub tag: String,
    pub kind: PaletteKind,
    pub tokens: PaletteTokens,
}

/// Resolved active theme passed into pure shell scene builders.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTheme {
    pub mode: DisplayMode,
    pub skin: String,
    pub palette_id: String,
    pub short_label: String,
    pub label: String,
    pub tokens: PaletteTokens,
    /// Number of Fun sprite/biome/audio assets loaded by base `owo-mux` (always `0` in Boring).
    pub fun_assets_loaded: usize,
}

/// Errors returned when parsing custom Boring palette JSON files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteError {
    InvalidHex(String),
    InvalidJson(String),
    MissingField(&'static str),
}

impl fmt::Display for PaletteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHex(v) => write!(f, "invalid hex color '{v}'"),
            Self::InvalidJson(msg) => write!(f, "invalid palette JSON: {msg}"),
            Self::MissingField(field) => write!(f, "missing required palette field '{field}'"),
        }
    }
}

impl Error for PaletteError {}

/// Parses `#RRGGBB` or `#RRGGBBAA` into [`ColorRgba`] fail-closed.
pub fn parse_hex_rgba(hex: &str) -> Result<ColorRgba, PaletteError> {
    let trimmed = hex.trim();
    let raw = trimmed
        .strip_prefix('#')
        .ok_or_else(|| PaletteError::InvalidHex(trimmed.to_owned()))?;
    if !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PaletteError::InvalidHex(trimmed.to_owned()));
    }
    let parse_byte = |pair: &str| {
        u8::from_str_radix(pair, 16).map_err(|_| PaletteError::InvalidHex(trimmed.to_owned()))
    };
    match raw.len() {
        6 => Ok(ColorRgba::rgb(
            parse_byte(&raw[0..2])?,
            parse_byte(&raw[2..4])?,
            parse_byte(&raw[4..6])?,
        )),
        8 => Ok(ColorRgba::rgba(
            parse_byte(&raw[0..2])?,
            parse_byte(&raw[2..4])?,
            parse_byte(&raw[4..6])?,
            parse_byte(&raw[6..8])?,
        )),
        _ => Err(PaletteError::InvalidHex(trimmed.to_owned())),
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> ColorRgba {
    ColorRgba::rgb(r, g, b)
}

const fn rgba(r: u8, g: u8, b: u8, a: u8) -> ColorRgba {
    ColorRgba::rgba(r, g, b, a)
}

/// Built-in 4 Variant `#16` corporate Boring palettes + 10 Fun biome color token palettes.
#[derive(Debug, Clone)]
pub struct PaletteRegistry {
    entries: Vec<PaletteDescriptor>,
}

impl Default for PaletteRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PaletteRegistry {
    /// Constructs the canonical Variant `#16` palette registry (`4` Boring + `10` Fun color maps).
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: vec![
                // ---- 4 Corporate Boring Palettes (clean-studio) ----
                PaletteDescriptor {
                    id: "slate-dark".into(),
                    short_label: "Slate Dark".into(),
                    label: "Slate Dark".into(),
                    tag: "DEFAULT DARK".into(),
                    kind: PaletteKind::Boring,
                    tokens: default_slate_tokens(),
                },
                PaletteDescriptor {
                    id: "graphite".into(),
                    short_label: "Graphite".into(),
                    label: "Graphite".into(),
                    tag: "NEUTRAL MONO".into(),
                    kind: PaletteKind::Boring,
                    tokens: PaletteTokens {
                        bg: rgb(0x14, 0x14, 0x16),
                        panel: rgb(0x1c, 0x1c, 0x20),
                        panel_2: rgb(0x25, 0x25, 0x2b),
                        term_bg: rgb(0x11, 0x11, 0x13),
                        border: rgb(0x32, 0x32, 0x3a),
                        border_hi: rgb(0x52, 0x52, 0x5e),
                        text: rgb(0xec, 0xec, 0xef),
                        muted: rgb(0x93, 0x93, 0x9f),
                        accent: rgb(0xa1, 0xa1, 0xaa),
                        accent_2: rgb(0x71, 0x71, 0x7a),
                        ok: rgb(0x4a, 0xde, 0x80),
                        warn: rgb(0xfb, 0xbf, 0x24),
                        err: rgb(0xf8, 0x71, 0x71),
                        idle: rgb(0x71, 0x71, 0x7a),
                        surface: rgb(0x17, 0x17, 0x1b),
                        chrome: rgb(0x21, 0x21, 0x26),
                        swatch: rgb(0xa1, 0xa1, 0xaa),
                        glow: rgba(0xa1, 0xa1, 0xaa, 36),
                        border_px: 1.0,
                        shadow_dx: 0.0,
                        shadow_dy: 2.0,
                        shadow_alpha: 60,
                    },
                },
                PaletteDescriptor {
                    id: "paper-light".into(),
                    short_label: "Paper Light".into(),
                    label: "Paper Light".into(),
                    tag: "HIGH-CONTRAST".into(),
                    kind: PaletteKind::Boring,
                    tokens: PaletteTokens {
                        bg: rgb(0xf3, 0xf4, 0xf6),
                        panel: rgb(0xff, 0xff, 0xff),
                        panel_2: rgb(0xee, 0xf0, 0xf4),
                        term_bg: rgb(0xfa, 0xfb, 0xfc),
                        border: rgb(0xd0, 0xd5, 0xdd),
                        border_hi: rgb(0x98, 0xa2, 0xb3),
                        text: rgb(0x10, 0x18, 0x28),
                        muted: rgb(0x47, 0x54, 0x67),
                        accent: rgb(0x25, 0x63, 0xeb),
                        accent_2: rgb(0x02, 0x84, 0xc7),
                        ok: rgb(0x15, 0x80, 0x3d),
                        warn: rgb(0xb4, 0x53, 0x09),
                        err: rgb(0xb9, 0x1c, 0x1c),
                        idle: rgb(0x66, 0x70, 0x85),
                        surface: rgb(0xf8, 0xf9, 0xfb),
                        chrome: rgb(0xee, 0xf0, 0xf4),
                        swatch: rgb(0x25, 0x63, 0xeb),
                        glow: rgba(0x25, 0x63, 0xeb, 36),
                        border_px: 1.0,
                        shadow_dx: 0.0,
                        shadow_dy: 2.0,
                        shadow_alpha: 60,
                    },
                },
                PaletteDescriptor {
                    id: "nord-clean".into(),
                    short_label: "Nord Clean".into(),
                    label: "Nord Clean".into(),
                    tag: "ARCTIC SLATE".into(),
                    kind: PaletteKind::Boring,
                    tokens: PaletteTokens {
                        bg: rgb(0x24, 0x29, 0x33),
                        panel: rgb(0x2e, 0x34, 0x40),
                        panel_2: rgb(0x3b, 0x42, 0x52),
                        term_bg: rgb(0x20, 0x25, 0x2e),
                        border: rgb(0x43, 0x4c, 0x5e),
                        border_hi: rgb(0x61, 0x6e, 0x88),
                        text: rgb(0xec, 0xef, 0xf4),
                        muted: rgb(0x9a, 0xa7, 0xbd),
                        accent: rgb(0x88, 0xc0, 0xd0),
                        accent_2: rgb(0x81, 0xa1, 0xc1),
                        ok: rgb(0xa3, 0xbe, 0x8c),
                        warn: rgb(0xeb, 0xcb, 0x8b),
                        err: rgb(0xbf, 0x61, 0x6a),
                        idle: rgb(0x7b, 0x88, 0xa1),
                        surface: rgb(0x27, 0x2c, 0x36),
                        chrome: rgb(0x34, 0x3b, 0x49),
                        swatch: rgb(0x88, 0xc0, 0xd0),
                        glow: rgba(0x88, 0xc0, 0xd0, 46),
                        border_px: 1.0,
                        shadow_dx: 0.0,
                        shadow_dy: 2.0,
                        shadow_alpha: 60,
                    },
                },
                // ---- 10 Fun Biome Token Maps (zero sprite/audio assets loaded by base mux) ----
                fun_biome(FunBiomeSpec {
                    id: "ancient-temple",
                    short_label: "Temple",
                    label: "Ancient Temple",
                    tag: "TORCH + MOSS",
                    bg: rgb(0x14, 0x10, 0x0d),
                    panel: rgb(0x1f, 0x19, 0x15),
                    panel_2: rgb(0x2a, 0x21, 0x1b),
                    term_bg: rgb(0x11, 0x0d, 0x0a),
                    border: rgb(0x63, 0x4d, 0x39),
                    border_hi: rgb(0xa3, 0x7f, 0x59),
                    text: rgb(0xf6, 0xee, 0xdc),
                    muted: rgb(0xb8, 0xa3, 0x8b),
                    accent: rgb(0xff, 0x9f, 0x1c),
                    accent_2: rgb(0x84, 0xcc, 0x16),
                    ok: rgb(0x84, 0xcc, 0x16),
                    warn: rgb(0xff, 0x9f, 0x1c),
                    idle: rgb(0x9c, 0x8f, 0x80),
                    glow: rgba(0xff, 0x9f, 0x1c, 122),
                    border_px: 2.0,
                }),
                fun_biome(FunBiomeSpec {
                    id: "space",
                    short_label: "Space",
                    label: "Space",
                    tag: "PCB + LEDS",
                    bg: rgb(0x07, 0x0b, 0x14),
                    panel: rgb(0x0e, 0x17, 0x26),
                    panel_2: rgb(0x16, 0x22, 0x38),
                    term_bg: rgb(0x06, 0x0a, 0x12),
                    border: rgb(0x2a, 0x43, 0x65),
                    border_hi: rgb(0x38, 0xbd, 0xf8),
                    text: rgb(0xe2, 0xf1, 0xff),
                    muted: rgb(0x84, 0xa5, 0xc7),
                    accent: rgb(0x38, 0xbd, 0xf8),
                    accent_2: rgb(0xf5, 0x9e, 0x0b),
                    ok: rgb(0x22, 0xd3, 0xee),
                    warn: rgb(0xfb, 0xbf, 0x24),
                    idle: rgb(0x64, 0x74, 0x8b),
                    glow: rgba(0x38, 0xbd, 0xf8, 133),
                    border_px: 2.0,
                }),
                fun_biome(FunBiomeSpec {
                    id: "christmas",
                    short_label: "Xmas",
                    label: "Christmas",
                    tag: "SNOW + PINE",
                    bg: rgb(0x12, 0x17, 0x14),
                    panel: rgb(0x24, 0x19, 0x14),
                    panel_2: rgb(0x31, 0x21, 0x19),
                    term_bg: rgb(0x12, 0x0e, 0x0c),
                    border: rgb(0x6b, 0x44, 0x2e),
                    border_hi: rgb(0xa1, 0x66, 0x43),
                    text: rgb(0xfd, 0xf6, 0xec),
                    muted: rgb(0xc8, 0xad, 0x98),
                    accent: rgb(0xf8, 0x71, 0x71),
                    accent_2: rgb(0x4a, 0xde, 0x80),
                    ok: rgb(0x4a, 0xde, 0x80),
                    warn: rgb(0xfb, 0xbf, 0x24),
                    idle: rgb(0x94, 0xa3, 0xb8),
                    glow: rgba(0xf8, 0x71, 0x71, 122),
                    border_px: 2.0,
                }),
                fun_biome(FunBiomeSpec {
                    id: "cozy-studio",
                    short_label: "Studio",
                    label: "Cozy Studio",
                    tag: "PEGBOARD",
                    bg: rgb(0x17, 0x14, 0x12),
                    panel: rgb(0x23, 0x1f, 0x1c),
                    panel_2: rgb(0x2d, 0x28, 0x24),
                    term_bg: rgb(0x14, 0x12, 0x10),
                    border: rgb(0x57, 0x4e, 0x46),
                    border_hi: rgb(0xd9, 0xa0, 0x5b),
                    text: rgb(0xf7, 0xf0, 0xe6),
                    muted: rgb(0xb5, 0xa7, 0x98),
                    accent: rgb(0xf5, 0x9e, 0x0b),
                    accent_2: rgb(0xfb, 0xbf, 0x24),
                    ok: rgb(0x86, 0xef, 0xac),
                    warn: rgb(0xf5, 0x9e, 0x0b),
                    idle: rgb(0xa8, 0xa2, 0x9e),
                    glow: rgba(0xf5, 0x9e, 0x0b, 115),
                    border_px: 2.0,
                }),
                fun_biome(FunBiomeSpec {
                    id: "deep-ocean",
                    short_label: "Ocean",
                    label: "Deep Ocean",
                    tag: "KELP + SONAR",
                    bg: rgb(0x04, 0x13, 0x1a),
                    panel: rgb(0x08, 0x20, 0x2c),
                    panel_2: rgb(0x0d, 0x2c, 0x3b),
                    term_bg: rgb(0x04, 0x10, 0x16),
                    border: rgb(0x15, 0x5e, 0x75),
                    border_hi: rgb(0x2d, 0xd4, 0xbf),
                    text: rgb(0xe6, 0xff, 0xfd),
                    muted: rgb(0x7d, 0xd3, 0xcf),
                    accent: rgb(0x2d, 0xd4, 0xbf),
                    accent_2: rgb(0x38, 0xbd, 0xf8),
                    ok: rgb(0x2d, 0xd4, 0xbf),
                    warn: rgb(0xfb, 0x71, 0x85),
                    idle: rgb(0x64, 0x87, 0x94),
                    glow: rgba(0x2d, 0xd4, 0xbf, 133),
                    border_px: 2.0,
                }),
                fun_biome(FunBiomeSpec {
                    id: "sakura-shrine",
                    short_label: "Sakura",
                    label: "Sakura Shrine",
                    tag: "SHOJI + LANTERN",
                    bg: rgb(0x17, 0x0d, 0x12),
                    panel: rgb(0x24, 0x14, 0x1b),
                    panel_2: rgb(0x31, 0x1a, 0x24),
                    term_bg: rgb(0x14, 0x0b, 0x0f),
                    border: rgb(0x7f, 0x29, 0x43),
                    border_hi: rgb(0xf4, 0x72, 0xb6),
                    text: rgb(0xff, 0xf1, 0xf5),
                    muted: rgb(0xd6, 0xa4, 0xb4),
                    accent: rgb(0xf4, 0x72, 0xb6),
                    accent_2: rgb(0xfb, 0x71, 0x85),
                    ok: rgb(0xf9, 0xa8, 0xd4),
                    warn: rgb(0xfb, 0xbf, 0x24),
                    idle: rgb(0x9e, 0x76, 0x84),
                    glow: rgba(0xf4, 0x72, 0xb6, 133),
                    border_px: 2.0,
                }),
                fun_biome(FunBiomeSpec {
                    id: "cyber-arcade",
                    short_label: "Arcade",
                    label: "Cyber Arcade",
                    tag: "CRT + NEON",
                    bg: rgb(0x0b, 0x06, 0x14),
                    panel: rgb(0x15, 0x0c, 0x26),
                    panel_2: rgb(0x20, 0x12, 0x38),
                    term_bg: rgb(0x08, 0x04, 0x10),
                    border: rgb(0x6d, 0x28, 0xd9),
                    border_hi: rgb(0xe8, 0x79, 0xf9),
                    text: rgb(0xf5, 0xf3, 0xff),
                    muted: rgb(0xb7, 0x9c, 0xed),
                    accent: rgb(0xe8, 0x79, 0xf9),
                    accent_2: rgb(0x22, 0xd3, 0xee),
                    ok: rgb(0xa3, 0xe6, 0x35),
                    warn: rgb(0xfd, 0xe0, 0x47),
                    idle: rgb(0x7c, 0x6c, 0xa6),
                    glow: rgba(0xe8, 0x79, 0xf9, 140),
                    border_px: 3.0,
                }),
                fun_biome(FunBiomeSpec {
                    id: "enchanted-forest",
                    short_label: "Forest",
                    label: "Enchanted Forest",
                    tag: "SHROOMS + SPORE",
                    bg: rgb(0x0b, 0x13, 0x0e),
                    panel: rgb(0x15, 0x21, 0x18),
                    panel_2: rgb(0x1d, 0x2e, 0x22),
                    term_bg: rgb(0x09, 0x10, 0x0b),
                    border: rgb(0x4d, 0x6b, 0x3c),
                    border_hi: rgb(0xa3, 0xe6, 0x35),
                    text: rgb(0xef, 0xfa, 0xe9),
                    muted: rgb(0x9e, 0xb8, 0x96),
                    accent: rgb(0xa3, 0xe6, 0x35),
                    accent_2: rgb(0xc0, 0x84, 0xfc),
                    ok: rgb(0x4a, 0xde, 0x80),
                    warn: rgb(0xfd, 0xe0, 0x47),
                    idle: rgb(0x76, 0x8c, 0x72),
                    glow: rgba(0xa3, 0xe6, 0x35, 128),
                    border_px: 2.0,
                }),
                fun_biome(FunBiomeSpec {
                    id: "fourth-of-july",
                    short_label: "July 4th",
                    label: "4th of July",
                    tag: "FIREWORKS + BUNTING",
                    bg: rgb(0x0b, 0x11, 0x24),
                    panel: rgb(0x13, 0x1c, 0x38),
                    panel_2: rgb(0x1b, 0x27, 0x4d),
                    term_bg: rgb(0x08, 0x0d, 0x1c),
                    border: rgb(0x33, 0x4e, 0x8c),
                    border_hi: rgb(0x60, 0xa5, 0xfa),
                    text: rgb(0xf1, 0xf5, 0xff),
                    muted: rgb(0x9d, 0xb4, 0xe0),
                    accent: rgb(0xf4, 0x3f, 0x5e),
                    accent_2: rgb(0xfb, 0xbf, 0x24),
                    ok: rgb(0x60, 0xa5, 0xfa),
                    warn: rgb(0xfb, 0xbf, 0x24),
                    idle: rgb(0x6b, 0x7f, 0xa8),
                    glow: rgba(0xf4, 0x3f, 0x5e, 133),
                    border_px: 2.0,
                }),
                fun_biome(FunBiomeSpec {
                    id: "halloween",
                    short_label: "Spooky",
                    label: "Halloween",
                    tag: "PUMPKINS + BATS",
                    bg: rgb(0x12, 0x0c, 0x1a),
                    panel: rgb(0x1d, 0x13, 0x2b),
                    panel_2: rgb(0x28, 0x1a, 0x3b),
                    term_bg: rgb(0x0d, 0x08, 0x14),
                    border: rgb(0x5b, 0x2d, 0x7a),
                    border_hi: rgb(0xfb, 0x92, 0x3c),
                    text: rgb(0xfb, 0xf4, 0xff),
                    muted: rgb(0xbb, 0xa0, 0xcf),
                    accent: rgb(0xfb, 0x92, 0x3c),
                    accent_2: rgb(0xa3, 0xe6, 0x35),
                    ok: rgb(0xa3, 0xe6, 0x35),
                    warn: rgb(0xfb, 0x92, 0x3c),
                    idle: rgb(0x87, 0x6f, 0x9e),
                    glow: rgba(0xfb, 0x92, 0x3c, 138),
                    border_px: 2.0,
                }),
            ],
        }
    }

    #[must_use]
    pub fn boring_palettes(&self) -> Vec<&PaletteDescriptor> {
        self.entries
            .iter()
            .filter(|e| e.kind == PaletteKind::Boring)
            .collect()
    }

    #[must_use]
    pub fn fun_biomes(&self) -> Vec<&PaletteDescriptor> {
        self.entries
            .iter()
            .filter(|e| e.kind == PaletteKind::Fun)
            .collect()
    }

    #[must_use]
    pub fn get(&self, kind: PaletteKind, id: &str) -> Option<&PaletteDescriptor> {
        self.entries.iter().find(|e| e.kind == kind && e.id == id)
    }

    /// Base `owo-mux` never loads Fun sprites, biome sheets, or audio files on disk.
    #[must_use]
    pub const fn loaded_fun_asset_count(&self, _mode: DisplayMode) -> usize {
        0
    }

    /// Resolves the active theme respecting the `owo-buddy` gate (`resolve_display_mode`).
    #[must_use]
    pub fn resolve(
        &self,
        requested_mode: DisplayMode,
        boring_palette_id: &str,
        fun_biome_id: &str,
        buddy_installed: bool,
    ) -> ResolvedTheme {
        let effective = resolve_display_mode(requested_mode, buddy_installed);
        let (kind, requested_id, fallback_id, skin) = match effective {
            DisplayMode::Boring => (
                PaletteKind::Boring,
                boring_palette_id,
                DEFAULT_BORING_PALETTE,
                DEFAULT_BORING_SKIN,
            ),
            DisplayMode::Fun => (
                PaletteKind::Fun,
                fun_biome_id,
                DEFAULT_FUN_BIOME,
                DEFAULT_FUN_SKIN,
            ),
        };
        let desc = self
            .get(kind, requested_id)
            .or_else(|| self.get(kind, fallback_id))
            .or_else(|| self.entries.first());
        let (palette_id, short_label, label, tokens) = match desc {
            Some(d) => (
                d.id.clone(),
                d.short_label.clone(),
                d.label.clone(),
                d.tokens,
            ),
            None => (
                DEFAULT_BORING_PALETTE.to_owned(),
                "Slate Dark".to_owned(),
                "Slate Dark".to_owned(),
                default_slate_tokens(),
            ),
        };
        ResolvedTheme {
            mode: effective,
            skin: skin.to_owned(),
            palette_id,
            short_label,
            label,
            tokens,
            fun_assets_loaded: self.loaded_fun_asset_count(effective),
        }
    }

    /// Steps cyclically through Boring palettes (`delta = -1` prev, `+1` next).
    #[must_use]
    pub fn step_boring_palette(&self, current: &str, delta: isize) -> String {
        step_in_slice(&self.boring_palettes(), current, delta, DEFAULT_BORING_PALETTE)
    }

    /// Steps cyclically through Fun biome token maps (`delta = -1` prev, `+1` next).
    #[must_use]
    pub fn step_fun_biome(&self, current: &str, delta: isize) -> String {
        step_in_slice(&self.fun_biomes(), current, delta, DEFAULT_FUN_BIOME)
    }

    /// Registers a static custom Boring palette from `~/.owo/global/palettes/*.json`
    /// without touching `owod` or loading any Fun assets.
    pub fn register_custom_boring_json(&mut self, raw_json: &str) -> Result<String, PaletteError> {
        let val: Value = serde_json::from_str(raw_json)
            .map_err(|e| PaletteError::InvalidJson(e.to_string()))?;
        let obj = val
            .as_object()
            .ok_or_else(|| PaletteError::InvalidJson("palette root must be a JSON object".into()))?;
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(PaletteError::MissingField("id"))?
            .to_owned();
        let label = obj
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_owned();
        let tag = obj
            .get("tag")
            .and_then(Value::as_str)
            .unwrap_or("CUSTOM BORING")
            .to_owned();
        let tokens_obj = obj
            .get("tokens")
            .and_then(Value::as_object)
            .unwrap_or(obj);

        let base = default_slate_tokens();
        let read_opt = |key: &str, fallback: ColorRgba| -> Result<ColorRgba, PaletteError> {
            match tokens_obj.get(key).and_then(Value::as_str) {
                Some(hex) => parse_hex_rgba(hex),
                None => Ok(fallback),
            }
        };
        let bg = parse_hex_rgba(
            tokens_obj
                .get("bg")
                .and_then(Value::as_str)
                .ok_or(PaletteError::MissingField("bg"))?,
        )?;
        let panel = parse_hex_rgba(
            tokens_obj
                .get("panel")
                .and_then(Value::as_str)
                .ok_or(PaletteError::MissingField("panel"))?,
        )?;
        let accent = parse_hex_rgba(
            tokens_obj
                .get("accent")
                .and_then(Value::as_str)
                .ok_or(PaletteError::MissingField("accent"))?,
        )?;

        let tokens = PaletteTokens {
            bg,
            panel,
            panel_2: read_opt("panel_2", panel)?,
            term_bg: read_opt("term_bg", bg)?,
            border: read_opt("border", base.border)?,
            border_hi: read_opt("border_hi", base.border_hi)?,
            text: read_opt("text", base.text)?,
            muted: read_opt("muted", base.muted)?,
            accent,
            accent_2: read_opt("accent_2", accent)?,
            ok: read_opt("ok", base.ok)?,
            warn: read_opt("warn", base.warn)?,
            err: read_opt("err", base.err)?,
            idle: read_opt("idle", base.idle)?,
            surface: read_opt("surface", bg)?,
            chrome: read_opt("chrome", panel)?,
            swatch: read_opt("swatch", accent)?,
            glow: read_opt("glow", base.glow)?,
            border_px: base.border_px,
            shadow_dx: base.shadow_dx,
            shadow_dy: base.shadow_dy,
            shadow_alpha: base.shadow_alpha,
        };

        let descriptor = PaletteDescriptor {
            id: id.clone(),
            short_label: label.clone(),
            label,
            tag,
            kind: PaletteKind::Boring,
            tokens,
        };
        self.register_descriptor(descriptor);
        Ok(id)
    }

    /// Registers or replaces an open-slug Boring palette or Fun biome color token descriptor
    /// (enables Wave 5 `#11` custom biome packs without editing `palette.rs`).
    pub fn register_descriptor(&mut self, descriptor: PaletteDescriptor) {
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.kind == descriptor.kind && e.id == descriptor.id)
        {
            *existing = descriptor;
        } else {
            self.entries.push(descriptor);
        }
    }
}

fn step_in_slice(
    list: &[&PaletteDescriptor],
    current: &str,
    delta: isize,
    fallback: &str,
) -> String {
    if list.is_empty() {
        return fallback.to_owned();
    }
    let len = list.len() as i128;
    let idx = list.iter().position(|p| p.id == current).unwrap_or(0) as i128;
    let shifted = (idx + i128::from(delta as i64)).rem_euclid(len) as usize;
    list[shifted].id.clone()
}

struct FunBiomeSpec<'a> {
    id: &'a str,
    short_label: &'a str,
    label: &'a str,
    tag: &'a str,
    bg: ColorRgba,
    panel: ColorRgba,
    panel_2: ColorRgba,
    term_bg: ColorRgba,
    border: ColorRgba,
    border_hi: ColorRgba,
    text: ColorRgba,
    muted: ColorRgba,
    accent: ColorRgba,
    accent_2: ColorRgba,
    ok: ColorRgba,
    warn: ColorRgba,
    idle: ColorRgba,
    glow: ColorRgba,
    border_px: f64,
}

fn fun_biome(spec: FunBiomeSpec<'_>) -> PaletteDescriptor {
    PaletteDescriptor {
        id: spec.id.to_owned(),
        short_label: spec.short_label.to_owned(),
        label: spec.label.to_owned(),
        tag: spec.tag.to_owned(),
        kind: PaletteKind::Fun,
        tokens: PaletteTokens {
            bg: spec.bg,
            panel: spec.panel,
            panel_2: spec.panel_2,
            term_bg: spec.term_bg,
            border: spec.border,
            border_hi: spec.border_hi,
            text: spec.text,
            muted: spec.muted,
            accent: spec.accent,
            accent_2: spec.accent_2,
            ok: spec.ok,
            warn: spec.warn,
            err: rgb(0xf8, 0x71, 0x71),
            idle: spec.idle,
            surface: spec.bg,
            chrome: spec.panel_2,
            swatch: spec.accent,
            glow: spec.glow,
            border_px: spec.border_px,
            shadow_dx: 4.0,
            shadow_dy: 4.0,
            shadow_alpha: 140,
        },
    }
}

/// Default `slate-dark` corporate Boring token set.
#[must_use]
pub const fn default_slate_tokens() -> PaletteTokens {
    PaletteTokens {
        bg: rgb(0x0f, 0x11, 0x17),
        panel: rgb(0x16, 0x19, 0x22),
        panel_2: rgb(0x1e, 0x22, 0x2e),
        term_bg: rgb(0x0c, 0x0e, 0x13),
        border: rgb(0x2b, 0x32, 0x42),
        border_hi: rgb(0x42, 0x4d, 0x66),
        text: rgb(0xe6, 0xea, 0xf2),
        muted: rgb(0x8b, 0x95, 0xa8),
        accent: rgb(0x5b, 0x8d, 0xef),
        accent_2: rgb(0x38, 0xbd, 0xf8),
        ok: rgb(0x34, 0xd3, 0x99),
        warn: rgb(0xf5, 0x9e, 0x0b),
        err: rgb(0xf8, 0x71, 0x71),
        idle: rgb(0x6b, 0x72, 0x80),
        surface: rgb(0x12, 0x15, 0x1d),
        chrome: rgb(0x1a, 0x1e, 0x29),
        swatch: rgb(0x5b, 0x8d, 0xef),
        glow: rgba(0x5b, 0x8d, 0xef, 46),
        border_px: 1.0,
        shadow_dx: 0.0,
        shadow_dy: 2.0,
        shadow_alpha: 60,
    }
}
