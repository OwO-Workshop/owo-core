//! Pure headless-testable state, layout, pixel-head menu-bar glyph renderer, and
//! `owod.sock` Control-plane client backing `OwO Buddy.app` Studio UI.
//!
//! Every read and mutation routes strictly through `owod.sock` (`service.call("buddy", ...)`,
//! `state.get`, `config.get`, `config.set`) with zero GUI-only backdoors (Tier 5 parity).

use std::collections::BTreeMap;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use owo_ctl::{
    ClientIdentity, CtlClient, HelloParams, PeerAuthPolicy, PeerRole, ServiceCallParams,
    FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
    PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::brain::{resolve_available_biomes, BrainKind, BUDDY_SERVICE_ID};
use crate::care::{CareAction, TamagotchiStats, HEARTS_MAX, PIXEL_HEART_GRID};
use crate::error::BuddyError;
use crate::service::{
    AmbientBuddyState, PublishedBiomePalette, FALLBACK_BUDDY_ID, STATE_KEY_AMBIENT,
};

/// Canonical macOS `.app` bundle name for the optional Option A Buddy companion app.
pub const BUDDY_APP_BUNDLE_NAME: &str = "OwO Buddy.app";

/// Canonical `NSWindowLevel` for unpinned Studio windows (`NSNormalWindowLevel`).
pub const WINDOW_LEVEL_NORMAL: i64 = 0;

/// Canonical `NSWindowLevel` for pinned floating Studio windows (`NSFloatingWindowLevel`).
pub const WINDOW_LEVEL_FLOATING: i64 = 3;

/// Default connect/RPC timeout for interactive Studio UI Control mutations against `owod.sock`.
const STUDIO_RPC_TIMEOUT: Duration = Duration::from_secs(3);

/// Short bounded timeout for background polling so unreachable/wedged sockets never stall shutdown.
pub const STUDIO_POLL_TIMEOUT: Duration = Duration::from_millis(500);

/// Minimal 3-tab navigation matching `OwO Speak` and `OwO Macros` Variant C Studio Window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuddyStudioTab {
    Buddy,
    Gear,
    Settings,
}

impl BuddyStudioTab {
    pub const ALL: [Self; 3] = [Self::Buddy, Self::Gear, Self::Settings];

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Buddy => "Buddy",
            Self::Gear => "Hat & Gear",
            Self::Settings => "Settings",
        }
    }

    #[must_use]
    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::Buddy),
            1 => Some(Self::Gear),
            2 => Some(Self::Settings),
            _ => None,
        }
    }
}

/// Logical point rectangle (top-left origin, flipped coordinate space matching AppKit Studio views).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StudioRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl StudioRect {
    #[must_use]
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Exact Variant C Pinnable Studio Window layout matching `OwO Speak` and `OwO Macros` (`660x462`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BuddyStudioLayout {
    pub width: f64,
    pub height: f64,
    pub left_rail_width: f64,
    pub top_header_height: f64,
}

impl Default for BuddyStudioLayout {
    fn default() -> Self {
        Self {
            width: 660.0,
            height: 462.0,
            left_rail_width: 172.0,
            top_header_height: 42.0,
        }
    }
}

impl BuddyStudioLayout {
    #[must_use]
    pub fn left_rail(&self) -> StudioRect {
        StudioRect::new(0.0, 0.0, self.left_rail_width, self.height)
    }

    #[must_use]
    pub fn top_header(&self) -> StudioRect {
        StudioRect::new(
            self.left_rail_width,
            0.0,
            self.width - self.left_rail_width,
            self.top_header_height,
        )
    }

    #[must_use]
    pub fn content_pane(&self) -> StudioRect {
        StudioRect::new(
            self.left_rail_width,
            self.top_header_height,
            self.width - self.left_rail_width,
            self.height - self.top_header_height,
        )
    }

    #[must_use]
    pub fn brand_header(&self) -> StudioRect {
        StudioRect::new(14.0, 14.0, self.left_rail_width - 28.0, 38.0)
    }

    #[must_use]
    pub fn nav_items(&self) -> [StudioRect; 3] {
        [
            StudioRect::new(10.0, 68.0, self.left_rail_width - 20.0, 30.0),
            StudioRect::new(10.0, 102.0, self.left_rail_width - 20.0, 30.0),
            StudioRect::new(10.0, 136.0, self.left_rail_width - 20.0, 30.0),
        ]
    }

    #[must_use]
    pub fn dock_pet_button(&self) -> StudioRect {
        StudioRect::new(12.0, self.height - 112.0, self.left_rail_width - 24.0, 30.0)
    }

    #[must_use]
    pub fn dock_reload_button(&self) -> StudioRect {
        StudioRect::new(12.0, self.height - 76.0, self.left_rail_width - 24.0, 30.0)
    }

    #[must_use]
    pub fn dock_quit_button(&self) -> StudioRect {
        StudioRect::new(12.0, self.height - 40.0, self.left_rail_width - 24.0, 30.0)
    }

    #[must_use]
    pub fn pin_button(&self) -> StudioRect {
        StudioRect::new(self.width - 92.0, 8.0, 54.0, 26.0)
    }

    #[must_use]
    pub fn close_button(&self) -> StudioRect {
        StudioRect::new(self.width - 32.0, 8.0, 24.0, 26.0)
    }
}

/// Connection lifecycle state between `OwO Buddy.app` and `owod`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StudioConnectionState {
    Connecting,
    Connected,
    Disconnected,
}

/// Pure presentation snapshot for the macOS top-bar `NSStatusItem`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuddyStatusBarPresentation {
    pub active_buddy_label: String,
    pub pose: String,
    pub is_pinned: bool,
    pub connection_state: StudioConnectionState,
}

impl BuddyStatusBarPresentation {
    #[must_use]
    pub const fn window_level(is_pinned: bool) -> i64 {
        if is_pinned {
            WINDOW_LEVEL_FLOATING
        } else {
            WINDOW_LEVEL_NORMAL
        }
    }

    #[must_use]
    pub fn tooltip(&self) -> String {
        match self.connection_state {
            StudioConnectionState::Connected => {
                format!("OwO Buddy — {} ({})", self.active_buddy_label, self.pose)
            }
            StudioConnectionState::Connecting => "OwO Buddy — Connecting to owod…".to_owned(),
            StudioConnectionState::Disconnected => {
                "OwO Buddy — Disconnected from owod".to_owned()
            }
        }
    }

    #[must_use]
    pub const fn rescue_menu_titles(&self) -> [&'static str; 4] {
        [
            "Open OwO Buddy",
            if self.is_pinned {
                "Unpin Window"
            } else {
                "Pin Window"
            },
            "Pet Buddy",
            "Quit OwO Buddy",
        ]
    }
}

