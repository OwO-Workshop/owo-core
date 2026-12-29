//! Variant `#16` strictly 3-item Top Bar (`OwO-Workshop/owo-core-v2#10`, `#73`).
//!
//! Contains strictly 3 top-level items (`TOP_BAR_ITEM_COUNT == 3`):
//! 1. Clickable `OwO MUX` badge (`top_bar_brand`, `26px` height)
//! 2. Quiet `26px` `Auth` tile (`top_bar_auth`, `Cmd+U`, status lamp + accessible shape + counts)
//! 3. Palette / biome stepper & picker (`< | picker | >`, `26px` height + `Z_POPOVER` popovers)

use owo_ctl::LayoutRect;
use serde::{Deserialize, Serialize};

use crate::biome_art::{
    append_biome_frame_texture, append_top_bar_underlay, has_top_bar_underlay,
};
use crate::headless::AUTH_PILL_HEIGHT;
use crate::monitor_wire::FleetAttention;
use crate::palette::{PaletteDescriptor, PaletteRegistry, ResolvedTheme};
use crate::px_icon::{push_px_icon, PxIcon};
use crate::render_target::{
    ColorRgba, Rect, RenderScene, SceneQuad, SceneText, TextAlign, Z_PANEL, Z_POPOVER,
};
use crate::right_panel::is_light_theme;
use crate::ChromeStyle;

/// Variant `#16` enforces strictly 3 items in the top bar.
pub const TOP_BAR_ITEM_COUNT: usize = 3;

const BRAND_TILE_WIDTH: f64 = 86.0;
const AUTH_TILE_WIDTH: f64 = 96.0;
const PICKER_TRIGGER_WIDTH: f64 = 154.0;
const STEP_BUTTON_WIDTH: f64 = 24.0;

/// Canonical 3 items in the Variant `#16` top bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopBarItemKind {
    MuxBadge,
    AuthTile,
    PalettePicker,
}

/// Fleet auth provider health state mirrored from `owo-authd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthProviderStatus {
    Fresh,
    Expiring,
    Switching,
    NeedsLogin,
    Unconfigured,
}

impl AuthProviderStatus {
    /// Non-color accessible glyph matching `prototype-16.html` (`✓` / `!` / `×` / `-`).
    #[must_use]
    pub const fn accessible_shape(self) -> &'static str {
        match self {
            Self::Fresh => "✓",
            Self::Expiring | Self::Switching => "!",
            Self::NeedsLogin => "×",
            Self::Unconfigured => "-",
        }
    }

    #[must_use]
    pub const fn lamp_color(self, theme: &ResolvedTheme) -> ColorRgba {
        match self {
            Self::Fresh => theme.tokens.ok,
            Self::Expiring | Self::Switching => theme.tokens.warn,
            Self::NeedsLogin => theme.tokens.err,
            Self::Unconfigured => theme.tokens.muted,
        }
    }
}

/// Metadata-only auth provider summary displayed inside the `Cmd+U` Auth popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthProviderSummary {
    pub id: String,
    pub label: String,
    pub description: String,
    pub tier: u8,
    pub profile: String,
    pub profiles: Vec<String>,
    pub status: AuthProviderStatus,
    pub ttl_label: String,
    pub enabled: bool,
}

/// Pending Tier 2/3 Agent Handoff preview (strictly `x-owo-secret-ref://`, zero raw secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingHandoff {
    pub handoff_id: Option<String>,
    pub provider_id: String,
    pub from_profile: String,
    pub target_profile: String,
    pub session_id: String,
    pub handoff_path: String,
    pub secret_ref: String,
    pub handoff_markdown: Option<String>,
}

/// Outcome of requesting an auth profile switch inside the Auth popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSwitchOutcome {
    SwitchedImmediate {
        provider_id: String,
        profile: String,
    },
    AwaitingHandoffConfirm(PendingHandoff),
}

/// Keyboard-focusable item inside the Auth Popover (`Cmd+U`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthFocusItem {
    Profile(String),
    HandoffConfirm,
    HandoffCancel,
    Relogin,
    SimulateExpired,
    Configure,
}

/// State for the strictly 3-item Variant `#16` top bar and its popovers.
#[derive(Debug, Clone)]
pub struct TopBarState {
    pub auth_popover_open: bool,
    pub palette_popover_open: bool,
    pub active_auth_provider_id: String,
    pub auth_providers: Vec<AuthProviderSummary>,
    pub auth_online: bool,
    pub auth_live_rpc: bool,
    pub live_mode: bool,
    pub pending_handoff: Option<PendingHandoff>,
    pub auth_focused_idx: Option<usize>,
    pub palette_focused_idx: Option<usize>,
    pub system_attention: FleetAttention,
    /// True while macOS `PreventUserIdleDisplaySleep` is actively holding the display awake.
    pub display_awake_active: bool,
    /// Instance-scoped unified biome descriptors (Biome #1 Minimal + loaded pixel/custom packs).
    available_biomes: Vec<PaletteDescriptor>,
    /// Instance-scoped Biome #1 color scheme presets (5 canonical + validated user palettes).
    available_color_schemes: Vec<owo_packs::ColorSchemePreset>,
}

impl Default for TopBarState {
    fn default() -> Self {
        Self::empty_live()
    }
}

impl TopBarState {
    /// Creates the default Variant `#16` top bar seeded with all 6 enabled fleet auth providers
    /// matching `prototype-16.html` (`GH`, `AWS` expiring `14m`, `TS`, `AGY`, `Claude`, `Codex`).
    #[must_use]
    pub fn default_boring() -> Self {
        Self {
            auth_popover_open: false,
            palette_popover_open: false,
            active_auth_provider_id: "aws".into(),
            auth_providers: vec![
                AuthProviderSummary {
                    id: "gh".into(),
                    label: "GH".into(),
                    description: "GitHub CLI & SSH signing".into(),
                    tier: 1,
                    profile: "personal".into(),
                    profiles: vec!["personal".into(), "work".into(), "oss".into()],
                    status: AuthProviderStatus::Fresh,
                    ttl_label: "28d".into(),
                    enabled: true,
                },
                AuthProviderSummary {
                    id: "aws".into(),
                    label: "AWS".into(),
                    description: "AWS SSO / STS session".into(),
                    tier: 1,
                    profile: "prod".into(),
                    profiles: vec!["prod".into(), "staging".into(), "sandbox".into()],
                    status: AuthProviderStatus::Expiring,
                    ttl_label: "14m".into(),
                    enabled: true,
                },
                AuthProviderSummary {
                    id: "tailscale".into(),
                    label: "TS".into(),
                    description: "Tailscale mesh identity".into(),
                    tier: 1,
                    profile: "personal".into(),
                    profiles: vec!["personal".into(), "corp-tailnet".into()],
                    status: AuthProviderStatus::Fresh,
                    ttl_label: "180d".into(),
                    enabled: true,
                },
                AuthProviderSummary {
                    id: "agy".into(),
                    label: "AGY".into(),
                    description: "Antigravity agent OAuth".into(),
                    tier: 2,
                    profile: "work".into(),
                    profiles: vec!["work".into(), "personal".into()],
                    status: AuthProviderStatus::Fresh,
                    ttl_label: "6h".into(),
                    enabled: true,
                },
                AuthProviderSummary {
                    id: "claude".into(),
                    label: "Claude".into(),
                    description: "Claude Code CLI session".into(),
                    tier: 2,
                    profile: "personal".into(),
                    profiles: vec!["personal".into(), "team-pro".into()],
                    status: AuthProviderStatus::Fresh,
                    ttl_label: "4h".into(),
                    enabled: true,
                },
                AuthProviderSummary {
                    id: "codex".into(),
                    label: "Codex".into(),
                    description: "OpenAI Codex CLI token".into(),
                    tier: 2,
                    profile: "ok".into(),
                    profiles: vec!["ok".into(), "work-api".into()],
                    status: AuthProviderStatus::Fresh,
                    ttl_label: "5h".into(),
                    enabled: true,
                },
            ],
            auth_online: true,
            auth_live_rpc: false,
            live_mode: false,
            pending_handoff: None,
            auth_focused_idx: None,
            palette_focused_idx: None,
            system_attention: FleetAttention::Ok,
            display_awake_active: false,
            available_biomes: PaletteRegistry::new()
                .all_biomes()
                .into_iter()
                .cloned()
                .collect(),
            available_color_schemes: owo_packs::builtin_color_schemes().to_vec(),
        }
    }

    /// Creates a truthful empty live top bar (`OwO-Workshop/owo-core-v2#95`) with zero fake
    /// AWS/GH/TS/Claude providers until `owo-authd` reports real configured profiles.
    #[must_use]
    pub fn empty_live() -> Self {
        Self {
            auth_popover_open: false,
            palette_popover_open: false,
            active_auth_provider_id: String::new(),
            auth_providers: Vec::new(),
            auth_online: false,
            auth_live_rpc: false,
            live_mode: true,
            pending_handoff: None,
            auth_focused_idx: None,
            palette_focused_idx: None,
            system_attention: FleetAttention::Ok,
            display_awake_active: false,
            available_biomes: PaletteRegistry::new()
                .all_biomes()
                .into_iter()
                .cloned()
                .collect(),
            available_color_schemes: owo_packs::builtin_color_schemes().to_vec(),
        }
    }

    /// Syncs the instance-scoped unified biome and Biome #1 color scheme lists from [`PaletteRegistry`].
    pub fn sync_biomes(&mut self, registry: &PaletteRegistry) {
        let list = registry.all_biomes();
        let same = self.available_biomes.len() == list.len()
            && self
                .available_biomes
                .iter()
                .zip(list.iter())
                .all(|(a, b)| a == *b);
        if !same {
            self.available_biomes = list.into_iter().cloned().collect();
            if self
                .palette_focused_idx
                .is_some_and(|i| i >= self.available_biomes.len())
            {
                self.palette_focused_idx = None;
            }
        }
        let schemes = registry.color_schemes();
        if self.available_color_schemes != schemes {
            self.available_color_schemes = schemes.to_vec();
        }
    }

