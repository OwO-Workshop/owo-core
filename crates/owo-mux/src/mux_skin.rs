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

use crate::headless::{DEFAULT_BORING_SKIN, DEFAULT_FUN_SKIN};
use crate::palette::{
    DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME, PaletteError, PaletteKind, PaletteRegistry,
    PaletteTokens, ResolvedTheme, parse_hex_rgba,
};
use crate::render_target::{ColorRgba, RenderScene, SceneQuad};
use crate::{DisplayMode, resolve_display_mode};

/// Canonical z-index for strictly non-interactive decorative frame ornaments (`CHARTER.md` §5).
pub const ORNAMENT_Z_INDEX: u16 = 25;

/// Hard upper bound on decorative frame ornaments declared by one skin pack.
pub const MAX_SKIN_ORNAMENTS: usize = 32;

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
    pub ornament_z_index: u16,
}

impl SkinChromeTokens {
    #[must_use]
    pub const fn boring_default() -> Self {
        Self {
            border_px: 1,
            corner_radius_px: 6,
            shadow_alpha: 64,
            pixel_snapped: false,
            ornament_z_index: ORNAMENT_Z_INDEX,
        }
    }

    #[must_use]
    pub const fn fun_default() -> Self {
        Self {
            border_px: 2,
            corner_radius_px: 0,
            shadow_alpha: 128,
            pixel_snapped: true,
            ornament_z_index: ORNAMENT_Z_INDEX,
        }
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
    /// Fails closed if `pointer_events == true`, `z_index != 25`, ID is empty, or geometry is non-finite.
    pub fn validate(&self) -> Result<(), SkinError> {
        if self.id.trim().is_empty() || self.id.len() > 64 {
            return Err(SkinError::InvalidOrnament(
                "ornament id must be 1..=64 bytes".into(),
            ));
        }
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
            || self.width <= 0.0
            || self.height <= 0.0
        {
            return Err(SkinError::InvalidOrnament(format!(
                "ornament '{}' has invalid geometry",
                self.id
            )));
        }
        Ok(())
    }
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
    /// Canonical 100% Boring fallback (`clean-studio` / `slate-dark`, `0` ornaments).
    #[must_use]
    pub fn boring_default() -> Self {
        let reg = PaletteRegistry::new();
        let theme = reg.resolve(
            DisplayMode::Boring,
            DEFAULT_BORING_PALETTE,
            DEFAULT_FUN_BIOME,
            false,
        );
        Self::from_resolved_theme(&theme)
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

    /// Parses a declarative skin JSON document fail-closed, rejecting remote URLs,
    /// path traversal, executable fields, or pointer-intercepting ornaments.
    pub fn from_json(raw_json: &str, base_registry: &PaletteRegistry) -> Result<Self, SkinError> {
        let root: Value =
            serde_json::from_str(raw_json).map_err(|e| SkinError::InvalidJson(e.to_string()))?;
        reject_forbidden_values(&root)?;
        let obj = root
            .as_object()
            .ok_or_else(|| SkinError::InvalidJson("skin root must be a JSON object".into()))?;

        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .ok_or_else(|| SkinError::InvalidToken("missing 'id'".into()))?
            .to_owned();
        validate_safe_slug(&id, "id")?;

        let mode = match obj.get("mode").and_then(Value::as_str).unwrap_or("boring") {
            "boring" => DisplayMode::Boring,
            "fun" => DisplayMode::Fun,
            other => {
                return Err(SkinError::InvalidToken(format!(
                    "unsupported skin mode '{other}'"
                )));
            }
        };

        let default_palette = match mode {
            DisplayMode::Boring => DEFAULT_BORING_PALETTE,
            DisplayMode::Fun => DEFAULT_FUN_BIOME,
        };
        let palette_id = obj
            .get("palette_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_palette)
            .to_owned();
        validate_safe_slug(&palette_id, "palette_id")?;

        let kind = match mode {
            DisplayMode::Boring => PaletteKind::Boring,
            DisplayMode::Fun => PaletteKind::Fun,
        };
        let mut tokens = base_registry
            .get(kind, &palette_id)
            .or_else(|| base_registry.get(kind, default_palette))
            .map(|d| d.tokens)
            .unwrap_or_else(|| Self::boring_default().tokens);

        if let Some(overrides) = obj.get("tokens").and_then(Value::as_object) {
            apply_token_overrides(&mut tokens, overrides)?;
        }

        let label = obj
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_owned();

        let mut chrome = match mode {
            DisplayMode::Boring => SkinChromeTokens::boring_default(),
            DisplayMode::Fun => SkinChromeTokens::fun_default(),
        };
        if let Some(ch) = obj.get("chrome").and_then(Value::as_object) {
            if let Some(v) = ch.get("border_px").and_then(Value::as_u64) {
                chrome.border_px = u8::try_from(v)
                    .map_err(|_| SkinError::InvalidToken("border_px out of range".into()))?;
            }
            if let Some(v) = ch.get("corner_radius_px").and_then(Value::as_u64) {
                chrome.corner_radius_px = u8::try_from(v)
                    .map_err(|_| SkinError::InvalidToken("corner_radius_px out of range".into()))?;
            }
            if let Some(v) = ch.get("shadow_alpha").and_then(Value::as_u64) {
                chrome.shadow_alpha = u8::try_from(v)
                    .map_err(|_| SkinError::InvalidToken("shadow_alpha out of range".into()))?;
            }
            if let Some(v) = ch.get("pixel_snapped").and_then(Value::as_bool) {
                chrome.pixel_snapped = v;
            }
        }

        let mut ornaments = Vec::new();
        if let Some(raw_ornaments) = obj.get("ornaments").and_then(Value::as_array) {
            if raw_ornaments.len() > MAX_SKIN_ORNAMENTS {
                return Err(SkinError::InvalidOrnament(format!(
                    "too many ornaments ({} > {MAX_SKIN_ORNAMENTS})",
                    raw_ornaments.len()
                )));
            }
            for item in raw_ornaments {
                let item_obj = item.as_object().ok_or_else(|| {
                    SkinError::InvalidOrnament("ornament entry must be a JSON object".into())
                })?;
                let orn = parse_ornament(item_obj)?;
                orn.validate()?;
                ornaments.push(orn);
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
    last_fallback_notice: Option<String>,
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
            last_fallback_notice: None,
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
            last_fallback_notice: None,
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
            skin.last_fallback_notice = Some(notice.clone());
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
        self.last_fallback_notice = None;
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

        // Strip any prior decorative ornaments before re-applying cleanly.
        scene
            .quads
            .retain(|q| q.kind != "ornament_z25_passthrough");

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
                        "ornament_z25_passthrough",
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
    pub const fn chrome(&self) -> &SkinChromeTokens {
        &self.spec.chrome
    }

    #[must_use]
    pub fn ornaments(&self) -> &[SkinOrnamentSpec] {
        &self.spec.ornaments
    }

    #[must_use]
    pub fn last_fallback_notice(&self) -> Option<&str> {
        self.last_fallback_notice.as_deref()
    }

    /// Canonical default skin identifier for a given display mode.
    #[must_use]
    pub const fn default_skin_for_mode(mode: DisplayMode) -> &'static str {
        match mode {
            DisplayMode::Boring => DEFAULT_BORING_SKIN,
            DisplayMode::Fun => DEFAULT_FUN_SKIN,
        }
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
                let lower = k.to_ascii_lowercase();
                if let Some(&forbidden) = FORBIDDEN_SKIN_KEYS.iter().find(|&&f| f == lower) {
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
            let lower = s.to_ascii_lowercase();
            if lower.contains("http://")
                || lower.contains("https://")
                || lower.contains("file://")
                || lower.contains("javascript:")
                || s.contains("..")
            {
                return Err(SkinError::ForbiddenField("remote_or_traversal_uri"));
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
    let parse_opt = |key: &str, current: ColorRgba| -> Result<ColorRgba, SkinError> {
        match overrides.get(key) {
            None => Ok(current),
            Some(Value::String(hex)) => Ok(parse_hex_rgba(hex)?),
            Some(_) => Err(SkinError::InvalidToken(format!(
                "token '{key}' must be a hex color string"
            ))),
        }
    };
    tokens.bg = parse_opt("bg", tokens.bg)?;
    tokens.panel = parse_opt("panel", tokens.panel)?;
    tokens.panel_2 = parse_opt("panel_2", tokens.panel_2)?;
    tokens.term_bg = parse_opt("term_bg", tokens.term_bg)?;
    tokens.border = parse_opt("border", tokens.border)?;
    tokens.border_hi = parse_opt("border_hi", tokens.border_hi)?;
    tokens.text = parse_opt("text", tokens.text)?;
    tokens.muted = parse_opt("muted", tokens.muted)?;
    tokens.accent = parse_opt("accent", tokens.accent)?;
    tokens.accent_2 = parse_opt("accent_2", tokens.accent_2)?;
    tokens.ok = parse_opt("ok", tokens.ok)?;
    tokens.warn = parse_opt("warn", tokens.warn)?;
    tokens.err = parse_opt("err", tokens.err)?;
    tokens.idle = parse_opt("idle", tokens.idle)?;
    tokens.surface = parse_opt("surface", tokens.surface)?;
    tokens.chrome = parse_opt("chrome", tokens.chrome)?;
    tokens.swatch = parse_opt("swatch", tokens.swatch)?;
    Ok(())
}

fn parse_ornament(obj: &serde_json::Map<String, Value>) -> Result<SkinOrnamentSpec, SkinError> {
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| SkinError::InvalidOrnament("missing ornament 'id'".into()))?
        .to_owned();
    let x = obj
        .get("x")
        .and_then(Value::as_f64)
        .ok_or_else(|| SkinError::InvalidOrnament("missing ornament 'x'".into()))?;
    let y = obj
        .get("y")
        .and_then(Value::as_f64)
        .ok_or_else(|| SkinError::InvalidOrnament("missing ornament 'y'".into()))?;
    let width = obj
        .get("width")
        .and_then(Value::as_f64)
        .ok_or_else(|| SkinError::InvalidOrnament("missing ornament 'width'".into()))?;
    let height = obj
        .get("height")
        .and_then(Value::as_f64)
        .ok_or_else(|| SkinError::InvalidOrnament("missing ornament 'height'".into()))?;
    let color_hex = obj
        .get("color")
        .and_then(Value::as_str)
        .ok_or_else(|| SkinError::InvalidOrnament("missing ornament 'color'".into()))?;
    let color = parse_hex_rgba(color_hex)?;
    let z_index = obj
        .get("z_index")
        .and_then(Value::as_u64)
        .map(|v| {
            u16::try_from(v)
                .map_err(|_| SkinError::InvalidOrnament("ornament z_index out of range".into()))
        })
        .transpose()?
        .unwrap_or(ORNAMENT_Z_INDEX);
    let pointer_events = obj
        .get("pointer_events")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(SkinOrnamentSpec {
        id,
        x,
        y,
        width,
        height,
        color,
        z_index,
        pointer_events,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_skin_is_boring_with_zero_ornaments() {
        let skin = MuxSkin::boring_default();
        assert_eq!(skin.mode(), DisplayMode::Boring);
        assert_eq!(skin.active_id(), DEFAULT_BORING_SKIN);
        assert!(skin.ornaments().is_empty());
        assert_eq!(skin.chrome().ornament_z_index, ORNAMENT_Z_INDEX);
    }

    #[test]
    fn corrupt_skin_json_falls_back_to_clean_studio() {
        let reg = PaletteRegistry::new();
        let mut skin = MuxSkin::boring_default();
        let res = skin.apply_spec(MuxSkinSpec::from_json("{not valid", &reg), true);
        assert!(res.fell_back_to_boring);
        assert_eq!(res.active_skin_id, DEFAULT_BORING_SKIN);
        assert!(skin.last_fallback_notice().is_some());
    }
}
