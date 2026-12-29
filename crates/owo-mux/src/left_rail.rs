//! Variant `#16` Left Rail: `92px` status strip, `62px` `<host> · <workspace>` tiles,
//! inline session/folder rename, `Cmd+Shift+N` new folder, safe-ungroup folder delete,
//! and consolidated `4x2` keybar with twin `3x2` pixel pips (`OwO-Workshop/owo-core-v2#10`).

use std::sync::OnceLock;

use owo_ctl::agent_registry::AgentRegistry;
use owo_ctl::{contains_raw_secret, LayoutRect};
use serde::{Deserialize, Serialize};

use crate::anim::{derive_anim_seed, OrganicAnim, SeededAnimation};
use crate::atlas_cache::{BuddyBadge, BuddyCatalog, BuddyPose, BuddyStyle, ALL_BUDDIES};
use crate::biome_art::{
    append_biome_frame_texture, append_habitat_hearts, append_habitat_room_scene_with_props,
    build_delete_fx_overlay, BiomeArtHandle, HabitatPropRenderState, HABITAT_HEARTS_MAX,
};
use crate::headless::{SESSION_TILE_HEIGHT, STATUS_STRIP_HEIGHT};
use crate::palette::ResolvedTheme;
use crate::px_icon::{
    push_px_icon, status_pip_sprite, BuddyAccessory, BuddyHat, PxIcon, StatusPipKind,
};
use crate::render_target::{
    push_pixel_scrollbar, ColorRgba, PixelScrollbarParams, Rect, RenderScene, SceneGlow, SceneQuad,
    SceneText, TextAlign, Z_PANEL,
};
use crate::right_panel::is_light_theme;
use crate::text_editor::{clamp_utf8_cursor, TextEditor};

/// Keybar grid columns (`4x2` symmetrical cluster).
/// Canonical `4x2` keybar geometry constants.
const LEFT_RAIL_SCROLLBAR_GUTTER: f64 = 10.0;
const LEFT_RAIL_FOLDER_HDR_H: f64 = 24.0;
const LEFT_RAIL_FOLDER_EMPTY_H: f64 = 28.0;
const LEFT_RAIL_FOLDER_HDR_GAP: f64 = 6.0;
const LEFT_RAIL_ITEM_GAP: f64 = 7.0;

pub const KEYBAR_COLS: usize = 4;

/// Keybar grid rows (`4x2` symmetrical cluster).
pub const KEYBAR_ROWS: usize = 2;

/// Total keycaps in the Variant `#16` `4x2` keybar.
pub const KEYBAR_KEY_COUNT: usize = KEYBAR_COLS * KEYBAR_ROWS;

/// Individual keycap height in logical points (`prototype-16.html` line 2507).
pub const KEYCAP_HEIGHT: f64 = 24.0;

/// Gap between keycaps in logical points (`prototype-16.html` line 2494).
pub const KEYCAP_GAP: f64 = 5.0;

/// Twin double-tap pixel pip width (`3px`) and height (`2px`) (`prototype-16.html` lines 2554-2557).
pub const TWIN_PIP_WIDTH: f64 = 3.0;
pub const TWIN_PIP_HEIGHT: f64 = 2.0;
pub const TWIN_PIP_STEP_X: f64 = 5.0;

/// Default primary folder name matching Variant `#16`.
pub const DEFAULT_FOLDER_NAME: &str = "OwO";

/// Safe-ungroup fallback folder name when the final folder containing sessions is deleted.
pub const FALLBACK_UNFILED_FOLDER: &str = "Unfiled";

/// Minimum local X coordinate (in logical points) for the habitat walker inside the `268x92` stage.
pub const HABITAT_STAGE_MIN_X: f64 = 22.0;

/// Maximum local X coordinate (in logical points) for the habitat walker inside the `268x92` stage.
pub const HABITAT_STAGE_MAX_X: f64 = 206.0;

/// Smooth pixel walk speed per `120ms` habitat tick (`prototype-16.html:10627`).
pub const HABITAT_WALK_SPEED_PX_PER_TICK: f64 = 3.5;

/// Canonical habitat simulation cadence in milliseconds (`prototype-16.html:10689`).
pub const HABITAT_TICK_MS: u64 = 120;

/// Display TTL for live `owo-buddyd` ambient quips in habitat and Helper hallway bubbles.
pub const AMBIENT_QUIP_TTL_MS: u64 = 6_000;

/// Monospace `0xProto-Bold` advance at `9.0px` (`5.58px`), rounded up to prevent bubble overflow.
const HABITAT_BUBBLE_CHAR_ADVANCE_PX: f64 = 5.6;
const HABITAT_BUBBLE_MAX_W: f64 = 160.0;
const HABITAT_BUBBLE_MAX_FIT_CHARS: usize = 27;

/// Returns the visible character window for a single-line speech bubble that overflows `max_chars`.
///
/// Uses Unicode scalar `.chars()` boundaries (never byte slices) so emoji and multi-byte UTF-8
/// never panic. Under `reduce_motion`, overflowing text freezes on a static prefix plus `'…'`.
/// Otherwise, it dwells at start (`1400ms`), scrolls (`165ms/char`), dwells at end (`1200ms`),
/// and loops cleanly back to the start.
#[must_use]
pub fn marquee_visible_text(
    text: &str,
    max_chars: usize,
    now_ms: u64,
    reduce_motion: bool,
) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_owned();
    }
    if reduce_motion {
        if max_chars == 1 {
            return chars.into_iter().take(1).collect();
        }
        let mut out: String = chars.into_iter().take(max_chars - 1).collect();
        out.push('…');
        return out;
    }

    const START_DWELL_MS: u64 = 1_400;
    const STEP_MS: u64 = 165;
    const END_DWELL_MS: u64 = 1_200;

    let overflow = chars.len() - max_chars;
    let scroll_ms = (overflow as u64).saturating_mul(STEP_MS);
    let cycle_ms = START_DWELL_MS
        .saturating_add(scroll_ms)
        .saturating_add(END_DWELL_MS);
    let t = now_ms % cycle_ms;
    let offset = if t < START_DWELL_MS {
        0
    } else if t < START_DWELL_MS.saturating_add(scroll_ms) {
        usize::try_from((t - START_DWELL_MS) / STEP_MS)
            .unwrap_or(overflow)
            .saturating_add(1)
            .min(overflow)
    } else {
        overflow
    };

    chars.into_iter().skip(offset).take(max_chars).collect()
}

fn habitat_bubble_visible_text_and_align(
    bubble_text: &str,
    inner_w: f64,
    now_ms: u64,
    reduce_motion: bool,
) -> (String, TextAlign) {
    let max_chars = ((inner_w / HABITAT_BUBBLE_CHAR_ADVANCE_PX).floor() as usize).max(4);
    if bubble_text.chars().count() > max_chars {
        (
            marquee_visible_text(bubble_text, max_chars, now_ms, reduce_motion),
            TextAlign::Left,
        )
    } else {
        (bubble_text.to_owned(), TextAlign::Center)
    }
}

/// Live Tamagotchi stats projected from `owo-buddyd` `buddy.ambient.stats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuddyAmbientStats {
    pub happiness: u8,
    pub energy: u8,
    pub focus_xp: u64,
    pub hearts: u8,
}

/// Live `owo-buddyd` `buddy.ambient` state projected into [`HabitatState`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuddyAmbientProjection {
    pub pose: Option<String>,
    pub animation: Option<String>,
    pub marker: Option<String>,
    pub quip: Option<String>,
    pub brain: Option<String>,
    pub stats: Option<BuddyAmbientStats>,
    pub hearts: Option<u8>,
    pub sleeping: bool,
    pub model_loaded: Option<bool>,
    pub inference_device: Option<String>,
    pub fallback_reason: Option<String>,
}

fn builtin_agent_registry() -> &'static AgentRegistry {
    static BUILTIN: OnceLock<AgentRegistry> = OnceLock::new();
    BUILTIN.get_or_init(AgentRegistry::with_builtins)
}

/// Open session workload kind mapped to Boring monograms via [`AgentRegistry`]
/// (`SHE`/`CLA`/`COD`/`AGY`/`GEM`/`OPC`/`AID`/`KIM`/`GRO`/`PRT`/`OSR`, plus custom manifests like `pi`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SessionKind {
    #[default]
    Shell,
    Print,
    ExternalApp(String),
    RegisteredSurface(String),
    Agent(String),
}

/// Derives a crisp 3-character uppercase ASCII monogram for a docked external-app service ID
/// (e.g., `"osrs"` -> `"OSR"`).
#[must_use]
pub fn external_app_monogram(service_id: &str) -> String {
    let mono: String = service_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(3)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if mono.is_empty() {
        "APP".to_owned()
    } else {
        mono
    }
}

impl Serialize for SessionKind {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::ExternalApp(svc) => serializer.serialize_str(&format!("external:{svc}")),
            Self::RegisteredSurface(id) => serializer.serialize_str(&format!("surface:{id}")),
            _ => serializer.serialize_str(self.as_slug()),
        }
    }
}

impl<'de> Deserialize<'de> for SessionKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from_wire_slug(&raw))
    }
}

impl SessionKind {
    /// Convenience constructor normalizing `slug` through [`Self::from_agent_type`].
    #[must_use]
    pub fn agent(slug: impl AsRef<str>) -> Self {
        Self::from_agent_type(slug.as_ref())
    }

    /// Canonical flat wire slug (`"shell"`, `"print"`, external app service ID, or agent slug).
    #[must_use]
    pub fn as_slug(&self) -> &str {
        match self {
            Self::Shell => "shell",
            Self::Print => "print",
            Self::ExternalApp(svc) => svc.as_str(),
            Self::RegisteredSurface(id) => id.as_str(),
            Self::Agent(slug) => slug.as_str(),
        }
    }

    /// Returns `true` when this session is backed by a non-PTY view.
    #[must_use]
    pub const fn is_non_pty(&self) -> bool {
        matches!(
            self,
            Self::Print | Self::ExternalApp(_) | Self::RegisteredSurface(_)
        )
    }

    /// Returns the owning `service_id` when this kind is [`Self::ExternalApp`].
    #[must_use]
    pub fn external_app_service_id(&self) -> Option<&str> {
        match self {
            Self::ExternalApp(svc) => Some(svc.as_str()),
            _ => None,
        }
    }

    /// Returns `true` when this kind is [`Self::Agent`] matching `slug` case-insensitively.
    #[must_use]
    pub fn is_agent(&self, slug: &str) -> bool {
        matches!(self, Self::Agent(s) if s.eq_ignore_ascii_case(slug))
    }

    /// Parses a persisted flat-string wire slug (`"open_code"` -> `Agent("opencode")`,
    /// `"external:osrs"` -> `ExternalApp("osrs")`, valid unknown future slugs -> `Agent(slug)`,
    /// invalid/secret strings -> `Shell` so `PersistedMuxWorkspace` never fails to load).
    #[must_use]
    pub fn from_wire_slug(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        if let Some(svc) = lower.strip_prefix("external:") {
            let trimmed = svc.trim();
            if !trimmed.is_empty()
                && !contains_raw_secret(trimmed)
                && owo_ctl::is_valid_service_id(trimmed)
            {
                return Self::ExternalApp(trimmed.to_owned());
            }
            return Self::Shell;
        }
        if let Some(adapter) = lower.strip_prefix("surface:") {
            let trimmed = adapter.trim();
            if !trimmed.is_empty()
                && !contains_raw_secret(trimmed)
                && owo_ctl::is_valid_service_id(trimmed)
            {
                return Self::RegisteredSurface(trimmed.to_owned());
            }
            return Self::Shell;
        }
        Self::from_agent_type(raw)
    }

    /// Resolves the Boring monogram through `registry` (`SHE`, `PRT`, `OSR`, `OPC`, `KIM`, `GRO`, …).
    #[must_use]
    pub fn monogram_with_registry(&self, registry: &AgentRegistry) -> String {
        match self {
            Self::Shell => "SHE".to_owned(),
            Self::Print => "PRT".to_owned(),
            Self::ExternalApp(svc) => external_app_monogram(svc),
            Self::RegisteredSurface(id) => external_app_monogram(id),
            Self::Agent(slug) => registry.monogram_for(slug),
        }
    }

    /// Resolves the Boring monogram using the cached built-in [`AgentRegistry`] seed.
    #[must_use]
    pub fn monogram(&self) -> String {
        self.monogram_with_registry(builtin_agent_registry())
    }

    /// Infers [`SessionKind`] from an open or canonical agent type slug.
    #[must_use]
    pub fn from_agent_type(agent_type: &str) -> Self {
        let lower = agent_type.trim().to_ascii_lowercase();
        if lower.is_empty() || lower == "shell" || lower == "generic_shell" {
            return Self::Shell;
        }
        if lower == "print" || lower == "prt" || lower.starts_with("print:") {
            return Self::Print;
        }
        if contains_raw_secret(&lower) {
            return Self::Shell;
        }
        let normalized = owo_ctl::agent_profile::normalize_agent_slug(&lower);
        if normalized == "shell" {
            Self::Shell
        } else {
            Self::Agent(normalized)
        }
    }
}

/// Which alcove prop slot inside the habitat diorama was interacted with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HabitatPropSide {
    Left,
    Right,
}

/// Static metadata for one biome habitat alcove prop (`prototype-16.html:6315-6790`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HabitatPropMeta {
    pub prop_id: &'static str,
    pub label: &'static str,
    pub quip: &'static str,
}

/// Projected FSM state for one habitat alcove prop (local toggle or `owo-buddyd` `prop_states`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HabitatPropFsmView {
    pub prop_id: String,
    pub state: String,
    pub animation: String,
    pub quip: Option<String>,
    pub active: bool,
    pub transitions: u64,
}

/// Resolves a buddy hat for `biome_id` while honoring `mux.buddy_gear`.
///
/// - [`BuddyHat::None`] ALWAYS stays [`BuddyHat::None`] (never overridden by biome auto-hats).
/// - [`BuddyHat::Auto`] maps `"christmas"` -> [`BuddyHat::Santa`], `"deep-ocean"` ->
///   [`BuddyHat::Scuba`], and `"halloween"` -> [`BuddyHat::Witch`] ONLY when `buddy_gear_enabled`
///   is `true`; otherwise resolves to [`BuddyHat::None`].
/// - Any explicit hat variant is returned unchanged.
#[must_use]
pub fn resolve_habitat_hat(hat: BuddyHat, biome_id: &str, buddy_gear_enabled: bool) -> BuddyHat {
    resolve_habitat_hat_with_art(hat, biome_id, None, buddy_gear_enabled)
}

/// Resolves a buddy hat for `biome_id`, honoring an optional instance-local [`BiomeArtHandle`]'s
/// declared `biome_auto_hat` before canonical defaults.
#[must_use]
pub fn resolve_habitat_hat_with_art(
    hat: BuddyHat,
    biome_id: &str,
    art: Option<&BiomeArtHandle>,
    buddy_gear_enabled: bool,
) -> BuddyHat {
    match hat {
        BuddyHat::Auto if buddy_gear_enabled => {
            if let Some(slug) = crate::biome_art::biome_auto_hat_slug(art) {
                return BuddyHat::from_id(slug);
            }
            match biome_id {
                "christmas" => BuddyHat::Santa,
                "deep-ocean" => BuddyHat::Scuba,
                "halloween" => BuddyHat::Witch,
                _ => BuddyHat::None,
            }
        }
        BuddyHat::Auto => BuddyHat::None,
        other => other,
    }
}

/// Single authoritative speech bubble, pose, and marker store fed exclusively by `owo-buddyd`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuddyBubble {
    pub text: Option<String>,
    pub pose: Option<String>,
    pub animation: Option<String>,
    pub marker: Option<String>,
    pub sleeping: bool,
}

/// Interactive living Habitat Diorama state (`prototype-16.html` lines 10454-10689).
#[derive(Debug, Clone, PartialEq)]
pub struct HabitatState {
    pub x: f64,
    pub target_x: f64,
    pub hop_y: f64,
    pub facing_right: bool,
    pub helper_buddy_idx: usize,
    helper_buddy_override: Option<String>,
    pub hat: BuddyHat,
    pub accessory: BuddyAccessory,
    pub bubble: BuddyBubble,
    pub is_alert: bool,
    pub alert_session_id: Option<String>,
    pub last_tick_ms: u64,
    pub next_wander_ms: u64,
    pub left_prop: HabitatPropFsmView,
    pub right_prop: HabitatPropFsmView,
    ambient: BuddyAmbientProjection,
    hearts_local: u8,
    biome_id: String,
    step_phase: u8,
    react_ticks: u8,
    react_accum_ms: u64,
    wander_seq: u32,
}

impl Default for HabitatState {
    fn default() -> Self {
        Self {
            x: 110.0,
            target_x: 110.0,
            hop_y: 0.0,
            facing_right: true,
            helper_buddy_idx: 1, // owo_bot
            helper_buddy_override: None,
            hat: BuddyHat::Auto,
            accessory: BuddyAccessory::None,
            bubble: BuddyBubble::default(),
            is_alert: false,
            alert_session_id: None,
            last_tick_ms: 0,
            next_wander_ms: 1_800,
            left_prop: HabitatPropFsmView::default(),
            right_prop: HabitatPropFsmView::default(),
            ambient: BuddyAmbientProjection::default(),
            hearts_local: 2,
            biome_id: "ancient-temple".to_owned(),
            step_phase: 0,
            react_ticks: 0,
            react_accum_ms: 0,
            wander_seq: 0,
        }
    }
}

impl HabitatState {
    /// Returns `true` while the habitat buddy is actively walking, hopping, reacting,
    /// or scrolling an overflowing speech bubble.
    #[must_use]
    pub fn is_moving(&self) -> bool {
        (self.x - self.target_x).abs() > 0.5
            || self.hop_y.abs() > 0.1
            || self.react_ticks > 0
            || self
                .bubble
                .text
                .as_deref()
                .is_some_and(|t| t.chars().count() > HABITAT_BUBBLE_MAX_FIT_CHARS)
    }

    /// Returns the single authoritative `owo-buddyd` bubble store.
    #[must_use]
    pub const fn bubble(&self) -> &BuddyBubble {
        &self.bubble
    }

    /// Returns the latest live `owo-buddyd` `buddy.ambient` projection.
    #[must_use]
    pub const fn ambient(&self) -> &BuddyAmbientProjection {
        &self.ambient
    }

    /// Mutable access to the live `buddy.ambient` projection.
    pub fn ambient_mut(&mut self) -> &mut BuddyAmbientProjection {
        &mut self.ambient
    }

    /// Current `0..=3` filled heart count (live `buddy.ambient` authoritative, local fallback).
    #[must_use]
    pub fn hearts(&self) -> u8 {
        self.ambient
            .hearts
            .or_else(|| self.ambient.stats.map(|s| s.hearts))
            .unwrap_or(self.hearts_local)
            .min(HABITAT_HEARTS_MAX)
    }

    /// Applies optimistic click-to-fill heart feedback (`+1` clamped at `3`; hop/sparkle at `3`).
    pub fn interact_hearts(&mut self) -> (u8, bool) {
        let cur = self.hearts();
        let already_full = cur >= HABITAT_HEARTS_MAX;
        let next = cur.saturating_add(1).min(HABITAT_HEARTS_MAX);
        self.hearts_local = next;
        if self.ambient.hearts.is_some() {
            self.ambient.hearts = Some(next);
        }
        if let Some(ref mut stats) = self.ambient.stats {
            stats.hearts = next;
        }
        self.react_ticks = if already_full { 8 } else { 5 };
        self.react_accum_ms = 0;
        self.hop_y = if already_full { -7.0 } else { -5.0 };
        if already_full {
            self.ambient.marker = Some("sparkle".to_owned());
            self.bubble.marker = Some("sparkle".to_owned());
        }
        (next, already_full)
    }
    /// Returns the slug of the currently active helper buddy (runtime override or canonical).
    #[must_use]
    pub fn helper_buddy_id(&self) -> &str {
        if let Some(ref custom) = self.helper_buddy_override {
            return custom.as_str();
        }
        ALL_BUDDIES[self.helper_buddy_idx % ALL_BUDDIES.len()].id
    }

    /// Sets the active helper buddy by canonical or runtime-loaded pack slug.
    pub fn set_helper_buddy_id(&mut self, buddy_id: &str) {
        if let Some(idx) = BuddyCatalog::index_of(buddy_id) {
            self.helper_buddy_idx = idx;
            self.helper_buddy_override = None;
        } else if !buddy_id.is_empty() {
            self.helper_buddy_override = Some(buddy_id.to_owned());
        }
    }

    /// Resolves effective hat for `biome_id` with `mux.buddy_gear` enabled.
    /// Never overrides an explicit [`BuddyHat::None`].
    #[must_use]
    pub fn effective_hat(&self, biome_id: &str) -> BuddyHat {
        self.effective_hat_with_gear(biome_id, true)
    }

    /// Resolves effective hat for `biome_id`, honoring `mux.buddy_gear` (`buddy_gear_enabled`).
    /// Never overrides an explicit [`BuddyHat::None`].
    #[must_use]
    pub fn effective_hat_with_gear(&self, biome_id: &str, buddy_gear_enabled: bool) -> BuddyHat {
        resolve_habitat_hat(self.hat, biome_id, buddy_gear_enabled)
    }

    /// Resolves effective hat for `biome_id` using an optional instance-local [`BiomeArtHandle`].
    #[must_use]
    pub fn effective_hat_with_gear_and_art(
        &self,
        biome_id: &str,
        art: Option<&BiomeArtHandle>,
        buddy_gear_enabled: bool,
    ) -> BuddyHat {
        resolve_habitat_hat_with_art(self.hat, biome_id, art, buddy_gear_enabled)
    }

    /// Projected prop FSM render state passed into [`append_habitat_room_scene_with_props`].
    #[must_use]
    pub const fn prop_render_state(&self) -> HabitatPropRenderState {
        HabitatPropRenderState {
            left_active: self.left_prop.active,
            right_active: self.right_prop.active,
        }
    }

    /// Static `(left, right)` alcove prop metadata across all 10 Variant `#16` biomes
    /// (`prototype-16.html:6315-6790`).
    #[must_use]
    pub fn biome_props(biome_id: &str) -> (HabitatPropMeta, HabitatPropMeta) {
        match biome_id {
            "space" => (
                HabitatPropMeta {
                    prop_id: "telemetry-console",
                    label: "Telemetry Console",
                    quip: "checking console LEDs",
                },
                HabitatPropMeta {
                    prop_id: "power-core",
                    label: "Power Core",
                    quip: "tuning power core",
                },
            ),
            "christmas" => (
                HabitatPropMeta {
                    prop_id: "twinkling-pine-tree",
                    label: "Twinkling Pine Tree",
                    quip: "admiring pine lights",
                },
                HabitatPropMeta {
                    prop_id: "cozy-hearth",
                    label: "Cozy Hearth",
                    quip: "toasting by hearth",
                },
            ),
            "cozy-studio" => (
                HabitatPropMeta {
                    prop_id: "brass-desk-lamp",
                    label: "Brass Desk Lamp",
                    quip: "adjusting desk lamp",
                },
                HabitatPropMeta {
                    prop_id: "coffee-mug-succulent",
                    label: "Coffee Mug & Succulent",
                    quip: "sipping pixel brew",
                },
            ),
            "deep-ocean" => (
                HabitatPropMeta {
                    prop_id: "swaying-kelp",
                    label: "Swaying Kelp",
                    quip: "drifting by kelp",
                },
                HabitatPropMeta {
                    prop_id: "glowing-coral-anemone",
                    label: "Glowing Coral Anemone",
                    quip: "poking glowing coral",
                },
            ),
            "sakura-shrine" => (
                HabitatPropMeta {
                    prop_id: "paper-lantern",
                    label: "Paper Lantern",
                    quip: "watching lantern glow",
                },
                HabitatPropMeta {
                    prop_id: "blooming-bonsai",
                    label: "Blooming Bonsai",
                    quip: "sniffing bonsai petals",
                },
            ),
            "cyber-arcade" => (
                HabitatPropMeta {
                    prop_id: "mini-arcade-cabinet",
                    label: "Mini Arcade Cabinet",
                    quip: "beating high score",
                },
                HabitatPropMeta {
                    prop_id: "coin-dispenser",
                    label: "Coin Dispenser",
                    quip: "jiggling coin slot",
                },
            ),
            "enchanted-forest" => (
                HabitatPropMeta {
                    prop_id: "glowing-mushrooms",
                    label: "Glowing Mushrooms",
                    quip: "poking glowing shroom",
                },
                HabitatPropMeta {
                    prop_id: "fairy-tree-hollow",
                    label: "Fairy Tree Hollow",
                    quip: "peeking fairy hollow",
                },
            ),
            "fourth-of-july" => (
                HabitatPropMeta {
                    prop_id: "firework-mortar",
                    label: "Firework Mortar",
                    quip: "lighting pixel fireworks!",
                },
                HabitatPropMeta {
                    prop_id: "festive-flag-post",
                    label: "Festive Flag Post",
                    quip: "waving star-spangled flag!",
                },
            ),
            "halloween" => (
                HabitatPropMeta {
                    prop_id: "flickering-jack-o-lantern",
                    label: "Flickering Jack-o-Lantern",
                    quip: "boo! cozy pumpkin glow",
                },
                HabitatPropMeta {
                    prop_id: "haunted-tombstone",
                    label: "Haunted Tombstone",
                    quip: "spooky bats overhead!",
                },
            ),
            _ => (
                HabitatPropMeta {
                    prop_id: "temple-brazier",
                    label: "Temple Brazier",
                    quip: "warming by the torch",
                },
                HabitatPropMeta {
                    prop_id: "mossy-rune-totem",
                    label: "Mossy Rune Totem",
                    quip: "reading rune totem",
                },
            ),
        }
    }

    /// Returns static prop metadata for `biome_id` and `side`.
    #[must_use]
    pub fn biome_prop(biome_id: &str, side: HabitatPropSide) -> HabitatPropMeta {
        let (left, right) = Self::biome_props(biome_id);
        match side {
            HabitatPropSide::Left => left,
            HabitatPropSide::Right => right,
        }
    }