/// Renders the official OwO Workshop 16×16 pixel-head silhouette as a monochrome template RGBA8
/// bitmap (`scale >= 1`, e.g., `scale = 2` -> `32×32` px for 2× Retina `16×16` pt `NSStatusItem`).
///
/// Solid pixels are premultiplied black `(0, 0, 0, 255)`; cutout eyes, calm mouth, and exterior
/// stay transparent `(0, 0, 0, 0)` so AppKit `image.isTemplate = true` automatically tints the
/// glyph cleanly on both Light and Dark macOS menu bars.
#[must_use]
pub fn render_pixel_head_template_rgba(scale: usize) -> (usize, usize, Vec<u8>) {
    let s = scale.max(1);
    let width = 16 * s;
    let height = 16 * s;
    let mut buf = vec![0_u8; width * height * 4];

    let fill_grid = |buf: &mut [u8], gx: usize, gy: usize, gw: usize, gh: usize, alpha: u8| {
        for row in (gy * s)..((gy + gh) * s) {
            for col in (gx * s)..((gx + gw) * s) {
                let idx = (row * width + col) * 4;
                buf[idx] = 0;
                buf[idx + 1] = 0;
                buf[idx + 2] = 0;
                buf[idx + 3] = alpha;
            }
        }
    };

    // Official OwO Workshop 16×16 pixel-head geometry (matching SpeakAppIcon & MacrosAppIcon).
    fill_grid(&mut buf, 3, 3, 2, 2, 255); // left ear
    fill_grid(&mut buf, 11, 3, 2, 2, 255); // right ear
    fill_grid(&mut buf, 3, 5, 10, 8, 255); // head silhouette
    fill_grid(&mut buf, 5, 7, 2, 2, 0); // cutout left eye
    fill_grid(&mut buf, 9, 7, 2, 2, 0); // cutout right eye
    fill_grid(&mut buf, 7, 10, 2, 1, 0); // cutout calm mouth

    (width, height, buf)
}

/// Renders a crisp biome-styled `9x8` Minecraft pixel heart as an RGBA8 bitmap at integer `scale`
/// (`scale >= 1`, e.g., `scale = 3` -> `27x24` px) for `OwO Buddy.app`.
#[must_use]
pub fn render_studio_heart_rgba(biome_id: &str, filled: bool, scale: usize) -> (usize, usize, Vec<u8>) {
    let pal = BuddyStudioPalette::for_biome(biome_id);
    render_studio_heart_rgba_for_palette(&pal, filled, scale)
}

/// Renders a crisp biome-styled `9x8` Minecraft pixel heart from an already-resolved
/// [`BuddyStudioPalette`] (supporting custom user packs published over `owod.sock`).
#[must_use]
pub fn render_studio_heart_rgba_for_palette(
    pal: &BuddyStudioPalette,
    filled: bool,
    scale: usize,
) -> (usize, usize, Vec<u8>) {
    let s = scale.max(1);
    let width = 9 * s;
    let height = 8 * s;
    let mut buf = vec![0_u8; width * height * 4];
    let shade = (
        (u16::from(pal.accent.0) * 7 / 10) as u8,
        (u16::from(pal.accent.1) * 7 / 10) as u8,
        (u16::from(pal.accent.2) * 7 / 10) as u8,
    );
    let empty_rim = blend_rgb(pal.button_bg, pal.border, 45);
    for (gy, row) in PIXEL_HEART_GRID.iter().enumerate() {
        for (gx, ch) in row.iter().enumerate() {
            let rgba = match ch {
                b'.' => continue,
                b'O' => {
                    let c = if filled { pal.root_bg } else { pal.border };
                    (c.0, c.1, c.2, 255)
                }
                b'H' => {
                    let c = if filled { pal.text } else { empty_rim };
                    (c.0, c.1, c.2, 255)
                }
                b'F' => {
                    let c = if filled { pal.accent } else { pal.button_bg };
                    (c.0, c.1, c.2, 255)
                }
                b'S' => {
                    let c = if filled { shade } else { pal.button_bg };
                    (c.0, c.1, c.2, 255)
                }
                b'A' => {
                    let c = if filled { pal.ok } else { pal.button_bg };
                    (c.0, c.1, c.2, 255)
                }
                _ => continue,
            };
            for dy in 0..s {
                for dx in 0..s {
                    let idx = ((gy * s + dy) * width + (gx * s + dx)) * 4;
                    buf[idx] = rgba.0;
                    buf[idx + 1] = rgba.1;
                    buf[idx + 2] = rgba.2;
                    buf[idx + 3] = rgba.3;
                }
            }
        }
    }
    (width, height, buf)
}

/// Loaded buddy summary projected from `buddy.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuddyListItem {
    pub id: String,
    pub label: String,
    pub trait_label: String,
    pub bio: String,
    pub active: bool,
    pub stats: TamagotchiStats,
    pub equipped_gear: BTreeMap<String, String>,
}

/// Loaded gear pack summary projected from `buddy.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GearPackItem {
    pub id: String,
    pub label: String,
    pub slot: String,
    pub socket: String,
}

/// Default biome slug used before live `owod` config is fetched.
pub const DEFAULT_STUDIO_BIOME: &str = "slate-dark";

/// Compact fleet health badge. Prefers `auth:fleet.health` when authd published it;
/// otherwise falls back to `owod` `service.health` + `state.get`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FleetHealthSummary {
    pub owod_ok: bool,
    pub online_daemons: usize,
    pub total_daemons: usize,
    pub version_mismatch_count: usize,
    pub permissions_needing_action: usize,
}

impl FleetHealthSummary {
    /// Human-readable one-line summary for Buddy Studio Settings & status tooltips.
    #[must_use]
    pub fn badge_text(&self) -> String {
        if !self.owod_ok {
            return "Fleet: owod offline".to_owned();
        }
        let mut parts = vec![format!(
            "owod OK ({}/{})",
            self.online_daemons, self.total_daemons
        )];
        if self.version_mismatch_count > 0 {
            parts.push(format!("{} version skew", self.version_mismatch_count));
        }
        if self.permissions_needing_action > 0 {
            parts.push(format!("{} perm action", self.permissions_needing_action));
        }
        if self.version_mismatch_count == 0 && self.permissions_needing_action == 0 {
            parts.push("all healthy".to_owned());
        }
        format!("Fleet: {}", parts.join(" · "))
    }

    #[must_use]
    pub const fn needs_attention(&self) -> bool {
        !self.owod_ok || self.version_mismatch_count > 0 || self.permissions_needing_action > 0
    }
}

/// Live biome-derived RGB palette for `OwO Buddy.app` Studio chrome and buttons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuddyStudioPalette {
    pub biome_label: String,
    pub root_bg: (u8, u8, u8),
    pub rail_bg: (u8, u8, u8),
    pub button_bg: (u8, u8, u8),
    pub active_bg: (u8, u8, u8),
    pub border: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub muted: (u8, u8, u8),
    pub err: (u8, u8, u8),
    pub warn: (u8, u8, u8),
    pub ok: (u8, u8, u8),
}

impl BuddyStudioPalette {
    /// Returns `true` when the palette has a light surface background (e.g. `paper-light`),
    /// signaling native AppKit controls to adopt Aqua appearance for dark button legibility.
    #[must_use]
    pub const fn is_light(&self) -> bool {
        let (r, g, b) = self.root_bg;
        (r as u32) * 299 + (g as u32) * 587 + (b as u32) * 114 >= 128_000
    }

    /// Builds a Studio palette directly from a published [`PublishedBiomePalette`] received over
    /// `owod.sock` (`buddy.status` / `buddy.ambient`), preserving full custom-pack fidelity.
    #[must_use]
    pub fn from_published(p: &PublishedBiomePalette) -> Self {
        let to_tuple = |a: [u8; 3]| (a[0], a[1], a[2]);
        let button_bg = to_tuple(p.track_rgb);
        let accent = to_tuple(p.accent_rgb);
        let active_bg = blend_rgb(button_bg, accent, 24);
        Self {
            biome_label: p.label.clone(),
            root_bg: to_tuple(p.bg_rgb),
            rail_bg: to_tuple(p.panel_rgb),
            button_bg,
            active_bg,
            border: to_tuple(p.border_rgb),
            accent,
            text: to_tuple(p.text_rgb),
            muted: to_tuple(p.dim_rgb),
            err: to_tuple(p.err_rgb),
            warn: to_tuple(p.warn_rgb),
            ok: to_tuple(p.accent2_rgb),
        }
    }

