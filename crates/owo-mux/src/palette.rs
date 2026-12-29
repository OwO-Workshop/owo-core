//! Variant `#16` unified biome palette registry (`CHARTER.md` §5, `#589`, `#596`).
//!
//! Seeds Biome #1 (`minimal` / Minimal Classic, `chrome_style = ChromeStyle::Minimal`,
//! `slot_mode = SlotMode::Metrics`, `show_habitat = false`) and its 5 canonical built-in color
//! scheme presets (`slate-dark` default, `graphite`, `paper-light`, `nord-clean`, `high-contrast`)
//! directly from [`owo_packs::builtin_minimal_biome`] / [`owo_packs::builtin_color_schemes`].
//! Runtime pixel biome packs (`#2–#11` and user packs) and validated user color schemes
//! (`~/.owo/global/palettes/*.json`) are loaded into instance-local descriptors from `$OWO_HOME`.

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::biome_art::BiomeArtHandle;
use crate::headless::{DEFAULT_BORING_SKIN, DEFAULT_FUN_SKIN};
use crate::render_target::ColorRgba;
use crate::ChromeStyle;

/// Default unified biome ID matching Variant `#16` (Biome #1: `"minimal"`).
pub const DEFAULT_BIOME: &str = owo_packs::DEFAULT_BIOME_ID;

/// Default Biome #1 color scheme preset (`"slate-dark"`).
pub const DEFAULT_COLOR_SCHEME: &str = owo_packs::DEFAULT_COLOR_SCHEME_ID;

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
    pub slot_mode: owo_packs::SlotMode,
    pub show_habitat: bool,
    pub tokens: PaletteTokens,
    pub biome_art: Option<BiomeArtHandle>,
}

/// Resolved active theme passed into pure shell scene builders.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTheme {
    pub chrome_style: ChromeStyle,
    pub slot_mode: owo_packs::SlotMode,
    pub show_habitat: bool,
    pub skin: String,
    pub palette_id: String,
    pub color_scheme: Option<String>,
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

    /// Resolves consolidated per-biome presentation rules (frame chrome, rim glow, icon, status
    /// pip, props, thought) for this theme via [`crate::display_pack_store`].
    #[must_use]
    pub fn presentation(&self) -> crate::display_pack_store::BiomePresentation {
        crate::display_pack_store::biome_presentation_for_theme(self)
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
        slot_mode: desc.slot_mode,
        show_habitat: desc.show_habitat,
        tokens: palette_tokens_from_owo_packs(&desc.palette, desc.chrome_style),
        biome_art,
    }
}

/// Unified biome registry holding Biome #1 (`minimal`), its selectable color scheme presets
/// (5 canonical built-ins + validated `~/.owo/global/palettes/*.json` user presets), and any
/// runtime-loaded biome packs (`#2–#11` and user packs).
#[derive(Debug, Clone)]
pub struct PaletteRegistry {
    entries: Vec<PaletteDescriptor>,
    color_schemes: Vec<owo_packs::ColorSchemePreset>,
}

impl Default for PaletteRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PaletteRegistry {
    /// Constructs the Variant `#16` unified biome registry directly from `owo-packs`:
    /// - Biome #1 (`minimal`) with its 5 canonical built-in color scheme presets (`slate-dark`,
    ///   `graphite`, `paper-light`, `nord-clean`, `high-contrast`).
    /// - Ships ZERO hardcoded pixel biomes; runtime biome packs are loaded from `$OWO_HOME/packs/`.
    #[must_use]
    pub fn new() -> Self {
        let minimal = palette_descriptor_from_owo_packs(owo_packs::builtin_minimal_biome(), None);
        let color_schemes = owo_packs::builtin_color_schemes().to_vec();
        Self {
            entries: vec![minimal],
            color_schemes,
        }
    }