    /// Biome-aware ambient thought quip for all 10 Variant `#16` biomes.
    #[must_use]
    pub fn biome_thought(biome_id: &str) -> &'static str {
        match biome_id {
            "space" => "ooh, space!",
            "christmas" => "cozy by the tree!",
            "cozy-studio" => "warm desk lamp...",
            "deep-ocean" => "sonar pings look clear!",
            "sakura-shrine" => "petals drifting by...",
            "cyber-arcade" => "ready player one!",
            "enchanted-forest" => "glowing shrooms!",
            "fourth-of-july" => "fireworks tonight!",
            "halloween" => "spooky builds ahead!",
            _ => "ooh, temple!",
        }
    }
}

/// Session execution health pip state (6 semantic lamp states + Idle).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Running,
    Thinking,
    Happy,
    NeedsAttention,
    Idle,
    Sleeping,
    Error,
}

impl SessionStatus {
    #[must_use]
    pub const fn pip_color(self, theme: &ResolvedTheme) -> ColorRgba {
        match self {
            Self::Running => theme.tokens.ok,
            Self::Thinking => theme.tokens.accent_2,
            Self::Happy => theme.tokens.accent,
            Self::NeedsAttention => theme.tokens.warn,
            Self::Error => theme.tokens.err,
            Self::Idle => theme.tokens.idle,
            Self::Sleeping => ColorRgba::rgba(
                theme.tokens.idle.r,
                theme.tokens.idle.g,
                theme.tokens.idle.b,
                158,
            ),
        }
    }

    #[must_use]
    pub const fn pip_kind(self) -> StatusPipKind {
        match self {
            Self::Running => StatusPipKind::Ok,
            Self::Thinking => StatusPipKind::Thinking,
            Self::Happy => StatusPipKind::Happy,
            Self::NeedsAttention => StatusPipKind::Warn,
            Self::Idle => StatusPipKind::Idle,
            Self::Sleeping => StatusPipKind::Sleeping,
            Self::Error => StatusPipKind::Err,
        }
    }

    /// Compact status word rendered on Variant `#16` session cards.
    #[must_use]
    pub const fn status_tag(self) -> &'static str {
        match self {
            Self::Running => "working",
            Self::Thinking => "thinking",
            Self::Happy => "done",
            Self::Idle => "idle",
            Self::Sleeping => "sleep",
            Self::NeedsAttention => "attn",
            Self::Error => "error",
        }
    }
}

/// Orthogonal multi-box transport link state (`CHARTER.md` §3 / `owo-ptyd`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLinkState {
    #[default]
    Connected,
    Reconnecting,
    Disconnected,
}

/// Session entry rendered as a `62px` `<host> · <workspace>` tile in the left rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionItem {
    pub id: String,
    pub name: String,
    pub folder: String,
    pub host: String,
    pub workspace: String,
    pub agent_type: String,
    pub kind: SessionKind,
    pub status: SessionStatus,
    pub link_state: SessionLinkState,
    pub disconnected: bool,
    pub ctx_pct: Option<u8>,
    pub buddy_id: String,
    pub hat: BuddyHat,
    pub accessory: BuddyAccessory,
    pub dynamic_title: Option<String>,
    pub title_pinned: bool,
}

impl SessionItem {
    /// Returns `Some(folder_name)` when this session belongs to a folder, or `None` when it is
    /// a top-level ungrouped session tile.
    #[must_use]
    pub fn folder_id(&self) -> Option<&str> {
        let trimmed = self.folder.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    /// Returns `true` when this session sits at the top level outside any folder.
    #[must_use]
    pub fn is_ungrouped(&self) -> bool {
        self.folder.trim().is_empty()
    }

    /// Canonical Variant `#16` `<host> · <workspace>` tile subtitle.
    #[must_use]
    pub fn address_label(&self) -> String {
        format!("{} · {}", self.host, self.workspace)
    }

    /// Returns `true` when the session's transport link is disconnected.
    #[must_use]
    pub const fn is_disconnected(&self) -> bool {
        self.disconnected || matches!(self.link_state, SessionLinkState::Disconnected)
    }

    /// Maps session execution & link state to canonical buddy sheet pose row and corner badge.
    #[must_use]
    pub const fn buddy_pose_and_badge(&self) -> (BuddyPose, BuddyBadge) {
        if matches!(self.status, SessionStatus::Error) {
            (BuddyPose::Alarmed, BuddyBadge::AlarmQuestion)
        } else if matches!(self.status, SessionStatus::NeedsAttention) || self.is_disconnected() {
            (BuddyPose::Waving, BuddyBadge::AlertBang)
        } else if matches!(self.status, SessionStatus::Thinking) {
            (BuddyPose::Typing, BuddyBadge::ThinkingDots)
        } else if matches!(self.status, SessionStatus::Happy) {
            (BuddyPose::Waving, BuddyBadge::OkCheck)
        } else if matches!(self.status, SessionStatus::Idle | SessionStatus::Sleeping) {
            (BuddyPose::Snoozing, BuddyBadge::SleepZz)
        } else {
            (BuddyPose::Typing, BuddyBadge::None)
        }
    }

    /// Crisp Boring monogram replacing Fun sprites inside the `38x38` tile slot, resolved
    /// through `registry` (`opencode`->`"OPC"`, `kimi`->`"KIM"`, `grok`->`"GRO"`, `pi`->`"PI"`).
    #[must_use]
    pub fn monogram_with_registry(&self, registry: &AgentRegistry) -> String {
        match &self.kind {
            SessionKind::Print => "PRT".to_owned(),
            SessionKind::ExternalApp(svc) => external_app_monogram(svc),
            SessionKind::RegisteredSurface(id) => external_app_monogram(id),
            SessionKind::Agent(slug) => registry.monogram_for(slug),
            SessionKind::Shell => {
                let trimmed = self.agent_type.trim();
                if trimmed.is_empty()
                    || trimmed.eq_ignore_ascii_case("shell")
                    || trimmed.eq_ignore_ascii_case("generic_shell")
                {
                    "SHE".to_owned()
                } else {
                    registry.monogram_for(trimmed)
                }
            }
        }
    }

    /// Crisp Boring monogram replacing Fun sprites inside the `38x38` tile slot using cached built-ins.
    #[must_use]
    pub fn monogram(&self) -> String {
        self.monogram_with_registry(builtin_agent_registry())
    }
}

/// Collapsible session folder group in the left rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderGroup {
    pub id: String,
    pub name: String,
    pub collapsed: bool,
}

/// Active inline rename target (session tile or folder header).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineEditTarget {
    Session { id: String },
    Folder { id: String, original_name: String },
}

/// Ergonomic V16 inline rename target (`Session(id)` or `Folder(name)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineRenameTarget {
    Session(String),
    Folder(String),
}

impl From<&InlineEditTarget> for InlineRenameTarget {
    fn from(value: &InlineEditTarget) -> Self {
        match value {
            InlineEditTarget::Session { id } => Self::Session(id.clone()),
            InlineEditTarget::Folder { id, .. } => Self::Folder(id.clone()),
        }
    }
}

/// In-flight inline rename state backed by the unified [`TextEditor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineEditState {
    pub target: InlineEditTarget,
    pub editor: TextEditor,
}

impl InlineEditState {
    #[must_use]
    pub fn draft(&self) -> &str {
        self.editor.text()
    }
}

fn sanitize_inline_single_line(text: &str) -> String {
    text.chars()
        .filter(|&ch| ch != '\r' && ch != '\n')
        .collect()
}

fn inline_char_col(text: &str, byte_offset: usize, uppercase: bool) -> usize {
    let clamped = clamp_utf8_cursor(text, byte_offset);
    let prefix = text.get(..clamped).unwrap_or("");
    if uppercase {
        prefix.chars().flat_map(char::to_uppercase).count()
    } else {
        prefix.chars().count()
    }
}

fn append_inline_edit_selection(
    scene: &mut RenderScene,
    editor: &TextEditor,
    sel_id: String,
    text_rect: Rect,
    cell_w: f64,
    uppercase: bool,
    theme: &ResolvedTheme,
) {
    let Some(range) = editor.selection_range() else {
        return;
    };
    let start_col = inline_char_col(editor.text(), range.start, uppercase);
    let end_col = inline_char_col(editor.text(), range.end, uppercase);
    if end_col <= start_col {
        return;
    }
    let text_right = text_rect.right();
    let sel_x = (text_rect.x + (start_col as f64) * cell_w).min(text_right);
    let sel_end_x = (text_rect.x + (end_col as f64) * cell_w).min(text_right);
    let sel_w = (sel_end_x - sel_x).max(0.0);
    let sel_h = (text_rect.height - 2.0).max(8.0);
    if sel_w > 0.0 {
        let t = &theme.tokens;
        scene.push_quad(
            SceneQuad::new(
                sel_id,
                "decoration",
                sel_x,
                text_rect.y + 1.0,
                sel_w,
                sel_h,
                ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 90),
            )
            .with_z_layer(Z_PANEL),
        );
    }
}

fn append_inline_edit_caret(
    scene: &mut RenderScene,
    editor: &TextEditor,
    caret_id: String,
    text_rect: Rect,
    cell_w: f64,
    uppercase: bool,
    theme: &ResolvedTheme,
) {
    let col = inline_char_col(editor.text(), editor.cursor(), uppercase);
    let caret_x =
        (text_rect.x + (col as f64) * cell_w).min((text_rect.right() - 2.0).max(text_rect.x));
    let caret_h = (text_rect.height - 2.0).max(8.0);
    scene.push_quad(
        SceneQuad::new(
            caret_id,
            "decoration",
            caret_x,
            text_rect.y + 1.0,
            2.0,
            caret_h,
            theme.tokens.accent,
        )
        .with_z_layer(Z_PANEL),
    );
}

/// Result of committing an inline rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameOutcome {
    Session {
        id: String,
        from: String,
        to: String,
    },
    Folder {
        id: String,
        from: String,
        to: String,
    },
}

/// Safe-ungroup folder deletion report proving zero sessions were destroyed or orphaned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderDeleteOutcome {
    pub deleted_folder_id: String,
    pub deleted_folder: String,
    pub fallback_folder: Option<String>,
    pub moved_session_ids: Vec<String>,
}

/// Canonical 8 keys in the Variant `#16` `4x2` keybar (`prototype-16.html` lines 9678-9687).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeybarKeyId {
    CmdK,
    CmdN,
    CmdM,
    CmdU,
    CmdNav,
    CmdB,
    CmdR,
    CmdSlash,
}

/// Static layout descriptor for one keycap in the `4x2` keybar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeycapSpec {
    pub id: KeybarKeyId,
    pub rect_id: &'static str,
    pub label: &'static str,
    pub has_double_tap: bool,
    pub row: usize,
    pub col: usize,
}

/// Exact Variant `#16` `4x2` keybar specification with twin `3x2` pixel pips on double-tap keys
/// (`Cmd+K`, `Cmd+N`, `Cmd+M`, `Cmd+Nav`), plus `Cmd+U`, `Cmd+B`, `Cmd+R`, and `Cmd+/`.
pub const KEYBAR_SPECS: [KeycapSpec; KEYBAR_KEY_COUNT] = [
    KeycapSpec {
        id: KeybarKeyId::CmdK,
        rect_id: "keycap_k",
        label: "⌘K",
        has_double_tap: true,
        row: 0,
        col: 0,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdN,
        rect_id: "keycap_n",
        label: "⌘N",
        has_double_tap: true,
        row: 0,
        col: 1,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdM,
        rect_id: "keycap_m",
        label: "⌘M",
        has_double_tap: true,
        row: 0,
        col: 2,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdU,
        rect_id: "keycap_u",
        label: "⌘U",
        has_double_tap: false,
        row: 0,
        col: 3,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdNav,
        rect_id: "keycap_nav",
        label: "⌘↕",
        has_double_tap: true,
        row: 1,
        col: 0,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdB,
        rect_id: "keycap_b",
        label: "⌘B",
        has_double_tap: false,
        row: 1,
        col: 1,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdR,
        rect_id: "keycap_r",
        label: "⌘R",
        has_double_tap: false,
        row: 1,
        col: 2,
    },
    KeycapSpec {
        id: KeybarKeyId::CmdSlash,
        rect_id: "keycap_slash",
        label: "⌘/",
        has_double_tap: false,
        row: 1,
        col: 3,
    },
];

/// Target drop zone resolved during a live session drag in the left rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropTarget {
    /// Insert before or after a slot in the top-level ungrouped list (`folder: None`) or inside
    /// an existing folder (`folder: Some(name)`). Renders a horizontal insertion bar.
    ReorderSlot {
        folder: Option<String>,
        insert_index: usize,
    },
    /// Hover over the center ~50% of another ungrouped session tile to create a new Apple-style
    /// folder containing `[target_session_id, dragged_session_id]`. Renders an accent group ring.
    GroupWithSession(String),
    /// Hover over an existing folder header or empty folder body to append into that folder.
    IntoFolder(String),
}

impl DropTarget {
    /// Returns the highlighted folder name when this drop target targets an existing folder.
    #[must_use]
    pub fn folder_name(&self) -> Option<&str> {
        match self {
            Self::ReorderSlot { folder, .. } => folder.as_deref(),
            Self::IntoFolder(folder) => Some(folder.as_str()),
            Self::GroupWithSession(_) => None,
        }
    }
}

/// Outcome of completing a drag-and-drop session operation in the left rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionDropOutcome {
    Reordered {
        folder: Option<String>,
        index: usize,
    },
    MovedToFolder(String),
    CreatedFolder {
        folder: String,
        target_session_id: String,
        dragged_session_id: String,
    },
}

/// Live host & session metrics rendered inside the `268×92` Biome #1 (`Minimal`)
/// `STATUS_STRIP_HEIGHT` slot (`#596`, Figma Variant `#16` `6:393` & `5:177`).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemMetricsStripSnapshot<'a> {
    pub cpu_pct: u8,
    pub cpu_p_core_pct: Option<u8>,
    pub cpu_e_core_pct: Option<u8>,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub ram_pct: u8,
    pub ssd_used_gb: f32,
    pub ssd_total_gb: f32,
    pub ssd_pct: u8,
    pub live_sessions: usize,
    pub ctx_pct: Option<u8>,
    pub pace_5h_pct: Option<u8>,
    pub scheme_label: Option<&'a str>,
    pub is_live_sampled: bool,
}

/// Render configuration passed into [`LeftRailState::append_v16_left_rail_scene`].
#[derive(Debug, Clone, Copy)]
pub struct LeftRailRenderOptions<'a> {
    pub buddy_enabled: bool,
    pub pack_rev: u64,
    pub now_ms: u64,
    pub reduce_motion: bool,
    pub cmd_held: bool,
    pub auth_open: bool,
    pub settings_open: bool,
    pub palette_open: bool,
    pub helper_open: bool,
    pub session_picker_open: bool,
    pub monitor_open: bool,
    pub wire_open: bool,
    pub hovered_id: Option<&'a str>,
    pub hold_delete: Option<(&'a str, u64)>,
    pub buddy_catalog: Option<&'a BuddyCatalog>,
    pub buddy_gear_enabled: bool,
    pub agent_registry: Option<&'a AgentRegistry>,
    pub system_metrics: Option<SystemMetricsStripSnapshot<'a>>,
}

impl<'a> LeftRailRenderOptions<'a> {
    /// Creates default V16 left-rail render options for `buddy_enabled`.
    #[must_use]
    pub const fn new(buddy_enabled: bool) -> Self {
        Self {
            buddy_enabled,
            pack_rev: 1,
            now_ms: 0,
            reduce_motion: false,
            cmd_held: false,
            auth_open: false,
            settings_open: false,
            palette_open: false,
            helper_open: false,
            session_picker_open: false,
            monitor_open: false,
            wire_open: false,
            hovered_id: None,
            hold_delete: None,
            buddy_catalog: None,
            buddy_gear_enabled: true,
            agent_registry: None,
            system_metrics: None,
        }
    }

    #[must_use]
    pub const fn with_system_metrics(mut self, metrics: SystemMetricsStripSnapshot<'a>) -> Self {
        self.system_metrics = Some(metrics);
        self
    }

    #[must_use]
    pub const fn with_buddy_enabled(mut self, enabled: bool) -> Self {
        self.buddy_enabled = enabled;
        self
    }

    #[must_use]
    pub const fn with_clock(mut self, now_ms: u64, reduce_motion: bool) -> Self {
        self.now_ms = now_ms;
        self.reduce_motion = reduce_motion;
        self
    }

    #[must_use]
    pub const fn with_pack_rev(mut self, pack_rev: u64) -> Self {
        self.pack_rev = pack_rev;
        self
    }

    #[must_use]
    pub const fn with_cmd_held(mut self, cmd_held: bool) -> Self {
        self.cmd_held = cmd_held;
        self
    }

    #[must_use]
    pub const fn with_modals(mut self, auth_open: bool, settings_open: bool) -> Self {
        self.auth_open = auth_open;
        self.settings_open = settings_open;
        self
    }

    #[must_use]
    pub const fn with_overlay_flags(
        mut self,
        palette_open: bool,
        helper_open: bool,
        session_picker_open: bool,
        monitor_open: bool,
        wire_open: bool,
    ) -> Self {
        self.palette_open = palette_open;
        self.helper_open = helper_open;
        self.session_picker_open = session_picker_open;
        self.monitor_open = monitor_open;
        self.wire_open = wire_open;
        self
    }

    #[must_use]
    pub const fn with_hovered_id(mut self, hovered_id: Option<&'a str>) -> Self {
        self.hovered_id = hovered_id;
        self
    }

    #[must_use]
    pub const fn with_hold_delete(mut self, hold_delete: Option<(&'a str, u64)>) -> Self {
        self.hold_delete = hold_delete;
        self
    }

    #[must_use]
    pub const fn with_buddy_gear(mut self, buddy_gear_enabled: bool) -> Self {
        self.buddy_gear_enabled = buddy_gear_enabled;
        self
    }

    #[must_use]
    pub const fn with_buddy_catalog(mut self, catalog: &'a BuddyCatalog) -> Self {
        self.buddy_catalog = Some(catalog);
        self
    }

    #[must_use]
    pub const fn with_agent_registry(mut self, registry: &'a AgentRegistry) -> Self {
        self.agent_registry = Some(registry);
        self
    }
}

/// State for the Variant `#16` `288px` Left Rail.
#[derive(Debug, Clone)]
pub struct LeftRailState {
    folders: Vec<FolderGroup>,
    sessions: Vec<SessionItem>,
    active_session_id: String,
    inline_edit: Option<InlineEditState>,
    habitat: HabitatState,
    dragged_session_id: Option<String>,
    drop_target: Option<DropTarget>,
    optional_folders: bool,
    pub cmd_held: bool,
    pub pressed_key: Option<KeybarKeyId>,
    /// Active double-tap tick count (`0 | 1 | 2`) for the currently tapped double-tap keycap.
    pub keycap_tap_state: Option<(KeybarKeyId, u8)>,
    scroll_offset_px: f64,
    next_session_seq: u64,
    next_folder_seq: u64,
    dissolved_folder_ids: Vec<String>,
    selected_session_ids: Vec<String>,
    title_revision: u64,
}

impl Default for LeftRailState {
    fn default() -> Self {
        Self {
            folders: Vec::new(),
            sessions: Vec::new(),
            active_session_id: String::new(),
            inline_edit: None,
            habitat: HabitatState::default(),
            dragged_session_id: None,
            drop_target: None,
            optional_folders: true,
            cmd_held: false,
            pressed_key: None,
            keycap_tap_state: None,
            scroll_offset_px: 0.0,
            next_session_seq: 1,
            next_folder_seq: 1,
            dissolved_folder_ids: Vec::new(),
            selected_session_ids: Vec::new(),
            title_revision: 0,
        }
    }
}

impl LeftRailState {
    /// Seeds the left rail with canonical Variant `#16` folders and `<host> · <workspace>` sessions
    /// (preserves existing baseline integration test expectations).
    #[must_use]
    pub fn default_seeded() -> Self {
        Self {
            folders: vec![
                FolderGroup {
                    id: DEFAULT_FOLDER_NAME.into(),
                    name: DEFAULT_FOLDER_NAME.into(),
                    collapsed: false,
                },
                FolderGroup {
                    id: "Lab".into(),
                    name: "Lab".into(),
                    collapsed: false,
                },
            ],
            sessions: vec![
                SessionItem {
                    id: "mux-dev".into(),
                    name: "owo-mux".into(),
                    folder: DEFAULT_FOLDER_NAME.into(),
                    host: "mbp".into(),
                    workspace: "owo-core-v2".into(),
                    agent_type: "claude".into(),
                    kind: SessionKind::agent("claude"),
                    status: SessionStatus::Running,
                    link_state: SessionLinkState::Connected,
                    disconnected: false,
                    ctx_pct: Some(34),
                    buddy_id: "neko".into(),
                    hat: BuddyHat::None,
                    accessory: BuddyAccessory::None,
                    dynamic_title: None,
                    title_pinned: false,
                },
                SessionItem {
                    id: "spec-ci".into(),
                    name: "owo-spec".into(),
                    folder: DEFAULT_FOLDER_NAME.into(),
                    host: "mini".into(),
                    workspace: "owo-spec".into(),
                    agent_type: "agy".into(),
                    kind: SessionKind::agent("agy"),
                    status: SessionStatus::NeedsAttention,
                    link_state: SessionLinkState::Connected,
                    disconnected: false,
                    ctx_pct: Some(52),
                    buddy_id: "spark".into(),
                    hat: BuddyHat::None,
                    accessory: BuddyAccessory::None,
                    dynamic_title: None,
                    title_pinned: false,
                },
                SessionItem {
                    id: "hw-lab".into(),
                    name: "owo-hardware".into(),
                    folder: "Lab".into(),
                    host: "mbp".into(),
                    workspace: "hw-studio".into(),
                    agent_type: "codex".into(),
                    kind: SessionKind::agent("codex"),
                    status: SessionStatus::Idle,
                    link_state: SessionLinkState::Connected,
                    disconnected: false,
                    ctx_pct: Some(19),
                    buddy_id: "owo_bot".into(),
                    hat: BuddyHat::None,
                    accessory: BuddyAccessory::None,
                    dynamic_title: None,
                    title_pinned: false,
                },
            ],
            active_session_id: "mux-dev".into(),
            inline_edit: None,
            habitat: HabitatState {
                is_alert: true,
                alert_session_id: Some("spec-ci".into()),
                ..HabitatState::default()
            },
            dragged_session_id: None,
            drop_target: None,
            optional_folders: false,
            cmd_held: false,
            pressed_key: None,
            keycap_tap_state: None,
            scroll_offset_px: 0.0,
            next_session_seq: 1,
            next_folder_seq: 1,
            dissolved_folder_ids: Vec::new(),
            selected_session_ids: Vec::new(),
            title_revision: 0,
        }
    }

    /// Seeds the full Variant `#16` showcase layout matching `01-fun-ancient-temple.png` &
    /// `02-boring-slate-dark.png` (`OWO`: 5 sessions + `REMOTE`: `prod-api` DISCONNECTED).
    #[must_use]
    pub fn with_v16_demo_sessions() -> Self {
        Self {
            folders: vec![
                FolderGroup {
                    id: DEFAULT_FOLDER_NAME.into(),
                    name: DEFAULT_FOLDER_NAME.into(),
                    collapsed: false,
                },
                FolderGroup {
                    id: "Remote".into(),
                    name: "Remote".into(),
                    collapsed: false,
                },
            ],
            sessions: vec![
                SessionItem {
                    id: "mux-dev".into(),
                    name: "owo-mux".into(),
                    folder: DEFAULT_FOLDER_NAME.into(),
                    host: "mbp".into(),
                    workspace: "owo-core-v2".into(),
                    agent_type: "claude".into(),
                    kind: SessionKind::agent("claude"),
                    status: SessionStatus::Running,
                    link_state: SessionLinkState::Connected,
                    disconnected: false,
                    ctx_pct: Some(34),
                    buddy_id: "neko".into(),
                    hat: BuddyHat::None,
                    accessory: BuddyAccessory::None,
                    dynamic_title: None,
                    title_pinned: false,
                },
                SessionItem {
                    id: "mini-shell".into(),
                    name: "mini-shell".into(),
                    folder: DEFAULT_FOLDER_NAME.into(),
                    host: "mini".into(),
                    workspace: "owo-mux".into(),
                    agent_type: "shell".into(),
                    kind: SessionKind::Shell,
                    status: SessionStatus::Idle,
                    link_state: SessionLinkState::Connected,
                    disconnected: false,
                    ctx_pct: None,
                    buddy_id: "pip".into(),
                    hat: BuddyHat::None,
                    accessory: BuddyAccessory::None,
                    dynamic_title: None,
                    title_pinned: false,
                },
                SessionItem {
                    id: "hw-lab".into(),
                    name: "owo-hardware".into(),
                    folder: DEFAULT_FOLDER_NAME.into(),
                    host: "mbp".into(),
                    workspace: "hw-studio".into(),
                    agent_type: "codex".into(),
                    kind: SessionKind::agent("codex"),
                    status: SessionStatus::Idle,
                    link_state: SessionLinkState::Connected,
                    disconnected: false,
                    ctx_pct: Some(19),
                    buddy_id: "owo_bot".into(),
                    hat: BuddyHat::None,
                    accessory: BuddyAccessory::None,
                    dynamic_title: None,
                    title_pinned: false,
                },
                SessionItem {
                    id: "owo-speak".into(),
                    name: "owo-speak".into(),
                    folder: DEFAULT_FOLDER_NAME.into(),
                    host: "mini".into(),
                    workspace: "speak-local".into(),
                    agent_type: "claude".into(),
                    kind: SessionKind::agent("claude"),
                    status: SessionStatus::Idle,
                    link_state: SessionLinkState::Connected,
                    disconnected: false,
                    ctx_pct: Some(12),
                    buddy_id: "moth".into(),
                    hat: BuddyHat::None,
                    accessory: BuddyAccessory::None,
                    dynamic_title: None,
                    title_pinned: false,
                },
                SessionItem {
                    id: "owo-macros".into(),
                    name: "owo-macros".into(),
                    folder: DEFAULT_FOLDER_NAME.into(),
                    host: "mbp".into(),
                    workspace: "macros-v2".into(),
                    agent_type: "shell".into(),
                    kind: SessionKind::Shell,
                    status: SessionStatus::Running,
                    link_state: SessionLinkState::Connected,
                    disconnected: false,
                    ctx_pct: None,
                    buddy_id: "wisp".into(),
                    hat: BuddyHat::None,
                    accessory: BuddyAccessory::None,
                    dynamic_title: None,
                    title_pinned: false,
                },
                SessionItem {
                    id: "prod-api".into(),
                    name: "prod-api".into(),
                    folder: "Remote".into(),
                    host: "aws-ssm".into(),
                    workspace: "prod-api".into(),
                    agent_type: "agy".into(),
                    kind: SessionKind::agent("agy"),
                    status: SessionStatus::NeedsAttention,
                    link_state: SessionLinkState::Disconnected,
                    disconnected: true,
                    ctx_pct: Some(52),
                    buddy_id: "spark".into(),
                    hat: BuddyHat::None,
                    accessory: BuddyAccessory::None,
                    dynamic_title: None,
                    title_pinned: false,
                },
            ],
            active_session_id: "mux-dev".into(),
            inline_edit: None,
            habitat: HabitatState {
                is_alert: true,
                alert_session_id: Some("prod-api".into()),
                ..HabitatState::default()
            },
            dragged_session_id: None,
            drop_target: None,
            optional_folders: false,
            cmd_held: false,
            pressed_key: None,
            keycap_tap_state: None,
            scroll_offset_px: 0.0,
            next_session_seq: 1,
            next_folder_seq: 1,
            dissolved_folder_ids: Vec::new(),
            selected_session_ids: Vec::new(),
            title_revision: 0,
        }
    }

