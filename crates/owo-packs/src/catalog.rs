//! Canonical Biome Catalog, Biome #1 Color Schemes & Fail-Closed Custom Palette Validator
//! backed directly by `spec/packs/biomes/*/biome.json` (`CHARTER.md` §5, `#589`, `#596`).
//!
//! Single Rust source of truth for the 11 shipped biomes (Biome #1 `minimal` with its 5 built-in
//! color scheme presets + 10 pixel biomes #2–#11), legacy minimal alias compatibility, and
//! WCAG 2.1 AA custom palette validation shared by `owod`, `owo-mux`, `owo-buddyd`, `owo-stats`,
//! and `owo-cli`.

use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::color::{check_rgba_wcag_aa, parse_color, Rgba};
use crate::error::PackError;
use crate::fs_safe::{open_dir_nofollow, read_rel_file_nofollow};
use crate::model::{BiomeMode, BiomePack, ChromeStyle, PackManifest, Palette, SlotMode};
use crate::validate::{is_ascii_slug, parse_manifest_str, scan_json_for_remote_urls};

/// Canonical default Biome #1 slug (`CHARTER.md` §5, `#596`).
pub const DEFAULT_BIOME_ID: &str = "minimal";

/// Canonical default Biome #1 color scheme preset (`CHARTER.md` §5, `#596`).
pub const DEFAULT_COLOR_SCHEME_ID: &str = "slate-dark";

/// Reserved `display.color_scheme` value activating `display.custom_palette` on Biome #1.
pub const CUSTOM_COLOR_SCHEME_ID: &str = "custom";

/// Maximum serialized JSON byte size permitted for `display.custom_palette` (16 KiB).
pub const MAX_CUSTOM_PALETTE_JSON_BYTES: usize = 16 * 1024;

/// Packed 8-bit sRGBA color token resolved from a `BiomePack` manifest or custom palette.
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
    pub const fn to_rgba8_array(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }

    /// Formats this color as `#rrggbb` (opaque) or `#rrggbbaa` (translucent).
    #[must_use]
    pub fn to_hex_string(self) -> String {
        if self.a == 255 {
            format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
        } else {
            format!(
                "#{:02x}{:02x}{:02x}{:02x}",
                self.r, self.g, self.b, self.a
            )
        }
    }

    /// Returns `true` when perceptual BT.601 luminance is light (`>= 128`).
    #[must_use]
    pub const fn is_light(self) -> bool {
        (self.r as u32) * 299 + (self.g as u32) * 587 + (self.b as u32) * 114 >= 128_000
    }

    fn to_rgba(self) -> Rgba {
        Rgba {
            r: self.r,
            g: self.g,
            b: self.b,
            a: f64::from(self.a) / 255.0,
        }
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

/// Complete resolved RGBA8 token set for any built-in biome, Biome #1 color scheme, or custom pack.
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

/// Resolved built-in or user-saved color scheme preset for Biome #1 (`minimal`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColorSchemePreset {
    pub id: String,
    pub name: String,
    pub short_label: String,
    pub tag: String,
    pub palette: ResolvedBiomePalette,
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
    pub slot_mode: SlotMode,
    pub show_habitat: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_scheme: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_color_scheme: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub color_schemes: Vec<ColorSchemePreset>,
    pub palette: ResolvedBiomePalette,
}

const FALLBACK_OK: Rgba8 = Rgba8::rgb(0x34, 0xD3, 0x99);
const FALLBACK_WARN: Rgba8 = Rgba8::rgb(0xF5, 0x9E, 0x0B);
const FALLBACK_ERR: Rgba8 = Rgba8::rgb(0xF8, 0x71, 0x71);

const BUILTIN_MINIMAL_MANIFEST: &str =
    include_str!("../../../spec/packs/biomes/minimal/biome.json");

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