    /// Builds a Studio palette directly from a canonical or custom [`owo_packs::BiomeDescriptor`].
    #[must_use]
    pub fn from_descriptor(desc: &owo_packs::BiomeDescriptor) -> Self {
        Self::from_published(&PublishedBiomePalette::from_descriptor(desc))
    }

    /// Resolves the live Buddy Studio palette from a [`BuddyStudioSnapshot`], preferring the
    /// daemon-published [`PublishedBiomePalette`] when present so custom user packs never degrade.
    #[must_use]
    pub fn for_snapshot(snapshot: &BuddyStudioSnapshot) -> Self {
        if let Some(ref published) = snapshot.active_biome_palette {
            if published.id.eq_ignore_ascii_case(snapshot.display_biome.trim()) {
                return Self::from_published(published);
            }
        }
        Self::for_biome(&snapshot.display_biome)
    }

    /// Resolves a built-in canonical Studio palette directly from `owo-packs` by biome ID.
    #[must_use]
    pub fn for_biome(biome_id: &str) -> Self {
        Self::from_descriptor(&owo_packs::resolve_biome_palette(biome_id, None))
    }
}

fn blend_rgb(base: (u8, u8, u8), tint: (u8, u8, u8), pct: u16) -> (u8, u8, u8) {
    let keep = 100_u16.saturating_sub(pct.min(100));
    let mix = |a: u8, b: u8| -> u8 {
        ((u16::from(a) * keep + u16::from(b) * pct.min(100)) / 100) as u8
    };
    (
        mix(base.0, tint.0),
        mix(base.1, tint.1),
        mix(base.2, tint.2),
    )
}

/// Pure 1-click menu-bar toggle predicate matching `owo-speak#60` and `owo-macros#40`.
///
/// Closes the panel ONLY when `!force_open`, the AppKit panel is genuinely visible, AND either
/// the app is currently active or the panel is pinned. When the user previously focused another
/// app, click 1 activates and brings the panel forward instead of silently closing it.
#[must_use]
pub const fn should_close_on_status_click(
    force_open: bool,
    panel_visible: bool,
    app_active: bool,
    is_pinned: bool,
) -> bool {
    !force_open && panel_visible && (app_active || is_pinned)
}