    /// Seeds the live dogfooding workspace with zero default folders and 1 clean top-level
    /// ungrouped `zsh` shell session named after the active working directory and real system
    /// hostname (`OwO-Workshop/owo-core-v2#95`, `#114`).
    #[must_use]
    pub fn live_local(session_name: &str, host: &str, workspace: &str) -> Self {
        let safe_name = if session_name.trim().is_empty() {
            "shell"
        } else {
            session_name.trim()
        };
        let safe_host = if host.trim().is_empty() {
            "localhost"
        } else {
            host.trim()
        };
        let safe_ws = if workspace.trim().is_empty() {
            safe_name
        } else {
            workspace.trim()
        };
        let session_id = "local-1".to_owned();
        Self {
            folders: Vec::new(),
            sessions: vec![SessionItem {
                id: session_id.clone(),
                name: safe_name.to_owned(),
                folder: String::new(),
                host: safe_host.to_owned(),
                workspace: safe_ws.to_owned(),
                agent_type: "shell".into(),
                kind: SessionKind::Shell,
                status: SessionStatus::Running,
                link_state: SessionLinkState::Connected,
                disconnected: false,
                ctx_pct: None,
                buddy_id: "owo_bot".into(),
                hat: BuddyHat::None,
                accessory: BuddyAccessory::None,
                dynamic_title: None,
                title_pinned: false,
            }],
            active_session_id: session_id,
            inline_edit: None,
            habitat: HabitatState::default(),
            dragged_session_id: None,
            drop_target: None,
            optional_folders: true,
            cmd_held: false,
            pressed_key: None,
            keycap_tap_state: None,
            scroll_offset_px: 0.0,
            next_session_seq: 2,
            next_folder_seq: 1,
            dissolved_folder_ids: Vec::new(),
            selected_session_ids: Vec::new(),
            title_revision: 0,
        }
    }

    /// Computes the Variant `#16` scrollable session-list region between the habitat/status strip
    /// and the pinned `4x2` keybar.
    #[must_use]
    pub fn v16_list_rect(bounds: Rect) -> Rect {
        let pad = 10.0;
        let gap = 8.0;
        let inner_w = (bounds.width - pad * 2.0).max(32.0);
        let stage_bottom = bounds.y + pad + STATUS_STRIP_HEIGHT;
        let keybar_h = (7.0 + (KEYBAR_ROWS as f64) * KEYCAP_HEIGHT + KEYCAP_GAP + 5.0)
            .min((bounds.height - pad * 2.0).max(24.0));
        let keybar_y = (bounds.y + bounds.height - pad - keybar_h).max(bounds.y + pad);
        Rect::new(
            bounds.x + pad,
            stage_bottom + gap,
            inner_w,
            (keybar_y - gap - (stage_bottom + gap)).max(0.0),
        )
    }

    /// Total logical height of the Variant `#16` session/folder list content.
    #[must_use]
    pub fn v16_list_content_height(&self) -> f64 {
        let mut virtual_y = 0.0;
        let mut last_bottom = 0.0;
        for sess in self.sessions.iter().filter(|s| s.is_ungrouped()) {
            let _ = sess;
            last_bottom = virtual_y + SESSION_TILE_HEIGHT;
            virtual_y += SESSION_TILE_HEIGHT + LEFT_RAIL_ITEM_GAP;
        }
        for folder in &self.folders {
            last_bottom = virtual_y + LEFT_RAIL_FOLDER_HDR_H;
            virtual_y += LEFT_RAIL_FOLDER_HDR_H + LEFT_RAIL_FOLDER_HDR_GAP;
            if folder.collapsed {
                continue;
            }
            let mut count = 0usize;
            for sess in self.sessions.iter().filter(|s| s.folder == folder.id) {
                let _ = sess;
                last_bottom = virtual_y + SESSION_TILE_HEIGHT;
                virtual_y += SESSION_TILE_HEIGHT + LEFT_RAIL_ITEM_GAP;
                count += 1;
            }
            if count == 0 {
                last_bottom = virtual_y + LEFT_RAIL_FOLDER_EMPTY_H;
                virtual_y += LEFT_RAIL_FOLDER_EMPTY_H + LEFT_RAIL_ITEM_GAP;
            }
        }
        last_bottom
    }

    /// Current vertical scroll offset in logical pixels (`0.0..=max_scroll_px`).
    #[must_use]
    pub const fn scroll_offset_px(&self) -> f64 {
        self.scroll_offset_px
    }

    /// Maximum vertical scroll offset in logical pixels for a list viewport of `viewport_h`.
    #[must_use]
    pub fn max_scroll_px(&self, viewport_h: f64) -> f64 {
        if !viewport_h.is_finite() || viewport_h <= 0.0 {
            return 0.0;
        }
        (self.v16_list_content_height() - viewport_h).max(0.0)
    }

    /// Sets vertical scroll offset in logical pixels (clamped non-negative; rendered offset clamps to `max_scroll_px`).
    pub fn set_scroll_offset_px(&mut self, offset_px: f64) {
        if offset_px.is_finite() {
            self.scroll_offset_px = offset_px.max(0.0);
        }
    }

    /// Scrolls the session list vertically by `delta_px` (positive scrolls down) clamped to `0..=max_scroll_px`.
    pub fn scroll_by_px(&mut self, delta_px: f64, viewport_h: f64) -> f64 {
        if !delta_px.is_finite() {
            return self.scroll_offset_px;
        }
        let max_scroll = self.max_scroll_px(viewport_h);
        self.scroll_offset_px = (self.scroll_offset_px + delta_px).clamp(0.0, max_scroll);
        self.scroll_offset_px
    }

    /// Adjusts `scroll_offset_px` minimally so the active session card sits inside `[0, viewport_h]`.
    pub fn ensure_active_session_visible(&mut self, viewport_h: f64) {
        if !viewport_h.is_finite() || viewport_h <= 0.0 {
            return;
        }
        let max_scroll = self.max_scroll_px(viewport_h);
        let mut virtual_y = 0.0;
        let mut target_span: Option<(f64, f64)> = None;
        for sess in self.sessions.iter().filter(|s| s.is_ungrouped()) {
            if sess.id == self.active_session_id {
                target_span = Some((virtual_y, virtual_y + SESSION_TILE_HEIGHT));
                break;
            }
            virtual_y += SESSION_TILE_HEIGHT + LEFT_RAIL_ITEM_GAP;
        }
        if target_span.is_none() {
            for folder in &self.folders {
                virtual_y += LEFT_RAIL_FOLDER_HDR_H + LEFT_RAIL_FOLDER_HDR_GAP;
                if folder.collapsed {
                    continue;
                }
                let mut count = 0usize;
                for sess in self.sessions.iter().filter(|s| s.folder == folder.id) {
                    if sess.id == self.active_session_id {
                        target_span = Some((virtual_y, virtual_y + SESSION_TILE_HEIGHT));
                        break;
                    }
                    virtual_y += SESSION_TILE_HEIGHT + LEFT_RAIL_ITEM_GAP;
                    count += 1;
                }
                if target_span.is_some() {
                    break;
                }
                if count == 0 {
                    virtual_y += LEFT_RAIL_FOLDER_EMPTY_H + LEFT_RAIL_ITEM_GAP;
                }
            }
        }
        let mut next = self.scroll_offset_px.clamp(0.0, max_scroll);
        if let Some((top, bottom)) = target_span {
            if top < next {
                next = top;
            } else if bottom > next + viewport_h {
                next = (bottom - viewport_h).max(0.0);
            }
        }
        self.scroll_offset_px = next.clamp(0.0, max_scroll);
    }

    /// Active double-tap indicator tick count (`0 | 1 | 2`) for `id`.
    #[must_use]
    pub const fn keycap_tap_count(&self, id: KeybarKeyId) -> u8 {
        match self.keycap_tap_state {
            Some((key, count)) if key as u8 == id as u8 => {
                if count > 2 {
                    2
                } else {
                    count
                }
            }
            _ => 0,
        }
    }

    /// Creates a new real local `zsh` shell session in live mode using the real hostname and
    /// directory basename. Joins as a top-level ungrouped tile unless `folder` is explicitly set.
    pub fn create_live_shell_session(
        &mut self,
        folder: Option<&str>,
        name: &str,
        host: &str,
        workspace: &str,
    ) -> String {
        let (seq, id) = self.alloc_unique_session_id("local");
        let target_folder = folder
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map(|f| self.ensure_folder_exists(f))
            .unwrap_or_default();
        if !target_folder.is_empty() {
            if let Some(f) = self.folders.iter_mut().find(|f| f.id == target_folder) {
                f.collapsed = false;
            }
        }
        let base_name = if name.trim().is_empty() {
            "shell"
        } else {
            name.trim()
        };
        let display_name = if self.sessions.iter().any(|s| s.name == base_name) {
            format!("{base_name} #{seq}")
        } else {
            base_name.to_owned()
        };
        let buddy_id = self.next_unique_buddy_id();
        let item = SessionItem {
            id: id.clone(),
            name: display_name,
            folder: target_folder,
            host: if host.trim().is_empty() {
                "localhost".to_owned()
            } else {
                host.trim().to_owned()
            },
            workspace: if workspace.trim().is_empty() {
                base_name.to_owned()
            } else {
                workspace.trim().to_owned()
            },
            agent_type: "shell".into(),
            kind: SessionKind::Shell,
            status: SessionStatus::Running,
            link_state: SessionLinkState::Connected,
            disconnected: false,
            ctx_pct: None,
            buddy_id,
            hat: BuddyHat::None,
            accessory: BuddyAccessory::None,
            dynamic_title: None,
            title_pinned: false,
        };
        self.sessions.push(item);
        self.active_session_id = id.clone();
        id
    }

    #[must_use]
    pub fn has_blinking_pip(&self) -> bool {
        self.sessions.iter().any(|s| {
            matches!(
                s.status,
                SessionStatus::NeedsAttention | SessionStatus::Thinking
            ) || (s.is_disconnected() && s.status != SessionStatus::Error)
        })
    }

    /// Computes the active habitat buddy's `(BuddyPose, frame_col)` matching
    /// [`Self::append_v16_habitat_diorama`] so ambient slot overlays stay in exact bob lockstep.
    #[must_use]
    pub fn habitat_buddy_pose_and_col(
        &self,
        now_ms: u64,
        anim_seed: u64,
        reduce_motion: bool,
    ) -> (BuddyPose, u32) {
        let is_alert = self.habitat.is_alert
            || self
                .sessions
                .iter()
                .any(|s| s.status == SessionStatus::NeedsAttention || s.is_disconnected());
        let pose = if is_alert {
            BuddyPose::Waving
        } else if self.habitat.bubble.sleeping
            || self.habitat.bubble.animation.as_deref() == Some("snoozing")
            || self.habitat.bubble.pose.as_deref() == Some("snoozing")
        {
            BuddyPose::Snoozing
        } else if self.habitat.bubble.animation.as_deref() == Some("alarmed")
            || self.habitat.bubble.pose.as_deref() == Some("alarmed")
        {
            BuddyPose::Alarmed
        } else if self.habitat.react_ticks > 0
            || matches!(
                self.habitat.bubble.animation.as_deref(),
                Some("waving" | "celebrate")
            )
            || matches!(
                self.habitat.bubble.pose.as_deref(),
                Some("happy" | "excited" | "reacting")
            )
        {
            BuddyPose::Waving
        } else {
            BuddyPose::Typing
        };
        let hab_anim = OrganicAnim::new(pose.frame_duration_ms().saturating_mul(8), 10);
        let hab_seed = derive_anim_seed(anim_seed, "habitat_buddy");
        let frame_col = hab_anim.step(now_ms, hab_seed, 8, reduce_motion) as u32;
        (pose, frame_col)
    }

    /// Computes the active habitat buddy's [`BuddyBadge`] from alert/sleep/ambient marker state.
    #[must_use]
    pub fn habitat_buddy_badge(&self) -> BuddyBadge {
        let is_alert = self.habitat.is_alert
            || self
                .sessions
                .iter()
                .any(|s| s.status == SessionStatus::NeedsAttention || s.is_disconnected());
        if is_alert {
            BuddyBadge::AlertBang
        } else if self.habitat.bubble.sleeping {
            BuddyBadge::SleepZz
        } else {
            match self.habitat.bubble.marker.as_deref() {
                Some("zzz") => BuddyBadge::SleepZz,
                Some("alert" | "warn" | "!") => BuddyBadge::AlertBang,
                Some("error" | "question" | "?") => BuddyBadge::AlarmQuestion,
                Some("thinking" | "...") => BuddyBadge::ThinkingDots,
                Some("ok" | "check" | "green" | "ok!") => BuddyBadge::OkCheck,
                _ => BuddyBadge::None,
            }
        }
    }

    /// Updates the single [`BuddyBubble`] store from an authoritative `owo-buddyd` `buddy.ask`
    /// response (never synthesizing local fallback text when empty).
    pub fn apply_buddy_ask_bubble(&mut self, pose: &str, quip: &str) {
        let pose = pose.trim();
        if !pose.is_empty() {
            let lower = pose.to_ascii_lowercase();
            let sleeping = lower == "snoozing";
            self.habitat.bubble.pose = Some(lower.clone());
            self.habitat.bubble.sleeping = sleeping;
            self.habitat.ambient.pose = Some(lower);
            self.habitat.ambient.sleeping = sleeping;
        }
        let quip = quip.trim();
        if !quip.is_empty() {
            self.habitat.bubble.text = Some(quip.to_owned());
            self.habitat.ambient.quip = Some(quip.to_owned());
        }
    }

    #[must_use]
    pub const fn habitat(&self) -> &HabitatState {
        &self.habitat
    }

    pub fn habitat_mut(&mut self) -> &mut HabitatState {
        &mut self.habitat
    }

    /// Updates the habitat's active biome context (bubble text remains owned solely by `owo-buddyd`).
    pub fn set_habitat_biome(&mut self, biome_id: &str) {
        if self.habitat.biome_id != biome_id {
            self.habitat.left_prop = HabitatPropFsmView::default();
            self.habitat.right_prop = HabitatPropFsmView::default();
            self.habitat.biome_id = biome_id.to_owned();
            self.habitat.react_ticks = 4;
        }
    }

    /// Advances the living Habitat Diorama walker, hop physics, autonomous wander, and alert sync.
    /// Completely freezes motion and autonomous wander when `reduce_motion` is `true`, and
    /// suppresses autonomous waypoint patrol when `roaming` (`buddy.roaming`) is `false` while
    /// still allowing explicit click-to-walk targets to finish.
    pub fn tick_habitat(&mut self, now_ms: u64, reduce_motion: bool, roaming: bool) {
        let alert = self
            .sessions
            .iter()
            .find(|s| s.status == SessionStatus::NeedsAttention || s.is_disconnected())
            .map(|s| s.id.clone());

        if let Some(sid) = alert {
            self.habitat.is_alert = true;
            self.habitat.alert_session_id = Some(sid);
        } else if self.habitat.is_alert {
            self.habitat.is_alert = false;
            self.habitat.alert_session_id = None;
        }

        if reduce_motion {
            self.habitat.hop_y = 0.0;
            self.habitat.react_ticks = 0;
            self.habitat.react_accum_ms = 0;
            self.habitat.last_tick_ms = now_ms;
            return;
        }

        let dt_ms = if self.habitat.last_tick_ms == 0 && now_ms > 0 {
            HABITAT_TICK_MS
        } else {
            now_ms.saturating_sub(self.habitat.last_tick_ms)
        };
        if dt_ms == 0 && self.habitat.last_tick_ms > 0 {
            return;
        }

        let step_px = ((dt_ms as f64) / (HABITAT_TICK_MS as f64)).clamp(0.1, 16.0)
            * HABITAT_WALK_SPEED_PX_PER_TICK;

        if self.habitat.react_ticks > 0 {
            self.habitat.react_accum_ms = self.habitat.react_accum_ms.saturating_add(dt_ms);
            if self.habitat.react_accum_ms >= 90 {
                let steps = (self.habitat.react_accum_ms / 90)
                    .min(u64::from(self.habitat.react_ticks)) as u8;
                self.habitat.react_ticks = self.habitat.react_ticks.saturating_sub(steps.max(1));
                self.habitat.react_accum_ms %= 90;
            }
            self.habitat.hop_y = if self.habitat.react_ticks == 0 {
                0.0
            } else if self.habitat.react_ticks % 2 == 1 {
                -5.0
            } else {
                -2.0
            };
        } else {
            let clamped_target = self
                .habitat
                .target_x
                .clamp(HABITAT_STAGE_MIN_X, HABITAT_STAGE_MAX_X);
            self.habitat.target_x = clamped_target;
            let dx = clamped_target - self.habitat.x;
            if dx.abs() > 0.5 {
                let delta = step_px.min(dx.abs());
                let next_x = (self.habitat.x + if dx > 0.0 { delta } else { -delta })
                    .clamp(HABITAT_STAGE_MIN_X, HABITAT_STAGE_MAX_X);
                self.habitat.x = next_x;
                self.habitat.facing_right = dx >= 0.0;
                if (clamped_target - next_x).abs() <= 0.5 {
                    self.habitat.x = clamped_target;
                    self.habitat.hop_y = 0.0;
                    self.habitat.next_wander_ms = now_ms.saturating_add(3_200);
                } else {
                    let phase_rad = ((now_ms % 360) as f64 / 360.0) * std::f64::consts::PI;
                    let arc_hop = -(phase_rad.sin() * 4.0).round();
                    self.habitat.step_phase = (self.habitat.step_phase + 1) % 4;
                    self.habitat.hop_y = if arc_hop < 0.0 {
                        arc_hop
                    } else if self.habitat.step_phase == 1 || self.habitat.step_phase == 3 {
                        -2.0
                    } else {
                        0.0
                    };
                }
            } else {
                self.habitat.x = clamped_target;
                self.habitat.hop_y = 0.0;
                if roaming
                    && !self.habitat.ambient.sleeping
                    && now_ms >= self.habitat.next_wander_ms
                {
                    const WAYPOINTS: [f64; 5] = [34.0, 194.0, 110.0, 64.0, 162.0];
                    let mut chosen =
                        WAYPOINTS[(self.habitat.wander_seq as usize) % WAYPOINTS.len()];
                    self.habitat.wander_seq = self.habitat.wander_seq.wrapping_add(1);
                    if (chosen - self.habitat.x).abs() < 12.0 {
                        chosen = WAYPOINTS[(self.habitat.wander_seq as usize) % WAYPOINTS.len()];
                        self.habitat.wander_seq = self.habitat.wander_seq.wrapping_add(1);
                    }
                    self.habitat.target_x = chosen;
                    self.habitat.facing_right = chosen >= self.habitat.x;
                    self.habitat.next_wander_ms = now_ms.saturating_add(2_400);
                }
            }
        }

        self.habitat.last_tick_ms = now_ms;
    }

    /// Walks the habitat helper toward `local_x` (relative to habitat stage left) and faces direction.
    pub fn habitat_click_ground(&mut self, local_x: f64) {
        if !local_x.is_finite() {
            return;
        }
        let target = (local_x - 20.0).clamp(HABITAT_STAGE_MIN_X, HABITAT_STAGE_MAX_X);
        self.habitat.facing_right = target >= self.habitat.x;
        self.habitat.target_x = target;
        self.habitat.react_ticks = 0;
        self.habitat.react_accum_ms = 0;
        self.habitat.hop_y = -3.0;
        self.habitat.next_wander_ms = self.habitat.last_tick_ms.saturating_add(3_200);
    }

    /// Walks the habitat helper toward the left or right alcove prop and toggles local prop
    /// reaction state while returning the prop metadata for `owo-buddyd`.
    pub fn habitat_click_prop(&mut self, side: HabitatPropSide) -> HabitatPropMeta {
        let meta = HabitatState::biome_prop(&self.habitat.biome_id, side);
        let target = match side {
            HabitatPropSide::Left => HABITAT_STAGE_MIN_X,
            HabitatPropSide::Right => HABITAT_STAGE_MAX_X,
        };
        self.habitat.facing_right = target >= self.habitat.x;
        self.habitat.target_x = target;
        self.habitat.react_ticks = 0;
        self.habitat.react_accum_ms = 0;
        self.habitat.hop_y = -3.0;
        self.habitat.next_wander_ms = self.habitat.last_tick_ms.saturating_add(3_200);
        let slot = match side {
            HabitatPropSide::Left => &mut self.habitat.left_prop,
            HabitatPropSide::Right => &mut self.habitat.right_prop,
        };
        slot.prop_id = meta.prop_id.to_owned();
        slot.active = !slot.active;
        slot.state = if slot.active {
            "active".to_owned()
        } else {
            "idle".to_owned()
        };
        slot.quip = Some(meta.quip.to_owned());
        slot.transitions = slot.transitions.saturating_add(1);
        meta
    }

    /// Projects a single `owo-buddyd` `PropStateSnapshot` into the matching habitat prop slot.
    pub fn apply_prop_state_snapshot(
        &mut self,
        prop_id: &str,
        state: &str,
        animation: &str,
        quip: Option<&str>,
        transitions: u64,
    ) {
        if prop_id.trim().is_empty() {
            return;
        }
        let side = resolve_prop_side_for_biome(&self.habitat.biome_id, prop_id);
        let active = prop_state_is_active(state, animation);
        let slot = match side {
            HabitatPropSide::Left => &mut self.habitat.left_prop,
            HabitatPropSide::Right => &mut self.habitat.right_prop,
        };
        slot.prop_id = prop_id.to_owned();
        slot.state = state.to_owned();
        slot.animation = animation.to_owned();
        slot.quip = quip.filter(|q| !q.trim().is_empty()).map(str::to_owned);
        slot.active = active;
        slot.transitions = transitions;
    }

