//! Variant `#16` unified biome palette registry (`CHARTER.md` §5, `#589`).
//!
//! Derives the 5 canonical built-in minimal clean-studio packs (`slate-dark` default, `graphite`,
//! `paper-light`, `nord-clean`, `high-contrast`) directly from [`owo_packs::builtin_minimal_biomes`]
//! with `chrome_style = ChromeStyle::Minimal` and `show_habitat = false`. Runtime pixel biome packs
//! (and custom minimal packs) are loaded into instance-local [`PaletteDescriptor`]s (each carrying
//! its optional [`BiomeArtHandle`]) from `$OWO_HOME/packs/` via [`crate::pack_loader`].

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::biome_art::BiomeArtHandle;
use crate::headless::{DEFAULT_BORING_SKIN, DEFAULT_FUN_SKIN};
use crate::render_target::ColorRgba;
use crate::ChromeStyle;

/// Default unified biome ID matching Variant `#16` (`clean-studio` / `slate-dark`).
pub const DEFAULT_BIOME: &str = owo_packs::DEFAULT_BIOME_ID;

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

/// Metadata + color tokens + optional instance-local decoded artwork for a registered biome.
#[derive(Debug, Clone, PartialEq)]
pub struct PaletteDescriptor {
    pub id: String,
    pub short_label: String,
    pub label: String,
    pub tag: String,
    pub chrome_style: ChromeStyle,
    pub show_habitat: bool,
    pub tokens: PaletteTokens,
    pub biome_art: Option<BiomeArtHandle>,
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
    /// Instance-local decoded artwork handle for runtime-loaded pixel biomes (`None` for minimal).
    pub biome_art: Option<BiomeArtHandle>,
    /// Number of embedded Fun sprite/biome/audio assets compiled into base `owo-mux` (always `0`).
    pub fun_assets_loaded: usize,
}

impl ResolvedTheme {
    /// Returns `true` when this biome uses pixel chrome (`ChromeStyle::Pixel`).
    #[must_use]
    pub const fn is_pixel(&self) -> bool {
        matches!(self.chrome_style, ChromeStyle::Pixel)
    }