/// Computes a compact [`FleetHealthSummary`]. Prefers the `auth:fleet.health` projection;
/// otherwise aggregates raw `owod` `service.health` and `state.get` payloads.
#[must_use]
pub fn summarize_fleet_health(
    health: Option<&Map<String, Value>>,
    state_entries: &[Value],
) -> FleetHealthSummary {
    if let Some(projected) =
        owo_ctl::tcc_gate::permissions::fleet_health_from_state_entries(state_entries)
    {
        return FleetHealthSummary {
            owod_ok: projected.owod_ok,
            online_daemons: projected.online_daemons,
            total_daemons: projected.total_daemons,
            version_mismatch_count: projected.version_mismatch_count,
            permissions_needing_action: projected.permissions_needing_action,
        };
    }
    let Some(health_map) = health else {
        return FleetHealthSummary::default();
    };
    let mut online_daemons = 1usize; // owod itself answered
    let mut total_daemons = 1usize;
    let mut installed_commits: BTreeMap<String, String> = BTreeMap::new();
    // Deduplicate permission status across `auth:permissions.local` and `<svc>:permissions`,
    // letting explicit `required: false` from a service override `auth:permissions.local`'s default.
    struct PermActionAgg {
        required_override: Option<bool>,
        non_granted: bool,
        requires_restart_granted: bool,
        dr_unstable: bool,
        latched: bool,
    }
    let mut perm_aggs: BTreeMap<(String, String), PermActionAgg> = BTreeMap::new();

    for entry in state_entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let svc = obj.get("service_id").and_then(Value::as_str).unwrap_or("");
        let key = obj.get("key").and_then(Value::as_str).unwrap_or("");
        let Some(payload) = obj.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if svc == "updater" && key == "status" {
            if let Some(commits) = payload.get("installed_commits").and_then(Value::as_object) {
                for (prod, sha) in commits {
                    if let Some(s) = sha.as_str().map(str::trim).filter(|v| !v.is_empty()) {
                        installed_commits
                            .insert(prod.trim().to_ascii_lowercase(), s.to_ascii_lowercase());
                    }
                }
            }
        }
        let is_auth_perms = svc == "auth" && key == "permissions.local";
        if is_auth_perms || key == "permissions" || key.ends_with(":permissions") {
            let perms = payload
                .get("items")
                .and_then(Value::as_array)
                .or_else(|| payload.get("permissions").and_then(Value::as_array));
            if let Some(perms) = perms {
                for perm in perms {
                    let Some(pobj) = perm.as_object() else {
                        continue;
                    };
                    let perm_id = pobj
                        .get("id")
                        .or_else(|| pobj.get("permission"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("unknown");
                    let owner_key = pobj
                        .get("bundle_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map_or_else(
                            || canonical_perm_owner_for_service(svc),
                            canonical_perm_owner_for_bundle,
                        );
                    let required_explicit = pobj.get("required").and_then(Value::as_bool);
                    let status = pobj
                        .get("status")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("unknown")
                        .to_ascii_lowercase();
                    let requires_restart = pobj
                        .get("requires_restart")
                        .or_else(|| pobj.get("requires_app_restart"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let dr_unstable = pobj.get("dr_stable").and_then(Value::as_bool)
                        == Some(false)
                        && (pobj
                            .get("dr_fingerprint")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty())
                            || perm_id == "code_signing");
                    let latched = status != "granted"
                        && (pobj
                            .get("latched")
                            .or_else(|| pobj.get("paused"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                            || matches!(status.as_str(), "latched" | "paused"));
                    let agg = perm_aggs
                        .entry((owner_key, perm_id.to_owned()))
                        .or_insert(PermActionAgg {
                            required_override: None,
                            non_granted: false,
                            requires_restart_granted: false,
                            dr_unstable: false,
                            latched: false,
                        });
                    if let Some(req) = required_explicit {
                        agg.required_override = Some(req);
                    }
                    if !is_auth_perms {
                        agg.non_granted = status != "granted";
                        agg.requires_restart_granted = status == "granted" && requires_restart;
                        agg.latched = status != "granted" && (agg.latched || latched);
                    } else {
                        agg.non_granted = agg.non_granted || status != "granted";
                        agg.requires_restart_granted =
                            agg.requires_restart_granted || (status == "granted" && requires_restart);
                        agg.latched = agg.latched || latched;
                    }
                    agg.dr_unstable = agg.dr_unstable || dr_unstable;
                }
            }
            if is_auth_perms {
                for arr_key in ["latched_folders", "paused_scopes"] {
                    if let Some(entries) = payload.get(arr_key).and_then(Value::as_array) {
                        for item in entries {
                            let (owner_key, perm_id) = match item {
                                Value::String(s) => (
                                    "dev.owo.mux".to_owned(),
                                    normalize_folder_slug(s),
                                ),
                                Value::Object(m) => {
                                    let bid = m
                                        .get("bundle_id")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map_or_else(
                                            || "dev.owo.mux".to_owned(),
                                            canonical_perm_owner_for_bundle,
                                        );
                                    let raw = m
                                        .get("permission")
                                        .or_else(|| m.get("id"))
                                        .or_else(|| m.get("scope"))
                                        .or_else(|| m.get("folder"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    (bid, normalize_folder_slug(raw))
                                }
                                _ => continue,
                            };
                            if perm_id.is_empty() {
                                continue;
                            }
                            let agg = perm_aggs
                                .entry((owner_key, perm_id))
                                .or_insert(PermActionAgg {
                                    required_override: Some(true),
                                    non_granted: true,
                                    requires_restart_granted: false,
                                    dr_unstable: false,
                                    latched: true,
                                });
                            agg.latched = true;
                        }
                    }
                }
                if let Some(daemons) = payload.get("bare_daemon_warnings").and_then(Value::as_array)
                {
                    for item in daemons {
                        let bid = match item {
                            Value::String(s) if !s.trim().is_empty() => {
                                canonical_perm_owner_for_bundle(s.trim())
                            }
                            Value::Object(m) => match m
                                .get("bundle_id")
                                .or_else(|| m.get("daemon"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                Some(b) => canonical_perm_owner_for_bundle(b),
                                None => continue,
                            },
                            _ => continue,
                        };
                        let agg = perm_aggs
                            .entry((bid, "code_signing".to_owned()))
                            .or_insert(PermActionAgg {
                                required_override: Some(true),
                                non_granted: true,
                                requires_restart_granted: false,
                                dr_unstable: true,
                                latched: false,
                            });
                        agg.dr_unstable = true;
                    }
                }
            }
        }
    }
    let permissions_needing_action = perm_aggs
        .values()
        .filter(|agg| {
            let required = agg.required_override.unwrap_or(true);
            (required && agg.non_granted)
                || agg.requires_restart_granted
                || agg.dr_unstable
                || agg.latched
        })
        .count();

    let mut version_mismatch_count = 0usize;
    let hub_commit = health_map
        .get("build_commit")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);
    if let (Some(running), Some(expected)) = (hub_commit.as_deref(), installed_commits.get("core")) {
        if !commits_match(running, expected) {
            version_mismatch_count = version_mismatch_count.saturating_add(1);
        }
    }

    if let Some(services) = health_map.get("services").and_then(Value::as_array) {
        for svc in services {
            let Some(obj) = svc.as_object() else {
                continue;
            };
            let sid = obj.get("service_id").and_then(Value::as_str).unwrap_or("");
            if sid.is_empty() || sid == "owod" || sid == "mux" {
                continue;
            }
            total_daemons = total_daemons.saturating_add(1);
            let online = obj.get("online").and_then(Value::as_bool).unwrap_or(false);
            if online {
                online_daemons = online_daemons.saturating_add(1);
                let commit = obj
                    .get("build_commit")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase());
                let product = match sid {
                    "speak" => "speak",
                    "macros" => "macros",
                    "harness" => "harness",
                    "frame" => "frame",
                    _ => "core",
                };
                if let (Some(running), Some(expected)) =
                    (commit.as_deref(), installed_commits.get(product))
                {
                    if !commits_match(running, expected) {
                        version_mismatch_count = version_mismatch_count.saturating_add(1);
                    }
                }
            }
        }
    }

    FleetHealthSummary {
        owod_ok: true,
        online_daemons,
        total_daemons,
        version_mismatch_count,
        permissions_needing_action,
    }
}

fn canonical_perm_owner_for_service(svc: &str) -> String {
    match svc {
        "mux" => "dev.owo.mux".to_owned(),
        "speak" => "dev.owo.speak".to_owned(),
        "macros" => "dev.owo.macros".to_owned(),
        "hw" | "hardware" => "dev.owo.hw-broker".to_owned(),
        "print" => "dev.owo.print".to_owned(),
        "frame" => "dev.owo.frame".to_owned(),
        "buddy" => "dev.owo.buddy".to_owned(),
        "ptyd" => "dev.owo.ptyd".to_owned(),
        "auth" => "dev.owo.authd".to_owned(),
        "owod" => "dev.owo.owod".to_owned(),
        other if other.contains('.') => other.to_owned(),
        other => format!("dev.owo.{other}"),
    }
}

fn canonical_perm_owner_for_bundle(bundle_id: &str) -> String {
    match bundle_id {
        "dev.owo-workshop.owo-speak" => "dev.owo.speak".to_owned(),
        "dev.owo.macrosd" => "dev.owo.macros".to_owned(),
        "dev.owo.hardware" => "dev.owo.hw-broker".to_owned(),
        "dev.owo.buddyd" => "dev.owo.buddy".to_owned(),
        other => other.to_owned(),
    }
}

fn normalize_folder_slug(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "documents" | "documents_folder" => "documents_folder".to_owned(),
        "downloads" | "downloads_folder" => "downloads_folder".to_owned(),
        "desktop" | "desktop_folder" => "desktop_folder".to_owned(),
        other => other.to_owned(),
    }
}

fn commits_match(a: &str, b: &str) -> bool {
    let a = a.trim().to_ascii_lowercase();
    let b = b.trim().to_ascii_lowercase();
    if a.is_empty() || b.is_empty() {
        return true;
    }
    let a_chars: Vec<char> = a.chars().take(7).collect();
    let b_chars: Vec<char> = b.chars().take(7).collect();
    let min_len = a_chars.len().min(b_chars.len());
    a_chars[..min_len] == b_chars[..min_len]
}

/// Read-only Studio UI snapshot projected exclusively from `owod` Control responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuddyStudioSnapshot {
    pub connected: bool,
    pub display_biome: String,
    pub buddy_enabled: bool,
    #[serde(default)]
    pub habitat_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_biome_palette: Option<PublishedBiomePalette>,
    pub display_audio: bool,
    pub active_buddy_id: String,
    pub active_buddy_label: String,
    pub pose: String,
    pub animation: String,
    pub quip: Option<String>,
    pub marker: Option<String>,
    pub sleeping: bool,
    pub brain: BrainKind,
    pub model_loaded: bool,
    pub model_name: Option<String>,
    pub inference_device: String,
    pub fallback_reason: Option<String>,
    pub stats: TamagotchiStats,
    pub buddies: Vec<BuddyListItem>,
    pub gear: Vec<GearPackItem>,
    pub equipped_gear: BTreeMap<String, String>,
    pub available_biomes: Vec<String>,
    pub pack_rev: u64,
    #[serde(default)]
    pub fleet_health: FleetHealthSummary,
}

impl Default for BuddyStudioSnapshot {
    fn default() -> Self {
        Self {
            connected: false,
            display_biome: DEFAULT_STUDIO_BIOME.to_owned(),
            buddy_enabled: false,
            habitat_active: false,
            active_biome_palette: None,
            display_audio: false,
            active_buddy_id: FALLBACK_BUDDY_ID.to_owned(),
            active_buddy_label: "OwO Bot".to_owned(),
            pose: "cozy".to_owned(),
            animation: "idle".to_owned(),
            quip: None,
            marker: None,
            sleeping: false,
            brain: BrainKind::Code,
            model_loaded: false,
            model_name: None,
            inference_device: "none".to_owned(),
            fallback_reason: None,
            stats: TamagotchiStats::default(),
            buddies: Vec::new(),
            gear: Vec::new(),
            equipped_gear: BTreeMap::new(),
            available_biomes: Vec::new(),
            pack_rev: 0,
            fleet_health: FleetHealthSummary::default(),
        }
    }
}

/// Control-plane transport seam used by [`BuddyStudioViewModel`].
pub trait StudioControlTransport {
    fn is_buddy_registered(&self) -> Result<bool, BuddyError>;
    fn fetch_snapshot(&self) -> Result<BuddyStudioSnapshot, BuddyError>;
    fn select_buddy(&self, buddy_id: &str) -> Result<(), BuddyError>;
    fn equip_gear(&self, slot: &str, gear_id: Option<&str>) -> Result<(), BuddyError>;
    fn set_brain(&self, brain: BrainKind) -> Result<(), BuddyError>;
    fn send_care(&self, action: CareAction) -> Result<(), BuddyError>;
    fn pack_reload(&self) -> Result<(), BuddyError>;
    fn set_config(&self, key: &str, value: Value) -> Result<(), BuddyError>;
}

/// Outbound-only `owod.sock` Control-plane client for `OwO Buddy.app`.
#[derive(Debug, Clone)]
pub struct OwodStudioClient {
    socket_path: PathBuf,
    timeout: Duration,
}

impl OwodStudioClient {
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self::with_timeout(socket_path, STUDIO_RPC_TIMEOUT)
    }

    #[must_use]
    pub fn with_timeout(socket_path: PathBuf, timeout: Duration) -> Self {
        Self {
            socket_path,
            timeout: timeout.max(Duration::from_millis(50)),
        }
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    fn connect(&self) -> Result<CtlClient<UnixStream>, BuddyError> {
        let mut client = CtlClient::connect_with_policy(
            &self.socket_path,
            self.timeout,
            &PeerAuthPolicy::default(),
        )?;
        let pid = std::process::id().max(1);
        let _ = client.handshake(&HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Client,
            client: ClientIdentity {
                service_id: None,
                version: env!("CARGO_PKG_VERSION").to_owned(),
                pid,
                instance_id: format!("owo-buddy-app-{pid}"),
            },
            capabilities: vec![
                "commands".into(),
                "state".into(),
                "events".into(),
                "config.set".into(),
            ],
            features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
            required_features: Vec::new(),
        })?;
        Ok(client)
    }

    fn call_buddy(
        client: &mut CtlClient<UnixStream>,
        action: &str,
        arguments: Map<String, Value>,
        timeout: Duration,
    ) -> Result<Map<String, Value>, BuddyError> {
        let timeout_ms = u64::try_from(timeout.as_millis())
            .unwrap_or(3_000)
            .clamp(100, 30_000);
        let params = ServiceCallParams {
            service_id: BUDDY_SERVICE_ID.to_owned(),
            action: action.to_owned(),
            arguments,
            timeout_ms: Some(timeout_ms),
            call_stack: Vec::new(),
            deadline_unix_ms: None,
            idempotency_key: None,
            target_host: None,
            approval_token: None,
        };
        let map = match serde_json::to_value(&params)
            .map_err(|err| BuddyError::json("serialize service.call", err))?
        {
            Value::Object(m) => m,
            _ => {
                return Err(BuddyError::InvalidParams(
                    "service.call params must serialize as JSON object".into(),
                ));
            }
        };
        Ok(client.call("service.call", map)?)
    }
}

impl StudioControlTransport for OwodStudioClient {
    fn is_buddy_registered(&self) -> Result<bool, BuddyError> {
        let mut client = self.connect()?;
        let res = client.call("service.discover", Map::new())?;
        let found = res
            .get("products")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|entry| {
                    entry.get("service_id").and_then(Value::as_str) == Some(BUDDY_SERVICE_ID)
                })
            });
        Ok(found)
    }

    fn fetch_snapshot(&self) -> Result<BuddyStudioSnapshot, BuddyError> {
        let mut client = self.connect()?;
        let status = Self::call_buddy(&mut client, "status", Map::new(), self.timeout)?;
        let list = Self::call_buddy(&mut client, "list", Map::new(), self.timeout)?;
        let cfg = client.call("config.get", Map::new())?;
        let cfg_map = cfg.get("config").and_then(Value::as_object).ok_or_else(|| {
            BuddyError::InvalidParams("config.get response missing 'config' object".into())
        })?;

        let health_res = client.call("service.health", Map::new()).ok();
        let all_state_entries: Vec<Value> = client
            .call("state.get", Map::new())
            .ok()
            .and_then(|res| res.get("entries").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        let ambient_payload = all_state_entries
            .iter()
            .find(|entry| {
                entry.get("service_id").and_then(Value::as_str) == Some(BUDDY_SERVICE_ID)
                    && entry.get("key").and_then(Value::as_str) == Some(STATE_KEY_AMBIENT)
            })
            .and_then(|e| e.get("payload"))
            .cloned();
        let ambient_explicit_hearts = ambient_payload
            .as_ref()
            .and_then(|p| p.get("hearts"))
            .and_then(Value::as_u64)
            .map(|h| h.min(u64::from(HEARTS_MAX)) as u8);
        let ambient_explicit_habitat_active = ambient_payload
            .as_ref()
            .and_then(|p| p.get("habitat_active"))
            .and_then(Value::as_bool);
        let ambient: Option<AmbientBuddyState> = ambient_payload
            .and_then(|payload| serde_json::from_value(payload).ok());

        let mut snap = BuddyStudioSnapshot {
            connected: true,
            fleet_health: summarize_fleet_health(health_res.as_ref(), &all_state_entries),
            ..BuddyStudioSnapshot::default()
        };

        if let Some(biome) = status.get("display_biome").and_then(Value::as_str) {
            snap.display_biome = biome.to_owned();
        }
        if let Some(enabled) = status.get("buddy_enabled").and_then(Value::as_bool) {
            snap.buddy_enabled = enabled;
        }
        let mut saw_habitat_active = false;
        if let Some(active) = status.get("habitat_active").and_then(Value::as_bool) {
            snap.habitat_active = active;
            saw_habitat_active = true;
        }
        if let Some(pal_val) = status.get("active_biome_palette") {
            if let Ok(parsed) = serde_json::from_value::<PublishedBiomePalette>(pal_val.clone()) {
                snap.active_biome_palette = Some(parsed);
            }
        }
        if let Some(audio) = status
            .get("audio")
            .and_then(|a| a.get("display_audio_enabled"))
            .and_then(Value::as_bool)
        {
            snap.display_audio = audio;
        }
        if let Some(id) = status.get("active_buddy_id").and_then(Value::as_str) {
            snap.active_buddy_id = id.to_owned();
        }
        if let Some(brain_val) = status.get("brain").and_then(Value::as_str) {
            if let Ok(parsed) = BrainKind::parse(brain_val) {
                snap.brain = parsed;
            }
        }
        if let Some(loaded) = status.get("model_loaded").and_then(Value::as_bool) {
            snap.model_loaded = loaded;
        }
        snap.model_name = status
            .get("model_name")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if let Some(dev) = status.get("inference_device").and_then(Value::as_str) {
            snap.inference_device = dev.to_owned();
        }
        snap.fallback_reason = status
            .get("fallback_reason")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if let Some(stats_val) = status.get("stats") {
            if let Ok(parsed_stats) = serde_json::from_value::<TamagotchiStats>(stats_val.clone()) {
                snap.stats = parsed_stats;
            }
        }
        if let Some(hearts) = status.get("hearts").and_then(Value::as_u64) {
            snap.stats.hearts = hearts.min(u64::from(HEARTS_MAX)) as u8;
        }
        if let Some(pack_idx) = status.get("pack_index") {
            if let Some(rev) = pack_idx.get("pack_rev").and_then(Value::as_u64) {
                snap.pack_rev = rev;
            }
            if let Some(biomes) = pack_idx.get("biome_ids").and_then(Value::as_array) {
                snap.available_biomes =
                    resolve_available_biomes(biomes.iter().filter_map(Value::as_str));
            }
        }

        if let Some(amb) = ambient {
            if !saw_habitat_active {
                if let Some(active) = ambient_explicit_habitat_active {
                    snap.habitat_active = active;
                    saw_habitat_active = true;
                }
            }
            if snap.active_biome_palette.is_none() {
                snap.active_biome_palette = amb.active_biome_palette;
            }
            snap.active_buddy_label = amb.active_buddy_label;
            snap.pose = amb.pose;
            snap.animation = amb.animation;
            snap.quip = amb.quip;
            snap.marker = amb.marker;
            snap.sleeping = amb.sleeping;
            snap.stats = amb.stats;
            if let Some(h) = ambient_explicit_hearts {
                snap.stats.hearts = h;
            }
        }
        let status_biome = snap.display_biome.clone();
        if !saw_habitat_active {
            snap.habitat_active =
                snap.buddy_enabled && !is_fallback_minimal_biome(&snap.display_biome);
        }

        if let Some(arr) = list.get("buddies").and_then(Value::as_array) {
            for entry in arr {
                let id = entry
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if id.is_empty() {
                    continue;
                }
                let label = entry
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_owned();
                let trait_label = entry
                    .get("trait")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let bio = entry
                    .get("bio")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let active = entry
                    .get("active")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let stats = entry
                    .get("stats")
                    .and_then(|v| serde_json::from_value::<TamagotchiStats>(v.clone()).ok())
                    .unwrap_or_default();
                let equipped_gear = entry
                    .get("equipped_gear")
                    .and_then(|v| {
                        serde_json::from_value::<BTreeMap<String, String>>(v.clone()).ok()
                    })
                    .unwrap_or_default();
                if active {
                    snap.active_buddy_label.clone_from(&label);
                }
                snap.buddies.push(BuddyListItem {
                    id,
                    label,
                    trait_label,
                    bio,
                    active,
                    stats,
                    equipped_gear,
                });
            }
        }

        if let Some(eq) = list.get("equipped_gear") {
            if let Ok(parsed) = serde_json::from_value::<BTreeMap<String, String>>(eq.clone()) {
                snap.equipped_gear = parsed;
            }
        }

        if let Some(arr) = list.get("gear").and_then(Value::as_array) {
            for entry in arr {
                let id = entry
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if id.is_empty() {
                    continue;
                }
                snap.gear.push(GearPackItem {
                    id: id.clone(),
                    label: entry
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or(&id)
                        .to_owned(),
                    slot: entry
                        .get("slot")
                        .and_then(Value::as_str)
                        .unwrap_or("hat")
                        .to_owned(),
                    socket: entry
                        .get("socket")
                        .and_then(Value::as_str)
                        .unwrap_or("head_top")
                        .to_owned(),
                });
            }
        }

        let mut cfg_overrode_biome = false;
        if let Some(biome) = cfg_map.get("display.biome").and_then(Value::as_str) {
            cfg_overrode_biome = !biome.eq_ignore_ascii_case(&status_biome);
            snap.display_biome = biome.to_owned();
        }
        if let Some(audio) = cfg_map.get("display.audio").and_then(Value::as_bool) {
            snap.display_audio = audio;
        }
        if let Some(enabled) = cfg_map.get("buddy.enabled").and_then(Value::as_bool) {
            snap.buddy_enabled = enabled;
        }
        if !snap.buddy_enabled {
            snap.habitat_active = false;
        } else if cfg_overrode_biome || !saw_habitat_active {
            snap.habitat_active = !is_fallback_minimal_biome(&snap.display_biome);
        }

        Ok(snap)
    }

    fn select_buddy(&self, buddy_id: &str) -> Result<(), BuddyError> {
        let mut client = self.connect()?;
        let mut args = Map::new();
        args.insert("buddy_id".into(), Value::String(buddy_id.to_owned()));
        let _ = Self::call_buddy(&mut client, "select", args, self.timeout)?;
        Ok(())
    }

    fn equip_gear(&self, slot: &str, gear_id: Option<&str>) -> Result<(), BuddyError> {
        let mut client = self.connect()?;
        let mut args = Map::new();
        args.insert("slot".into(), Value::String(slot.to_owned()));
        args.insert(
            "gear_id".into(),
            gear_id.map_or(Value::Null, |id| Value::String(id.to_owned())),
        );
        let _ = Self::call_buddy(&mut client, "equip", args, self.timeout)?;
        Ok(())
    }

    fn set_brain(&self, brain: BrainKind) -> Result<(), BuddyError> {
        let mut client = self.connect()?;
        let mut args = Map::new();
        args.insert("brain".into(), Value::String(brain.as_str().to_owned()));
        let _ = Self::call_buddy(&mut client, "set_brain", args, self.timeout)?;
        let mut cfg = Map::new();
        cfg.insert(
            "entries".into(),
            json!([{ "key": "buddy.brain", "value": brain.as_str() }]),
        );
        let _ = client.call("config.set", cfg)?;
        Ok(())
    }

    fn send_care(&self, action: CareAction) -> Result<(), BuddyError> {
        let mut client = self.connect()?;
        let action_val = serde_json::to_value(action)
            .map_err(|err| BuddyError::json("serialize CareAction", err))?;
        let mut args = Map::new();
        args.insert("action".into(), action_val);
        let _ = Self::call_buddy(&mut client, "care", args, self.timeout)?;
        Ok(())
    }

    fn pack_reload(&self) -> Result<(), BuddyError> {
        let mut client = self.connect()?;
        let _ = Self::call_buddy(&mut client, "pack_reload", Map::new(), self.timeout)?;
        Ok(())
    }

    fn set_config(&self, key: &str, value: Value) -> Result<(), BuddyError> {
        let mut client = self.connect()?;
        let mut cfg = Map::new();
        cfg.insert("entries".into(), json!([{ "key": key, "value": value }]));
        let _ = client.call("config.set", cfg)?;
        Ok(())
    }
}

