//! Tab-less `Cmd+M` System Monitor & `Cmd+M x2` Control-Plane Wire Inspector
//! (`OwO-Workshop/owo-core-v2#10`, `#64`, `#76`, `CHARTER.md` §7).
//!
//! Strictly **tab-less** (`has_tab_bar() == false`): `Cmd+M` enters Monitor view and
//! `Cmd+M x2` promotes directly to Wire Inspector with ZERO System/Wire tab bar at the top.
//! In Fun mode, both modals render `.v16-frame` at `Z_MODAL` over `Z_MODAL_SCRIM` with
//! per-biome overgrowth ornaments at `Z_MODAL_ORNAMENT`.

use std::cell::Cell;
use std::collections::BTreeMap;

use owo_ctl::agent_profile::{OscProgramStatusKind, TokenUsage};
use owo_ctl::{LayoutRect, TccDrState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::biome_art;
use crate::palette::ResolvedTheme;
use crate::px_icon::PxIcon;
use crate::render_target::{
    push_pixel_scrollbar, ColorRgba, PixelScrollbarParams, Rect, RenderScene, SceneQuad, SceneText,
    TextAlign, PIXEL_SCROLLBAR_WIDTH, Z_MODAL, Z_MODAL_SCRIM,
};
use crate::right_panel::{
    contrast_on_accent, is_light_theme, modal_scrim_color, push_px_icon_themed, wrap_text_lines,
};
use crate::wire_constellation::{
    append_constellation_section, ConstellationRenderParams, ConstellationState,
};
pub use crate::wire_constellation::MuxFrameStats;
use crate::MonitorOverlay;

/// Maximum retained wire frames in the viewer's bounded replay ring.
pub const MAX_WIRE_FRAMES: usize = 256;

/// Fallback rows rendered in the Wire Inspector frame table before a viewport layout pass runs.
const DEFAULT_WIRE_TABLE_VISIBLE_ROWS: usize = 6;

/// Aggregate system health attention level used to tint `top_bar_brand_dot` without adding chrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FleetAttention {
    #[default]
    Ok,
    Warning,
    Critical,
}

/// Computed wrapped layout for the `⌘M` Health DR warning / audit-pending banner.
struct MonitorDrBannerLayout {
    title_lines: Vec<String>,
    desc_lines: Vec<String>,
    is_pending: bool,
    text_w: f64,
    btn_w: f64,
    stacked: bool,
    banner_h: f64,
}

/// Computed wrapped layout for the `⌘M` Health latched-folder unlock banner.
struct MonitorLatchBannerLayout {
    bundle_id: String,
    perm_id: String,
    folder_name: String,
    lines: Vec<String>,
    text_w: f64,
    btn_w: f64,
    stacked: bool,
    banner_h: f64,
}

/// Single non-prompting macOS TCC preflight entry self-reported by `OwO Mux` via `auth.perm_report`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxTccProbeEntry {
    pub permission: String,
    pub status: String,
}

/// Guided macOS System Settings approval walkthrough returned by `auth.perm_guide` (and rendered
/// inside both `⌘M` System Health and Settings -> Auth & Permissions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionGuideState {
    pub bundle_id: String,
    pub app_name: String,
    pub permission: String,
    pub label: String,
    pub settings_url: String,
    pub settings_pane: String,
    pub current_status: String,
    pub dr_stable: Option<bool>,
    pub requires_app_restart: bool,
    pub why: String,
    pub steps: Vec<String>,
    /// Present when opened via `Unlock <Folder> Access` (`"Documents"`, `"Downloads"`, `"Desktop"`).
    pub unlock_folder: Option<String>,
    /// True when unhealthy/ad-hoc DR blocks unlocking a latched TCC folder scope.
    pub dr_blocked: bool,
    /// Optional status note (e.g. `"Opened System Settings"` or `"Access granted — latch cleared"`).
    pub status_note: Option<String>,
}

/// Interactive control-plane action triggered from the `Cmd+M` System Health & Permissions modal
/// and Settings -> Auth & Permissions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorAction {
    UpdateNow,
    RestartService {
        service_id: String,
        online: bool,
    },
    RequestPermission {
        service_id: String,
        permission: String,
        mode: String,
    },
    RefreshPermissions,
    AuditPermissions,
    OpenPermissionGuide {
        bundle_id: String,
        permission: String,
        open_settings: bool,
    },
    UnlockFolderScope {
        bundle_id: String,
        permission: String,
        folder_label: String,
    },
    OpenGuideSettingsUrl,
}

/// Maps a canonical OwO service ID to its reverse-DNS macOS bundle identifier.
#[must_use]
pub fn canonical_bundle_id_for_service(service_id: &str) -> String {
    match service_id {
        "mux" => "dev.owo.mux".to_owned(),
        "speak" => "dev.owo.speak".to_owned(),
        "macros" => "dev.owo.macros".to_owned(),
        "hw" | "hardware" => "dev.owo.hw-broker".to_owned(),
        "print" | "printd" => "dev.owo.print".to_owned(),
        "frame" => "dev.owo.frame".to_owned(),
        "buddy" => "dev.owo.buddy".to_owned(),
        "ptyd" => "dev.owo.ptyd".to_owned(),
        "auth" => "dev.owo.authd".to_owned(),
        "owod" => "dev.owo.owod".to_owned(),
        other if other.contains('.') => other.to_owned(),
        other => format!("dev.owo.{other}"),
    }
}

/// Maps a reverse-DNS macOS bundle identifier to its OwO service ID.
#[must_use]
pub fn service_id_for_bundle(bundle_id: &str) -> String {
    let bundle_id = owo_ctl::tcc_gate::permissions::canonical_bundle_id(bundle_id);
    match bundle_id.as_str() {
        "dev.owo.mux" => "mux".to_owned(),
        "dev.owo.speak" | "dev.owo-workshop.owo-speak" => "speak".to_owned(),
        "dev.owo.macros" | "dev.owo.macrosd" => "macros".to_owned(),
        "dev.owo.hardware" | "dev.owo.hw-broker" => "hw".to_owned(),
        "dev.owo.print" => "print".to_owned(),
        "dev.owo.frame" => "frame".to_owned(),
        "dev.owo.buddy" | "dev.owo.buddyd" => "buddy".to_owned(),
        "dev.owo.ptyd" => "ptyd".to_owned(),
        "dev.owo.authd" => "auth".to_owned(),
        "dev.owo.owod" => "owod".to_owned(),
        other => other
            .rsplit('.')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(other)
            .to_owned(),
    }
}

/// Maps a reverse-DNS macOS bundle identifier to its human-readable OwO app/daemon display name.
#[must_use]
pub fn app_display_name_for_bundle(bundle_id: &str) -> String {
    match bundle_id {
        "dev.owo.mux" => "OwO Mux".to_owned(),
        "dev.owo.speak" | "dev.owo-workshop.owo-speak" => "OwO Speak".to_owned(),
        "dev.owo.macros" | "dev.owo.macrosd" => "OwO Macros".to_owned(),
        "dev.owo.hardware" | "dev.owo.hw-broker" => "OwO Hardware".to_owned(),
        "dev.owo.print" | "dev.owo.printd" => "OwO Print".to_owned(),
        "dev.owo.frame" => "OwO Frame".to_owned(),
        "dev.owo.buddy" => "OwO Buddy".to_owned(),
        "dev.owo.ptyd" => "owo-ptyd".to_owned(),
        "dev.owo.authd" => "owo-authd".to_owned(),
        "dev.owo.owod" => "owod".to_owned(),
        "dev.owo.buddyd" => "owo-buddyd".to_owned(),
        "dev.owo.stats" => "owo-stats".to_owned(),
        "dev.owo.ssh-bridge" => "owo-ssh-bridge".to_owned(),
        other => other.to_owned(),
    }
}

/// Returns `true` when `bundle_id` identifies an installed bare daemon binary rather than an `.app`.
#[must_use]
pub fn is_bare_daemon_bundle_id(bundle_id: &str) -> bool {
    matches!(
        bundle_id,
        "dev.owo.ptyd"
            | "dev.owo.authd"
            | "dev.owo.owod"
            | "dev.owo.buddyd"
            | "dev.owo.hw-broker"
            | "dev.owo.stats"
            | "dev.owo.ssh-bridge"
            | "dev.owo.updater"
    )
}

/// Maps a macOS TCC folder permission slug to its plain-English folder display name.
#[must_use]
pub fn tcc_folder_display_name(permission_id: &str) -> Option<&'static str> {
    match permission_id {
        "documents_folder" | "documents" => Some("Documents"),
        "downloads_folder" | "downloads" => Some("Downloads"),
        "desktop_folder" | "desktop" => Some("Desktop"),
        _ => None,
    }
}

/// Plain-English "Why we need this" explanation for each canonical macOS TCC permission slug.
#[must_use]
pub fn permission_why_copy(permission_id: &str) -> &'static str {
    owo_ctl::tcc_gate::permissions::permission_why_copy(permission_id)
}

/// Maps a canonical permission slug to its human-readable label when omitted in compact payloads.
#[must_use]
pub fn canonical_permission_label(permission_id: &str) -> &'static str {
    match permission_id {
        "accessibility" => "Accessibility",
        "input_monitoring" => "Input Monitoring",
        "microphone" => "Microphone",
        "speech_recognition" => "Speech Recognition",
        "screen_recording" => "Screen & System Audio Recording",
        "camera" => "Camera",
        "automation" => "Automation",
        "full_disk_access" => "Full Disk Access",
        "local_network" => "Local Network",
        "bluetooth" => "Bluetooth",
        "notifications" => "Notifications",
        "documents_folder" | "documents" => "Documents Folder",
        "downloads_folder" | "downloads" => "Downloads Folder",
        "desktop_folder" | "desktop" => "Desktop Folder",
        "developer_tools" => "Developer Tools",
        "code_signing" => "Code Signing (DR)",
        _ => "",
    }
}

/// Single macOS TCC permission entry unified from `auth:permissions.local` and `<svc>:permissions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionHealthRow {
    pub service_id: String,
    pub bundle_id: String,
    pub app_name: String,
    pub id: String,
    pub label: String,
    pub required: bool,
    pub status: String,
    pub requires_restart: bool,
    /// `Some(true)` = audited stable DR, `Some(false)` = audited unstable/ad-hoc DR, `None` = unaudited.
    pub dr_stable: Option<bool>,
    pub dr_fingerprint: Option<String>,
    pub settings_url: Option<String>,
    /// True when this entry represents a bare daemon binary (e.g. `owo-ptyd`, `owo-authd`).
    pub is_bare_daemon: bool,
    /// True when a TCC folder scope is latched/paused to prevent macOS prompt storms.
    pub latched: bool,
    /// True when populated by a service's `<svc>:permissions` StateTable projection.
    pub from_service_permissions: bool,
    /// True when populated by `owo-authd` (`auth:permissions.local` / `auth.perm_list` / `auth.perm_audit`).
    pub from_auth_registry: bool,
}

impl PermissionHealthRow {
    /// Returns `true` when this row carries an audited broken/ad-hoc Designated Requirement.
    /// Matches `owo-authd::record_has_unstable_dr`: unaudited rows (`dr_fingerprint: None` and
    /// `id != "code_signing"`) never falsely trigger unstable DR.
    #[must_use]
    pub fn has_unstable_dr(&self) -> bool {
        self.dr_stable == Some(false)
            && (self.dr_fingerprint.is_some() || self.id == "code_signing")
    }

    /// Returns the macOS folder display name (`"Documents"`, `"Downloads"`, `"Desktop"`) if applicable.
    #[must_use]
    pub fn folder_display_name(&self) -> Option<&'static str> {
        tcc_folder_display_name(&self.id)
    }

    /// Returns `true` when this row represents a latched/paused TCC folder scope that is not yet granted.
    #[must_use]
    pub fn is_latched_folder(&self) -> bool {
        self.status != "granted"
            && self.folder_display_name().is_some()
            && (self.latched || matches!(self.status.as_str(), "latched" | "paused"))
    }

    /// Plain-English "Why we need this" copy for this permission.
    #[must_use]
    pub fn why_copy(&self) -> &'static str {
        permission_why_copy(&self.id)
    }

    /// Shared row subtitle rendered in both `⌘M` System Health and Settings -> Auth & Permissions.
    #[must_use]
    pub fn row_subtitle(&self) -> &'static str {
        if self.has_unstable_dr() {
            if self.is_bare_daemon {
                "Bare daemon has unstable DR — re-sign before unlocking protected folders."
            } else {
                "Unstable/ad-hoc code signature — macOS updates will wipe privacy grants."
            }
        } else {
            self.why_copy()
        }
    }

    /// Returns `true` when this permission needs user action (missing/denied required permission,
    /// unstable DR, latched folder scope, or granted permission pending a daemon restart).
    #[must_use]
    pub fn needs_action(&self) -> bool {
        self.has_unstable_dr()
            || self.is_latched_folder()
            || (self.required && self.status != "granted")
            || (self.status == "granted" && self.requires_restart)
    }

    /// Returns `"open_settings"` for denied/restricted permissions and `"auto"` otherwise.
    #[must_use]
    pub fn request_mode(&self) -> &'static str {
        if matches!(self.status.as_str(), "denied" | "restricted") {
            "open_settings"
        } else {
            "auto"
        }
    }

    /// Compact button label for the `MACOS PERMISSIONS` action button.
    #[must_use]
    pub fn button_label(&self) -> &'static str {
        if self.has_unstable_dr() {
            "Fix DR"
        } else if matches!(self.status.as_str(), "denied" | "restricted") {
            "Open Settings"
        } else {
            "Request"
        }
    }
}

/// Single daemon health & version entry displayed in `Cmd+M` `SYSTEM HEALTH & VERSIONS`.
#[derive(Debug, Clone, PartialEq)]
pub struct DaemonHealthRow {
    pub service_id: String,
    pub name: String,
    pub online: bool,
    pub cpu_pct: f32,
    pub mem_mb: u32,
    pub version: Option<String>,
    pub build_commit: Option<String>,
    pub version_mismatch: bool,
}

impl DaemonHealthRow {
    /// Formats compact version + short commit metadata (`v2.0.0 · 865d150`) without inventing data.
    #[must_use]
    pub fn version_commit_label(&self) -> String {
        let ver = self
            .version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let sha: Option<String> = self
            .build_commit
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(7).collect());
        match (ver, sha.as_deref()) {
            (Some(v), Some(c)) => format!("v{v} · {c}"),
            (Some(v), None) => format!("v{v}"),
            (None, Some(c)) => c.to_owned(),
            (None, None) => "—".to_owned(),
        }
    }
}

/// System resource, daemon fleet, version & macOS permissions snapshot for `Cmd+M` Monitor view.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorSnapshot {
    pub cpu_cores: Vec<u8>,
    pub cpu_p_core_count: u8,
    pub cpu_e_core_count: u8,
    pub cpu_p_core_pct: Option<u8>,
    pub cpu_e_core_pct: Option<u8>,
    pub ram_active_gb: f32,
    pub ram_wired_gb: f32,
    pub ram_cached_gb: f32,
    pub ram_total_gb: f32,
    pub ssd_used_pct: u8,
    pub sys_ssd_used_gb: f32,
    pub sys_ssd_total_gb: f32,
    pub ext_ssd_used_gb: f32,
    pub ext_ssd_total_tb: f32,
    pub ext_ssd_label: Option<String>,
    pub has_agent_telemetry: bool,
    pub session_label: String,
    pub ctx_pct: Option<u8>,
    pub pace_5h_pct: Option<u8>,
    pub pace_7d_pct: Option<u8>,
    pub pace_delta_pct: Option<i16>,
    pub pace_5h_reset: Option<String>,
    pub pace_7d_reset: Option<String>,
    pub model: Option<String>,
    pub cost_usd: Option<f64>,
    pub tokens: Option<TokenUsage>,
    pub progress: Option<u8>,
    pub attention_kind: Option<OscProgramStatusKind>,
    pub attention_message: Option<String>,
    pub daemons: Vec<DaemonHealthRow>,
    pub permissions: Vec<PermissionHealthRow>,
    /// Tri-state code-signing DR audit state mirrored from `MuxRuntime`'s `TccScopeGate`.
    pub dr_state: TccDrState,
    pub active_permission_guide: Option<PermissionGuideState>,
    pub updater_running: bool,
    pub updater_cutting_edge: bool,
    pub installed_commits: BTreeMap<String, String>,
}

impl MonitorSnapshot {
    /// Default Variant `#16` baseline snapshot with 8 per-core loads, 64 GB RAM breakdown,
    /// External + System SSD metrics, Agent Context/Pace, and all 7 OwO v2 daemons online.
    #[must_use]
    pub fn default_boring() -> Self {
        let mk = |service_id: &str, name: &str, cpu_pct: f32, mem_mb: u32| DaemonHealthRow {
            service_id: service_id.into(),
            name: name.into(),
            online: true,
            cpu_pct,
            mem_mb,
            version: Some(env!("CARGO_PKG_VERSION").into()),
            build_commit: owo_ctl::compiled_build_commit().map(str::to_owned),
            version_mismatch: false,
        };
        Self {
            cpu_cores: vec![24, 14, 31, 12, 19, 8, 22, 14],
            cpu_p_core_count: 0,
            cpu_e_core_count: 0,
            cpu_p_core_pct: None,
            cpu_e_core_pct: None,
            ram_active_gb: 11.8,
            ram_wired_gb: 5.2,
            ram_cached_gb: 5.4,
            ram_total_gb: 64.0,
            ssd_used_pct: 65,
            sys_ssd_used_gb: 148.0,
            sys_ssd_total_gb: 228.0,
            ext_ssd_used_gb: 612.0,
            ext_ssd_total_tb: 1.8,
            ext_ssd_label: None,
            has_agent_telemetry: true,
            session_label: "OWO-MUX · CLAUDE".into(),
            ctx_pct: Some(34),
            pace_5h_pct: Some(28),
            pace_7d_pct: Some(46),
            pace_delta_pct: None,
            pace_5h_reset: Some("reset 2h 14m".into()),
            pace_7d_reset: Some("reset 4d 11h".into()),
            model: None,
            cost_usd: None,
            tokens: None,
            progress: None,
            attention_kind: None,
            attention_message: None,
            daemons: vec![
                mk("owod", "owod", 0.0, 11),
                mk("ptyd", "owo-ptyd", 0.6, 24),
                mk("auth", "owo-authd", 0.1, 14),
                mk("buddy", "owo-buddyd", 0.4, 14),
                mk("hw", "owo-hw-broker", 0.2, 18),
                mk("speak", "owo-speak", 0.8, 64),
                mk("macros", "owo-macros", 0.3, 19),
            ],
            permissions: Vec::new(),
            dr_state: TccDrState::Stable,
            active_permission_guide: None,
            updater_running: false,
            updater_cutting_edge: false,
            installed_commits: BTreeMap::new(),
        }
    }

