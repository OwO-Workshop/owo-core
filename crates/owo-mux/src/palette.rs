//! Variant `#16` unified biome palette registry (`CHARTER.md` §5).
//!
//! Ships the 4 built-in minimal clean-studio packs (`slate-dark` default, `graphite`,
//! `paper-light`, `nord-clean`) with `chrome_style = ChromeStyle::Minimal` and
//! `show_habitat = false`. Pixel biome packs (and custom minimal packs) are loaded at
//! runtime from `$OWO_HOME/packs/` via [`crate::pack_loader`].

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::headless::{DEFAULT_BORING_SKIN, DEFAULT_FUN_SKIN};
use crate::render_target::ColorRgba;
use crate::ChromeStyle;

/// Default unified biome ID matching Variant `#16` (`clean-studio` / `slate-dark`).
pub const DEFAULT_BIOME: &str = "slate-dark";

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

/// Metadata + color tokens for a single registered biome (minimal or pixel).
#[derive(Debug, Clone, PartialEq)]
pub struct PaletteDescriptor {
    pub id: String,
    pub short_label: String,
    pub label: String,
    pub tag: String,
    pub chrome_style: ChromeStyle,
    pub show_habitat: bool,
    pub tokens: PaletteTokens,
}

/// Resolved active theme passed into pure shell scene builders.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTheme {
    pub chrome_style: ChromeStyle,
    pub show_habitat: bool,
    pub skin: String,
    pub palette_id: String,
    pub short_label: String,
    pub label: String,
    pub tokens: PaletteTokens,
    /// Number of embedded Fun sprite/biome/audio assets compiled into base `owo-mux` (always `0`).
    pub fun_assets_loaded: usize,
}

impl ResolvedTheme {
    /// Returns `true` when this biome uses pixel chrome (`ChromeStyle::Pixel`).
    #[must_use]
    pub const fn is_pixel(&self) -> bool {
        matches!(self.chrome_style, ChromeStyle::Pixel)
    }
}

/// Errors returned when parsing custom minimal palette JSON files.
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

/// Unified biome registry holding the 4 built-in minimal packs plus any runtime-loaded packs.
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
    /// Constructs the Variant `#16` biome registry:
    /// - Always includes the 4 minimal packs (`slate-dark`, `graphite`, `paper-light`, `nord-clean`).
    /// - Ships ZERO hardcoded pixel biomes; runtime biome packs are loaded from `$OWO_HOME/packs/`.
    #[must_use]
    pub fn new() -> Self {
        let entries = vec![
            PaletteDescriptor {
                id: "slate-dark".into(),
                short_label: "Slate Dark".into(),
                label: "Slate Dark".into(),
                tag: "DEFAULT DARK".into(),
                chrome_style: ChromeStyle::Minimal,
                show_habitat: false,
                tokens: default_slate_tokens(),
            },
            PaletteDescriptor {
                id: "graphite".into(),
                short_label: "Graphite".into(),
                label: "Graphite".into(),
                tag: "NEUTRAL MONO".into(),
                chrome_style: ChromeStyle::Minimal,
                show_habitat: false,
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
                chrome_style: ChromeStyle::Minimal,
                show_habitat: false,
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
                chrome_style: ChromeStyle::Minimal,
                show_habitat: false,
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
        ];
        Self { entries }
    }

    /// Returns all registered biomes in unified picker order: built-in minimal packs first,
    /// followed by custom minimal packs and sorted pixel biomes.
    #[must_use]
    pub fn all_biomes(&self) -> Vec<&PaletteDescriptor> {
        let mut minimal: Vec<&PaletteDescriptor> = self
            .entries
            .iter()
            .filter(|e| e.chrome_style == ChromeStyle::Minimal)
            .collect();
        let mut pixel: Vec<&PaletteDescriptor> = self
            .entries
            .iter()
            .filter(|e| e.chrome_style == ChromeStyle::Pixel)
            .collect();
        pixel.sort_by(|a, b| a.id.cmp(&b.id));
        minimal.extend(pixel);
        minimal
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&PaletteDescriptor> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Resolves `biome_id` from the unified registry.
    ///
    /// When `biome_id` is missing or not loaded from a valid runtime pack, logs an error once
    /// per missing ID and fails closed to [`DEFAULT_BIOME`] (`slate-dark`, `ChromeStyle::Minimal`,
    /// `show_habitat = false`).
    #[must_use]
    pub fn resolve(&self, biome_id: &str) -> ResolvedTheme {
        let desc = if let Some(found) = self.get(biome_id) {
            Some(found)
        } else {
            if !biome_id.is_empty() && biome_id != DEFAULT_BIOME {
                log_missing_biome_once(biome_id);
            }
            self.get(DEFAULT_BIOME).or_else(|| self.entries.first())
        };
        let (chrome_style, show_habitat, palette_id, short_label, label, tokens) = match desc {
            Some(d) => (
                d.chrome_style,
                d.show_habitat,
                d.id.clone(),
                d.short_label.clone(),
                d.label.clone(),
                d.tokens,
            ),
            None => (
                ChromeStyle::Minimal,
                false,
                DEFAULT_BIOME.to_owned(),
                "Slate Dark".to_owned(),
                "Slate Dark".to_owned(),
                default_slate_tokens(),
            ),
        };
        let skin = match chrome_style {
            ChromeStyle::Minimal => DEFAULT_BORING_SKIN,
            ChromeStyle::Pixel => DEFAULT_FUN_SKIN,
        };
        ResolvedTheme {
            chrome_style,
            show_habitat,
            skin: skin.to_owned(),
            palette_id,
            short_label,
            label,
            tokens,
            fun_assets_loaded: 0,
        }
    }

    /// Steps cyclically through all registered biomes (`delta = -1` prev, `+1` next).
    #[must_use]
    pub fn step_biome(&self, current: &str, delta: isize) -> String {
        step_in_slice(&self.all_biomes(), current, delta, DEFAULT_BIOME)
    }

    /// Registers a static custom minimal palette from `~/.owo/global/palettes/*.json`
    /// without touching `owod` or loading any pixel assets.
    pub fn register_custom_boring_json(&mut self, raw_json: &str) -> Result<String, PaletteError> {
        let val: Value =
            serde_json::from_str(raw_json).map_err(|e| PaletteError::InvalidJson(e.to_string()))?;
        let obj = val.as_object().ok_or_else(|| {
            PaletteError::InvalidJson("palette root must be a JSON object".into())
        })?;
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
            .unwrap_or("CUSTOM MINIMAL")
            .to_owned();
        let tokens_obj = obj.get("tokens").and_then(Value::as_object).unwrap_or(obj);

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
            chrome_style: ChromeStyle::Minimal,
            show_habitat: false,
            tokens,
        };
        self.register_descriptor(descriptor);
        Ok(id)
    }

    /// Registers or replaces an open-slug biome descriptor in the unified registry.
    pub fn register_descriptor(&mut self, descriptor: PaletteDescriptor) {
        if let Some(existing) = self.entries.iter_mut().find(|e| e.id == descriptor.id) {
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

fn log_missing_biome_once(biome_id: &str) {
    static LOGGED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let set = LOGGED.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut guard) = set.lock() {
        if guard.insert(biome_id.to_owned()) {
            eprintln!(
                "owo-mux: biome pack '{biome_id}' is missing or invalid; falling back to '{DEFAULT_BIOME}'"
            );
        }
    }
}

/// Default `slate-dark` minimal clean-studio token set.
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