    /// Returns the Biome #1 color schemes currently visible in the Top Bar picker.
    #[must_use]
    pub fn available_color_schemes(&self) -> &[owo_packs::ColorSchemePreset] {
        &self.available_color_schemes
    }

    /// Returns the unified biomes currently visible in the Top Bar picker.
    #[must_use]
    pub fn available_biomes(&self) -> &[PaletteDescriptor] {
        &self.available_biomes
    }

    /// Replaces the live fleet auth provider list from `owo-authd` `auth.list`.
    pub fn apply_live_auth_providers(&mut self, providers: Vec<AuthProviderSummary>, online: bool) {
        self.auth_online = online;
        if online {
            self.auth_live_rpc = true;
        }
        self.auth_providers = providers;
        if !self
            .auth_providers
            .iter()
            .any(|p| p.id == self.active_auth_provider_id)
        {
            self.active_auth_provider_id = self
                .auth_providers
                .iter()
                .find(|p| p.enabled && p.status != AuthProviderStatus::Fresh)
                .or_else(|| self.auth_providers.iter().find(|p| p.enabled))
                .map(|p| p.id.clone())
                .unwrap_or_default();
        }
    }

    /// Returns the strictly 3 top-level Variant `#16` top bar items.
    #[must_use]
    pub const fn items(&self) -> [TopBarItemKind; TOP_BAR_ITEM_COUNT] {
        [
            TopBarItemKind::MuxBadge,
            TopBarItemKind::AuthTile,
            TopBarItemKind::PalettePicker,
        ]
    }

    #[must_use]
    pub fn enabled_auth_providers(&self) -> Vec<&AuthProviderSummary> {
        self.auth_providers.iter().filter(|p| p.enabled).collect()
    }

    /// Aggregate auth status following `prototype-16.html` (`unconfigured` when 0 enabled,
    /// else `needs_login` > `expiring` > `fresh`).
    #[must_use]
    pub fn auth_summary_status(&self) -> AuthProviderStatus {
        let enabled = self.enabled_auth_providers();
        if enabled.is_empty() {
            AuthProviderStatus::Unconfigured
        } else if enabled
            .iter()
            .any(|p| p.status == AuthProviderStatus::NeedsLogin)
        {
            AuthProviderStatus::NeedsLogin
        } else if enabled.iter().any(|p| {
            matches!(
                p.status,
                AuthProviderStatus::Expiring | AuthProviderStatus::Switching
            )
        }) {
            AuthProviderStatus::Expiring
        } else {
            AuthProviderStatus::Fresh
        }
    }

    /// Returns `(fresh_count, total_enabled_count)` for the `26px` Auth tile readout.
    #[must_use]
    pub fn fresh_auth_counts(&self) -> (usize, usize) {
        let enabled = self.enabled_auth_providers();
        let fresh = enabled
            .iter()
            .filter(|p| p.status == AuthProviderStatus::Fresh)
            .count();
        (fresh, enabled.len())
    }

    pub fn toggle_auth_popover(&mut self) {
        self.auth_popover_open = !self.auth_popover_open;
        if self.auth_popover_open {
            self.palette_popover_open = false;
            // Focus the first enabled provider needing attention (e.g. expiring AWS), else keep active.
            if let Some(attention_id) = self
                .auth_providers
                .iter()
                .find(|p| p.enabled && p.status != AuthProviderStatus::Fresh)
                .map(|p| p.id.clone())
            {
                self.active_auth_provider_id = attention_id;
            } else if !self
                .auth_providers
                .iter()
                .any(|p| p.enabled && p.id == self.active_auth_provider_id)
            {
                if let Some(first_id) = self
                    .auth_providers
                    .iter()
                    .find(|p| p.enabled)
                    .map(|p| p.id.clone())
                {
                    self.active_auth_provider_id = first_id;
                }
            }
        }
    }

    pub fn toggle_palette_popover(&mut self) {
        self.palette_popover_open = !self.palette_popover_open;
        if self.palette_popover_open {
            self.auth_popover_open = false;
        }
    }

    pub fn close_popovers(&mut self) {
        self.auth_popover_open = false;
        self.palette_popover_open = false;
        self.auth_focused_idx = None;
        self.palette_focused_idx = None;
    }

    pub fn select_auth_provider(&mut self, id: &str) -> bool {
        if self.auth_providers.iter().any(|p| p.id == id && p.enabled) {
            self.active_auth_provider_id = id.to_owned();
            if self.auth_focused_idx.is_some() {
                self.auth_focused_idx = Some(0);
            }
            true
        } else {
            false
        }
    }