    /// Truthful empty live snapshot (`OwO-Workshop/owo-core-v2#95`, Pillar 6):
    /// zero fabricated agent percentages, zero fake daemon online/memory metrics.
    #[must_use]
    pub fn empty_live() -> Self {
        Self {
            cpu_cores: Vec::new(),
            cpu_p_core_count: 0,
            cpu_e_core_count: 0,
            cpu_p_core_pct: None,
            cpu_e_core_pct: None,
            ram_active_gb: 0.0,
            ram_wired_gb: 0.0,
            ram_cached_gb: 0.0,
            ram_total_gb: 0.0,
            ssd_used_pct: 0,
            sys_ssd_used_gb: 0.0,
            sys_ssd_total_gb: 0.0,
            ext_ssd_used_gb: 0.0,
            ext_ssd_total_tb: 0.0,
            ext_ssd_label: None,
            has_agent_telemetry: false,
            session_label: String::new(),
            ctx_pct: None,
            pace_5h_pct: None,
            pace_7d_pct: None,
            pace_delta_pct: None,
            pace_5h_reset: None,
            pace_7d_reset: None,
            model: None,
            cost_usd: None,
            tokens: None,
            progress: None,
            attention_kind: None,
            attention_message: None,
            daemons: crate::live_data::CANONICAL_DAEMONS
                .iter()
                .map(|(sid, display)| DaemonHealthRow {
                    service_id: (*sid).to_owned(),
                    name: (*display).to_owned(),
                    online: false,
                    cpu_pct: 0.0,
                    mem_mb: 0,
                    version: None,
                    build_commit: None,
                    version_mismatch: false,
                })
                .collect(),
            permissions: Vec::new(),
            dr_state: TccDrState::Unaudited,
            active_permission_guide: None,
            updater_running: false,
            updater_cutting_edge: false,
            installed_commits: BTreeMap::new(),
        }
    }

    fn telemetry_detail_flags(&self) -> (bool, bool) {
        let has_usage = self
            .model
            .as_deref()
            .is_some_and(has_visible_telemetry_chars)
            || self
                .cost_usd
                .is_some_and(|c| c.is_finite() && c >= 0.0)
            || self.tokens.as_ref().is_some_and(|t| {
                t.total_tokens().is_some()
                    || matches!((t.context_used, t.context_window), (Some(_), Some(w)) if w > 0)
            });
        let has_status = self.progress.is_some()
            || self
                .attention_kind
                .and_then(format_attention_kind)
                .is_some()
            || self
                .attention_message
                .as_deref()
                .is_some_and(has_visible_telemetry_chars);
        (has_usage, has_status)
    }

    /// Zero-allocation count of explicit telemetry detail rows (`0..=2`).
    #[must_use]
    pub fn telemetry_detail_line_count(&self) -> usize {
        if !self.has_agent_telemetry {
            return 0;
        }
        let (has_usage, has_status) = self.telemetry_detail_flags();
        usize::from(has_usage) + usize::from(has_status)
    }

    /// Zero-allocation check for whether any explicit telemetry detail field has displayable content.
    #[must_use]
    pub fn has_telemetry_details(&self) -> bool {
        let (has_usage, has_status) = self.telemetry_detail_flags();
        has_usage || has_status
    }

    /// Returns `true` when at least one agent telemetry gauge or explicit metadata field is set.
    #[must_use]
    pub fn has_any_agent_telemetry(&self) -> bool {
        self.ctx_pct.is_some()
            || self.pace_5h_pct.is_some()
            || self.pace_7d_pct.is_some()
            || self.pace_delta_pct.is_some()
            || self.has_telemetry_details()
    }

    /// Formats optional explicit telemetry detail rows (`model`, `cost_usd`, token breakdown,
    /// `progress`, `attention_kind`/`attention_message`) with Pillar 6 truthful omission.
    #[must_use]
    pub fn telemetry_detail_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let mut usage_parts = Vec::new();
        if let Some(ref model) = self.model {
            let clean = sanitize_telemetry_display(model, 48);
            if !clean.is_empty() {
                usage_parts.push(clean);
            }
        }
        if let Some(cost) = self.cost_usd.and_then(format_cost_usd) {
            usage_parts.push(cost);
        }
        if let Some(ref tokens) = self.tokens {
            if let Some(tok_str) = format_token_breakdown(tokens) {
                usage_parts.push(tok_str);
            }
        }
        if !usage_parts.is_empty() {
            lines.push(usage_parts.join(" · "));
        }

        let mut status_parts = Vec::new();
        if let Some(p) = self.progress {
            status_parts.push(format!("progress {}%", p.min(100)));
        }
        let kind_lbl = self.attention_kind.and_then(format_attention_kind);
        let msg_clean = self
            .attention_message
            .as_deref()
            .map(|m| sanitize_telemetry_display(m, 64))
            .filter(|m| !m.is_empty());
        match (kind_lbl, msg_clean) {
            (Some(k), Some(m)) => status_parts.push(format!("[{k}] {m}")),
            (Some(k), None) => status_parts.push(format!("[{k}]")),
            (None, Some(m)) => status_parts.push(m),
            (None, None) => {}
        }
        if !status_parts.is_empty() {
            lines.push(status_parts.join(" · "));
        }
        lines
    }

    /// Count of online daemons exhibiting a running-vs-installed commit mismatch.
    #[must_use]
    pub fn mismatch_count(&self) -> usize {
        self.daemons
            .iter()
            .filter(|d| d.version_mismatch)
            .count()
    }

    /// Count of macOS TCC permissions requiring user action (missing/denied required permission,
    /// unstable DR, latched folder scope, or granted permission pending daemon restart).
    #[must_use]
    pub fn permissions_needing_action_count(&self) -> usize {
        self.permissions.iter().filter(|p| p.needs_action()).count()
    }

    /// Count of unique bundles or bare daemons reporting an unstable/ad-hoc Designated Requirement.
    #[must_use]
    pub fn unstable_dr_bundle_count(&self) -> usize {
        let mut bundles = std::collections::BTreeSet::new();
        for p in &self.permissions {
            if p.has_unstable_dr() {
                bundles.insert(p.bundle_id.as_str());
            }
        }
        bundles.len()
    }

    /// Returns unique display names for bare daemons reporting unstable Designated Requirements.
    #[must_use]
    pub fn bare_daemon_dr_warning_names(&self) -> Vec<String> {
        let mut names = std::collections::BTreeSet::new();
        for p in &self.permissions {
            if p.is_bare_daemon && p.has_unstable_dr() {
                names.insert(p.app_name.clone());
            }
        }
        names.into_iter().collect()
    }

    /// Returns unique display names for app bundles reporting unstable Designated Requirements.
    #[must_use]
    pub fn app_bundle_dr_warning_names(&self) -> Vec<String> {
        let mut names = std::collections::BTreeSet::new();
        for p in &self.permissions {
            if !p.is_bare_daemon && p.has_unstable_dr() {
                names.insert(p.app_name.clone());
            }
        }
        names.into_iter().collect()
    }

    /// Returns `true` when `rows` already contain an audited DR verdict (`dr_stable.is_some()`)
    /// for `dev.owo.mux` via `code_signing`, a DR fingerprint, or an affirmative `dr_stable: true`.
    pub(crate) fn has_audited_mux_dr_rows(rows: &[PermissionHealthRow]) -> bool {
        rows.iter().any(|p| {
            p.bundle_id == "dev.owo.mux"
                && p.dr_stable.is_some()
                && (p.dr_stable == Some(true)
                    || p.dr_fingerprint.is_some()
                    || p.id == "code_signing")
        })
    }

    /// Returns `true` when code-signing DR has not yet been audited for `dev.owo.mux`
    /// (zero unstable DR rows, zero audited `dev.owo.mux` rows, and `dr_state == Unaudited`).
    #[must_use]
    pub fn is_dr_audit_pending(&self) -> bool {
        if self.unstable_dr_bundle_count() > 0 {
            return false;
        }
        if Self::has_audited_mux_dr_rows(&self.permissions) {
            return false;
        }
        self.dr_state == TccDrState::Unaudited
    }

    /// Returns all currently latched/paused macOS TCC folder scope rows.
    #[must_use]
    pub fn latched_folder_rows(&self) -> Vec<&PermissionHealthRow> {
        self.permissions
            .iter()
            .filter(|p| p.is_latched_folder())
            .collect()
    }

    /// Aggregate fleet attention level used to tint `top_bar_brand_dot` and Settings health card.
    #[must_use]
    pub fn fleet_attention(&self) -> FleetAttention {
        let owod_offline = self
            .daemons
            .iter()
            .find(|d| d.service_id == "owod")
            .is_some_and(|d| !d.online);
        let perm_denied = self
            .permissions
            .iter()
            .any(|p| p.required && matches!(p.status.as_str(), "denied" | "restricted"));
        let dr_unstable = self.unstable_dr_bundle_count() > 0;
        if owod_offline || perm_denied || dr_unstable {
            return FleetAttention::Critical;
        }
        let any_mismatch = self.mismatch_count() > 0;
        let any_perm_action = self.permissions_needing_action_count() > 0;
        let ptyd_offline = self
            .daemons
            .iter()
            .find(|d| d.service_id == "ptyd")
            .is_some_and(|d| !d.online);
        if any_mismatch || any_perm_action || ptyd_offline {
            FleetAttention::Warning
        } else {
            FleetAttention::Ok
        }
    }

    /// Concise one-line health readout for the Settings `owod.system_health` card.
    #[must_use]
    pub fn health_summary_line(&self) -> String {
        let online = self.daemons.iter().filter(|d| d.online).count();
        let total = self.daemons.len();
        let mismatches = self.mismatch_count();
        let perm_actions = self.permissions_needing_action_count();
        let dr_unstable = self.unstable_dr_bundle_count();
        let latched = self.latched_folder_rows().len();
        let mut parts = vec![format!("{online}/{total} online")];
        if mismatches > 0 {
            parts.push(format!("{mismatches} version skew"));
        }
        if dr_unstable > 0 {
            parts.push(format!("{dr_unstable} DR warn"));
        }
        if latched > 0 {
            parts.push(format!("{latched} folder paused"));
        }
        if perm_actions > 0 {
            parts.push(format!("{perm_actions} perm action"));
        }
        if mismatches == 0 && perm_actions == 0 && dr_unstable == 0 && latched == 0 {
            parts.push("healthy".to_owned());
        }
        parts.join(" · ")
    }
}

/// Single control-plane frame observed in the `Cmd+M x2` Wire Inspector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireFrame {
    pub seq: u64,
    pub ts_ms: u64,
    pub src: String,
    pub dst: String,
    pub method: String,
    pub latency_us: u32,
    pub bytes: usize,
    pub payload: Value,
}

/// Pure deterministic time-travel state computed by `replay_step(state, frame)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplaySummary {
    pub seq: u64,
    pub mode: String,
    pub config_rev: u64,
    pub active_session: String,
    pub link_state: String,
    pub last_method: String,
    pub frame_count: usize,
}

impl Default for ReplaySummary {
    fn default() -> Self {
        Self {
            seq: 0,
            mode: "clean-studio".into(),
            config_rev: 0,
            active_session: "mux-dev".into(),
            link_state: "connected".into(),
            last_method: "none".into(),
            frame_count: 0,
        }
    }
}

/// Pure reducer `step(state, event)` matching `owo replay` (`CHARTER.md` §7).
#[must_use]
pub fn replay_step(mut state: ReplaySummary, frame: &WireFrame) -> ReplaySummary {
    state.seq = frame.seq;
    state.last_method.clone_from(&frame.method);
    state.frame_count = state.frame_count.saturating_add(1);
    if let Some(obj) = frame.payload.as_object() {
        if frame.method == "hello"
            || frame.method == "hello.peer"
            || frame.method == "config.get"
            || frame.method == "config.set"
        {
            if let Some(mode) = obj
                .get("display.biome")
                .or_else(|| obj.get("biome"))
                .or_else(|| obj.get("chrome_style"))
                .or_else(|| obj.get("display_mode"))
                .or_else(|| obj.get("mode"))
                .and_then(Value::as_str)
            {
                state.mode = mode.to_owned();
            }
        }
        if let Some(rev) = obj.get("config_rev").and_then(Value::as_u64) {
            state.config_rev = rev;
        }
        if let Some(sess) = obj.get("session").and_then(Value::as_str) {
            state.active_session = sess.to_owned();
        }
        if let Some(link) = obj.get("link_state").and_then(Value::as_str) {
            state.link_state = link.to_owned();
        }
    }
    state
}

fn is_sensitive_field_name(name: &str) -> bool {
    let norm = name.to_ascii_lowercase().replace('-', "_");
    norm.contains("token")
        || norm.contains("password")
        || norm.contains("passwd")
        || norm.contains("passphrase")
        || norm.contains("secret")
        || norm.contains("authorization")
        || norm.contains("credential")
        || norm.contains("cookie")
        || norm.contains("bearer")
        || norm.contains("jwt")
        || norm.contains("apikey")
        || norm.ends_with("_key")
}