/// Result of one background sync/reconnect poll against `owod`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StudioSyncOutcome {
    /// Successfully synced live `BuddyService` + `owod` snapshot.
    Connected(Box<BuddyStudioSnapshot>),
    /// `owod` or `buddy` service is currently unreachable; UI should render error and retry.
    Disconnected(String),
}

/// Executes one sync/reconnect step off the UI thread.
///
/// `ensure_embedded_service` is called whenever `owod` is reachable and no `service_id = "buddy"`
/// provider is currently registered (e.g. after `owod`/`owo-buddyd` restarts).
pub fn step_studio_sync<F>(
    transport: &dyn StudioControlTransport,
    mut ensure_embedded_service: F,
) -> StudioSyncOutcome
where
    F: FnMut() -> bool,
{
    match transport.is_buddy_registered() {
        Ok(true) => {}
        Ok(false) => {
            if !ensure_embedded_service() {
                return StudioSyncOutcome::Disconnected(
                    "buddy service is not yet registered on owod".to_owned(),
                );
            }
        }
        Err(err) => return StudioSyncOutcome::Disconnected(err.to_string()),
    }

    match transport.fetch_snapshot() {
        Ok(snap) => StudioSyncOutcome::Connected(Box::new(snap)),
        Err(err) => StudioSyncOutcome::Disconnected(err.to_string()),
    }
}

