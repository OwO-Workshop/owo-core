//! Pure headless-testable state, layout, pixel-head menu-bar glyph renderer, and persistent
//! background [`StudioControlSession`] backing `OwO Buddy.app` Studio UI.
//!
//! Every read and mutation routes strictly through `owod.sock` (`service.call("buddy", ...)`,
//! `state.get`, `state.watch`, `events.subscribe`, `config.get`, `config.set`) on one persistent
//! background `AF_UNIX` session with zero main-thread blocking and zero GUI-only backdoors
//! (Tier 5 parity).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use owo_ctl::{
    drain_wake_fd, wait_ready, ClientIdentity, CtlError, DaemonHost, ErrorCode, FdPoller,
    HelloParams, HostEvent, PeerAuthPolicy, PeerRole, PollEvent, PollInterest, ServiceCallParams,
    SyncCursor, WakePipe, WakePipeWaker, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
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

/// Default RPC timeout for interactive Studio UI Control mutations against `owod.sock`.
pub const STUDIO_RPC_TIMEOUT: Duration = Duration::from_secs(3);

/// Short bounded timeout for initial connect/handshake so unreachable or wedged sockets never stall shutdown.
pub const STUDIO_POLL_TIMEOUT: Duration = Duration::from_millis(500);

/// Default reconnect backoff when `owod` or `buddy` is offline.
pub const STUDIO_RECONNECT_BACKOFF: Duration = Duration::from_secs(1);

/// Maximum queued Studio intents waiting on the background session worker.
pub const MAX_STUDIO_COMMAND_QUEUE: usize = 64;

/// Bounded wait polls (`40 × 25 ms = 1 s`) for an embedded `BuddyService` to register after spawn.
const EMBEDDED_REGISTER_POLL_ATTEMPTS: usize = 40;

/// Delay between embedded `BuddyService` registration checks.
const EMBEDDED_REGISTER_POLL_INTERVAL: Duration = Duration::from_millis(25);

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

/// Saved configuration projection returned by `owod` `config.get`, stored separately from live
/// running [`BuddyStudioSnapshot`] fields so saved-vs-running drift remains visible.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SavedStudioConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_biome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buddy_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_audio: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brain: Option<BrainKind>,
}

/// Read-only Studio UI snapshot projected exclusively from `owod` Control responses.
///
/// Running behavior fields (`display_biome`, `buddy_enabled`, `display_audio`, `habitat_active`,
/// `brain`) come exclusively from live `buddy.status` / `buddy.ambient`; saved `owod` config lives
/// separately in [`Self::saved_config`].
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
    #[serde(default)]
    pub saved_config: SavedStudioConfig,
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
            saved_config: SavedStudioConfig::default(),
        }
    }
}

impl BuddyStudioSnapshot {
    /// Returns `true` when any saved `owod` setting differs from the live running `BuddyService`
    /// state reported by `buddy.status`.
    #[must_use]
    pub fn has_saved_running_drift(&self) -> bool {
        self.saved_config
            .display_biome
            .as_deref()
            .is_some_and(|saved| !saved.eq_ignore_ascii_case(&self.display_biome))
            || self
                .saved_config
                .buddy_enabled
                .is_some_and(|saved| saved != self.buddy_enabled)
            || self
                .saved_config
                .display_audio
                .is_some_and(|saved| saved != self.display_audio)
            || self
                .saved_config
                .brain
                .is_some_and(|saved| saved != self.brain)
    }
}

/// Typed user intent enqueued non-blockingly onto [`StudioControlSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StudioCommand {
    Refresh,
    SelectBuddy(String),
    EquipGear {
        slot: String,
        gear_id: Option<String>,
    },
    SetBrain(BrainKind),
    Care(CareAction),
    PackReload,
    SetConfigBatch(Vec<(String, Value)>),
    SetMinimalFocusMode,
}

impl StudioCommand {
    /// Builds an explicit single-key `buddy.enabled` config batch intent.
    #[must_use]
    pub fn set_buddy_enabled(enabled: bool) -> Self {
        Self::SetConfigBatch(vec![("buddy.enabled".to_owned(), Value::Bool(enabled))])
    }

    /// Builds an explicit single-key `display.audio` config batch intent.
    #[must_use]
    pub fn set_display_audio(enabled: bool) -> Self {
        Self::SetConfigBatch(vec![("display.audio".to_owned(), Value::Bool(enabled))])
    }

    /// Builds an explicit single-key `display.biome` config batch intent.
    #[must_use]
    pub fn set_display_biome(biome: impl Into<String>) -> Self {
        Self::SetConfigBatch(vec![(
            "display.biome".to_owned(),
            Value::String(biome.into()),
        )])
    }

    /// Returns optimistic pending status text shown while this command executes off the UI thread.
    #[must_use]
    pub fn pending_feedback(&self) -> Option<String> {
        match self {
            Self::Refresh => None,
            Self::SelectBuddy(id) => Some(format!("Selecting {id}…")),
            Self::EquipGear { slot, gear_id } => Some(match gear_id {
                Some(id) => format!("Equipping {id} ({slot})…"),
                None => format!("Clearing {slot}…"),
            }),
            Self::SetBrain(brain) => Some(format!("Switching brain to {}…", brain.as_str())),
            Self::Care(action) => Some(
                match action {
                    CareAction::Pet => "Petting buddy…",
                    CareAction::Feed => "Feeding buddy…",
                    CareAction::Play => "Playing with buddy…",
                    CareAction::Nap => "Tucking buddy in…",
                    CareAction::Wake => "Waking buddy up…",
                }
                .to_owned(),
            ),
            Self::PackReload => Some("Reloading ~/.owo/buddy packs…".to_owned()),
            Self::SetConfigBatch(entries) => {
                if entries.len() == 1 {
                    match (entries[0].0.as_str(), &entries[0].1) {
                        ("buddy.enabled", Value::Bool(true)) => Some("Enabling buddy…".to_owned()),
                        ("buddy.enabled", Value::Bool(false)) => Some("Hiding buddy…".to_owned()),
                        ("display.audio", Value::Bool(true)) => {
                            Some("Enabling buddy audio…".to_owned())
                        }
                        ("display.audio", Value::Bool(false)) => {
                            Some("Muting buddy audio…".to_owned())
                        }
                        ("display.biome", Value::String(biome)) => {
                            Some(format!("Switching biome to {biome}…"))
                        }
                        (key, _) => Some(format!("Updating {key}…")),
                    }
                } else {
                    Some("Updating settings…".to_owned())
                }
            }
            Self::SetMinimalFocusMode => Some("Switching to minimal clean focus…".to_owned()),
        }
    }