    /// Returns the instance-local runtime artwork handle for this biome, if loaded.
    #[must_use]
    pub fn biome_art(&self) -> Option<&BiomeArtHandle> {
        self.biome_art.as_ref()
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

const fn color_from_pack_rgba8(c: owo_packs::Rgba8) -> ColorRgba {
    ColorRgba::rgba(c.r, c.g, c.b, c.a)
}

/// Parses `#RRGGBB`, `#RRGGBBAA`, `rgb(r, g, b)`, or `rgba(r, g, b, a)` via [`owo_packs::parse_color`].
pub fn parse_color_rgba(raw: &str) -> Result<ColorRgba, PaletteError> {
    let parsed = owo_packs::parse_color("palette.color", raw)
        .map_err(|_| PaletteError::InvalidHex(raw.trim().to_owned()))?;
    let [r, g, b, a] = parsed.to_rgba8();
    Ok(ColorRgba::rgba(r, g, b, a))
}

/// Parses `#RRGGBB` or `#RRGGBBAA` into [`ColorRgba`] fail-closed via [`owo_packs::parse_color`].
pub fn parse_hex_rgba(hex: &str) -> Result<ColorRgba, PaletteError> {
    let trimmed = hex.trim();
    if !trimmed.starts_with('#') {
        return Err(PaletteError::InvalidHex(trimmed.to_owned()));
    }
    parse_color_rgba(trimmed)
}

/// Projects an [`owo_packs::ResolvedBiomePalette`] into Variant `#16` [`PaletteTokens`].
#[must_use]
pub fn palette_tokens_from_owo_packs(
    p: &owo_packs::ResolvedBiomePalette,
    chrome_style: ChromeStyle,
) -> PaletteTokens {
    let is_pixel = chrome_style == ChromeStyle::Pixel;
    let (shadow_dx, shadow_dy, shadow_alpha) = if is_pixel {
        (4.0, 4.0, 140)
    } else {
        (0.0, 2.0, 60)
    };
    PaletteTokens {
        bg: color_from_pack_rgba8(p.bg),
        panel: color_from_pack_rgba8(p.panel),
        panel_2: color_from_pack_rgba8(p.panel2),
        term_bg: color_from_pack_rgba8(p.term_bg),
        border: color_from_pack_rgba8(p.border),
        border_hi: color_from_pack_rgba8(p.border_hi),
        text: color_from_pack_rgba8(p.text),
        muted: color_from_pack_rgba8(p.muted),
        accent: color_from_pack_rgba8(p.accent),
        accent_2: color_from_pack_rgba8(p.accent2),
        ok: color_from_pack_rgba8(p.ok),
        warn: color_from_pack_rgba8(p.warn),
        err: color_from_pack_rgba8(p.err),
        idle: color_from_pack_rgba8(p.idle),
        surface: color_from_pack_rgba8(if is_pixel { p.bg } else { p.surface }),
        chrome: color_from_pack_rgba8(p.chrome),
        swatch: color_from_pack_rgba8(p.swatch),
        glow: color_from_pack_rgba8(p.glow),
        border_px: f64::from(p.border_px),
        shadow_dx,
        shadow_dy,
        shadow_alpha,
    }
}

/// Projects an [`owo_packs::BiomeDescriptor`] + optional runtime artwork into a [`PaletteDescriptor`].
#[must_use]
pub fn palette_descriptor_from_owo_packs(
    desc: &owo_packs::BiomeDescriptor,
    biome_art: Option<BiomeArtHandle>,
) -> PaletteDescriptor {
    PaletteDescriptor {
        id: desc.id.clone(),
        short_label: desc.short_label.clone(),
        label: desc.name.clone(),
        tag: desc.tag.clone(),
        chrome_style: desc.chrome_style,
        show_habitat: desc.show_habitat,
        tokens: palette_tokens_from_owo_packs(&desc.palette, desc.chrome_style),
        biome_art,
    }
}

/// Unified biome registry holding the 5 canonical minimal packs plus any runtime-loaded packs.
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
    /// Constructs the Variant `#16` biome registry directly from [`owo_packs::builtin_minimal_biomes`]:
    /// - Always includes all 5 canonical minimal packs (`slate-dark`, `graphite`, `paper-light`,
    ///   `nord-clean`, `high-contrast`).
    /// - Ships ZERO hardcoded pixel biomes; runtime biome packs are loaded from `$OWO_HOME/packs/`.
    #[must_use]
    pub fn new() -> Self {
        let entries = owo_packs::builtin_minimal_biomes()
            .iter()
            .map(|desc| palette_descriptor_from_owo_packs(desc, None))
            .collect();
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

    /// Returns the instance-local runtime artwork handle for `id`, if loaded.
    #[must_use]
    pub fn biome_art(&self, id: &str) -> Option<&BiomeArtHandle> {
        self.get(id).and_then(|d| d.biome_art.as_ref())
    }

    /// Returns `true` when `id` has runtime artwork loaded in this registry instance.
    #[must_use]
    pub fn has_runtime_biome(&self, id: &str) -> bool {
        self.biome_art(id).is_some()
    }

    /// Returns sorted IDs of all biomes with decoded runtime artwork in this registry instance.
    #[must_use]
    pub fn loaded_biome_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .entries
            .iter()
            .filter(|e| e.biome_art.is_some())
            .map(|e| e.id.clone())
            .collect();
        ids.sort();
        ids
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
        let (chrome_style, show_habitat, palette_id, short_label, label, tokens, biome_art) =
            match desc {
                Some(d) => (
                    d.chrome_style,
                    d.show_habitat,
                    d.id.clone(),
                    d.short_label.clone(),
                    d.label.clone(),
                    d.tokens,
                    d.biome_art.clone(),
                ),
                None => (
                    ChromeStyle::Minimal,
                    false,
                    DEFAULT_BIOME.to_owned(),
                    "Slate Dark".to_owned(),
                    "Slate Dark".to_owned(),
                    default_slate_tokens(),
                    None,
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
            biome_art,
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
                Some(raw) => parse_color_rgba(raw),
                None => Ok(fallback),
            }
        };
        let bg = parse_color_rgba(
            tokens_obj
                .get("bg")
                .and_then(Value::as_str)
                .ok_or(PaletteError::MissingField("bg"))?,
        )?;
        let panel = parse_color_rgba(
            tokens_obj
                .get("panel")
                .and_then(Value::as_str)
                .ok_or(PaletteError::MissingField("panel"))?,
        )?;
        let accent = parse_color_rgba(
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
            biome_art: None,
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

/// Default `slate-dark` minimal clean-studio token set resolved from [`owo_packs::default_biome_descriptor`].
#[must_use]
pub fn default_slate_tokens() -> PaletteTokens {
    let desc = owo_packs::default_biome_descriptor();
    palette_tokens_from_owo_packs(&desc.palette, desc.chrome_style)
}