fn resolve_palette_struct(
    p: &Palette,
    border_px: u8,
) -> Result<ResolvedBiomePalette, PackError> {
    let parse_req = |field: &str, raw: &str| -> Result<Rgba8, PackError> {
        parse_color(field, raw).map(Rgba8::from)
    };
    let parse_opt =
        |field: &str, opt: &Option<String>, fallback: Rgba8| -> Result<Rgba8, PackError> {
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

    Ok(ResolvedBiomePalette {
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
    })
}

/// Converts any validated [`BiomePack`] (shipped or custom user pack) into a
/// [`BiomeDescriptor`] with resolved RGBA8 tokens, `chrome_style`, `slot_mode`, `show_habitat`,
/// and any built-in `color_schemes`.
pub fn resolve_biome_descriptor(biome: &BiomePack) -> Result<BiomeDescriptor, PackError> {
    let chrome_style = biome.effective_chrome_style();
    let slot_mode = biome.effective_slot_mode();
    let show_habitat = biome.effective_show_habitat();
    let is_pixel = chrome_style == ChromeStyle::Pixel;
    let border_px = biome
        .frame_style
        .as_ref()
        .and_then(|f| f.border_width)
        .map(|w| w.clamp(1, 4) as u8)
        .unwrap_or(if is_pixel { 2 } else { 1 });

    let palette = resolve_palette_struct(&biome.palette, border_px)?;

    let mut color_schemes = Vec::new();
    if let Some(specs) = &biome.color_schemes {
        for spec in specs {
            let scheme_border_px = spec
                .border_width
                .map(|w| w.clamp(1, 4) as u8)
                .unwrap_or(border_px);
            let scheme_palette = resolve_palette_struct(&spec.palette, scheme_border_px)?;
            color_schemes.push(ColorSchemePreset {
                id: spec.id.clone(),
                name: spec.name.clone(),
                short_label: spec
                    .short_label
                    .clone()
                    .unwrap_or_else(|| spec.name.clone()),
                tag: spec
                    .tag
                    .clone()
                    .unwrap_or_else(|| "COLOR SCHEME".to_owned()),
                palette: scheme_palette,
            });
        }
    }

    let tag = biome.tag.clone().unwrap_or_else(|| {
        biome
            .backdrop_fx
            .as_ref()
            .map(|fx| format!("{:?}", fx.preset).to_ascii_uppercase())
            .unwrap_or_else(|| {
                if is_pixel {
                    "CUSTOM BIOME".to_owned()
                } else {
                    "CLASSIC · METRICS".to_owned()
                }
            })
    });

    let short_label = biome
        .short_label
        .clone()
        .unwrap_or_else(|| biome.name.clone());

    let mode = biome.mode.unwrap_or(match chrome_style {
        ChromeStyle::Minimal => BiomeMode::Boring,
        ChromeStyle::Pixel => BiomeMode::Pixel,
    });

    let color_scheme = biome.default_color_scheme.clone().or_else(|| {
        if !color_schemes.is_empty() {
            Some(color_schemes[0].id.clone())
        } else {
            None
        }
    });

    Ok(BiomeDescriptor {
        id: biome.id.clone(),
        name: biome.name.clone(),
        short_label,
        tag,
        mode,
        chrome_style,
        slot_mode,
        show_habitat,
        color_scheme,
        default_color_scheme: biome.default_color_scheme.clone(),
        color_schemes,
        palette,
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

/// Returns Biome #1 (`minimal`) parsed directly from `spec/packs/biomes/minimal/biome.json`.
#[must_use]
pub fn builtin_minimal_biome() -> &'static BiomeDescriptor {
    static MINIMAL: OnceLock<BiomeDescriptor> = OnceLock::new();
    MINIMAL.get_or_init(|| {
        parse_embedded_manifests(&[BUILTIN_MINIMAL_MANIFEST])
            .into_iter()
            .next()
            .unwrap_or_else(fallback_minimal_descriptor)
    })
}

/// Returns the 5 built-in Biome #1 color scheme presets (`slate-dark`, `graphite`,
/// `paper-light`, `nord-clean`, `high-contrast`) parsed directly from
/// `spec/packs/biomes/minimal/biome.json`.
#[must_use]
pub fn builtin_color_schemes() -> &'static [ColorSchemePreset] {
    &builtin_minimal_biome().color_schemes
}

/// Looks up a built-in Biome #1 color scheme preset by ID (case-insensitive, trimmed).
#[must_use]
pub fn builtin_color_scheme_by_id(id: &str) -> Option<&'static ColorSchemePreset> {
    let norm = id.trim();
    builtin_color_schemes()
        .iter()
        .find(|s| s.id.eq_ignore_ascii_case(norm))
}

/// Returns the 10 canonical pixel biomes (#2–#11) parsed from `spec/packs/biomes/*/biome.json`.
#[must_use]
pub fn builtin_pixel_biomes() -> &'static [BiomeDescriptor] {
    static PIXEL: OnceLock<Vec<BiomeDescriptor>> = OnceLock::new();
    PIXEL.get_or_init(|| parse_embedded_manifests(BUILTIN_PIXEL_MANIFESTS))
}