fn scrub_string_value(s: String) -> Value {
    if s.starts_with("keychain://") || s.starts_with("x-owo-secret-ref://") {
        return Value::String(s);
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("bearer ")
        || s.starts_with("ghp_")
        || s.starts_with("gho_")
        || s.starts_with("AKIA")
    {
        return Value::String("[REDACTED]".into());
    }
    Value::String(s)
}

/// Recursively scrubs sensitive JSON keys and raw credential strings so Wire Inspector
/// payloads never expose secrets while keeping benign config key names visible.
#[must_use]
pub fn scrub_wire_payload(val: Value) -> Value {
    match val {
        Value::Object(map) => {
            let sibling_key_sensitive = map
                .get("key")
                .or_else(|| map.get("name"))
                .and_then(Value::as_str)
                .is_some_and(is_sensitive_field_name);
            let mut clean = Map::with_capacity(map.len());
            for (k, v) in map {
                let redact_sibling = sibling_key_sensitive
                    && matches!(k.as_str(), "value" | "old_value" | "new_value");
                if is_sensitive_field_name(&k) || redact_sibling {
                    clean.insert(k, Value::String("[REDACTED]".into()));
                } else {
                    clean.insert(k, scrub_wire_payload(v));
                }
            }
            Value::Object(clean)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(scrub_wire_payload).collect()),
        Value::String(s) => scrub_string_value(s),
        other => other,
    }
}

/// Tab-less Monitor (`Cmd+M`) and Wire Inspector (`Cmd+M x2`) state.
#[derive(Debug, Clone)]
pub struct MonitorWireState {
    mode: MonitorOverlay,
    snapshot: MonitorSnapshot,
    wire_frames: Vec<WireFrame>,
    next_seq: u64,
    wire_filter: String,
    wire_paused: bool,
    wire_scroll_offset: usize,
    selected_seq: Option<u64>,
    replay_seq: Option<u64>,
    live_mode: bool,
    active_pty_session: Option<String>,
    active_pty_fd: Option<i32>,
    shm_attached: bool,
    pub reduce_motion: bool,
    last_wire_visible_rows: Cell<usize>,
    monitor_scroll_offset: f64,
    monitor_max_scroll: Cell<f64>,
    constellation: ConstellationState,
    constellation_clock_ms: u64,
    mux_frame_stats: MuxFrameStats,
}

impl Default for MonitorWireState {
    fn default() -> Self {
        Self::new_live()
    }
}

impl MonitorWireState {
    #[must_use]
    pub fn new() -> Self {
        let mut state = Self {
            mode: MonitorOverlay::Closed,
            snapshot: MonitorSnapshot::default_boring(),
            wire_frames: Vec::new(),
            next_seq: 101,
            wire_filter: String::new(),
            wire_paused: false,
            wire_scroll_offset: 0,
            selected_seq: None,
            replay_seq: None,
            live_mode: false,
            active_pty_session: None,
            active_pty_fd: None,
            shm_attached: false,
            reduce_motion: false,
            last_wire_visible_rows: Cell::new(DEFAULT_WIRE_TABLE_VISIBLE_ROWS),
            monitor_scroll_offset: 0.0,
            monitor_max_scroll: Cell::new(0.0),
            constellation: ConstellationState::new(),
            constellation_clock_ms: 0,
            mux_frame_stats: MuxFrameStats::default(),
        };
        state.record_wire_frame(
            24_841_102,
            "owo-mux",
            "owod",
            "hello.peer",
            118,
            196,
            json!({ "proto": "owo-ctl/2.0", "auth": "LOCAL_PEERTOKEN", "mode": "clean-studio", "token": "ghp_audit_placeholder" }),
        );
        state.record_wire_frame(
            24_841_148,
            "owo-mux",
            "owod",
            "config.get",
            84,
            312,
            json!({ "db": "~/.owo/db/owo.db", "config_rev": 42, "mode": "clean-studio" }),
        );
        state.record_wire_frame(
            24_841_210,
            "owo-authd",
            "owod",
            "auth.status",
            242,
            540,
            json!({ "gh": "cde(fresh)", "aws": "prod(expiring)", "secret_ref": "x-owo-secret-ref://owo-authd/default" }),
        );
        state.record_wire_frame(
            24_841_405,
            "owo-ptyd",
            "owo-mux",
            "pty.attach_fd",
            194,
            128,
            json!({ "session": "mux-dev", "transport": "SCM_RIGHTS socketpair", "fd": 14, "rtt_ms": 0.24 }),
        );
        state.record_wire_frame(
            24_841_812,
            "owo-buddyd",
            "owo-mux",
            "buddy.state",
            156,
            224,
            json!({ "brain": "code", "rss_mb": 14, "sprite": "owo_bot", "pose": "waving" }),
        );
        state.record_wire_frame(
            24_842_044,
            "owo-hw-broker",
            "owo-terminal",
            "hw.frame_rgb565",
            620,
            4096,
            json!({ "vid": "0x303A", "panel": "600x450 QSPI AMOLED", "settle_ms": 250 }),
        );
        state.record_wire_frame(
            24_842_310,
            "owo-ptyd",
            "owo-mux",
            "link.degraded",
            310,
            184,
            json!({ "session": "mux-dev", "host": "aws-ssm", "link_state": "disconnected", "scrollback": "preserved" }),
        );
        state.record_wire_frame(
            24_842_688,
            "owo-speak",
            "owo-mux",
            "speak.rms_shm",
            62,
            96,
            json!({ "transport": "SCM_RIGHTS 4KiB shm", "encrypt": false, "storage": "0600-sqlite" }),
        );
        // Settle fixture seed counts without leaving stale t=0 pulses active.
        state
            .constellation
            .sync_to_replay(&state.wire_frames, None, 0, false);
        state
    }

    /// Creates a truthful live Monitor / Wire Inspector state (`OwO-Workshop/owo-core-v2#95`):
    /// starts with ZERO synthetic wire frames, ZERO fabricated daemon/agent metrics, and real
    /// live PTY fd / SHM attachment status.
    #[must_use]
    pub fn new_live() -> Self {
        Self {
            mode: MonitorOverlay::Closed,
            snapshot: MonitorSnapshot::empty_live(),
            wire_frames: Vec::new(),
            next_seq: 1,
            wire_filter: String::new(),
            wire_paused: false,
            wire_scroll_offset: 0,
            selected_seq: None,
            replay_seq: None,
            live_mode: true,
            active_pty_session: None,
            active_pty_fd: None,
            shm_attached: false,
            reduce_motion: false,
            last_wire_visible_rows: Cell::new(DEFAULT_WIRE_TABLE_VISIBLE_ROWS),
            monitor_scroll_offset: 0.0,
            monitor_max_scroll: Cell::new(0.0),
            constellation: ConstellationState::new(),
            constellation_clock_ms: 0,
            mux_frame_stats: MuxFrameStats::default(),
        }
    }

    /// Returns the pure Product Constellation reducer state.
    #[must_use]
    pub const fn constellation(&self) -> &ConstellationState {
        &self.constellation
    }

    /// Returns the latest delivered Mux FPS & render timing stats displayed in the Wire Inspector.
    #[must_use]
    pub const fn mux_frame_stats(&self) -> MuxFrameStats {
        self.mux_frame_stats
    }

    /// Updates the live Mux FPS readout without scheduling any animation timer or host wake.
    pub fn set_mux_frame_stats(&mut self, stats: MuxFrameStats) {
        self.mux_frame_stats = stats;
    }

    /// Updates the monotonic clock domain used when stepping constellation pulses and error flashes.
    pub fn set_constellation_clock_ms(&mut self, now_ms: u64) {
        self.constellation_clock_ms = self.constellation_clock_ms.max(now_ms);
    }

    /// Updates `reduce_motion` and immediately reconciles active or scrubbed constellation state.
    pub fn set_reduce_motion(&mut self, reduce: bool) {
        if self.reduce_motion == reduce {
            return;
        }
        self.reduce_motion = reduce;
        if self.replay_seq.is_some() {
            self.constellation.sync_to_replay(
                &self.wire_frames,
                self.replay_seq,
                self.constellation_clock_ms,
                reduce,
            );
        } else if reduce {
            let _ = self
                .constellation
                .advance_to(self.constellation_clock_ms, true);
        }
    }

    /// Advances constellation pulses and error flashes to monotonic clock `now_ms`.
    ///
    /// Returns `true` ONLY while the Wire Inspector is open, `!reduce_motion`, and at least one
    /// pulse or error flash is still animating (`0.0%` idle CPU when closed or quiet).
    pub fn tick_constellation(&mut self, now_ms: u64) -> bool {
        self.constellation_clock_ms = self.constellation_clock_ms.max(now_ms);
        let active = self.constellation.advance_to(now_ms, self.reduce_motion);
        self.mode == MonitorOverlay::WireInspector && active
    }

    /// Toggles `wire_filter` to `service_id` (or clears it when already filtered to `service_id`).
    /// Returns `true` if a filter is now active, `false` if cleared.
    pub fn toggle_constellation_filter(&mut self, service_id: &str) -> bool {
        let trimmed = service_id.trim();
        if trimmed.is_empty() || self.wire_filter.trim().eq_ignore_ascii_case(trimmed) {
            self.set_wire_filter(String::new());
            false
        } else {
            self.set_wire_filter(trimmed.to_owned());
            true
        }
    }

    /// Clears any active service filter on the Wire Inspector stream.
    pub fn clear_constellation_filter(&mut self) {
        self.set_wire_filter(String::new());
    }

    /// Updates the live SCM_RIGHTS footer strip with the real active PTY session/fd and SHM state.
    pub fn set_live_scm_info(
        &mut self,
        session_id: Option<String>,
        pty_fd: Option<i32>,
        shm_attached: bool,
    ) {
        self.active_pty_session = session_id;
        self.active_pty_fd = pty_fd;
        self.shm_attached = shm_attached;
    }

    /// Updates only the active PTY session and file descriptor without clobbering SHM state.
    pub fn set_live_pty_info(&mut self, session_id: Option<String>, pty_fd: Option<i32>) {
        self.active_pty_session = session_id;
        self.active_pty_fd = pty_fd;
    }

    /// Updates only the live Buddy SHM attachment flag without clobbering PTY fd info.
    pub fn set_live_shm_attached(&mut self, attached: bool) {
        self.shm_attached = attached;
    }

    /// Variant `#16` invariant: Monitor and Wire views are strictly tab-less (ZERO tab bar).
    #[must_use]
    pub const fn has_tab_bar(&self) -> bool {
        false
    }

    #[must_use]
    pub const fn mode(&self) -> MonitorOverlay {
        self.mode
    }

    #[must_use]
    pub const fn title(&self) -> &'static str {
        match self.mode {
            MonitorOverlay::Closed => "",
            MonitorOverlay::Monitor => "SYSTEM MONITOR",
            MonitorOverlay::WireInspector => "CONTROL PLANE WIRE",
        }
    }

    #[must_use]
    pub const fn snapshot(&self) -> &MonitorSnapshot {
        &self.snapshot
    }

    pub fn snapshot_mut(&mut self) -> &mut MonitorSnapshot {
        &mut self.snapshot
    }

    #[must_use]
    pub fn wire_frames(&self) -> &[WireFrame] {
        &self.wire_frames
    }

    #[must_use]
    pub fn wire_filter(&self) -> &str {
        &self.wire_filter
    }

    pub fn set_wire_filter(&mut self, query: impl Into<String>) {
        self.wire_filter = query.into();
        self.wire_scroll_offset = self
            .wire_scroll_offset
            .min(self.max_wire_scroll_offset());
    }

    pub fn pop_wire_filter_char(&mut self) {
        self.wire_filter.pop();
        self.wire_scroll_offset = self
            .wire_scroll_offset
            .min(self.max_wire_scroll_offset());
    }

    /// Current top-row scroll offset into the newest-first Wire Inspector frame table.
    #[must_use]
    pub const fn wire_scroll_offset(&self) -> usize {
        self.wire_scroll_offset
    }

    /// Maximum valid scroll offset for the current filtered frame list.
    #[must_use]
    pub fn max_wire_scroll_offset(&self) -> usize {
        self.filtered_frames()
            .len()
            .saturating_sub(self.last_wire_visible_rows.get().max(1))
    }

    /// Scrolls the Wire Inspector frame table by `delta` rows (`+` toward older frames, `-`
    /// toward newest), clamping cleanly to `0..=max_wire_scroll_offset()`.
    pub fn scroll_wire_frames_by(&mut self, delta: isize) -> usize {
        let max_off = self.max_wire_scroll_offset();
        let next = (self.wire_scroll_offset as isize)
            .saturating_add(delta)
            .clamp(0, max_off as isize) as usize;
        self.wire_scroll_offset = next;
        next
    }

    #[must_use]
    pub const fn wire_paused(&self) -> bool {
        self.wire_paused
    }

    pub fn toggle_wire_paused(&mut self) {
        self.wire_paused = !self.wire_paused;
    }

    #[must_use]
    pub const fn selected_seq(&self) -> Option<u64> {
        self.selected_seq
    }

    pub fn select_frame(&mut self, seq: u64) {
        self.selected_seq = Some(seq);
    }

    #[must_use]
    pub const fn replay_seq(&self) -> Option<u64> {
        self.replay_seq
    }

    /// Transitions `Closed -> Monitor -> WireInspector -> Closed` on `Cmd+M`,
    /// and promotes directly to `WireInspector` on rapid double-tap (`is_double == true`).
    pub fn on_cmd_m(&mut self, is_double: bool) -> MonitorOverlay {
        self.mode = if is_double {
            MonitorOverlay::WireInspector
        } else {
            self.mode.on_cmd_m()
        };
        self.mode
    }

    /// Maximum valid vertical scroll offset computed on the most recent Monitor render pass.
    #[must_use]
    pub fn max_monitor_scroll_offset(&self) -> f64 {
        self.monitor_max_scroll.get()
    }

    /// Scrolls the `Cmd+M` Monitor body by `delta_px` (`+` down, `-` up), clamped to
    /// `0.0..=max_monitor_scroll_offset()`.
    pub fn scroll_monitor_by(&mut self, delta_px: f64) -> f64 {
        if !delta_px.is_finite() {
            return self.monitor_scroll_offset;
        }
        let max_off = self.monitor_max_scroll.get().max(0.0);
        let next = (self.monitor_scroll_offset + delta_px).clamp(0.0, max_off);
        self.monitor_scroll_offset = next;
        next
    }

    pub fn close(&mut self) {
        self.mode = MonitorOverlay::Closed;
        self.wire_scroll_offset = 0;
        self.monitor_scroll_offset = 0.0;
    }

    /// Flips intra-menu between `System Monitor` and `Control Plane Wire` when either is open.
    pub fn flip_overlay_mode(&mut self) -> MonitorOverlay {
        self.mode = match self.mode {
            MonitorOverlay::Monitor => MonitorOverlay::WireInspector,
            MonitorOverlay::WireInspector => MonitorOverlay::Monitor,
            MonitorOverlay::Closed => MonitorOverlay::Closed,
        };
        self.mode
    }

    /// Moves the selected Wire Inspector frame cursor by `delta` across filtered frames.
    pub fn step_selected_frame(&mut self, delta: isize) -> Option<u64> {
        let seqs: Vec<u64> = self.filtered_frames().into_iter().map(|f| f.seq).collect();
        if seqs.is_empty() {
            return None;
        }
        let cur = self
            .selected_seq
            .and_then(|s| seqs.iter().position(|&q| q == s))
            .unwrap_or(seqs.len() - 1) as isize;
        let next_idx = (cur + delta).rem_euclid(seqs.len() as isize) as usize;
        let seq = seqs[next_idx];
        self.selected_seq = Some(seq);
        Some(seq)
    }

    /// Appends a scrubbed control-plane frame to the bounded wire ring.
    // Why: public 8-arg wire-recorder signature preserved for shell.rs compatibility.
    #[allow(clippy::too_many_arguments)]
    pub fn record_wire_frame(
        &mut self,
        ts_ms: u64,
        src: &str,
        dst: &str,
        method: &str,
        latency_us: u32,
        bytes: usize,
        payload: Value,
    ) {
        if self.wire_paused {
            return;
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let frame = WireFrame {
            seq,
            ts_ms,
            src: src.to_owned(),
            dst: dst.to_owned(),
            method: method.to_owned(),
            latency_us,
            bytes,
            payload: scrub_wire_payload(payload),
        };
        if self.replay_seq.is_none() {
            self.constellation
                .step(&frame, self.constellation_clock_ms, self.reduce_motion);
        }
        self.wire_frames.push(frame);
        if self.wire_frames.len() > MAX_WIRE_FRAMES {
            let overflow = self.wire_frames.len() - MAX_WIRE_FRAMES;
            self.wire_frames.drain(0..overflow);
            let mut replay_clamped = false;
            if let Some(first) = self.wire_frames.first().map(|f| f.seq) {
                if let Some(ref mut rseq) = self.replay_seq {
                    if *rseq < first {
                        *rseq = first;
                        replay_clamped = true;
                    }
                }
                if let Some(ref mut sseq) = self.selected_seq {
                    if *sseq < first {
                        *sseq = first;
                    }
                }
            }
            if replay_clamped {
                self.constellation.sync_to_replay(
                    &self.wire_frames,
                    self.replay_seq,
                    self.constellation_clock_ms,
                    self.reduce_motion,
                );
            }
        }
        if self.replay_seq.is_none() {
            self.selected_seq = Some(seq);
        }
    }

    /// Converts a live `owod` `log.record` notification into a scrubbed [`WireFrame`] entry at
    /// monotonic host timestamp `now_ms` so constellation pulse expiry stays in one clock domain.
    pub fn ingest_log_record_at(&mut self, record: &Map<String, Value>, now_ms: u64) {
        self.set_constellation_clock_ms(now_ms);
        self.ingest_log_record(record);
    }

    /// Converts a live `owod` `log.record` notification (including `metric.<name>` debug timings
    /// carrying `payload.duration_us`) into a scrubbed [`WireFrame`] entry.
    pub fn ingest_log_record(&mut self, record: &Map<String, Value>) {
        if self.wire_paused {
            return;
        }
        let obj = if record.contains_key("message") || record.contains_key("service") {
            record
        } else {
            record
                .get("record")
                .or_else(|| record.get("data"))
                .and_then(Value::as_object)
                .unwrap_or(record)
        };
        let ts_ms = obj.get("ts_ms").and_then(Value::as_u64).unwrap_or(0);
        let src = obj
            .get("service")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("owod");
        let dst = if src == "owod" { "owo-mux" } else { "owod" };
        let method = obj
            .get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("log.record");
        let latency_us = extract_duration_us(obj);
        let payload_val = Value::Object(obj.clone());
        let bytes = serde_json::to_vec(&payload_val).map_or(0, |buf| buf.len());
        self.record_wire_frame(ts_ms, src, dst, method, latency_us, bytes, payload_val);
    }

    #[must_use]
    pub fn filtered_frames(&self) -> Vec<&WireFrame> {
        let q = self.wire_filter.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.wire_frames.iter().collect();
        }
        self.wire_frames
            .iter()
            .filter(|f| {
                f.method.to_ascii_lowercase().contains(&q)
                    || f.src.to_ascii_lowercase().contains(&q)
                    || f.dst.to_ascii_lowercase().contains(&q)
                    || f.seq.to_string().contains(&q)
            })
            .collect()
    }

    /// Returns `(p50_us, p99_us)` latency across recorded wire frames.
    #[must_use]
    pub fn latency_percentiles_us(&self) -> (u32, u32) {
        if self.wire_frames.is_empty() {
            return (0, 0);
        }
        let mut lats: Vec<u32> = self.wire_frames.iter().map(|f| f.latency_us).collect();
        lats.sort_unstable();
        let p50 = lats[lats.len() / 2];
        let p99_idx = ((lats.len() * 99) / 100).min(lats.len() - 1);
        let p99 = lats[p99_idx];
        (p50, p99)
    }

    /// Deterministic time-travel replay summary up to the active scrubber sequence.
    #[must_use]
    pub fn replay_summary(&self) -> ReplaySummary {
        let max_seq = self.wire_frames.last().map_or(0, |f| f.seq);
        let cutoff = self.replay_seq.unwrap_or(max_seq).min(max_seq);
        let mut init = ReplaySummary::default();
        if self.live_mode {
            init.active_session = self
                .active_pty_session
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("—")
                .to_owned();
        }
        self.wire_frames
            .iter()
            .filter(|f| f.seq <= cutoff)
            .fold(init, replay_step)
    }

    pub fn scrub_prev(&mut self) {
        let Some(first) = self.wire_frames.first().map(|f| f.seq) else {
            return;
        };
        let Some(last) = self.wire_frames.last().map(|f| f.seq) else {
            return;
        };
        let cur = self.replay_seq.unwrap_or(last);
        let next = cur.saturating_sub(1).max(first);
        self.replay_seq = Some(next);
        self.selected_seq = Some(next);
        self.constellation.sync_to_replay(
            &self.wire_frames,
            self.replay_seq,
            self.constellation_clock_ms,
            self.reduce_motion,
        );
    }

    pub fn scrub_next(&mut self) {
        let Some(first) = self.wire_frames.first().map(|f| f.seq) else {
            return;
        };
        let Some(last) = self.wire_frames.last().map(|f| f.seq) else {
            return;
        };
        let cur = self.replay_seq.unwrap_or(last).max(first);
        let next = cur.saturating_add(1).clamp(first, last);
        if next >= last {
            self.replay_seq = None;
        } else {
            self.replay_seq = Some(next);
        }
        self.selected_seq = Some(next);
        self.constellation.sync_to_replay(
            &self.wire_frames,
            self.replay_seq,
            self.constellation_clock_ms,
            self.reduce_motion,
        );
    }

    pub fn scrub_to(&mut self, seq: u64) {
        let Some(first) = self.wire_frames.first().map(|f| f.seq) else {
            return;
        };
        let Some(last) = self.wire_frames.last().map(|f| f.seq) else {
            return;
        };
        let clamped = seq.clamp(first, last);
        self.replay_seq = if clamped >= last { None } else { Some(clamped) };
        self.selected_seq = Some(clamped);
        self.constellation.sync_to_replay(
            &self.wire_frames,
            self.replay_seq,
            self.constellation_clock_ms,
            self.reduce_motion,
        );
    }

    /// Scrubs the replay cursor to a normalized fraction in `0.0..=1.0` across recorded frames.
    pub fn scrub_to_fraction(&mut self, frac: f64) {
        let Some(first) = self.wire_frames.first().map(|f| f.seq) else {
            return;
        };
        let Some(last) = self.wire_frames.last().map(|f| f.seq) else {
            return;
        };
        let f = if frac.is_finite() {
            frac.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let span = last.saturating_sub(first);
        let offset = ((span as f64) * f).round().clamp(0.0, span as f64) as u64;
        self.scrub_to(first.saturating_add(offset));
    }

    pub fn resume_live(&mut self) {
        self.replay_seq = None;
        self.selected_seq = self.wire_frames.last().map(|f| f.seq);
        self.constellation.sync_to_replay(
            &self.wire_frames,
            None,
            self.constellation_clock_ms,
            self.reduce_motion,
        );
    }

    /// Appends the biome-overgrown `680px` tab-less System Monitor (`Cmd+M`) or Control Plane Wire
    /// (`Cmd+M x2`) modal at `Z_MODAL_SCRIM` / `Z_MODAL` / `Z_MODAL_ORNAMENT`.
    pub fn append_modal_scene(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        if self.mode == MonitorOverlay::Closed
            || !viewport_w.is_finite()
            || !viewport_h.is_finite()
            || viewport_w < 120.0
            || viewport_h < 120.0
        {
            return;
        }
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();

        let modal_w = (viewport_w * 0.94).min(680.0).min(viewport_w);
        let my = (viewport_h * 0.08).floor().clamp(12.0, 72.0);
        let max_modal_h = (viewport_h - my - 16.0).max(120.0);
        let body_w = (modal_w - 28.0).max(60.0);
        let desired_h: f64 = if self.mode == MonitorOverlay::Monitor {
            let needed = self.monitor_content_total_height(
                self.snapshot.telemetry_detail_line_count(),
                body_w,
            ) + 64.0;
            needed.max(578.0)
        } else {
            (viewport_h * 0.83).max(680.0)
        };
        let modal_h = desired_h.min(max_modal_h);
        if modal_w < 120.0 || modal_h < 120.0 {
            return;
        }
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let modal_rect = Rect::new(mx, my, modal_w, modal_h);

        scene.push_quad(
            SceneQuad::new(
                "monitor_scrim",
                "scrim",
                0.0,
                0.0,
                viewport_w,
                viewport_h,
                modal_scrim_color(theme),
            )
            .with_z_layer(Z_MODAL_SCRIM),
        );

        let modal_border = if is_pixel { t.accent } else { t.border };
        let modal_quad = SceneQuad::v16_modal_frame(
            "monitor_modal",
            modal_rect,
            t.panel,
            modal_border,
            &theme.palette_id,
            is_pixel,
        );
        hit_rects.push(modal_quad.to_layout_rect());
        scene.push_quad(modal_quad);

        // Tab-less header bar (strictly ZERO System/Wire tabs)
        let hdr_h = 38.0;
        scene.push_quad(
            SceneQuad::new(
                "monitor_modal_header",
                "decoration",
                mx + 2.0,
                my + 2.0,
                (modal_w - 4.0).max(12.0),
                hdr_h,
                t.panel_2,
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "monitor_modal_header_rule",
                "decoration",
                mx + 2.0,
                my + hdr_h + 1.0,
                (modal_w - 4.0).max(12.0),
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "monitor_modal_icon",
            PxIcon::Hardware,
            Rect::new(mx + 14.0, my + 14.0, 12.0, 12.0),
            Some(t.accent),
            Z_MODAL,
        );
        let close_x = mx + modal_w - 36.0;
        let close_y = my + 8.0;
        let show_fps_pill = self.mode == MonitorOverlay::WireInspector && modal_w >= 260.0;
        let fps_pill_w = 116.0;
        let title_w = if show_fps_pill {
            (modal_w - 76.0 - fps_pill_w - 10.0).max(24.0)
        } else {
            (modal_w - 76.0).max(24.0)
        };
        scene.push_text(SceneText {
            id: "monitor_modal_title".into(),
            x: mx + 32.0,
            y: my + 10.0,
            width: title_w,
            height: 20.0,
            text: self.title().to_owned(),
            font_size: 11.0,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        if show_fps_pill {
            let fps_col = self.mux_frame_stats.color(t);
            let pill_x = close_x - fps_pill_w - 8.0;
            let pill_y = my + 10.0;
            let pill_h = 22.0;
            let pill_radius = if is_pixel { 0.0 } else { 2.0 };
            scene.push_quad(
                SceneQuad::new(
                    "wire_mux_fps_pill",
                    "decoration",
                    pill_x,
                    pill_y,
                    fps_pill_w,
                    pill_h,
                    pill_bg(theme),
                )
                .with_border(fps_col, 1.0)
                .with_radius(pill_radius)
                .with_z_layer(Z_MODAL),
            );
            scene.push_quad(
                SceneQuad::new(
                    "wire_mux_fps_lamp",
                    "decoration",
                    pill_x + 7.0,
                    pill_y + 9.0,
                    4.0,
                    4.0,
                    fps_col,
                )
                .with_z_layer(Z_MODAL),
            );
            scene.push_text(SceneText {
                id: "wire_mux_fps_text".into(),
                x: pill_x + 15.0,
                y: pill_y + 3.0,
                width: (fps_pill_w - 20.0).max(16.0),
                height: 16.0,
                text: self.mux_frame_stats.header_label(),
                font_size: 9.0,
                bold: true,
                color: fps_col,
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
        }
        let close_quad = SceneQuad::new(
            "monitor_close",
            "modal_close",
            close_x,
            close_y,
            26.0,
            26.0,
            pill_bg(theme),
        )
        .with_border(t.border, 2.0)
        .with_z_layer(Z_MODAL);
        hit_rects.push(close_quad.to_layout_rect());
        scene.push_quad(close_quad);
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "monitor_close_icon",
            PxIcon::Close,
            Rect::new(close_x + 8.0, close_y + 8.0, 10.0, 10.0),
            Some(t.text),
            Z_MODAL,
        );

        let mut sink = ModalSink {
            theme,
            scene,
            hit_rects,
        };
        let body_x = mx + 14.0;
        let body_y = my + hdr_h + 12.0;
        let body_w = (modal_w - 28.0).max(60.0);
        let body_max_y = my + modal_h - 12.0;

        match self.mode {
            MonitorOverlay::Closed => {}
            MonitorOverlay::Monitor => {
                self.append_monitor_modal_body(body_x, body_y, body_w, body_max_y, &mut sink);
            }
            MonitorOverlay::WireInspector => {
                self.append_wire_modal_body(
                    body_x,
                    body_y,
                    body_w,
                    body_max_y,
                    viewport_h,
                    &mut sink,
                );
            }
        }

        if is_pixel {
            biome_art::append_modal_ornaments(
                scene,
                theme.biome_art(),
                modal_rect,
                scene.frame_time_ms,
                self.reduce_motion,
            );
        }
    }

    fn monitor_pace_height(&self, detail_count: usize) -> f64 {
        if !self.snapshot.has_agent_telemetry {
            return 0.0;
        }
        let has_gauges = self.snapshot.ctx_pct.is_some()
            || self.snapshot.pace_5h_pct.is_some()
            || self.snapshot.pace_7d_pct.is_some()
            || self.snapshot.pace_delta_pct.is_some();
        if !has_gauges && detail_count == 0 {
            return 0.0;
        }
        let base = if has_gauges { 84.0 } else { 34.0 };
        base + (detail_count as f64) * 16.0 + 10.0
    }

    fn monitor_fleet_section_height(&self) -> f64 {
        let rows = self.snapshot.daemons.len().max(1) as f64;
        38.0 + rows * 26.0
    }

    /// Computes wrapped text lines, button placement, and exact total height for the `⌘M` Health
    /// unstable-DR or pending-DR-audit banner at content width `bw`.
    fn monitor_dr_banner_layout(&self, bw: f64) -> Option<MonitorDrBannerLayout> {
        let app_dr_warns = self.snapshot.app_bundle_dr_warning_names();
        let daemon_dr_warns = self.snapshot.bare_daemon_dr_warning_names();
        let is_pending = if !app_dr_warns.is_empty() || !daemon_dr_warns.is_empty() {
            false
        } else if self.snapshot.is_dr_audit_pending() {
            true
        } else {
            return None;
        };
        let btn_w = 88.0_f64.min((bw - 32.0).max(40.0));
        let stacked = bw < btn_w + 116.0;
        let text_w = if stacked {
            (bw - 32.0).max(40.0)
        } else {
            (bw - 36.0 - btn_w).max(80.0)
        };
        let title_chars = (text_w / 5.6).floor().max(10.0) as usize;
        let desc_chars = (text_w / 5.2).floor().max(10.0) as usize;
        let (title_lines, desc_lines) = if is_pending {
            (
                wrap_text_lines("CODE SIGNING AUDIT PENDING", title_chars, 2),
                wrap_text_lines(
                    "Initial code-signing verification has not completed yet. Click Audit DR to verify signatures and unlock protected folders.",
                    desc_chars,
                    4,
                ),
            )
        } else {
            let mut headline = String::new();
            if !daemon_dr_warns.is_empty() {
                headline.push_str(&format!(
                    "BARE-DAEMON DR WARNING: {}",
                    daemon_dr_warns.join(", ")
                ));
            }
            if !app_dr_warns.is_empty() {
                if !headline.is_empty() {
                    headline.push_str(" · ");
                }
                headline.push_str(&format!("STALE DR: {}", app_dr_warns.join(", ")));
            }
            (
                wrap_text_lines(&headline, title_chars, 4),
                wrap_text_lines(
                    "Re-sign with your Apple Team ID before granting so macOS updates keep TCC grants.",
                    desc_chars,
                    4,
                ),
            )
        };
        let text_h = (title_lines.len().max(1) as f64) * 13.0 + (desc_lines.len() as f64) * 12.0;
        let banner_h = if stacked {
            (14.0 + text_h + 22.0).max(52.0)
        } else {
            (10.0 + text_h).max(34.0)
        };
        Some(MonitorDrBannerLayout {
            title_lines,
            desc_lines,
            is_pending,
            text_w,
            btn_w,
            stacked,
            banner_h,
        })
    }

    /// Computes wrapped text lines, button placement, and exact total height for the `⌘M` Health
    /// latched-folder unlock banner at content width `bw`.
    fn monitor_latch_banner_layout(&self, bw: f64) -> Option<MonitorLatchBannerLayout> {
        let latched_rows = self.snapshot.latched_folder_rows();
        let first_latched = latched_rows.first()?;
        let folder_name = first_latched.folder_display_name().unwrap_or("Folder");
        let btn_w = 148.0_f64.min((bw - 32.0).max(40.0));
        let stacked = bw < btn_w + 116.0;
        let text_w = if stacked {
            (bw - 32.0).max(40.0)
        } else {
            (bw - 36.0 - btn_w).max(80.0)
        };
        let max_chars = (text_w / 5.6).floor().max(10.0) as usize;
        let text = format!(
            "Workspace scan paused for {folder_name} ({}) to prevent macOS prompt storms.",
            first_latched.app_name
        );
        let lines = wrap_text_lines(&text, max_chars, 4);
        let text_h = (lines.len().max(1) as f64) * 13.0;
        let banner_h = if stacked {
            (16.0 + text_h + 22.0).max(48.0)
        } else {
            (12.0 + text_h).max(30.0)
        };
        Some(MonitorLatchBannerLayout {
            bundle_id: first_latched.bundle_id.clone(),
            perm_id: first_latched.id.clone(),
            folder_name: folder_name.to_owned(),
            lines,
            text_w,
            btn_w,
            stacked,
            banner_h,
        })
    }

    fn monitor_permissions_section_height(&self, bw: f64) -> f64 {
        let mut h = 38.0;
        if let Some(dr) = self.monitor_dr_banner_layout(bw) {
            h += dr.banner_h + 4.0;
        }
        if let Some(latch) = self.monitor_latch_banner_layout(bw) {
            h += latch.banner_h + 4.0;
        }
        if self.snapshot.permissions.is_empty() {
            h += 28.0;
        } else {
            h += (self.snapshot.permissions.len() as f64) * 38.0;
        }
        if let Some(ref guide) = self.snapshot.active_permission_guide {
            let steps = guide.steps.len().min(4) as f64;
            h += 76.0 + steps * 14.0 + if guide.status_note.is_some() { 14.0 } else { 0.0 };
        }
        h + 6.0
    }

    fn monitor_content_total_height(&self, detail_count: usize, bw: f64) -> f64 {
        (194.0 + 10.0)
            + self.monitor_pace_height(detail_count)
            + (self.monitor_fleet_section_height() + 10.0)
            + self.monitor_permissions_section_height(bw)
    }

    fn append_monitor_modal_body(
        &self,
        bx: f64,
        body_top: f64,
        bw: f64,
        max_y: f64,
        sink: &mut ModalSink<'_>,
    ) {
        let view_h = (max_y - body_top).max(1.0);
        let detail_lines = if self.snapshot.has_agent_telemetry {
            self.snapshot.telemetry_detail_lines()
        } else {
            Vec::new()
        };
        let pace_total = self.monitor_pace_height(detail_lines.len());
        let initial_total_h = self.monitor_content_total_height(detail_lines.len(), bw);
        let needs_scrollbar = initial_total_h - view_h > 0.5;
        let content_w = if needs_scrollbar {
            (bw - PIXEL_SCROLLBAR_WIDTH - 6.0).max(80.0)
        } else {
            bw
        };
        let total_h = if needs_scrollbar {
            self.monitor_content_total_height(detail_lines.len(), content_w)
        } else {
            initial_total_h
        };
        let max_scroll = (total_h - view_h).max(0.0);
        self.monitor_max_scroll.set(max_scroll);
        let scroll = self.monitor_scroll_offset.clamp(0.0, max_scroll);

        let mut cy = body_top - scroll;
        // Section 1: Compute & Memory (skip cleanly when scrolled above the viewport; always advance cy)
        if cy >= body_top && cy + 194.0 <= max_y {
            let _ = self.append_compute_memory_section(bx, cy, content_w, max_y, sink);
        }
        cy += 194.0 + 10.0;
        // Section 2: Agent Context & Pace
        if pace_total > 0.0 {
            let pace_box_h = pace_total - 10.0;
            if cy >= body_top && cy + pace_box_h <= max_y {
                let _ = self.append_pace_section(bx, cy, content_w, max_y, detail_lines, sink);
            }
            cy += pace_total;
        }
        // Section 3: System Health & Versions (row-level viewport clipping so partial scroll works smoothly)
        cy = self.append_fleet_section(bx, cy, content_w, body_top, max_y, sink);
        // Section 4: macOS Permissions (dynamic from `<svc>:permissions`)
        self.append_permissions_section(bx, cy, content_w, body_top, max_y, sink);

        if max_scroll > 0.5 {
            let t = &sink.theme.tokens;
            let _ = push_pixel_scrollbar(
                sink.scene,
                "monitor_body_scroll",
                PixelScrollbarParams {
                    track_rect: Rect::new(
                        bx + bw - PIXEL_SCROLLBAR_WIDTH,
                        body_top,
                        PIXEL_SCROLLBAR_WIDTH,
                        view_h,
                    ),
                    total: total_h,
                    visible: view_h,
                    offset: scroll,
                    border: t.border,
                    thumb: t.accent,
                    is_pixel: sink.theme.is_pixel(),
                    z_layer: Z_MODAL,
                },
            );
        }
    }

    fn append_compute_memory_section(
        &self,
        bx: f64,
        cy: f64,
        bw: f64,
        max_y: f64,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let t = &sink.theme.tokens;
        let comp_h = 194.0;
        if cy + comp_h > max_y {
            return cy;
        }
        sink.scene.push_quad(
            SceneQuad::new(
                "monitor_compute_sec",
                "decoration",
                bx,
                cy,
                bw,
                comp_h,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );
        let (p_cores, e_cores) = if self.snapshot.cpu_p_core_count > 0
            && self.snapshot.cpu_e_core_count > 0
        {
            (self.snapshot.cpu_p_core_count, self.snapshot.cpu_e_core_count)
        } else if self.live_mode {
            crate::live_data::host_cpu_cluster_topology()
        } else {
            (0, 0)
        };
        let cluster_pcts = crate::live_data::compute_cluster_pcts_from_per_core(
            &self.snapshot.cpu_cores,
            p_cores,
            e_cores,
        );
        let cpu_header_subtitle = if let Some((p_pct, e_pct)) = cluster_pcts {
            format!("P:{p_pct}% E:{e_pct}% | {} CORES", self.snapshot.cpu_cores.len())
        } else {
            let avg_cpu = if self.snapshot.cpu_cores.is_empty() {
                0
            } else {
                let sum: usize = self
                    .snapshot
                    .cpu_cores
                    .iter()
                    .map(|&c| usize::from(c))
                    .sum();
                sum / self.snapshot.cpu_cores.len()
            };
            format!("CPU {avg_cpu}% | {} CORES", self.snapshot.cpu_cores.len())
        };
        let content_y = append_modal_section_header(
            sink,
            "monitor_compute",
            bx + 10.0,
            cy + 7.0,
            (bw - 20.0).max(24.0),
            "COMPUTE & MEMORY",
            &cpu_header_subtitle,
        );

        // Per-core vertical bar boxes C0..CN (up to 16 cores on Apple Silicon; 28px track)
        let cores_x = bx + 10.0;
        let cores_w = (bw - 20.0).max(24.0);
        let track_h = 28.0;
        let track_fill = subtle_track_bg(sink.theme);
        if self.snapshot.cpu_cores.is_empty() {
            sink.scene.push_text(SceneText {
                id: "monitor_modal_cores_empty".into(),
                x: cores_x,
                y: content_y + 6.0,
                width: cores_w,
                height: 16.0,
                text: "Sampling per-core CPU telemetry...".into(),
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
        } else {
            let n = self.snapshot.cpu_cores.len().clamp(1, 16);
            let gap = if n > 8 {
                4.0
            } else {
                6.0_f64.min(cores_w * 0.025)
            };
            let bar_w = ((cores_w - gap * (n as f64 - 1.0)) / (n as f64)).max(4.0);
            for (idx, &pct) in self.snapshot.cpu_cores.iter().take(16).enumerate() {
                let cx = cores_x + (idx as f64) * (bar_w + gap);
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("monitor_modal_core_track_{idx}"),
                        "decoration",
                        cx,
                        content_y,
                        bar_w,
                        track_h,
                        track_fill,
                    )
                    .with_border(t.border, 1.0)
                    .with_z_layer(Z_MODAL),
                );
                let frac = f64::from(pct.min(100)) / 100.0;
                let fh = ((track_h - 2.0) * frac).max(2.0);
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("monitor_modal_core_fill_{idx}"),
                        "decoration",
                        cx + 1.0,
                        content_y + track_h - 1.0 - fh,
                        (bar_w - 2.0).max(2.0),
                        fh,
                        if pct >= 75 { t.warn } else { t.ok },
                    )
                    .with_z_layer(Z_MODAL),
                );
                let core_label = if cluster_pcts.is_some() {
                    let e_n = usize::from(e_cores);
                    if idx < e_n {
                        format!("E{idx}")
                    } else {
                        format!("P{}", idx - e_n)
                    }
                } else {
                    format!("C{idx}")
                };
                sink.scene.push_text(SceneText {
                    id: format!("monitor_modal_core_lbl_{idx}"),
                    x: cx,
                    y: content_y + track_h + 2.0,
                    width: bar_w,
                    height: 14.0,
                    text: core_label,
                    font_size: if n > 8 { 8.0 } else { 9.0 },
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Center,
                    z_layer: Z_MODAL,
                });
            }
        }

        // Stacked RAM bar (Active orange + Wired amber + Cached green) + compact legend
        let ram_y = content_y + track_h + 22.0;
        let ram = compute_ram_segments(&self.snapshot, cores_w);
        let wired_amber = ColorRgba::rgb(0xf5, 0x9e, 0x0b);
        sink.scene.push_text(SceneText {
            id: "monitor_ram_lbl".into(),
            x: cores_x,
            y: ram_y,
            width: 80.0,
            height: 14.0,
            text: "RAM".into(),
            font_size: 9.5,
            bold: true,
            color: t.text,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        sink.scene.push_text(SceneText {
            id: "monitor_ram_val".into(),
            x: cores_x + 80.0,
            y: ram_y,
            width: (cores_w - 80.0).max(40.0),
            height: 14.0,
            text: format!("{:.1} / {:.0} GB", ram.used_gb, ram.total_gb),
            font_size: 9.5,
            bold: false,
            color: t.text,
            align: TextAlign::Right,
            z_layer: Z_MODAL,
        });
        let track_y = ram_y + 16.0;
        let ram_bar_h = 7.0;
        sink.scene.push_quad(
            SceneQuad::new(
                "monitor_modal_ram_track",
                "decoration",
                cores_x,
                track_y,
                cores_w,
                ram_bar_h,
                track_fill,
            )
            .with_z_layer(Z_MODAL),
        );
        if ram.active_w > 0.0 {
            sink.scene.push_quad(
                SceneQuad::new(
                    "monitor_modal_ram_active",
                    "decoration",
                    cores_x,
                    track_y,
                    ram.active_w,
                    ram_bar_h,
                    t.accent,
                )
                .with_z_layer(Z_MODAL),
            );
        }
        if ram.wired_w > 0.0 {
            sink.scene.push_quad(
                SceneQuad::new(
                    "monitor_modal_ram_wired",
                    "decoration",
                    cores_x + ram.active_w,
                    track_y,
                    ram.wired_w,
                    ram_bar_h,
                    wired_amber,
                )
                .with_z_layer(Z_MODAL),
            );
        }
        if ram.cached_w > 0.0 {
            sink.scene.push_quad(
                SceneQuad::new(
                    "monitor_modal_ram_cached",
                    "decoration",
                    cores_x + ram.active_w + ram.wired_w,
                    track_y,
                    ram.cached_w,
                    ram_bar_h,
                    t.ok,
                )
                .with_z_layer(Z_MODAL),
            );
        }

        let legend_y = track_y + 11.0;
        let legend_items = [
            (format!("App {:.1} GB", ram.active_gb), t.accent),
            (format!("Wired {:.1} GB", ram.wired_gb), wired_amber),
            (format!("Compressed {:.1} GB", ram.cached_gb), t.ok),
        ];
        let mut lx = cores_x;
        for (li, (lbl, col)) in legend_items.iter().enumerate() {
            let item_w = (lbl.len() as f64 * 5.6 + 14.0).min(cores_w / 3.0);
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("monitor_ram_leg_sq_{li}"),
                    "decoration",
                    lx,
                    legend_y + 4.0,
                    6.0,
                    6.0,
                    *col,
                )
                .with_z_layer(Z_MODAL),
            );
            sink.scene.push_text(SceneText {
                id: format!("monitor_ram_leg_txt_{li}"),
                x: lx + 10.0,
                y: legend_y,
                width: (item_w - 10.0).max(20.0),
                height: 14.0,
                text: lbl.clone(),
                font_size: 9.0,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            lx += item_w + 10.0;
        }

        // Side-by-side External SSD (left, green) and System SSD (right, orange)
        let ssd_y = legend_y + 20.0;
        let half_w = ((cores_w - 12.0) * 0.5).max(24.0);
        let has_ext = self.snapshot.ext_ssd_total_tb > 0.0;
        let ext_frac = if has_ext {
            (f64::from(self.snapshot.ext_ssd_used_gb)
                / (f64::from(self.snapshot.ext_ssd_total_tb) * 1000.0))
                .clamp(0.0, 1.0)
        } else {
            0.0
        };
        let sys_frac = if self.snapshot.sys_ssd_total_gb > 0.0 {
            (f64::from(self.snapshot.sys_ssd_used_gb) / f64::from(self.snapshot.sys_ssd_total_gb))
                .clamp(0.0, 1.0)
        } else {
            f64::from(self.snapshot.ssd_used_pct.min(100)) / 100.0
        };
        let ext_title = self
            .snapshot
            .ext_ssd_label
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("External SSD");
        let ext_val = if has_ext {
            format!(
                "{:.0} GB / {:.1} TB",
                self.snapshot.ext_ssd_used_gb, self.snapshot.ext_ssd_total_tb
            )
        } else {
            "None mounted".to_owned()
        };
        let ssd_specs = [
            (ext_title, ext_val, ext_frac, t.ok),
            (
                "System SSD",
                format!(
                    "{:.0} / {:.0} GB",
                    self.snapshot.sys_ssd_used_gb, self.snapshot.sys_ssd_total_gb
                ),
                sys_frac,
                t.accent,
            ),
        ];
        for (si, (title, val, frac, col)) in ssd_specs.iter().enumerate() {
            let sx = cores_x + (si as f64) * (half_w + 12.0);
            sink.scene.push_text(SceneText {
                id: format!("monitor_ssd_lbl_{si}"),
                x: sx,
                y: ssd_y,
                width: half_w * 0.5,
                height: 14.0,
                text: (*title).to_owned(),
                font_size: 9.5,
                bold: true,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("monitor_ssd_val_{si}"),
                x: sx + half_w * 0.5,
                y: ssd_y,
                width: half_w * 0.5,
                height: 14.0,
                text: val.clone(),
                font_size: 9.5,
                bold: false,
                color: t.text,
                align: TextAlign::Right,
                z_layer: Z_MODAL,
            });
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("monitor_ssd_track_{si}"),
                    "decoration",
                    sx,
                    ssd_y + 16.0,
                    half_w,
                    7.0,
                    track_fill,
                )
                .with_z_layer(Z_MODAL),
            );
            let fill_w = if *frac <= 0.0 {
                0.0
            } else {
                (half_w * frac.clamp(0.0, 1.0)).max(2.0)
            };
            if fill_w > 0.0 {
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("monitor_ssd_fill_{si}"),
                        "decoration",
                        sx,
                        ssd_y + 16.0,
                        fill_w,
                        7.0,
                        *col,
                    )
                    .with_z_layer(Z_MODAL),
                );
            }
        }
        cy + comp_h + 10.0
    }

    fn append_pace_section(
        &self,
        bx: f64,
        cy: f64,
        bw: f64,
        max_y: f64,
        detail_lines: Vec<String>,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let t = &sink.theme.tokens;
        if !self.snapshot.has_agent_telemetry {
            return cy;
        }
        // Pillar 6 truthful omission: collect ONLY populated columns, never fake `0%`.
        let mut columns: Vec<(&'static str, String, f64, String, ColorRgba)> = Vec::with_capacity(4);
        if let Some(raw) = self.snapshot.ctx_pct {
            let pct = raw.min(100);
            let col = if pct > 85 {
                t.err
            } else if pct >= 75 {
                t.warn
            } else {
                t.accent
            };
            columns.push((
                "CTX",
                format!("{pct}%"),
                f64::from(pct) / 100.0,
                "active session".to_owned(),
                col,
            ));
        }
        if let Some(raw) = self.snapshot.pace_5h_pct {
            let pct = raw.min(100);
            let col = if pct > 85 {
                t.err
            } else if pct >= 75 {
                t.warn
            } else {
                t.ok
            };
            columns.push((
                "5H PACE",
                format!("{pct}%"),
                f64::from(pct) / 100.0,
                self.snapshot.pace_5h_reset.clone().unwrap_or_default(),
                col,
            ));
        }
        if let Some(raw) = self.snapshot.pace_7d_pct {
            let pct = raw.min(100);
            let col = if pct > 85 {
                t.err
            } else if pct >= 75 {
                t.warn
            } else {
                t.ok
            };
            columns.push((
                "7D PACE",
                format!("{pct}%"),
                f64::from(pct) / 100.0,
                self.snapshot.pace_7d_reset.clone().unwrap_or_default(),
                col,
            ));
        }
        if let Some(delta) = self.snapshot.pace_delta_pct {
            let clamped = delta.clamp(-100, 100);
            let val_text = if clamped > 0 {
                format!("+{clamped}%")
            } else {
                format!("{clamped}%")
            };
            let (col, sub) = if clamped >= 0 {
                (t.ok, "under pace".to_owned())
            } else if clamped <= -15 {
                (t.err, "over pace".to_owned())
            } else {
                (t.warn, "above pace".to_owned())
            };
            let frac = f64::from((50 + clamped).clamp(0, 100)) / 100.0;
            columns.push(("PACE", val_text, frac, sub, col));
        }
        if columns.is_empty() && detail_lines.is_empty() {
            return cy;
        }
        let base_h = if columns.is_empty() { 34.0 } else { 84.0 };
        let pace_h = base_h + (detail_lines.len() as f64) * 16.0;
        if cy + pace_h > max_y {
            return cy;
        }
        sink.scene.push_quad(
            SceneQuad::new(
                "monitor_pace_sec",
                "decoration",
                bx,
                cy,
                bw,
                pace_h,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );
        let content_y = append_modal_section_header(
            sink,
            "monitor_pace",
            bx + 10.0,
            cy + 7.0,
            (bw - 20.0).max(24.0),
            "AGENT CONTEXT & PACE",
            &self.snapshot.session_label,
        );
        let pace_x = bx + 10.0;
        if !columns.is_empty() {
            let col_gap = 10.0;
            let col_count = columns.len() as f64;
            let pace_w = ((bw - 20.0 - col_gap * (col_count - 1.0)) / col_count).max(24.0);
            let track_fill = subtle_track_bg(sink.theme);
            for (pi, (lbl, val_str, frac, sub, col)) in columns.iter().enumerate() {
                let px = pace_x + (pi as f64) * (pace_w + col_gap);
                sink.scene.push_text(SceneText {
                    id: format!("monitor_pace_lbl_{pi}"),
                    x: px,
                    y: content_y,
                    width: pace_w * 0.62,
                    height: 14.0,
                    text: (*lbl).to_owned(),
                    font_size: 9.5,
                    bold: true,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                sink.scene.push_text(SceneText {
                    id: format!("monitor_pace_pct_{pi}"),
                    x: px + pace_w * 0.62,
                    y: content_y,
                    width: pace_w * 0.38,
                    height: 14.0,
                    text: val_str.clone(),
                    font_size: 9.5,
                    bold: false,
                    color: t.text,
                    align: TextAlign::Right,
                    z_layer: Z_MODAL,
                });
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("monitor_pace_track_{pi}"),
                        "decoration",
                        px,
                        content_y + 16.0,
                        pace_w,
                        7.0,
                        track_fill,
                    )
                    .with_z_layer(Z_MODAL),
                );
                let fill_w = if *frac <= 0.0 {
                    0.0
                } else {
                    (pace_w * frac.clamp(0.0, 1.0)).max(2.0).min(pace_w)
                };
                if fill_w > 0.0 {
                    sink.scene.push_quad(
                        SceneQuad::new(
                            format!("monitor_pace_fill_{pi}"),
                            "decoration",
                            px,
                            content_y + 16.0,
                            fill_w,
                            7.0,
                            *col,
                        )
                        .with_z_layer(Z_MODAL),
                    );
                }
                if !sub.is_empty() {
                    sink.scene.push_text(SceneText {
                        id: format!("monitor_pace_sub_{pi}"),
                        x: px,
                        y: content_y + 26.0,
                        width: pace_w,
                        height: 14.0,
                        text: sub.clone(),
                        font_size: 8.5,
                        bold: false,
                        color: t.muted,
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                }
            }
        }
        let detail_start_y = if columns.is_empty() {
            content_y
        } else {
            content_y + 44.0
        };
        for (di, line) in detail_lines.into_iter().enumerate() {
            sink.scene.push_text(SceneText {
                id: format!("monitor_tele_detail_{di}"),
                x: pace_x,
                y: detail_start_y + (di as f64) * 16.0,
                width: (bw - 20.0).max(24.0),
                height: 14.0,
                text: line,
                font_size: 8.5,
                bold: false,
                color: if di == 0 { t.text } else { t.muted },
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
        }
        cy + pace_h + 10.0
    }

    fn append_fleet_section(
        &self,
        bx: f64,
        cy: f64,
        bw: f64,
        min_y: f64,
        max_y: f64,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let t = &sink.theme.tokens;
        let fleet_h = self.monitor_fleet_section_height();
        let next_cy = cy + fleet_h + 10.0;
        let vis_top = cy.max(min_y);
        let vis_bot = (cy + fleet_h).min(max_y);
        if vis_bot - vis_top < 20.0 {
            return next_cy;
        }
        sink.scene.push_quad(
            SceneQuad::new(
                "monitor_fleet_sec",
                "decoration",
                bx,
                vis_top,
                bw,
                vis_bot - vis_top,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );
        let online_cnt = self.snapshot.daemons.iter().filter(|d| d.online).count();
        let mismatches = self.snapshot.mismatch_count();
        let show_update_btn = mismatches > 0 || self.snapshot.updater_cutting_edge;
        let hdr_y = cy + 7.0;
        let hdr_right = if mismatches > 0 {
            format!(
                "{online_cnt}/{} ONLINE · {mismatches} SKEW",
                self.snapshot.daemons.len()
            )
        } else {
            format!("{online_cnt} / {} ONLINE", self.snapshot.daemons.len())
        };
        let mut row_y = cy + 31.0;
        if hdr_y >= min_y && hdr_y + 22.0 <= max_y {
            let hdr_w = if show_update_btn {
                (bw - 110.0).max(24.0)
            } else {
                (bw - 20.0).max(24.0)
            };
            row_y = append_modal_section_header(
                sink,
                "monitor_fleet",
                bx + 10.0,
                hdr_y,
                hdr_w,
                "SYSTEM HEALTH & VERSIONS",
                &hdr_right,
            );
            if show_update_btn {
                let btn_w = 84.0;
                let btn_x = bx + bw - 10.0 - btn_w;
                let btn_lbl = if self.snapshot.updater_running {
                    "Updating…"
                } else {
                    "Update Now"
                };
                append_monitor_action_button(
                    sink,
                    "monitor_update_now",
                    Rect::new(btn_x, hdr_y - 1.0, btn_w, 18.0),
                    btn_lbl,
                    mismatches > 0,
                );
            }
        }

        let row_h = 22.0;
        let row_gap = 4.0;
        let row_bg = daemon_row_bg(sink.theme);
        let name_w = (bw * 0.25).clamp(72.0, 148.0);
        let ver_w = (bw * 0.22).clamp(68.0, 130.0);
        let state_w = (bw * 0.13).clamp(44.0, 82.0);
        let action_btn_w = 64.0;
        let cpu_w = (bw * 0.13).clamp(42.0, 74.0);
        let mem_w = (bw * 0.10).clamp(36.0, 56.0);
        for daemon in &self.snapshot.daemons {
            if row_y >= min_y && row_y + row_h <= max_y {
                let perm_needs_restart = self.snapshot.permissions.iter().any(|p| {
                    p.service_id == daemon.service_id && p.status == "granted" && p.requires_restart
                });
                let show_restart = daemon.service_id != "owod"
                    && (!daemon.online || daemon.version_mismatch || perm_needs_restart);
                let pip_col = if !daemon.online {
                    t.idle
                } else if daemon.version_mismatch || perm_needs_restart {
                    t.warn
                } else {
                    t.ok
                };
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("monitor_modal_daemon_{}", daemon.name),
                        "decoration",
                        bx + 10.0,
                        row_y,
                        (bw - 20.0).max(24.0),
                        row_h,
                        row_bg,
                    )
                    .with_border(
                        if daemon.version_mismatch {
                            t.warn
                        } else {
                            t.border
                        },
                        1.0,
                    )
                    .with_z_layer(Z_MODAL),
                );
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("monitor_modal_daemon_pip_{}", daemon.name),
                        "decoration",
                        bx + 18.0,
                        row_y + 8.0,
                        6.0,
                        6.0,
                        pip_col,
                    )
                    .with_z_layer(Z_MODAL),
                );
                sink.scene.push_text(SceneText {
                    id: format!("monitor_modal_daemon_name_{}", daemon.name),
                    x: bx + 30.0,
                    y: row_y + 3.0,
                    width: name_w,
                    height: 16.0,
                    text: daemon.name.clone(),
                    font_size: 9.5,
                    bold: true,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                sink.scene.push_text(SceneText {
                    id: format!("monitor_modal_daemon_ver_{}", daemon.name),
                    x: bx + 32.0 + name_w,
                    y: row_y + 3.0,
                    width: ver_w,
                    height: 16.0,
                    text: daemon.version_commit_label(),
                    font_size: 8.5,
                    bold: false,
                    color: if daemon.version_mismatch {
                        t.warn
                    } else {
                        t.muted
                    },
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                let state_text = if !daemon.online {
                    "offline"
                } else if daemon.version_mismatch {
                    "skew"
                } else if perm_needs_restart {
                    "restart"
                } else {
                    "online"
                };
                let state_col = if !daemon.online {
                    t.muted
                } else if daemon.version_mismatch || perm_needs_restart {
                    t.warn
                } else {
                    t.ok
                };
                let metrics_right = if show_restart {
                    bx + bw - 18.0 - action_btn_w - 6.0
                } else {
                    bx + bw - 16.0
                };
                sink.scene.push_text(SceneText {
                    id: format!("monitor_modal_daemon_state_{}", daemon.name),
                    x: (metrics_right - mem_w - cpu_w - state_w - 6.0)
                        .max(bx + 32.0 + name_w + ver_w),
                    y: row_y + 3.0,
                    width: state_w,
                    height: 16.0,
                    text: state_text.to_owned(),
                    font_size: 9.0,
                    bold: daemon.version_mismatch,
                    color: state_col,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                sink.scene.push_text(SceneText {
                    id: format!("monitor_modal_daemon_cpu_{}", daemon.name),
                    x: metrics_right - mem_w - cpu_w - 2.0,
                    y: row_y + 3.0,
                    width: cpu_w,
                    height: 16.0,
                    text: format!("{:.1}% CPU", daemon.cpu_pct),
                    font_size: 9.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Right,
                    z_layer: Z_MODAL,
                });
                sink.scene.push_text(SceneText {
                    id: format!("monitor_modal_daemon_mem_{}", daemon.name),
                    x: metrics_right - mem_w,
                    y: row_y + 3.0,
                    width: mem_w,
                    height: 16.0,
                    text: format!("{} MB", daemon.mem_mb),
                    font_size: 9.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Right,
                    z_layer: Z_MODAL,
                });
                if show_restart {
                    append_monitor_action_button(
                        sink,
                        &format!("monitor_restart_{}", daemon.service_id),
                        Rect::new(bx + bw - 16.0 - action_btn_w, row_y + 2.0, action_btn_w, 18.0),
                        if daemon.online { "Restart" } else { "Start" },
                        daemon.version_mismatch,
                    );
                }
            }
            row_y += row_h + row_gap;
        }
        next_cy
    }

    fn append_permissions_section(
        &self,
        bx: f64,
        cy: f64,
        bw: f64,
        min_y: f64,
        max_y: f64,
        sink: &mut ModalSink<'_>,
    ) {
        let t = &sink.theme.tokens;
        let sec_h = self.monitor_permissions_section_height(bw);
        let vis_top = cy.max(min_y);
        let vis_bot = (cy + sec_h).min(max_y);
        if vis_bot - vis_top < 20.0 {
            return;
        }
        sink.scene.push_quad(
            SceneQuad::new(
                "monitor_permissions_sec",
                "decoration",
                bx,
                vis_top,
                bw,
                vis_bot - vis_top,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );
        let total = self.snapshot.permissions.len();
        let granted = self
            .snapshot
            .permissions
            .iter()
            .filter(|p| p.status == "granted" && !p.requires_restart && !p.has_unstable_dr())
            .count();
        let hdr_right = if total == 0 {
            "NONE REPORTED".to_owned()
        } else {
            format!("{granted} / {total} GRANTED")
        };
        let hdr_y = cy + 7.0;
        let mut row_y = cy + 31.0;
        if hdr_y >= min_y && hdr_y + 22.0 <= max_y {
            let audit_w = 66.0;
            let refresh_w = 56.0;
            let btns_w = audit_w + refresh_w + 10.0;
            row_y = append_modal_section_header(
                sink,
                "monitor_permissions",
                bx + 10.0,
                hdr_y,
                (bw - 20.0 - btns_w).max(24.0),
                "MACOS PERMISSIONS",
                &hdr_right,
            );
            append_monitor_action_button(
                sink,
                "monitor_perm_audit",
                Rect::new(bx + bw - 10.0 - refresh_w - 4.0 - audit_w, hdr_y, audit_w, 18.0),
                "Audit DR",
                self.snapshot.unstable_dr_bundle_count() > 0
                    || self.snapshot.is_dr_audit_pending(),
            );
            append_monitor_action_button(
                sink,
                "monitor_perm_refresh",
                Rect::new(bx + bw - 10.0 - refresh_w, hdr_y, refresh_w, 18.0),
                "Refresh",
                false,
            );
        }

        if let Some(dr) = self.monitor_dr_banner_layout(bw) {
            let banner_h = dr.banner_h;
            if row_y >= min_y && row_y + banner_h <= max_y {
                let border_col = if dr.is_pending { t.warn } else { t.err };
                let quad_id = if dr.is_pending {
                    "monitor_perm_dr_pending_banner"
                } else {
                    "monitor_perm_dr_banner"
                };
                sink.scene.push_quad(
                    SceneQuad::new(
                        quad_id,
                        "decoration",
                        bx + 10.0,
                        row_y,
                        (bw - 20.0).max(24.0),
                        banner_h,
                        daemon_row_bg(sink.theme),
                    )
                    .with_border(border_col, 1.0)
                    .with_z_layer(Z_MODAL),
                );
                let mut ty = row_y + 4.0;
                for (li, line) in dr.title_lines.into_iter().enumerate() {
                    let id = if li == 0 {
                        if dr.is_pending {
                            "monitor_perm_dr_pending_title".to_owned()
                        } else {
                            "monitor_perm_dr_banner_title".to_owned()
                        }
                    } else {
                        format!("{quad_id}_title_{li}")
                    };
                    sink.scene.push_text(SceneText {
                        id,
                        x: bx + 18.0,
                        y: ty,
                        width: dr.text_w,
                        height: 13.0,
                        text: line,
                        font_size: 8.5,
                        bold: true,
                        color: border_col,
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                    ty += 13.0;
                }
                for (li, line) in dr.desc_lines.into_iter().enumerate() {
                    let id = if li == 0 {
                        if dr.is_pending {
                            "monitor_perm_dr_pending_desc".to_owned()
                        } else {
                            "monitor_perm_dr_banner_desc".to_owned()
                        }
                    } else {
                        format!("{quad_id}_desc_{li}")
                    };
                    sink.scene.push_text(SceneText {
                        id,
                        x: bx + 18.0,
                        y: ty,
                        width: dr.text_w,
                        height: 12.0,
                        text: line,
                        font_size: 8.0,
                        bold: false,
                        color: t.muted,
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                    ty += 12.0;
                }
                let btn_rect = if dr.stacked {
                    Rect::new(bx + 16.0, (ty + 4.0).min(row_y + banner_h - 22.0), dr.btn_w, 18.0)
                } else {
                    Rect::new(
                        bx + bw - 16.0 - dr.btn_w,
                        row_y + ((banner_h - 18.0) * 0.5).max(4.0),
                        dr.btn_w,
                        18.0,
                    )
                };
                append_monitor_action_button(
                    sink,
                    "monitor_perm_audit_banner",
                    btn_rect,
                    if dr.is_pending { "Audit DR" } else { "Re-Audit DR" },
                    true,
                );
            }
            row_y += banner_h + 4.0;
        }

        if let Some(latch) = self.monitor_latch_banner_layout(bw) {
            let banner_h = latch.banner_h;
            if row_y >= min_y && row_y + banner_h <= max_y {
                sink.scene.push_quad(
                    SceneQuad::new(
                        "monitor_perm_latch_banner",
                        "decoration",
                        bx + 10.0,
                        row_y,
                        (bw - 20.0).max(24.0),
                        banner_h,
                        daemon_row_bg(sink.theme),
                    )
                    .with_border(t.warn, 1.0)
                    .with_z_layer(Z_MODAL),
                );
                let btn_label = format!("Unlock {} Access", latch.folder_name);
                let mut ly = row_y + 6.0;
                for (li, line) in latch.lines.into_iter().enumerate() {
                    sink.scene.push_text(SceneText {
                        id: if li == 0 {
                            "monitor_perm_latch_banner_txt".into()
                        } else {
                            format!("monitor_perm_latch_banner_txt_{li}")
                        },
                        x: bx + 18.0,
                        y: ly,
                        width: latch.text_w,
                        height: 13.0,
                        text: line,
                        font_size: 8.5,
                        bold: true,
                        color: t.warn,
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                    ly += 13.0;
                }
                let btn_rect = if latch.stacked {
                    Rect::new(
                        bx + 16.0,
                        (ly + 4.0).min(row_y + banner_h - 22.0),
                        latch.btn_w,
                        18.0,
                    )
                } else {
                    Rect::new(
                        bx + bw - 16.0 - latch.btn_w,
                        row_y + ((banner_h - 18.0) * 0.5).max(4.0),
                        latch.btn_w,
                        18.0,
                    )
                };
                append_monitor_action_button(
                    sink,
                    &format!("monitor_perm_unlock_banner_{}:{}", latch.bundle_id, latch.perm_id),
                    btn_rect,
                    &btn_label,
                    true,
                );
            }
            row_y += banner_h + 4.0;
        }

        let row_h = 34.0;
        let row_gap = 4.0;
        let row_bg = daemon_row_bg(sink.theme);
        if self.snapshot.permissions.is_empty() {
            if row_y >= min_y && row_y + 22.0 <= max_y {
                sink.scene.push_text(SceneText {
                    id: "monitor_permissions_empty".into(),
                    x: bx + 14.0,
                    y: row_y + 3.0,
                    width: (bw - 28.0).max(24.0),
                    height: 16.0,
                    text: "No macOS TCC permissions published yet (auth:permissions.local, speak, macros, hw)."
                        .into(),
                    font_size: 9.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
            }
            row_y += 28.0;
        } else {
            let btn_w = 94.0;
            let guide_btn_w = 48.0;
            let status_w = 88.0;
            for perm in &self.snapshot.permissions {
                if row_y >= min_y && row_y + row_h <= max_y {
                    let (pip_col, status_lbl, status_col) = if perm.has_unstable_dr() {
                        (t.err, "DR UNSTABLE", t.err)
                    } else if perm.is_latched_folder() {
                        (t.warn, "PAUSED", t.warn)
                    } else if perm.status == "granted" && !perm.requires_restart {
                        (t.ok, "GRANTED", t.ok)
                    } else if perm.status == "granted" && perm.requires_restart {
                        (t.warn, "RESTART REQ", t.warn)
                    } else if matches!(perm.status.as_str(), "denied" | "restricted") {
                        (t.err, "DENIED", t.err)
                    } else {
                        (t.warn, "NOT GRANTED", t.warn)
                    };
                    let key_id = if perm.from_service_permissions {
                        format!("{}:{}", perm.service_id, perm.id)
                    } else {
                        format!("{}:{}", perm.bundle_id, perm.id)
                    };
                    let bundle_key = format!("{}:{}", perm.bundle_id, perm.id);
                    sink.scene.push_quad(
                        SceneQuad::new(
                            format!("monitor_perm_row_{key_id}"),
                            "decoration",
                            bx + 10.0,
                            row_y,
                            (bw - 20.0).max(24.0),
                            row_h,
                            row_bg,
                        )
                        .with_border(if perm.needs_action() { pip_col } else { t.border }, 1.0)
                        .with_z_layer(Z_MODAL),
                    );
                    sink.scene.push_quad(
                        SceneQuad::new(
                            format!("monitor_perm_pip_{key_id}"),
                            "decoration",
                            bx + 18.0,
                            row_y + 9.0,
                            6.0,
                            6.0,
                            pip_col,
                        )
                        .with_z_layer(Z_MODAL),
                    );
                    let show_restart_btn = perm.status == "granted"
                        && perm.requires_restart
                        && perm.service_id != "owod"
                        && !perm.has_unstable_dr();
                    let show_unlock_btn = perm.is_latched_folder();
                    let show_primary_btn = perm.status != "granted"
                        || show_restart_btn
                        || perm.has_unstable_dr()
                        || show_unlock_btn;
                    let show_secondary_guide = show_primary_btn
                        && perm.from_service_permissions
                        && !show_restart_btn
                        && !show_unlock_btn
                        && !perm.has_unstable_dr();
                    let right_reserve = status_w
                        + if show_primary_btn { btn_w + 10.0 } else { 0.0 }
                        + if show_secondary_guide {
                            guide_btn_w + 4.0
                        } else {
                            0.0
                        };
                    let label_w = (bw - 44.0 - right_reserve).max(80.0);
                    let title = if perm.app_name.is_empty() {
                        format!("{} ({})", perm.label, perm.service_id)
                    } else {
                        format!("{} · {}", perm.app_name, perm.label)
                    };
                    sink.scene.push_text(SceneText {
                        id: format!("monitor_perm_lbl_{key_id}"),
                        x: bx + 30.0,
                        y: row_y + 3.0,
                        width: label_w,
                        height: 15.0,
                        text: title,
                        font_size: 9.0,
                        bold: true,
                        color: t.text,
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                    let subtitle = perm.row_subtitle();
                    sink.scene.push_text(SceneText {
                        id: format!("monitor_perm_why_{key_id}"),
                        x: bx + 30.0,
                        y: row_y + 18.0,
                        width: label_w,
                        height: 13.0,
                        text: subtitle.to_owned(),
                        font_size: 8.0,
                        bold: false,
                        color: t.muted,
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                    let status_x = bx + bw - 18.0 - right_reserve;
                    sink.scene.push_text(SceneText {
                        id: format!("monitor_perm_status_{key_id}"),
                        x: status_x,
                        y: row_y + 9.0,
                        width: status_w,
                        height: 16.0,
                        text: status_lbl.to_owned(),
                        font_size: 8.5,
                        bold: true,
                        color: status_col,
                        align: TextAlign::Right,
                        z_layer: Z_MODAL,
                    });
                    let primary_x = bx + bw - 16.0 - btn_w;
                    if show_unlock_btn {
                        let folder = perm.folder_display_name().unwrap_or("Folder");
                        append_monitor_action_button(
                            sink,
                            &format!("monitor_perm_unlock_{bundle_key}"),
                            Rect::new(primary_x, row_y + 8.0, btn_w, 18.0),
                            &format!("Unlock {folder}"),
                            true,
                        );
                    } else if perm.has_unstable_dr() {
                        append_monitor_action_button(
                            sink,
                            &format!("monitor_perm_guide_{bundle_key}"),
                            Rect::new(primary_x, row_y + 8.0, btn_w, 18.0),
                            "Fix DR Guide",
                            true,
                        );
                    } else if show_restart_btn {
                        append_monitor_action_button(
                            sink,
                            &format!("monitor_perm_restart_{}", perm.service_id),
                            Rect::new(primary_x, row_y + 8.0, btn_w, 18.0),
                            "Restart",
                            true,
                        );
                    } else if show_primary_btn && perm.from_service_permissions {
                        if show_secondary_guide {
                            append_monitor_action_button(
                                sink,
                                &format!("monitor_perm_guide_only_{bundle_key}"),
                                Rect::new(
                                    primary_x - guide_btn_w - 4.0,
                                    row_y + 8.0,
                                    guide_btn_w,
                                    18.0,
                                ),
                                "Guide",
                                false,
                            );
                        }
                        let prefix = if perm.request_mode() == "open_settings" {
                            "monitor_perm_open_"
                        } else {
                            "monitor_perm_req_"
                        };
                        append_monitor_action_button(
                            sink,
                            &format!("{prefix}{key_id}"),
                            Rect::new(primary_x, row_y + 8.0, btn_w, 18.0),
                            perm.button_label(),
                            perm.required,
                        );
                    } else if show_primary_btn {
                        append_monitor_action_button(
                            sink,
                            &format!("monitor_perm_guide_{bundle_key}"),
                            Rect::new(primary_x, row_y + 8.0, btn_w, 18.0),
                            "Open Settings",
                            true,
                        );
                    }
                }
                row_y += row_h + row_gap;
            }
        }

        // Inline Guided Approval Walkthrough panel (`auth.perm_guide`).
        if let Some(ref guide) = self.snapshot.active_permission_guide {
            let steps_shown = guide.steps.len().min(4);
            let panel_h = 72.0
                + (steps_shown as f64) * 14.0
                + if guide.status_note.is_some() { 14.0 } else { 0.0 };
            if row_y >= min_y && row_y + panel_h <= max_y {
                let border_col = if guide.dr_blocked || guide.dr_stable == Some(false) {
                    t.err
                } else {
                    t.accent
                };
                sink.scene.push_quad(
                    SceneQuad::new(
                        "monitor_perm_guide_panel",
                        "decoration",
                        bx + 10.0,
                        row_y,
                        (bw - 20.0).max(24.0),
                        panel_h,
                        row_bg,
                    )
                    .with_border(border_col, 1.0)
                    .with_z_layer(Z_MODAL),
                );
                let heading = if guide.dr_blocked {
                    format!("UNLOCK BLOCKED (UNSTABLE DR) · {} — {}", guide.app_name, guide.label)
                } else {
                    format!("GUIDED APPROVAL · {} — {}", guide.app_name, guide.label)
                };
                sink.scene.push_text(SceneText {
                    id: "monitor_perm_guide_title".into(),
                    x: bx + 18.0,
                    y: row_y + 5.0,
                    width: (bw - 110.0).max(80.0),
                    height: 15.0,
                    text: heading,
                    font_size: 9.0,
                    bold: true,
                    color: border_col,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                append_monitor_action_button(
                    sink,
                    "monitor_perm_guide_close",
                    Rect::new(bx + bw - 74.0, row_y + 4.0, 56.0, 16.0),
                    "Dismiss",
                    false,
                );
                let pane_line = if guide.requires_app_restart {
                    format!(
                        "Pane: {} · Restart required · Why: {}",
                        guide.settings_pane, guide.why
                    )
                } else {
                    format!("Pane: {} · Why: {}", guide.settings_pane, guide.why)
                };
                sink.scene.push_text(SceneText {
                    id: "monitor_perm_guide_meta".into(),
                    x: bx + 18.0,
                    y: row_y + 21.0,
                    width: (bw - 36.0).max(80.0),
                    height: 14.0,
                    text: pane_line,
                    font_size: 8.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                let mut sy = row_y + 37.0;
                for (si, step) in guide.steps.iter().take(4).enumerate() {
                    sink.scene.push_text(SceneText {
                        id: format!("monitor_perm_guide_step_{si}"),
                        x: bx + 20.0,
                        y: sy,
                        width: (bw - 40.0).max(80.0),
                        height: 13.0,
                        text: format!("{}. {}", si + 1, step),
                        font_size: 8.0,
                        bold: false,
                        color: t.text,
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                    sy += 14.0;
                }
                if let Some(ref note) = guide.status_note {
                    sink.scene.push_text(SceneText {
                        id: "monitor_perm_guide_note".into(),
                        x: bx + 20.0,
                        y: sy,
                        width: (bw - 40.0).max(80.0),
                        height: 13.0,
                        text: note.clone(),
                        font_size: 8.0,
                        bold: true,
                        color: if guide.dr_blocked { t.err } else { t.ok },
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                    sy += 14.0;
                }
                let btn_y = sy + 4.0;
                let dr_remediation_only = guide.dr_blocked
                    || guide.permission == "code_signing"
                    || guide.dr_stable == Some(false);
                if dr_remediation_only {
                    append_monitor_action_button(
                        sink,
                        "monitor_perm_audit_guide",
                        Rect::new(bx + 18.0, btn_y, 118.0, 18.0),
                        "Re-Audit DR",
                        true,
                    );
                } else {
                    append_monitor_action_button(
                        sink,
                        "monitor_perm_open_url",
                        Rect::new(bx + 18.0, btn_y, 146.0, 18.0),
                        "Open System Settings",
                        true,
                    );
                }
                append_monitor_action_button(
                    sink,
                    "monitor_perm_refresh_guide",
                    Rect::new(bx + 172.0, btn_y, 82.0, 18.0),
                    "Re-check",
                    false,
                );
            }
        }
    }

    fn append_wire_modal_body(
        &self,
        bx: f64,
        cy: f64,
        bw: f64,
        max_y: f64,
        viewport_h: f64,
        sink: &mut ModalSink<'_>,
    ) {
        let all_frames = &self.wire_frames;
        let min_seq = all_frames.first().map_or(1, |f| f.seq);
        let max_seq = all_frames.last().map_or(1, |f| f.seq);
        let eff_replay_seq = self
            .replay_seq
            .map_or(max_seq, |r| r.clamp(min_seq, max_seq));
        let sel_frame = self
            .selected_seq
            .and_then(|s| all_frames.iter().find(|f| f.seq == s))
            .or_else(|| all_frames.last());

        let stream_y = append_constellation_section(
            &ConstellationRenderParams {
                bx,
                cy,
                bw,
                viewport_h,
                state: &self.constellation,
                snapshot: &self.snapshot,
                wire_filter: &self.wire_filter,
                mux_fps: self.mux_frame_stats,
                reduce_motion: self.reduce_motion,
                theme: sink.theme,
            },
            sink.scene,
            sink.hit_rects,
        )
        .unwrap_or(cy);

        let replay_reserve = 82.0;
        let scm_reserve = 38.0;
        let avail_below = (max_y - stream_y).max(80.0);
        // On tight viewports (420..520px) preserve enough stream height so wire_list_box renders.
        let min_stream_h = 132.0_f64.min(avail_below);
        let stream_sec_h = (avail_below - replay_reserve - scm_reserve - 8.0).max(min_stream_h);
        let t = &sink.theme.tokens;
        sink.scene.push_quad(
            SceneQuad::new(
                "wire_stream_sec",
                "decoration",
                bx,
                stream_y,
                bw,
                stream_sec_h,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );

        let inner_x = bx + 10.0;
        let inner_w = (bw - 20.0).max(40.0);
        let inner_max_y = stream_y + stream_sec_h - 8.0;

        let mut iy = self.append_wire_toolbar(
            [inner_x, stream_y + 7.0, inner_w, inner_max_y],
            eff_replay_seq,
            sel_frame,
            sink,
        );
        iy = self.append_wire_frame_table(
            [inner_x, iy, inner_w, inner_max_y],
            eff_replay_seq,
            sel_frame,
            sink,
        );
        let _ = self.append_wire_json_inspector(inner_x, iy, inner_w, inner_max_y, sel_frame, sink);

        let after_sec = stream_y + stream_sec_h + 8.0;
        let after_scm = self.append_wire_scm_strip(bx, after_sec, bw, max_y, sink);
        self.append_wire_replay_bar(
            [bx, after_scm, bw, max_y],
            [min_seq, max_seq, eff_replay_seq],
            sink,
        );
    }

    fn append_wire_toolbar(
        &self,
        bounds: [f64; 4],
        eff_replay_seq: u64,
        sel_frame: Option<&WireFrame>,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let [bx, cy, bw, max_y] = bounds;
        let t = &sink.theme.tokens;
        let (p50, p99) = self.latency_percentiles_us();
        let all_frames = &self.wire_frames;
        if cy + 54.0 > max_y {
            return cy;
        }

        let bar_y = append_modal_section_header(
            sink,
            "wire_stream",
            bx,
            cy,
            bw,
            "OWOD.SOCK CONTROL-PLANE STREAM",
            &format!("p50 {p50} µs · p99 {p99} µs · {} frames", all_frames.len()),
        );

        let toolbar_h = 28.0;
        let spark_w = (bw * 0.27).clamp(40.0, 168.0);
        let btn_w = ((bw - spark_w) * 0.16).clamp(36.0, 68.0);
        let filter_w = (bw - spark_w - btn_w - 14.0).max(24.0);

        let filter_quad = SceneQuad::new(
            "wire_filter_input",
            "wire_filter",
            bx,
            bar_y,
            filter_w,
            toolbar_h,
            t.term_bg,
        )
        .with_border(t.border, 1.0)
        .with_z_layer(Z_MODAL);
        sink.hit_rects.push(filter_quad.to_layout_rect());
        sink.scene.push_quad(filter_quad);
        let filter_txt = if self.wire_filter.is_empty() {
            "Filter seq, daemon, method (auth, config, pty...)".to_owned()
        } else {
            self.wire_filter.clone()
        };
        sink.scene.push_text(SceneText {
            id: "wire_filter_text".into(),
            x: bx + 8.0,
            y: bar_y + 5.0,
            width: (filter_w - 16.0).max(12.0),
            height: 18.0,
            text: filter_txt,
            font_size: 9.5,
            bold: false,
            color: if self.wire_filter.is_empty() {
                t.muted
            } else {
                t.text
            },
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        let pause_x = bx + filter_w + 6.0;
        push_wire_button(
            sink,
            "wire_toggle_pause",
            [pause_x, bar_y, btn_w, toolbar_h],
            if self.wire_paused { "Resume" } else { "Pause" },
            self.wire_paused,
        );

        let spark_x = bx + bw - spark_w;
        sink.scene.push_quad(
            SceneQuad::new(
                "wire_sparkline_box",
                "decoration",
                spark_x,
                bar_y,
                spark_w,
                toolbar_h,
                t.term_bg,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );
        let max_lat = all_frames
            .iter()
            .map(|f| f.latency_us)
            .max()
            .unwrap_or(250)
            .max(250);
        let recent_start = all_frames.len().saturating_sub(24);
        let spark_slice = &all_frames[recent_start..];
        let count = spark_slice.len().max(1) as f64;
        let bar_slot = ((spark_w - 6.0).max(16.0)) / count;
        let spark_bw = (bar_slot - 1.5).max(2.0);
        for (idx, frame) in spark_slice.iter().enumerate() {
            let frac = f64::from(frame.latency_us) / f64::from(max_lat);
            let bh = ((toolbar_h - 6.0) * frac).clamp(3.0, toolbar_h - 6.0);
            let sx = spark_x + 3.0 + (idx as f64) * bar_slot;
            let sy = bar_y + toolbar_h - 3.0 - bh;
            let bar_col = if Some(frame.seq) == sel_frame.map(|f| f.seq) {
                t.accent
            } else if frame.seq > eff_replay_seq {
                t.border
            } else if u64::from(frame.latency_us) >= (u64::from(max_lat) * 3) / 4 {
                t.warn
            } else {
                t.ok
            };
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("wire_spark_bar_{idx}"),
                    "decoration",
                    sx,
                    sy,
                    spark_bw,
                    bh,
                    bar_col,
                )
                .with_z_layer(Z_MODAL),
            );
        }
        bar_y + toolbar_h + 8.0
    }

    fn append_wire_frame_table(
        &self,
        bounds: [f64; 4],
        eff_replay_seq: u64,
        sel_frame: Option<&WireFrame>,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let [bx, cy, bw, max_y] = bounds;
        let t = &sink.theme.tokens;
        let avail = max_y - cy;
        if avail < 52.0 {
            return cy;
        }
        let list_h = (avail - 128.0)
            .max(152.0_f64.min((avail - 108.0).max(52.0)))
            .min(avail);
        let visible_rows = (((list_h - 25.0).max(20.0)) / 21.0).floor().max(1.0) as usize;
        self.last_wire_visible_rows.set(visible_rows);
        sink.scene.push_quad(
            SceneQuad::new("wire_list_box", "decoration", bx, cy, bw, list_h, t.term_bg)
                .with_border(t.border, 1.0)
                .with_z_layer(Z_MODAL),
        );

        let seq_w = (bw * 0.08).clamp(28.0, 48.0);
        let lat_w = (bw * 0.12).clamp(36.0, 68.0);
        let bytes_w = (bw * 0.11).clamp(32.0, 64.0);
        let rem_w = (bw - seq_w - lat_w - bytes_w - 32.0).max(40.0);
        let route_w = rem_w * 0.44;
        let method_w = rem_w * 0.56;
        let seq_x = bx + 8.0;
        let route_x = seq_x + seq_w + 4.0;
        let method_x = route_x + route_w + 4.0;
        let bytes_x = bx + bw - 8.0 - bytes_w;
        let lat_x = bytes_x - 4.0 - lat_w;

        let cols_y = cy + 4.0;
        let col_specs = [
            ("SEQ", seq_x, seq_w, TextAlign::Left),
            ("ROUTE", route_x, route_w, TextAlign::Left),
            ("METHOD", method_x, method_w, TextAlign::Left),
            ("LAT", lat_x, lat_w, TextAlign::Right),
            ("BYTES", bytes_x, bytes_w, TextAlign::Right),
        ];
        for (ci, (hdr, cx, cw, align)) in col_specs.iter().enumerate() {
            sink.scene.push_text(SceneText {
                id: format!("wire_col_hdr_{ci}"),
                x: *cx,
                y: cols_y,
                width: *cw,
                height: 15.0,
                text: (*hdr).to_owned(),
                font_size: 9.0,
                bold: true,
                color: t.muted,
                align: *align,
                z_layer: Z_MODAL,
            });
        }

        let filtered = self.filtered_frames();
        let mut row_y = cy + 21.0;
        if filtered.is_empty() {
            sink.scene.push_text(SceneText {
                id: "wire_list_empty".into(),
                x: bx + 8.0,
                y: row_y + 4.0,
                width: (bw - 16.0).max(24.0),
                height: 16.0,
                text: "Waiting for live owod.sock frames...".into(),
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            return cy + list_h + 7.0;
        }
        let strip_bg = wire_row_strip_bg(sink.theme);
        let max_offset = filtered.len().saturating_sub(visible_rows);
        let offset = self.wire_scroll_offset.min(max_offset);
        for frame in filtered.iter().rev().skip(offset).take(visible_rows) {
            if row_y + 20.0 > cy + list_h - 4.0 {
                break;
            }
            let selected = sel_frame.is_some_and(|s| s.seq == frame.seq);
            let is_future = frame.seq > eff_replay_seq;
            let mut row_quad = SceneQuad::new(
                format!("wire_row_{}", frame.seq),
                "wire_row",
                bx + 4.0,
                row_y,
                (bw - 8.0).max(20.0),
                20.0,
                if selected { t.panel_2 } else { strip_bg },
            )
            .with_z_layer(Z_MODAL);
            if selected {
                row_quad = row_quad.with_border(t.accent, 1.5);
            }
            sink.hit_rects.push(row_quad.to_layout_rect());
            sink.scene.push_quad(row_quad);

            let is_metric = frame.method.starts_with("metric.");
            let method_color = if is_metric {
                t.accent_2
            } else if is_future {
                t.muted
            } else {
                t.text
            };
            let lat_color = if is_future {
                t.muted
            } else if is_metric {
                t.accent_2
            } else {
                t.ok
            };

            sink.scene.push_text(SceneText {
                id: format!("wire_row_seq_{}", frame.seq),
                x: seq_x,
                y: row_y + 2.0,
                width: seq_w,
                height: 16.0,
                text: format!("#{}", frame.seq),
                font_size: 9.5,
                bold: true,
                color: if is_future { t.muted } else { t.accent },
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("wire_row_route_{}", frame.seq),
                x: route_x,
                y: row_y + 2.0,
                width: route_w,
                height: 16.0,
                text: format!("{} → {}", frame.src, frame.dst),
                font_size: 9.5,
                bold: false,
                color: if is_future { t.muted } else { t.text },
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("wire_row_method_{}", frame.seq),
                x: method_x,
                y: row_y + 2.0,
                width: method_w,
                height: 16.0,
                text: frame.method.clone(),
                font_size: 9.5,
                bold: true,
                color: method_color,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("wire_row_lat_{}", frame.seq),
                x: lat_x,
                y: row_y + 2.0,
                width: lat_w,
                height: 16.0,
                text: format!("{} µs", frame.latency_us),
                font_size: 9.5,
                bold: is_metric,
                color: lat_color,
                align: TextAlign::Right,
                z_layer: Z_MODAL,
            });
            sink.scene.push_text(SceneText {
                id: format!("wire_row_bytes_{}", frame.seq),
                x: bytes_x,
                y: row_y + 2.0,
                width: bytes_w,
                height: 16.0,
                text: format!("{} B", frame.bytes),
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Right,
                z_layer: Z_MODAL,
            });
            row_y += 21.0;
        }
        cy + list_h + 7.0
    }

    fn append_wire_json_inspector(
        &self,
        bx: f64,
        mut cy: f64,
        bw: f64,
        max_y: f64,
        sel_frame: Option<&WireFrame>,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let t = &sink.theme.tokens;
        let pre_h = (max_y - cy - 16.0).clamp(48.0, 106.0);
        if cy + 16.0 + pre_h > max_y + 1.0 {
            return cy;
        }
        sink.scene.push_text(SceneText {
            id: "wire_pre_hdr".into(),
            x: bx,
            y: cy,
            width: bw * 0.62,
            height: 14.0,
            text: "Redacted JSON Payload Inspector".into(),
            font_size: 9.0,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        let seq_meta = sel_frame.map_or_else(
            || "none".into(),
            |f| format!("seq #{} @ {}", f.seq, format_ts_hms_ms(f.ts_ms)),
        );
        sink.scene.push_text(SceneText {
            id: "wire_pre_seq".into(),
            x: bx + bw * 0.62,
            y: cy,
            width: bw * 0.38,
            height: 14.0,
            text: seq_meta,
            font_size: 9.0,
            bold: false,
            color: t.muted,
            align: TextAlign::Right,
            z_layer: Z_MODAL,
        });
        cy += 15.0;

        sink.scene.push_quad(
            SceneQuad::new("wire_pre_box", "decoration", bx, cy, bw, pre_h, t.term_bg)
                .with_border(t.border, 1.0)
                .with_z_layer(Z_MODAL),
        );
        let max_chars = ((bw - 18.0) / 5.9).floor().max(24.0) as usize;
        let max_lines = ((pre_h - 10.0) / 14.0).floor().clamp(3.0, 7.0) as usize;
        let preview_lines = format_redacted_preview_lines(sel_frame, max_chars, max_lines);
        for (li, line) in preview_lines.into_iter().enumerate() {
            sink.scene.push_text(SceneText {
                id: format!("wire_pre_line_{li}"),
                x: bx + 9.0,
                y: cy + 5.0 + (li as f64) * 14.0,
                width: (bw - 18.0).max(24.0),
                height: 14.0,
                text: line,
                font_size: 9.5,
                bold: false,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
        }
        cy + pre_h + 6.0
    }

    fn append_wire_scm_strip(
        &self,
        bx: f64,
        cy: f64,
        bw: f64,
        max_y: f64,
        sink: &mut ModalSink<'_>,
    ) -> f64 {
        let t = &sink.theme.tokens;
        let scm_h = 30.0;
        if cy + scm_h > max_y {
            return cy;
        }
        let card_w = ((bw - 8.0) * 0.5).max(40.0);
        let pill_w = (card_w * 0.37).clamp(48.0, 108.0);
        let scm_cards: [(String, String, bool); 2] = if self.live_mode {
            let pty_title = match self.active_pty_session.as_deref() {
                Some(sid) if !sid.is_empty() => format!("PTY socketpair · {sid}"),
                _ => "PTY socketpair".to_owned(),
            };
            let (pty_pill, pty_ok) = match self.active_pty_fd {
                Some(fd) => (format!("live · fd={fd}"), true),
                None => ("detached".to_owned(), false),
            };
            let (shm_pill, shm_ok) = if self.shm_attached {
                ("attached".to_owned(), true)
            } else {
                ("idle".to_owned(), false)
            };
            [
                (pty_title, pty_pill, pty_ok),
                ("Buddy slot SHM".to_owned(), shm_pill, shm_ok),
            ]
        } else {
            [
                (
                    "SCM_RIGHTS vt100 socketpair".to_owned(),
                    "<0.3ms · fd=14".to_owned(),
                    true,
                ),
                (
                    "SCM_RIGHTS rms 4KiB shm".to_owned(),
                    "zero-copy · fd=19".to_owned(),
                    true,
                ),
            ]
        };
        for (si, (title, pill, is_ok)) in scm_cards.iter().enumerate() {
            let sx = bx + (si as f64) * (card_w + 8.0);
            let pill_col = if *is_ok { t.ok } else { t.muted };
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("wire_scm_card_{si}"),
                    "decoration",
                    sx,
                    cy,
                    card_w,
                    scm_h,
                    t.panel_2,
                )
                .with_border(t.border, 1.0)
                .with_z_layer(Z_MODAL),
            );
            sink.scene.push_text(SceneText {
                id: format!("wire_scm_title_{si}"),
                x: sx + 9.0,
                y: cy + 6.0,
                width: (card_w - pill_w - 18.0).max(20.0),
                height: 18.0,
                text: title.clone(),
                font_size: 9.5,
                bold: true,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("wire_scm_pill_{si}"),
                    "decoration",
                    sx + card_w - pill_w - 7.0,
                    cy + 6.0,
                    pill_w,
                    18.0,
                    pill_bg(sink.theme),
                )
                .with_border(pill_col, 1.0)
                .with_z_layer(Z_MODAL),
            );
            sink.scene.push_text(SceneText {
                id: format!("wire_scm_pill_txt_{si}"),
                x: sx + card_w - pill_w - 5.0,
                y: cy + 6.0,
                width: (pill_w - 4.0).max(12.0),
                height: 18.0,
                text: pill.clone(),
                font_size: 8.5,
                bold: false,
                color: pill_col,
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
        }
        cy + scm_h + 8.0
    }

    fn append_wire_replay_bar(
        &self,
        bounds: [f64; 4],
        seq_range: [u64; 3],
        sink: &mut ModalSink<'_>,
    ) {
        let [bx, cy, bw, max_y] = bounds;
        let [min_seq, max_seq, eff_replay_seq] = seq_range;
        let t = &sink.theme.tokens;
        let avail = max_y - cy;
        if avail < 60.0 {
            return;
        }
        let replay_h = avail.clamp(60.0, 82.0);
        let summary = self.replay_summary();
        sink.scene.push_quad(
            SceneQuad::new(
                "wire_replay_bar",
                "wire_replay",
                bx,
                cy,
                bw,
                replay_h,
                t.panel_2,
            )
            .with_border(t.accent, 1.0)
            .with_z_layer(Z_MODAL),
        );
        sink.scene.push_text(SceneText {
            id: "wire_replay_title".into(),
            x: bx + 10.0,
            y: cy + 5.0,
            width: bw * 0.64,
            height: 15.0,
            text: "Deterministic Time-Travel Replay: step(state, event)".into(),
            font_size: 9.5,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        sink.scene.push_text(SceneText {
            id: "wire_replay_counter".into(),
            x: bx + bw * 0.64,
            y: cy + 5.0,
            width: (bw * 0.36 - 10.0).max(20.0),
            height: 15.0,
            text: format!(
                "Frame #{eff_replay_seq} / #{max_seq} ({})",
                if self.replay_seq.is_none() {
                    "LIVE"
                } else {
                    "SCRUBBED"
                }
            ),
            font_size: 9.0,
            bold: false,
            color: t.muted,
            align: TextAlign::Right,
            z_layer: Z_MODAL,
        });

        let ctrl_y = cy + 25.0;
        push_wire_button(
            sink,
            "wire_replay_prev",
            [bx + 10.0, ctrl_y, 24.0, 22.0],
            "<",
            false,
        );

        let live_w = 48.0;
        let next_x = (bx + bw - 10.0 - live_w - 6.0 - 24.0).max(bx + 44.0);
        let track_x = bx + 42.0;
        let track_w = (next_x - 8.0 - track_x).max(16.0);
        let track_quad = SceneQuad::new(
            "wire_replay_track",
            "wire_action",
            track_x,
            ctrl_y + 8.0,
            track_w,
            6.0,
            t.surface,
        )
        .with_border(t.border, 1.0)
        .with_radius(3.0)
        .with_z_layer(Z_MODAL);
        let mut track_hit = track_quad.to_layout_rect();
        track_hit.y = ctrl_y + 2.0;
        track_hit.height = 18.0;
        sink.hit_rects.push(track_hit);
        sink.scene.push_quad(track_quad);

        let span = max_seq.saturating_sub(min_seq).max(1) as f64;
        let frac = (eff_replay_seq.saturating_sub(min_seq) as f64 / span).clamp(0.0, 1.0);
        let fill_w = (track_w * frac).max(4.0);
        sink.scene.push_quad(
            SceneQuad::new(
                "wire_replay_fill",
                "decoration",
                track_x,
                ctrl_y + 8.0,
                fill_w,
                6.0,
                t.accent,
            )
            .with_radius(3.0)
            .with_z_layer(Z_MODAL),
        );
        let thumb_sz = 12.0;
        let thumb_x = (track_x + fill_w - thumb_sz * 0.5)
            .clamp(track_x, (track_x + track_w - thumb_sz).max(track_x));
        sink.scene.push_quad(
            SceneQuad::new(
                "wire_replay_thumb",
                "decoration",
                thumb_x,
                ctrl_y + 5.0,
                thumb_sz,
                thumb_sz,
                t.accent,
            )
            .with_radius(6.0)
            .with_z_layer(Z_MODAL),
        );

        push_wire_button(
            sink,
            "wire_replay_next",
            [next_x, ctrl_y, 24.0, 22.0],
            ">",
            false,
        );
        let is_live = self.replay_seq.is_none();
        let live_x = bx + bw - 10.0 - live_w;
        push_wire_button(
            sink,
            "wire_replay_live",
            [live_x, ctrl_y, live_w, 22.0],
            "Live",
            is_live,
        );

        sink.scene.push_text(SceneText {
            id: "wire_replay_status".into(),
            x: bx + 10.0,
            y: cy + replay_h - 20.0,
            width: (bw - 20.0).max(20.0),
            height: 15.0,
            text: format!(
                "mode: {}  config_rev: #{}  session: {}  link: {}  last: {} (#{})",
                summary.mode,
                summary.config_rev,
                summary.active_session,
                summary.link_state,
                summary.last_method,
                summary.seq
            ),
            font_size: 9.0,
            bold: false,
            color: t.text,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
    }

}

struct ModalSink<'a> {
    theme: &'a ResolvedTheme,
    scene: &'a mut RenderScene,
    hit_rects: &'a mut Vec<LayoutRect>,
}

fn pill_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        theme.tokens.surface
    } else {
        ColorRgba::rgba(0, 0, 0, 97)
    }
}

fn subtle_track_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        ColorRgba::rgba(16, 24, 40, 24)
    } else {
        ColorRgba::rgba(255, 255, 255, 20)
    }
}

fn daemon_row_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        theme.tokens.surface
    } else {
        ColorRgba::rgba(0, 0, 0, 46)
    }
}

fn wire_row_strip_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        ColorRgba::rgba(16, 24, 40, 8)
    } else {
        ColorRgba::rgba(255, 255, 255, 6)
    }
}

fn append_modal_section_header(
    sink: &mut ModalSink<'_>,
    id_prefix: &str,
    x: f64,
    y: f64,
    width: f64,
    title: &str,
    right_label: &str,
) -> f64 {
    let t = &sink.theme.tokens;
    sink.scene.push_text(SceneText {
        id: format!("{id_prefix}_hdr"),
        x,
        y,
        width: width * 0.56,
        height: 15.0,
        text: title.to_owned(),
        font_size: 10.0,
        bold: true,
        color: t.accent,
        align: TextAlign::Left,
        z_layer: Z_MODAL,
    });
    sink.scene.push_text(SceneText {
        id: format!("{id_prefix}_summary"),
        x: x + width * 0.56,
        y,
        width: (width * 0.44).max(20.0),
        height: 15.0,
        text: right_label.to_owned(),
        font_size: 9.5,
        bold: true,
        color: t.accent,
        align: TextAlign::Right,
        z_layer: Z_MODAL,
    });
    sink.scene.push_quad(
        SceneQuad::new(
            format!("{id_prefix}_rule"),
            "decoration",
            x,
            y + 17.0,
            width,
            1.0,
            t.border,
        )
        .with_z_layer(Z_MODAL),
    );
    y + 23.0
}

fn append_monitor_action_button(
    sink: &mut ModalSink<'_>,
    id: &str,
    rect: Rect,
    label: &str,
    accent: bool,
) {
    let t = &sink.theme.tokens;
    let is_pixel = sink.theme.is_pixel();
    let bg = if accent { t.accent } else { pill_bg(sink.theme) };
    let border = if accent { t.accent } else { t.border };
    let fg = if accent {
        contrast_on_accent(sink.theme)
    } else {
        t.text
    };
    let quad = SceneQuad::new(id, "button", rect.x, rect.y, rect.width, rect.height, bg)
        .with_border(border, 1.0)
        .with_radius(if is_pixel { 0.0 } else { 4.0 })
        .with_z_layer(Z_MODAL);
    sink.hit_rects.push(quad.to_layout_rect());
    sink.scene.push_quad(quad);
    sink.scene.push_text(SceneText {
        id: format!("{id}_txt"),
        x: rect.x + 2.0,
        y: rect.y + 2.0,
        width: (rect.width - 4.0).max(8.0),
        height: (rect.height - 4.0).max(10.0),
        text: label.to_owned(),
        font_size: 8.5,
        bold: true,
        color: fg,
        align: TextAlign::Center,
        z_layer: Z_MODAL,
    });
}

struct RamSegments {
    active_gb: f64,
    wired_gb: f64,
    cached_gb: f64,
    used_gb: f64,
    total_gb: f64,
    active_w: f64,
    wired_w: f64,
    cached_w: f64,
}

fn compute_ram_segments(snapshot: &MonitorSnapshot, track_w: f64) -> RamSegments {
    let clean_gb = |v: f32| {
        if v.is_finite() && v > 0.0 {
            f64::from(v)
        } else {
            0.0
        }
    };
    let active_gb = clean_gb(snapshot.ram_active_gb);
    let wired_gb = clean_gb(snapshot.ram_wired_gb);
    let cached_gb = clean_gb(snapshot.ram_cached_gb);
    let total_gb = clean_gb(snapshot.ram_total_gb).max(1.0);
    let used_gb = active_gb + wired_gb + cached_gb;
    let active_w = (track_w * (active_gb / total_gb)).clamp(0.0, track_w);
    let wired_w = (track_w * (wired_gb / total_gb)).clamp(0.0, (track_w - active_w).max(0.0));
    let cached_w =
        (track_w * (cached_gb / total_gb)).clamp(0.0, (track_w - active_w - wired_w).max(0.0));
    RamSegments {
        active_gb,
        wired_gb,
        cached_gb,
        used_gb,
        total_gb,
        active_w,
        wired_w,
        cached_w,
    }
}

fn push_wire_button(sink: &mut ModalSink<'_>, id: &str, rect: [f64; 4], label: &str, active: bool) {
    let t = &sink.theme.tokens;
    let [bx, by, bw, bh] = rect;
    let quad = SceneQuad::new(
        id,
        "wire_action",
        bx,
        by,
        bw,
        bh,
        if active { t.accent } else { t.panel_2 },
    )
    .with_border(if active { t.accent } else { t.border }, 2.0)
    .with_z_layer(Z_MODAL);
    sink.hit_rects.push(quad.to_layout_rect());
    sink.scene.push_quad(quad);
    sink.scene.push_text(SceneText {
        id: format!("{id}_txt"),
        x: bx + 2.0,
        y: by + 2.0,
        width: (bw - 4.0).max(8.0),
        height: (bh - 4.0).max(8.0),
        text: label.to_owned(),
        font_size: 9.5,
        bold: true,
        color: if active {
            contrast_on_accent(sink.theme)
        } else {
            t.text
        },
        align: TextAlign::Center,
        z_layer: Z_MODAL,
    });
}

fn extract_duration_us(obj: &Map<String, Value>) -> u32 {
    let raw = obj
        .get("payload")
        .and_then(|p| p.get("duration_us"))
        .or_else(|| obj.get("duration_us"));
    match raw {
        Some(v) => {
            if let Some(u) = v.as_u64() {
                u32::try_from(u).unwrap_or(u32::MAX)
            } else if let Some(f) = v.as_f64() {
                if f.is_finite() && f >= 0.0 {
                    f.round().min(f64::from(u32::MAX)) as u32
                } else {
                    0
                }
            } else {
                0
            }
        }
        None => 0,
    }
}

fn format_ts_hms_ms(ts_ms: u64) -> String {
    let day_ms = ts_ms % 86_400_000;
    let h = day_ms / 3_600_000;
    let m = (day_ms / 60_000) % 60;
    let s = (day_ms / 1_000) % 60;
    let ms = day_ms % 1_000;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

fn format_redacted_preview_lines(
    frame: Option<&WireFrame>,
    max_chars: usize,
    max_lines: usize,
) -> Vec<String> {
    let Some(f) = frame else {
        return vec!["{}".to_owned()];
    };
    let clean_payload = scrub_wire_payload(f.payload.clone());
    let display_payload = clean_payload
        .as_object()
        .and_then(|obj| {
            if obj.contains_key("message") {
                obj.get("payload")
            } else {
                None
            }
        })
        .unwrap_or(&clean_payload);
    let payload_compact =
        serde_json::to_string(display_payload).unwrap_or_else(|_| "{}".to_owned());
    let raw_lines = [
        "{".to_owned(),
        format!("  \"seq\": {},", f.seq),
        format!("  \"ts\": \"{}\",", format_ts_hms_ms(f.ts_ms)),
        format!("  \"route\": \"{} → {}\",", f.src, f.dst),
        format!("  \"method\": \"{}\",", f.method),
        format!(
            "  \"latency_us\": {}, \"bytes\": {},",
            f.latency_us, f.bytes
        ),
        format!("  \"payload\": {payload_compact}"),
    ];
    let max_c = max_chars.max(20);
    let mut out = Vec::with_capacity(max_lines);
    if max_lines <= 6 {
        for line in raw_lines.iter().take(max_lines.saturating_sub(1)) {
            out.push(truncate_line(line, max_c));
        }
        if max_lines > 0 {
            if let Some(payload_line) = raw_lines.last() {
                out.push(truncate_line(payload_line, max_c));
            }
        }
    } else {
        for line in raw_lines.iter().take(max_lines) {
            out.push(truncate_line(line, max_c));
        }
    }
    out
}

fn truncate_line(line: &str, max_c: usize) -> String {
    if line.chars().count() <= max_c {
        return line.to_owned();
    }
    let mut s: String = line.chars().take(max_c.saturating_sub(3)).collect();
    s.push_str("...");
    s
}

/// Formats a token count compactly (`950`, `1.2k`, `2.5M`).
#[must_use]
pub fn format_compact_tokens(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    let (scaled, suffix) = if n < 1_000_000 {
        ((n as f64) / 1_000.0, "k")
    } else {
        ((n as f64) / 1_000_000.0, "M")
    };
    let s = format!("{scaled:.1}");
    let trimmed = s.strip_suffix(".0").unwrap_or(&s);
    format!("{trimmed}{suffix}")
}

/// Formats a finite non-negative USD cost truthfully (`$0.12`, `$0.0042`).
#[must_use]
pub fn format_cost_usd(cost: f64) -> Option<String> {
    if !cost.is_finite() || cost < 0.0 {
        return None;
    }
    let cost = if cost == 0.0 { 0.0 } else { cost };
    if cost > 0.0 && cost < 0.01 {
        Some(format!("${cost:.4}"))
    } else {
        Some(format!("${cost:.2}"))
    }
}

/// Formats structured [`TokenUsage`] counters into a compact single-line breakdown.
#[must_use]
pub fn format_token_breakdown(tokens: &TokenUsage) -> Option<String> {
    if let Some(total) = tokens.total_tokens() {
        let mut parts = Vec::with_capacity(4);
        if let Some(v) = tokens.input {
            parts.push(format!("in {}", format_compact_tokens(v)));
        }
        if let Some(v) = tokens.output {
            parts.push(format!("out {}", format_compact_tokens(v)));
        }
        if let Some(v) = tokens.cache_read {
            parts.push(format!("cr {}", format_compact_tokens(v)));
        }
        if let Some(v) = tokens.cache_write {
            parts.push(format!("cw {}", format_compact_tokens(v)));
        }
        return Some(format!(
            "{} tok ({})",
            format_compact_tokens(total),
            parts.join(" / ")
        ));
    }
    if let (Some(used), Some(win)) = (tokens.context_used, tokens.context_window) {
        if win > 0 {
            return Some(format!(
                "ctx {}/{}",
                format_compact_tokens(used),
                format_compact_tokens(win)
            ));
        }
    }
    None
}

/// Maps a non-empty [`OscProgramStatusKind`] to its lowercase display badge.
#[must_use]
pub const fn format_attention_kind(kind: OscProgramStatusKind) -> Option<&'static str> {
    match kind {
        OscProgramStatusKind::None => None,
        OscProgramStatusKind::Permission => Some("permission"),
        OscProgramStatusKind::Question => Some("question"),
        OscProgramStatusKind::Auth => Some("auth"),
    }
}

fn is_forbidden_telemetry_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

fn has_visible_telemetry_chars(raw: &str) -> bool {
    raw.chars()
        .any(|ch| !ch.is_whitespace() && !is_forbidden_telemetry_char(ch))
}

/// Strips control/bidi characters, collapses whitespace (`\n`/`\r`/`\t`/spaces), and strictly
/// bounds display length to `<= max_chars` Unicode scalars without spurious trailing ellipses.
#[must_use]
pub fn sanitize_telemetry_display(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if count > 0 {
                pending_space = true;
            }
            continue;
        }
        if is_forbidden_telemetry_char(ch) {
            continue;
        }
        let need = usize::from(pending_space) + 1;
        if count + need > max_chars {
            if max_chars == 1 {
                out.clear();
                out.push('…');
            } else if count == max_chars {
                let _ = out.pop();
                out.push('…');
            } else {
                out.push('…');
            }
            return out;
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        out.push(ch);
        count += 1;
    }
    out
}