    /// Returns completion feedback shown once this command commits on `owod`.
    #[must_use]
    pub fn completed_feedback(&self) -> Option<String> {
        match self {
            Self::Refresh => None,
            Self::SelectBuddy(id) => Some(format!("Selected {id}")),
            Self::EquipGear { slot, gear_id } => Some(match gear_id {
                Some(id) => format!("Equipped {id} ({slot})"),
                None => format!("Cleared {slot}"),
            }),
            Self::SetBrain(brain) => Some(format!("Brain: {}", brain.as_str())),
            Self::Care(action) => Some(
                match action {
                    CareAction::Pet => "Petted buddy",
                    CareAction::Feed => "Fed buddy",
                    CareAction::Play => "Played with buddy",
                    CareAction::Nap => "Tucked buddy in",
                    CareAction::Wake => "Woke buddy up",
                }
                .to_owned(),
            ),
            Self::PackReload => Some("Reloaded ~/.owo/buddy packs".to_owned()),
            Self::SetConfigBatch(entries) => {
                if entries.len() == 1 {
                    match (entries[0].0.as_str(), &entries[0].1) {
                        ("buddy.enabled", Value::Bool(true)) => Some("Buddy enabled".to_owned()),
                        ("buddy.enabled", Value::Bool(false)) => Some("Buddy hidden".to_owned()),
                        ("display.audio", Value::Bool(true)) => Some("Buddy audio on".to_owned()),
                        ("display.audio", Value::Bool(false)) => {
                            Some("Buddy audio muted".to_owned())
                        }
                        ("display.biome", Value::String(biome)) => Some(format!("Biome: {biome}")),
                        (key, _) => Some(format!("Updated {key}")),
                    }
                } else {
                    Some(format!("Updated {} settings", entries.len()))
                }
            }
            Self::SetMinimalFocusMode => {
                Some("Minimal clean focus (slate-dark, Buddy hidden; Helper online)".to_owned())
            }
        }
    }
}

/// Canonical atomic multi-key entries for `SetMinimalFocusMode`.
#[must_use]
pub fn minimal_focus_config_entries() -> Vec<(String, Value)> {
    vec![
        (
            "display.biome".to_owned(),
            Value::String(DEFAULT_STUDIO_BIOME.to_owned()),
        ),
        ("buddy.enabled".to_owned(), Value::Bool(false)),
    ]
}

/// Validates and serializes a single atomic `config.set` batch payload (`PROG-064`).
pub fn build_config_set_batch_params(
    entries: &[(String, Value)],
) -> Result<Map<String, Value>, BuddyError> {
    if entries.is_empty() {
        return Err(BuddyError::InvalidParams(
            "config.set batch requires at least one entry".into(),
        ));
    }
    let mut seen = HashSet::with_capacity(entries.len());
    let mut wire_entries = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err(BuddyError::InvalidParams(
                "config.set entry key must not be empty".into(),
            ));
        }
        if !seen.insert(trimmed) {
            return Err(BuddyError::InvalidParams(format!(
                "duplicate config.set key '{trimmed}' in batch"
            )));
        }
        wire_entries.push(json!({ "key": trimmed, "value": value }));
    }
    let mut params = Map::new();
    params.insert("entries".into(), Value::Array(wire_entries));
    Ok(params)
}

/// Projects live `buddy.status`, `buddy.list`, `config.get`, `service.health`, and `state.get`
/// responses into a [`BuddyStudioSnapshot`] without overwriting running fields with saved config.
#[must_use]
pub fn project_studio_snapshot(
    status: &Map<String, Value>,
    list: &Map<String, Value>,
    cfg_res: Option<&Map<String, Value>>,
    health_res: Option<&Map<String, Value>>,
    all_state_entries: &[Value],
) -> BuddyStudioSnapshot {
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
    let ambient: Option<AmbientBuddyState> =
        ambient_payload.and_then(|payload| serde_json::from_value(payload).ok());

    let mut snap = BuddyStudioSnapshot {
        connected: true,
        fleet_health: summarize_fleet_health(health_res, all_state_entries),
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
                .and_then(|v| serde_json::from_value::<BTreeMap<String, String>>(v.clone()).ok())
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

    // Record saved `owod` config separately without clobbering running `buddy.status` values.
    if let Some(cfg) = cfg_res {
        snap.saved_config.config_rev = cfg.get("config_rev").and_then(Value::as_u64);
        if let Some(cfg_map) = cfg.get("config").and_then(Value::as_object) {
            snap.saved_config.display_biome = cfg_map
                .get("display.biome")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            snap.saved_config.buddy_enabled =
                cfg_map.get("buddy.enabled").and_then(Value::as_bool);
            snap.saved_config.display_audio =
                cfg_map.get("display.audio").and_then(Value::as_bool);
            snap.saved_config.brain = cfg_map
                .get("buddy.brain")
                .and_then(Value::as_str)
                .and_then(|s| BrainKind::parse(s).ok());
        }
    }

    snap
}

/// Result of one background sync/reconnect step against `owod`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StudioSyncOutcome {
    /// Successfully synced live `BuddyService` + `owod` snapshot.
    Connected(Box<BuddyStudioSnapshot>),
    /// `owod` or `buddy` service is currently unreachable; UI should render error and retry.
    Disconnected(String),
}

/// Versioned update published by [`StudioControlSession`] back to the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudioSessionUpdate {
    pub revision: u64,
    pub completed_command_id: u64,
    pub outcome: StudioSyncOutcome,
    pub feedback: Option<String>,
    pub command_error: Option<String>,
}

/// Callback invoked off the UI thread whenever [`StudioControlSession`] publishes a fresh update.
pub type SessionWakeCallback = Arc<dyn Fn() + Send + Sync>;

/// Optional callback invoked on the background worker thread when `owod` is reachable but
/// `service_id = "buddy"` is not yet registered.
pub type EnsureEmbeddedServiceFn = Box<dyn FnMut(&AtomicBool) -> bool + Send>;

/// Configuration for launching a persistent background [`StudioControlSession`].
pub struct StudioSessionConfig {
    pub socket_path: PathBuf,
    pub connect_timeout: Duration,
    pub rpc_timeout: Duration,
    pub reconnect_backoff: Duration,
    pub on_update: Option<SessionWakeCallback>,
    pub ensure_embedded_service: Option<EnsureEmbeddedServiceFn>,
}