    /// Projects `buddy.ambient.prop_states` JSON objects from `owo-buddyd` into habitat prop slots.
    pub fn apply_ambient_prop_states(&mut self, props: &[serde_json::Value]) {
        for item in props {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(prop_id) = obj.get("prop_id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let state = obj
                .get("state")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let animation = obj
                .get("animation")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let quip = obj.get("quip").and_then(serde_json::Value::as_str);
            let transitions = obj
                .get("transitions")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            self.apply_prop_state_snapshot(prop_id, state, animation, quip, transitions);
        }
    }

    /// Parses a `stats` object (`{ happiness, energy, focus_xp, hearts? }`) into
    /// [`HabitatState::ambient`].
    pub fn apply_ambient_stats_value(&mut self, val: &serde_json::Value) {
        let Some(obj) = val.as_object() else {
            return;
        };
        let happiness = obj
            .get("happiness")
            .and_then(serde_json::Value::as_u64)
            .map(|v| v.min(100) as u8);
        let energy = obj
            .get("energy")
            .and_then(serde_json::Value::as_u64)
            .map(|v| v.min(100) as u8);
        let focus_xp = obj.get("focus_xp").and_then(serde_json::Value::as_u64);
        let explicit_hearts = obj
            .get("hearts")
            .and_then(serde_json::Value::as_u64)
            .map(|v| v.min(u64::from(HABITAT_HEARTS_MAX)) as u8);
        if let (Some(h), Some(e), Some(xp)) = (happiness, energy, focus_xp) {
            let hearts = explicit_hearts
                .unwrap_or_else(|| ((h.clamp(40, 100) - 40 + 10) / 20).min(HABITAT_HEARTS_MAX));
            self.habitat.ambient.stats = Some(BuddyAmbientStats {
                happiness: h,
                energy: e,
                focus_xp: xp,
                hearts,
            });
            self.habitat.ambient.hearts = Some(hearts);
            self.habitat.hearts_local = hearts;
        } else if let Some(hearts) = explicit_hearts {
            self.habitat.ambient.hearts = Some(hearts);
            self.habitat.hearts_local = hearts;
        }
    }

    /// Projects a full `owo-buddyd` `buddy.ambient` payload into [`HabitatState`].
    ///
    /// Returns `Some(new_quip)` ONLY when a non-empty `quip` changed from the previously projected
    /// value so callers can surface fresh quips without resetting TTLs on unchanged polls.
    pub fn apply_buddy_ambient(
        &mut self,
        obj: &serde_json::Map<String, serde_json::Value>,
        now_ms: u64,
    ) -> Option<String> {
        if let Some(bid) = obj
            .get("active_buddy_id")
            .or_else(|| obj.get("buddy_id"))
            .or_else(|| obj.get("active_buddy"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.habitat.set_helper_buddy_id(bid);
        }

        if let Some(pose) = obj
            .get("pose")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.habitat.bubble.pose = Some(pose.to_owned());
            self.habitat.ambient.pose = Some(pose.to_owned());
        }
        if let Some(anim) = obj
            .get("animation")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.habitat.bubble.animation = Some(anim.to_owned());
            self.habitat.ambient.animation = Some(anim.to_owned());
        }
        if obj.contains_key("marker") {
            let marker = obj
                .get("marker")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            self.habitat.bubble.marker.clone_from(&marker);
            self.habitat.ambient.marker = marker;
        }
        if let Some(brain) = obj
            .get("brain")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| matches!(*s, "code" | "local_llm" | "off"))
        {
            self.habitat.ambient.brain = Some(brain.to_owned());
        }
        if let Some(stats_val) = obj.get("stats") {
            self.apply_ambient_stats_value(stats_val);
        }
        if let Some(hearts) = obj
            .get("hearts")
            .and_then(serde_json::Value::as_u64)
            .map(|v| v.min(u64::from(HABITAT_HEARTS_MAX)) as u8)
        {
            self.habitat.ambient.hearts = Some(hearts);
            self.habitat.hearts_local = hearts;
            if let Some(ref mut s) = self.habitat.ambient.stats {
                s.hearts = hearts;
            }
        }
        if let Some(sleeping) = obj.get("sleeping").and_then(serde_json::Value::as_bool) {
            self.habitat.bubble.sleeping = sleeping;
            self.habitat.ambient.sleeping = sleeping;
        }
        if obj.contains_key("model_loaded") {
            self.habitat.ambient.model_loaded =
                obj.get("model_loaded").and_then(serde_json::Value::as_bool);
        }
        if obj.contains_key("inference_device") {
            self.habitat.ambient.inference_device = obj
                .get("inference_device")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        if obj.contains_key("fallback_reason") {
            self.habitat.ambient.fallback_reason = obj
                .get("fallback_reason")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        if let Some(prop_states) = obj.get("prop_states").and_then(serde_json::Value::as_array) {
            self.apply_ambient_prop_states(prop_states);
        }

        let _ = now_ms;
        let mut fresh_quip = None;
        if obj.contains_key("quip") {
            let next_quip = obj
                .get("quip")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if next_quip != self.habitat.bubble.text {
                self.habitat.bubble.text.clone_from(&next_quip);
                self.habitat.ambient.quip.clone_from(&next_quip);
                if let Some(q) = next_quip {
                    if !self.habitat.is_alert && !self.habitat.bubble.sleeping {
                        self.habitat.react_ticks = 4;
                        self.habitat.react_accum_ms = 0;
                    }
                    fresh_quip = Some(q);
                }
            }
        }
        fresh_quip
    }

    /// Applies click-to-fill heart feedback on the habitat buddy (`+1` clamped at `3`).
    pub fn habitat_interact_hearts(&mut self) -> (u8, bool) {
        self.habitat.interact_hearts()
    }

    /// Cycles the habitat helper through all 16 [`ALL_BUDDIES`].
    pub fn habitat_click_buddy(&mut self) {
        self.habitat.helper_buddy_override = None;
        self.habitat.helper_buddy_idx = (self.habitat.helper_buddy_idx + 1) % ALL_BUDDIES.len();
        self.habitat.react_ticks = 6;
        self.habitat.react_accum_ms = 0;
        self.habitat.hop_y = -5.0;
    }

    /// Jumps to a waiting/disconnected session when alert (returning `Some(session_id)`),
    /// or hops the helper buddy and returns `None`.
    pub fn habitat_click_bubble(&mut self) -> Option<String> {
        let id = self.habitat_bubble_target()?;
        self.select_session(&id);
        Some(id)
    }

    pub(crate) fn habitat_bubble_target(&mut self) -> Option<String> {
        let alert_id = self
            .habitat
            .alert_session_id
            .clone()
            .filter(|id| {
                self.sessions.iter().any(|s| {
                    s.id == *id
                        && (s.status == SessionStatus::NeedsAttention || s.is_disconnected())
                })
            })
            .or_else(|| {
                self.sessions
                    .iter()
                    .find(|s| s.status == SessionStatus::NeedsAttention || s.is_disconnected())
                    .map(|s| s.id.clone())
            });

        if let Some(id) = alert_id {
            return Some(id);
        }

        self.habitat.react_ticks = 4;
        self.habitat.hop_y = -3.0;
        None
    }

    /// Assigns the first unused species from [`ALL_BUDDIES`], cycling cleanly once all 16 are active.
    #[must_use]
    pub fn next_unique_buddy_id(&self) -> String {
        for spec in ALL_BUDDIES {
            if !self.sessions.iter().any(|s| s.buddy_id == spec.id) {
                return spec.id.to_owned();
            }
        }
        ALL_BUDDIES[self.sessions.len() % ALL_BUDDIES.len()]
            .id
            .to_owned()
    }

    /// Updates a session's species buddy, hat, and accessory (used by the Buddy Customizer).
    pub fn set_session_buddy(
        &mut self,
        session_id: &str,
        buddy_id: &str,
        hat: BuddyHat,
        accessory: BuddyAccessory,
    ) -> bool {
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) else {
            return false;
        };
        if BuddyCatalog::index_of(buddy_id).is_some()
            || (!buddy_id.is_empty()
                && buddy_id.len() <= 48
                && buddy_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
        {
            sess.buddy_id = buddy_id.to_owned();
        }
        sess.hat = hat;
        sess.accessory = accessory;
        true
    }

    /// Updates a session's live execution status and link state in place without disturbing
    /// active selection, inline rename, or drag state. Returns `true` if any field changed.
    pub fn set_session_live_status(
        &mut self,
        session_id: &str,
        status: SessionStatus,
        link_state: SessionLinkState,
        disconnected: bool,
    ) -> bool {
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) else {
            return false;
        };
        if sess.status == status
            && sess.link_state == link_state
            && sess.disconnected == disconnected
        {
            return false;
        }
        sess.status = status;
        sess.link_state = link_state;
        sess.disconnected = disconnected;
        true
    }

    /// Updates a session's latest observed context-window percentage (`0..=100`) in place.
    /// Returns `true` if the stored value changed.
    pub fn set_session_ctx_pct(&mut self, session_id: &str, ctx_pct: Option<u8>) -> bool {
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) else {
            return false;
        };
        let clamped = ctx_pct.map(|v| v.min(100));
        if sess.ctx_pct == clamped {
            return false;
        }
        sess.ctx_pct = clamped;
        true
    }