/// Returns the single canonical minimal biome slice (`[minimal]`) for callers expecting a slice.
#[must_use]
pub fn builtin_minimal_biomes() -> &'static [BiomeDescriptor] {
    std::slice::from_ref(builtin_minimal_biome())
}

/// Returns all 11 canonical shipped biome descriptors (Biome #1 `minimal` followed by the 10
/// sorted pixel biomes #2–#11) parsed directly from `spec/packs/biomes/*/biome.json`.
#[must_use]
pub fn builtin_all_biomes() -> &'static [BiomeDescriptor] {
    static ALL: OnceLock<Vec<BiomeDescriptor>> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut out = Vec::with_capacity(1 + builtin_pixel_biomes().len());
        out.push(builtin_minimal_biome().clone());
        out.extend(builtin_pixel_biomes().iter().cloned());
        out
    })
}

/// Looks up a canonical shipped biome descriptor by ID (`minimal`, `"classic"` alias, or any
/// of the 10 pixel biomes).
#[must_use]
pub fn builtin_biome_by_id(id: &str) -> Option<&'static BiomeDescriptor> {
    let norm = id.trim();
    if norm.eq_ignore_ascii_case(DEFAULT_BIOME_ID) || norm.eq_ignore_ascii_case("classic") {
        return Some(builtin_minimal_biome());
    }
    builtin_all_biomes()
        .iter()
        .find(|d| d.id.eq_ignore_ascii_case(norm))
}

/// Returns `true` iff `id` matches one of the 5 built-in Biome #1 color scheme presets.
#[must_use]
pub fn is_canonical_color_scheme_id(id: &str) -> bool {
    builtin_color_scheme_by_id(id).is_some()
}

/// Maps specific legacy minimal preset slugs (`slate-dark`, `graphite`, `paper-light`,
/// `nord-clean`, `high-contrast`, `mono`, `light`, `nord`, `hc`, ...) to their built-in Biome #1
/// color scheme preset ID.
///
/// Unlike [`resolve_legacy_minimal_alias`], returns `None` for generic Biome #1 identifiers
/// (`minimal`, `classic`, `default`, `boring`, `clean-studio`) so callers applying a partial
/// `display.biome = "minimal"` update never clobber an active `display.color_scheme`.
#[must_use]
pub fn resolve_legacy_minimal_scheme_override(raw: &str) -> Option<&'static str> {
    let norm = raw.trim().to_ascii_lowercase();
    if let Some(preset) = builtin_color_scheme_by_id(&norm) {
        return Some(preset.id.as_str());
    }
    match norm.as_str() {
        "slate" | "slate-enterprise" => Some(DEFAULT_COLOR_SCHEME_ID),
        "mono" | "neutral" => Some("graphite"),
        "light" | "paper" => Some("paper-light"),
        "nord" | "arctic" => Some("nord-clean"),
        "hc" | "wcag" | "aaa" | "contrast" => Some("high-contrast"),
        _ => None,
    }
}

/// Maps Biome #1 and legacy minimal biome slugs to their corresponding built-in color scheme
/// preset ID (`Some("slate-dark" | "graphite" | "paper-light" | "nord-clean" | "high-contrast")`).
#[must_use]
pub fn resolve_legacy_minimal_alias(raw: &str) -> Option<&'static str> {
    if let Some(specific) = resolve_legacy_minimal_scheme_override(raw) {
        return Some(specific);
    }
    let norm = raw.trim().to_ascii_lowercase();
    match norm.as_str() {
        "minimal" | "classic" | "default" | "boring" | "clean-studio" => {
            Some(DEFAULT_COLOR_SCHEME_ID)
        }
        _ => None,
    }
}

/// Returns `true` iff `id` targets Biome #1 (`minimal` / `classic`) or a legacy built-in minimal
/// preset slug (`slate-dark`, `graphite`, `paper-light`, `nord-clean`, `high-contrast`, etc.).
#[must_use]
pub fn is_builtin_minimal_biome(id: &str) -> bool {
    resolve_legacy_minimal_alias(id).is_some()
}

/// Returns `true` if `raw` is a valid `display.color_scheme` slug (`^[a-z0-9][a-z0-9_-]{1,31}$`).
#[must_use]
pub fn is_valid_color_scheme_slug(raw: &str) -> bool {
    is_ascii_slug(raw, 2, 32, true, b"_-")
}