impl StudioSessionConfig {
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            connect_timeout: STUDIO_POLL_TIMEOUT,
            rpc_timeout: STUDIO_RPC_TIMEOUT,
            reconnect_backoff: STUDIO_RECONNECT_BACKOFF,
            on_update: None,
            ensure_embedded_service: None,
        }
    }

    #[must_use]
    pub fn with_timeouts(mut self, connect_timeout: Duration, rpc_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout.max(Duration::from_millis(50));
        self.rpc_timeout = rpc_timeout.max(Duration::from_millis(50));
        self
    }

    #[must_use]
    pub fn with_reconnect_backoff(mut self, reconnect_backoff: Duration) -> Self {
        self.reconnect_backoff = reconnect_backoff.max(Duration::from_millis(20));
        self
    }

    #[must_use]
    pub fn with_on_update(mut self, on_update: SessionWakeCallback) -> Self {
        self.on_update = Some(on_update);
        self
    }

    #[must_use]
    pub fn with_ensure_embedded_service(mut self, ensure: EnsureEmbeddedServiceFn) -> Self {
        self.ensure_embedded_service = Some(ensure);
        self
    }
}

struct StudioSessionState {
    next_command_id: u64,
    queue: VecDeque<(u64, StudioCommand)>,
    revision: u64,
    completed_command_id: u64,
    latest: Option<StudioSessionUpdate>,
}

struct StudioSessionShared {
    state: Mutex<StudioSessionState>,
    condvar: Condvar,
    shutdown: Arc<AtomicBool>,
    connect_count: Arc<AtomicU64>,
    wake_waker: WakePipeWaker,
    on_update: Option<SessionWakeCallback>,
}

impl StudioSessionShared {
    fn publish(
        &self,
        completed_command_id: u64,
        outcome: StudioSyncOutcome,
        feedback: Option<String>,
        command_error: Option<String>,
    ) {
        if let Ok(mut guard) = self.state.lock() {
            guard.revision = guard.revision.saturating_add(1);
            guard.completed_command_id = guard.completed_command_id.max(completed_command_id);
            let update = StudioSessionUpdate {
                revision: guard.revision,
                completed_command_id: guard.completed_command_id,
                outcome,
                feedback,
                command_error,
            };
            guard.latest = Some(update);
            self.condvar.notify_all();
        }
        if let Some(ref cb) = self.on_update {
            cb();
        }
    }

    fn pop_command(&self) -> Option<(u64, StudioCommand)> {
        self.state.lock().ok()?.queue.pop_front()
    }

    fn has_queued_commands(&self) -> bool {
        self.state
            .lock()
            .map(|g| !g.queue.is_empty())
            .unwrap_or(false)
    }
}

/// Persistent background `owod.sock` control session for `OwO Buddy.app` Studio UI and headless tests.
///
/// Owns a single reused full-duplex [`DaemonHost`] on one background thread driven by [`FdPoller`]
/// and [`WakePipe`]: `0 Hz` idle wakeups when connected, reactive `state.watch` + `events.subscribe`,
/// FIFO serialized mutations, and strictly non-blocking [`Self::enqueue`] on the caller thread.
pub struct StudioControlSession {
    shared: Arc<StudioSessionShared>,
    worker: Option<JoinHandle<()>>,
}

impl StudioControlSession {
    /// Spawns the persistent background worker thread immediately without touching `owod.sock` on
    /// the caller thread.
    pub fn start(config: StudioSessionConfig) -> Result<Self, BuddyError> {
        let wake_pipe = WakePipe::new()?;
        let wake_waker = wake_pipe.waker();
        let shared = Arc::new(StudioSessionShared {
            state: Mutex::new(StudioSessionState {
                next_command_id: 1,
                queue: VecDeque::new(),
                revision: 0,
                completed_command_id: 0,
                latest: None,
            }),
            condvar: Condvar::new(),
            shutdown: Arc::new(AtomicBool::new(false)),
            connect_count: Arc::new(AtomicU64::new(0)),
            wake_waker,
            on_update: config.on_update,
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("owo-buddy-studio-session".to_owned())
            .spawn(move || {
                run_studio_session_worker(
                    config.socket_path,
                    config.connect_timeout,
                    config.rpc_timeout,
                    config.reconnect_backoff,
                    config.ensure_embedded_service,
                    wake_pipe,
                    worker_shared,
                );
            })
            .map_err(|err| BuddyError::io("spawn studio session worker", err))?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Enqueues a typed [`StudioCommand`] without blocking on socket I/O.
    ///
    /// Returns the monotonic command ID assigned to this intent. Fails closed with
    /// [`BuddyError::Conflict`] if the session is shutting down or the bounded queue is full.
    pub fn enqueue(&self, cmd: StudioCommand) -> Result<u64, BuddyError> {
        if self.shared.shutdown.load(Ordering::Acquire) {
            return Err(BuddyError::Conflict(
                "studio control session is shutting down".into(),
            ));
        }
        let cmd_id = {
            let mut guard = self
                .shared
                .state
                .lock()
                .map_err(|_| BuddyError::LockPoisoned)?;
            if guard.queue.len() >= MAX_STUDIO_COMMAND_QUEUE {
                return Err(BuddyError::Conflict(format!(
                    "studio command queue full (max {MAX_STUDIO_COMMAND_QUEUE})"
                )));
            }
            let id = guard.next_command_id;
            guard.next_command_id = id.saturating_add(1);
            guard.queue.push_back((id, cmd));
            id
        };
        let _ = self.shared.wake_waker.wake();
        Ok(cmd_id)
    }

    /// Returns the latest update if its monotonic revision exceeds `last_seen_rev`.
    pub fn take_update(&self, last_seen_rev: &mut u64) -> Option<StudioSessionUpdate> {
        let guard = self.shared.state.lock().ok()?;
        if guard.revision <= *last_seen_rev {
            return None;
        }
        *last_seen_rev = guard.revision;
        guard.latest.clone()
    }

    /// Returns the most recently published update, if any.
    #[must_use]
    pub fn latest_update(&self) -> Option<StudioSessionUpdate> {
        self.shared.state.lock().ok()?.latest.clone()
    }

    /// Waits on the session condvar until `completed_command_id >= cmd_id` or `timeout` elapses.
    pub fn wait_for_command(
        &self,
        cmd_id: u64,
        timeout: Duration,
    ) -> Result<StudioSessionUpdate, BuddyError> {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .shared
            .state
            .lock()
            .map_err(|_| BuddyError::LockPoisoned)?;
        loop {
            if guard.completed_command_id >= cmd_id {
                if let Some(ref latest) = guard.latest {
                    return Ok(latest.clone());
                }
            }
            if self.shared.shutdown.load(Ordering::Acquire) {
                return Err(BuddyError::Conflict(
                    "studio control session shut down before command completed".into(),
                ));
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(BuddyError::Ctl(CtlError::io(
                    "wait_for_command timeout",
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("timed out waiting for studio command #{cmd_id}"),
                    ),
                )));
            };
            let (next_guard, _) = self
                .shared
                .condvar
                .wait_timeout(guard, remaining)
                .map_err(|_| BuddyError::LockPoisoned)?;
            guard = next_guard;
        }
    }

    /// Waits on the session condvar for any update with `revision > *last_seen_rev`.
    pub fn wait_for_update(
        &self,
        last_seen_rev: &mut u64,
        timeout: Duration,
    ) -> Option<StudioSessionUpdate> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.shared.state.lock().ok()?;
        loop {
            if guard.revision > *last_seen_rev {
                *last_seen_rev = guard.revision;
                return guard.latest.clone();
            }
            if self.shared.shutdown.load(Ordering::Acquire) {
                return None;
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            let (next_guard, _) = self.shared.condvar.wait_timeout(guard, remaining).ok()?;
            guard = next_guard;
        }
    }

    /// Returns the total count of persistent `owod.sock` connections established by this session.
    #[must_use]
    pub fn connect_count(&self) -> u64 {
        self.shared.connect_count.load(Ordering::Acquire)
    }

    /// Returns `true` once shutdown has been requested.
    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.shared.shutdown.load(Ordering::Acquire)
    }

    /// Signals the background worker thread to stop promptly.
    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::Release);
        let _ = self.shared.wake_waker.wake();
        self.shared.condvar.notify_all();
    }
}