    /// Returns all registered biomes in unified picker order: Biome #1 (`minimal`) first,
    /// followed by any custom minimal biomes and sorted pixel biomes (`#2–#11`+).
    #[must_use]
    pub fn all_biomes(&self) -> Vec<&PaletteDescriptor> {
        let mut minimal: Vec<&PaletteDescriptor> = self
            .entries
            .iter()
            .filter(|e| e.chrome_style == ChromeStyle::Minimal)
            .collect();
        minimal.sort_by(|a, b| {
            let a_primary = a.id == DEFAULT_BIOME;
            let b_primary = b.id == DEFAULT_BIOME;
            b_primary.cmp(&a_primary).then_with(|| a.id.cmp(&b.id))
        });
        let mut pixel: Vec<&PaletteDescriptor> = self
            .entries
            .iter()
            .filter(|e| e.chrome_style == ChromeStyle::Pixel)
            .collect();
        pixel.sort_by(|a, b| a.id.cmp(&b.id));
        minimal.extend(pixel);
        minimal
    }

    /// Returns all Biome #1 color scheme presets (5 canonical built-ins + validated user presets).
    #[must_use]
    pub fn color_schemes(&self) -> &[owo_packs::ColorSchemePreset] {
        &self.color_schemes
    }

    /// Finds a registered Biome #1 color scheme preset by slug (case-insensitive).
    #[must_use]
    pub fn get_color_scheme(&self, id: &str) -> Option<&owo_packs::ColorSchemePreset> {
        let norm = id.trim();
        self.color_schemes
            .iter()
            .find(|s| s.id.eq_ignore_ascii_case(norm))
    }