    /// Updates a session's detected open/canonical agent profile slug and [`SessionKind`] in place.
    /// Returns `true` if either field changed.
    pub fn set_session_agent_profile(&mut self, session_id: &str, profile_id: &str) -> bool {
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) else {
            return false;
        };
        let next_agent_type = owo_ctl::agent_profile::normalize_agent_slug(profile_id);
        let next_kind = SessionKind::from_agent_type(&next_agent_type);
        if sess.agent_type == next_agent_type && sess.kind == next_kind {
            return false;
        }
        sess.agent_type = next_agent_type;
        sess.kind = next_kind;
        true
    }

    #[must_use]
    pub const fn optional_folders(&self) -> bool {
        self.optional_folders
    }

    #[must_use]
    pub fn folders(&self) -> &[FolderGroup] {
        &self.folders
    }

    #[must_use]
    pub fn sessions(&self) -> &[SessionItem] {
        &self.sessions
    }

    #[must_use]
    pub fn active_session_id(&self) -> &str {
        &self.active_session_id
    }

    #[must_use]
    pub fn active_session(&self) -> Option<&SessionItem> {
        self.sessions
            .iter()
            .find(|s| s.id == self.active_session_id)
            .or_else(|| self.sessions.first())
    }

    #[must_use]
    pub fn inline_edit(&self) -> Option<&InlineEditState> {
        self.inline_edit.as_ref()
    }

    pub fn inline_edit_mut(&mut self) -> Option<&mut InlineEditState> {
        self.inline_edit.as_mut()
    }

    pub fn select_session(&mut self, id: &str) -> bool {
        if self.sessions.iter().any(|s| s.id == id) {
            self.active_session_id = id.to_owned();
            true
        } else {
            false
        }
    }

    /// Advances `next_session_seq` past the highest numeric suffix of any `local-<n>` or
    /// `scratch-<n>` session ID in `ids` (including detached `ptyd` rows), preventing collisions.
    pub fn bump_next_session_seq_past<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) {
        if let Some(max_seq) = max_generated_session_seq(ids) {
            self.next_session_seq = self.next_session_seq.max(max_seq.saturating_add(1));
        }
    }

    fn alloc_unique_session_id(&mut self, prefix: &str) -> (u64, String) {
        loop {
            let seq = self.next_session_seq;
            self.next_session_seq = self.next_session_seq.saturating_add(1);
            let candidate = format!("{prefix}-{seq}");
            if !self.sessions.iter().any(|s| s.id == candidate) || seq == u64::MAX {
                return (seq, candidate);
            }
        }
    }

    /// Drains any folder IDs auto-dissolved when their last session was moved or closed.
    pub fn take_dissolved_folder_ids(&mut self) -> Vec<String> {
        std::mem::take(&mut self.dissolved_folder_ids)
    }

    fn find_folder_index(&self, key: &str) -> Option<usize> {
        self.folders
            .iter()
            .position(|f| f.id == key)
            .or_else(|| self.folders.iter().position(|f| f.name == key))
    }

    fn alloc_unique_folder_id(&mut self, preferred_name: &str) -> String {
        let trimmed = preferred_name.trim();
        let valid_preferred = !trimmed.is_empty()
            && trimmed.len() <= 128
            && !trimmed
                .chars()
                .any(|c| c.is_control() || c == '/' || c == '\\');
        if valid_preferred && !self.folders.iter().any(|f| f.id == trimmed) {
            return trimmed.to_owned();
        }
        loop {
            let seq = self.next_folder_seq;
            self.next_folder_seq = self.next_folder_seq.saturating_add(1);
            let candidate = format!("folder-{seq}");
            if !self.folders.iter().any(|f| f.id == candidate) || seq == u64::MAX {
                return candidate;
            }
        }
    }

    /// Hydrates folders and sessions from live `owo-ptyd` `session_list` projections (Wave 6 `#12`),
    /// preserving any live non-PTY tiles (`SessionKind::is_non_pty`, owned by `StateTable` deltas
    /// rather than `owo-ptyd`).
    pub fn replace_sessions(
        &mut self,
        folders: Vec<FolderGroup>,
        sessions: Vec<SessionItem>,
        active_id: Option<&str>,
    ) {
        let prev_active_id = std::mem::take(&mut self.active_session_id);
        let preserved_non_pty: Vec<SessionItem> = std::mem::take(&mut self.sessions)
            .into_iter()
            .filter(|s| s.kind.is_non_pty())
            .collect();
        self.folders = folders;
        if let Some(max_fseq) = self
            .folders
            .iter()
            .filter_map(|f| {
                f.id.strip_prefix("folder-")
                    .and_then(|s| s.parse::<u64>().ok())
            })
            .max()
        {
            self.next_folder_seq = self.next_folder_seq.max(max_fseq.saturating_add(1));
        }
        let mut seen_ids =
            std::collections::HashSet::with_capacity(sessions.len() + preserved_non_pty.len());
        self.sessions = sessions
            .into_iter()
            .chain(preserved_non_pty)
            .filter(|s| seen_ids.insert(s.id.clone()))
            .collect();
        if let Some(max_seq) =
            max_generated_session_seq(self.sessions.iter().map(|s| s.id.as_str()))
        {
            self.next_session_seq = self.next_session_seq.max(max_seq.saturating_add(1));
        }
        for s in &mut self.sessions {
            if s.kind.is_non_pty()
                && self.optional_folders
                && !self.folders.iter().any(|f| f.id == s.folder)
            {
                s.folder.clear();
            } else if !s.folder.trim().is_empty()
                || (!self.optional_folders && !s.kind.is_non_pty())
            {
                s.folder = ensure_folder_in(&mut self.folders, &s.folder);
            } else {
                s.folder.clear();
            }
        }
        if self.folders.is_empty() && !self.optional_folders {
            self.folders.push(FolderGroup {
                id: DEFAULT_FOLDER_NAME.to_owned(),
                name: DEFAULT_FOLDER_NAME.to_owned(),
                collapsed: false,
            });
        }
        self.inline_edit = None;
        self.dragged_session_id = None;
        self.drop_target = None;
        self.title_revision = self.title_revision.wrapping_add(1);
        self.active_session_id = active_id
            .filter(|id| self.sessions.iter().any(|s| s.id == *id))
            .map(str::to_owned)
            .or_else(|| {
                self.sessions
                    .iter()
                    .find(|s| s.id == prev_active_id && s.kind.is_non_pty())
                    .map(|s| s.id.clone())
            })
            .or_else(|| self.sessions.first().map(|s| s.id.clone()))
            .unwrap_or_default();
    }

    pub fn cycle_session(&mut self, delta: isize) -> Option<String> {
        if self.sessions.is_empty() {
            return None;
        }
        let len = self.sessions.len() as i128;
        let idx = self
            .sessions
            .iter()
            .position(|s| s.id == self.active_session_id)
            .unwrap_or(0) as i128;
        let next = (idx + i128::from(delta as i64)).rem_euclid(len) as usize;
        self.active_session_id = self.sessions[next].id.clone();
        Some(self.active_session_id.clone())
    }

    /// Returns the ID of the next (`forward = true`) or previous (`forward = false`) session
    /// needing attention (`NeedsAttention` or `Error`) after `from_session_id`, wrapping around.
    /// Returns `None` if no session needs attention.
    #[must_use]
    pub fn next_attention_session_id(
        &self,
        from_session_id: &str,
        forward: bool,
    ) -> Option<String> {
        let len = self.sessions.len();
        if len == 0 {
            return None;
        }
        let start_idx = self
            .sessions
            .iter()
            .position(|s| s.id == from_session_id)
            .unwrap_or(0);
        for step in 1..=len {
            let idx = if forward {
                (start_idx + step) % len
            } else {
                (start_idx + len - (step % len)) % len
            };
            if matches!(
                self.sessions[idx].status,
                SessionStatus::NeedsAttention | SessionStatus::Error
            ) {
                return Some(self.sessions[idx].id.clone());
            }
        }
        None
    }

    /// Jumps to the next (`forward = true`) or previous (`forward = false`) session
    /// needing attention (`NeedsAttention` or `Error`), wrapping around.
    /// Returns `None` without changing selection if no session needs attention.
    pub fn jump_attention_session(&mut self, forward: bool) -> Option<String> {
        let target = self.next_attention_session_id(&self.active_session_id, forward)?;
        self.active_session_id = target.clone();
        Some(target)
    }

    /// Creates a new quick shell session (`Cmd+N`) in the target or active session's folder
    /// (or top-level ungrouped when `optional_folders` is enabled and no explicit folder is given).
    pub fn create_quick_session(&mut self, folder: Option<&str>) -> String {
        let (seq, id) = self.alloc_unique_session_id("scratch");
        let target_folder = if self.optional_folders {
            folder
                .map(str::trim)
                .filter(|f| !f.is_empty())
                .map(|f| self.ensure_folder_exists(f))
                .unwrap_or_default()
        } else {
            let raw_folder = folder
                .map(str::to_owned)
                .or_else(|| self.active_session().map(|s| s.folder.clone()))
                .unwrap_or_else(|| DEFAULT_FOLDER_NAME.to_owned());
            self.ensure_folder_exists(&raw_folder)
        };
        if !target_folder.is_empty() {
            if let Some(f) = self.folders.iter_mut().find(|f| f.id == target_folder) {
                f.collapsed = false;
            }
        }
        let buddy_id = self.next_unique_buddy_id();
        let item = SessionItem {
            id: id.clone(),
            name: id.clone(),
            folder: target_folder,
            host: "mbp".into(),
            workspace: format!("scratch-{seq}"),
            agent_type: "shell".into(),
            kind: SessionKind::Shell,
            status: SessionStatus::Running,
            link_state: SessionLinkState::Connected,
            disconnected: false,
            ctx_pct: None,
            buddy_id,
            hat: BuddyHat::None,
            accessory: BuddyAccessory::None,
            dynamic_title: None,
            title_pinned: false,
        };
        self.sessions.push(item);
        self.active_session_id = id.clone();
        id
    }

    /// Re-keys an optimistic local session ID to the authoritative `owo-ptyd` session ID
    /// (for example after `session_create` `CONFLICT` recovery with `session_id: None`).
    pub fn rekey_session_id(&mut self, old_id: &str, new_id: &str) -> bool {
        if old_id.is_empty()
            || new_id.is_empty()
            || old_id == new_id
            || self.sessions.iter().any(|s| s.id == new_id)
        {
            return false;
        }
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == old_id) else {
            return false;
        };
        sess.id = new_id.to_owned();
        if self.active_session_id == old_id {
            self.active_session_id = new_id.to_owned();
        }
        if self.dragged_session_id.as_deref() == Some(old_id) {
            self.dragged_session_id = Some(new_id.to_owned());
        }
        if let Some(DropTarget::GroupWithSession(ref mut tid)) = self.drop_target {
            if tid == old_id {
                *tid = new_id.to_owned();
            }
        }
        if let Some(InlineEditState {
            target: InlineEditTarget::Session {
                id: ref mut edit_id,
            },
            ..
        }) = self.inline_edit
        {
            if edit_id == old_id {
                *edit_id = new_id.to_owned();
            }
        }
        for sel_id in &mut self.selected_session_ids {
            if sel_id == old_id {
                *sel_id = new_id.to_owned();
            }
        }
        self.bump_next_session_seq_past([new_id]);
        true
    }

    /// Upserts a generic registered-surface tile. Fail-closed: never overwrite a live PTY tile
    /// or a tile whose [`SessionKind`] does not match `tile.kind`.
    pub fn upsert_surface_tile(
        &mut self,
        tile: crate::surface_registry::SurfaceTileProjection,
    ) -> bool {
        if tile.id.trim().is_empty() || !tile.kind.is_non_pty() {
            return false;
        }
        if let Some(existing) = self.sessions.iter_mut().find(|s| s.id == tile.id) {
            if existing.kind != tile.kind {
                return false;
            }
            existing.name = tile.title;
            existing.host = tile.host;
            existing.workspace = tile.subtitle;
            existing.agent_type = tile.agent_type;
            existing.status = tile.status;
            existing.disconnected = tile.disconnected;
            existing.link_state = tile.link_state;
            return true;
        }
        let id = tile.id.clone();
        self.sessions.push(SessionItem {
            id: tile.id,
            name: tile.title,
            folder: String::new(),
            host: tile.host,
            workspace: tile.subtitle,
            agent_type: tile.agent_type,
            kind: tile.kind,
            status: tile.status,
            link_state: tile.link_state,
            disconnected: tile.disconnected,
            ctx_pct: None,
            buddy_id: String::new(),
            hat: BuddyHat::None,
            accessory: BuddyAccessory::None,
            dynamic_title: None,
            title_pinned: false,
        });
        if self.active_session_id.is_empty()
            || !self.sessions.iter().any(|s| s.id == self.active_session_id)
        {
            self.active_session_id = id;
        }
        true
    }

    /// Removes registered-surface tiles matching `predicate`, updating active selection if needed.
    pub fn remove_surface_tiles_matching<F>(&mut self, predicate: F)
    where
        F: Fn(&SessionItem) -> bool,
    {
        let ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| s.kind.is_non_pty() && predicate(s))
            .map(|s| s.id.clone())
            .collect();
        for id in ids {
            let _ = self.delete_session(&id);
        }
    }

    /// Removes a session safely (used by `1600ms` hold-to-delete) and updates active selection.
    pub fn delete_session(&mut self, id: &str) -> bool {
        let Some(pos) = self.sessions.iter().position(|s| s.id == id) else {
            return false;
        };
        let prev_folder = self.sessions.remove(pos).folder;
        if self.dragged_session_id.as_deref() == Some(id) {
            self.dragged_session_id = None;
            self.drop_target = None;
        } else if matches!(
            self.drop_target,
            Some(DropTarget::GroupWithSession(ref tid)) if tid == id
        ) {
            self.drop_target = None;
        }
        if matches!(
            self.inline_edit,
            Some(InlineEditState {
                target: InlineEditTarget::Session { id: ref edit_id },
                ..
            }) if edit_id == id
        ) {
            self.inline_edit = None;
        }
        if self.active_session_id == id {
            self.active_session_id = self
                .sessions
                .get(pos.min(self.sessions.len().saturating_sub(1)))
                .map(|s| s.id.clone())
                .unwrap_or_default();
        }
        self.selected_session_ids.retain(|sid| sid != id);
        if self.selected_session_ids.len() <= 1 {
            self.selected_session_ids.clear();
        }
        self.title_revision = self.title_revision.wrapping_add(1);
        self.dissolve_folder_if_empty(&prev_folder);
        true
    }

    /// Returns the currently multi-selected session IDs (empty when in normal single-select mode).
    #[must_use]
    pub fn selected_session_ids(&self) -> &[String] {
        &self.selected_session_ids
    }

    /// Returns `true` when `session_id` is part of an active multi-selection.
    #[must_use]
    pub fn is_session_multi_selected(&self, session_id: &str) -> bool {
        self.selected_session_ids
            .iter()
            .any(|sid| sid == session_id)
    }

    /// Returns `true` when 2 or more sessions are multi-selected.
    #[must_use]
    pub fn is_multi_select_active(&self) -> bool {
        self.selected_session_ids.len() >= 2
    }

    /// Clears all multi-selected sessions, returning to normal single-select mode.
    pub fn clear_multi_select(&mut self) {
        self.selected_session_ids.clear();
    }

    /// Toggles `session_id` in the multi-selection set (`⌘+Click`).
    ///
    /// When starting from single-select, seeds the selection with the currently active session
    /// before adding `session_id`. Collapses back to empty if fewer than 2 sessions remain.
    pub fn toggle_multi_select(&mut self, session_id: &str) -> bool {
        if !self.sessions.iter().any(|s| s.id == session_id) {
            return false;
        }
        if self.selected_session_ids.is_empty() {
            if !self.active_session_id.is_empty()
                && self.sessions.iter().any(|s| s.id == self.active_session_id)
            {
                self.selected_session_ids
                    .push(self.active_session_id.clone());
            }
            if session_id != self.active_session_id {
                self.selected_session_ids.push(session_id.to_owned());
            } else {
                // Cmd+Clicking the already-active session alone stays in single-select.
                self.selected_session_ids.clear();
            }
            return true;
        }
        if let Some(pos) = self
            .selected_session_ids
            .iter()
            .position(|sid| sid == session_id)
        {
            self.selected_session_ids.remove(pos);
            if self.selected_session_ids.len() <= 1 {
                self.selected_session_ids.clear();
            }
        } else {
            self.selected_session_ids.push(session_id.to_owned());
        }
        true
    }

    /// Creates a new uniquely named folder (`Cmd+Shift+N`), expands it, and enters inline rename.
    /// Returns the stable `folder_id` of the created folder.
    pub fn create_folder(&mut self, seed_name: Option<&str>) -> String {
        let base = seed_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("New Folder");
        let mut candidate = base.to_owned();
        let mut suffix = 2u32;
        while self
            .folders
            .iter()
            .any(|f| f.name.eq_ignore_ascii_case(&candidate))
        {
            candidate = format!("{base} {suffix}");
            suffix = suffix.saturating_add(1);
        }
        let folder_id = self.alloc_unique_folder_id(&candidate);
        self.folders.push(FolderGroup {
            id: folder_id.clone(),
            name: candidate.clone(),
            collapsed: false,
        });
        self.inline_edit = Some(InlineEditState {
            target: InlineEditTarget::Folder {
                id: folder_id.clone(),
                original_name: candidate.clone(),
            },
            editor: TextEditor::with_text(candidate),
        });
        folder_id
    }

    /// Finds an existing folder matching `name` (case-insensitive) or creates a new one
    /// without entering inline edit mode. Returns `(folder_id, created)`.
    pub fn ensure_folder_named(&mut self, name: &str) -> (String, bool) {
        let trimmed = name.trim();
        let label = if trimmed.is_empty() {
            DEFAULT_FOLDER_NAME
        } else {
            trimmed
        };
        if let Some(existing) = self
            .folders
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(label) || f.id.eq_ignore_ascii_case(label))
        {
            return (existing.id.clone(), false);
        }
        let folder_id = self.alloc_unique_folder_id(label);
        self.folders.push(FolderGroup {
            id: folder_id.clone(),
            name: label.to_owned(),
            collapsed: false,
        });
        (folder_id, true)
    }

    /// Monotonic revision bumped whenever any session's effective displayed title changes
    /// (zero-alloc dirty check for AppKit/bridge poll loops across active and background sessions).
    #[must_use]
    pub const fn title_revision(&self) -> u64 {
        self.title_revision
    }

    /// Updates a session's host label directly on its [`SessionItem`].
    pub fn set_session_host(&mut self, session_id: &str, host: &str) -> bool {
        let trimmed = host.trim();
        if trimmed.is_empty() {
            return false;
        }
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) else {
            return false;
        };
        if sess.host == trimmed {
            return false;
        }
        sess.host = trimmed.to_owned();
        true
    }

    /// Returns the effective displayed title for `sess`: explicit user-pinned `sess.name`
    /// always wins; otherwise displays the latest passive dynamic OSC/activity title if present,
    /// falling back to `sess.name`.
    #[must_use]
    pub fn effective_session_title<'a>(&'a self, sess: &'a SessionItem) -> &'a str {
        if sess.title_pinned {
            return sess.name.as_str();
        }
        sess.dynamic_title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(sess.name.as_str())
    }

    /// Returns the effective displayed title for `session_id`, if present.
    #[must_use]
    pub fn effective_title_for_id(&self, session_id: &str) -> Option<&str> {
        self.sessions
            .iter()
            .find(|s| s.id == session_id)
            .map(|s| self.effective_session_title(s))
    }

    /// Returns the latest passive dynamic title recorded for `session_id`, if any.
    #[must_use]
    pub fn session_dynamic_title(&self, session_id: &str) -> Option<&str> {
        self.sessions
            .iter()
            .find(|s| s.id == session_id)
            .and_then(|s| s.dynamic_title.as_deref())
    }

    /// Returns `true` when `session_id` has an explicitly user-pinned name.
    #[must_use]
    pub fn is_session_title_pinned(&self, session_id: &str) -> bool {
        self.sessions
            .iter()
            .find(|s| s.id == session_id)
            .is_some_and(|s| s.title_pinned)
    }

    /// Marks or clears explicit title pinning for `session_id`.
    /// Returns `true` when the pinned flag changed.
    pub fn set_session_title_pinned(&mut self, session_id: &str, pinned: bool) -> bool {
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) else {
            return false;
        };
        if sess.title_pinned == pinned {
            return false;
        }
        sess.title_pinned = pinned;
        self.title_revision = self.title_revision.wrapping_add(1);
        true
    }

    /// Updates a session's passive dynamic OSC/activity title without mutating `sess.name` or
    /// overriding explicitly pinned sessions (zero allocations on steady-state no-ops).
    /// Returns `true` iff the effective displayed title changed.
    pub fn set_session_dynamic_title(&mut self, session_id: &str, title: Option<&str>) -> bool {
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) else {
            return false;
        };
        let normalized = title.map(str::trim).filter(|s| !s.is_empty());
        if sess.dynamic_title.as_deref() == normalized {
            return false;
        }
        let effective_changed = if sess.title_pinned {
            false
        } else {
            let base = sess.name.as_str();
            sess.dynamic_title.as_deref().unwrap_or(base) != normalized.unwrap_or(base)
        };
        sess.dynamic_title = normalized.map(ToOwned::to_owned);
        if effective_changed {
            self.title_revision = self.title_revision.wrapping_add(1);
        }
        effective_changed
    }

    /// Updates a session's fallback base `name` and/or `workspace` without pinning it
    /// (no-op for `name` when the session is explicitly pinned).
    pub fn update_session_fallback_identity(
        &mut self,
        session_id: &str,
        workspace: Option<&str>,
        fallback_name: Option<&str>,
    ) -> bool {
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) else {
            return false;
        };
        let mut changed = false;
        let mut name_changed = false;
        if let Some(ws) = workspace.map(str::trim).filter(|s| !s.is_empty()) {
            if sess.workspace != ws {
                sess.workspace = ws.to_owned();
                changed = true;
            }
        }
        if !sess.title_pinned {
            if let Some(name) = fallback_name.map(str::trim).filter(|s| !s.is_empty()) {
                if sess.name != name {
                    sess.name = name.to_owned();
                    changed = true;
                    name_changed = true;
                }
            }
        }
        if name_changed {
            self.title_revision = self.title_revision.wrapping_add(1);
        }
        changed
    }

    /// Programmatically renames a session and pins its title so passive OSC updates cannot clobber it.
    /// Returns `true` when the session existed and its base name or pinned state changed.
    pub fn rename_session(&mut self, session_id: &str, new_name: &str) -> bool {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return false;
        }
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) else {
            return false;
        };
        let name_changed = if sess.name == trimmed {
            false
        } else {
            sess.name = trimmed.to_owned();
            true
        };
        let newly_pinned = !sess.title_pinned;
        sess.title_pinned = true;
        if name_changed || newly_pinned {
            self.title_revision = self.title_revision.wrapping_add(1);
            true
        } else {
            false
        }
    }

    pub fn toggle_folder_collapsed(&mut self, name_or_id: &str) -> bool {
        if let Some(pos) = self.find_folder_index(name_or_id) {
            self.folders[pos].collapsed = !self.folders[pos].collapsed;
            true
        } else {
            false
        }
    }

    /// Safe-ungroup folder deletion: NEVER destroys or orphans child sessions!
    /// Moves any sessions inside `folder_key` (folder ID or name) to a valid fallback folder
    /// (`OwO` if remaining, else first remaining folder, else creates `Unfiled`), or ungroups them
    /// in optional-folders live mode.
    pub fn delete_folder_safe(&mut self, folder_key: &str) -> Option<FolderDeleteOutcome> {
        let pos = self.find_folder_index(folder_key)?;
        let removed = self.folders.remove(pos);
        let folder_id = removed.id;
        let folder_name = removed.name;

        let moved_session_ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| s.folder == folder_id)
            .map(|s| s.id.clone())
            .collect();

        let fallback_folder = if self.optional_folders {
            for sess in &mut self.sessions {
                if sess.folder == folder_id {
                    sess.folder.clear();
                }
            }
            None
        } else if !moved_session_ids.is_empty() {
            let chosen_id = if let Some(f) = self
                .folders
                .iter()
                .find(|f| f.id == DEFAULT_FOLDER_NAME || f.name == DEFAULT_FOLDER_NAME)
            {
                f.id.clone()
            } else if let Some(first) = self.folders.first() {
                first.id.clone()
            } else {
                let fallback = if folder_name == FALLBACK_UNFILED_FOLDER {
                    DEFAULT_FOLDER_NAME.to_owned()
                } else {
                    FALLBACK_UNFILED_FOLDER.to_owned()
                };
                self.folders.insert(
                    0,
                    FolderGroup {
                        id: fallback.clone(),
                        name: fallback.clone(),
                        collapsed: false,
                    },
                );
                fallback
            };
            if let Some(folder) = self.folders.iter_mut().find(|f| f.id == chosen_id) {
                folder.collapsed = false;
            }
            for sess in &mut self.sessions {
                if sess.folder == folder_id {
                    sess.folder = chosen_id.clone();
                }
            }
            Some(chosen_id)
        } else {
            if self.folders.is_empty() {
                self.folders.push(FolderGroup {
                    id: DEFAULT_FOLDER_NAME.to_owned(),
                    name: DEFAULT_FOLDER_NAME.to_owned(),
                    collapsed: false,
                });
            }
            None
        };

        if self.drop_target.as_ref().and_then(DropTarget::folder_name) == Some(folder_id.as_str()) {
            self.drop_target = None;
        }
        if matches!(
            self.inline_edit,
            Some(InlineEditState {
                target: InlineEditTarget::Folder { ref id, .. },
                ..
            }) if id == &folder_id
        ) {
            self.inline_edit = None;
        }

        Some(FolderDeleteOutcome {
            deleted_folder_id: folder_id,
            deleted_folder: folder_name,
            fallback_folder,
            moved_session_ids,
        })
    }

    pub fn move_session_to_folder(&mut self, session_id: &str, folder_key: &str) -> bool {
        let Some(pos) = self.sessions.iter().position(|s| s.id == session_id) else {
            return false;
        };
        let prev_folder = self.sessions[pos].folder.clone();
        let canonical = self.ensure_folder_exists(folder_key);
        if let Some(folder) = self.folders.iter_mut().find(|f| f.id == canonical) {
            folder.collapsed = false;
        }
        self.sessions[pos].folder = canonical.clone();
        if prev_folder != canonical {
            self.dissolve_folder_if_empty(&prev_folder);
        }
        true
    }

    /// Moves `session_id` to the top-level ungrouped list at `target_index` (zero-based index
    /// among remaining ungrouped sessions) and auto-dissolves its previous folder if empty.
    /// Returns `false` in mandatory-folder (demo) mode.
    pub fn ungroup_session(&mut self, session_id: &str, target_index: usize) -> bool {
        if !self.optional_folders {
            return false;
        }
        let Some(old_pos) = self.sessions.iter().position(|s| s.id == session_id) else {
            return false;
        };
        let mut item = self.sessions.remove(old_pos);
        let prev_folder = std::mem::take(&mut item.folder);

        let ungrouped_positions: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| s.is_ungrouped().then_some(idx))
            .collect();
        let insert_pos = if ungrouped_positions.is_empty() {
            0
        } else if target_index >= ungrouped_positions.len() {
            ungrouped_positions[ungrouped_positions.len() - 1] + 1
        } else {
            ungrouped_positions[target_index]
        };
        self.sessions.insert(insert_pos, item);
        self.dissolve_folder_if_empty(&prev_folder);
        true
    }

    /// Creates a new uniquely named `"Group N"` folder containing `[target_id, dragged_id]`,
    /// activates inline rename on the new folder, and dissolves `dragged_id`'s old folder if empty.
    pub fn group_sessions_into_folder(
        &mut self,
        dragged_id: &str,
        target_id: &str,
    ) -> Option<String> {
        if dragged_id == target_id {
            return None;
        }
        let target_is_ungrouped = self
            .sessions
            .iter()
            .find(|s| s.id == target_id)
            .is_some_and(SessionItem::is_ungrouped);
        if !target_is_ungrouped {
            return None;
        }
        let dragged_pos = self.sessions.iter().position(|s| s.id == dragged_id)?;

        let mut n = 1u32;
        let new_folder = loop {
            let candidate = format!("Group {n}");
            if !self
                .folders
                .iter()
                .any(|f| f.name.eq_ignore_ascii_case(&candidate))
            {
                break candidate;
            }
            n = n.saturating_add(1);
        };

        let new_folder_id = self.alloc_unique_folder_id(&new_folder);
        let mut dragged = self.sessions.remove(dragged_pos);
        let prev_folder = std::mem::replace(&mut dragged.folder, new_folder_id.clone());
        let target_pos = self.sessions.iter().position(|s| s.id == target_id)?;
        self.sessions[target_pos].folder = new_folder_id.clone();
        self.sessions.insert(target_pos + 1, dragged);

        self.folders.push(FolderGroup {
            id: new_folder_id.clone(),
            name: new_folder.clone(),
            collapsed: false,
        });
        self.inline_edit = Some(InlineEditState {
            target: InlineEditTarget::Folder {
                id: new_folder_id.clone(),
                original_name: new_folder.clone(),
            },
            editor: TextEditor::with_text(new_folder),
        });
        self.dissolve_folder_if_empty(&prev_folder);
        Some(new_folder_id)
    }

    fn dissolve_folder_if_empty(&mut self, folder_id: &str) {
        if !self.optional_folders || folder_id.trim().is_empty() {
            return;
        }
        if self.sessions.iter().any(|s| s.folder == folder_id) {
            return;
        }
        let existed = self.folders.iter().any(|f| f.id == folder_id);
        self.folders.retain(|f| f.id != folder_id);
        if existed && !self.dissolved_folder_ids.iter().any(|id| id == folder_id) {
            self.dissolved_folder_ids.push(folder_id.to_owned());
        }
        if self.drop_target.as_ref().and_then(DropTarget::folder_name) == Some(folder_id) {
            self.drop_target = None;
        }
        if matches!(
            self.inline_edit,
            Some(InlineEditState {
                target: InlineEditTarget::Folder { ref id, .. },
                ..
            }) if id == folder_id
        ) {
            self.inline_edit = None;
        }
    }

    /// Reorders `session_id` within `target_folder` (or top-level ungrouped when `target_folder`
    /// is empty) to `target_index` (zero-based index among that container's remaining sessions).
    pub fn reorder_session(
        &mut self,
        session_id: &str,
        target_folder: &str,
        target_index: usize,
    ) -> bool {
        if target_folder.trim().is_empty() {
            return self.ungroup_session(session_id, target_index);
        }
        let Some(old_pos) = self.sessions.iter().position(|s| s.id == session_id) else {
            return false;
        };
        let canonical = self.ensure_folder_exists(target_folder);
        if let Some(folder) = self.folders.iter_mut().find(|f| f.id == canonical) {
            folder.collapsed = false;
        }
        let mut item = self.sessions.remove(old_pos);
        let prev_folder = std::mem::replace(&mut item.folder, canonical.clone());

        let folder_positions: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| (s.folder == canonical).then_some(idx))
            .collect();

        let insert_pos = if folder_positions.is_empty() {
            self.sessions.len()
        } else if target_index >= folder_positions.len() {
            folder_positions[folder_positions.len() - 1] + 1
        } else {
            folder_positions[target_index]
        };
        self.sessions.insert(insert_pos, item);
        if prev_folder != canonical {
            self.dissolve_folder_if_empty(&prev_folder);
        }
        true
    }

    /// Starts dragging `session_id` for drag-and-drop move/reorder/group.
    pub fn begin_session_drag(&mut self, session_id: &str) -> bool {
        if self.sessions.iter().any(|s| s.id == session_id) {
            self.dragged_session_id = Some(session_id.to_owned());
            self.drop_target = None;
            true
        } else {
            false
        }
    }

    /// Highlights `folder_name` as the active drop target during a session drag.
    pub fn set_drop_target_folder(&mut self, folder_name: Option<&str>) {
        self.drop_target = folder_name.map(|f| DropTarget::IntoFolder(f.to_owned()));
    }

    /// Sets the active [`DropTarget`] during a live drag operation.
    pub fn set_drop_target(&mut self, target: Option<DropTarget>) {
        self.drop_target = target;
    }

    #[must_use]
    pub fn dragged_session_id(&self) -> Option<&str> {
        self.dragged_session_id.as_deref()
    }

    #[must_use]
    pub fn drop_target_folder(&self) -> Option<&str> {
        self.drop_target.as_ref().and_then(DropTarget::folder_name)
    }

    #[must_use]
    pub const fn drop_target(&self) -> Option<&DropTarget> {
        self.drop_target.as_ref()
    }

    /// Drops the currently dragged session into `folder_name` and clears drag state.
    pub fn complete_session_drag(&mut self, folder_name: &str) -> bool {
        let Some(sid) = self.dragged_session_id.take() else {
            self.drop_target = None;
            return false;
        };
        self.drop_target = None;
        self.move_session_to_folder(&sid, folder_name)
    }

    /// Drops the currently dragged session into `(target_folder, target_index)` and clears drag state.
    pub fn complete_session_reorder(&mut self, target_folder: &str, target_index: usize) -> bool {
        let Some(sid) = self.dragged_session_id.take() else {
            self.drop_target = None;
            return false;
        };
        self.drop_target = None;
        self.reorder_session(&sid, target_folder, target_index)
    }

    /// Completes the active drag against a resolved [`DropTarget`] and clears drag state.
    pub fn complete_session_drop(&mut self, target: DropTarget) -> Option<SessionDropOutcome> {
        let sid = self.dragged_session_id.take()?;
        self.drop_target = None;
        match target {
            DropTarget::GroupWithSession(target_id) => {
                let folder = self.group_sessions_into_folder(&sid, &target_id)?;
                Some(SessionDropOutcome::CreatedFolder {
                    folder,
                    target_session_id: target_id,
                    dragged_session_id: sid,
                })
            }
            DropTarget::IntoFolder(folder) => {
                if self.reorder_session(&sid, &folder, usize::MAX) {
                    Some(SessionDropOutcome::MovedToFolder(folder))
                } else {
                    None
                }
            }
            DropTarget::ReorderSlot {
                folder,
                insert_index,
            } => {
                let post_index =
                    self.visual_slot_to_post_index(&sid, folder.as_deref(), insert_index);
                let ok = match folder.as_deref() {
                    Some(f) => self.reorder_session(&sid, f, post_index),
                    None => self.ungroup_session(&sid, post_index),
                };
                ok.then_some(SessionDropOutcome::Reordered {
                    folder,
                    index: post_index,
                })
            }
        }
    }

    fn visual_slot_to_post_index(
        &self,
        dragged_sid: &str,
        target_folder: Option<&str>,
        visual_slot: usize,
    ) -> usize {
        let same_container_idx = self
            .sessions
            .iter()
            .filter(|s| s.folder_id() == target_folder)
            .position(|s| s.id == dragged_sid);
        match same_container_idx {
            Some(old_idx) if visual_slot > old_idx => visual_slot.saturating_sub(1),
            _ => visual_slot,
        }
    }

    /// Cancels any active session drag without mutating folder assignments.
    pub fn cancel_session_drag(&mut self) {
        self.dragged_session_id = None;
        self.drop_target = None;
    }

    /// Returns the active [`InlineRenameTarget`] if an inline rename is in progress.
    #[must_use]
    pub fn inline_rename_target(&self) -> Option<InlineRenameTarget> {
        self.inline_edit
            .as_ref()
            .map(|e| InlineRenameTarget::from(&e.target))
    }

    /// Returns the active inline rename draft text if editing.
    #[must_use]
    pub fn inline_rename_draft(&self) -> Option<&str> {
        self.inline_edit.as_ref().map(|e| e.editor.text())
    }

    /// Begins inline rename for a session or folder target.
    pub fn start_inline_rename(&mut self, target: InlineRenameTarget) -> bool {
        match target {
            InlineRenameTarget::Session(id) => self.start_rename_session(&id),
            InlineRenameTarget::Folder(name) => self.start_rename_folder(&name),
        }
    }

    /// Updates the draft string of the active inline rename.
    pub fn set_inline_rename_draft(&mut self, draft: impl Into<String>) {
        self.set_edit_draft(draft);
    }

    /// Commits the active inline rename if valid.
    pub fn commit_inline_rename(&mut self) -> Option<RenameOutcome> {
        self.commit_inline_edit()
    }

    /// Cancels the active inline rename without applying changes.
    pub fn cancel_inline_rename(&mut self) -> bool {
        self.cancel_inline_edit()
    }

    pub fn start_rename_session(&mut self, id: &str) -> bool {
        let Some(sess) = self.sessions.iter().find(|s| s.id == id) else {
            return false;
        };
        let initial = self.effective_session_title(sess).to_owned();
        self.inline_edit = Some(InlineEditState {
            target: InlineEditTarget::Session { id: id.to_owned() },
            editor: TextEditor::with_text(initial),
        });
        true
    }

    pub fn start_rename_folder(&mut self, name_or_id: &str) -> bool {
        let Some(pos) = self.find_folder_index(name_or_id) else {
            return false;
        };
        let folder = &self.folders[pos];
        self.inline_edit = Some(InlineEditState {
            target: InlineEditTarget::Folder {
                id: folder.id.clone(),
                original_name: folder.name.clone(),
            },
            editor: TextEditor::with_text(folder.name.clone()),
        });
        true
    }

    pub fn set_edit_draft(&mut self, draft: impl Into<String>) {
        if let Some(ref mut edit) = self.inline_edit {
            edit.editor.set_text(draft);
        }
    }

    pub fn append_edit_text(&mut self, text: &str) {
        if let Some(ref mut edit) = self.inline_edit {
            let clean = sanitize_inline_single_line(text);
            edit.editor.insert_str(&clean);
        }
    }

    pub fn backspace_edit_text(&mut self) {
        if let Some(ref mut edit) = self.inline_edit {
            let _ = edit.editor.backspace();
        }
    }

    /// Commits the active inline rename if non-empty and non-colliding; clears inline edit state.
    pub fn commit_inline_edit(&mut self) -> Option<RenameOutcome> {
        let edit = self.inline_edit.take()?;
        let next = edit.editor.text().trim().to_owned();
        if next.is_empty() {
            return None;
        }
        match edit.target {
            InlineEditTarget::Session { id } => {
                let sess = self.sessions.iter_mut().find(|s| s.id == id)?;
                let newly_pinned = !sess.title_pinned;
                sess.title_pinned = true;
                if sess.name == next && !newly_pinned {
                    return None;
                }
                let from = std::mem::replace(&mut sess.name, next.clone());
                self.title_revision = self.title_revision.wrapping_add(1);
                Some(RenameOutcome::Session { id, from, to: next })
            }
            InlineEditTarget::Folder { id, original_name } => {
                if original_name == next {
                    return None;
                }
                let collides = self
                    .folders
                    .iter()
                    .any(|f| f.id != id && f.name.eq_ignore_ascii_case(&next));
                if collides {
                    return None;
                }
                let folder = self.folders.iter_mut().find(|f| f.id == id)?;
                folder.name = next.clone();
                Some(RenameOutcome::Folder {
                    id,
                    from: original_name,
                    to: next,
                })
            }
        }
    }

    pub fn cancel_inline_edit(&mut self) -> bool {
        self.inline_edit.take().is_some()
    }

    fn ensure_folder_exists(&mut self, folder_name: &str) -> String {
        ensure_folder_in(&mut self.folders, folder_name)
    }

    /// Appends the full Variant `#16` Left Rail scene using Wave 1 primitives:
    /// - `SceneQuad::v16_frame(..., theme.tokens.border, is_pixel)` at `Z_PANEL`
    /// - Living `268x92` 10-biome Habitat Diorama (`biome_art::append_habitat_room_scene`,
    ///   walking/hopping `BuddyCatalog` helper with `flip_x`, auto-Santa hat in Christmas,
    ///   accessory, and alert/biome speech bubble) OR minimal `WORKSPACE STATUS` strip
    /// - Collapsible folders (`PxIcon` chevron + folder, hover/empty-only delete, drag-drop zone)
    ///   & `62px` session cards with distinct 16-buddy species sprites + `zZ`/`!`/`?` pose badges,
    ///   biome-native `8x8` pixel status pips, `DISCONNECTED` pill, and minimal monograms
    /// - `4x2` keybar with `PxIcon::Cmd`, `PxIcon::ArrowUpDown`, twin `3x2` double-tap pips
    ///   (1st/2nd tap tick illumination), `cmd_held` accent border highlight, and per-keycap depress.
    pub fn append_v16_left_rail_scene(
        &self,
        bounds: Rect,
        theme: &ResolvedTheme,
        opts: LeftRailRenderOptions<'_>,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        if !bounds.x.is_finite()
            || !bounds.y.is_finite()
            || !bounds.width.is_finite()
            || !bounds.height.is_finite()
            || bounds.width <= 0.0
            || bounds.height <= 0.0
        {
            return;
        }
        let is_pixel = theme.is_pixel();
        let t = &theme.tokens;

        scene.push_quad(
            SceneQuad::v16_frame_for_biome(
                "left_rail",
                bounds,
                t.panel,
                t.border,
                &theme.palette_id,
                is_pixel,
            )
            .with_z_layer(Z_PANEL),
        );
        if is_pixel {
            append_biome_frame_texture(scene, theme.biome_art(), bounds, Z_PANEL);
        }

        let pad = 10.0;
        let inner_w = (bounds.width - pad * 2.0).max(32.0);
        let stage_rect = Rect::new(bounds.x + pad, bounds.y + pad, inner_w, STATUS_STRIP_HEIGHT);

        if theme.show_habitat && opts.buddy_enabled {
            self.append_v16_habitat_diorama(stage_rect, theme, opts, scene, hit_rects);
        } else {
            self.append_v16_workspace_status_strip(stage_rect, theme, opts, scene, hit_rects);
        }

        let keybar_h = (7.0 + (KEYBAR_ROWS as f64) * KEYCAP_HEIGHT + KEYCAP_GAP + 5.0)
            .min((bounds.height - pad * 2.0).max(24.0));
        let keybar_rect = Rect::new(
            bounds.x + pad,
            (bounds.y + bounds.height - pad - keybar_h).max(bounds.y + pad),
            inner_w,
            keybar_h,
        );
        let list_rect = Self::v16_list_rect(bounds);

        self.append_v16_folders_and_sessions(list_rect, theme, opts, scene, hit_rects);
        self.append_v16_keybar(keybar_rect, theme, is_pixel, opts, scene, hit_rects);
    }

    fn append_v16_habitat_diorama(
        &self,
        stage_rect: Rect,
        theme: &ResolvedTheme,
        opts: LeftRailRenderOptions<'_>,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        scene.push_quad(
            SceneQuad::new(
                "habitat_stage",
                "habitat",
                stage_rect.x,
                stage_rect.y,
                stage_rect.width,
                stage_rect.height,
                t.bg,
            )
            .with_border(t.border_hi, 2.0)
            .with_z_layer(Z_PANEL),
        );

        let inner_stage = Rect::new(
            stage_rect.x + 2.0,
            stage_rect.y + 2.0,
            (stage_rect.width - 4.0).max(16.0),
            (stage_rect.height - 4.0).max(16.0),
        );
        append_habitat_room_scene_with_props(
            scene,
            theme.biome_art(),
            inner_stage,
            opts.now_ms,
            opts.reduce_motion,
            self.habitat.prop_render_state(),
        );

        let alert_sess = self
            .sessions
            .iter()
            .find(|s| s.status == SessionStatus::NeedsAttention || s.is_disconnected());
        let is_alert = alert_sess.is_some() || self.habitat.is_alert;

        // Push parent stage first, then props, buddy, and bubble.
        let prop_y = inner_stage.bottom() - 56.0;
        push_hit(
            hit_rects,
            "habitat_stage",
            "habitat",
            stage_rect.x,
            stage_rect.y,
            stage_rect.width,
            stage_rect.height,
        );
        push_hit(
            hit_rects,
            "habitat_prop_left",
            "habitat_prop",
            inner_stage.x + 8.0,
            prop_y,
            32.0,
            40.0,
        );
        push_hit(
            hit_rects,
            "habitat_prop_right",
            "habitat_prop",
            inner_stage.right() - 40.0,
            prop_y,
            32.0,
            40.0,
        );

        let max_local_x = (stage_rect.width - 62.0).max(HABITAT_STAGE_MIN_X);
        let clamped_x = self
            .habitat
            .x
            .clamp(HABITAT_STAGE_MIN_X, max_local_x)
            .min((stage_rect.width - 40.0).max(0.0));
        let buddy_x = stage_rect.x + clamped_x;
        let buddy_y = stage_rect.bottom() - 14.0 - 40.0 + self.habitat.hop_y;

        scene.push_quad(
            SceneQuad::new(
                "habitat_buddy_shadow",
                "decoration",
                buddy_x + 9.0,
                stage_rect.bottom() - 15.0,
                22.0,
                4.0,
                ColorRgba::rgba(0, 0, 0, 140),
            )
            .with_z_layer(Z_PANEL),
        );

        let (pose, frame_col) =
            self.habitat_buddy_pose_and_col(opts.now_ms, scene.anim_seed, opts.reduce_motion);
        let badge = self.habitat_buddy_badge();
        let effective_hat = self.habitat.effective_hat_with_gear_and_art(
            &theme.palette_id,
            theme.biome_art(),
            opts.buddy_gear_enabled,
        );
        let buddy_rect = Rect::new(buddy_x, buddy_y, 40.0, 40.0);

        let catalog: &BuddyCatalog = match opts.buddy_catalog {
            Some(c) => c,
            None => BuddyCatalog::global(),
        };
        catalog.push_buddy_composite(
            scene,
            "habitat_buddy_sprite",
            self.habitat.helper_buddy_id(),
            (pose, frame_col),
            buddy_rect,
            BuddyStyle {
                flip_x: !self.habitat.facing_right,
                hat: effective_hat,
                accessory: self.habitat.accessory,
                badge,
                biome_id: &theme.palette_id,
                z_layer: Z_PANEL,
            },
        );

        push_hit(
            hit_rects,
            "habitat_buddy",
            "habitat_buddy",
            buddy_rect.x,
            buddy_rect.y,
            buddy_rect.width,
            buddy_rect.height,
        );

        let bubble_text = if let Some(sess) = alert_sess {
            Some(format!("{} needs you!", self.effective_session_title(sess)))
        } else {
            self.habitat
                .bubble
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        if let Some(bubble_text) = bubble_text {
            let bubble_w = ((bubble_text.chars().count() as f64) * 5.8 + 16.0)
                .clamp(68.0, HABITAT_BUBBLE_MAX_W)
                .min((stage_rect.width - 12.0).max(48.0));
            let bubble_h = 18.0;
            let bubble_x = (buddy_x + 20.0 - bubble_w * 0.5)
                .clamp(stage_rect.x + 6.0, stage_rect.right() - bubble_w - 6.0);
            let bubble_y = stage_rect.y + 6.0;
            let bubble_hovered = opts.hovered_id == Some("habitat_bubble");
            let (bubble_bg, bubble_border, bubble_fg) = if is_alert {
                (
                    ColorRgba::rgba(245, 158, 11, 56),
                    ColorRgba::rgb(245, 158, 11),
                    ColorRgba::rgb(253, 230, 138),
                )
            } else {
                (
                    ColorRgba::rgba(11, 13, 18, 230),
                    if bubble_hovered {
                        t.accent
                    } else {
                        t.border_hi
                    },
                    t.text,
                )
            };

            scene.push_quad(
                SceneQuad::new(
                    "habitat_bubble",
                    "button",
                    bubble_x,
                    bubble_y,
                    bubble_w,
                    bubble_h,
                    bubble_bg,
                )
                .with_border(bubble_border, if is_alert { 1.5 } else { 1.0 })
                .with_shadow(2.0, 2.0, 140)
                .with_z_layer(Z_PANEL),
            );
            let inner_w = (bubble_w - 8.0).max(8.0);
            let (visible_text, align) = habitat_bubble_visible_text_and_align(
                &bubble_text,
                inner_w,
                opts.now_ms,
                opts.reduce_motion,
            );
            push_text(
                scene,
                "habitat_bubble_text",
                bubble_x + 4.0,
                bubble_y + 2.0,
                inner_w,
                14.0,
                visible_text,
                9.0,
                true,
                bubble_fg,
                align,
            );
            push_hit(
                hit_rects,
                "habitat_bubble",
                "button",
                bubble_x,
                bubble_y,
                bubble_w,
                bubble_h,
            );
        }

        let hearts_rect = append_habitat_hearts(
            scene,
            theme.biome_art(),
            "habitat_heart",
            inner_stage,
            self.habitat.hearts(),
            t.accent,
            t.border,
            opts.reduce_motion,
            Z_PANEL,
        );
        push_hit(
            hit_rects,
            "habitat_hearts",
            "button",
            hearts_rect.x,
            hearts_rect.y,
            hearts_rect.width,
            hearts_rect.height,
        );

        let marker_lbl = if self.habitat.ambient.sleeping {
            Some("ZZZ".to_owned())
        } else {
            self.habitat
                .ambient
                .marker
                .as_deref()
                .map(|m| m.to_ascii_uppercase())
        };
        let badge_avail_w = (inner_stage.right() - 4.0) - (hearts_rect.right() + 4.0);
        if let Some(lbl) = marker_lbl.filter(|_| badge_avail_w >= 20.0) {
            let bw = ((lbl.len() as f64) * 5.2 + 10.0)
                .clamp(20.0, 74.0)
                .min(badge_avail_w);
            let bx = (inner_stage.right() - bw - 4.0).floor();
            let by = (inner_stage.bottom() - 13.0).floor();
            scene.push_quad(
                SceneQuad::new(
                    "habitat_ambient_badge",
                    "decoration",
                    bx,
                    by,
                    bw,
                    12.0,
                    ColorRgba::rgba(11, 13, 18, 200),
                )
                .with_border(
                    if self.habitat.ambient.sleeping {
                        t.idle
                    } else {
                        t.accent
                    },
                    1.0,
                )
                .with_z_layer(Z_PANEL),
            );
            push_text(
                scene,
                "habitat_ambient_badge_txt",
                bx + 2.0,
                by + 1.0,
                (bw - 4.0).max(8.0),
                10.0,
                lbl,
                7.5,
                true,
                if self.habitat.ambient.sleeping {
                    t.muted
                } else {
                    t.accent
                },
                TextAlign::Center,
            );
        }
    }

    fn append_v16_workspace_status_strip(
        &self,
        stage_rect: Rect,
        theme: &ResolvedTheme,
        opts: LeftRailRenderOptions<'_>,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let hovered = opts.hovered_id == Some("habitat_stage");
        let border_col = if hovered { t.accent } else { t.border };
        let radius = if theme.is_pixel() { 0.0 } else { 4.0 };
        scene.push_quad(
            SceneQuad::new(
                "habitat_stage",
                "status_strip",
                stage_rect.x,
                stage_rect.y,
                stage_rect.width,
                stage_rect.height,
                t.panel_2,
            )
            .with_border(border_col, 1.0)
            .with_radius(radius)
            .with_z_layer(Z_PANEL),
        );

        let lx = stage_rect.x + 10.0;
        let iw = (stage_rect.width - 20.0).max(32.0);
        let badge_text = opts
            .system_metrics
            .and_then(|m| m.scheme_label)
            .unwrap_or(&theme.label);
        let badge_upper = badge_text.to_ascii_uppercase();
        let pill_w = ((badge_upper.chars().count() as f64) * 5.2 + 12.0)
            .clamp(54.0, 102.0)
            .min((iw * 0.45).max(20.0));

        push_text(
            scene,
            "status_strip_title",
            lx,
            stage_rect.y + 6.0,
            (iw - pill_w - 4.0).max(12.0),
            13.0,
            "SYSTEM METRICS",
            9.0,
            true,
            t.accent,
            TextAlign::Left,
        );
        scene.push_quad(
            SceneQuad::new(
                "status_strip_palette_pill",
                "decoration",
                lx + iw - pill_w,
                stage_rect.y + 5.0,
                pill_w,
                14.0,
                t.term_bg,
            )
            .with_border(t.border, 1.0)
            .with_radius(if theme.is_pixel() { 0.0 } else { 2.0 })
            .with_z_layer(Z_PANEL),
        );
        push_text(
            scene,
            "status_strip_palette_label",
            lx + iw - pill_w + 2.0,
            stage_rect.y + 6.0,
            (pill_w - 4.0).max(8.0),
            12.0,
            badge_upper,
            8.0,
            true,
            t.text,
            TextAlign::Center,
        );

        let live_sessions_fallback = self
            .sessions
            .iter()
            .filter(|s| !s.is_disconnected())
            .count();
        let metrics = opts.system_metrics.unwrap_or(SystemMetricsStripSnapshot {
            live_sessions: live_sessions_fallback,
            ..SystemMetricsStripSnapshot::default()
        });

        let bar_color_for = |pct: u8| -> ColorRgba {
            if pct >= 95 {
                t.err
            } else if pct >= 75 {
                t.warn
            } else {
                t.ok
            }
        };

        let cpu_val = if !metrics.is_live_sampled {
            "—".to_owned()
        } else if let (Some(p), Some(e)) = (metrics.cpu_p_core_pct, metrics.cpu_e_core_pct) {
            format!("{}% P{p} E{e}", metrics.cpu_pct)
        } else {
            format!("{}%", metrics.cpu_pct)
        };
        let ram_val = if metrics.ram_total_gb.is_finite()
            && metrics.ram_used_gb.is_finite()
            && metrics.ram_total_gb > 0.0
        {
            format!(
                "{:.0}/{:.0}G {}%",
                metrics.ram_used_gb.max(0.0),
                metrics.ram_total_gb,
                metrics.ram_pct
            )
        } else if metrics.is_live_sampled && metrics.ram_pct > 0 {
            format!("{}%", metrics.ram_pct)
        } else {
            "—".to_owned()
        };
        let ssd_val = if metrics.ssd_total_gb.is_finite()
            && metrics.ssd_used_gb.is_finite()
            && metrics.ssd_total_gb > 0.0
        {
            format!(
                "{:.0}/{:.0}G {}%",
                metrics.ssd_used_gb.max(0.0),
                metrics.ssd_total_gb,
                metrics.ssd_pct
            )
        } else if metrics.is_live_sampled && metrics.ssd_pct > 0 {
            format!("{}%", metrics.ssd_pct)
        } else {
            "—".to_owned()
        };

        let label_w = 28.0;
        let val_w = 88.0_f64.min((iw * 0.42).max(40.0));
        let bar_x = lx + label_w + 4.0;
        let bar_w = (iw - label_w - val_w - 10.0).max(24.0);
        let metric_rows = [
            ("CPU", metrics.cpu_pct, cpu_val),
            ("RAM", metrics.ram_pct, ram_val),
            ("SSD", metrics.ssd_pct, ssd_val),
        ];

        for (idx, (lbl, pct, val_text)) in metric_rows.into_iter().enumerate() {
            let ry = stage_rect.y + 24.0 + (idx as f64) * 15.0;
            push_text(
                scene,
                format!("status_strip_metric_lbl_{idx}"),
                lx,
                ry,
                label_w,
                12.0,
                lbl,
                8.5,
                true,
                t.muted,
                TextAlign::Left,
            );
            // 3px threshold bar matching Figma Variant #16 `5:177` Semantic Telemetry Tokens.
            let bar_y = ry + 4.5;
            scene.push_quad(
                SceneQuad::new(
                    format!("status_strip_metric_track_{idx}"),
                    "decoration",
                    bar_x,
                    bar_y,
                    bar_w,
                    3.0,
                    t.term_bg,
                )
                .with_z_layer(Z_PANEL),
            );
            if metrics.is_live_sampled {
                let fill_w = (bar_w * (f64::from(pct.min(100)) / 100.0)).round();
                if fill_w > 0.0 {
                    scene.push_quad(
                        SceneQuad::new(
                            format!("status_strip_metric_fill_{idx}"),
                            "decoration",
                            bar_x,
                            bar_y,
                            fill_w.min(bar_w),
                            3.0,
                            bar_color_for(pct),
                        )
                        .with_z_layer(Z_PANEL),
                    );
                }
            }
            push_text(
                scene,
                format!("status_strip_metric_val_{idx}"),
                lx + iw - val_w,
                ry,
                val_w,
                12.0,
                val_text,
                8.5,
                true,
                if metrics.is_live_sampled {
                    t.text
                } else {
                    t.muted
                },
                TextAlign::Right,
            );
        }

        let foot_y = stage_rect.bottom() - 19.0;
        scene.push_quad(
            SceneQuad::new(
                "status_strip_foot_div",
                "decoration",
                lx,
                foot_y,
                iw,
                1.0,
                t.border,
            )
            .with_z_layer(Z_PANEL),
        );
        let mut foot_parts = vec![format!("{} live", metrics.live_sessions)];
        if let Some(ctx) = metrics.ctx_pct {
            foot_parts.push(format!("CTX {ctx}%"));
        }
        if let Some(p5) = metrics.pace_5h_pct {
            foot_parts.push(format!("5H {p5}%"));
        }
        push_text(
            scene,
            "status_strip_foot_left",
            lx,
            foot_y + 3.0,
            (iw - 28.0).max(24.0),
            12.0,
            foot_parts.join(" · "),
            8.0,
            false,
            t.muted,
            TextAlign::Left,
        );
        push_text(
            scene,
            "status_strip_foot_right",
            lx + iw - 26.0,
            foot_y + 3.0,
            26.0,
            12.0,
            "⌘M",
            8.0,
            true,
            if hovered { t.accent } else { t.muted },
            TextAlign::Right,
        );
        push_hit(
            hit_rects,
            "habitat_stage",
            "status_strip",
            stage_rect.x,
            stage_rect.y,
            stage_rect.width,
            stage_rect.height,
        );
    }

    fn append_v16_folders_and_sessions(
        &self,
        list_rect: Rect,
        theme: &ResolvedTheme,
        opts: LeftRailRenderOptions<'_>,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let drop_cyan = ColorRgba::rgb(0x38, 0xbd, 0xf8);
        let list_top = list_rect.y;
        let list_bottom = list_rect.bottom();
        let viewport_h = list_rect.height.max(0.0);
        let content_h = self.v16_list_content_height();
        let max_scroll = (content_h - viewport_h).max(0.0);
        let scrollable = max_scroll > 0.0 && viewport_h > 8.0;
        let effective_scroll = self.scroll_offset_px.clamp(0.0, max_scroll);
        let item_w = if scrollable {
            (list_rect.width - LEFT_RAIL_SCROLLBAR_GUTTER).max(32.0)
        } else {
            list_rect.width
        };
        let content_rect = Rect::new(list_rect.x, list_rect.y, item_w, list_rect.height);
        let mut virtual_y = 0.0;
        let folder_hdr_h = LEFT_RAIL_FOLDER_HDR_H;

        // Top-level ungrouped sessions (no folder header chrome).
        let ungrouped: Vec<&SessionItem> =
            self.sessions.iter().filter(|s| s.is_ungrouped()).collect();
        for (sess_idx, sess) in ungrouped.iter().enumerate() {
            let draw_y = list_top + virtual_y - effective_scroll;
            if let Some(vis_y) =
                clamped_visible_y(draw_y, SESSION_TILE_HEIGHT, list_top, list_bottom)
            {
                if self.dragged_session_id.is_some()
                    && matches!(
                        self.drop_target,
                        Some(DropTarget::ReorderSlot {
                            folder: None,
                            insert_index,
                        }) if insert_index == sess_idx
                    )
                {
                    push_session_drop_line(
                        scene,
                        content_rect.x,
                        (vis_y - 4.0).max(list_top),
                        content_rect.width,
                        drop_cyan,
                    );
                }
                self.append_v16_session_tile(
                    sess,
                    Rect::new(
                        content_rect.x,
                        vis_y,
                        content_rect.width,
                        SESSION_TILE_HEIGHT,
                    ),
                    theme,
                    opts,
                    scene,
                    hit_rects,
                );
            }
            virtual_y += SESSION_TILE_HEIGHT + LEFT_RAIL_ITEM_GAP;
        }
        if self.dragged_session_id.is_some()
            && matches!(
                self.drop_target,
                Some(DropTarget::ReorderSlot {
                    folder: None,
                    insert_index,
                }) if insert_index >= ungrouped.len()
            )
        {
            let raw_line_y = if ungrouped.is_empty() {
                list_top
            } else {
                list_top + virtual_y - effective_scroll - 4.0
            };
            if raw_line_y >= list_top - 4.0 && raw_line_y <= list_bottom {
                let line_y = raw_line_y.clamp(list_top, (list_bottom - 4.0).max(list_top));
                push_session_drop_line(
                    scene,
                    content_rect.x,
                    line_y,
                    content_rect.width,
                    drop_cyan,
                );
            }
        }

        for folder in &self.folders {
            let folder_sessions: Vec<&SessionItem> = self
                .sessions
                .iter()
                .filter(|s| s.folder == folder.id)
                .collect();
            let hdr_draw_y = list_top + virtual_y - effective_scroll;
            if let Some(cursor_y) =
                clamped_visible_y(hdr_draw_y, folder_hdr_h, list_top, list_bottom)
            {
                let editing_folder = matches!(
                    self.inline_edit,
                    Some(InlineEditState {
                        target: InlineEditTarget::Folder { ref id, .. },
                        ..
                    }) if id == &folder.id
                );
                let hdr_id = format!("folder_hdr_{}", folder.id);
                let del_id = format!("folder_delete_{}", folder.id);
                let is_drop_target = self.drop_target_folder() == Some(folder.id.as_str());
                let hdr_hovered = opts.hovered_id == Some(hdr_id.as_str());
                let show_delete = folder_sessions.is_empty()
                    || hdr_hovered
                    || opts.hovered_id == Some(del_id.as_str());

                let hdr_border = if is_drop_target {
                    drop_cyan
                } else if editing_folder || hdr_hovered {
                    t.accent
                } else {
                    t.border
                };
                let hdr_bg = if editing_folder {
                    t.panel_2
                } else if is_pixel {
                    ColorRgba::rgba(0, 0, 0, 61)
                } else if is_light_theme(theme) {
                    ColorRgba::rgb(0xd8, 0xdd, 0xe7)
                } else {
                    t.surface
                };
                scene.push_quad(
                    SceneQuad::new(
                        &hdr_id,
                        "folder_header",
                        content_rect.x,
                        cursor_y,
                        content_rect.width,
                        folder_hdr_h,
                        hdr_bg,
                    )
                    .with_border(hdr_border, if is_drop_target { 1.5 } else { 1.0 })
                    .with_z_layer(Z_PANEL),
                );

                push_px_icon(
                    scene,
                    &format!("{hdr_id}_chev"),
                    if folder.collapsed {
                        PxIcon::ChevronRight
                    } else {
                        PxIcon::ChevronDown
                    },
                    Rect::new(content_rect.x + 6.0, cursor_y + 8.0, 8.0, 8.0),
                    Some(t.muted),
                    Z_PANEL,
                );
                push_px_icon(
                    scene,
                    &format!("{hdr_id}_icon"),
                    if folder.collapsed {
                        PxIcon::Folder
                    } else {
                        PxIcon::FolderOpen
                    },
                    Rect::new(content_rect.x + 18.0, cursor_y + 7.0, 10.0, 10.0),
                    Some(t.muted),
                    Z_PANEL,
                );

                let folder_editor = match self.inline_edit {
                    Some(InlineEditState {
                        target: InlineEditTarget::Folder { ref id, .. },
                        ref editor,
                    }) if id == &folder.id => Some(editor),
                    _ => None,
                };
                let title_text = folder_editor
                    .map_or_else(|| folder.name.to_uppercase(), |ed| ed.text().to_uppercase());
                let right_reserve = if show_delete { 46.0 } else { 26.0 };
                let title_rect = Rect::new(
                    content_rect.x + 33.0,
                    cursor_y + 4.0,
                    (content_rect.width - 33.0 - right_reserve).max(20.0),
                    16.0,
                );
                if let Some(ed) = folder_editor {
                    append_inline_edit_selection(
                        scene,
                        ed,
                        format!("folder_edit_sel_{}", folder.id),
                        title_rect,
                        10.0 * 0.62,
                        true,
                        theme,
                    );
                }
                push_text(
                    scene,
                    format!("{hdr_id}_title"),
                    title_rect.x,
                    title_rect.y,
                    title_rect.width,
                    title_rect.height,
                    title_text,
                    10.0,
                    true,
                    if editing_folder { t.text } else { t.muted },
                    TextAlign::Left,
                );
                if let Some(ed) = folder_editor {
                    append_inline_edit_caret(
                        scene,
                        ed,
                        format!("folder_edit_caret_{}", folder.id),
                        title_rect,
                        10.0 * 0.62,
                        true,
                        theme,
                    );
                }

                let cnt_str = folder_sessions.len().to_string();
                let badge_w = ((cnt_str.len() as f64) * 6.0 + 10.0).max(18.0);
                let badge_x = if show_delete {
                    content_rect.right() - 22.0 - badge_w
                } else {
                    content_rect.right() - 6.0 - badge_w
                };
                scene.push_quad(
                    SceneQuad::new(
                        format!("{hdr_id}_cnt_box"),
                        "decoration",
                        badge_x,
                        cursor_y + 4.0,
                        badge_w,
                        16.0,
                        ColorRgba::rgba(0, 0, 0, 107),
                    )
                    .with_border(t.border, 1.0)
                    .with_z_layer(Z_PANEL),
                );
                push_text(
                    scene,
                    format!("{hdr_id}_cnt"),
                    badge_x,
                    cursor_y + 5.0,
                    badge_w,
                    14.0,
                    cnt_str,
                    9.0,
                    true,
                    t.muted,
                    TextAlign::Center,
                );

                push_hit(
                    hit_rects,
                    &hdr_id,
                    "folder_header",
                    content_rect.x,
                    cursor_y,
                    content_rect.width,
                    folder_hdr_h,
                );
                if show_delete {
                    let del_x = content_rect.right() - 20.0;
                    let del_hovered = opts.hovered_id == Some(del_id.as_str());
                    let (del_bg, del_border, del_fg) = if del_hovered {
                        (
                            ColorRgba::rgba(248, 113, 113, 31),
                            ColorRgba::rgb(248, 113, 113),
                            ColorRgba::rgb(248, 113, 113),
                        )
                    } else {
                        (t.panel_2, t.border, t.muted)
                    };
                    scene.push_quad(
                        SceneQuad::new(
                            &del_id,
                            "folder_delete",
                            del_x,
                            cursor_y + 4.0,
                            16.0,
                            16.0,
                            del_bg,
                        )
                        .with_border(del_border, 1.0)
                        .with_z_layer(Z_PANEL),
                    );
                    push_px_icon(
                        scene,
                        &format!("{del_id}_x"),
                        PxIcon::Close,
                        Rect::new(del_x + 4.0, cursor_y + 8.0, 8.0, 8.0),
                        Some(del_fg),
                        Z_PANEL,
                    );
                    push_hit(
                        hit_rects,
                        del_id,
                        "folder_delete",
                        del_x,
                        cursor_y + 4.0,
                        16.0,
                        16.0,
                    );
                }
            }

            virtual_y += folder_hdr_h + LEFT_RAIL_FOLDER_HDR_GAP;
            if folder.collapsed {
                continue;
            }

            let is_drop_target = self.drop_target_folder() == Some(folder.id.as_str());
            if folder_sessions.is_empty() {
                let empty_h = LEFT_RAIL_FOLDER_EMPTY_H;
                let empty_draw_y = list_top + virtual_y - effective_scroll;
                if let Some(cursor_y) =
                    clamped_visible_y(empty_draw_y, empty_h, list_top, list_bottom)
                {
                    let empty_id = format!("folder_empty_{}", folder.id);
                    scene.push_quad(
                        SceneQuad::new(
                            &empty_id,
                            "folder_empty",
                            content_rect.x,
                            cursor_y,
                            content_rect.width,
                            empty_h,
                            ColorRgba::rgba(0, 0, 0, 46),
                        )
                        .with_border(if is_drop_target { drop_cyan } else { t.border }, 1.0)
                        .with_z_layer(Z_PANEL),
                    );
                    push_text(
                        scene,
                        format!("{empty_id}_label"),
                        content_rect.x + 8.0,
                        cursor_y + 7.0,
                        (content_rect.width - 16.0).max(16.0),
                        14.0,
                        "Drop session here",
                        9.5,
                        false,
                        if is_drop_target { drop_cyan } else { t.muted },
                        TextAlign::Center,
                    );
                    push_hit(
                        hit_rects,
                        empty_id,
                        "folder_empty",
                        content_rect.x,
                        cursor_y,
                        content_rect.width,
                        empty_h,
                    );
                }
                virtual_y += empty_h + LEFT_RAIL_ITEM_GAP;
                continue;
            }

            for (sess_idx, sess) in folder_sessions.iter().enumerate() {
                let draw_y = list_top + virtual_y - effective_scroll;
                if let Some(cursor_y) =
                    clamped_visible_y(draw_y, SESSION_TILE_HEIGHT, list_top, list_bottom)
                {
                    if self.dragged_session_id.is_some()
                        && matches!(
                            self.drop_target,
                            Some(DropTarget::ReorderSlot {
                                folder: Some(ref f),
                                insert_index,
                            }) if f == &folder.id && insert_index == sess_idx
                        )
                    {
                        push_session_drop_line(
                            scene,
                            content_rect.x,
                            (cursor_y - 4.0).max(list_top),
                            content_rect.width,
                            drop_cyan,
                        );
                    }
                    self.append_v16_session_tile(
                        sess,
                        Rect::new(
                            content_rect.x,
                            cursor_y,
                            content_rect.width,
                            SESSION_TILE_HEIGHT,
                        ),
                        theme,
                        opts,
                        scene,
                        hit_rects,
                    );
                }
                virtual_y += SESSION_TILE_HEIGHT + LEFT_RAIL_ITEM_GAP;
            }
            if self.dragged_session_id.is_some()
                && matches!(
                    self.drop_target,
                    Some(DropTarget::ReorderSlot {
                        folder: Some(ref f),
                        insert_index,
                    }) if f == &folder.id && insert_index >= folder_sessions.len()
                )
            {
                let raw_line_y = list_top + virtual_y - effective_scroll - 4.0;
                if raw_line_y >= list_top - 4.0 && raw_line_y <= list_bottom {
                    push_session_drop_line(
                        scene,
                        content_rect.x,
                        raw_line_y.clamp(list_top, (list_bottom - 4.0).max(list_top)),
                        content_rect.width,
                        drop_cyan,
                    );
                }
            }
        }

        if scrollable {
            append_v16_left_scrollbar(
                scene,
                list_rect,
                content_h,
                effective_scroll,
                theme,
                is_pixel,
            );
        }
    }

    fn append_v16_session_tile(
        &self,
        sess: &SessionItem,
        tile_rect: Rect,
        theme: &ResolvedTheme,
        opts: LeftRailRenderOptions<'_>,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let drop_cyan = ColorRgba::rgb(0x38, 0xbd, 0xf8);

        let is_active = sess.id == self.active_session_id;
        let is_multi_selected = self.is_session_multi_selected(&sess.id);
        let is_dragged = self.dragged_session_id.as_deref() == Some(sess.id.as_str());
        let is_group_target = self.dragged_session_id.is_some()
            && matches!(
                self.drop_target,
                Some(DropTarget::GroupWithSession(ref tid)) if tid == &sess.id
            );
        let tile_id = format!("session_tile_{}", sess.id);
        let tile_hovered = opts.hovered_id == Some(tile_id.as_str());

        let delete_fx = opts.hold_delete.and_then(|(hold_sid, elapsed_ms)| {
            if hold_sid == sess.id {
                let fx_seed = derive_anim_seed(
                    scene.anim_seed,
                    &format!("delete_fx_{}_{}", theme.palette_id, sess.id),
                );
                Some(build_delete_fx_overlay(
                    &sess.id,
                    theme.biome_art(),
                    theme.chrome_style,
                    opts.reduce_motion,
                    elapsed_ms,
                    tile_rect,
                    fx_seed,
                ))
            } else {
                None
            }
        });
        let (sh_dx, sh_dy) = delete_fx
            .as_ref()
            .map_or((0.0, 0.0), |fx| (fx.shake_dx, fx.shake_dy));
        let card_x = tile_rect.x + sh_dx;
        let card_y = tile_rect.y + sh_dy;

        let base_card_bg = if is_pixel {
            if is_active {
                t.panel_2
            } else {
                ColorRgba::rgba(0, 0, 0, 71)
            }
        } else if is_active {
            t.panel
        } else {
            t.panel_2
        };
        let card_bg = if is_dragged {
            ColorRgba::rgba(
                base_card_bg.r,
                base_card_bg.g,
                base_card_bg.b,
                (u16::from(base_card_bg.a) / 2).max(48) as u8,
            )
        } else if is_group_target || is_multi_selected {
            blend_rgb(base_card_bg, t.accent, 0.16)
        } else if tile_hovered {
            let lift = if is_light_theme(theme) {
                ColorRgba::rgb(0, 0, 0)
            } else {
                ColorRgba::rgb(255, 255, 255)
            };
            blend_rgb(base_card_bg, lift, 0.06)
        } else {
            base_card_bg
        };
        let card_border = if let Some(ref fx) = delete_fx {
            fx.border_override.unwrap_or(t.accent)
        } else if is_group_target {
            t.accent
        } else if is_dragged {
            drop_cyan
        } else if is_active || is_multi_selected || tile_hovered {
            t.accent
        } else {
            t.border
        };

        scene.push_quad(
            SceneQuad::new(
                &tile_id,
                "session_tile",
                card_x,
                card_y,
                tile_rect.width,
                SESSION_TILE_HEIGHT,
                card_bg,
            )
            .with_border(card_border, 2.0)
            .with_z_layer(Z_PANEL),
        );
        if is_active || is_multi_selected {
            scene.push_quad(
                SceneQuad::new(
                    format!("session_active_bar_{}", sess.id),
                    "decoration",
                    card_x + 2.0,
                    card_y + 2.0,
                    3.0,
                    SESSION_TILE_HEIGHT - 4.0,
                    if is_multi_selected && !is_active {
                        t.accent_2
                    } else {
                        t.accent
                    },
                )
                .with_z_layer(Z_PANEL),
            );
        }

        // 38x38 avatar box (`session_avatar_<id>`)
        let av_x = card_x + 8.0;
        let av_y = card_y + 12.0;
        let avatar_id = format!("session_avatar_{}", sess.id);
        let avatar_bg = if is_pixel {
            ColorRgba::rgba(0, 0, 0, 107)
        } else {
            t.surface
        };
        scene.push_quad(
            SceneQuad::new(&avatar_id, "decoration", av_x, av_y, 38.0, 38.0, avatar_bg)
                .with_border(t.border, 1.0)
                .with_z_layer(Z_PANEL),
        );
        if is_pixel {
            let (pose, badge) = sess.buddy_pose_and_badge();
            let buddy_anim = OrganicAnim::new(pose.frame_duration_ms().saturating_mul(8), 12);
            let buddy_seed =
                derive_anim_seed(scene.anim_seed, &format!("session_buddy_{}", sess.id));
            let col = buddy_anim.step(opts.now_ms, buddy_seed, 8, opts.reduce_motion) as u32;
            let catalog: &BuddyCatalog = match opts.buddy_catalog {
                Some(c) => c,
                None => BuddyCatalog::global(),
            };
            catalog.push_buddy_composite(
                scene,
                &format!("session_sprite_{}", sess.id),
                &sess.buddy_id,
                (pose, col),
                Rect::new(av_x + 3.0, av_y + 3.0, 32.0, 32.0),
                BuddyStyle {
                    flip_x: false,
                    hat: sess.hat,
                    accessory: sess.accessory,
                    badge,
                    biome_id: &theme.palette_id,
                    z_layer: Z_PANEL,
                },
            );
        } else {
            let mono = opts
                .agent_registry
                .map_or_else(|| sess.monogram(), |reg| sess.monogram_with_registry(reg));
            push_text(
                scene,
                format!("session_mono_{}", sess.id),
                av_x,
                av_y + 11.0,
                38.0,
                16.0,
                mono,
                10.0,
                true,
                t.accent,
                TextAlign::Center,
            );
        }

        // Biome-native 8x8 pixel status pip sprite (`9x9` logical)
        let pip_biome = if is_pixel {
            theme.palette_id.as_str()
        } else {
            "boring"
        };
        let is_warn_pip = sess.status == SessionStatus::NeedsAttention
            || (sess.is_disconnected() && sess.status != SessionStatus::Error);
        let pip_kind = if is_warn_pip {
            StatusPipKind::Warn
        } else {
            sess.status.pip_kind()
        };
        let pip_seed = derive_anim_seed(scene.anim_seed, &format!("session_pip_{}", sess.id));
        let base_pip_color = if is_warn_pip {
            theme.tokens.warn
        } else {
            sess.status.pip_color(theme)
        };
        let (blink_on, pip_color) = if is_warn_pip {
            let pip_anim = OrganicAnim::new(1_000, 10);
            let on = pip_anim.step(opts.now_ms, pip_seed, 2, opts.reduce_motion) == 0;
            let color = if on {
                base_pip_color
            } else {
                ColorRgba::rgba(base_pip_color.r, base_pip_color.g, base_pip_color.b, 76)
            };
            (on, color)
        } else if pip_kind == StatusPipKind::Thinking {
            let think_anim = OrganicAnim::new(900, 10);
            let step = think_anim.step(opts.now_ms, pip_seed, 3, opts.reduce_motion);
            let alpha = match step {
                1 => 180,
                2 => 120,
                _ => 255,
            };
            (
                true,
                ColorRgba::rgba(base_pip_color.r, base_pip_color.g, base_pip_color.b, alpha),
            )
        } else {
            (true, base_pip_color)
        };
        let pip_rect = Rect::new(card_x + 54.0, card_y + 15.0, 9.0, 9.0);
        let pip_z = if is_warn_pip { Z_PANEL + 1 } else { Z_PANEL };
        if is_warn_pip && blink_on && is_pixel {
            scene.push_glow(SceneGlow::new(
                format!("session_pip_glow_{}", sess.id),
                pip_rect.x + pip_rect.width * 0.5,
                pip_rect.y + pip_rect.height * 0.5,
                8.0,
                [
                    ColorRgba::rgba(base_pip_color.r, base_pip_color.g, base_pip_color.b, 110),
                    ColorRgba::rgba(base_pip_color.r, base_pip_color.g, base_pip_color.b, 48),
                    ColorRgba::rgba(base_pip_color.r, base_pip_color.g, base_pip_color.b, 0),
                ],
                pip_z,
            ));
        }
        scene.push_sprite(status_pip_sprite(
            &format!("session_pip_{}", sess.id),
            pip_biome,
            pip_kind,
            pip_rect,
            pip_color,
            pip_z,
        ));

        // Bold 11px session title or inline rename draft
        let sess_editor = match self.inline_edit {
            Some(InlineEditState {
                target: InlineEditTarget::Session { ref id },
                ref editor,
            }) if id == &sess.id => Some(editor),
            _ => None,
        };
        let editing_sess = sess_editor.is_some();
        let sess_title =
            sess_editor.map_or_else(|| self.effective_session_title(sess), TextEditor::text);
        let link_label = if sess.is_disconnected() {
            Some("DISCONNECTED")
        } else if sess.link_state == SessionLinkState::Reconnecting {
            Some("RECONNECTING")
        } else {
            None
        };
        let link_badge_w = if link_label.is_some() { 70.0 } else { 0.0 };
        let title_rect = Rect::new(
            card_x + 68.0,
            card_y + 11.0,
            (tile_rect.width - 104.0 - link_badge_w).max(24.0),
            16.0,
        );
        if editing_sess {
            scene.push_quad(
                SceneQuad::new(
                    format!("session_edit_box_{}", sess.id),
                    "decoration",
                    card_x + 66.0,
                    card_y + 10.0,
                    (tile_rect.width - 102.0 - link_badge_w).max(24.0),
                    18.0,
                    t.surface,
                )
                .with_border(t.accent, 1.0)
                .with_z_layer(Z_PANEL),
            );
            if let Some(ed) = sess_editor {
                append_inline_edit_selection(
                    scene,
                    ed,
                    format!("session_edit_sel_{}", sess.id),
                    title_rect,
                    11.0 * 0.62,
                    false,
                    theme,
                );
            }
        }
        push_text(
            scene,
            format!("session_title_{}", sess.id),
            title_rect.x,
            title_rect.y,
            title_rect.width,
            title_rect.height,
            sess_title,
            11.0,
            true,
            if editing_sess { t.accent } else { t.text },
            TextAlign::Left,
        );
        if let Some(ed) = sess_editor {
            append_inline_edit_caret(
                scene,
                ed,
                format!("session_edit_caret_{}", sess.id),
                title_rect,
                11.0 * 0.62,
                false,
                theme,
            );
        }

        // Optional amber DISCONNECTED / RECONNECTING pill (`session_reconnect_<id>`)
        let mut reconn_rect: Option<(String, Rect)> = None;
        if let Some(badge_lbl) = link_label {
            let lbx = card_x + tile_rect.width - 34.0 - link_badge_w;
            let r = Rect::new(lbx, card_y + 12.0, link_badge_w - 2.0, 14.0);
            let reconn_id = format!("session_reconnect_{}", sess.id);
            scene.push_quad(
                SceneQuad::new(
                    &reconn_id,
                    "button",
                    r.x,
                    r.y,
                    r.width,
                    r.height,
                    ColorRgba::rgba(0, 0, 0, 90),
                )
                .with_border(t.warn, 1.0)
                .with_z_layer(Z_PANEL),
            );
            push_text(
                scene,
                format!("session_link_text_{}", sess.id),
                r.x,
                r.y + 1.0,
                r.width,
                12.0,
                badge_lbl,
                7.5,
                true,
                t.warn,
                TextAlign::Center,
            );
            reconn_rect = Some((reconn_id, r));
        }

        // Compact left status tag (`working`/`idle`/`attn`/`error`) directly under session title,
        // followed by muted `<host> · <workspace>` subtitle bounded before the `×` close button.
        let status_tag_w = 48.0;
        let status_color = sess.status.pip_color(theme);
        let tag_x = card_x + 54.0;
        let tag_y = card_y + 34.0;
        let tag_h = 14.0;
        let tag_bg_alpha = if is_light_theme(theme) { 22 } else { 30 };
        scene.push_quad(
            SceneQuad::new(
                format!("session_status_badge_{}", sess.id),
                "decoration",
                tag_x,
                tag_y,
                status_tag_w,
                tag_h,
                ColorRgba::rgba(status_color.r, status_color.g, status_color.b, tag_bg_alpha),
            )
            .with_border(
                ColorRgba::rgba(status_color.r, status_color.g, status_color.b, 128),
                1.0,
            )
            .with_z_layer(Z_PANEL),
        );
        push_text(
            scene,
            format!("session_status_tag_{}", sess.id),
            tag_x,
            tag_y + 1.0,
            status_tag_w,
            12.0,
            sess.status.status_tag(),
            8.0,
            true,
            status_color,
            TextAlign::Center,
        );
        let addr_x = tag_x + status_tag_w + 6.0;
        let addr_w = (tile_rect.width - 96.0 - status_tag_w).max(24.0);
        push_text(
            scene,
            format!("session_addr_{}", sess.id),
            addr_x,
            card_y + 34.0,
            addr_w,
            15.0,
            sess.address_label(),
            10.0,
            false,
            t.muted,
            TextAlign::Left,
        );

        // Crisp right 22x22 pixel `×` close button (`PxIcon::Close`)
        let close_id = format!("session_close_{}", sess.id);
        let close_x = card_x + tile_rect.width - 28.0;
        let close_y = card_y + 20.0;
        let close_hovered = opts.hovered_id == Some(close_id.as_str());
        let (close_bg, close_border, close_fg) = if close_hovered {
            (
                ColorRgba::rgba(239, 68, 68, 46),
                ColorRgba::rgb(239, 68, 68),
                ColorRgba::rgb(254, 202, 202),
            )
        } else {
            (t.chrome, t.border, t.muted)
        };
        scene.push_quad(
            SceneQuad::new(
                &close_id,
                "session_close",
                close_x,
                close_y,
                22.0,
                22.0,
                close_bg,
            )
            .with_border(close_border, 1.0)
            .with_z_layer(Z_PANEL),
        );
        push_px_icon(
            scene,
            &format!("{close_id}_x"),
            PxIcon::Close,
            Rect::new(close_x + 6.5, close_y + 6.5, 9.0, 9.0),
            Some(close_fg),
            Z_PANEL,
        );

        if is_group_target {
            // Crisp Apple-style accent ring framing the target tile to preview folder creation.
            scene.push_quad(
                SceneQuad::new(
                    format!("session_group_ring_{}", sess.id),
                    "decoration",
                    card_x - 2.0,
                    card_y - 2.0,
                    tile_rect.width + 4.0,
                    SESSION_TILE_HEIGHT + 4.0,
                    ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 36),
                )
                .with_border(t.accent, 2.0)
                .with_z_layer(Z_PANEL + 2),
            );
            push_px_icon(
                scene,
                &format!("session_group_icon_{}", sess.id),
                PxIcon::Folder,
                Rect::new(card_x + tile_rect.width - 20.0, card_y + 4.0, 10.0, 10.0),
                Some(t.accent),
                Z_PANEL + 3,
            );
        }

        if let Some(fx) = delete_fx {
            scene.push_sprite(fx.sprite);
        }

        // Push base tile hit first, then child buttons so reverse hit-testing resolves
        // `session_close_*`, `session_reconnect_*`, and `session_avatar_*` above `session_tile_*`.
        push_hit(
            hit_rects,
            tile_id,
            "session_tile",
            tile_rect.x,
            tile_rect.y,
            tile_rect.width,
            SESSION_TILE_HEIGHT,
        );
        if is_pixel && theme.show_habitat && opts.buddy_enabled {
            push_hit(
                hit_rects,
                avatar_id,
                "session_avatar",
                tile_rect.x + 8.0,
                tile_rect.y + 12.0,
                38.0,
                38.0,
            );
        }
        if let Some((reconn_id, r)) = reconn_rect {
            push_hit(
                hit_rects,
                reconn_id,
                "button",
                r.x - sh_dx,
                r.y - sh_dy,
                r.width,
                r.height,
            );
        }
        push_hit(
            hit_rects,
            close_id,
            "session_close",
            tile_rect.right() - 28.0,
            tile_rect.y + 20.0,
            22.0,
            22.0,
        );
    }

    fn append_v16_keybar(
        &self,
        keybar_rect: Rect,
        theme: &ResolvedTheme,
        is_pixel: bool,
        opts: LeftRailRenderOptions<'_>,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        // Transparent keybar container with crisp 1px top divider matching `01-fun-ancient-temple.png`.
        scene.push_quad(
            SceneQuad::new(
                "keybar_top_border",
                "decoration",
                keybar_rect.x,
                keybar_rect.y,
                keybar_rect.width,
                1.0,
                t.border,
            )
            .with_z_layer(Z_PANEL),
        );

        let cell_w = ((keybar_rect.width - 12.0 - KEYCAP_GAP * (KEYBAR_COLS as f64 - 1.0))
            / (KEYBAR_COLS as f64))
            .max(12.0);
        let cmd_active = opts.cmd_held || self.cmd_held;
        let pressed_ink = keycap_pressed_ink(theme);

        for spec in KEYBAR_SPECS {
            let kx = keybar_rect.x + 6.0 + (spec.col as f64) * (cell_w + KEYCAP_GAP);
            let base_ky = keybar_rect.y + 7.0 + (spec.row as f64) * (KEYCAP_HEIGHT + KEYCAP_GAP);
            let modal_active = match spec.id {
                KeybarKeyId::CmdK => opts.palette_open || opts.helper_open,
                KeybarKeyId::CmdN => opts.session_picker_open,
                KeybarKeyId::CmdM => opts.monitor_open || opts.wire_open,
                KeybarKeyId::CmdU => opts.auth_open,
                KeybarKeyId::CmdSlash => opts.settings_open,
                KeybarKeyId::CmdNav | KeybarKeyId::CmdB | KeybarKeyId::CmdR => false,
            };
            let is_pressed = self.pressed_key == Some(spec.id) || modal_active;
            let is_hovered = opts.hovered_id == Some(spec.rect_id);
            let ky = if is_pressed { base_ky + 2.0 } else { base_ky };

            let bg = if is_pressed {
                t.accent
            } else if is_pixel {
                t.panel
            } else {
                t.panel_2
            };
            let fg = if is_pressed {
                pressed_ink
            } else if cmd_active || is_hovered {
                t.text
            } else {
                t.muted
            };
            let border = if is_pressed || cmd_active || is_hovered {
                t.accent
            } else {
                t.border
            };

            if !is_pressed {
                // Solid 2px mechanical bottom lip in `t.border` (`box-shadow: 0 2px 0 var(--v16-border)`).
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_lip", spec.rect_id),
                        "decoration",
                        kx,
                        ky + KEYCAP_HEIGHT,
                        cell_w,
                        2.0,
                        t.border,
                    )
                    .with_z_layer(Z_PANEL),
                );
            }

            scene.push_quad(
                SceneQuad::new(spec.rect_id, "keycap", kx, ky, cell_w, KEYCAP_HEIGHT, bg)
                    .with_border(border, 1.5)
                    .with_z_layer(Z_PANEL),
            );

            // Crisp `PxIcon::Cmd` (9x9) + key letter or `PxIcon::ArrowUpDown` (10x10)
            let cmd_x = kx + ((cell_w - 22.0) * 0.5).max(4.0);
            push_px_icon(
                scene,
                &format!("{}_cmd_icon", spec.rect_id),
                PxIcon::Cmd,
                Rect::new(cmd_x, ky + 7.5, 9.0, 9.0),
                Some(fg),
                Z_PANEL,
            );
            if spec.id == KeybarKeyId::CmdNav {
                push_px_icon(
                    scene,
                    &format!("{}_dpad_icon", spec.rect_id),
                    PxIcon::ArrowUpDown,
                    Rect::new(cmd_x + 12.0, ky + 7.0, 10.0, 10.0),
                    Some(fg),
                    Z_PANEL,
                );
            } else {
                let key_char = match spec.id {
                    KeybarKeyId::CmdK => "K",
                    KeybarKeyId::CmdN => "N",
                    KeybarKeyId::CmdM => "M",
                    KeybarKeyId::CmdU => "U",
                    KeybarKeyId::CmdB => "B",
                    KeybarKeyId::CmdR => "R",
                    KeybarKeyId::CmdSlash => "/",
                    KeybarKeyId::CmdNav => "",
                };
                let label_x = cmd_x + 11.0;
                let label_w = (kx + cell_w - label_x).clamp(6.0, 14.0);
                push_text(
                    scene,
                    format!("{}_label", spec.rect_id),
                    label_x,
                    ky + 4.5,
                    label_w,
                    15.0,
                    key_char,
                    10.0,
                    true,
                    fg,
                    TextAlign::Left,
                );
            }

            if spec.has_double_tap {
                let (pip0_color, pip1_color) =
                    double_tap_pip_colors(is_pressed, self.keycap_tap_count(spec.id), theme);
                let pip1_x = kx + cell_w - 3.0 - TWIN_PIP_WIDTH;
                let pip0_x = pip1_x - TWIN_PIP_STEP_X;
                let pip_y = ky + 3.0;
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_pip_0", spec.rect_id),
                        "double_tap_pip",
                        pip0_x,
                        pip_y,
                        TWIN_PIP_WIDTH,
                        TWIN_PIP_HEIGHT,
                        pip0_color,
                    )
                    .with_z_layer(Z_PANEL),
                );
                scene.push_quad(
                    SceneQuad::new(
                        format!("{}_pip_1", spec.rect_id),
                        "double_tap_pip",
                        pip1_x,
                        pip_y,
                        TWIN_PIP_WIDTH,
                        TWIN_PIP_HEIGHT,
                        pip1_color,
                    )
                    .with_z_layer(Z_PANEL),
                );
            }
            push_hit(
                hit_rects,
                spec.rect_id,
                "keycap",
                kx,
                base_ky,
                cell_w,
                KEYCAP_HEIGHT,
            );
        }
    }
}