impl Drop for StudioControlSession {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct PersistentStudioConn {
    host: DaemonHost<UnixStream>,
    stream_fd: RawFd,
    buddy_registered: bool,
}

enum StreamDrainOutcome {
    Idle,
    EventsSeen,
    Exited,
}

fn connect_persistent_session(
    socket_path: &Path,
    connect_timeout: Duration,
    rpc_timeout: Duration,
) -> Result<PersistentStudioConn, BuddyError> {
    let pid = std::process::id().max(1);
    let hello = HelloParams {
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
            instance_id: format!("owo-buddy-studio-{pid}"),
        },
        capabilities: vec![
            "commands".into(),
            "state".into(),
            "events".into(),
            "config.set".into(),
        ],
        features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    };
    let mut host = DaemonHost::connect(
        socket_path,
        connect_timeout,
        &PeerAuthPolicy::default(),
        &hello,
        SyncCursor::new(),
    )?;
    host.set_drain_unexpected_stream_fds(true);
    let _ = host.call("state.watch", Map::new())?;
    let mut ev_params = Map::new();
    ev_params.insert("topics".into(), json!(["buddy.*", "config.changed"]));
    let _ = host.call("events.subscribe", ev_params)?;
    host.stream_mut()
        .set_read_timeout(Some(rpc_timeout))
        .map_err(|err| BuddyError::io("set studio rpc read_timeout", err))?;
    host.stream_mut()
        .set_write_timeout(Some(rpc_timeout))
        .map_err(|err| BuddyError::io("set studio rpc write_timeout", err))?;
    let stream_fd = host.raw_fd().ok_or_else(|| {
        BuddyError::Ctl(CtlError::InvalidFrame(
            "studio control host missing raw fd".into(),
        ))
    })?;
    Ok(PersistentStudioConn {
        host,
        stream_fd,
        buddy_registered: false,
    })
}

fn call_buddy_on_host(
    host: &mut DaemonHost<UnixStream>,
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
    Ok(host.call("service.call", map)?)
}

