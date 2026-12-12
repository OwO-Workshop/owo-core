//! Pure data-driven theme/skin application layer for `owo-mux`
//! (`OwO-Workshop/owo-core-v2#11`, `CHARTER.md` §5, `v2-master.md` §3.3–3.4).
//!
//! Strictly presentation-only: zero buddy/mood/Tamagotchi/mini-game domain logic,
//! zero remote URLs or executable code, zero `LayoutRect` geometry mutation, and
//! fail-closed fallback to Boring (`clean-studio` / `slate-dark`).

use std::error::Error;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::headless::DEFAULT_BORING_SKIN;
use crate::palette::{
    DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME, PaletteError, PaletteKind, PaletteRegistry,
    PaletteTokens, ResolvedTheme, parse_hex_rgba,
};
use crate::render_target::{ColorRgba, RenderScene, SceneQuad};
use crate::{DisplayMode, resolve_display_mode};

/// Canonical z-index for strictly non-interactive decorative frame ornaments (`CHARTER.md` §5).
pub const ORNAMENT_Z_INDEX: u16 = 25;

/// Hard upper bound on decorative frame ornaments per skin pack (bounds per-frame scene quad cost).
pub const MAX_SKIN_ORNAMENTS: usize = 32;

/// Reserved quad kind tag emitted for decorative `z-index: 25` passthrough ornaments.
pub const ORNAMENT_PASSTHROUGH_KIND: &str = "ornament_z25_passthrough";

/// Forbidden top-level or nested keys carrying executable code (`v2-master.md` §3.4).
const FORBIDDEN_SKIN_KEYS: &[&str] = &["script", "js", "lua", "rhai", "command", "shell", "exec"];

/// Errors returned when validating or parsing a declarative [`MuxSkinSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkinError {
    InvalidJson(String),
    Palette(PaletteError),
    ForbiddenField(&'static str),
    InvalidOrnament(String),
    InvalidToken(String),
}

impl fmt::Display for SkinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson(msg) => write!(f, "invalid skin JSON: {msg}"),
            Self::Palette(err) => write!(f, "skin palette error: {err}"),
            Self::ForbiddenField(field) => write!(f, "forbidden skin field or value '{field}'"),
            Self::InvalidOrnament(msg) => write!(f, "invalid skin ornament: {msg}"),
            Self::InvalidToken(msg) => write!(f, "invalid skin token: {msg}"),
        }
    }
}

impl Error for SkinError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Palette(err) => Some(err),
            _ => None,
        }
    }
}

impl From<PaletteError> for SkinError {
    fn from(value: PaletteError) -> Self {
        Self::Palette(value)
    }
}

/// Declarative chrome styling tokens (presentation-only; never alters hit-target geometry).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkinChromeTokens {
    pub border_px: u8,
    pub corner_radius_px: u8,
    pub shadow_alpha: u8,
    pub pixel_snapped: bool,
}

impl SkinChromeTokens {
    #[must_use]
    pub const fn boring_default() -> Self {
        Self {
            border_px: 1,
            corner_radius_px: 6,
            shadow_alpha: 64,
            pixel_snapped: false,
        }
    }

    #[must_use]
    pub const fn fun_default() -> Self {
        Self {
            border_px: 2,
            corner_radius_px: 0,
            shadow_alpha: 128,
            pixel_snapped: true,
        }
    }

    /// Enforces Variant `#16` pixel-mode chrome invariants (`corner_radius_px == 0` when pixel-snapped).
    pub fn validate(&self) -> Result<(), SkinError> {
        if self.pixel_snapped && self.corner_radius_px != 0 {
            return Err(SkinError::InvalidToken(format!(
                "pixel_snapped chrome requires corner_radius_px == 0, got {}",
                self.corner_radius_px
            )));
        }
        Ok(())
    }
}