fn keycap_pressed_ink(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        ColorRgba::rgb(0xff, 0xff, 0xff)
    } else {
        ColorRgba::rgb(0x11, 0x11, 0x11)
    }
}

fn double_tap_pip_colors(
    is_pressed: bool,
    tap_count: u8,
    theme: &ResolvedTheme,
) -> (ColorRgba, ColorRgba) {
    let t = &theme.tokens;
    let (lit, muted) = if is_pressed {
        let ink = keycap_pressed_ink(theme);
        (
            ColorRgba::rgba(ink.r, ink.g, ink.b, 255),
            ColorRgba::rgba(ink.r, ink.g, ink.b, 75),
        )
    } else {
        (
            ColorRgba::rgba(t.accent.r, t.accent.g, t.accent.b, 255),
            ColorRgba::rgba(t.muted.r, t.muted.g, t.muted.b, 140),
        )
    };
    let tick1 = if tap_count >= 1 { lit } else { muted };
    let tick2 = if tap_count >= 2 { lit } else { muted };
    (tick1, tick2)
}

fn clamped_visible_y(draw_y: f64, item_h: f64, list_top: f64, list_bottom: f64) -> Option<f64> {
    const EPS: f64 = 0.01;
    if item_h > (list_bottom - list_top) + EPS {
        return None;
    }
    if draw_y >= list_top - EPS && draw_y + item_h <= list_bottom + EPS {
        Some(draw_y.clamp(list_top, (list_bottom - item_h).max(list_top)))
    } else {
        None
    }
}