    /// Steps across enabled auth provider tabs (`GH`..`Codex`) and focuses the first profile row.
    pub fn cycle_auth_provider(&mut self, delta: isize) -> Option<String> {
        let enabled_ids: Vec<String> = self
            .auth_providers
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.id.clone())
            .collect();
        if enabled_ids.is_empty() {
            return None;
        }
        let cur = enabled_ids
            .iter()
            .position(|id| id == &self.active_auth_provider_id)
            .unwrap_or(0) as isize;
        let next_id =
            enabled_ids[(cur + delta).rem_euclid(enabled_ids.len() as isize) as usize].clone();
        self.active_auth_provider_id = next_id.clone();
        self.auth_focused_idx = Some(0);
        Some(next_id)
    }

    /// Ordered keyboard-focusable items inside the currently active Auth Popover provider view.
    #[must_use]
    pub fn auth_focusable_items(&self) -> Vec<AuthFocusItem> {
        let mut items = Vec::new();
        if let Some(prov) = self
            .auth_providers
            .iter()
            .find(|p| p.id == self.active_auth_provider_id)
        {
            for prof in &prov.profiles {
                items.push(AuthFocusItem::Profile(prof.clone()));
            }
            if self
                .pending_handoff
                .as_ref()
                .is_some_and(|h| h.provider_id == prov.id)
            {
                items.push(AuthFocusItem::HandoffConfirm);
                items.push(AuthFocusItem::HandoffCancel);
            }
        }
        items.push(AuthFocusItem::Relogin);
        if !self.live_mode {
            items.push(AuthFocusItem::SimulateExpired);
        }
        items.push(AuthFocusItem::Configure);
        items
    }

    /// Moves keyboard focus inside the Auth Popover by `delta` (wrapping).
    pub fn step_auth_focus(&mut self, delta: isize) -> Option<usize> {
        let len = self.auth_focusable_items().len();
        if len == 0 {
            self.auth_focused_idx = None;
            return None;
        }
        let next = match self.auth_focused_idx {
            Some(cur) => ((cur as isize + delta).rem_euclid(len as isize)) as usize,
            None => {
                if delta < 0 {
                    len - 1
                } else {
                    0
                }
            }
        };
        self.auth_focused_idx = Some(next);
        Some(next)
    }

    /// Returns the currently keyboard-focused item inside the Auth Popover.
    #[must_use]
    pub fn focused_auth_item(&self) -> Option<AuthFocusItem> {
        let items = self.auth_focusable_items();
        let idx = self.auth_focused_idx.unwrap_or(0);
        items.get(idx).cloned()
    }

    /// Moves keyboard focus inside the unified Biome Popover grid by `delta` (wrapping).
    pub fn step_palette_focus(&mut self, current_id: &str, delta: isize) -> usize {
        let options = &self.available_biomes;
        if options.is_empty() {
            self.palette_focused_idx = None;
            return 0;
        }
        let base = self
            .palette_focused_idx
            .unwrap_or_else(|| options.iter().position(|o| o.id == current_id).unwrap_or(0));
        let next = ((base as isize + delta).rem_euclid(options.len() as isize)) as usize;
        self.palette_focused_idx = Some(next);
        next
    }

    /// Returns the biome ID currently keyboard-focused in the unified Biome Popover.
    #[must_use]
    pub fn focused_palette_id(&self) -> Option<String> {
        let idx = self.palette_focused_idx?;
        self.available_biomes.get(idx).map(|o| o.id.clone())
    }

    /// Marks `provider_id` fresh with refreshed TTL and clears any matching pending handoff.
    pub fn relogin_provider(&mut self, provider_id: &str) -> bool {
        let Some(prov) = self.auth_providers.iter_mut().find(|p| p.id == provider_id) else {
            return false;
        };
        prov.status = AuthProviderStatus::Fresh;
        prov.ttl_label = if prov.tier == 1 {
            "28d".to_owned()
        } else {
            "6h".to_owned()
        };
        if self
            .pending_handoff
            .as_ref()
            .is_some_and(|h| h.provider_id == provider_id)
        {
            self.pending_handoff = None;
        }
        true
    }

    /// Marks the currently selected auth provider fresh (`Re-Login` popover action).
    pub fn relogin_active_provider(&mut self) -> bool {
        let id = self.active_auth_provider_id.clone();
        self.relogin_provider(&id)
    }

    /// Marks `provider_id` expired (`NeedsLogin`, `TTL: expired`) to test degraded fleet status.
    /// Disabled in live workspace mode (`self.live_mode == true`).
    pub fn simulate_expired_provider(&mut self, provider_id: &str) -> bool {
        if self.live_mode {
            return false;
        }
        let Some(prov) = self.auth_providers.iter_mut().find(|p| p.id == provider_id) else {
            return false;
        };
        prov.status = AuthProviderStatus::NeedsLogin;
        prov.ttl_label = "expired".to_owned();
        true
    }

    /// Marks the currently selected auth provider expired (`Simulate Expired` popover action).
    pub fn simulate_expired_active_provider(&mut self) -> bool {
        let id = self.active_auth_provider_id.clone();
        self.simulate_expired_provider(&id)
    }

    /// Requests a profile switch: Tier 1 switches instantaneously; Tier 2/3 stages an
    /// Agent Handoff preview using `x-owo-secret-ref://` when `require_confirm == true`.
    pub fn request_profile_switch(
        &mut self,
        provider_id: &str,
        target_profile: &str,
        session_id: &str,
        require_confirm: bool,
    ) -> Result<AuthSwitchOutcome, String> {
        let prov = self
            .auth_providers
            .iter_mut()
            .find(|p| p.id == provider_id)
            .ok_or_else(|| format!("unknown auth provider '{provider_id}'"))?;
        if !prov.profiles.iter().any(|p| p == target_profile) {
            return Err(format!(
                "unknown profile '{target_profile}' for provider '{provider_id}'"
            ));
        }
        if prov.tier == 1 || !require_confirm {
            prov.profile = target_profile.to_owned();
            prov.status = AuthProviderStatus::Fresh;
            prov.ttl_label = if provider_id == "aws" {
                "4h".to_owned()
            } else if prov.tier == 1 {
                "30d".to_owned()
            } else {
                "6h".to_owned()
            };
            self.pending_handoff = None;
            return Ok(AuthSwitchOutcome::SwitchedImmediate {
                provider_id: provider_id.to_owned(),
                profile: target_profile.to_owned(),
            });
        }
        let handoff = PendingHandoff {
            handoff_id: None,
            provider_id: provider_id.to_owned(),
            from_profile: prov.profile.clone(),
            target_profile: target_profile.to_owned(),
            session_id: session_id.to_owned(),
            handoff_path: format!("<scratch>/handoff-{session_id}.md"),
            secret_ref: format!("x-owo-secret-ref://{provider_id}/{target_profile}"),
            handoff_markdown: None,
        };
        self.pending_handoff = Some(handoff.clone());
        Ok(AuthSwitchOutcome::AwaitingHandoffConfirm(handoff))
    }

    /// Marks `provider_id` as actively switching while an `auth.switch` / `auth.switch_confirm`
    /// RPC is in flight to `owo-authd`.
    pub fn mark_provider_switching(&mut self, provider_id: &str) -> bool {
        let Some(prov) = self.auth_providers.iter_mut().find(|p| p.id == provider_id) else {
            return false;
        };
        prov.status = AuthProviderStatus::Switching;
        true
    }

    /// Applies a server-issued Tier 2/3 [`PendingHandoff`] returned by `owo-authd`.
    pub fn apply_auth_handoff_from_authd(&mut self, handoff: PendingHandoff) {
        self.pending_handoff = Some(handoff);
    }

    pub fn confirm_pending_handoff(&mut self) -> Option<String> {
        let handoff = self.pending_handoff.take()?;
        let prov = self
            .auth_providers
            .iter_mut()
            .find(|p| p.id == handoff.provider_id)?;
        prov.profile = handoff.target_profile.clone();
        prov.status = AuthProviderStatus::Fresh;
        prov.ttl_label = "6h".to_owned();
        Some(handoff.target_profile)
    }

    pub fn cancel_pending_handoff(&mut self) {
        self.pending_handoff = None;
    }

    /// Appends Variant `#16` `46px` `.v16-topbar.v16-frame` quads, `PxIcon` sprites, `0xProto`
    /// text runs, and layout-invariant interactive hit rects at `Z_PANEL`.
    #[expect(
        clippy::too_many_arguments,
        reason = "Public Variant #16 top bar scene-builder signature fixed by ticket #62"
    )]
    pub fn append_top_bar_scene(
        &self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        if !x.is_finite()
            || !y.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || width <= 0.0
            || height <= 0.0
        {
            return;
        }
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let pill_radius = if is_pixel { 0.0 } else { 5.0 };

        // Outer `.v16-topbar.v16-frame` using `t.border` (#634d39 in Ancient Temple), `#120d0a`
        // outer outline, TL/BR inset bevels & shadows in pixel chrome; clean 1px border in minimal.
        let bar_rect = Rect::new(x, y, width, height);
        let mut bar_quad = SceneQuad::v16_frame_for_biome(
            "top_bar",
            bar_rect,
            t.panel,
            t.border,
            &theme.palette_id,
            is_pixel,
        )
        .with_z_layer(Z_PANEL);
        bar_quad.kind = "chrome".to_owned();
        scene.push_quad(bar_quad);
        let has_underlay = is_pixel && has_top_bar_underlay(theme.biome_art());
        if is_pixel {
            append_biome_frame_texture(scene, theme.biome_art(), bar_rect, Z_PANEL);
            if has_underlay {
                append_top_bar_underlay(scene, theme.biome_art(), bar_rect, Z_PANEL);
            }
        }
        // When the loaded biome pack declares top-bar underlay ornaments (e.g. PCB traces),
        // elevate interactive top-bar controls one sub-layer above them so buttons sit cleanly in front.
        let ctrl_z = if has_underlay { Z_PANEL + 1 } else { Z_PANEL };

        let item_h = AUTH_PILL_HEIGHT.min(height);
        let item_y = y + ((height - item_h) * 0.5).floor().max(0.0);
        let pad_x = 16.0_f64.min((width * 0.05).max(4.0));

        // Item 1: Brand tile (`top_bar_brand`, 26px tall, PxIcon::Brand + bold 12px "OwO MUX")
        let brand_x = x + pad_x;
        let brand_w = BRAND_TILE_WIDTH.min((width - pad_x * 2.0).max(24.0));
        scene.push_quad(
            SceneQuad::new(
                "top_bar_brand",
                "top_bar_item",
                brand_x,
                item_y,
                brand_w,
                item_h,
                t.panel_2,
            )
            .with_border(t.border_hi, if is_pixel { 2.0 } else { 1.0 })
            .with_radius(pill_radius)
            .with_z_layer(ctrl_z),
        );
        let brand_dot_color = match self.system_attention {
            FleetAttention::Ok => t.accent,
            FleetAttention::Warning => t.warn,
            FleetAttention::Critical => t.err,
        };
        if is_pixel {
            let dot_glow = match self.system_attention {
                FleetAttention::Ok => t.glow,
                FleetAttention::Warning => ColorRgba::rgba(t.warn.r, t.warn.g, t.warn.b, 96),
                FleetAttention::Critical => ColorRgba::rgba(t.err.r, t.err.g, t.err.b, 112),
            };
            if dot_glow.a > 0 {
                scene.push_quad(
                    SceneQuad::new(
                        "top_bar_brand_dot_glow",
                        "decoration",
                        brand_x + 6.0,
                        item_y + (item_h - 14.0) * 0.5,
                        14.0,
                        14.0,
                        dot_glow,
                    )
                    .with_z_layer(ctrl_z),
                );
            }
            push_px_icon(
                scene,
                "top_bar_brand_icon",
                PxIcon::Brand,
                Rect::new(brand_x + 7.0, item_y + (item_h - 12.0) * 0.5, 12.0, 12.0),
                Some(brand_dot_color),
                ctrl_z,
            );
        } else {
            scene.push_quad(
                SceneQuad::new(
                    "top_bar_brand_dot",
                    "decoration",
                    brand_x + 9.0,
                    item_y + (item_h - 8.0) * 0.5,
                    8.0,
                    8.0,
                    brand_dot_color,
                )
                .with_z_layer(ctrl_z),
            );
        }
        push_text(
            scene,
            "top_bar_brand_text",
            Rect::new(
                brand_x + 22.0,
                item_y + (item_h - 16.0) * 0.5,
                (brand_w - 28.0).max(8.0),
                16.0,
            ),
            "OwO MUX",
            12.0,
            true,
            t.text,
            TextAlign::Left,
            ctrl_z,
        );
        push_hit(
            hit_rects,
            "top_bar_brand",
            "top_bar_item",
            brand_x,
            item_y,
            brand_w,
            item_h,
        );

        // Item 2: Quiet Auth tile (`top_bar_auth`, 26px tall, 1px border over rgba(0,0,0,0.30) in Fun)
        let auth_x = brand_x + brand_w + 8.0;
        let auth_w = AUTH_TILE_WIDTH.min((x + width - pad_x - auth_x).max(0.0));
        let auth_status = self.auth_summary_status();
        let lamp_color = auth_status.lamp_color(theme);
        let (fresh, total) = self.fresh_auth_counts();
        let auth_bg = if self.auth_popover_open || !is_pixel {
            t.panel_2
        } else {
            ColorRgba::rgba(0, 0, 0, 77)
        };
        let auth_border = if self.auth_popover_open {
            t.accent
        } else {
            t.border
        };
        scene.push_quad(
            SceneQuad::new(
                "top_bar_auth",
                "top_bar_item",
                auth_x,
                item_y,
                auth_w,
                item_h,
                auth_bg,
            )
            .with_border(auth_border, 1.0)
            .with_radius(pill_radius)
            .with_z_layer(ctrl_z),
        );
        if auth_w >= 20.0 {
            let lamp_y = item_y + (item_h - 7.0) * 0.5;
            if is_pixel && auth_status != AuthProviderStatus::Unconfigured {
                scene.push_quad(
                    SceneQuad::new(
                        "top_bar_auth_lamp_glow",
                        "decoration",
                        auth_x + 6.0,
                        lamp_y - 2.0,
                        11.0,
                        11.0,
                        with_alpha(lamp_color, 64),
                    )
                    .with_z_layer(ctrl_z),
                );
            }
            scene.push_quad(
                SceneQuad::new(
                    "top_bar_auth_lamp",
                    "decoration",
                    auth_x + 8.0,
                    lamp_y,
                    7.0,
                    7.0,
                    lamp_color,
                )
                .with_radius(if is_pixel { 0.0 } else { 3.5 })
                .with_z_layer(ctrl_z),
            );
        }
        if auth_w >= 34.0 {
            push_text(
                scene,
                "top_bar_auth_shape",
                Rect::new(auth_x + 17.0, item_y + (item_h - 15.0) * 0.5, 11.0, 15.0),
                auth_status.accessible_shape(),
                10.0,
                true,
                lamp_color,
                TextAlign::Center,
                ctrl_z,
            );
        }
        if auth_w >= 64.0 {
            push_text(
                scene,
                "top_bar_auth_label",
                Rect::new(auth_x + 29.0, item_y + (item_h - 15.0) * 0.5, 32.0, 15.0),
                "Auth",
                10.5,
                true,
                if self.auth_popover_open {
                    t.accent
                } else {
                    t.text
                },
                TextAlign::Left,
                ctrl_z,
            );
        }
        if auth_w >= 82.0 {
            let count_txt = if total == 0 {
                "--".to_owned()
            } else {
                format!("{fresh}/{total}")
            };
            push_text(
                scene,
                "top_bar_auth_count",
                Rect::new(
                    auth_x + 58.0,
                    item_y + (item_h - 14.0) * 0.5,
                    (auth_w - 66.0).max(14.0),
                    14.0,
                ),
                count_txt,
                9.5,
                false,
                t.muted,
                TextAlign::Right,
                ctrl_z,
            );
        }
        push_hit(
            hit_rects,
            "top_bar_auth",
            "top_bar_item",
            auth_x,
            item_y,
            auth_w,
            item_h,
        );

        // Item 3: Right Biome/Palette stepper (`< | icon + short label + chev-down | >`)
        // Strictly layout-invariant across Fun and Boring (`CHARTER.md` §9).
        let step_gap = 2.0;
        let min_left = auth_x + auth_w + 10.0;
        let right_edge = x + width - pad_x;
        let avail_ctrl = (right_edge - min_left).max(0.0);
        let max_picker_w = (avail_ctrl - STEP_BUTTON_WIDTH * 2.0 - step_gap * 2.0).max(24.0);
        let picker_w = PICKER_TRIGGER_WIDTH.min(max_picker_w);
        let next_x = (right_edge - STEP_BUTTON_WIDTH).max(x + pad_x);
        let picker_x = (next_x - step_gap - picker_w).max(x + pad_x);
        let prev_x = (picker_x - step_gap - STEP_BUTTON_WIDTH).max(x + pad_x);

        // Subtle crisp display-awake indicator (decoration only: preserves TOP_BAR_ITEM_COUNT == 3
        // and Fun/Boring canonical_rects identity; Figma 5:61 0px Fun / 2px max Boring, zero 50%).
        if self.display_awake_active {
            const AWAKE_W: f64 = 64.0;
            const AWAKE_H: f64 = 20.0;
            let awake_x = (prev_x - AWAKE_W - 8.0).floor();
            if awake_x >= min_left {
                let awake_y = y + ((height - AWAKE_H) * 0.5).floor().max(0.0);
                let awake_bg = if is_pixel {
                    ColorRgba::rgba(0, 0, 0, 77)
                } else {
                    t.panel_2
                };
                scene.push_quad(
                    SceneQuad::new(
                        "top_bar_display_awake",
                        "decoration",
                        awake_x,
                        awake_y,
                        AWAKE_W,
                        AWAKE_H,
                        awake_bg,
                    )
                    .with_border(with_alpha(t.accent, 178), 1.0)
                    .with_radius(if is_pixel { 0.0 } else { 2.0 })
                    .with_z_layer(ctrl_z),
                );
                // Strictly 0px square lamp per Figma 5:61 (ZERO border-radius: 50%).
                scene.push_quad(
                    SceneQuad::new(
                        "top_bar_display_awake_lamp",
                        "decoration",
                        awake_x + 7.0,
                        awake_y + ((AWAKE_H - 6.0) * 0.5).floor(),
                        6.0,
                        6.0,
                        t.accent,
                    )
                    .with_radius(0.0)
                    .with_z_layer(ctrl_z),
                );
                push_text(
                    scene,
                    "top_bar_display_awake_text",
                    Rect::new(awake_x + 17.0, awake_y + 3.0, 42.0, 14.0),
                    "AWAKE",
                    9.5,
                    true,
                    t.accent,
                    TextAlign::Left,
                    ctrl_z,
                );
            }
        }

        let biomes = &self.available_biomes;
        let idx = biomes
            .iter()
            .position(|b| b.id == theme.palette_id)
            .map_or(1, |i| i + 1);
        let picker_label = format!("{} ({idx}/{})", theme.short_label, biomes.len().max(1));
        let step_bg = if is_pixel {
            ColorRgba::rgba(0, 0, 0, 89)
        } else {
            t.panel_2
        };

        // `<` step button (`24x26`, `PxIcon::ChevronLeft` in Fun, crisp glyph in Boring)
        scene.push_quad(
            SceneQuad::new(
                "top_bar_palette_prev",
                "top_bar_item",
                prev_x,
                item_y,
                STEP_BUTTON_WIDTH,
                item_h,
                step_bg,
            )
            .with_border(t.border, 2.0)
            .with_z_layer(ctrl_z),
        );
        if is_pixel {
            push_px_icon(
                scene,
                "top_bar_palette_prev_icon",
                PxIcon::ChevronLeft,
                Rect::new(prev_x + 7.5, item_y + (item_h - 9.0) * 0.5, 9.0, 9.0),
                Some(t.muted),
                ctrl_z,
            );
        } else {
            push_text(
                scene,
                "top_bar_palette_prev_text",
                Rect::new(
                    prev_x,
                    item_y + (item_h - 16.0) * 0.5,
                    STEP_BUTTON_WIDTH,
                    16.0,
                ),
                "<",
                11.0,
                true,
                t.muted,
                TextAlign::Center,
                ctrl_z,
            );
        }
        push_hit(
            hit_rects,
            "top_bar_palette_prev",
            "top_bar_item",
            prev_x,
            item_y,
            STEP_BUTTON_WIDTH,
            item_h,
        );

        // Main picker button (`26px` tall, `2px` accent border, square corners in both modes)
        scene.push_quad(
            SceneQuad::new(
                "top_bar_palette_picker",
                "top_bar_item",
                picker_x,
                item_y,
                picker_w,
                item_h,
                t.panel_2,
            )
            .with_border(t.accent, 2.0)
            .with_z_layer(ctrl_z),
        );
        let label_offset_x = if is_pixel {
            push_px_icon(
                scene,
                "top_bar_palette_icon",
                PxIcon::for_biome(&theme.palette_id),
                Rect::new(picker_x + 8.0, item_y + (item_h - 12.0) * 0.5, 12.0, 12.0),
                None,
                ctrl_z,
            );
            25.0
        } else {
            scene.push_quad(
                SceneQuad::new(
                    "top_bar_palette_swatch",
                    "decoration",
                    picker_x + 9.0,
                    item_y + (item_h - 8.0) * 0.5,
                    8.0,
                    8.0,
                    t.swatch,
                )
                .with_border(ColorRgba::rgba(255, 255, 255, 102), 1.0)
                .with_z_layer(ctrl_z),
            );
            23.0
        };
        push_text(
            scene,
            "top_bar_palette_label",
            Rect::new(
                picker_x + label_offset_x,
                item_y + (item_h - 16.0) * 0.5,
                (picker_w - label_offset_x - 19.0).max(16.0),
                16.0,
            ),
            picker_label,
            11.0,
            true,
            t.text,
            TextAlign::Left,
            ctrl_z,
        );
        if is_pixel {
            push_px_icon(
                scene,
                "top_bar_palette_caret_icon",
                PxIcon::ChevronDown,
                Rect::new(
                    picker_x + picker_w - 16.0,
                    item_y + (item_h - 8.0) * 0.5,
                    8.0,
                    8.0,
                ),
                Some(t.muted),
                ctrl_z,
            );
        } else {
            push_text(
                scene,
                "top_bar_palette_caret",
                Rect::new(
                    picker_x + picker_w - 18.0,
                    item_y + (item_h - 16.0) * 0.5,
                    12.0,
                    16.0,
                ),
                "▾",
                10.0,
                true,
                t.muted,
                TextAlign::Center,
                ctrl_z,
            );
        }
        push_hit(
            hit_rects,
            "top_bar_palette_picker",
            "top_bar_item",
            picker_x,
            item_y,
            picker_w,
            item_h,
        );

        // `>` step button (`24x26`, `PxIcon::ChevronRight` in Fun, crisp glyph in Boring)
        scene.push_quad(
            SceneQuad::new(
                "top_bar_palette_next",
                "top_bar_item",
                next_x,
                item_y,
                STEP_BUTTON_WIDTH,
                item_h,
                step_bg,
            )
            .with_border(t.border, 2.0)
            .with_z_layer(ctrl_z),
        );
        if is_pixel {
            push_px_icon(
                scene,
                "top_bar_palette_next_icon",
                PxIcon::ChevronRight,
                Rect::new(next_x + 7.5, item_y + (item_h - 9.0) * 0.5, 9.0, 9.0),
                Some(t.muted),
                ctrl_z,
            );
        } else {
            push_text(
                scene,
                "top_bar_palette_next_text",
                Rect::new(
                    next_x,
                    item_y + (item_h - 16.0) * 0.5,
                    STEP_BUTTON_WIDTH,
                    16.0,
                ),
                ">",
                11.0,
                true,
                t.muted,
                TextAlign::Center,
                ctrl_z,
            );
        }
        push_hit(
            hit_rects,
            "top_bar_palette_next",
            "top_bar_item",
            next_x,
            item_y,
            STEP_BUTTON_WIDTH,
            item_h,
        );
    }

    /// Appends active Auth (`Cmd+U`) or Palette/Biome popover scene primitives at `Z_POPOVER`.
    #[expect(
        clippy::too_many_arguments,
        reason = "Public Variant #16 popover scene-builder signature fixed by ticket #62"
    )]
    pub fn append_popover_scene(
        &self,
        x: f64,
        y: f64,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        if (!self.auth_popover_open && !self.palette_popover_open)
            || !x.is_finite()
            || !y.is_finite()
            || !viewport_w.is_finite()
            || !viewport_h.is_finite()
            || viewport_w <= 0.0
            || viewport_h <= 0.0
        {
            return;
        }
        let viewport = ViewportRect {
            x,
            y,
            w: viewport_w,
            h: viewport_h,
        };
        if self.auth_popover_open {
            self.append_auth_popover_scene(viewport, theme, scene, hit_rects);
        }
        if self.palette_popover_open {
            self.append_palette_popover_scene(viewport, theme, scene, hit_rects);
        }
    }

    fn append_auth_popover_scene(
        &self,
        viewport: ViewportRect,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let (x, y, viewport_w, viewport_h) = (viewport.x, viewport.y, viewport.w, viewport.h);
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let light = is_light_theme(theme);
        let primary_fg = if light {
            ColorRgba::rgb(255, 255, 255)
        } else {
            t.bg
        };
        let chip_inactive_bg = if light {
            t.panel_2
        } else {
            ColorRgba::rgba(0, 0, 0, 72)
        };
        let row_inactive_bg = if light {
            t.panel_2
        } else {
            ColorRgba::rgba(0, 0, 0, 61)
        };
        let pill_bg = if light {
            t.panel_2
        } else {
            ColorRgba::rgba(0, 0, 0, 97)
        };

        let pop_w = 400.0_f64.min((viewport_w - 16.0).max(80.0)).min(viewport_w);
        let inner_w = (pop_w - 20.0).max(40.0);

        let enabled = self.enabled_auth_providers();
        let providers: Vec<&AuthProviderSummary> = if enabled.is_empty() {
            self.auth_providers.iter().collect()
        } else {
            enabled
        };
        let active_prov = providers
            .iter()
            .copied()
            .find(|p| p.id == self.active_auth_provider_id)
            .or_else(|| providers.first().copied());

        // Pack provider tabs as content-hugging flex-wrap chips so all 6 default providers
        // fit cleanly on a single row (`15-popover-auth.png`) while >6 wrap neatly without capping.
        let tab_gap = 5.0;
        let tab_h = 24.0;
        let tab_rows = layout_auth_tab_rows(&providers, inner_w, tab_gap);
        let tabs_h =
            (tab_rows.len() as f64) * tab_h + ((tab_rows.len().saturating_sub(1)) as f64) * 4.0;

        let profiles_count = active_prov.map_or(0, |p| p.profiles.len());
        let row_h = 28.0;
        let row_gap = 5.0;
        let profiles_h =
            (profiles_count as f64) * row_h + ((profiles_count.saturating_sub(1)) as f64) * row_gap;
        let pending = active_prov.and_then(|p| {
            self.pending_handoff
                .as_ref()
                .filter(|h| h.provider_id == p.id)
        });
        let handoff_h = if pending.is_some() { 148.0 } else { 0.0 };
        let pop_h = (10.0
            + 22.0
            + 8.0
            + tabs_h
            + 7.0
            + 8.0
            + 22.0
            + 20.0
            + profiles_h
            + if pending.is_some() {
                8.0 + handoff_h
            } else {
                0.0
            }
            + 12.0
            + 26.0
            + 10.0)
            .min((viewport_h - 16.0).max(120.0))
            .min(viewport_h);

        let pad_x = 16.0_f64.min((viewport_w * 0.05).max(4.0));
        let auth_anchor_x = x + pad_x + BRAND_TILE_WIDTH + 8.0;
        let min_x = x + 8.0_f64.min((viewport_w - pop_w).max(0.0));
        let max_x = (x + viewport_w - pop_w - 8.0).max(x);
        let pop_x = auth_anchor_x.clamp(min_x, max_x);
        let min_y = y + 6.0_f64.min((viewport_h - pop_h).max(0.0));
        let max_y = (y + viewport_h - pop_h - 8.0).max(y);
        let pop_y = (y + 6.0).clamp(min_y, max_y);
        let foot_y = pop_y + pop_h - 36.0;
        let body_limit_y = foot_y - 8.0;

        scene.push_quad(popover_frame_quad(
            "auth_popover",
            Rect::new(pop_x, pop_y, pop_w, pop_h),
            theme,
            is_pixel,
        ));

        let mut cy = pop_y + 10.0;
        let lx = pop_x + 10.0;
        let (fresh, total) = self.fresh_auth_counts();

        // Header: "FLEET AUTH · 5/6 FRESH" or truthful empty header when unconfigured
        let auth_hdr_title = if total == 0 {
            "FLEET AUTH · NO AUTH CONFIGURED".to_owned()
        } else {
            format!("FLEET AUTH · {fresh}/{total} FRESH")
        };
        push_text(
            scene,
            "auth_popover_title",
            Rect::new(lx, cy + 2.0, (inner_w - 40.0).max(20.0), 16.0),
            auth_hdr_title,
            10.0,
            true,
            t.muted,
            TextAlign::Left,
            Z_POPOVER,
        );
        let kbd_w = 30.0;
        let kbd_x = lx + inner_w - kbd_w;
        scene.push_quad(
            SceneQuad::new(
                "auth_popover_shortcut",
                "decoration",
                kbd_x,
                cy,
                kbd_w,
                18.0,
                pill_bg,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_POPOVER),
        );
        if is_pixel {
            push_px_icon(
                scene,
                "auth_popover_shortcut_cmd",
                PxIcon::Cmd,
                Rect::new(kbd_x + 5.0, cy + 4.5, 9.0, 9.0),
                Some(t.muted),
                Z_POPOVER,
            );
            push_text(
                scene,
                "auth_popover_shortcut_text",
                Rect::new(kbd_x + 15.0, cy + 2.5, 11.0, 13.0),
                "U",
                9.5,
                true,
                t.muted,
                TextAlign::Center,
                Z_POPOVER,
            );
        } else {
            push_text(
                scene,
                "auth_popover_shortcut_text",
                Rect::new(kbd_x, cy + 2.5, kbd_w, 13.0),
                "⌘U",
                9.0,
                true,
                t.muted,
                TextAlign::Center,
                Z_POPOVER,
            );
        }
        cy += 22.0;
        scene.push_quad(
            SceneQuad::new(
                "auth_popover_hdr_div",
                "decoration",
                lx,
                cy,
                inner_w,
                1.0,
                t.border,
            )
            .with_z_layer(Z_POPOVER),
        );
        cy += 7.0;

        // Content-hugging provider pill tabs (`✓ GH`, `! AWS`, `✓ TS`, `✓ AGY`, `✓ Claude`, `✓ Codex`)
        for (row_idx, row) in tab_rows.iter().enumerate() {
            if cy + tab_h > body_limit_y {
                break;
            }
            let mut tx = lx;
            for &(prov, tab_w) in row {
                let is_active = active_prov.is_some_and(|a| a.id == prov.id);
                let tab_id = format!("auth_tab_{}", prov.id);
                scene.push_quad(
                    SceneQuad::new(
                        &tab_id,
                        "popover_item",
                        tx,
                        cy,
                        tab_w,
                        tab_h,
                        if is_active {
                            t.panel_2
                        } else {
                            chip_inactive_bg
                        },
                    )
                    .with_border(if is_active { t.accent } else { t.border }, 1.0)
                    .with_z_layer(Z_POPOVER),
                );
                let lamp = prov.status.lamp_color(theme);
                push_text(
                    scene,
                    format!("{tab_id}_shape"),
                    Rect::new(tx + 5.0, cy + 5.0, 10.0, 14.0),
                    prov.status.accessible_shape(),
                    9.5,
                    true,
                    lamp,
                    TextAlign::Center,
                    Z_POPOVER,
                );
                push_text(
                    scene,
                    format!("{tab_id}_label"),
                    Rect::new(tx + 17.0, cy + 5.0, (tab_w - 22.0).max(12.0), 14.0),
                    &prov.label,
                    9.5,
                    true,
                    if is_active { t.text } else { t.muted },
                    TextAlign::Left,
                    Z_POPOVER,
                );
                push_hit(hit_rects, tab_id, "popover_item", tx, cy, tab_w, tab_h);
                tx += tab_w + tab_gap;
            }
            cy += tab_h;
            if row_idx + 1 < tab_rows.len() {
                cy += 4.0;
            }
        }

        if cy + 7.0 <= body_limit_y {
            cy += 6.0;
            scene.push_quad(
                SceneQuad::new(
                    "auth_popover_tabs_div",
                    "decoration",
                    lx,
                    cy,
                    inner_w,
                    1.0,
                    t.border,
                )
                .with_z_layer(Z_POPOVER),
            );
            cy += 8.0;
        }

        if let Some(prov) = active_prov {
            let focused_item = self.auth_focused_idx.and_then(|idx| {
                let items = self.auth_focusable_items();
                items.get(idx).cloned()
            });
            // Selected provider detail strip (`AWS · AWS SSO / STS session` + `TIER 1 INSTANT` badge)
            if cy + 20.0 <= body_limit_y {
                let tier_text = if prov.tier == 1 {
                    "TIER 1 INSTANT".to_owned()
                } else {
                    format!("TIER {} HANDOFF", prov.tier)
                };
                let tier_w =
                    ((tier_text.len() as f64) * 5.9 + 14.0).clamp(82.0, (inner_w * 0.42).max(82.0));
                let desc_budget = (inner_w - tier_w - 8.0).max(40.0);
                let label_w = ((prov.label.chars().count() as f64) * 6.1 + 3.0)
                    .min((desc_budget * 0.45).max(20.0));
                push_text(
                    scene,
                    "auth_prov_label",
                    Rect::new(lx, cy + 1.0, label_w, 16.0),
                    &prov.label,
                    10.0,
                    true,
                    t.text,
                    TextAlign::Left,
                    Z_POPOVER,
                );
                let desc_w = (desc_budget - label_w - 2.0).max(16.0);
                push_text(
                    scene,
                    "auth_prov_desc",
                    Rect::new(lx + label_w + 2.0, cy + 1.0, desc_w, 16.0),
                    format!("· {}", prov.description),
                    10.0,
                    false,
                    t.muted,
                    TextAlign::Left,
                    Z_POPOVER,
                );
                scene.push_quad(
                    SceneQuad::new(
                        "auth_prov_tier_pill",
                        "decoration",
                        lx + inner_w - tier_w,
                        cy,
                        tier_w,
                        18.0,
                        pill_bg,
                    )
                    .with_border(t.border, 1.0)
                    .with_z_layer(Z_POPOVER),
                );
                push_text(
                    scene,
                    "auth_prov_tier_text",
                    Rect::new(lx + inner_w - tier_w, cy + 2.5, tier_w, 13.0),
                    tier_text,
                    8.5,
                    true,
                    t.muted,
                    TextAlign::Center,
                    Z_POPOVER,
                );
                cy += 22.0;
            }

            // Status & TTL line (`Status: ! expiring` | `TTL: 14m`)
            if cy + 16.0 <= body_limit_y {
                let status_color = prov.status.lamp_color(theme);
                let ttl_w = 82.0_f64.min((inner_w * 0.35).max(36.0));
                let prefix_w = 43.0_f64.min((inner_w - ttl_w - 24.0).max(16.0));
                push_text(
                    scene,
                    "auth_prov_status_label",
                    Rect::new(lx, cy, prefix_w, 14.0),
                    "Status:",
                    10.0,
                    false,
                    t.muted,
                    TextAlign::Left,
                    Z_POPOVER,
                );
                push_text(
                    scene,
                    "auth_prov_status",
                    Rect::new(
                        lx + prefix_w + 2.0,
                        cy,
                        (inner_w - prefix_w - ttl_w - 6.0).max(20.0),
                        14.0,
                    ),
                    format!(
                        "{} {}",
                        prov.status.accessible_shape(),
                        auth_status_slug(prov.status)
                    ),
                    10.0,
                    true,
                    status_color,
                    TextAlign::Left,
                    Z_POPOVER,
                );
                push_text(
                    scene,
                    "auth_prov_ttl",
                    Rect::new(lx + inner_w - ttl_w, cy, ttl_w, 14.0),
                    format!("TTL: {}", prov.ttl_label),
                    10.0,
                    false,
                    t.muted,
                    TextAlign::Right,
                    Z_POPOVER,
                );
                cy += 20.0;
            }

            // Clickable profile rows (`ACTIVE` / `ZERO-RESTART` / `PREP HANDOFF`)
            for prof in &prov.profiles {
                if cy + row_h > body_limit_y {
                    break;
                }
                let is_cur = prof == &prov.profile;
                let is_kb = focused_item
                    .as_ref()
                    .is_some_and(|it| matches!(it, AuthFocusItem::Profile(p) if p == prof));
                let prof_id = format!("auth_profile_{}_{}", prov.id, prof);
                let action_tag = if is_cur {
                    "ACTIVE"
                } else if prov.tier == 1 {
                    "ZERO-RESTART"
                } else {
                    "PREP HANDOFF"
                };
                if is_kb {
                    scene.push_quad(
                        SceneQuad::new(
                            format!("{prof_id}_kb_glow"),
                            "glow",
                            lx - 2.0,
                            cy - 2.0,
                            inner_w + 4.0,
                            row_h + 4.0,
                            t.glow,
                        )
                        .with_z_layer(Z_POPOVER),
                    );
                }
                scene.push_quad(
                    SceneQuad::new(
                        &prof_id,
                        "popover_item",
                        lx,
                        cy,
                        inner_w,
                        row_h,
                        if is_cur || is_kb {
                            t.panel_2
                        } else {
                            row_inactive_bg
                        },
                    )
                    .with_border(
                        if is_cur || is_kb { t.accent } else { t.border },
                        if is_kb { 2.0 } else { 1.0 },
                    )
                    .with_z_layer(Z_POPOVER),
                );
                let tag_w = 98.0_f64.min((inner_w * 0.45).max(32.0));
                push_text(
                    scene,
                    format!("{prof_id}_name"),
                    Rect::new(lx + 9.0, cy + 7.0, (inner_w - tag_w - 20.0).max(16.0), 14.0),
                    prof,
                    11.0,
                    true,
                    t.text,
                    TextAlign::Left,
                    Z_POPOVER,
                );
                push_text(
                    scene,
                    format!("{prof_id}_tag"),
                    Rect::new(lx + inner_w - tag_w - 9.0, cy + 8.0, tag_w, 12.0),
                    action_tag,
                    9.0,
                    true,
                    t.muted,
                    TextAlign::Right,
                    Z_POPOVER,
                );
                push_hit(hit_rects, prof_id, "popover_item", lx, cy, inner_w, row_h);
                cy += row_h + row_gap;
            }

            // Tier 2/3 pending handoff markdown preview box
            if let Some(handoff) = pending {
                if cy + 148.0 <= body_limit_y {
                    cy += 3.0;
                    scene.push_quad(
                        SceneQuad::new(
                            "auth_handoff_box",
                            "decoration",
                            lx,
                            cy,
                            inner_w,
                            144.0,
                            t.surface,
                        )
                        .with_border(t.warn, 1.0)
                        .with_z_layer(Z_POPOVER),
                    );
                    let hdr_w = 180.0_f64.min((inner_w * 0.55).max(40.0));
                    let path_x = lx + hdr_w + 10.0;
                    let path_w = (lx + inner_w - 8.0 - path_x).max(16.0);
                    push_text(
                        scene,
                        "auth_handoff_hdr",
                        Rect::new(lx + 8.0, cy + 6.0, hdr_w, 14.0),
                        "Agent Handoff Markdown",
                        10.0,
                        true,
                        t.warn,
                        TextAlign::Left,
                        Z_POPOVER,
                    );
                    push_text(
                        scene,
                        "auth_handoff_path",
                        Rect::new(path_x, cy + 6.0, path_w, 14.0),
                        &handoff.handoff_path,
                        9.0,
                        false,
                        t.muted,
                        TextAlign::Right,
                        Z_POPOVER,
                    );

                    let pre_y = cy + 24.0;
                    scene.push_quad(
                        SceneQuad::new(
                            "auth_handoff_pre",
                            "decoration",
                            lx + 8.0,
                            pre_y,
                            (inner_w - 16.0).max(20.0),
                            84.0,
                            t.term_bg,
                        )
                        .with_border(t.border, 1.0)
                        .with_z_layer(Z_POPOVER),
                    );
                    let lines: Vec<String> = match handoff
                        .handoff_markdown
                        .as_deref()
                        .filter(|md| !md.trim().is_empty())
                    {
                        Some(md) => md
                            .lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .take(5)
                            .map(|l| l.chars().take(64).collect())
                            .collect(),
                        None => vec![
                            "# Agent Auth Handoff".to_owned(),
                            format!("session: {}", handoff.session_id),
                            format!(
                                "provider: {} ({} -> {})",
                                handoff.provider_id, handoff.from_profile, handoff.target_profile
                            ),
                            format!("tier: {} (clean context handoff)", prov.tier),
                            format!("secret_ref: {}", handoff.secret_ref),
                        ],
                    };
                    for (l_idx, line) in lines.iter().enumerate() {
                        push_text(
                            scene,
                            format!("auth_handoff_line_{l_idx}"),
                            Rect::new(
                                lx + 14.0,
                                pre_y + 5.0 + (l_idx as f64) * 15.0,
                                (inner_w - 28.0).max(16.0),
                                14.0,
                            ),
                            line,
                            9.0,
                            false,
                            t.muted,
                            TextAlign::Left,
                            Z_POPOVER,
                        );
                    }

                    let btn_y = cy + 114.0;
                    let avail_btns = (inner_w - 16.0).max(40.0);
                    let confirm_w = 186.0_f64.min((avail_btns * 0.68).max(24.0));
                    let cancel_w = 72.0_f64.min((avail_btns - confirm_w - 6.0).max(16.0));
                    let confirm_x = lx + inner_w - 8.0 - confirm_w;
                    let cancel_x = (confirm_x - 6.0 - cancel_w).max(lx + 8.0);
                    let cancel_kb = focused_item == Some(AuthFocusItem::HandoffCancel);
                    let confirm_kb = focused_item == Some(AuthFocusItem::HandoffConfirm);
                    if cancel_kb {
                        scene.push_quad(
                            SceneQuad::new(
                                "auth_handoff_cancel_kb_glow",
                                "glow",
                                cancel_x - 2.0,
                                btn_y - 2.0,
                                cancel_w + 4.0,
                                26.0,
                                t.glow,
                            )
                            .with_z_layer(Z_POPOVER),
                        );
                    }
                    scene.push_quad(
                        SceneQuad::new(
                            "auth_handoff_cancel",
                            "popover_item",
                            cancel_x,
                            btn_y,
                            cancel_w,
                            22.0,
                            t.panel_2,
                        )
                        .with_border(
                            if cancel_kb { t.accent } else { t.border },
                            if cancel_kb { 2.0 } else { 1.0 },
                        )
                        .with_z_layer(Z_POPOVER),
                    );
                    push_text(
                        scene,
                        "auth_handoff_cancel_text",
                        Rect::new(cancel_x, btn_y + 4.0, cancel_w, 14.0),
                        "Cancel",
                        10.0,
                        true,
                        t.text,
                        TextAlign::Center,
                        Z_POPOVER,
                    );
                    push_hit(
                        hit_rects,
                        "auth_handoff_cancel",
                        "popover_item",
                        cancel_x,
                        btn_y,
                        cancel_w,
                        22.0,
                    );

                    if confirm_kb {
                        scene.push_quad(
                            SceneQuad::new(
                                "auth_handoff_confirm_kb_glow",
                                "glow",
                                confirm_x - 2.0,
                                btn_y - 2.0,
                                confirm_w + 4.0,
                                26.0,
                                t.glow,
                            )
                            .with_z_layer(Z_POPOVER),
                        );
                    }
                    scene.push_quad(
                        SceneQuad::new(
                            "auth_handoff_confirm",
                            "popover_item",
                            confirm_x,
                            btn_y,
                            confirm_w,
                            22.0,
                            t.accent,
                        )
                        .with_border(t.accent, if confirm_kb { 2.0 } else { 1.0 })
                        .with_z_layer(Z_POPOVER),
                    );
                    push_text(
                        scene,
                        "auth_handoff_confirm_text",
                        Rect::new(confirm_x, btn_y + 4.0, confirm_w, 14.0),
                        "Confirm Switch & Handoff",
                        10.0,
                        true,
                        primary_fg,
                        TextAlign::Center,
                        Z_POPOVER,
                    );
                    push_hit(
                        hit_rects,
                        "auth_handoff_confirm",
                        "popover_item",
                        confirm_x,
                        btn_y,
                        confirm_w,
                        22.0,
                    );
                }
            }
        } else if cy + 36.0 <= body_limit_y {
            push_text(
                scene,
                "auth_popover_empty_title",
                Rect::new(lx, cy + 2.0, inner_w, 16.0),
                "No auth configured",
                10.5,
                true,
                t.text,
                TextAlign::Left,
                Z_POPOVER,
            );
            let sub = if self.auth_online {
                "Configure fleet profiles via owo auth or Settings."
            } else {
                "owo-authd offline — start owo-authd to manage fleet auth."
            };
            push_text(
                scene,
                "auth_popover_empty_sub",
                Rect::new(lx, cy + 20.0, inner_w, 14.0),
                sub,
                9.5,
                false,
                t.muted,
                TextAlign::Left,
                Z_POPOVER,
            );
        }

        // Bottom 3 action buttons (`Re-Login` amber filled, `Simulate Expired`, `Configure...`)
        scene.push_quad(
            SceneQuad::new(
                "auth_popover_ftr_div",
                "decoration",
                lx,
                foot_y - 7.0,
                inner_w,
                1.0,
                t.border,
            )
            .with_z_layer(Z_POPOVER),
        );
        struct FooterBtn {
            id: &'static str,
            label: &'static str,
            primary: bool,
            focus: AuthFocusItem,
            x: f64,
            w: f64,
        }
        let btn_h = 26.0;
        let footer_items = if self.live_mode {
            let rects = layout_auth_footer_buttons_two(lx, inner_w);
            vec![
                FooterBtn {
                    id: "auth_action_relogin",
                    label: "Re-Login",
                    primary: true,
                    focus: AuthFocusItem::Relogin,
                    x: rects[0].0,
                    w: rects[0].1,
                },
                FooterBtn {
                    id: "auth_action_configure",
                    label: "Configure...",
                    primary: false,
                    focus: AuthFocusItem::Configure,
                    x: rects[1].0,
                    w: rects[1].1,
                },
            ]
        } else {
            let rects = layout_auth_footer_buttons(lx, inner_w);
            vec![
                FooterBtn {
                    id: "auth_action_relogin",
                    label: "Re-Login",
                    primary: true,
                    focus: AuthFocusItem::Relogin,
                    x: rects[0].0,
                    w: rects[0].1,
                },
                FooterBtn {
                    id: "auth_action_expire",
                    label: "Simulate Expired",
                    primary: false,
                    focus: AuthFocusItem::SimulateExpired,
                    x: rects[1].0,
                    w: rects[1].1,
                },
                FooterBtn {
                    id: "auth_action_configure",
                    label: "Configure...",
                    primary: false,
                    focus: AuthFocusItem::Configure,
                    x: rects[2].0,
                    w: rects[2].1,
                },
            ]
        };
        let focused_footer = self.auth_focused_idx.and_then(|idx| {
            let items = self.auth_focusable_items();
            items.get(idx).cloned()
        });
        for btn in &footer_items {
            let (id, label, primary, bx, bw) = (btn.id, btn.label, btn.primary, btn.x, btn.w);
            let is_kb = focused_footer.as_ref() == Some(&btn.focus);
            if is_kb {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{id}_kb_glow"),
                        "glow",
                        bx - 2.0,
                        foot_y - 2.0,
                        bw + 4.0,
                        btn_h + 4.0,
                        t.glow,
                    )
                    .with_z_layer(Z_POPOVER),
                );
            }
            scene.push_quad(
                SceneQuad::new(
                    id,
                    "popover_item",
                    bx,
                    foot_y,
                    bw,
                    btn_h,
                    if primary { t.accent } else { chip_inactive_bg },
                )
                .with_border(if primary || is_kb { t.accent } else { t.border }, 2.0)
                .with_z_layer(Z_POPOVER),
            );
            push_text(
                scene,
                format!("{id}_text"),
                Rect::new(bx, foot_y + 6.0, bw, 14.0),
                label,
                10.0,
                true,
                if primary { primary_fg } else { t.text },
                TextAlign::Center,
                Z_POPOVER,
            );
            push_hit(hit_rects, id, "popover_item", bx, foot_y, bw, btn_h);
        }
    }

    fn append_palette_popover_scene(
        &self,
        viewport: ViewportRect,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let (x, y, viewport_w, viewport_h) = (viewport.x, viewport.y, viewport.w, viewport.h);
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let light = is_light_theme(theme);
        let options = &self.available_biomes;
        let minimal_opt = options
            .iter()
            .enumerate()
            .find(|(_, o)| o.id == owo_packs::DEFAULT_BIOME_ID);
        let other_opts: Vec<(usize, &PaletteDescriptor)> = options
            .iter()
            .enumerate()
            .filter(|(_, o)| o.id != owo_packs::DEFAULT_BIOME_ID)
            .collect();

        // Exact 374px `.v16-popover` width (`10px pad + 174px col + 6px gap + 174px col + 10px pad`)
        let pop_w = 374.0_f64.min((viewport_w - 16.0).max(80.0)).min(viewport_w);
        let pad = 10.0;
        let inner_w = (pop_w - pad * 2.0).max(40.0);
        let featured_h = if minimal_opt.is_some() { 68.0 } else { 0.0 };
        let card_h = 44.0;
        let card_gap = 6.0;
        let other_rows = other_opts.len().div_ceil(2);
        let other_h = if other_rows > 0 {
            (other_rows as f64) * card_h + ((other_rows - 1) as f64) * card_gap
        } else {
            0.0
        };
        let sep_gap = if minimal_opt.is_some() && other_rows > 0 {
            card_gap
        } else {
            0.0
        };
        let pop_h = (38.0 + featured_h + sep_gap + other_h + 10.0)
            .min((viewport_h - 16.0).max(96.0))
            .min(viewport_h);
        let pop_x = (x + viewport_w - pop_w - 16.0).max(x);
        let max_y = (y + viewport_h - pop_h - 8.0).max(y);
        let pop_y = (y + 6.0).min(max_y);

        scene.push_quad(popover_frame_quad(
            "palette_popover",
            Rect::new(pop_x, pop_y, pop_w, pop_h),
            theme,
            is_pixel,
        ));

        let lx = pop_x + pad;
        let header_title = "BIOMES";
        let biome_word = if options.len() == 1 {
            "BIOME"
        } else {
            "BIOMES"
        };
        let header_sub = format!("{} {biome_word}", options.len());
        push_text(
            scene,
            "palette_popover_hdr",
            Rect::new(lx, pop_y + 9.0, inner_w * 0.45, 14.0),
            header_title,
            10.0,
            true,
            t.muted,
            TextAlign::Left,
            Z_POPOVER,
        );
        push_text(
            scene,
            "palette_popover_sub",
            Rect::new(lx + inner_w * 0.35, pop_y + 9.0, inner_w * 0.65, 14.0),
            header_sub,
            10.0,
            true,
            t.muted,
            TextAlign::Right,
            Z_POPOVER,
        );
        scene.push_quad(
            SceneQuad::new(
                "palette_popover_div",
                "decoration",
                lx,
                pop_y + 27.0,
                inner_w,
                1.0,
                t.border,
            )
            .with_z_layer(Z_POPOVER),
        );

        let inactive_card_bg = if light {
            t.panel_2
        } else {
            ColorRgba::rgba(0, 0, 0, 87)
        };
        let mut cursor_y = pop_y + 34.0;

        // Biome #1 (`minimal`): featured full-width card with inline preset swatches + `Custom…` button.
        if let Some((min_idx, min_opt)) = minimal_opt {
            let is_active = theme.palette_id == owo_packs::DEFAULT_BIOME_ID;
            let is_kb = self.palette_focused_idx == Some(min_idx);
            let opt_id = format!("palette_opt_{}", min_opt.id);
            if is_kb {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{opt_id}_kb_glow"),
                        "glow",
                        lx - 2.0,
                        cursor_y - 2.0,
                        inner_w + 4.0,
                        featured_h + 4.0,
                        t.glow,
                    )
                    .with_z_layer(Z_POPOVER),
                );
            }
            scene.push_quad(
                SceneQuad::new(
                    &opt_id,
                    "popover_item",
                    lx,
                    cursor_y,
                    inner_w,
                    featured_h,
                    if is_active || is_kb {
                        t.panel_2
                    } else {
                        inactive_card_bg
                    },
                )
                .with_border(
                    if is_active || is_kb {
                        t.accent
                    } else {
                        t.border
                    },
                    2.0,
                )
                .with_z_layer(Z_POPOVER),
            );
            scene.push_quad(
                SceneQuad::new(
                    format!("{opt_id}_swatch"),
                    "decoration",
                    lx + 8.0,
                    cursor_y + 9.0,
                    8.0,
                    8.0,
                    if is_active {
                        t.swatch
                    } else {
                        min_opt.tokens.swatch
                    },
                )
                .with_border(ColorRgba::rgba(255, 255, 255, 102), 1.0)
                .with_z_layer(Z_POPOVER),
            );
            let active_scheme_label = if is_active {
                format!("Minimal · {}", theme.label)
            } else {
                "Minimal · Classic".to_owned()
            };
            push_text(
                scene,
                format!("{opt_id}_label"),
                Rect::new(lx + 22.0, cursor_y + 6.0, (inner_w - 116.0).max(40.0), 15.0),
                active_scheme_label,
                11.0,
                true,
                t.text,
                TextAlign::Left,
                Z_POPOVER,
            );
            push_text(
                scene,
                format!("{opt_id}_tag"),
                Rect::new(lx + inner_w - 92.0, cursor_y + 7.0, 84.0, 13.0),
                "METRICS STRIP",
                8.5,
                true,
                t.muted,
                TextAlign::Right,
                Z_POPOVER,
            );
            // Clickable top area selects Biome #1 directly; bottom row hosts scheme swatches + Custom.
            push_hit(
                hit_rects,
                opt_id,
                "popover_item",
                lx,
                cursor_y,
                inner_w,
                32.0,
            );

            let swatch_y = cursor_y + 38.0;
            let swatch_size = 18.0;
            let swatch_gap = 6.0;
            let mut sx = lx + 8.0;
            let custom_btn_w = 68.0;
            let max_swatch_x = lx + inner_w - custom_btn_w - 12.0;
            let active_scheme_id = theme
                .color_scheme
                .as_deref()
                .unwrap_or(owo_packs::DEFAULT_COLOR_SCHEME_ID);

            for scheme in &self.available_color_schemes {
                if sx + swatch_size > max_swatch_x {
                    break;
                }
                let scheme_hit_id = format!("palette_scheme_{}", scheme.id);
                let is_cur_scheme =
                    is_active && active_scheme_id.eq_ignore_ascii_case(&scheme.id);
                let sw_bg = ColorRgba::rgba(
                    scheme.palette.bg.r,
                    scheme.palette.bg.g,
                    scheme.palette.bg.b,
                    scheme.palette.bg.a,
                );
                let sw_acc = ColorRgba::rgba(
                    scheme.palette.accent.r,
                    scheme.palette.accent.g,
                    scheme.palette.accent.b,
                    scheme.palette.accent.a,
                );
                scene.push_quad(
                    SceneQuad::new(
                        &scheme_hit_id,
                        "popover_item",
                        sx,
                        swatch_y,
                        swatch_size,
                        swatch_size,
                        sw_bg,
                    )
                    .with_border(
                        if is_cur_scheme { t.accent } else { t.border_hi },
                        if is_cur_scheme { 2.0 } else { 1.0 },
                    )
                    .with_z_layer(Z_POPOVER),
                );
                // Crisp 8x8 square accent dot inside each swatch (0px radius per Figma 5:61).
                scene.push_quad(
                    SceneQuad::new(
                        format!("{scheme_hit_id}_dot"),
                        "decoration",
                        sx + 5.0,
                        swatch_y + 5.0,
                        8.0,
                        8.0,
                        sw_acc,
                    )
                    .with_z_layer(Z_POPOVER),
                );
                push_hit(
                    hit_rects,
                    scheme_hit_id,
                    "popover_item",
                    sx,
                    swatch_y,
                    swatch_size,
                    swatch_size,
                );
                sx += swatch_size + swatch_gap;
            }

            // `Custom…` pill button opening Settings -> Build Your Own Color Scheme builder.
            let cust_x = lx + inner_w - custom_btn_w - 8.0;
            let is_custom_active =
                is_active && active_scheme_id.eq_ignore_ascii_case(owo_packs::CUSTOM_COLOR_SCHEME_ID);
            scene.push_quad(
                SceneQuad::new(
                    "palette_scheme_customize",
                    "popover_item",
                    cust_x,
                    swatch_y,
                    custom_btn_w,
                    swatch_size,
                    if is_custom_active {
                        t.accent
                    } else {
                        t.term_bg
                    },
                )
                .with_border(
                    if is_custom_active {
                        t.accent
                    } else {
                        t.border_hi
                    },
                    1.0,
                )
                .with_z_layer(Z_POPOVER),
            );
            push_text(
                scene,
                "palette_scheme_customize_lbl",
                Rect::new(cust_x + 2.0, swatch_y + 3.0, custom_btn_w - 4.0, 12.0),
                "Custom…",
                8.5,
                true,
                if is_custom_active {
                    t.term_bg
                } else {
                    t.text
                },
                TextAlign::Center,
                Z_POPOVER,
            );
            push_hit(
                hit_rects,
                "palette_scheme_customize",
                "popover_item",
                cust_x,
                swatch_y,
                custom_btn_w,
                swatch_size,
            );

            cursor_y += featured_h + sep_gap;
        }

        let col_w = ((inner_w - card_gap) * 0.5).max(20.0);
        for (grid_idx, (opt_idx, opt)) in other_opts.into_iter().enumerate() {
            let col = grid_idx % 2;
            let row = grid_idx / 2;
            let ox = lx + (col as f64) * (col_w + card_gap);
            let oy = cursor_y + (row as f64) * (card_h + card_gap);
            if oy + card_h > pop_y + pop_h - 6.0 {
                break;
            }
            let is_active = opt.id == theme.palette_id;
            let is_kb = self.palette_focused_idx == Some(opt_idx);
            let opt_id = format!("palette_opt_{}", opt.id);
            let opt_is_pixel = opt.chrome_style == ChromeStyle::Pixel;
            if is_kb {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{opt_id}_kb_glow"),
                        "glow",
                        ox - 2.0,
                        oy - 2.0,
                        col_w + 4.0,
                        card_h + 4.0,
                        t.glow,
                    )
                    .with_z_layer(Z_POPOVER),
                );
            }
            scene.push_quad(
                SceneQuad::new(
                    &opt_id,
                    "popover_item",
                    ox,
                    oy,
                    col_w,
                    card_h,
                    if is_active || is_kb {
                        t.panel_2
                    } else {
                        inactive_card_bg
                    },
                )
                .with_border(
                    if is_active || is_kb {
                        t.accent
                    } else {
                        t.border
                    },
                    2.0,
                )
                .with_z_layer(Z_POPOVER),
            );
            let title_x = if opt_is_pixel {
                push_px_icon(
                    scene,
                    &format!("{opt_id}_icon"),
                    PxIcon::for_biome(&opt.id),
                    Rect::new(ox + 8.0, oy + 7.0, 12.0, 12.0),
                    None,
                    Z_POPOVER,
                );
                ox + 26.0
            } else {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{opt_id}_swatch"),
                        "decoration",
                        ox + 8.0,
                        oy + 9.0,
                        8.0,
                        8.0,
                        opt.tokens.swatch,
                    )
                    .with_border(ColorRgba::rgba(255, 255, 255, 102), 1.0)
                    .with_z_layer(Z_POPOVER),
                );
                ox + 22.0
            };
            push_text(
                scene,
                format!("{opt_id}_label"),
                Rect::new(
                    title_x,
                    oy + 6.0,
                    (ox + col_w - title_x - 6.0).max(16.0),
                    15.0,
                ),
                &opt.label,
                11.0,
                true,
                t.text,
                TextAlign::Left,
                Z_POPOVER,
            );
            let style_badge = if opt.show_habitat {
                "HABITAT"
            } else {
                "CLASSIC"
            };
            push_text(
                scene,
                format!("{opt_id}_tag"),
                Rect::new(ox + 8.0, oy + 24.0, (col_w - 16.0).max(16.0), 13.0),
                format!("{style_badge} · {}", opt.tag),
                9.0,
                false,
                t.muted,
                TextAlign::Left,
                Z_POPOVER,
            );
            push_hit(hit_rects, opt_id, "popover_item", ox, oy, col_w, card_h);
        }
    }
}