fn is_fallback_minimal_biome(slug: &str) -> bool {
    let trimmed = slug.trim();
    owo_packs::is_builtin_minimal_biome(trimmed)
        || trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("slate")
        || trimmed.eq_ignore_ascii_case("slate-enterprise")
}

/// Pure, testable ViewModel backing `OwO Buddy.app` Studio Window.
#[derive(Debug, Clone)]
pub struct BuddyStudioViewModel {
    pub selected_tab: BuddyStudioTab,
    pub is_pinned: bool,
    pub is_visible: bool,
    pub connection_state: StudioConnectionState,
    pub quit_requested: bool,
    pub snapshot: BuddyStudioSnapshot,
    pub last_feedback: Option<String>,
    pub last_error: Option<String>,
    pub buddy_root_display: String,
}

impl BuddyStudioViewModel {
    #[must_use]
    pub fn new(buddy_root_display: String) -> Self {
        Self {
            selected_tab: BuddyStudioTab::Buddy,
            is_pinned: false,
            is_visible: false,
            connection_state: StudioConnectionState::Connecting,
            quit_requested: false,
            snapshot: BuddyStudioSnapshot::default(),
            last_feedback: None,
            last_error: None,
            buddy_root_display,
        }
    }

    #[must_use]
    pub fn window_level(&self) -> i64 {
        BuddyStatusBarPresentation::window_level(self.is_pinned)
    }