fn append_v16_left_scrollbar(
    scene: &mut RenderScene,
    list_rect: Rect,
    content_h: f64,
    effective_scroll: f64,
    theme: &ResolvedTheme,
    is_pixel: bool,
) {
    let t = &theme.tokens;
    let _ = push_pixel_scrollbar(
        scene,
        "left_rail_scrollbar",
        PixelScrollbarParams {
            track_rect: list_rect,
            total: content_h,
            visible: list_rect.height,
            offset: effective_scroll,
            border: t.border,
            thumb: t.accent,
            is_pixel,
            z_layer: Z_PANEL,
        },
    );
}

fn push_session_drop_line(scene: &mut RenderScene, x: f64, y: f64, width: f64, accent: ColorRgba) {
    let z = Z_PANEL + 2;
    scene.push_quad(
        SceneQuad::new(
            "session_drop_line",
            "decoration",
            x + 3.0,
            y,
            (width - 6.0).max(8.0),
            4.0,
            accent,
        )
        .with_z_layer(z),
    );
    scene.push_quad(
        SceneQuad::new(
            "session_drop_pip_l",
            "decoration",
            x,
            y - 0.5,
            5.0,
            5.0,
            accent,
        )
        .with_z_layer(z),
    );
    scene.push_quad(
        SceneQuad::new(
            "session_drop_pip_r",
            "decoration",
            (x + width - 5.0).max(x),
            y - 0.5,
            5.0,
            5.0,
            accent,
        )
        .with_z_layer(z),
    );
}

fn blend_rgb(a: ColorRgba, b: ColorRgba, t: f64) -> ColorRgba {
    let clamped = t.clamp(0.0, 1.0);
    let inv = 1.0 - clamped;
    ColorRgba::rgb(
        (f64::from(a.r) * inv + f64::from(b.r) * clamped).round() as u8,
        (f64::from(a.g) * inv + f64::from(b.g) * clamped).round() as u8,
        (f64::from(a.b) * inv + f64::from(b.b) * clamped).round() as u8,
    )
}

fn push_hit(
    hit_rects: &mut Vec<LayoutRect>,
    id: impl Into<String>,
    kind: &str,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) {
    hit_rects.push(LayoutRect {
        id: id.into(),
        x,
        y,
        width,
        height,
        kind: Some(kind.to_owned()),
        extra: serde_json::Map::new(),
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "Text primitive helper packs explicit SceneText geometry and style fields"
)]
fn push_text(
    scene: &mut RenderScene,
    id: impl Into<String>,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    text: impl Into<String>,
    font_size: f64,
    bold: bool,
    color: ColorRgba,
    align: TextAlign,
) {
    scene.push_text(SceneText {
        id: id.into(),
        x,
        y,
        width,
        height,
        text: text.into(),
        font_size,
        bold,
        color,
        align,
        z_layer: crate::render_target::Z_PANEL,
    });
}

fn ensure_folder_in(folders: &mut Vec<FolderGroup>, folder_key: &str) -> String {
    let trimmed = folder_key.trim();
    let target = if trimmed.is_empty() {
        DEFAULT_FOLDER_NAME
    } else {
        trimmed
    };
    if let Some(existing) = folders.iter().find(|f| f.id == target) {
        return existing.id.clone();
    }
    if let Some(existing) = folders.iter().find(|f| f.name.eq_ignore_ascii_case(target)) {
        return existing.id.clone();
    }
    let owned = target.to_owned();
    folders.push(FolderGroup {
        id: owned.clone(),
        name: owned.clone(),
        collapsed: false,
    });
    owned
}

fn parse_generated_session_seq(id: &str) -> Option<u64> {
    id.strip_prefix("local-")
        .or_else(|| id.strip_prefix("scratch-"))
        .and_then(|suffix| suffix.parse::<u64>().ok())
}

fn max_generated_session_seq<'a>(ids: impl IntoIterator<Item = &'a str>) -> Option<u64> {
    ids.into_iter()
        .filter_map(parse_generated_session_seq)
        .max()
}