fn is_buddy_registered_on_host(host: &mut DaemonHost<UnixStream>) -> Result<bool, BuddyError> {
    let res = host.call("service.discover", Map::new())?;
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

fn fetch_snapshot_on_host(
    host: &mut DaemonHost<UnixStream>,
    rpc_timeout: Duration,
) -> Result<BuddyStudioSnapshot, BuddyError> {
    let status = call_buddy_on_host(host, "status", Map::new(), rpc_timeout)?;
    let list = call_buddy_on_host(host, "list", Map::new(), rpc_timeout)?;
    let cfg_res = host.call("config.get", Map::new())?;
    let health_res = host.call("service.health", Map::new()).ok();
    let all_state_entries: Vec<Value> = host
        .call("state.get", Map::new())
        .ok()
        .and_then(|res| res.get("entries").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    Ok(project_studio_snapshot(
        &status,
        &list,
        Some(&cfg_res),
        health_res.as_ref(),
        &all_state_entries,
    ))
}

fn execute_studio_command_on_host(
    host: &mut DaemonHost<UnixStream>,
    cmd: &StudioCommand,
    rpc_timeout: Duration,
) -> Result<(), BuddyError> {
    match cmd {
        StudioCommand::Refresh => Ok(()),
        StudioCommand::SelectBuddy(buddy_id) => {
            let mut args = Map::new();
            args.insert("buddy_id".into(), Value::String(buddy_id.clone()));
            let _ = call_buddy_on_host(host, "select", args, rpc_timeout)?;
            Ok(())
        }
        StudioCommand::EquipGear { slot, gear_id } => {
            let mut args = Map::new();
            args.insert("slot".into(), Value::String(slot.clone()));
            args.insert(
                "gear_id".into(),
                gear_id
                    .as_ref()
                    .map_or(Value::Null, |id| Value::String(id.clone())),
            );
            let _ = call_buddy_on_host(host, "equip", args, rpc_timeout)?;
            Ok(())
        }
        StudioCommand::SetBrain(brain) => {
            // Single-owner convergence: `BuddyService::action_set_brain` owns persisting
            // `buddy.brain` to both `buddy.db` and `owod` `config_kv`.
            let mut args = Map::new();
            args.insert("brain".into(), Value::String(brain.as_str().to_owned()));
            let _ = call_buddy_on_host(host, "set_brain", args, rpc_timeout)?;
            Ok(())
        }
        StudioCommand::Care(action) => {
            let action_val = serde_json::to_value(action)
                .map_err(|err| BuddyError::json("serialize CareAction", err))?;
            let mut args = Map::new();
            args.insert("action".into(), action_val);
            let _ = call_buddy_on_host(host, "care", args, rpc_timeout)?;
            Ok(())
        }
        StudioCommand::PackReload => {
            let _ = call_buddy_on_host(host, "pack_reload", Map::new(), rpc_timeout)?;
            Ok(())
        }
        StudioCommand::SetConfigBatch(entries) => {
            let cfg = build_config_set_batch_params(entries)?;
            let _ = host.call("config.set", cfg)?;
            Ok(())
        }
        StudioCommand::SetMinimalFocusMode => {
            let cfg = build_config_set_batch_params(&minimal_focus_config_entries())?;
            let _ = host.call("config.set", cfg)?;
            Ok(())
        }
    }
}

fn is_transport_disconnect_error(err: &BuddyError) -> bool {
    match err {
        BuddyError::Ctl(ctl) => {
            ctl.is_peer_closed()
                || owo_ctl::is_security_error(ctl)
                || matches!(ctl, CtlError::Io { .. } | CtlError::InvalidFrame(_))
        }
        BuddyError::Io { .. } => true,
        _ => false,
    }
}

fn is_buddy_unavailable_error(err: &BuddyError) -> bool {
    match err {
        BuddyError::Ctl(CtlError::Remote(obj)) => matches!(obj.code, ErrorCode::Unavailable),
        _ => false,
    }
}

fn drain_buffered_or_readable_events(
    host: &mut DaemonHost<UnixStream>,
    stream_fd: RawFd,
    read_one_from_wire: bool,
) -> StreamDrainOutcome {
    let mut saw_notify = false;
    let mut force_first = read_one_from_wire;
    loop {
        if !force_first && !host.has_pending() {
            match wait_ready(stream_fd, PollInterest::Readable, Duration::ZERO) {
                Ok(ready) if ready.readable => {}
                Ok(ready) if ready.hangup => {
                    return StreamDrainOutcome::Exited;
                }
                _ => break,
            }
        }
        force_first = false;
        match host.next_event() {
            Ok(HostEvent::Exit(_)) => return StreamDrainOutcome::Exited,
            Ok(HostEvent::Notify { .. }) => saw_notify = true,
            Ok(_) => {}
            Err(_) => return StreamDrainOutcome::Exited,
        }
    }
    if saw_notify {
        StreamDrainOutcome::EventsSeen
    } else {
        StreamDrainOutcome::Idle
    }
}

fn teardown_conn(poller: &mut FdPoller, conn: &mut Option<PersistentStudioConn>) {
    if let Some(old) = conn.take() {
        let _ = poller.deregister(old.stream_fd);
    }
}

fn wait_wake_or_backoff(
    poller: &mut FdPoller,
    events: &mut Vec<PollEvent>,
    wake_fd: RawFd,
    tok_wake: usize,
    backoff: Duration,
) {
    if poller.wait(events, Some(backoff)).is_ok() {
        for ev in events.iter() {
            if ev.token == tok_wake {
                let _ = drain_wake_fd(wake_fd);
            }
        }
    }
}

fn run_studio_session_worker(
    socket_path: PathBuf,
    connect_timeout: Duration,
    rpc_timeout: Duration,
    reconnect_backoff: Duration,
    mut ensure_embedded_service: Option<EnsureEmbeddedServiceFn>,
    wake_pipe: WakePipe,
    shared: Arc<StudioSessionShared>,
) {
    const TOK_WAKE: usize = 1;
    const TOK_STREAM: usize = 2;

    let Ok(mut poller) = FdPoller::new() else {
        shared.publish(
            0,
            StudioSyncOutcome::Disconnected("failed to create studio FdPoller".into()),
            None,
            Some("failed to create studio FdPoller".into()),
        );
        return;
    };
    let wake_fd = wake_pipe.read_fd();
    if poller.register_read(wake_fd, TOK_WAKE).is_err() {
        return;
    }

    let mut conn: Option<PersistentStudioConn> = None;
    let mut initial_sync_done = false;
    let mut dirty_from_watch = false;
    let mut completed_cmd_id: u64 = 0;
    let mut events: Vec<PollEvent> = Vec::with_capacity(8);

    while !shared.shutdown.load(Ordering::Acquire) {
        let next_cmd = shared.pop_command();

        if conn.is_none() {
            match connect_persistent_session(&socket_path, connect_timeout, rpc_timeout) {
                Ok(new_conn) => {
                    if poller.register_read(new_conn.stream_fd, TOK_STREAM).is_err() {
                        if let Some((cmd_id, _)) = next_cmd {
                            completed_cmd_id = completed_cmd_id.max(cmd_id);
                        }
                        shared.publish(
                            completed_cmd_id,
                            StudioSyncOutcome::Disconnected(
                                "failed to register studio socket on FdPoller".into(),
                            ),
                            None,
                            None,
                        );
                        wait_wake_or_backoff(
                            &mut poller,
                            &mut events,
                            wake_fd,
                            TOK_WAKE,
                            reconnect_backoff,
                        );
                        continue;
                    }
                    shared.connect_count.fetch_add(1, Ordering::AcqRel);
                    conn = Some(new_conn);
                    initial_sync_done = false;
                    dirty_from_watch = false;
                }
                Err(err) => {
                    let msg = err.to_string();
                    let cmd_err = next_cmd.as_ref().map(|_| msg.clone());
                    if let Some((cmd_id, _)) = next_cmd {
                        completed_cmd_id = completed_cmd_id.max(cmd_id);
                    }
                    shared.publish(
                        completed_cmd_id,
                        StudioSyncOutcome::Disconnected(msg),
                        None,
                        cmd_err,
                    );
                    if shared.has_queued_commands() {
                        continue;
                    }
                    if !shared.shutdown.load(Ordering::Acquire) {
                        wait_wake_or_backoff(
                            &mut poller,
                            &mut events,
                            wake_fd,
                            TOK_WAKE,
                            reconnect_backoff,
                        );
                    }
                    continue;
                }
            }
        }

        // Ensure `service_id = "buddy"` is registered on the live persistent connection.
        let mut need_backoff_wait = false;
        let mut dropped_conn = false;
        if let Some(active) = conn.as_mut() {
            if !active.buddy_registered {
                match is_buddy_registered_on_host(&mut active.host) {
                    Ok(true) => {
                        active.buddy_registered = true;
                    }
                    Ok(false) => {
                        let spawned = ensure_embedded_service
                            .as_mut()
                            .is_some_and(|f| f(&shared.shutdown));
                        if spawned {
                            for _ in 0..EMBEDDED_REGISTER_POLL_ATTEMPTS {
                                if shared.shutdown.load(Ordering::Acquire) {
                                    break;
                                }
                                match is_buddy_registered_on_host(&mut active.host) {
                                    Ok(true) => {
                                        active.buddy_registered = true;
                                        break;
                                    }
                                    Ok(false) => {
                                        thread::sleep(EMBEDDED_REGISTER_POLL_INTERVAL);
                                    }
                                    Err(err) => {
                                        dropped_conn = true;
                                        let msg = err.to_string();
                                        let cmd_err = next_cmd.as_ref().map(|_| msg.clone());
                                        if let Some((cmd_id, _)) = next_cmd {
                                            completed_cmd_id = completed_cmd_id.max(cmd_id);
                                        }
                                        shared.publish(
                                            completed_cmd_id,
                                            StudioSyncOutcome::Disconnected(msg),
                                            None,
                                            cmd_err,
                                        );
                                        break;
                                    }
                                }
                            }
                        }
                        if !dropped_conn && !active.buddy_registered {
                            let msg = "buddy service is not yet registered on owod".to_owned();
                            let cmd_err = next_cmd.as_ref().map(|_| msg.clone());
                            if let Some((cmd_id, _)) = next_cmd {
                                completed_cmd_id = completed_cmd_id.max(cmd_id);
                            }
                            shared.publish(
                                completed_cmd_id,
                                StudioSyncOutcome::Disconnected(msg),
                                None,
                                cmd_err,
                            );
                            need_backoff_wait = true;
                        }
                    }
                    Err(err) => {
                        dropped_conn = true;
                        let msg = err.to_string();
                        let cmd_err = next_cmd.as_ref().map(|_| msg.clone());
                        if let Some((cmd_id, _)) = next_cmd {
                            completed_cmd_id = completed_cmd_id.max(cmd_id);
                        }
                        shared.publish(
                            completed_cmd_id,
                            StudioSyncOutcome::Disconnected(msg),
                            None,
                            cmd_err,
                        );
                    }
                }
            }
        }
        if dropped_conn {
            teardown_conn(&mut poller, &mut conn);
            if !shared.shutdown.load(Ordering::Acquire) && !shared.has_queued_commands() {
                wait_wake_or_backoff(
                    &mut poller,
                    &mut events,
                    wake_fd,
                    TOK_WAKE,
                    reconnect_backoff,
                );
            }
            continue;
        }
        if need_backoff_wait {
            if !shared.shutdown.load(Ordering::Acquire) && !shared.has_queued_commands() {
                let _ = poller.wait(&mut events, Some(reconnect_backoff));
                let mut stream_exited = false;
                for ev in &events {
                    if ev.token == TOK_WAKE {
                        let _ = drain_wake_fd(wake_fd);
                    } else if ev.token == TOK_STREAM {
                        if let Some(active) = conn.as_mut() {
                            if matches!(
                                drain_buffered_or_readable_events(
                                    &mut active.host,
                                    active.stream_fd,
                                    ev.readable,
                                ),
                                StreamDrainOutcome::Exited
                            ) {
                                stream_exited = true;
                            }
                        }
                    }
                }
                if stream_exited {
                    teardown_conn(&mut poller, &mut conn);
                }
            }
            continue;
        }

        // Execute queued command or pending snapshot refresh on the single persistent connection.
        let mut disconnect_after_step = false;
        if let Some(active) = conn.as_mut() {
            if let Some((cmd_id, cmd)) = next_cmd {
                completed_cmd_id = completed_cmd_id.max(cmd_id);
                let exec_res = execute_studio_command_on_host(&mut active.host, &cmd, rpc_timeout);
                match exec_res {
                    Ok(()) => {
                        // Drain notifications buffered during the mutation RPC itself before
                        // fetching the snapshot; any notification arriving DURING the read-only
                        // `fetch_snapshot_on_host` below represents a newer state change and marks
                        // `dirty_from_watch = true` so async `config.set -> buddy` updates never get lost.
                        let pre_drain = drain_buffered_or_readable_events(
                            &mut active.host,
                            active.stream_fd,
                            false,
                        );
                        if matches!(pre_drain, StreamDrainOutcome::Exited) {
                            disconnect_after_step = true;
                            shared.publish(
                                completed_cmd_id,
                                StudioSyncOutcome::Disconnected("owod connection closed".into()),
                                None,
                                Some("owod connection closed".into()),
                            );
                        } else {
                            match fetch_snapshot_on_host(&mut active.host, rpc_timeout) {
                                Ok(snap) => {
                                    initial_sync_done = true;
                                    match drain_buffered_or_readable_events(
                                        &mut active.host,
                                        active.stream_fd,
                                        false,
                                    ) {
                                        StreamDrainOutcome::Idle => dirty_from_watch = false,
                                        StreamDrainOutcome::EventsSeen => dirty_from_watch = true,
                                        StreamDrainOutcome::Exited => {
                                            dirty_from_watch = false;
                                            disconnect_after_step = true;
                                        }
                                    }
                                    shared.publish(
                                        completed_cmd_id,
                                        StudioSyncOutcome::Connected(Box::new(snap)),
                                        cmd.completed_feedback(),
                                        None,
                                    );
                                }
                                Err(err) => {
                                    let msg = err.to_string();
                                    if is_transport_disconnect_error(&err) {
                                        disconnect_after_step = true;
                                    } else if is_buddy_unavailable_error(&err) {
                                        active.buddy_registered = false;
                                    }
                                    shared.publish(
                                        completed_cmd_id,
                                        StudioSyncOutcome::Disconnected(msg.clone()),
                                        None,
                                        Some(msg),
                                    );
                                }
                            }
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if is_transport_disconnect_error(&err) {
                            disconnect_after_step = true;
                            shared.publish(
                                completed_cmd_id,
                                StudioSyncOutcome::Disconnected(msg.clone()),
                                None,
                                Some(msg),
                            );
                        } else if is_buddy_unavailable_error(&err) {
                            active.buddy_registered = false;
                            shared.publish(
                                completed_cmd_id,
                                StudioSyncOutcome::Disconnected(msg.clone()),
                                None,
                                Some(msg),
                            );
                        } else {
                            // Domain/validation error on a healthy connection: keep the persistent
                            // socket alive and surface the error without claiming disconnect.
                            match fetch_snapshot_on_host(&mut active.host, rpc_timeout) {
                                Ok(snap) => {
                                    initial_sync_done = true;
                                    shared.publish(
                                        completed_cmd_id,
                                        StudioSyncOutcome::Connected(Box::new(snap)),
                                        None,
                                        Some(msg),
                                    );
                                }
                                Err(fetch_err) => {
                                    if is_transport_disconnect_error(&fetch_err) {
                                        disconnect_after_step = true;
                                    } else if is_buddy_unavailable_error(&fetch_err) {
                                        active.buddy_registered = false;
                                    }
                                    shared.publish(
                                        completed_cmd_id,
                                        StudioSyncOutcome::Disconnected(fetch_err.to_string()),
                                        None,
                                        Some(msg),
                                    );
                                }
                            }
                        }
                    }
                }
            } else if !initial_sync_done || dirty_from_watch {
                match fetch_snapshot_on_host(&mut active.host, rpc_timeout) {
                    Ok(snap) => {
                        initial_sync_done = true;
                        match drain_buffered_or_readable_events(
                            &mut active.host,
                            active.stream_fd,
                            false,
                        ) {
                            StreamDrainOutcome::Idle => dirty_from_watch = false,
                            StreamDrainOutcome::EventsSeen => dirty_from_watch = true,
                            StreamDrainOutcome::Exited => {
                                dirty_from_watch = false;
                                disconnect_after_step = true;
                            }
                        }
                        shared.publish(
                            completed_cmd_id,
                            StudioSyncOutcome::Connected(Box::new(snap)),
                            None,
                            None,
                        );
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if is_transport_disconnect_error(&err) {
                            disconnect_after_step = true;
                        } else if is_buddy_unavailable_error(&err) {
                            active.buddy_registered = false;
                        }
                        shared.publish(
                            completed_cmd_id,
                            StudioSyncOutcome::Disconnected(msg),
                            None,
                            None,
                        );
                    }
                }
            }
        }
        if disconnect_after_step {
            teardown_conn(&mut poller, &mut conn);
            continue;
        }

        if dirty_from_watch
            || !initial_sync_done
            || shared.has_queued_commands()
            || shared.shutdown.load(Ordering::Acquire)
        {
            continue;
        }

        // Idle wait: `None` (0 Hz idle CPU) when connected with `buddy` online; bounded backoff otherwise.
        let wait_timeout = match conn.as_ref() {
            Some(c) if c.buddy_registered => None,
            _ => Some(reconnect_backoff),
        };
        if poller.wait(&mut events, wait_timeout).is_err() {
            continue;
        }
        let mut stream_disconnected = false;
        for ev in &events {
            if ev.token == TOK_WAKE {
                let _ = drain_wake_fd(wake_fd);
            } else if ev.token == TOK_STREAM {
                if ev.hangup && !ev.readable {
                    stream_disconnected = true;
                } else if let Some(active) = conn.as_mut() {
                    match drain_buffered_or_readable_events(
                        &mut active.host,
                        active.stream_fd,
                        ev.readable,
                    ) {
                        StreamDrainOutcome::Idle => {}
                        StreamDrainOutcome::EventsSeen => dirty_from_watch = true,
                        StreamDrainOutcome::Exited => stream_disconnected = true,
                    }
                }
            }
        }
        if stream_disconnected {
            teardown_conn(&mut poller, &mut conn);
            shared.publish(
                completed_cmd_id,
                StudioSyncOutcome::Disconnected("owod connection closed".into()),
                None,
                None,
            );
        }
    }

    teardown_conn(&mut poller, &mut conn);
    let _ = poller.deregister(wake_fd);
    drop(ensure_embedded_service);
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
    pub pending_command_id: Option<u64>,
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
            pending_command_id: None,
        }
    }

    #[must_use]
    pub const fn is_mutation_pending(&self) -> bool {
        self.pending_command_id.is_some()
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
            StudioConnectionState::Connected => {
                if self.snapshot.has_saved_running_drift() {
                    "Syncing saved settings…"
                } else {
                    "Synced via owod"
                }
            }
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

    /// Builds an explicit `buddy.enabled` toggle intent, guarded against stale flips while a
    /// prior mutation is still in flight.
    #[must_use]
    pub fn next_toggle_enabled_command(&self) -> Option<StudioCommand> {
        if self.connection_state != StudioConnectionState::Connected || self.is_mutation_pending() {
            return None;
        }
        Some(StudioCommand::set_buddy_enabled(
            !self.snapshot.buddy_enabled,
        ))
    }

    /// Builds an explicit `display.audio` toggle intent, guarded against stale flips while a
    /// prior mutation is still in flight.
    #[must_use]
    pub fn next_toggle_audio_command(&self) -> Option<StudioCommand> {
        if self.connection_state != StudioConnectionState::Connected || self.is_mutation_pending() {
            return None;
        }
        Some(StudioCommand::set_display_audio(
            !self.snapshot.display_audio,
        ))
    }

    /// Builds an explicit next-biome intent, guarded against stale cycling while a prior
    /// mutation is still in flight.
    #[must_use]
    pub fn next_cycle_biome_command(&self) -> Option<StudioCommand> {
        if self.connection_state != StudioConnectionState::Connected || self.is_mutation_pending() {
            return None;
        }
        let biomes = &self.snapshot.available_biomes;
        if biomes.is_empty() {
            return None;
        }
        let cur_idx = biomes
            .iter()
            .position(|b| b == &self.snapshot.display_biome)
            .unwrap_or(0);
        let next_biome = biomes[(cur_idx + 1) % biomes.len()].clone();
        Some(StudioCommand::set_display_biome(next_biome))
    }

    /// Builds an explicit equip/unequip intent for gear row `index`, guarded against stale flips
    /// while a prior mutation is still in flight.
    #[must_use]
    pub fn next_toggle_gear_command(&self, index: usize) -> Option<StudioCommand> {
        if self.connection_state != StudioConnectionState::Connected || self.is_mutation_pending() {
            return None;
        }
        let gear = self.snapshot.gear.get(index)?;
        let equipped = self
            .snapshot
            .equipped_gear
            .get(&gear.slot)
            .is_some_and(|cur| cur == &gear.id);
        let gear_id = if equipped {
            None
        } else {
            Some(gear.id.clone())
        };
        Some(StudioCommand::EquipGear {
            slot: gear.slot.clone(),
            gear_id,
        })
    }

    /// Records optimistic pending state for an already-enqueued command ID.
    pub fn begin_pending_command(&mut self, cmd_id: u64, cmd: &StudioCommand) {
        if !matches!(cmd, StudioCommand::Refresh) {
            self.pending_command_id = Some(cmd_id);
        }
        if let Some(fb) = cmd.pending_feedback() {
            self.last_feedback = Some(fb);
        }
        if self.connection_state == StudioConnectionState::Connected {
            self.last_error = None;
        }
    }

    /// Enqueues `cmd` non-blockingly onto `session` and updates optimistic pending UI feedback.
    pub fn dispatch_command(
        &mut self,
        session: &StudioControlSession,
        cmd: StudioCommand,
    ) -> Result<u64, BuddyError> {
        let cmd_id = session.enqueue(cmd.clone()).inspect_err(|err| {
            self.last_error = Some(err.to_string());
        })?;
        self.begin_pending_command(cmd_id, &cmd);
        Ok(cmd_id)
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

    /// Applies one versioned [`StudioSessionUpdate`] from [`StudioControlSession`].
    pub fn apply_session_update(&mut self, update: StudioSessionUpdate) {
        if self
            .pending_command_id
            .is_some_and(|pending| update.completed_command_id >= pending)
        {
            self.pending_command_id = None;
        }
        self.apply_sync_outcome(update.outcome);
        if let Some(err) = update.command_error {
            self.last_error = Some(err);
        } else if self.connection_state == StudioConnectionState::Connected {
            self.last_error = None;
            if let Some(fb) = update.feedback {
                self.last_feedback = Some(fb);
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_config_batch_serialization_and_validation() -> Result<(), Box<dyn std::error::Error>> {
        // Minimal focus batch serializes both keys into one atomic `entries` array.
        let entries = minimal_focus_config_entries();
        let params = build_config_set_batch_params(&entries)?;
        assert_eq!(
            params["entries"],
            json!([
                { "key": "display.biome", "value": "slate-dark" },
                { "key": "buddy.enabled", "value": false }
            ])
        );

        // Empty batch, empty key, and duplicate keys fail closed before sending (`PROG-064`).
        assert!(matches!(
            build_config_set_batch_params(&[]).err(),
            Some(BuddyError::InvalidParams(_))
        ));
        assert!(matches!(
            build_config_set_batch_params(&[("   ".into(), json!(true))]).err(),
            Some(BuddyError::InvalidParams(_))
        ));
        assert!(matches!(
            build_config_set_batch_params(&[
                ("display.biome".into(), json!("space")),
                ("display.biome".into(), json!("slate-dark")),
            ])
            .err(),
            Some(BuddyError::InvalidParams(_))
        ));
        Ok(())
    }

    #[test]
    fn project_studio_snapshot_preserves_running_state_and_surfaces_saved_drift() {
        let status: Map<String, Value> = match json!({
            "display_biome": "ancient-temple",
            "buddy_enabled": true,
            "habitat_active": true,
            "audio": { "display_audio_enabled": false },
            "active_buddy_id": "pincer",
            "brain": "code"
        }) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let list: Map<String, Value> = match json!({ "buddies": [], "gear": [] }) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let cfg_res: Map<String, Value> = match json!({
            "config_rev": 7,
            "config": {
                "display.biome": "space",
                "buddy.enabled": false,
                "display.audio": true,
                "buddy.brain": "off"
            }
        }) {
            Value::Object(m) => m,
            _ => Map::new(),
        };

        let snap = project_studio_snapshot(&status, &list, Some(&cfg_res), None, &[]);
        // Live running fields come strictly from `buddy.status`, NEVER overwritten by `config.get`.
        assert_eq!(snap.display_biome, "ancient-temple");
        assert!(snap.buddy_enabled);
        assert!(snap.habitat_active);
        assert!(!snap.display_audio);
        assert_eq!(snap.brain, BrainKind::Code);
        // Saved config fields preserve `owod`'s saved values separately and report drift honestly.
        assert_eq!(snap.saved_config.config_rev, Some(7));
        assert_eq!(snap.saved_config.display_biome.as_deref(), Some("space"));
        assert_eq!(snap.saved_config.buddy_enabled, Some(false));
        assert_eq!(snap.saved_config.display_audio, Some(true));
        assert_eq!(snap.saved_config.brain, Some(BrainKind::Off));
        assert!(snap.has_saved_running_drift());

        let mut vm = BuddyStudioViewModel::new("~/.owo/buddy".into());
        vm.apply_sync_outcome(StudioSyncOutcome::Connected(Box::new(snap)));
        assert_eq!(vm.header_feedback_text(), "Syncing saved settings…");

        // Once saved and running converge, drift clears.
        vm.snapshot.display_biome = "space".into();
        vm.snapshot.buddy_enabled = false;
        vm.snapshot.display_audio = true;
        vm.snapshot.brain = BrainKind::Off;
        assert!(!vm.snapshot.has_saved_running_drift());
        assert_eq!(vm.header_feedback_text(), "Synced via owod");
    }

    #[test]
    fn view_model_guards_stale_toggle_flips_while_mutation_in_flight() {
        let mut vm = BuddyStudioViewModel::new("~/.owo/buddy".into());
        let mut snap = BuddyStudioSnapshot {
            connected: true,
            display_biome: "ancient-temple".into(),
            buddy_enabled: true,
            display_audio: false,
            available_biomes: vec!["ancient-temple".into(), "space".into()],
            gear: vec![GearPackItem {
                id: "wizard-hat".into(),
                label: "Wizard Hat".into(),
                slot: "hat".into(),
                socket: "head_top".into(),
            }],
            ..BuddyStudioSnapshot::default()
        };
        vm.apply_sync_outcome(StudioSyncOutcome::Connected(Box::new(snap.clone())));

        let cmd1 = vm.next_toggle_enabled_command();
        assert_eq!(cmd1, Some(StudioCommand::set_buddy_enabled(false)));

        // While cmd #1 is in flight, relative toggles/cycles refuse to compute against stale state.
        if let Some(ref c) = cmd1 {
            vm.begin_pending_command(1, c);
        }
        assert!(vm.is_mutation_pending());
        assert_eq!(vm.next_toggle_enabled_command(), None);
        assert_eq!(vm.next_toggle_audio_command(), None);
        assert_eq!(vm.next_cycle_biome_command(), None);
        assert_eq!(vm.next_toggle_gear_command(0), None);

        // An earlier update (`completed_command_id = 0`) does NOT release the guard.
        vm.apply_session_update(StudioSessionUpdate {
            revision: 2,
            completed_command_id: 0,
            outcome: StudioSyncOutcome::Connected(Box::new(snap.clone())),
            feedback: None,
            command_error: None,
        });
        assert!(vm.is_mutation_pending());
        assert_eq!(vm.next_toggle_enabled_command(), None);

        // Once cmd #1 completes with the updated snapshot, toggles unlock with fresh target state.
        snap.buddy_enabled = false;
        vm.apply_session_update(StudioSessionUpdate {
            revision: 3,
            completed_command_id: 1,
            outcome: StudioSyncOutcome::Connected(Box::new(snap)),
            feedback: Some("Buddy hidden".into()),
            command_error: None,
        });
        assert!(!vm.is_mutation_pending());
        assert_eq!(
            vm.next_toggle_enabled_command(),
            Some(StudioCommand::set_buddy_enabled(true))
        );
        assert_eq!(
            vm.next_toggle_audio_command(),
            Some(StudioCommand::set_display_audio(true))
        );
        assert_eq!(
            vm.next_cycle_biome_command(),
            Some(StudioCommand::set_display_biome("space"))
        );
        assert_eq!(
            vm.next_toggle_gear_command(0),
            Some(StudioCommand::EquipGear {
                slot: "hat".into(),
                gear_id: Some("wizard-hat".into()),
            })
        );
    }
}
