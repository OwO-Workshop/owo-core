//! Variant `#16` strictly 3-item Top Bar (`OwO-Workshop/owo-core-v2#10`).
//!
//! Contains strictly 3 top-level items (`TOP_BAR_ITEM_COUNT == 3`):
//! 1. Clickable `OwO MUX` badge (`mux_badge`, `26px` height)
//! 2. `26px` `Auth` tile (`auth_pill`, `Cmd+U`, status lamp + accessible shape)
//! 3. Palette / biome picker (`palette_picker`, `26px` height, `<` / `>` step + popover)

use std::sync::LazyLock;

use owo_ctl::LayoutRect;
use serde::{Deserialize, Serialize};

use crate::headless::{AUTH_PILL_HEIGHT, TOP_BAR_HEIGHT};
use crate::palette::{PaletteRegistry, ResolvedTheme};
use crate::render_target::{ColorRgba, RenderScene, SceneQuad, SceneText, TextAlign};
use crate::DisplayMode;

static BUILTIN_REGISTRY: LazyLock<PaletteRegistry> = LazyLock::new(PaletteRegistry::new);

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
                    tier: 3,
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
                    tier: 2,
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
        if !width.is_finite() || width <= 0.0 {
            return Vec::new();
        }
        let t = &theme.tokens;
        let is_fun = theme.mode == DisplayMode::Fun;
        let border_w = if is_fun { t.border_px.max(2.0) } else { 1.0 };
        let pill_radius = if is_fun { 0.0 } else { 5.0 };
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
            SceneQuad::new(
                "top_bar",
                "chrome",
                0.0,
                0.0,
                width,
                TOP_BAR_HEIGHT,
                t.panel,
            )
            .with_border(t.border, border_w)
            .with_shadow(t.shadow_dx, t.shadow_dy, t.shadow_alpha),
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
            )
            .with_border(t.border_hi, border_w)
            .with_radius(pill_radius),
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
            )
            .with_border(auth_border, 1.0)
            .with_radius(pill_radius),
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
            )
            .with_border(t.accent, border_w)
            .with_radius(pill_radius),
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
        if !width.is_finite() || width <= 0.0 {
            return Vec::new();
        }
        let t = &theme.tokens;
        let shadow_alpha = if theme.mode == DisplayMode::Fun {
            184
        } else {
            92
        };
        let mut quads = Vec::new();
        if self.auth_popover_open {
            let enabled = self.enabled_auth_providers();
            let pop_w = 340.0_f64.min((width - 24.0).max(120.0));
            let rows_h = (enabled.len() as f64) * 24.0;
            let extra_h = if self.pending_handoff.is_some() {
                64.0
            } else {
                12.0
            };
            let pop_h = (40.0 + rows_h + extra_h).max(164.0);
            let pop_x = 124.0_f64.min((width - pop_w - 12.0).max(12.0));
            let pop_y = TOP_BAR_HEIGHT + 6.0;
            quads.push(
                SceneQuad::new(
                    "auth_popover",
                    "popover",
                    pop_x,
                    pop_y,
                    pop_w,
                    pop_h,
                    t.panel,
                )
                .with_border(t.border_hi, 2.0)
                .with_shadow(6.0, 6.0, shadow_alpha),
            );
            quads.push(SceneQuad::new(
                "auth_popover_hdr",
                "decoration",
                pop_x + 2.0,
                pop_y + 2.0,
                pop_w - 4.0,
                26.0,
                t.panel_2,
            ));
            for (idx, prov) in enabled.iter().enumerate() {
                let row_y = pop_y + 34.0 + (idx as f64) * 24.0;
                let is_active = prov.id == self.active_auth_provider_id;
                let bg = if is_active { t.panel_2 } else { t.surface };
                quads.push(
                    SceneQuad::new(
                        format!("auth_provider_{}", prov.id),
                        "popover_item",
                        pop_x + 8.0,
                        row_y,
                        pop_w - 16.0,
                        20.0,
                        bg,
                    )
                    .with_border(if is_active { t.accent } else { t.border }, 1.0),
                );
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
                DisplayMode::Boring => registry.boring_palettes(),
                DisplayMode::Fun => registry.fun_biomes(),
            };
            let rows = options.len().div_ceil(2).max(1);
            let pop_w = 340.0_f64.min((width - 24.0).max(120.0));
            let pop_h = 38.0 + (rows as f64) * 34.0 + 10.0;
            let pop_x = (width - pop_w - 12.0).max(12.0);
            let pop_y = TOP_BAR_HEIGHT + 6.0;
            quads.push(
                SceneQuad::new(
                    "palette_popover",
                    "popover",
                    pop_x,
                    pop_y,
                    pop_w,
                    pop_h,
                    t.panel,
                )
                .with_border(t.border_hi, 2.0)
                .with_shadow(6.0, 6.0, shadow_alpha),
            );
            let col_w = ((pop_w - 24.0) * 0.5).max(40.0);
            for (idx, opt) in options.iter().enumerate() {
                let col = idx % 2;
                let row = idx / 2;
                let ox = pop_x + 8.0 + (col as f64) * (col_w + 8.0);
                let oy = pop_y + 36.0 + (row as f64) * 34.0;
                let is_active = opt.id == theme.palette_id;
                quads.push(
                    SceneQuad::new(
                        format!("palette_opt_{}", opt.id),
                        "popover_item",
                        ox,
                        oy,
                        col_w,
                        28.0,
                        if is_active { t.panel_2 } else { t.surface },
                    )
                    .with_border(if is_active { t.accent } else { t.border }, 1.0),
                );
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

    /// Appends Variant `#16` `46px` Top Bar quads, `0xProto` text runs, and interactive hit rects.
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
        let is_fun = theme.mode == DisplayMode::Fun;
        let bar_border = if is_fun { 2.0 } else { 1.0 };
        let (sdx, sdy, sa) = if is_fun {
            (4.0, 4.0, t.shadow_alpha.max(140))
        } else {
            (0.0, 2.0, t.shadow_alpha)
        };
        let pill_radius = if is_fun { 0.0 } else { 5.0 };

        scene.push_quad(
            SceneQuad::new("top_bar", "chrome", x, y, width, height, t.panel)
                .with_border(if is_fun { t.border_hi } else { t.border }, bar_border)
                .with_shadow(sdx, sdy, sa),
        );

        let item_h = AUTH_PILL_HEIGHT.min(height);
        let item_y = y + ((height - item_h) * 0.5).floor().max(0.0);
        let pad_x = 16.0_f64.min((width * 0.05).max(4.0));

        // Item 1: OwO MUX badge (26px tall, accent dot + bold 12px "OwO MUX")
        let brand_x = x + pad_x;
        let brand_w = 104.0_f64.min((width - pad_x * 2.0).max(24.0));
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
            .with_border(t.border_hi, bar_border)
            .with_radius(pill_radius),
        );
        if is_fun && t.glow.a > 0 {
            scene.push_quad(SceneQuad::new(
                "top_bar_brand_dot_glow",
                "decoration",
                brand_x + 7.0,
                item_y + 7.0,
                12.0,
                12.0,
                t.glow,
            ));
        }
        scene.push_quad(SceneQuad::new(
            "top_bar_brand_dot",
            "decoration",
            brand_x + 9.0,
            item_y + 9.0,
            8.0,
            8.0,
            t.accent,
        ));
        push_text(
            scene,
            "top_bar_brand_text",
            brand_x + 23.0,
            item_y + 5.0,
            brand_w - 29.0,
            16.0,
            "OwO MUX",
            12.0,
            true,
            t.text,
            TextAlign::Left,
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

        // Item 2: Auth tile (26px tall, status lamp LED + shape + "Auth" + "{fresh}/{total}")
        let auth_x = brand_x + brand_w + 8.0;
        let auth_w = 114.0_f64.min((x + width - pad_x - auth_x).max(0.0));
        let auth_status = self.auth_summary_status();
        let lamp_color = auth_status.lamp_color(theme);
        let (fresh, total) = self.fresh_auth_counts();
        scene.push_quad(
            SceneQuad::new(
                "top_bar_auth",
                "top_bar_item",
                auth_x,
                item_y,
                auth_w,
                item_h,
                t.panel_2,
            )
            .with_border(
                if self.auth_popover_open {
                    t.accent
                } else {
                    t.border
                },
                bar_border,
            )
            .with_radius(pill_radius),
        );
        scene.push_quad(SceneQuad::new(
            "top_bar_auth_lamp",
            "decoration",
            auth_x + 9.0,
            item_y + 9.5,
            7.0,
            7.0,
            lamp_color,
        ));
        push_text(
            scene,
            "top_bar_auth_shape",
            auth_x + 20.0,
            item_y + 5.0,
            13.0,
            16.0,
            auth_status.accessible_shape(),
            11.0,
            true,
            lamp_color,
            TextAlign::Center,
        );
        push_text(
            scene,
            "top_bar_auth_label",
            auth_x + 35.0,
            item_y + 5.0,
            36.0,
            16.0,
            "Auth",
            11.0,
            true,
            if self.auth_popover_open {
                t.accent
            } else {
                t.text
            },
            TextAlign::Left,
        );
        push_text(
            scene,
            "top_bar_auth_count",
            auth_x + 71.0,
            item_y + 6.0,
            35.0,
            14.0,
            format!("{fresh}/{total}"),
            10.0,
            false,
            t.muted,
            TextAlign::Right,
        );
        push_hit(
            hit_rects,
            "top_bar_auth",
            "top_bar_item",
            auth_x,
            item_y,
            auth_w,
            item_h,
        );

        // Item 3: Right Biome/Palette control (< | swatch + label + (N/10) + ▾ | >)
        // Layout-invariant across Fun and Boring (CHARTER.md §9).
        let step_w = 24.0;
        let step_gap = 2.0;
        let min_left = auth_x + auth_w + 10.0;
        let right_edge = x + width - pad_x;
        let avail_ctrl = (right_edge - min_left).max(0.0);
        let max_picker_w = (avail_ctrl - step_w * 2.0 - step_gap * 2.0).max(24.0);
        let picker_w = 216.0_f64.min(max_picker_w);
        let next_x = (right_edge - step_w).max(x + pad_x);
        let picker_x = (next_x - step_gap - picker_w).max(x + pad_x);
        let prev_x = (picker_x - step_gap - step_w).max(x + pad_x);

        let picker_label = if is_fun {
            let biomes = BUILTIN_REGISTRY.fun_biomes();
            let idx = biomes
                .iter()
                .position(|b| b.id == theme.palette_id)
                .map_or(1, |i| i + 1);
            format!("{} ({idx}/{})", theme.label, biomes.len().max(1))
        } else {
            theme.label.clone()
        };

        // `<` step button
        scene.push_quad(
            SceneQuad::new(
                "top_bar_palette_prev",
                "top_bar_item",
                prev_x,
                item_y,
                step_w,
                item_h,
                t.panel_2,
            )
            .with_border(t.border, bar_border),
        );
        push_text(
            scene,
            "top_bar_palette_prev_text",
            prev_x,
            item_y + 5.0,
            step_w,
            16.0,
            "<",
            11.0,
            true,
            t.muted,
            TextAlign::Center,
        );
        push_hit(
            hit_rects,
            "top_bar_palette_prev",
            "top_bar_item",
            prev_x,
            item_y,
            step_w,
            item_h,
        );

        // Center trigger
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
            .with_border(t.accent, bar_border)
            .with_radius(pill_radius),
        );
        scene.push_quad(
            SceneQuad::new(
                "top_bar_palette_swatch",
                "decoration",
                picker_x + 9.0,
                item_y + 9.0,
                8.0,
                8.0,
                t.swatch,
            )
            .with_border(t.border_hi, 1.0),
        );
        push_text(
            scene,
            "top_bar_palette_label",
            picker_x + 23.0,
            item_y + 5.0,
            (picker_w - 43.0).max(24.0),
            16.0,
            picker_label,
            11.0,
            true,
            t.text,
            TextAlign::Left,
        );
        push_text(
            scene,
            "top_bar_palette_caret",
            picker_x + picker_w - 18.0,
            item_y + 5.0,
            12.0,
            16.0,
            "▾",
            10.0,
            true,
            t.muted,
            TextAlign::Center,
        );
        push_hit(
            hit_rects,
            "top_bar_palette_picker",
            "top_bar_item",
            picker_x,
            item_y,
            picker_w,
            item_h,
        );

        // `>` step button
        scene.push_quad(
            SceneQuad::new(
                "top_bar_palette_next",
                "top_bar_item",
                next_x,
                item_y,
                step_w,
                item_h,
                t.panel_2,
            )
            .with_border(t.border, bar_border),
        );
        push_text(
            scene,
            "top_bar_palette_next_text",
            next_x,
            item_y + 5.0,
            step_w,
            16.0,
            ">",
            11.0,
            true,
            t.muted,
            TextAlign::Center,
        );
        push_hit(
            hit_rects,
            "top_bar_palette_next",
            "top_bar_item",
            next_x,
            item_y,
            step_w,
            item_h,
        );
    }

    /// Appends active Auth (`Cmd+U`) or Palette/Biome popover scene primitives and hit rects.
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
        let is_fun = theme.mode == DisplayMode::Fun;
        let shadow_alpha = if is_fun { 184 } else { 96 };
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

        // Compute layout height dynamically so all tabs, profiles, and handoff preview fit cleanly.
        let tabs_per_row = 5usize;
        let tab_rows = providers.len().div_ceil(tabs_per_row).max(1);
        let tabs_h = (tab_rows as f64) * 24.0 + ((tab_rows.saturating_sub(1)) as f64) * 4.0;
        let profiles_count = active_prov.map_or(0, |p| p.profiles.len());
        let profiles_h =
            (profiles_count as f64) * 26.0 + ((profiles_count.saturating_sub(1)) as f64) * 4.0;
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
            + 8.0
            + 18.0
            + 6.0
            + 16.0
            + 8.0
            + profiles_h
            + if pending.is_some() {
                8.0 + handoff_h
            } else {
                0.0
            }
            + 10.0
            + 30.0
            + 10.0)
            .min((viewport_h - 16.0).max(120.0))
            .min(viewport_h);

        let min_x = x + 8.0_f64.min((viewport_w - pop_w).max(0.0));
        let max_x = (x + viewport_w - pop_w - 8.0).max(x);
        let pop_x = (x + 128.0).clamp(min_x, max_x);
        let min_y = y + 6.0_f64.min((viewport_h - pop_h).max(0.0));
        let max_y = (y + viewport_h - pop_h - 8.0).max(y);
        let pop_y = (y + 6.0).clamp(min_y, max_y);
        let foot_y = pop_y + pop_h - 34.0;
        let body_limit_y = foot_y - 6.0;

        scene.push_quad(
            SceneQuad::new(
                "auth_popover",
                "popover",
                pop_x,
                pop_y,
                pop_w,
                pop_h,
                t.panel,
            )
            .with_border(t.border_hi, 2.0)
            .with_shadow(6.0, 6.0, shadow_alpha),
        );

        let mut cy = pop_y + 10.0;
        let lx = pop_x + 10.0;
        let (fresh, total) = self.fresh_auth_counts();

        // Header: "FLEET AUTH · X/Y FRESH" + "⌘U" badge
        push_text(
            scene,
            "auth_popover_title",
            lx,
            cy + 2.0,
            inner_w - 44.0,
            16.0,
            format!("FLEET AUTH · {fresh}/{total} FRESH"),
            10.0,
            true,
            t.muted,
            TextAlign::Left,
        );
        scene.push_quad(
            SceneQuad::new(
                "auth_popover_shortcut",
                "decoration",
                lx + inner_w - 34.0,
                cy,
                34.0,
                18.0,
                t.panel_2,
            )
            .with_border(t.border, 1.0),
        );
        push_text(
            scene,
            "auth_popover_shortcut_text",
            lx + inner_w - 34.0,
            cy + 2.0,
            34.0,
            14.0,
            "⌘U",
            9.0,
            true,
            t.text,
            TextAlign::Center,
        );
        cy += 21.0;
        scene.push_quad(SceneQuad::new(
            "auth_popover_hdr_div",
            "decoration",
            lx,
            cy,
            inner_w,
            1.0,
            t.border,
        ));
        cy += 8.0;

        // Provider tabs (ALL configured providers, wrapped neatly in rows of 5, never capped!)
        let tab_gap = 4.0;
        let mut idx = 0usize;
        for row_chunk in providers.chunks(tabs_per_row) {
            if cy + 24.0 > body_limit_y {
                break;
            }
            let cols = row_chunk.len().max(1);
            let tab_w = ((inner_w - tab_gap * ((cols - 1) as f64)) / (cols as f64)).max(16.0);
            for (col, prov) in row_chunk.iter().enumerate() {
                let tx = lx + (col as f64) * (tab_w + tab_gap);
                let is_active = active_prov.is_some_and(|a| a.id == prov.id);
                let tab_id = format!("auth_tab_{}", prov.id);
                scene.push_quad(
                    SceneQuad::new(
                        &tab_id,
                        "popover_item",
                        tx,
                        cy,
                        tab_w,
                        24.0,
                        if is_active { t.panel_2 } else { t.surface },
                    )
                    .with_border(if is_active { t.accent } else { t.border }, 1.0),
                );
                let lamp = prov.status.lamp_color(theme);
                push_text(
                    scene,
                    format!("{tab_id}_shape"),
                    tx + 5.0,
                    cy + 5.0,
                    12.0,
                    14.0,
                    prov.status.accessible_shape(),
                    10.0,
                    true,
                    lamp,
                    TextAlign::Left,
                );
                push_text(
                    scene,
                    format!("{tab_id}_label"),
                    tx + 17.0,
                    cy + 5.0,
                    (tab_w - 21.0).max(16.0),
                    14.0,
                    &prov.label,
                    10.0,
                    true,
                    if is_active { t.accent } else { t.text },
                    TextAlign::Left,
                );
                push_hit(hit_rects, tab_id, "popover_item", tx, cy, tab_w, 24.0);
                idx += 1;
            }
            cy += 24.0;
            if idx < providers.len() {
                cy += 4.0;
            }
        }

        if let Some(prov) = active_prov {
            cy += 8.0;
            // Selected provider description + TIER pill
            let tier_text = if prov.tier == 1 {
                "TIER 1 INSTANT".to_owned()
            } else {
                format!("TIER {} HANDOFF", prov.tier)
            };
            let tier_w = 112.0;
            push_text(
                scene,
                "auth_prov_desc",
                lx,
                cy + 1.0,
                (inner_w - tier_w - 8.0).max(60.0),
                16.0,
                format!("{} · {}", prov.label, prov.description),
                10.0,
                true,
                t.text,
                TextAlign::Left,
            );
            scene.push_quad(
                SceneQuad::new(
                    "auth_prov_tier_pill",
                    "decoration",
                    lx + inner_w - tier_w,
                    cy,
                    tier_w,
                    18.0,
                    t.panel_2,
                )
                .with_border(t.border, 1.0),
            );
            push_text(
                scene,
                "auth_prov_tier_text",
                lx + inner_w - tier_w,
                cy + 2.0,
                tier_w,
                14.0,
                tier_text,
                9.0,
                true,
                t.muted,
                TextAlign::Center,
            );
            cy += 22.0;

            // Status & TTL line
            let status_color = prov.status.lamp_color(theme);
            push_text(
                scene,
                "auth_prov_status",
                lx,
                cy,
                inner_w - 84.0,
                14.0,
                format!(
                    "Status: {} {}",
                    prov.status.accessible_shape(),
                    auth_status_slug(prov.status)
                ),
                10.0,
                true,
                status_color,
                TextAlign::Left,
            );
            push_text(
                scene,
                "auth_prov_ttl",
                lx + inner_w - 80.0,
                cy,
                80.0,
                14.0,
                format!("TTL: {}", prov.ttl_label),
                10.0,
                false,
                t.muted,
                TextAlign::Right,
            );
            cy += 20.0;

            // Clickable profile buttons
            for prof in &prov.profiles {
                if cy + 26.0 > body_limit_y {
                    break;
                }
                let is_cur = prof == &prov.profile;
                let prof_id = format!("auth_profile_{}_{}", prov.id, prof);
                let action_tag = if is_cur {
                    "ACTIVE"
                } else if prov.tier == 1 {
                    "ZERO-RESTART"
                } else {
                    "PREP HANDOFF"
                };
                scene.push_quad(
                    SceneQuad::new(
                        &prof_id,
                        "popover_item",
                        lx,
                        cy,
                        inner_w,
                        26.0,
                        if is_cur { t.panel_2 } else { t.surface },
                    )
                    .with_border(if is_cur { t.accent } else { t.border }, 1.0),
                );
                push_text(
                    scene,
                    format!("{prof_id}_name"),
                    lx + 8.0,
                    cy + 6.0,
                    inner_w - 118.0,
                    14.0,
                    prof,
                    11.0,
                    true,
                    t.text,
                    TextAlign::Left,
                );
                push_text(
                    scene,
                    format!("{prof_id}_tag"),
                    lx + inner_w - 106.0,
                    cy + 7.0,
                    98.0,
                    12.0,
                    action_tag,
                    9.0,
                    true,
                    if is_cur { t.accent } else { t.muted },
                    TextAlign::Right,
                );
                push_hit(hit_rects, prof_id, "popover_item", lx, cy, inner_w, 26.0);
                cy += 30.0;
            }

            // Tier 2/3 pending handoff markdown preview box
            if let Some(handoff) = pending {
                if cy + 148.0 <= body_limit_y {
                    cy += 4.0;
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
                        .with_border(t.warn, 1.0),
                    );
                    let hdr_w = 180.0_f64.min((inner_w * 0.55).max(40.0));
                    let path_x = lx + hdr_w + 10.0;
                    let path_w = (lx + inner_w - 8.0 - path_x).max(16.0);
                    push_text(
                        scene,
                        "auth_handoff_hdr",
                        lx + 8.0,
                        cy + 6.0,
                        hdr_w,
                        14.0,
                        "Agent Handoff Markdown",
                        10.0,
                        true,
                        t.warn,
                        TextAlign::Left,
                    );
                    push_text(
                        scene,
                        "auth_handoff_path",
                        path_x,
                        cy + 6.0,
                        path_w,
                        14.0,
                        &handoff.handoff_path,
                        9.0,
                        false,
                        t.muted,
                        TextAlign::Right,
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
                        .with_border(t.border, 1.0),
                    );
                    let lines = [
                        "# Agent Auth Handoff".to_owned(),
                        format!("session: {}", handoff.session_id),
                        format!(
                            "provider: {} ({} -> {})",
                            handoff.provider_id, handoff.from_profile, handoff.target_profile
                        ),
                        format!("tier: {} (clean context handoff)", prov.tier),
                        format!("secret_ref: {}", handoff.secret_ref),
                    ];
                    for (l_idx, line) in lines.iter().enumerate() {
                        push_text(
                            scene,
                            format!("auth_handoff_line_{l_idx}"),
                            lx + 14.0,
                            pre_y + 5.0 + (l_idx as f64) * 15.0,
                            (inner_w - 28.0).max(16.0),
                            14.0,
                            line,
                            9.0,
                            false,
                            t.muted,
                            TextAlign::Left,
                        );
                    }

                    let btn_y = cy + 114.0;
                    let avail_btns = (inner_w - 16.0).max(40.0);
                    let confirm_w = 186.0_f64.min((avail_btns * 0.68).max(24.0));
                    let cancel_w = 72.0_f64.min((avail_btns - confirm_w - 6.0).max(16.0));
                    let confirm_x = lx + inner_w - 8.0 - confirm_w;
                    let cancel_x = (confirm_x - 6.0 - cancel_w).max(lx + 8.0);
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
                        .with_border(t.border, 1.0),
                    );
                    push_text(
                        scene,
                        "auth_handoff_cancel_text",
                        cancel_x,
                        btn_y + 4.0,
                        cancel_w,
                        14.0,
                        "Cancel",
                        10.0,
                        true,
                        t.text,
                        TextAlign::Center,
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
                        .with_border(t.accent, 1.0),
                    );
                    push_text(
                        scene,
                        "auth_handoff_confirm_text",
                        confirm_x,
                        btn_y + 4.0,
                        confirm_w,
                        14.0,
                        "Confirm Switch & Handoff",
                        10.0,
                        true,
                        t.bg,
                        TextAlign::Center,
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
        }

        // Footer buttons ("Re-Login", "Simulate Expired", "Configure...")
        scene.push_quad(SceneQuad::new(
            "auth_popover_ftr_div",
            "decoration",
            lx,
            foot_y - 6.0,
            inner_w,
            1.0,
            t.border,
        ));
        let btn_gap = 6.0;
        let btn_w = ((inner_w - btn_gap * 2.0) / 3.0).max(16.0);
        let footer_btns = [
            ("auth_action_relogin", "Re-Login", true),
            ("auth_action_expire", "Simulate Expired", false),
            ("auth_action_configure", "Configure...", false),
        ];
        for (idx, (id, label, primary)) in footer_btns.iter().enumerate() {
            let bx = lx + (idx as f64) * (btn_w + btn_gap);
            scene.push_quad(
                SceneQuad::new(
                    *id,
                    "popover_item",
                    bx,
                    foot_y,
                    btn_w,
                    24.0,
                    if *primary { t.accent } else { t.panel_2 },
                )
                .with_border(if *primary { t.accent } else { t.border }, 1.0),
            );
            push_text(
                scene,
                format!("{id}_text"),
                bx,
                foot_y + 5.0,
                btn_w,
                14.0,
                *label,
                10.0,
                true,
                if *primary { t.bg } else { t.text },
                TextAlign::Center,
            );
            push_hit(hit_rects, *id, "popover_item", bx, foot_y, btn_w, 24.0);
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
        let is_fun = theme.mode == DisplayMode::Fun;
        let shadow_alpha = if is_fun { 184 } else { 96 };
        let options = match theme.mode {
            DisplayMode::Boring => BUILTIN_REGISTRY.boring_palettes(),
            DisplayMode::Fun => BUILTIN_REGISTRY.fun_biomes(),
        };

        let pop_w = 280.0_f64.min((viewport_w - 16.0).max(80.0)).min(viewport_w);
        let rows = options.len().div_ceil(2).max(1);
        let card_h = 36.0;
        let card_gap = 6.0;
        let pop_h = (36.0 + (rows as f64) * card_h + ((rows - 1) as f64) * card_gap + 10.0)
            .min((viewport_h - 16.0).max(76.0))
            .min(viewport_h);
        let pop_x = (x + viewport_w - pop_w - 16.0).max(x);
        let max_y = (y + viewport_h - pop_h - 8.0).max(y);
        let pop_y = (y + 6.0).min(max_y);

        scene.push_quad(
            SceneQuad::new(
                "palette_popover",
                "popover",
                pop_x,
                pop_y,
                pop_w,
                pop_h,
                t.panel,
            )
            .with_border(t.border_hi, 2.0)
            .with_shadow(6.0, 6.0, shadow_alpha),
        );

        let lx = pop_x + 8.0;
        let inner_w = pop_w - 16.0;
        let header_title = if is_fun {
            format!("BIOMES ({})", options.len())
        } else {
            "PALETTES".to_owned()
        };
        let header_sub = if is_fun {
            "pixel-biome"
        } else {
            "clean-studio"
        };
        push_text(
            scene,
            "palette_popover_hdr",
            lx,
            pop_y + 8.0,
            inner_w * 0.55,
            14.0,
            header_title,
            10.0,
            true,
            t.muted,
            TextAlign::Left,
        );
        push_text(
            scene,
            "palette_popover_sub",
            lx + inner_w * 0.5,
            pop_y + 8.0,
            inner_w * 0.5,
            14.0,
            header_sub,
            9.0,
            false,
            t.muted,
            TextAlign::Right,
        );
        scene.push_quad(SceneQuad::new(
            "palette_popover_div",
            "decoration",
            lx,
            pop_y + 25.0,
            inner_w,
            1.0,
            t.border,
        ));

        let col_w = ((inner_w - card_gap) * 0.5).max(20.0);
        for (idx, opt) in options.iter().enumerate() {
            let col = idx % 2;
            let row = idx / 2;
            let ox = lx + (col as f64) * (col_w + card_gap);
            let oy = pop_y + 32.0 + (row as f64) * (card_h + card_gap);
            if oy + card_h > pop_y + pop_h - 6.0 {
                break;
            }
            let is_active = opt.id == theme.palette_id;
            let opt_id = format!("palette_opt_{}", opt.id);
            scene.push_quad(
                SceneQuad::new(
                    &opt_id,
                    "popover_item",
                    ox,
                    oy,
                    col_w,
                    card_h,
                    if is_active { t.panel_2 } else { t.surface },
                )
                .with_border(
                    if is_active { t.accent } else { t.border },
                    if is_active || is_fun { 2.0 } else { 1.0 },
                ),
            );
            scene.push_quad(
                SceneQuad::new(
                    format!("{opt_id}_swatch"),
                    "decoration",
                    ox + 7.0,
                    oy + 7.0,
                    8.0,
                    8.0,
                    opt.tokens.swatch,
                )
                .with_border(t.border_hi, 1.0),
            );
            push_text(
                scene,
                format!("{opt_id}_label"),
                ox + 20.0,
                oy + 5.0,
                (col_w - 26.0).max(20.0),
                14.0,
                &opt.label,
                9.5,
                true,
                t.text,
                TextAlign::Left,
            );
            push_text(
                scene,
                format!("{opt_id}_tag"),
                ox + 7.0,
                oy + 20.0,
                (col_w - 14.0).max(20.0),
                12.0,
                &opt.tag,
                8.0,
                false,
                t.muted,
                TextAlign::Left,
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

const fn auth_status_slug(status: AuthProviderStatus) -> &'static str {
    match status {
        AuthProviderStatus::Fresh => "fresh",
        AuthProviderStatus::Expiring => "expiring",
        AuthProviderStatus::Switching => "switching",
        AuthProviderStatus::NeedsLogin => "needs_login",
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