    /// Registers or replaces a validated Biome #1 color scheme preset.
    pub fn register_color_scheme(&mut self, preset: owo_packs::ColorSchemePreset) {
        if let Some(existing) = self
            .color_schemes
            .iter_mut()
            .find(|s| s.id.eq_ignore_ascii_case(&preset.id))
        {
            *existing = preset;
        } else {
            self.color_schemes.push(preset);
        }
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&PaletteDescriptor> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Returns `true` when `id` resolves to a registered biome, a legacy Biome #1 alias
    /// (`slate-dark`, `classic`, etc.), or a registered Biome #1 custom color scheme preset.
    #[must_use]
    pub fn recognizes_biome_or_scheme(&self, id: &str) -> bool {
        self.get(id).is_some()
            || owo_packs::resolve_legacy_minimal_alias(id).is_some()
            || self.get_color_scheme(id).is_some()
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

    /// Resolves `biome_id` using the default Biome #1 color scheme when minimal.
    #[must_use]
    pub fn resolve(&self, biome_id: &str) -> ResolvedTheme {
        self.resolve_with_scheme(biome_id, None, None)
    }

    /// Resolves `(biome_id, color_scheme, custom_palette)` from the unified registry.
    ///
    /// - Biome #1 (`"minimal"`, legacy aliases like `"slate-dark"` / `"paper-light"` / `"classic"`,
    ///   or registered custom user color scheme IDs) resolves through
    ///   [`owo_packs::resolve_minimal_biome_with_scheme`] with `chrome_style = Minimal`,
    ///   `slot_mode = Metrics`, and `show_habitat = false`.
    /// - Runtime-loaded pixel/custom biome packs resolve from `self.entries` with their
    ///   instance-local [`BiomeArtHandle`].
    /// - Unknown or unloaded IDs log once and fail closed to Biome #1 (`"minimal"` + `"slate-dark"`).
    #[must_use]
    pub fn resolve_with_scheme(
        &self,
        biome_id: &str,
        color_scheme: Option<&str>,
        custom_palette: Option<&Value>,
    ) -> ResolvedTheme {
        let trimmed = biome_id.trim();

        // 1. Biome #1 (`minimal`), legacy minimal aliases (`slate-dark`, `paper-light`, `classic`, ...),
        //    or direct user color scheme slug from `~/.owo/global/palettes/*.json`.
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case(DEFAULT_BIOME)
            || owo_packs::resolve_legacy_minimal_alias(trimmed).is_some()
            || (self.get(trimmed).is_none() && self.get_color_scheme(trimmed).is_some())
        {
            let explicit_scheme = color_scheme.map(str::trim).filter(|s| !s.is_empty());
            let effective_scheme = if let Some(explicit) = explicit_scheme {
                explicit
            } else if let Some(alias_scheme) = owo_packs::resolve_legacy_minimal_alias(trimmed) {
                alias_scheme
            } else if !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case(DEFAULT_BIOME)
                && self.get_color_scheme(trimmed).is_some()
            {
                trimmed
            } else {
                DEFAULT_COLOR_SCHEME
            };

            let desc = owo_packs::resolve_minimal_biome_with_scheme(
                Some(effective_scheme),
                custom_palette,
                &self.color_schemes,
            );
            return ResolvedTheme {
                chrome_style: desc.chrome_style,
                slot_mode: desc.slot_mode,
                show_habitat: desc.show_habitat,
                skin: DEFAULT_BORING_SKIN.to_owned(),
                palette_id: desc.id,
                color_scheme: desc.color_scheme,
                short_label: desc.short_label,
                label: desc.name,
                tokens: palette_tokens_from_owo_packs(&desc.palette, desc.chrome_style),
                biome_art: None,
                fun_assets_loaded: 0,
            };
        }

        // 2. Runtime-loaded biome pack (`self.entries`).
        if let Some(d) = self.get(trimmed) {
            let skin = match d.chrome_style {
                ChromeStyle::Minimal => DEFAULT_BORING_SKIN,
                ChromeStyle::Pixel => DEFAULT_FUN_SKIN,
            };
            return ResolvedTheme {
                chrome_style: d.chrome_style,
                slot_mode: d.slot_mode,
                show_habitat: d.show_habitat,
                skin: skin.to_owned(),
                palette_id: d.id.clone(),
                color_scheme: None,
                short_label: d.short_label.clone(),
                label: d.label.clone(),
                tokens: d.tokens,
                biome_art: d.biome_art.clone(),
                fun_assets_loaded: 0,
            };
        }

        // 3. Unknown / missing runtime pack -> log once and fail closed to Biome #1 (`minimal`).
        log_missing_biome_once(trimmed);
        let desc = owo_packs::resolve_minimal_biome_with_scheme(
            color_scheme,
            custom_palette,
            &self.color_schemes,
        );
        ResolvedTheme {
            chrome_style: desc.chrome_style,
            slot_mode: desc.slot_mode,
            show_habitat: desc.show_habitat,
            skin: DEFAULT_BORING_SKIN.to_owned(),
            palette_id: desc.id,
            color_scheme: desc.color_scheme,
            short_label: desc.short_label,
            label: desc.name,
            tokens: palette_tokens_from_owo_packs(&desc.palette, desc.chrome_style),
            biome_art: None,
            fun_assets_loaded: 0,
        }
    }

    /// Steps cyclically through all registered biomes (`delta = -1` prev, `+1` next).
    #[must_use]
    pub fn step_biome(&self, current: &str, delta: isize) -> String {
        step_in_slice(&self.all_biomes(), current, delta, DEFAULT_BIOME)
    }

    /// Validates and registers a custom user color scheme JSON from `~/.owo/global/palettes/*.json`
    /// fail-closed via [`owo_packs::parse_named_custom_palette_json`] (enforcing strict CSS color
    /// syntax, zero remote URLs, and WCAG 2.1 AA contrast `>= 4.5:1`).
    pub fn register_custom_boring_json(&mut self, raw_json: &str) -> Result<String, PaletteError> {
        let preset = owo_packs::parse_named_custom_palette_json(raw_json).map_err(|err| {
            match err {
                owo_packs::PackError::InvalidJson { message, .. } => {
                    PaletteError::InvalidJson(message)
                }
                owo_packs::PackError::InvalidColor { value, .. } => {
                    PaletteError::InvalidHex(value)
                }
                other => PaletteError::InvalidJson(other.to_three_part_message()),
            }
        })?;
        let id = preset.id.clone();
        self.register_color_scheme(preset);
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