#[derive(Clone, Copy)]
struct ViewportRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

fn popover_frame_quad(id: &str, rect: Rect, theme: &ResolvedTheme, is_pixel: bool) -> SceneQuad {
    let t = &theme.tokens;
    let mut frame = SceneQuad::v16_frame_for_biome(
        id,
        rect,
        t.panel,
        t.border_hi,
        &theme.palette_id,
        is_pixel,
    )
    .with_z_layer(Z_POPOVER);
    frame.kind = "popover".to_owned();
    if is_pixel {
        frame.with_shadow(6.0, 6.0, 184)
    } else {
        frame
            .with_border(t.border_hi, 2.0)
            .with_soft_shadow(32.0, ColorRgba::rgba(0, 0, 0, 92))
            .with_shadow(0.0, 4.0, 72)
    }
}

fn layout_auth_tab_rows<'a>(
    providers: &[&'a AuthProviderSummary],
    inner_w: f64,
    gap: f64,
) -> Vec<Vec<(&'a AuthProviderSummary, f64)>> {
    let mut rows: Vec<Vec<(&'a AuthProviderSummary, f64)>> = Vec::new();
    let mut cur_row: Vec<(&'a AuthProviderSummary, f64)> = Vec::new();
    let mut cur_w = 0.0_f64;

    for &prov in providers {
        let chip_w = (24.0 + (prov.label.chars().count() as f64) * 6.4)
            .round()
            .clamp(36.0, inner_w.max(36.0));
        let next_w = if cur_row.is_empty() {
            chip_w
        } else {
            cur_w + gap + chip_w
        };
        if !cur_row.is_empty() && next_w > inner_w + 0.5 {
            rows.push(cur_row);
            cur_row = vec![(prov, chip_w)];
            cur_w = chip_w;
        } else {
            cur_row.push((prov, chip_w));
            cur_w = next_w;
        }
    }
    if !cur_row.is_empty() {
        rows.push(cur_row);
    }
    rows
}

fn layout_auth_footer_buttons(lx: f64, inner_w: f64) -> [(f64, f64); 3] {
    let preferred = [76.0_f64, 124.0_f64, 96.0_f64];
    let min_gap = 6.0;
    let total_pref = preferred[0] + preferred[1] + preferred[2] + min_gap * 2.0;
    if inner_w >= total_pref {
        let free = inner_w - (preferred[0] + preferred[1] + preferred[2]);
        let left_gap = (free * 0.5).floor();
        let x0 = lx;
        let x1 = x0 + preferred[0] + left_gap;
        let x2 = lx + inner_w - preferred[2];
        [(x0, preferred[0]), (x1, preferred[1]), (x2, preferred[2])]
    } else {
        let bw = ((inner_w - min_gap * 2.0) / 3.0).max(16.0);
        [
            (lx, bw),
            (lx + bw + min_gap, bw),
            (lx + (bw + min_gap) * 2.0, bw),
        ]
    }
}

fn layout_auth_footer_buttons_two(lx: f64, inner_w: f64) -> [(f64, f64); 2] {
    let preferred = [84.0_f64, 96.0_f64];
    let min_gap = 6.0;
    if inner_w >= preferred[0] + preferred[1] + min_gap {
        [
            (lx, preferred[0]),
            (lx + inner_w - preferred[1], preferred[1]),
        ]
    } else {
        let bw = ((inner_w - min_gap) * 0.5).max(16.0);
        [(lx, bw), (lx + bw + min_gap, bw)]
    }
}

const fn with_alpha(c: ColorRgba, alpha: u8) -> ColorRgba {
    ColorRgba::rgba(c.r, c.g, c.b, alpha)
}

const fn auth_status_slug(status: AuthProviderStatus) -> &'static str {
    match status {
        AuthProviderStatus::Fresh => "fresh",
        AuthProviderStatus::Expiring => "expiring",
        AuthProviderStatus::Switching => "switching",
        AuthProviderStatus::NeedsLogin => "needs_login",
        AuthProviderStatus::Unconfigured => "unconfigured",
    }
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
    reason = "Text primitive helper packs explicit SceneText geometry, style, and z-layer"
)]
fn push_text(
    scene: &mut RenderScene,
    id: impl Into<String>,
    rect: Rect,
    text: impl Into<String>,
    font_size: f64,
    bold: bool,
    color: ColorRgba,
    align: TextAlign,
    z_layer: u8,
) {
    scene.push_text(
        SceneText::new(id, rect, text, font_size, bold, color, align).with_z_layer(z_layer),
    );
}