/// Resolves the canonical Biome #1 (`minimal` + `slate-dark`) fallback descriptor without panicking.
#[must_use]
pub fn default_biome_descriptor() -> BiomeDescriptor {
    builtin_minimal_biome().clone()
}

fn fallback_minimal_descriptor() -> BiomeDescriptor {
    let palette = default_slate_palette();
    BiomeDescriptor {
        id: DEFAULT_BIOME_ID.to_owned(),
        name: "Minimal".to_owned(),
        short_label: "Minimal".to_owned(),
        tag: "CLASSIC · METRICS".to_owned(),
        mode: BiomeMode::Boring,
        chrome_style: ChromeStyle::Minimal,
        slot_mode: SlotMode::Metrics,
        show_habitat: false,
        color_scheme: Some(DEFAULT_COLOR_SCHEME_ID.to_owned()),
        default_color_scheme: Some(DEFAULT_COLOR_SCHEME_ID.to_owned()),
        color_schemes: vec![ColorSchemePreset {
            id: DEFAULT_COLOR_SCHEME_ID.to_owned(),
            name: "Slate Dark".to_owned(),
            short_label: "Slate Dark".to_owned(),
            tag: "DEFAULT DARK".to_owned(),
            palette,
        }],
        palette,
    }
}

fn default_slate_palette() -> ResolvedBiomePalette {
    ResolvedBiomePalette {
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
    }
}