    pub fn request_quit(&mut self) {
        self.quit_requested = true;
    }

    pub fn toggle_pin(&mut self) -> i64 {
        self.is_pinned = !self.is_pinned;
        self.last_feedback = Some(if self.is_pinned {
            "Pinned above windows".to_owned()
        } else {
            "Unpinned".to_owned()
        });
        self.window_level()
    }

    pub fn select_tab(&mut self, tab: BuddyStudioTab) {
        self.selected_tab = tab;
        if self.connection_state == StudioConnectionState::Connected {
            self.last_error = None;
        }
    }

    #[must_use]
    pub fn status_bar_presentation(&self) -> BuddyStatusBarPresentation {
        BuddyStatusBarPresentation {
            active_buddy_label: self.snapshot.active_buddy_label.clone(),
            pose: self.snapshot.pose.clone(),
            is_pinned: self.is_pinned,
            connection_state: self.connection_state,
        }
    }

    #[must_use]
    pub fn status_badge_text(&self) -> String {
        match self.connection_state {
            StudioConnectionState::Connected => format!(
                "{} · {}",
                self.snapshot.active_buddy_label, self.snapshot.pose
            ),
            StudioConnectionState::Connecting => "Connecting to owod…".to_owned(),
            StudioConnectionState::Disconnected => "Disconnected from owod".to_owned(),
        }
    }

    #[must_use]
    pub fn header_feedback_text(&self) -> &str {
        if let Some(err) = self.last_error.as_deref() {
            return err;
        }
        if self.connection_state == StudioConnectionState::Disconnected {
            return "Disconnected from owod (retrying…)";
        }
        if let Some(fb) = self.last_feedback.as_deref() {
            return fb;
        }
        match self.connection_state {
            StudioConnectionState::Connecting => "Connecting to owod…",
            StudioConnectionState::Connected => "Synced via owod",
            StudioConnectionState::Disconnected => "Disconnected from owod (retrying…)",
        }
    }

    #[must_use]
    pub fn buddy_header_text(&self) -> String {
        match self.connection_state {
            StudioConnectionState::Connected => format!(
                "{} ({})",
                self.snapshot.active_buddy_label, self.snapshot.active_buddy_id
            ),
            StudioConnectionState::Connecting => "Connecting to owod…".to_owned(),
            StudioConnectionState::Disconnected => "Disconnected from owod".to_owned(),
        }
    }

    #[must_use]
    pub fn buddy_subtitle_text(&self) -> String {
        match self.connection_state {
            StudioConnectionState::Connected => self.snapshot.quip.as_deref().map_or_else(
                || "Quietly hanging out beside your workspace.".to_owned(),
                |q| format!("\"{q}\""),
            ),
            StudioConnectionState::Connecting => "Connecting to owod control plane…".to_owned(),
            StudioConnectionState::Disconnected => self.last_error.as_deref().map_or_else(
                || "Waiting for owod to reconnect…".to_owned(),
                |err| format!("Waiting for owod to reconnect: {err}"),
            ),
        }
    }

    #[must_use]
    pub fn hearts(&self) -> u8 {
        self.snapshot.stats.hearts.min(HEARTS_MAX)
    }

    /// Compact non-numeric Buddy status line (zero `Happiness`/`Energy`/`Focus XP` clutter).
    #[must_use]
    pub fn buddy_status_line(&self) -> String {
        match self.connection_state {
            StudioConnectionState::Connected => format!(
                "Brain: {}  ·  Click hearts to fill ({}/{})",
                self.snapshot.brain.as_str(),
                self.hearts(),
                HEARTS_MAX
            ),
            StudioConnectionState::Connecting => "Connecting to owod for buddy status…".to_owned(),
            StudioConnectionState::Disconnected => {
                "Status unavailable while disconnected from owod.".to_owned()
            }
        }
    }

    #[must_use]
    pub fn habitat_status_label(&self) -> String {
        match self.connection_state {
            StudioConnectionState::Connected => {
                let companion = if !self.snapshot.buddy_enabled {
                    "Hidden"
                } else if self.snapshot.habitat_active {
                    "Enabled"
                } else {
                    "Inactive"
                };
                let helper = match self.snapshot.brain {
                    BrainKind::LocalLlm => {
                        if self.snapshot.model_loaded {
                            "local_llm (loaded)"
                        } else {
                            "local_llm (0 MB standby)"
                        }
                    }
                    BrainKind::Code => "code",
                    BrainKind::Off => "off",
                };
                format!(
                    "Habitat: {companion} ({})  ·  Helper: {helper}",
                    self.snapshot.display_biome
                )
            }
            StudioConnectionState::Connecting => "Habitat: Connecting…".to_owned(),
            StudioConnectionState::Disconnected => {
                "Habitat: Unavailable (Disconnected from owod)".to_owned()
            }
        }
    }

    #[must_use]
    pub fn display_biome_label(&self) -> String {
        match self.connection_state {
            StudioConnectionState::Connected => {
                if self.snapshot.available_biomes.is_empty() {
                    format!("Display Biome: {}", self.snapshot.display_biome)
                } else {
                    format!(
                        "Display Biome: {} (Click to Cycle)",
                        self.snapshot.display_biome
                    )
                }
            }
            StudioConnectionState::Connecting => "Display Biome: Connecting…".to_owned(),
            StudioConnectionState::Disconnected => {
                "Display Biome: Unavailable (Disconnected from owod)".to_owned()
            }
        }
    }