/// Pure decorative frame ornament (`z-index: 25`, strictly `pointer_events: false`).
#[derive(Debug, Clone, PartialEq)]
pub struct SkinOrnamentSpec {
    pub id: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub color: ColorRgba,
    pub z_index: u16,
    pub pointer_events: bool,
}

impl SkinOrnamentSpec {
    /// Fails closed on `pointer_events == true`, `z_index != 25`, unsafe IDs, or non-finite/negative geometry.
    pub fn validate(&self) -> Result<(), SkinError> {
        validate_safe_slug(&self.id, "ornament_id")?;
        if self.pointer_events {
            return Err(SkinError::InvalidOrnament(format!(
                "ornament '{}' must keep pointer_events = false",
                self.id
            )));
        }
        if self.z_index != ORNAMENT_Z_INDEX {
            return Err(SkinError::InvalidOrnament(format!(
                "ornament '{}' must use z_index = {ORNAMENT_Z_INDEX}, got {}",
                self.id, self.z_index
            )));
        }
        if !self.x.is_finite()
            || !self.y.is_finite()
            || !self.width.is_finite()
            || !self.height.is_finite()
            || self.x < 0.0
            || self.y < 0.0
            || self.width <= 0.0
            || self.height <= 0.0
            || !(self.x + self.width).is_finite()
            || !(self.y + self.height).is_finite()
        {
            return Err(SkinError::InvalidOrnament(format!(
                "ornament '{}' has invalid geometry",
                self.id
            )));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct RawChromeJson {
    border_px: Option<u8>,
    corner_radius_px: Option<u8>,
    shadow_alpha: Option<u8>,
    pixel_snapped: Option<bool>,
}

#[derive(Deserialize)]
struct RawOrnamentJson {
    id: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    color: String,
    #[serde(default = "default_ornament_z_index")]
    z_index: u16,
    #[serde(default)]
    pointer_events: bool,
}

const fn default_ornament_z_index() -> u16 {
    ORNAMENT_Z_INDEX
}

#[derive(Deserialize)]
struct RawSkinJson {
    id: String,
    label: Option<String>,
    mode: Option<DisplayMode>,
    palette_id: Option<String>,
    tokens: Option<serde_json::Map<String, Value>>,
    chrome: Option<RawChromeJson>,
    ornaments: Option<Vec<RawOrnamentJson>>,
}

/// Declarative skin specification (`owo.skin-pack.v1` presentation tokens + ornaments).
#[derive(Debug, Clone, PartialEq)]
pub struct MuxSkinSpec {
    pub id: String,
    pub label: String,
    pub mode: DisplayMode,
    pub palette_id: String,
    pub tokens: PaletteTokens,
    pub chrome: SkinChromeTokens,
    pub ornaments: Vec<SkinOrnamentSpec>,
}

impl MuxSkinSpec {
    /// Canonical 100% Boring fallback (`clean-studio` / `slate-dark`, `0` ornaments, zero registry alloc).
    #[must_use]
    pub fn boring_default() -> Self {
        Self {
            id: DEFAULT_BORING_SKIN.to_owned(),
            label: "Slate Dark".to_owned(),
            mode: DisplayMode::Boring,
            palette_id: DEFAULT_BORING_PALETTE.to_owned(),
            tokens: default_boring_slate_tokens(),
            chrome: SkinChromeTokens::boring_default(),
            ornaments: Vec::new(),
        }
    }

    /// Builds a declarative skin spec from a resolved [`PaletteRegistry`] theme.
    #[must_use]
    pub fn from_resolved_theme(theme: &ResolvedTheme) -> Self {
        let chrome = match theme.mode {
            DisplayMode::Boring => SkinChromeTokens::boring_default(),
            DisplayMode::Fun => SkinChromeTokens::fun_default(),
        };
        Self {
            id: theme.skin.clone(),
            label: theme.label.clone(),
            mode: theme.mode,
            palette_id: theme.palette_id.clone(),
            tokens: theme.tokens,
            chrome,
            ornaments: Vec::new(),
        }
    }

    /// Validates all invariants on this skin spec fail-closed.
    pub fn validate(&self) -> Result<(), SkinError> {
        validate_safe_slug(&self.id, "id")?;
        validate_safe_slug(&self.palette_id, "palette_id")?;
        self.chrome.validate()?;
        if self.ornaments.len() > MAX_SKIN_ORNAMENTS {
            return Err(SkinError::InvalidOrnament(format!(
                "too many ornaments ({} > {MAX_SKIN_ORNAMENTS})",
                self.ornaments.len()
            )));
        }
        if self.mode == DisplayMode::Boring && !self.ornaments.is_empty() {
            return Err(SkinError::InvalidOrnament(
                "boring skins must carry zero Fun ornaments".into(),
            ));
        }
        for ornament in &self.ornaments {
            ornament.validate()?;
        }
        Ok(())
    }

    /// Parses a declarative skin JSON document fail-closed, rejecting wrong JSON types,
    /// unknown `palette_id`, remote/data URIs, path traversal, executable keys, or
    /// pointer-intercepting ornaments.
    pub fn from_json(raw_json: &str, base_registry: &PaletteRegistry) -> Result<Self, SkinError> {
        let root: Value =
            serde_json::from_str(raw_json).map_err(|e| SkinError::InvalidJson(e.to_string()))?;
        reject_forbidden_values(&root)?;
        if !root.is_object() {
            return Err(SkinError::InvalidJson("skin root must be a JSON object".into()));
        }

        // Reject oversized ornament arrays before RawSkinJson allocation.
        if let Some(Value::Array(raw_ornaments)) = root.get("ornaments") {
            if raw_ornaments.len() > MAX_SKIN_ORNAMENTS {
                return Err(SkinError::InvalidOrnament(format!(
                    "too many ornaments ({} > {MAX_SKIN_ORNAMENTS})",
                    raw_ornaments.len()
                )));
            }
        }

        let raw: RawSkinJson =
            serde_json::from_value(root).map_err(|e| SkinError::InvalidToken(e.to_string()))?;

        let id = raw.id.trim().to_owned();
        let mode = raw.mode.unwrap_or(DisplayMode::Boring);
        let default_palette = match mode {
            DisplayMode::Boring => DEFAULT_BORING_PALETTE,
            DisplayMode::Fun => DEFAULT_FUN_BIOME,
        };
        let palette_id = match raw.palette_id {
            Some(p) => {
                let trimmed = p.trim();
                if trimmed.is_empty() {
                    return Err(SkinError::InvalidToken("palette_id must not be empty".into()));
                }
                trimmed.to_owned()
            }
            None => default_palette.to_owned(),
        };

        let kind = match mode {
            DisplayMode::Boring => PaletteKind::Boring,
            DisplayMode::Fun => PaletteKind::Fun,
        };
        let mut tokens = base_registry
            .get(kind, &palette_id)
            .ok_or_else(|| {
                SkinError::InvalidToken(format!(
                    "unknown palette_id '{palette_id}' for mode '{}'",
                    mode.as_str()
                ))
            })?
            .tokens;

        if let Some(overrides) = raw.tokens.as_ref() {
            apply_token_overrides(&mut tokens, overrides)?;
        }

        let label = raw
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_owned();

        let mut chrome = match mode {
            DisplayMode::Boring => SkinChromeTokens::boring_default(),
            DisplayMode::Fun => SkinChromeTokens::fun_default(),
        };
        if let Some(ch) = raw.chrome {
            if let Some(v) = ch.border_px {
                chrome.border_px = v;
            }
            if let Some(v) = ch.corner_radius_px {
                chrome.corner_radius_px = v;
            }
            if let Some(v) = ch.shadow_alpha {
                chrome.shadow_alpha = v;
            }
            if let Some(v) = ch.pixel_snapped {
                chrome.pixel_snapped = v;
            }
        }

        let mut ornaments = Vec::new();
        if let Some(raw_ornaments) = raw.ornaments {
            ornaments.reserve(raw_ornaments.len());
            for item in raw_ornaments {
                ornaments.push(SkinOrnamentSpec {
                    id: item.id,
                    x: item.x,
                    y: item.y,
                    width: item.width,
                    height: item.height,
                    color: parse_hex_rgba(&item.color)?,
                    z_index: item.z_index,
                    pointer_events: item.pointer_events,
                });
            }
        }

        let spec = Self {
            id,
            label,
            mode,
            palette_id,
            tokens,
            chrome,
            ornaments,
        };
        spec.validate()?;
        Ok(spec)
    }
}

/// Result returned by [`MuxSkin::apply_spec`] describing active skin and any Boring fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkinApplyOutcome {
    pub active_skin_id: String,
    pub effective_mode: DisplayMode,
    pub fell_back_to_boring: bool,
    pub fallback_notice: Option<String>,
}

/// Pure data-driven skin application layer for `owo-mux`.
///
/// Holds only declarative presentation tokens and strictly non-interactive ornaments;
/// never embeds buddy state machines or mutates `LayoutRect` geometry.
#[derive(Debug, Clone, PartialEq)]
pub struct MuxSkin {
    spec: MuxSkinSpec,
}

impl Default for MuxSkin {
    fn default() -> Self {
        Self::boring_default()
    }
}

impl MuxSkin {
    /// Boots into 100% Boring (`clean-studio` / `slate-dark`, `0` ornaments).
    #[must_use]
    pub fn boring_default() -> Self {
        Self {
            spec: MuxSkinSpec::boring_default(),
        }
    }

    /// Resolves a skin directly from [`PaletteRegistry`], failing closed to Boring when
    /// `owo-buddy` is absent.
    #[must_use]
    pub fn from_registry(
        registry: &PaletteRegistry,
        requested_mode: DisplayMode,
        boring_palette_id: &str,
        fun_biome_id: &str,
        buddy_installed: bool,
    ) -> Self {
        let theme = registry.resolve(
            requested_mode,
            boring_palette_id,
            fun_biome_id,
            buddy_installed,
        );
        Self {
            spec: MuxSkinSpec::from_resolved_theme(&theme),
        }
    }

    /// Applies a validated [`MuxSkinSpec`], falling back cleanly to `clean-studio` (Boring)
    /// whenever `spec` is invalid or requests `Fun` mode without `owo-buddy` installed.
    pub fn apply_spec(
        &mut self,
        spec: Result<MuxSkinSpec, SkinError>,
        buddy_installed: bool,
    ) -> SkinApplyOutcome {
        let fallback = |skin: &mut Self, notice: String| {
            skin.spec = MuxSkinSpec::boring_default();
            SkinApplyOutcome {
                active_skin_id: DEFAULT_BORING_SKIN.to_owned(),
                effective_mode: DisplayMode::Boring,
                fell_back_to_boring: true,
                fallback_notice: Some(notice),
            }
        };

        let candidate = match spec {
            Ok(s) => s,
            Err(err) => {
                return fallback(
                    self,
                    format!("Fell back to {DEFAULT_BORING_SKIN}: {err}"),
                );
            }
        };

        if let Err(err) = candidate.validate() {
            return fallback(
                self,
                format!("Fell back to {DEFAULT_BORING_SKIN}: {err}"),
            );
        }

        let effective = resolve_display_mode(candidate.mode, buddy_installed);
        if candidate.mode == DisplayMode::Fun && effective == DisplayMode::Boring {
            return fallback(
                self,
                format!(
                    "Fell back to {DEFAULT_BORING_SKIN}: Fun skin '{}' requires owo-buddy",
                    candidate.id
                ),
            );
        }

        self.spec = candidate;
        SkinApplyOutcome {
            active_skin_id: self.spec.id.clone(),
            effective_mode: self.spec.mode,
            fell_back_to_boring: false,
            fallback_notice: None,
        }
    }

    /// Applies active presentation tokens to `scene` without mutating any interactive
    /// quad's `(x, y, width, height)` geometry (`v2-master.md` §3.4 Strict Layout Invariant).
    pub fn apply_to_scene(&self, scene: &mut RenderScene) {
        scene.clear_color = self.spec.tokens.bg;
        scene.skin = self.spec.id.clone();
        scene.display_mode = self.spec.mode;

        scene
            .quads
            .retain(|q| q.kind != ORNAMENT_PASSTHROUGH_KIND);

        for quad in &mut scene.quads {
            if let Some(recolored) = color_for_semantic_kind(&self.spec.tokens, &quad.kind) {
                quad.color = recolored;
            }
        }

        if self.spec.mode == DisplayMode::Fun {
            for orn in &self.spec.ornaments {
                if !orn.pointer_events && orn.z_index == ORNAMENT_Z_INDEX {
                    scene.quads.push(SceneQuad::new(
                        format!("ornament_{}", orn.id),
                        ORNAMENT_PASSTHROUGH_KIND,
                        orn.x,
                        orn.y,
                        orn.width,
                        orn.height,
                        orn.color,
                    ));
                }
            }
        }
    }

    #[must_use]
    pub const fn spec(&self) -> &MuxSkinSpec {
        &self.spec
    }

    #[must_use]
    pub fn active_id(&self) -> &str {
        &self.spec.id
    }

    #[must_use]
    pub const fn mode(&self) -> DisplayMode {
        self.spec.mode
    }

    #[must_use]
    pub const fn tokens(&self) -> &PaletteTokens {
        &self.spec.tokens
    }

    #[must_use]
    pub fn ornaments(&self) -> &[SkinOrnamentSpec] {
        &self.spec.ornaments
    }
}

const fn default_boring_slate_tokens() -> PaletteTokens {
    PaletteTokens {
        bg: ColorRgba::rgb(0x0f, 0x11, 0x17),
        panel: ColorRgba::rgb(0x16, 0x19, 0x22),
        panel_2: ColorRgba::rgb(0x1e, 0x22, 0x2e),
        term_bg: ColorRgba::rgb(0x0c, 0x0e, 0x13),
        border: ColorRgba::rgb(0x2b, 0x32, 0x42),
        border_hi: ColorRgba::rgb(0x42, 0x4d, 0x66),
        text: ColorRgba::rgb(0xe6, 0xea, 0xf2),
        muted: ColorRgba::rgb(0x8b, 0x95, 0xa8),
        accent: ColorRgba::rgb(0x5b, 0x8d, 0xef),
        accent_2: ColorRgba::rgb(0x38, 0xbd, 0xf8),
        ok: ColorRgba::rgb(0x34, 0xd3, 0x99),
        warn: ColorRgba::rgb(0xf5, 0x9e, 0x0b),
        err: ColorRgba::rgb(0xf8, 0x71, 0x71),
        idle: ColorRgba::rgb(0x6b, 0x72, 0x80),
        surface: ColorRgba::rgb(0x12, 0x15, 0x1d),
        chrome: ColorRgba::rgb(0x1a, 0x1e, 0x29),
        swatch: ColorRgba::rgb(0x5b, 0x8d, 0xef),
    }
}

const fn color_for_semantic_kind(tokens: &PaletteTokens, kind: &str) -> Option<ColorRgba> {
    match kind.as_bytes() {
        b"bg" => Some(tokens.bg),
        b"surface" => Some(tokens.surface),
        b"panel" => Some(tokens.panel),
        b"panel_2" => Some(tokens.panel_2),
        b"chrome" => Some(tokens.chrome),
        b"term_bg" => Some(tokens.term_bg),
        b"border" => Some(tokens.border),
        b"border_hi" => Some(tokens.border_hi),
        b"accent" => Some(tokens.accent),
        b"accent_2" => Some(tokens.accent_2),
        b"ok" => Some(tokens.ok),
        b"warn" => Some(tokens.warn),
        b"err" => Some(tokens.err),
        b"idle" => Some(tokens.idle),
        b"swatch" => Some(tokens.swatch),
        _ => None,
    }
}

fn validate_safe_slug(slug: &str, field: &'static str) -> Result<(), SkinError> {
    if slug.is_empty() || slug.len() > 64 {
        return Err(SkinError::InvalidToken(format!(
            "field '{field}' must be 1..=64 bytes"
        )));
    }
    if slug.contains("..") || slug.contains("://") || slug.contains('/') || slug.contains('\\') {
        return Err(SkinError::ForbiddenField(field));
    }
    if !slug
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(SkinError::InvalidToken(format!(
            "field '{field}' contains invalid slug characters"
        )));
    }
    Ok(())
}

fn reject_forbidden_values(val: &Value) -> Result<(), SkinError> {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                if let Some(&forbidden) = FORBIDDEN_SKIN_KEYS
                    .iter()
                    .find(|&&f| k.eq_ignore_ascii_case(f))
                {
                    return Err(SkinError::ForbiddenField(forbidden));
                }
                reject_forbidden_values(v)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                reject_forbidden_values(item)?;
            }
        }
        Value::String(s) => {
            if s.contains("..") || s.contains("//") {
                return Err(SkinError::ForbiddenField("remote_or_traversal_uri"));
            }
            if s.contains(':') || s.contains('@') {
                let lower = s.to_ascii_lowercase();
                if lower.contains("://")
                    || lower.contains("javascript:")
                    || lower.contains("data:")
                    || lower.contains("@import")
                {
                    return Err(SkinError::ForbiddenField("remote_or_traversal_uri"));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn apply_token_overrides(
    tokens: &mut PaletteTokens,
    overrides: &serde_json::Map<String, Value>,
) -> Result<(), SkinError> {
    let slots: [(&str, &mut ColorRgba); 17] = [
        ("bg", &mut tokens.bg),
        ("panel", &mut tokens.panel),
        ("panel_2", &mut tokens.panel_2),
        ("term_bg", &mut tokens.term_bg),
        ("border", &mut tokens.border),
        ("border_hi", &mut tokens.border_hi),
        ("text", &mut tokens.text),
        ("muted", &mut tokens.muted),
        ("accent", &mut tokens.accent),
        ("accent_2", &mut tokens.accent_2),
        ("ok", &mut tokens.ok),
        ("warn", &mut tokens.warn),
        ("err", &mut tokens.err),
        ("idle", &mut tokens.idle),
        ("surface", &mut tokens.surface),
        ("chrome", &mut tokens.chrome),
        ("swatch", &mut tokens.swatch),
    ];
    for (key, target) in slots {
        if let Some(val) = overrides.get(key) {
            let Some(hex) = val.as_str() else {
                return Err(SkinError::InvalidToken(format!(
                    "token '{key}' must be a hex color string"
                )));
            };
            *target = parse_hex_rgba(hex)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_skin_matches_registry_slate_dark_tokens() {
        let reg = PaletteRegistry::new();
        let resolved = reg.resolve(
            DisplayMode::Boring,
            DEFAULT_BORING_PALETTE,
            DEFAULT_FUN_BIOME,
            false,
        );
        let skin = MuxSkin::boring_default();
        assert_eq!(skin.mode(), DisplayMode::Boring);
        assert_eq!(skin.active_id(), DEFAULT_BORING_SKIN);
        assert_eq!(*skin.tokens(), resolved.tokens);
        assert!(skin.ornaments().is_empty());
    }

    #[test]
    fn corrupt_skin_json_falls_back_to_clean_studio() {
        let reg = PaletteRegistry::new();
        let mut skin = MuxSkin::boring_default();
        let res = skin.apply_spec(MuxSkinSpec::from_json("{not valid", &reg), true);
        assert!(res.fell_back_to_boring);
        assert_eq!(res.active_skin_id, DEFAULT_BORING_SKIN);
        assert!(res.fallback_notice.is_some());
    }
}
