//! Variant `#16` strictly 3-item Top Bar (`OwO-Workshop/owo-core-v2#10`).
//!
//! Contains strictly 3 top-level items (`TOP_BAR_ITEM_COUNT == 3`):
//! 1. Clickable `OwO MUX` badge (`mux_badge`, `26px` height)
//! 2. `26px` `Auth` tile (`auth_pill`, `Cmd+U`, status lamp + accessible shape)
//! 3. Palette / biome picker (`palette_picker`, `26px` height, `<` / `>` step + popover)

use serde::{Deserialize, Serialize};

use crate::headless::{AUTH_PILL_HEIGHT, TOP_BAR_HEIGHT};
use crate::palette::{PaletteRegistry, ResolvedTheme};
use crate::render_target::{ColorRgba, SceneQuad};

/// Variant `#16` enforces strictly 3 items in the top bar.
pub const TOP_BAR_ITEM_COUNT: usize = 3;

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
}

impl AuthProviderStatus {
    /// Non-color accessible glyph matching `prototype-16.html` (`✓` / `!` / `×`).
    #[must_use]
    pub const fn accessible_shape(self) -> &'static str {
        match self {
            Self::Fresh => "✓",
            Self::Expiring | Self::Switching => "!",
            Self::NeedsLogin => "×",
        }
    }

    #[must_use]
    pub const fn lamp_color(self, theme: &ResolvedTheme) -> ColorRgba {
        match self {
            Self::Fresh => theme.tokens.ok,
            Self::Expiring | Self::Switching => theme.tokens.warn,
            Self::NeedsLogin => theme.tokens.err,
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
    pub provider_id: String,
    pub from_profile: String,
    pub target_profile: String,
    pub session_id: String,
    pub handoff_path: String,
    pub secret_ref: String,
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

/// State for the strictly 3-item Variant `#16` top bar and its popovers.
#[derive(Debug, Clone)]
pub struct TopBarState {
    pub auth_popover_open: bool,
    pub palette_popover_open: bool,
    pub active_auth_provider_id: String,
    pub auth_providers: Vec<AuthProviderSummary>,
    pub pending_handoff: Option<PendingHandoff>,
}

impl Default for TopBarState {
    fn default() -> Self {
        Self::default_boring()
    }
}

impl TopBarState {
    /// Creates the default Variant `#16` top bar seeded with metadata-only fleet auth providers.
    #[must_use]
    pub fn default_boring() -> Self {
        Self {
            auth_popover_open: false,
            palette_popover_open: false,
            active_auth_provider_id: "claude".into(),
            auth_providers: vec![
                AuthProviderSummary {
                    id: "gh".into(),
                    label: "GH".into(),
                    description: "GitHub CLI".into(),
                    tier: 1,
                    profile: "personal".into(),
                    profiles: vec!["personal".into(), "work".into()],
                    status: AuthProviderStatus::Fresh,
                    ttl_label: "28d".into(),
                    enabled: true,
                },
                AuthProviderSummary {
                    id: "aws".into(),
                    label: "AWS".into(),
                    description: "AWS SSO".into(),
                    tier: 1,
                    profile: "dev".into(),
                    profiles: vec!["dev".into(), "staging".into()],
                    status: AuthProviderStatus::Fresh,
                    ttl_label: "6h".into(),
                    enabled: true,
                },
                AuthProviderSummary {
                    id: "claude".into(),
                    label: "Claude".into(),
                    description: "Claude Code".into(),
                    tier: 2,
                    profile: "personal".into(),
                    profiles: vec!["personal".into(), "team-pro".into()],
                    status: AuthProviderStatus::Fresh,
                    ttl_label: "14d".into(),
                    enabled: true,
                },
                AuthProviderSummary {
                    id: "codex".into(),
                    label: "Codex".into(),
                    description: "Codex CLI".into(),
                    tier: 2,
                    profile: "default".into(),
                    profiles: vec!["default".into(), "work".into()],
                    status: AuthProviderStatus::Fresh,
                    ttl_label: "10d".into(),
                    enabled: true,
                },
                AuthProviderSummary {
                    id: "agy".into(),
                    label: "AGY".into(),
                    description: "Antigravity".into(),
                    tier: 3,
                    profile: "work".into(),
                    profiles: vec!["work".into(), "personal".into()],
                    status: AuthProviderStatus::Fresh,
                    ttl_label: "12h".into(),
                    enabled: true,
                },
                AuthProviderSummary {
                    id: "tailscale".into(),
                    label: "TS".into(),
                    description: "Tailscale".into(),
                    tier: 1,
                    profile: "tailnet".into(),
                    profiles: vec!["tailnet".into()],
                    status: AuthProviderStatus::Fresh,
                    ttl_label: "90d".into(),
                    enabled: false,
                },
            ],
            pending_handoff: None,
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

    /// Aggregate auth status following `prototype-16.html` (`needs_login` > `expiring` > `fresh`).
    #[must_use]
    pub fn auth_summary_status(&self) -> AuthProviderStatus {
        let enabled = self.enabled_auth_providers();
        if enabled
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
    }

    pub fn select_auth_provider(&mut self, id: &str) -> bool {
        if self.auth_providers.iter().any(|p| p.id == id && p.enabled) {
            self.active_auth_provider_id = id.to_owned();
            true
        } else {
            false
        }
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
            self.pending_handoff = None;
            return Ok(AuthSwitchOutcome::SwitchedImmediate {
                provider_id: provider_id.to_owned(),
                profile: target_profile.to_owned(),
            });
        }
        let handoff = PendingHandoff {
            provider_id: provider_id.to_owned(),
            from_profile: prov.profile.clone(),
            target_profile: target_profile.to_owned(),
            session_id: session_id.to_owned(),
            handoff_path: format!("<scratch>/handoff-{session_id}.md"),
            secret_ref: format!("x-owo-secret-ref://{provider_id}/{target_profile}"),
        };
        self.pending_handoff = Some(handoff.clone());
        Ok(AuthSwitchOutcome::AwaitingHandoffConfirm(handoff))
    }

    pub fn confirm_pending_handoff(&mut self) -> Option<String> {
        let handoff = self.pending_handoff.take()?;
        let prov = self
            .auth_providers
            .iter_mut()
            .find(|p| p.id == handoff.provider_id)?;
        prov.profile = handoff.target_profile.clone();
        prov.status = AuthProviderStatus::Fresh;
        Some(handoff.target_profile)
    }

    pub fn cancel_pending_handoff(&mut self) {
        self.pending_handoff = None;
    }

    /// Builds canonical top-bar quads (strictly 3 `top_bar_item` hit targets + internal lamps/swatches).
    #[must_use]
    pub fn build_quads(&self, width: f64, theme: &ResolvedTheme) -> Vec<SceneQuad> {
        let t = &theme.tokens;
        let item_y = ((TOP_BAR_HEIGHT - AUTH_PILL_HEIGHT) * 0.5).floor();
        let picker_w = 156.0_f64.min((width - 268.0).max(48.0));
        let picker_x = (width - picker_w - 12.0).max(256.0);
        let auth_status = self.auth_summary_status();
        let auth_border = if self.auth_popover_open {
            t.accent
        } else {
            t.border
        };

        vec![
            SceneQuad::new("top_bar", "chrome", 0.0, 0.0, width, TOP_BAR_HEIGHT, t.panel),
            SceneQuad::new(
                "top_bar_border",
                "decoration",
                0.0,
                TOP_BAR_HEIGHT - 1.0,
                width,
                1.0,
                t.border,
            ),
            // Item 1: Clickable OwO MUX badge (26px height)
            SceneQuad::new(
                "mux_badge",
                "top_bar_item",
                12.0,
                item_y,
                104.0,
                AUTH_PILL_HEIGHT,
                t.panel_2,
            ),
            SceneQuad::new(
                "mux_badge_dot",
                "decoration",
                21.0,
                item_y + 9.0,
                8.0,
                8.0,
                t.accent,
            ),
            SceneQuad::new(
                "mux_badge_label",
                "decoration",
                36.0,
                item_y + 10.0,
                68.0,
                6.0,
                t.text,
            ),
            // Item 2: Single quiet 26px Auth tile (Cmd+U) with status lamp
            SceneQuad::new(
                "auth_pill",
                "top_bar_item",
                124.0,
                item_y,
                120.0,
                AUTH_PILL_HEIGHT,
                t.panel_2,
            ),
            SceneQuad::new(
                "auth_pill_border",
                "decoration",
                124.0,
                item_y + AUTH_PILL_HEIGHT - 1.0,
                120.0,
                1.0,
                auth_border,
            ),
            SceneQuad::new(
                "auth_lamp",
                "decoration",
                134.0,
                item_y + 9.0,
                7.0,
                7.0,
                auth_status.lamp_color(theme),
            ),
            SceneQuad::new(
                "auth_pill_label",
                "decoration",
                148.0,
                item_y + 10.0,
                54.0,
                6.0,
                t.text,
            ),
            SceneQuad::new(
                "auth_pill_count",
                "decoration",
                208.0,
                item_y + 10.0,
                26.0,
                6.0,
                t.muted,
            ),
            // Item 3: Palette / biome picker (26px height)
            SceneQuad::new(
                "palette_picker",
                "top_bar_item",
                picker_x,
                item_y,
                picker_w,
                AUTH_PILL_HEIGHT,
                t.panel_2,
            ),
            SceneQuad::new(
                "palette_picker_border",
                "decoration",
                picker_x,
                item_y + AUTH_PILL_HEIGHT - 2.0,
                picker_w,
                2.0,
                t.accent,
            ),
            SceneQuad::new(
                "palette_swatch",
                "decoration",
                picker_x + 10.0,
                item_y + 9.0,
                8.0,
                8.0,
                t.swatch,
            ),
            SceneQuad::new(
                "palette_picker_label",
                "decoration",
                picker_x + 26.0,
                item_y + 10.0,
                (picker_w - 40.0).max(16.0),
                6.0,
                t.text,
            ),
        ]
    }

    /// Builds active top-bar popover quads (`auth_popover` or `palette_popover`) above main panes.
    #[must_use]
    pub fn build_popover_quads(
        &self,
        width: f64,
        theme: &ResolvedTheme,
        registry: &PaletteRegistry,
    ) -> Vec<SceneQuad> {
        let t = &theme.tokens;
        let mut quads = Vec::new();
        if self.auth_popover_open {
            let pop_w = 340.0_f64.min((width - 24.0).max(120.0));
            let pop_h = if self.pending_handoff.is_some() {
                220.0
            } else {
                164.0
            };
            let pop_x = 124.0_f64.min((width - pop_w - 12.0).max(12.0));
            let pop_y = TOP_BAR_HEIGHT + 6.0;
            quads.push(SceneQuad::new(
                "auth_popover",
                "popover",
                pop_x,
                pop_y,
                pop_w,
                pop_h,
                t.panel,
            ));
            quads.push(SceneQuad::new(
                "auth_popover_hdr",
                "decoration",
                pop_x + 2.0,
                pop_y + 2.0,
                pop_w - 4.0,
                26.0,
                t.panel_2,
            ));
            let enabled = self.enabled_auth_providers();
            for (idx, prov) in enabled.iter().take(5).enumerate() {
                let row_y = pop_y + 34.0 + (idx as f64) * 24.0;
                let bg = if prov.id == self.active_auth_provider_id {
                    t.panel_2
                } else {
                    t.surface
                };
                quads.push(SceneQuad::new(
                    format!("auth_provider_{}", prov.id),
                    "popover_item",
                    pop_x + 8.0,
                    row_y,
                    pop_w - 16.0,
                    20.0,
                    bg,
                ));
                quads.push(SceneQuad::new(
                    format!("auth_provider_lamp_{}", prov.id),
                    "decoration",
                    pop_x + 14.0,
                    row_y + 6.0,
                    7.0,
                    7.0,
                    prov.status.lamp_color(theme),
                ));
            }
        }
        if self.palette_popover_open {
            let options = match theme.mode {
                crate::DisplayMode::Boring => registry.boring_palettes(),
                crate::DisplayMode::Fun => registry.fun_biomes(),
            };
            let rows = options.len().div_ceil(2).max(1);
            let pop_w = 340.0_f64.min((width - 24.0).max(120.0));
            let pop_h = 38.0 + (rows as f64) * 34.0 + 10.0;
            let pop_x = (width - pop_w - 12.0).max(12.0);
            let pop_y = TOP_BAR_HEIGHT + 6.0;
            quads.push(SceneQuad::new(
                "palette_popover",
                "popover",
                pop_x,
                pop_y,
                pop_w,
                pop_h,
                t.panel,
            ));
            let col_w = ((pop_w - 24.0) * 0.5).max(40.0);
            for (idx, opt) in options.iter().enumerate() {
                let col = idx % 2;
                let row = idx / 2;
                let ox = pop_x + 8.0 + (col as f64) * (col_w + 8.0);
                let oy = pop_y + 36.0 + (row as f64) * 34.0;
                let is_active = opt.id == theme.palette_id;
                quads.push(SceneQuad::new(
                    format!("palette_opt_{}", opt.id),
                    "popover_item",
                    ox,
                    oy,
                    col_w,
                    28.0,
                    if is_active { t.panel_2 } else { t.surface },
                ));
                quads.push(SceneQuad::new(
                    format!("palette_opt_swatch_{}", opt.id),
                    "decoration",
                    ox + 8.0,
                    oy + 10.0,
                    8.0,
                    8.0,
                    opt.tokens.swatch,
                ));
            }
        }
        quads
    }
}