/// Validates a user-authored `display.custom_palette` JSON object fail-closed against strict CSS
/// color parsing, zero remote URLs, bounded payload size, and WCAG 2.1 AA contrast (`>= 4.5:1`
/// for `text` vs `bg`/`surface`/`chrome`/`panel`/`term_bg`, plus readable ink on `accent`).
///
/// Accepts flat semantic palette token objects (`{"bg": "#...", "text": "#...", ...}`) with
/// optional `"base"` preset slug and derived defaults for omitted tokens.
pub fn validate_custom_palette_value(value: &Value) -> Result<ResolvedBiomePalette, PackError> {
    let serialized_len = serde_json::to_vec(value)
        .map(|b| b.len())
        .unwrap_or(MAX_CUSTOM_PALETTE_JSON_BYTES + 1);
    if serialized_len > MAX_CUSTOM_PALETTE_JSON_BYTES {
        return Err(PackError::PackBudgetExceeded {
            reason: format!(
                "custom palette JSON ({serialized_len} bytes) exceeds {MAX_CUSTOM_PALETTE_JSON_BYTES} byte cap"
            ),
        });
    }
    scan_json_for_remote_urls("display.custom_palette", value)?;
    let obj = value.as_object().ok_or_else(|| PackError::SchemaViolation {
        field: "display.custom_palette".to_owned(),
        reason: "must be a JSON object of semantic color tokens (or null to clear)".to_owned(),
    })?;

    let tokens_obj = match obj.get("tokens") {
        Some(Value::Object(inner)) => inner,
        Some(_) => {
            return Err(PackError::SchemaViolation {
                field: "display.custom_palette.tokens".to_owned(),
                reason: "must be a JSON object of semantic color tokens".to_owned(),
            });
        }
        None => obj,
    };

    const ALLOWED_TOP_KEYS: &[&str] = &[
        "id",
        "name",
        "label",
        "short_label",
        "tag",
        "base",
        "border_width",
        "tokens",
        "bg",
        "surface",
        "panel",
        "chrome",
        "panel2",
        "panel_2",
        "term_bg",
        "border",
        "border_hi",
        "text",
        "muted",
        "accent",
        "accent2",
        "accent_2",
        "ok",
        "warn",
        "err",
        "idle",
        "swatch",
        "glow",
    ];
    const ALLOWED_TOKEN_KEYS: &[&str] = &[
        "bg",
        "surface",
        "panel",
        "chrome",
        "panel2",
        "panel_2",
        "term_bg",
        "border",
        "border_hi",
        "text",
        "muted",
        "accent",
        "accent2",
        "accent_2",
        "ok",
        "warn",
        "err",
        "idle",
        "swatch",
        "glow",
    ];

    const ALLOWED_META_KEYS: &[&str] = &["id", "name", "label", "short_label", "tag"];

    for key in obj.keys() {
        if !ALLOWED_TOP_KEYS.contains(&key.as_str()) {
            return Err(PackError::UnknownField {
                path: "display.custom_palette".to_owned(),
                field: key.clone(),
            });
        }
        if ALLOWED_META_KEYS.contains(&key.as_str()) {
            match obj.get(key) {
                Some(Value::String(s)) if !s.trim().is_empty() && s.len() <= 64 => {}
                _ => {
                    return Err(PackError::SchemaViolation {
                        field: format!("display.custom_palette.{key}"),
                        reason: "must be a non-empty string (<= 64 bytes)".to_owned(),
                    });
                }
            }
        }
    }
    if obj.contains_key("tokens") {
        // Refuse mixing top-level color tokens with a nested `tokens` map so no unvalidated
        // sibling color key can be smuggled alongside `tokens`.
        for key in obj.keys() {
            if ALLOWED_TOKEN_KEYS.contains(&key.as_str()) {
                return Err(PackError::SchemaViolation {
                    field: format!("display.custom_palette.{key}"),
                    reason: "cannot mix top-level color tokens with nested 'tokens' object"
                        .to_owned(),
                });
            }
        }
        for key in tokens_obj.keys() {
            if !ALLOWED_TOKEN_KEYS.contains(&key.as_str()) {
                return Err(PackError::UnknownField {
                    path: "display.custom_palette.tokens".to_owned(),
                    field: key.clone(),
                });
            }
        }
    }

    let base_palette = match obj.get("base") {
        None => builtin_color_scheme_by_id(DEFAULT_COLOR_SCHEME_ID)
            .map(|s| s.palette)
            .unwrap_or_else(default_slate_palette),
        Some(Value::String(base_id)) => builtin_color_scheme_by_id(base_id)
            .map(|s| s.palette)
            .ok_or_else(|| PackError::SchemaViolation {
                field: "display.custom_palette.base".to_owned(),
                reason: format!("unknown base color scheme preset '{base_id}'"),
            })?,
        Some(_) => {
            return Err(PackError::SchemaViolation {
                field: "display.custom_palette.base".to_owned(),
                reason: "base must be a color scheme preset slug string".to_owned(),
            });
        }
    };

    let border_px = match obj.get("border_width") {
        None => base_palette.border_px,
        Some(Value::Number(n)) => {
            let Some(bw) = n.as_u64() else {
                return Err(PackError::SchemaViolation {
                    field: "display.custom_palette.border_width".to_owned(),
                    reason: "must be an integer in 1..=4".to_owned(),
                });
            };
            if !(1..=4).contains(&bw) {
                return Err(PackError::SchemaViolation {
                    field: "display.custom_palette.border_width".to_owned(),
                    reason: "must be in 1..=4".to_owned(),
                });
            }
            bw as u8
        }
        Some(_) => {
            return Err(PackError::SchemaViolation {
                field: "display.custom_palette.border_width".to_owned(),
                reason: "must be an integer in 1..=4".to_owned(),
            });
        }
    };

    let read_opt_color = |keys: &[&str]| -> Result<Option<Rgba>, PackError> {
        let mut chosen: Option<Rgba> = None;
        for &k in keys {
            if let Some(v) = tokens_obj.get(k) {
                let raw = v.as_str().ok_or_else(|| PackError::InvalidColor {
                    field: format!("palette.{k}"),
                    value: v.to_string(),
                })?;
                let parsed = parse_color(&format!("palette.{k}"), raw)?;
                if chosen.is_none() {
                    chosen = Some(parsed);
                }
            }
        }
        Ok(chosen)
    };

    let has_any_token = ALLOWED_TOKEN_KEYS.iter().any(|k| tokens_obj.contains_key(*k));
    if !has_any_token && obj.get("base").is_none() {
        return Err(PackError::SchemaViolation {
            field: "display.custom_palette".to_owned(),
            reason: "must specify at least one semantic color token or base preset".to_owned(),
        });
    }

    let bg_opt = read_opt_color(&["bg"])?;
    // When `base` is omitted and the caller supplied a light `bg` (e.g. a minimal light custom
    // palette file with only `bg`/`panel`/`accent`), inherit omitted chrome/text defaults from
    // `paper-light` so dark-on-light contrast stays truthful; explicit `text` still validates fail-closed.
    let base_palette = if obj.get("base").is_none()
        && bg_opt.is_some_and(|c| Rgba8::from(c).is_light())
    {
        builtin_color_scheme_by_id("paper-light")
            .map(|s| s.palette)
            .unwrap_or(base_palette)
    } else {
        base_palette
    };
    let bg_rgba = bg_opt.unwrap_or_else(|| base_palette.bg.to_rgba());
    let surface_opt = read_opt_color(&["surface"])?;
    let panel_opt = read_opt_color(&["panel"])?;
    let surface_rgba = surface_opt
        .or(panel_opt)
        .unwrap_or_else(|| base_palette.surface.to_rgba());
    let panel_rgba = panel_opt
        .or(surface_opt)
        .unwrap_or_else(|| base_palette.panel.to_rgba());

    let chrome_opt = read_opt_color(&["chrome"])?;
    let panel2_opt = read_opt_color(&["panel2", "panel_2"])?;
    let chrome_rgba = chrome_opt
        .or(panel2_opt)
        .unwrap_or_else(|| base_palette.chrome.to_rgba());
    let panel2_rgba = panel2_opt
        .or(chrome_opt)
        .unwrap_or_else(|| base_palette.panel2.to_rgba());

    let term_bg_rgba = match read_opt_color(&["term_bg"])? {
        Some(c) => c,
        None => {
            if tokens_obj.contains_key("bg") {
                bg_rgba
            } else {
                base_palette.term_bg.to_rgba()
            }
        }
    };

    let text_rgba = read_opt_color(&["text"])?.unwrap_or_else(|| base_palette.text.to_rgba());
    let muted_rgba = read_opt_color(&["muted"])?.unwrap_or_else(|| base_palette.muted.to_rgba());
    let border_rgba = read_opt_color(&["border"])?.unwrap_or_else(|| base_palette.border.to_rgba());
    let accent_opt = read_opt_color(&["accent"])?;
    let accent_rgba = accent_opt.unwrap_or_else(|| base_palette.accent.to_rgba());
    let border_hi_rgba = match read_opt_color(&["border_hi"])? {
        Some(c) => c,
        None => {
            if accent_opt.is_some() {
                accent_rgba
            } else {
                base_palette.border_hi.to_rgba()
            }
        }
    };
    let accent2_rgba = match read_opt_color(&["accent2", "accent_2"])? {
        Some(c) => c,
        None => {
            if accent_opt.is_some() {
                accent_rgba
            } else {
                base_palette.accent2.to_rgba()
            }
        }
    };
    let ok_rgba = read_opt_color(&["ok"])?.unwrap_or_else(|| base_palette.ok.to_rgba());
    let warn_rgba = read_opt_color(&["warn"])?.unwrap_or_else(|| base_palette.warn.to_rgba());
    let err_rgba = read_opt_color(&["err"])?.unwrap_or_else(|| base_palette.err.to_rgba());
    let idle_rgba = read_opt_color(&["idle"])?.unwrap_or_else(|| base_palette.idle.to_rgba());
    let swatch_rgba = read_opt_color(&["swatch"])?.unwrap_or(accent_rgba);
    let glow_rgba = match read_opt_color(&["glow"])? {
        Some(c) => c,
        None => {
            if accent_opt.is_some() {
                Rgba {
                    r: accent_rgba.r,
                    g: accent_rgba.g,
                    b: accent_rgba.b,
                    a: 46.0 / 255.0,
                }
            } else {
                base_palette.glow.to_rgba()
            }
        }
    };

    check_rgba_wcag_aa(
        text_rgba,
        bg_rgba,
        surface_rgba,
        chrome_rgba,
        Some(panel_rgba),
        Some(term_bg_rgba),
        Some(accent_rgba),
    )?;

    let bg = Rgba8::from(bg_rgba);
    Ok(ResolvedBiomePalette {
        bg,
        surface: Rgba8::from(surface_rgba),
        panel: Rgba8::from(panel_rgba),
        panel2: Rgba8::from(panel2_rgba),
        chrome: Rgba8::from(chrome_rgba),
        term_bg: Rgba8::from(term_bg_rgba),
        border: Rgba8::from(border_rgba),
        border_hi: Rgba8::from(border_hi_rgba),
        text: Rgba8::from(text_rgba),
        muted: Rgba8::from(muted_rgba),
        accent: Rgba8::from(accent_rgba),
        accent2: Rgba8::from(accent2_rgba),
        ok: Rgba8::from(ok_rgba),
        warn: Rgba8::from(warn_rgba),
        err: Rgba8::from(err_rgba),
        idle: Rgba8::from(idle_rgba),
        swatch: Rgba8::from(swatch_rgba),
        glow: Rgba8::from(glow_rgba),
        border_px,
        is_light: bg.is_light(),
    })
}

