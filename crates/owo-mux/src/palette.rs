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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
}

/// Metadata + color tokens for a single registered palette or biome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteDescriptor {
    pub id: String,
    pub label: String,
    pub tag: String,
    pub kind: PaletteKind,
    pub tokens: PaletteTokens,
}

/// Resolved active theme passed into pure shell scene builders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTheme {
    pub mode: DisplayMode,
    pub skin: String,
    pub palette_id: String,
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
                    label: "Slate Dark".into(),
                    tag: "DEFAULT DARK".into(),
                    kind: PaletteKind::Boring,
                    tokens: PaletteTokens {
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
                    },
                },
                PaletteDescriptor {
                    id: "graphite".into(),
                    label: "Graphite".into(),
                    tag: "MONOCHROME".into(),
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
                    },
                },
                PaletteDescriptor {
                    id: "paper-light".into(),
                    label: "Paper Light".into(),
                    tag: "HIGH-CONTRAST LIGHT".into(),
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
                    },
                },
                PaletteDescriptor {
                    id: "nord-clean".into(),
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
                    },
                },
                // ---- 10 Fun Biome Token Maps (zero sprite/audio assets loaded by base mux) ----
                fun_biome(
                    "ancient-temple",
                    "Ancient Temple",
                    "TORCHLIT STONE",
                    rgb(0x14, 0x10, 0x0d),
                    rgb(0x1f, 0x19, 0x15),
                    rgb(0x2a, 0x21, 0x1b),
                    rgb(0x11, 0x0d, 0x0a),
                    rgb(0x63, 0x4d, 0x39),
                    rgb(0xa3, 0x7f, 0x59),
                    rgb(0xf6, 0xee, 0xdc),
                    rgb(0xb8, 0xa3, 0x8b),
                    rgb(0xff, 0x9f, 0x1c),
                    rgb(0x84, 0xcc, 0x16),
                ),
                fun_biome(
                    "space",
                    "Space",
                    "ORBITAL DECK",
                    rgb(0x07, 0x0b, 0x14),
                    rgb(0x0e, 0x17, 0x26),
                    rgb(0x16, 0x22, 0x38),
                    rgb(0x06, 0x0a, 0x12),
                    rgb(0x2a, 0x43, 0x65),
                    rgb(0x38, 0xbd, 0xf8),
                    rgb(0xe2, 0xf1, 0xff),
                    rgb(0x84, 0xa5, 0xc7),
                    rgb(0x38, 0xbd, 0xf8),
                    rgb(0xf5, 0x9e, 0x0b),
                ),
                fun_biome(
                    "christmas",
                    "Christmas",
                    "WINTER CABIN",
                    rgb(0x12, 0x17, 0x14),
                    rgb(0x24, 0x19, 0x14),
                    rgb(0x31, 0x21, 0x19),
                    rgb(0x12, 0x0e, 0x0c),
                    rgb(0x6b, 0x44, 0x2e),
                    rgb(0xa1, 0x66, 0x43),
                    rgb(0xfd, 0xf6, 0xec),
                    rgb(0xc8, 0xad, 0x98),
                    rgb(0xf8, 0x71, 0x71),
                    rgb(0x4a, 0xde, 0x80),
                ),
                fun_biome(
                    "cozy-studio",
                    "Cozy Studio",
                    "WARM DESK",
                    rgb(0x17, 0x14, 0x12),
                    rgb(0x23, 0x1f, 0x1c),
                    rgb(0x2d, 0x28, 0x24),
                    rgb(0x14, 0x12, 0x10),
                    rgb(0x57, 0x4e, 0x46),
                    rgb(0xd9, 0xa0, 0x5b),
                    rgb(0xf7, 0xf0, 0xe6),
                    rgb(0xb5, 0xa7, 0x98),
                    rgb(0xf5, 0x9e, 0x0b),
                    rgb(0xfb, 0xbf, 0x24),
                ),
                fun_biome(
                    "deep-ocean",
                    "Deep Ocean",
                    "ABYSSAL SONAR",
                    rgb(0x04, 0x13, 0x1a),
                    rgb(0x08, 0x20, 0x2c),
                    rgb(0x0d, 0x2c, 0x3b),
                    rgb(0x04, 0x10, 0x16),
                    rgb(0x15, 0x5e, 0x75),
                    rgb(0x2d, 0xd4, 0xbf),
                    rgb(0xe6, 0xff, 0xfd),
                    rgb(0x7d, 0xd3, 0xcf),
                    rgb(0x2d, 0xd4, 0xbf),
                    rgb(0x38, 0xbd, 0xf8),
                ),
                fun_biome(
                    "sakura-shrine",
                    "Sakura Shrine",
                    "SPRING LANTERN",
                    rgb(0x17, 0x0d, 0x12),
                    rgb(0x24, 0x14, 0x1b),
                    rgb(0x31, 0x1a, 0x24),
                    rgb(0x14, 0x0b, 0x0f),
                    rgb(0x7f, 0x29, 0x43),
                    rgb(0xf4, 0x72, 0xb6),
                    rgb(0xff, 0xf1, 0xf5),
                    rgb(0xd6, 0xa4, 0xb4),
                    rgb(0xf4, 0x72, 0xb6),
                    rgb(0xfb, 0x71, 0x85),
                ),
                fun_biome(
                    "cyber-arcade",
                    "Cyber Arcade",
                    "NEON CRT",
                    rgb(0x0b, 0x06, 0x14),
                    rgb(0x15, 0x0c, 0x26),
                    rgb(0x20, 0x12, 0x38),
                    rgb(0x08, 0x04, 0x10),
                    rgb(0x6d, 0x28, 0xd9),
                    rgb(0xe8, 0x79, 0xf9),
                    rgb(0xf5, 0xf3, 0xff),
                    rgb(0xb7, 0x9c, 0xed),
                    rgb(0xe8, 0x79, 0xf9),
                    rgb(0x22, 0xd3, 0xee),
                ),
                fun_biome(
                    "enchanted-forest",
                    "Enchanted Forest",
                    "MOSSY GROVE",
                    rgb(0x0b, 0x13, 0x0e),
                    rgb(0x15, 0x21, 0x18),
                    rgb(0x1d, 0x2e, 0x22),
                    rgb(0x09, 0x10, 0x0b),
                    rgb(0x4d, 0x6b, 0x3c),
                    rgb(0xa3, 0xe6, 0x35),
                    rgb(0xef, 0xfa, 0xe9),
                    rgb(0x9e, 0xb8, 0x96),
                    rgb(0xa3, 0xe6, 0x35),
                    rgb(0xc0, 0x84, 0xfc),
                ),
                fun_biome(
                    "fourth-of-july",
                    "4th of July",
                    "STARLIGHT",
                    rgb(0x0b, 0x11, 0x24),
                    rgb(0x13, 0x1c, 0x38),
                    rgb(0x1b, 0x27, 0x4d),
                    rgb(0x08, 0x0d, 0x1c),
                    rgb(0x33, 0x4e, 0x8c),
                    rgb(0x60, 0xa5, 0xfa),
                    rgb(0xf1, 0xf5, 0xff),
                    rgb(0x9d, 0xb4, 0xe0),
                    rgb(0xf4, 0x3f, 0x5e),
                    rgb(0xfb, 0xbf, 0x24),
                ),
                fun_biome(
                    "halloween",
                    "Halloween",
                    "AUTUMN LANTERN",
                    rgb(0x12, 0x0c, 0x1a),
                    rgb(0x1d, 0x13, 0x2b),
                    rgb(0x28, 0x1a, 0x3b),
                    rgb(0x0d, 0x08, 0x14),
                    rgb(0x5b, 0x2d, 0x7a),
                    rgb(0xfb, 0x92, 0x3c),
                    rgb(0xfb, 0xf4, 0xff),
                    rgb(0xbb, 0xa0, 0xcf),
                    rgb(0xfb, 0x92, 0x3c),
                    rgb(0xa3, 0xe6, 0x35),
                ),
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
        let (palette_id, label, tokens) = match desc {
            Some(d) => (d.id.clone(), d.label.clone(), d.tokens),
            None => (
                DEFAULT_BORING_PALETTE.to_owned(),
                "Slate Dark".to_owned(),
                default_slate_tokens(),
            ),
        };
        ResolvedTheme {
            mode: effective,
            skin: skin.to_owned(),
            palette_id,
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
        };

        let descriptor = PaletteDescriptor {
            id: id.clone(),
            label,
            tag,
            kind: PaletteKind::Boring,
            tokens,
        };
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.kind == PaletteKind::Boring && e.id == id)
        {
            *existing = descriptor;
        } else {
            self.entries.push(descriptor);
        }
        Ok(id)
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
    let len = list.len();
    let idx = list.iter().position(|p| p.id == current).unwrap_or(0);
    let shifted = (idx as isize + delta).rem_euclid(len as isize) as usize;
    list[shifted].id.clone()
}

#[allow(clippy::too_many_arguments)]
fn fun_biome(
    id: &str,
    label: &str,
    tag: &str,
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
) -> PaletteDescriptor {
    PaletteDescriptor {
        id: id.to_owned(),
        label: label.to_owned(),
        tag: tag.to_owned(),
        kind: PaletteKind::Fun,
        tokens: PaletteTokens {
            bg,
            panel,
            panel_2,
            term_bg,
            border,
            border_hi,
            text,
            muted,
            accent,
            accent_2,
            ok: accent_2,
            warn: rgb(0xfb, 0xbf, 0x24),
            err: rgb(0xf8, 0x71, 0x71),
            idle: rgb(0x94, 0xa3, 0xb8),
            surface: bg,
            chrome: panel_2,
            swatch: accent,
        },
    }
}

const fn default_slate_tokens() -> PaletteTokens {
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
    }
}