    /// Prominent live biome indicator displayed on the main Buddy tab.
    #[must_use]
    pub fn display_biome_badge_text(&self) -> String {
        match self.connection_state {
            StudioConnectionState::Connected => {
                let pal = BuddyStudioPalette::for_snapshot(&self.snapshot);
                let label = pal.biome_label.trim();
                let base = if label.is_empty() {
                    format!("Biome: {}", self.snapshot.display_biome)
                } else {
                    format!("Biome: {label} ({})", self.snapshot.display_biome)
                };
                if self.snapshot.available_biomes.len() > 1 {
                    format!("{base}  ·  Click to Cycle")
                } else {
                    base
                }
            }
            StudioConnectionState::Connecting => "Biome: Connecting…".to_owned(),
            StudioConnectionState::Disconnected => "Biome: Disconnected".to_owned(),
        }
    }

    /// Compact fleet health summary line for Buddy Settings.
    #[must_use]
    pub fn fleet_health_label(&self) -> String {
        match self.connection_state {
            StudioConnectionState::Connected => self.snapshot.fleet_health.badge_text(),
            StudioConnectionState::Connecting => "Fleet: Connecting to owod…".to_owned(),
            StudioConnectionState::Disconnected => "Fleet: Disconnected from owod".to_owned(),
        }
    }

    /// Switches to minimal clean focus (`display.biome = "slate-dark"`, `buddy.enabled = false`)
    /// via `owod` `config.set` while keeping the Helper brain and Studio UI online.
    pub fn set_minimal_focus_mode(
        &mut self,
        transport: &dyn StudioControlTransport,
    ) -> Result<(), BuddyError> {
        transport
            .set_config(
                "display.biome",
                Value::String(DEFAULT_STUDIO_BIOME.to_owned()),
            )
            .map_err(|e| self.record_transport_error(e))?;
        transport
            .set_config("buddy.enabled", Value::Bool(false))
            .map_err(|e| self.record_transport_error(e))?;
        self.snapshot.display_biome = DEFAULT_STUDIO_BIOME.to_owned();
        self.snapshot.buddy_enabled = false;
        self.last_feedback =
            Some("Minimal clean focus (slate-dark, Buddy hidden; Helper online)".to_owned());
        self.refresh(transport)
    }

    /// Applies one background sync outcome without self-exiting on minimal biomes.
    pub fn apply_sync_outcome(&mut self, outcome: StudioSyncOutcome) {
        match outcome {
            StudioSyncOutcome::Connected(snap) => {
                self.snapshot = *snap;
                self.snapshot.connected = true;
                self.connection_state = StudioConnectionState::Connected;
                self.last_error = None;
            }
            StudioSyncOutcome::Disconnected(err) => {
                self.snapshot.connected = false;
                self.connection_state = StudioConnectionState::Disconnected;
                self.last_error = Some(err);
            }
        }
    }

    fn record_transport_error(&mut self, err: BuddyError) -> BuddyError {
        self.snapshot.connected = false;
        self.connection_state = StudioConnectionState::Disconnected;
        self.last_error = Some(err.to_string());
        err
    }

    pub fn refresh(&mut self, transport: &dyn StudioControlTransport) -> Result<(), BuddyError> {
        match transport.fetch_snapshot() {
            Ok(snap) => {
                self.snapshot = snap;
                self.snapshot.connected = true;
                self.connection_state = StudioConnectionState::Connected;
                self.last_error = None;
                Ok(())
            }
            Err(err) => Err(self.record_transport_error(err)),
        }
    }

    pub fn select_buddy(
        &mut self,
        transport: &dyn StudioControlTransport,
        buddy_id: &str,
    ) -> Result<(), BuddyError> {
        transport
            .select_buddy(buddy_id)
            .map_err(|e| self.record_transport_error(e))?;
        self.last_feedback = Some(format!("Selected {buddy_id}"));
        self.refresh(transport)
    }

    pub fn equip_gear(
        &mut self,
        transport: &dyn StudioControlTransport,
        slot: &str,
        gear_id: Option<&str>,
    ) -> Result<(), BuddyError> {
        transport
            .equip_gear(slot, gear_id)
            .map_err(|e| self.record_transport_error(e))?;
        self.last_feedback = Some(match gear_id {
            Some(id) => format!("Equipped {id} ({slot})"),
            None => format!("Cleared {slot}"),
        });
        self.refresh(transport)
    }

    pub fn set_brain(
        &mut self,
        transport: &dyn StudioControlTransport,
        brain: BrainKind,
    ) -> Result<(), BuddyError> {
        transport
            .set_brain(brain)
            .map_err(|e| self.record_transport_error(e))?;
        self.last_feedback = Some(format!("Brain: {}", brain.as_str()));
        self.refresh(transport)
    }

    pub fn care(
        &mut self,
        transport: &dyn StudioControlTransport,
        action: CareAction,
    ) -> Result<(), BuddyError> {
        transport
            .send_care(action)
            .map_err(|e| self.record_transport_error(e))?;
        let label = match action {
            CareAction::Pet => "Petted buddy",
            CareAction::Feed => "Fed buddy",
            CareAction::Play => "Played with buddy",
            CareAction::Nap => "Tucked buddy in",
            CareAction::Wake => "Woke buddy up",
        };
        self.last_feedback = Some(label.to_owned());
        self.refresh(transport)
    }

    pub fn pack_reload(&mut self, transport: &dyn StudioControlTransport) -> Result<(), BuddyError> {
        transport
            .pack_reload()
            .map_err(|e| self.record_transport_error(e))?;
        self.last_feedback = Some("Reloaded ~/.owo/buddy packs".to_owned());
        self.refresh(transport)
    }

    pub fn set_buddy_enabled(
        &mut self,
        transport: &dyn StudioControlTransport,
        enabled: bool,
    ) -> Result<(), BuddyError> {
        transport
            .set_config("buddy.enabled", Value::Bool(enabled))
            .map_err(|e| self.record_transport_error(e))?;
        self.last_feedback = Some(if enabled {
            "Buddy enabled".to_owned()
        } else {
            "Buddy hidden".to_owned()
        });
        self.refresh(transport)
    }

    pub fn set_display_audio(
        &mut self,
        transport: &dyn StudioControlTransport,
        enabled: bool,
    ) -> Result<(), BuddyError> {
        transport
            .set_config("display.audio", Value::Bool(enabled))
            .map_err(|e| self.record_transport_error(e))?;
        self.last_feedback = Some(if enabled {
            "Buddy audio on".to_owned()
        } else {
            "Buddy audio muted".to_owned()
        });
        self.refresh(transport)
    }

    pub fn set_display_biome(
        &mut self,
        transport: &dyn StudioControlTransport,
        biome: &str,
    ) -> Result<(), BuddyError> {
        transport
            .set_config("display.biome", Value::String(biome.to_owned()))
            .map_err(|e| self.record_transport_error(e))?;
        self.last_feedback = Some(format!("Biome: {biome}"));
        self.refresh(transport)
    }
}

/// Formats a filesystem path with `~` prefix when under `$HOME` (pure display helper).
#[must_use]
pub fn display_buddy_root(path: &Path) -> String {
    if let Ok(home) = std::env::var("HOME") {
        let path_str = path.to_string_lossy();
        if path_str == home {
            return "~".to_owned();
        }
        if let Some(rest) = path_str.strip_prefix(&format!("{home}/")) {
            return format!("~/{rest}");
        }
    }
    path.to_string_lossy().into_owned()
}