fn prop_state_is_active(state: &str, animation: &str) -> bool {
    let s = state.trim().to_ascii_lowercase();
    let a = animation.trim().to_ascii_lowercase();
    if s.is_empty() && a.is_empty() {
        return false;
    }
    !matches!(
        s.as_str(),
        "idle" | "smoldering" | "unlit" | "off" | "resting" | "dormant" | "closed" | "calm"
    )
}

fn resolve_prop_side_for_biome(biome_id: &str, prop_id: &str) -> HabitatPropSide {
    let (cur_l, cur_r) = HabitatState::biome_props(biome_id);
    if prop_id == cur_l.prop_id {
        return HabitatPropSide::Left;
    }
    if prop_id == cur_r.prop_id {
        return HabitatPropSide::Right;
    }
    for desc in owo_packs::builtin_all_biomes() {
        let (l, r) = HabitatState::biome_props(&desc.id);
        if prop_id == l.prop_id {
            return HabitatPropSide::Left;
        }
        if prop_id == r.prop_id {
            return HabitatPropSide::Right;
        }
    }
    if prop_id.to_ascii_lowercase().contains("right") {
        HabitatPropSide::Right
    } else {
        HabitatPropSide::Left
    }
}

#[cfg(test)]
mod habitat_issue_148_tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn hat_none_and_buddy_gear_resolution() {
        let mut hab = HabitatState::default();
        assert_eq!(hab.hat, BuddyHat::Auto);
        assert_eq!(
            hab.effective_hat_with_gear("christmas", true),
            BuddyHat::Santa
        );
        assert_eq!(
            hab.effective_hat_with_gear("deep-ocean", true),
            BuddyHat::Scuba
        );
        assert_eq!(
            hab.effective_hat_with_gear("halloween", true),
            BuddyHat::Witch
        );
        assert_eq!(
            hab.effective_hat_with_gear("ancient-temple", true),
            BuddyHat::None
        );

        // Disabling mux.buddy_gear suppresses BuddyHat::Auto biome hats without breaking explicit hats.
        assert_eq!(
            hab.effective_hat_with_gear("christmas", false),
            BuddyHat::None
        );
        assert_eq!(
            hab.effective_hat_with_gear("deep-ocean", false),
            BuddyHat::None
        );
        assert_eq!(
            hab.effective_hat_with_gear("halloween", false),
            BuddyHat::None
        );

        // Explicit BuddyHat::None is NEVER overridden to biome hats even when mux.buddy_gear is true.
        hab.hat = BuddyHat::None;
        assert_eq!(
            hab.effective_hat_with_gear("christmas", true),
            BuddyHat::None
        );
        assert_eq!(
            hab.effective_hat_with_gear("deep-ocean", true),
            BuddyHat::None
        );
        assert_eq!(
            hab.effective_hat_with_gear("halloween", true),
            BuddyHat::None
        );

        // Explicit custom hat stays equipped regardless of mux.buddy_gear.
        hab.hat = BuddyHat::Crown;
        assert_eq!(
            hab.effective_hat_with_gear("christmas", false),
            BuddyHat::Crown
        );
    }

    #[test]
    fn roaming_false_stops_autonomous_patrol_but_allows_click_to_walk() {
        let mut rail = LeftRailState::with_v16_demo_sessions();
        let mut sessions = rail.sessions().to_vec();
        for s in &mut sessions {
            s.status = SessionStatus::Running;
            s.link_state = SessionLinkState::Connected;
            s.disconnected = false;
        }
        rail.replace_sessions(rail.folders().to_vec(), sessions, Some("mux-dev"));

        let start_x = rail.habitat().x;
        let past_wander = rail.habitat().next_wander_ms.saturating_add(5_000);
        rail.tick_habitat(past_wander, false, false);
        assert!(
            (rail.habitat().x - start_x).abs() < f64::EPSILON
                && (rail.habitat().target_x - start_x).abs() < f64::EPSILON,
            "roaming = false must keep x == target_x past next_wander_ms"
        );

        // Explicit ground click still walks cleanly when roaming = false.
        rail.habitat_click_ground(200.0);
        assert!(rail.habitat().target_x > start_x);
        for step in 1..=35 {
            rail.tick_habitat(past_wander + step * 120, false, false);
        }
        assert!(
            (rail.habitat().x - rail.habitat().target_x).abs() <= 0.5,
            "explicit click-to-walk must still arrive when roaming = false"
        );
    }

    #[test]
    fn all_ten_biomes_expose_twenty_distinct_prop_quips_and_fsm_projection() {
        const BIOMES: [&str; 10] = [
            "ancient-temple",
            "space",
            "christmas",
            "cozy-studio",
            "deep-ocean",
            "sakura-shrine",
            "cyber-arcade",
            "enchanted-forest",
            "fourth-of-july",
            "halloween",
        ];
        let mut quips = HashSet::new();
        let mut ids = HashSet::new();
        for biome in BIOMES {
            let (left, right) = HabitatState::biome_props(biome);
            for meta in [left, right] {
                assert!(!meta.prop_id.is_empty());
                assert!(!meta.label.is_empty());
                assert!(!meta.quip.is_empty());
                assert!(quips.insert(meta.quip), "duplicate prop quip for {biome}");
                assert!(ids.insert(meta.prop_id), "duplicate prop_id for {biome}");
            }
        }
        assert_eq!(quips.len(), 20);
        assert_eq!(ids.len(), 20);

        let mut rail = LeftRailState::with_v16_demo_sessions();
        rail.habitat_mut().is_alert = false;
        rail.set_habitat_biome("ancient-temple");
        rail.apply_ambient_prop_states(&[serde_json::json!({
            "prop_id": "temple-brazier",
            "state": "flaring",
            "animation": "flare",
            "quip": "torchlight roars!",
            "transitions": 1
        })]);
        assert!(rail.habitat().left_prop.active);
        assert!(!rail.habitat().right_prop.active);
        assert_eq!(
            rail.habitat().left_prop.quip.as_deref(),
            Some("torchlight roars!")
        );

        rail.apply_ambient_prop_states(&[serde_json::json!({
            "prop_id": "temple-brazier",
            "state": "smoldering",
            "animation": "smolder",
            "quip": "warm sandstone embers...",
            "transitions": 2
        })]);
        assert!(!rail.habitat().left_prop.active);
    }
}

#[cfg(test)]
mod habitat_bubble_marquee_tests {
    use super::*;
    use crate::palette::PaletteRegistry;
    use crate::ChromeStyle;

    #[test]
    fn short_text_fits_untouched_and_stays_centered() -> Result<(), &'static str> {
        let short = "Ready to ship!";
        for t in [0_u64, 1_300, 1_400, 3_500, 10_000] {
            assert_eq!(marquee_visible_text(short, 20, t, false), short);
            assert_eq!(marquee_visible_text(short, 20, t, true), short);
        }
        assert_eq!(marquee_visible_text("exact!", 6, 2_000, false), "exact!");

        let mut rail = LeftRailState::with_v16_demo_sessions();
        let mut sessions = rail.sessions().to_vec();
        for s in &mut sessions {
            s.status = SessionStatus::Running;
            s.link_state = SessionLinkState::Connected;
            s.disconnected = false;
        }
        rail.replace_sessions(rail.folders().to_vec(), sessions, Some("mux-dev"));
        rail.habitat_mut().bubble.text = Some(short.to_owned());
        assert!(!rail.habitat().is_moving());

        let mut reg = PaletteRegistry::new();
        let _ = crate::pack_loader::load_biome_pack_dir(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../spec/packs/biomes/ancient-temple"),
            &mut reg,
        );
        let theme = reg.resolve("ancient-temple");
        assert_eq!(theme.chrome_style, ChromeStyle::Pixel);
        let mut scene = RenderScene::new(
            288,
            760,
            1.0,
            theme.tokens.bg,
            "ancient-temple",
            ChromeStyle::Pixel,
        );
        let mut hits = Vec::new();
        rail.append_v16_left_rail_scene(
            Rect::new(0.0, 0.0, 288.0, 760.0),
            &theme,
            LeftRailRenderOptions::new(true).with_clock(2_000, false),
            &mut scene,
            &mut hits,
        );
        let item = scene
            .texts
            .iter()
            .find(|t| t.id == "habitat_bubble_text")
            .ok_or("missing habitat_bubble_text in v16 scene")?;
        assert_eq!(item.text, short);
        assert_eq!(item.align, TextAlign::Center);
        Ok(())
    }

    #[test]
    fn long_text_start_dwell_scroll_end_dwell_and_wrap() {
        let text = "0123456789";
        let max_chars = 6;
        // overflow = 4, scroll_ms = 4 * 165 = 660, cycle_ms = 1400 + 660 + 1200 = 3260
        assert_eq!(marquee_visible_text(text, max_chars, 0, false), "012345");
        assert_eq!(
            marquee_visible_text(text, max_chars, 1_300, false),
            "012345"
        );
        assert_eq!(
            marquee_visible_text(text, max_chars, 1_399, false),
            "012345"
        );

        assert_eq!(
            marquee_visible_text(text, max_chars, 1_400, false),
            "123456"
        );
        assert_eq!(
            marquee_visible_text(text, max_chars, 1_400 + 165, false),
            "234567"
        );
        assert_eq!(
            marquee_visible_text(text, max_chars, 1_400 + 2 * 165, false),
            "345678"
        );
        assert_eq!(
            marquee_visible_text(text, max_chars, 1_400 + 3 * 165, false),
            "456789"
        );

        // End dwell holds the tail visible.
        assert_eq!(
            marquee_visible_text(text, max_chars, 2_060, false),
            "456789"
        );
        assert_eq!(
            marquee_visible_text(text, max_chars, 2_600, false),
            "456789"
        );
        assert_eq!(
            marquee_visible_text(text, max_chars, 3_259, false),
            "456789"
        );

        // Clean wrap back to start dwell on next cycle.
        assert_eq!(
            marquee_visible_text(text, max_chars, 3_260, false),
            "012345"
        );
        assert_eq!(
            marquee_visible_text(text, max_chars, 3_260 + 1_300, false),
            "012345"
        );
        assert_eq!(
            marquee_visible_text(text, max_chars, 3_260 + 1_400, false),
            "123456"
        );
    }

    #[test]
    fn unicode_and_emoji_are_char_boundary_safe() {
        let text = "🦀✨日本語テスト🚀🌟!";
        assert_eq!(marquee_visible_text(text, 0, 500, false), "");
        assert_eq!(marquee_visible_text(text, 0, 500, true), "");
        assert_eq!(marquee_visible_text(text, 1, 0, false), "🦀");
        assert_eq!(marquee_visible_text(text, 1, 1_400, false), "✨");
        assert_eq!(marquee_visible_text(text, 1, 5_000, true), "🦀");

        for step in 0..40_u64 {
            let win = marquee_visible_text(text, 5, step * 165, false);
            assert_eq!(win.chars().count(), 5);
        }
        assert_eq!(marquee_visible_text(text, 5, 0, false), "🦀✨日本語");
        assert_eq!(marquee_visible_text(text, 5, 1_400, false), "✨日本語テ");
        assert_eq!(
            marquee_visible_text(text, 5, 1_400 + 4 * 165, false),
            "テスト🚀🌟"
        );
        assert_eq!(
            marquee_visible_text(text, 5, 1_400 + 6 * 165, false),
            "スト🚀🌟!"
        );
        assert_eq!(marquee_visible_text(text, 5, 2_000, true), "🦀✨日本…");
    }

    #[test]
    fn reduce_motion_freezes_on_static_prefix_ellipsis() {
        let text = "Deploying production release v2.4.0 across cluster";
        let expected = "Deploying produ…";
        assert_eq!(expected.chars().count(), 16);
        for t in [0_u64, 500, 1_400, 1_565, 3_000, 99_999] {
            assert_eq!(marquee_visible_text(text, 16, t, true), expected);
        }
    }

    #[test]
    fn habitat_bubbles_scroll_left_aligned_and_signal_is_moving() -> Result<(), &'static str> {
        let long_thought = "Deploying production microservices across all three regions now!";
        let mut rail = LeftRailState::with_v16_demo_sessions();
        let mut sessions = rail.sessions().to_vec();
        for s in &mut sessions {
            s.status = SessionStatus::Running;
            s.link_state = SessionLinkState::Connected;
            s.disconnected = false;
        }
        rail.replace_sessions(rail.folders().to_vec(), sessions, Some("mux-dev"));
        rail.habitat_mut().bubble.text = Some(long_thought.to_owned());

        assert_eq!(
            HABITAT_BUBBLE_MAX_FIT_CHARS,
            ((HABITAT_BUBBLE_MAX_W - 8.0) / HABITAT_BUBBLE_CHAR_ADVANCE_PX).floor() as usize
        );
        assert!(
            rail.habitat().is_moving(),
            "overflowing habitat bubble should keep animation loop active"
        );

        let mut reg = PaletteRegistry::new();
        let _ = crate::pack_loader::load_biome_pack_dir(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../spec/packs/biomes/ancient-temple"),
            &mut reg,
        );
        let theme = reg.resolve("ancient-temple");
        assert_eq!(theme.chrome_style, ChromeStyle::Pixel);

        let render_v16 = |now_ms: u64, reduce_motion: bool| -> Result<SceneText, &'static str> {
            let mut scene = RenderScene::new(
                288,
                760,
                1.0,
                theme.tokens.bg,
                "ancient-temple",
                ChromeStyle::Pixel,
            );
            let mut hits = Vec::new();
            rail.append_v16_left_rail_scene(
                Rect::new(0.0, 0.0, 288.0, 760.0),
                &theme,
                LeftRailRenderOptions::new(true).with_clock(now_ms, reduce_motion),
                &mut scene,
                &mut hits,
            );
            scene
                .texts
                .into_iter()
                .find(|t| t.id == "habitat_bubble_text")
                .ok_or("missing habitat_bubble_text in v16 scene")
        };

        let at_start = render_v16(0, false)?;
        let at_mid = render_v16(1_400 + 165 * 6, false)?;
        let at_reduced_0 = render_v16(0, true)?;
        let at_reduced_later = render_v16(5_000, true)?;

        assert_eq!(at_start.align, TextAlign::Left);
        assert_eq!(at_mid.align, TextAlign::Left);
        assert!(at_start.text.starts_with("Deploying"));
        assert_ne!(at_start.text, at_mid.text);
        assert_eq!(at_reduced_0.align, TextAlign::Left);
        assert!(at_reduced_0.text.ends_with('…'));
        assert_eq!(at_reduced_0.text, at_reduced_later.text);
        Ok(())
    }
}

#[cfg(test)]
mod v16_session_card_layout_tests {
    use super::*;
    use crate::palette::PaletteRegistry;
    use crate::ChromeStyle;

    #[test]
    fn v16_session_card_places_status_badge_left_of_addr_without_close_overlap(
    ) -> Result<(), &'static str> {
        let mut rail = LeftRailState::with_v16_demo_sessions();
        let mut sessions = rail.sessions().to_vec();
        // Exercise both an ungrouped session card and a foldered session card.
        if let Some(first) = sessions.first_mut() {
            first.folder.clear();
        }
        rail.replace_sessions(rail.folders().to_vec(), sessions, Some("mux-dev"));

        let mut reg = PaletteRegistry::new();
        let _ = crate::pack_loader::load_biome_pack_dir(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../spec/packs/biomes/ancient-temple"),
            &mut reg,
        );
        let cases = [
            (ChromeStyle::Pixel, true, "ancient-temple"),
            (ChromeStyle::Minimal, false, "slate-dark"),
        ];

        for (style, buddy_enabled, biome) in cases {
            let theme = reg.resolve(biome);
            assert_eq!(theme.chrome_style, style);
            let mut scene = RenderScene::new(288, 760, 1.0, theme.tokens.bg, biome, style);
            let mut hits = Vec::new();
            rail.append_v16_left_rail_scene(
                Rect::new(0.0, 0.0, 288.0, 760.0),
                &theme,
                LeftRailRenderOptions::new(buddy_enabled),
                &mut scene,
                &mut hits,
            );

            for card_key in ["mux-dev", "mini-shell"] {
                let tile = scene
                    .quads
                    .iter()
                    .find(|q| q.id == format!("session_tile_{card_key}"))
                    .ok_or("missing session tile quad")?;
                let badge = scene
                    .quads
                    .iter()
                    .find(|q| q.id == format!("session_status_badge_{card_key}"))
                    .ok_or("missing session status badge quad")?;
                let tag = scene
                    .texts
                    .iter()
                    .find(|t| t.id == format!("session_status_tag_{card_key}"))
                    .ok_or("missing session status tag text")?;
                let addr = scene
                    .texts
                    .iter()
                    .find(|t| t.id == format!("session_addr_{card_key}"))
                    .ok_or("missing session address text")?;
                let close_btn = scene
                    .quads
                    .iter()
                    .find(|q| q.id == format!("session_close_{card_key}"))
                    .ok_or("missing session close button quad")?;

                assert!(
                    (badge.x - (tile.x + 54.0)).abs() < f64::EPSILON,
                    "status badge must sit directly under title column at card_x + 54.0"
                );
                assert!(
                    (tag.x - (tile.x + 54.0)).abs() < f64::EPSILON,
                    "status tag text must align with status badge at card_x + 54.0"
                );
                assert!(
                    (badge.y - (tile.y + 34.0)).abs() < f64::EPSILON
                        && (addr.y - (tile.y + 34.0)).abs() < f64::EPSILON,
                    "status badge and address subtitle must share row y = card_y + 34.0"
                );
                assert!(
                    badge.x < addr.x,
                    "status badge must sit left of address subtitle"
                );
                assert!(
                    addr.x >= badge.x + badge.width + 4.0,
                    "address subtitle must sit at least 4px right of status badge"
                );
                assert!(
                    addr.x + addr.width <= close_btn.x - 4.0,
                    "address subtitle right edge must not overlap close button"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn ticket_242_replace_sessions_dedups_and_bumps_next_session_seq_past_detached() {
        let mut rail = LeftRailState::live_local("work", "mbp", "work");
        let make_item = |id: &str, name: &str| SessionItem {
            id: id.to_owned(),
            name: name.to_owned(),
            folder: String::new(),
            host: "mbp".to_owned(),
            workspace: "work".to_owned(),
            agent_type: "shell".into(),
            kind: SessionKind::Shell,
            status: SessionStatus::Running,
            link_state: SessionLinkState::Connected,
            disconnected: false,
            ctx_pct: None,
            buddy_id: "owo_bot".into(),
            hat: BuddyHat::None,
            accessory: BuddyAccessory::None,
            dynamic_title: None,
            title_pinned: false,
        };

        rail.replace_sessions(
            Vec::new(),
            vec![
                make_item("local-1", "first-1"),
                make_item("local-3", "first-3"),
                make_item("local-3", "duplicate-3"),
            ],
            Some("local-3"),
        );

        let ids: Vec<&str> = rail.sessions().iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["local-1", "local-3"]);
        assert_eq!(rail.sessions()[1].name, "first-3");
        assert!(
            rail.next_session_seq >= 4,
            "next_session_seq must advance past local-3; got {}",
            rail.next_session_seq
        );

        rail.bump_next_session_seq_past(["local-4", "scratch-2", "non-numeric"]);
        assert!(
            rail.next_session_seq >= 5,
            "next_session_seq must advance past detached local-4; got {}",
            rail.next_session_seq
        );

        let id5 = rail.create_live_shell_session(None, "alpha", "mbp", "alpha");
        let id6 = rail.create_live_shell_session(None, "beta", "mbp", "beta");
        let id7 = rail.create_quick_session(None);
        assert_eq!(id5, "local-5");
        assert_eq!(id6, "local-6");
        assert_eq!(id7, "scratch-7");

        // Even if a conflicting ID is already present in self.sessions, creators must skip it.
        rail.sessions.push(make_item("local-8", "preexisting-8"));
        let id9 = rail.create_live_shell_session(None, "gamma", "mbp", "gamma");
        assert_eq!(id9, "local-9");

        rail.sessions
            .push(make_item("scratch-10", "preexisting-10"));
        let id11 = rail.create_quick_session(None);
        assert_eq!(id11, "scratch-11");

        let unique: std::collections::HashSet<&str> =
            rail.sessions().iter().map(|s| s.id.as_str()).collect();
        assert_eq!(unique.len(), rail.sessions().len());
    }

    #[test]
    fn ticket_455_replace_sessions_preserves_print_tiles_and_focus() -> Result<(), &'static str> {
        let mut rail = LeftRailState::live_local("work", "mbp", "work");
        rail.upsert_surface_tile(crate::surface_registry::print_tile_from_rail_args(
            "print:x1c-lab",
            "X1C Lab",
            "printing",
        ));
        assert!(rail.select_session("print:x1c-lab"));
        assert_eq!(rail.active_session_id(), "print:x1c-lab");

        let pty_item = SessionItem {
            id: "local-1".to_owned(),
            name: "work".to_owned(),
            folder: String::new(),
            host: "mbp".to_owned(),
            workspace: "work".to_owned(),
            agent_type: "shell".into(),
            kind: SessionKind::Shell,
            status: SessionStatus::Running,
            link_state: SessionLinkState::Connected,
            disconnected: false,
            ctx_pct: None,
            buddy_id: "owo_bot".into(),
            hat: BuddyHat::None,
            accessory: BuddyAccessory::None,
            dynamic_title: None,
            title_pinned: false,
        };

        // Live ptyd refresh passes only PTY sessions; Print tile and its focus must survive.
        rail.replace_sessions(Vec::new(), vec![pty_item], None);

        let ids: Vec<&str> = rail.sessions().iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["local-1", "print:x1c-lab"]);
        let print_tile = rail
            .sessions()
            .iter()
            .find(|s| s.id == "print:x1c-lab")
            .ok_or("print tile preserved")?;
        assert_eq!(print_tile.kind, SessionKind::Print);
        assert!(print_tile.folder.is_empty());
        assert_eq!(rail.active_session_id(), "print:x1c-lab");

        // Explicit registered-surface removal still removes the print tile cleanly.
        rail.remove_surface_tiles_matching(|s| s.kind == SessionKind::Print);
        assert!(!rail.sessions().iter().any(|s| s.id == "print:x1c-lab"));
        assert_eq!(rail.active_session_id(), "local-1");

        // Non-optional-folders mode must keep ungrouped print tiles ungrouped (not forced into General).
        let mut demo_rail = LeftRailState::with_v16_demo_sessions();
        demo_rail.upsert_surface_tile(crate::surface_registry::print_tile_from_rail_args(
            "print:demo-x1c",
            "Demo X1C",
            "idle",
        ));
        assert!(demo_rail.select_session("print:demo-x1c"));
        demo_rail.replace_sessions(Vec::new(), Vec::new(), None);
        let demo_print = demo_rail
            .sessions()
            .iter()
            .find(|s| s.id == "print:demo-x1c")
            .ok_or("demo print tile preserved")?;
        assert!(
            demo_print.folder.is_empty(),
            "ungrouped print tile must remain ungrouped even when optional_folders=false"
        );
        assert_eq!(demo_rail.active_session_id(), "print:demo-x1c");
        Ok(())
    }

    #[test]
    fn ticket_450_dynamic_title_displays_when_unpinned_and_never_clobbers_pinned_rename(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut rail = LeftRailState::live_local("shell", "mbp", "~");
        let sid = rail.active_session_id().to_owned();
        assert_eq!(rail.effective_title_for_id(&sid), Some("shell"));
        assert!(!rail.is_session_title_pinned(&sid));

        // Passive OSC dynamic title updates effective displayed title without mutating base name.
        assert!(rail.set_session_dynamic_title(&sid, Some("Refactor auth")));
        assert_eq!(rail.effective_title_for_id(&sid), Some("Refactor auth"));
        assert_eq!(rail.sessions()[0].name, "shell");

        // Rendered tile text displays the dynamic title.
        let theme = crate::palette::PaletteRegistry::new().resolve("slate-dark");
        let opts = LeftRailRenderOptions::new(false);
        let mut scene = RenderScene::new(
            1_440,
            900,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hits = Vec::new();
        rail.append_v16_left_rail_scene(
            Rect::new(0.0, 0.0, 288.0, 900.0),
            &theme,
            opts,
            &mut scene,
            &mut hits,
        );
        assert!(
            scene
                .texts
                .iter()
                .any(|t| t.id == format!("session_title_{sid}") && t.text == "Refactor auth"),
            "rendered left rail must display dynamic title when unpinned"
        );

        // Inline rename prefills the currently displayed dynamic title, and committing pins it.
        assert!(rail.start_rename_session(&sid));
        assert_eq!(
            rail.inline_edit().map(|e| e.editor.text()),
            Some("Refactor auth")
        );
        rail.set_edit_draft("Pinned Production");
        let outcome = rail.commit_inline_edit();
        assert!(matches!(
            outcome,
            Some(RenameOutcome::Session { ref id, ref to, .. })
                if id == &sid && to == "Pinned Production"
        ));
        assert!(rail.is_session_title_pinned(&sid));
        assert_eq!(rail.effective_title_for_id(&sid), Some("Pinned Production"));

        // Subsequent passive OSC dynamic title updates NEVER clobber the pinned name.
        let rev_before = rail.title_revision();
        assert!(!rail.set_session_dynamic_title(&sid, Some("Noisy OSC Title")));
        assert_eq!(rail.title_revision(), rev_before);
        assert_eq!(rail.effective_title_for_id(&sid), Some("Pinned Production"));
        assert_eq!(rail.session_dynamic_title(&sid), Some("Noisy OSC Title"));

        // rekey_session_id migrates both SessionItem.title_pinned and SessionItem.dynamic_title.
        assert!(rail.rekey_session_id(&sid, "pty-rekeyed-450"));
        assert!(rail.is_session_title_pinned("pty-rekeyed-450"));
        assert!(!rail.is_session_title_pinned(&sid));
        assert_eq!(
            rail.session_dynamic_title("pty-rekeyed-450"),
            Some("Noisy OSC Title")
        );
        assert_eq!(rail.session_dynamic_title(&sid), None);
        assert_eq!(
            rail.effective_title_for_id("pty-rekeyed-450"),
            Some("Pinned Production")
        );
        Ok(())
    }
}