/// Validates and parses a named user color scheme file (`~/.owo/global/palettes/<id>.json`)
/// fail-closed using the exact same CSS color + WCAG 2.1 AA contrast rules as
/// [`validate_custom_palette_value`].
pub fn parse_named_custom_palette_json(raw_json: &str) -> Result<ColorSchemePreset, PackError> {
    let val: Value = serde_json::from_str(raw_json).map_err(|e| PackError::InvalidJson {
        path: "custom_palette.json".to_owned(),
        message: e.to_string(),
    })?;
    let obj = val.as_object().ok_or_else(|| PackError::SchemaViolation {
        field: "custom_palette".to_owned(),
        reason: "palette root must be a JSON object".to_owned(),
    })?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PackError::SchemaViolation {
            field: "custom_palette.id".to_owned(),
            reason: "missing required string field 'id'".to_owned(),
        })?
        .to_ascii_lowercase();
    if !is_valid_color_scheme_slug(&id) {
        return Err(PackError::SchemaViolation {
            field: "custom_palette.id".to_owned(),
            reason: "must match ^[a-z0-9][a-z0-9_-]{1,31}$".to_owned(),
        });
    }
    if id == CUSTOM_COLOR_SCHEME_ID || is_canonical_color_scheme_id(&id) {
        return Err(PackError::SchemaViolation {
            field: "custom_palette.id".to_owned(),
            reason: format!("cannot shadow reserved or canonical color scheme '{id}'"),
        });
    }
    let name = obj
        .get("name")
        .or_else(|| obj.get("label"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&id)
        .to_owned();
    let short_label = obj
        .get("short_label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&name)
        .to_owned();
    let tag = obj
        .get("tag")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("CUSTOM SCHEME")
        .to_owned();

    let palette = validate_custom_palette_value(&val)?;
    Ok(ColorSchemePreset {
        id,
        name,
        short_label,
        tag,
        palette,
    })
}

/// Fail-closed, symlink-safe loader for saved user color schemes under `palettes_dir`
/// (typically `$OWO_HOME/global/palettes/*.json`).
///
/// Silently skips missing directories, symlinks, oversized files (`> 16 KiB`), and invalid
/// palettes; returns validated user schemes sorted by ID.
#[must_use]
pub fn load_custom_color_schemes_from_dir(palettes_dir: &Path) -> Vec<ColorSchemePreset> {
    let Ok(dir_fd) = open_dir_nofollow(palettes_dir) else {
        return Vec::new();
    };
    let Ok(read_dir) = std::fs::read_dir(palettes_dir) else {
        return Vec::new();
    };
    let mut filenames: Vec<String> = read_dir
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            !name.starts_with('.')
                && Path::new(name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .collect();
    filenames.sort();

    let mut out: Vec<ColorSchemePreset> = Vec::new();
    for file_name in filenames {
        let Ok(bytes) = read_rel_file_nofollow(
            dir_fd.as_raw_fd(),
            &file_name,
            MAX_CUSTOM_PALETTE_JSON_BYTES,
        ) else {
            continue;
        };
        let Ok(raw) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if let Ok(preset) = parse_named_custom_palette_json(raw) {
            if !out.iter().any(|existing| existing.id == preset.id) {
                out.push(preset);
            }
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Convenience wrapper reading saved user color schemes from `<owo_home>/global/palettes`.
#[must_use]
pub fn load_custom_color_schemes_for_owo_home(owo_home: &Path) -> Vec<ColorSchemePreset> {
    load_custom_color_schemes_from_dir(&owo_home.join("global").join("palettes"))
}

/// Applies a Biome #1 color scheme (`slate-dark`, `graphite`, `paper-light`, `nord-clean`,
/// `high-contrast`, named user preset, or `"custom"` with `custom_palette`) onto Biome #1.
#[must_use]
pub fn resolve_minimal_biome_with_scheme(
    color_scheme: Option<&str>,
    custom_palette: Option<&Value>,
    named_schemes: &[ColorSchemePreset],
) -> BiomeDescriptor {
    let mut desc = builtin_minimal_biome().clone();
    let requested = color_scheme
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_COLOR_SCHEME_ID);

    if requested.eq_ignore_ascii_case(CUSTOM_COLOR_SCHEME_ID) {
        if let Some(custom_val) = custom_palette {
            if let Ok(resolved_palette) = validate_custom_palette_value(custom_val) {
                desc.palette = resolved_palette;
                desc.name = custom_val
                    .get("name")
                    .or_else(|| custom_val.get("label"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Custom")
                    .to_owned();
                desc.color_scheme = Some(CUSTOM_COLOR_SCHEME_ID.to_owned());
                desc.tag = "CUSTOM SCHEME".to_owned();
                return desc;
            }
        }
    }

    if let Some(named) = named_schemes
        .iter()
        .find(|s| s.id.eq_ignore_ascii_case(requested))
    {
        desc.palette = named.palette;
        desc.name = named.name.clone();
        desc.color_scheme = Some(named.id.clone());
        desc.tag = named.tag.clone();
        return desc;
    }

    if let Some(preset) = builtin_color_scheme_by_id(requested) {
        desc.palette = preset.palette;
        desc.name = preset.name.clone();
        desc.color_scheme = Some(preset.id.clone());
        desc.tag = preset.tag.clone();
        return desc;
    }

    if let Some(default_preset) = builtin_color_scheme_by_id(DEFAULT_COLOR_SCHEME_ID) {
        desc.palette = default_preset.palette;
        desc.name = default_preset.name.clone();
        desc.color_scheme = Some(default_preset.id.clone());
        desc.tag = default_preset.tag.clone();
    }

    desc
}

/// Resolves a biome descriptor from `(biome_id, color_scheme, custom_palette, loaded_pack, named_schemes)`:
/// 1. Runtime-loaded `BiomePack` matching `biome_id` (custom user biome packs).
/// 2. Biome #1 (`minimal` / `classic`) + active `color_scheme` / `custom_palette` / user named presets.
/// 3. Legacy minimal preset alias in `biome_id` (e.g. `"nord-clean"`, `"paper-light"`) -> Biome #1
///    with that preset applied seamlessly.
/// 4. Canonical pixel biome (#2–#11) from `spec/packs/biomes/*/biome.json`.
/// 5. Fallback to Biome #1 (`minimal` + `slate-dark`).
#[must_use]
pub fn resolve_biome_with_scheme(
    biome_id: &str,
    color_scheme: Option<&str>,
    custom_palette: Option<&Value>,
    loaded_pack: Option<&BiomePack>,
    named_schemes: &[ColorSchemePreset],
) -> BiomeDescriptor {
    let trimmed = biome_id.trim();
    if let Some(pack) = loaded_pack {
        if pack.id.eq_ignore_ascii_case(trimmed) {
            if let Ok(desc) = resolve_biome_descriptor(pack) {
                return desc;
            }
        }
    }

    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case(DEFAULT_BIOME_ID)
        || trimmed.eq_ignore_ascii_case("classic")
    {
        return resolve_minimal_biome_with_scheme(color_scheme, custom_palette, named_schemes);
    }

    if let Some(legacy_scheme) = resolve_legacy_minimal_alias(trimmed) {
        let explicit = color_scheme.map(str::trim).filter(|s| !s.is_empty());
        let effective_scheme = explicit.unwrap_or(legacy_scheme);
        return resolve_minimal_biome_with_scheme(
            Some(effective_scheme),
            custom_palette,
            named_schemes,
        );
    }

    if let Some(named) = named_schemes
        .iter()
        .find(|s| s.id.eq_ignore_ascii_case(trimmed))
    {
        return resolve_minimal_biome_with_scheme(
            Some(&named.id),
            custom_palette,
            named_schemes,
        );
    }

    if let Some(builtin) = builtin_biome_by_id(trimmed) {
        return builtin.clone();
    }

    resolve_minimal_biome_with_scheme(color_scheme, custom_palette, named_schemes)
}

/// Resolves a biome palette with backward-compatible single-ID signature:
/// 1. Runtime-loaded `BiomePack` (gives custom user packs full fidelity on every surface).
/// 2. Canonical shipped descriptor (including Biome #1 and legacy minimal preset aliases).
/// 3. Default Biome #1 (`minimal` + `slate-dark`) fallback descriptor.
#[must_use]
pub fn resolve_biome_palette(biome_id: &str, loaded_pack: Option<&BiomePack>) -> BiomeDescriptor {
    resolve_biome_with_scheme(biome_id, None, None, loaded_pack, &[])
}
