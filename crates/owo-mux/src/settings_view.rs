//! `Cmd+/` Unified Searchable Settings auto-rendered from protocol/service JSON schemas
//! (`OwO-Workshop/owo-core-v2#10`, `#64`, `#76`, `CHARTER.md` §10.1,
//! `spec/schemas/v2/owo-component.schema.json`).
//!
//! Renders the biome-overgrown `780px` `.v16-frame` modal at `Z_MODAL` over `Z_MODAL_SCRIM`
//! with `biome_art::append_modal_ornaments` at `Z_MODAL_ORNAMENT` in Fun mode, two-row
//! SQLite WAL / `config_rev` snapshot rollback & `Undo` bar, `PxIcon::Search` bar, `196px`
//! 8-category left rail, and interactive segmented cards (Fun/Boring, 4 palettes, 10 biomes,
//! `display.buddy_installed`, `display.reduce_motion`, auth chips, BuddyBrain, etc.).

use std::cell::Cell;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;

use owo_ctl::agent_registry::AgentRegistry;
use owo_ctl::session_presets::{is_builtin_preset_id, is_valid_agent_kind};
use owo_ctl::{contains_raw_secret, LayoutRect};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::biome_art::{self, ALL_BIOME_IDS};
use crate::live_data::{canonical_auth_provider_key, title_case_provider_id};
use crate::monitor_wire::{PermissionGuideState, PermissionHealthRow};
use crate::palette::ResolvedTheme;
use crate::px_icon::PxIcon;
use crate::raster::{
    clamp_terminal_font_size, normalize_terminal_font_family, DEFAULT_TERMINAL_FONT_FAMILY,
    DEFAULT_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE, MIN_TERMINAL_FONT_SIZE,
};
use crate::render_target::{
    push_pixel_scrollbar, ColorRgba, PixelScrollbarParams, Rect, RenderScene, SceneQuad, SceneText,
    TextAlign, Z_MODAL, Z_MODAL_SCRIM, PIXEL_SCROLLBAR_WIDTH,
};
use crate::right_panel::{
    contrast_on_accent, is_light_theme, modal_scrim_color, push_px_icon_themed,
};
use crate::session_presets::{parse_presets_json, CustomSessionPreset};
use crate::DisplayMode;

/// Scope hint from `x-owo-scope` (`owo-component.schema.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingScope {
    Global,
    Product,
    Workspace,
    Session,
}

impl SettingScope {
    fn parse(raw: Option<&str>) -> Self {
        match raw.unwrap_or("global") {
            "product" => Self::Product,
            "workspace" => Self::Workspace,
            "session" => Self::Session,
            _ => Self::Global,
        }
    }
}

/// Control widget hint from `x-owo-widget` (`owo-component.schema.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingWidget {
    Toggle,
    Slider,
    Select,
    Text,
    Number,
    Secret,
    Path,
    ReadOnly,
}

impl SettingWidget {
    fn parse(
        raw: Option<&str>,
        value_type: &str,
        has_enum: bool,
        read_only: bool,
        secret: bool,
    ) -> Self {
        if read_only {
            return Self::ReadOnly;
        }
        if secret {
            return Self::Secret;
        }
        match raw {
            Some("toggle") => Self::Toggle,
            Some("slider") => Self::Slider,
            Some("select") => Self::Select,
            Some("text") => Self::Text,
            Some("number") => Self::Number,
            Some("secret") => Self::Secret,
            Some("path") => Self::Path,
            _ => {
                if has_enum {
                    Self::Select
                } else {
                    match value_type {
                        "boolean" | "bool" => Self::Toggle,
                        "integer" | "number" | "float" => Self::Number,
                        "secret" => Self::Secret,
                        _ => Self::Text,
                    }
                }
            }
        }
    }
}

/// Auto-generated left category rail entry inside the `Cmd+/` Unified Settings modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingCategory {
    pub id: String,
    pub label: String,
    pub order: u32,
}

/// Single schema-rendered setting row.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingEntry {
    pub key: String,
    pub category: String,
    pub label: String,
    pub description: String,
    pub scope: SettingScope,
    pub widget: SettingWidget,
    pub value_type: String,
    pub options: Vec<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub read_only: bool,
    pub secret: bool,
    pub default_value: Option<Value>,
    pub current_value: Value,
}

impl SettingEntry {
    /// Returns a UI-safe display string that NEVER exposes raw secret values.
    #[must_use]
    pub fn display_value(&self) -> String {
        if self.secret || self.widget == SettingWidget::Secret {
            return "[REDACTED]".to_owned();
        }
        match &self.current_value {
            Value::Null => "unset".to_owned(),
            Value::Bool(b) => if *b { "ON" } else { "OFF" }.to_owned(),
            Value::Number(n) => n.to_string(),
            Value::String(s) => {
                if is_valid_secret_ref(s) || looks_like_secret_ref_uri(s) {
                    "[REDACTED]".to_owned()
                } else {
                    s.clone()
                }
            }
            Value::Array(items) => format!("[{} items]", items.len()),
            Value::Object(map) => format!("{{{} keys}}", map.len()),
        }
    }
}

/// Active inline edit draft for editable generic Settings cards (`Slider`, `Number`, `Text`,
/// `Path`, `Secret`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingEditDraft {
    pub key: String,
    pub buffer: String,
    pub error: Option<String>,
}

/// Versioned config change entry powering Settings Undo & multi-revision rollback (`config_rev`).
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigHistoryEntry {
    pub rev: u64,
    pub key: String,
    pub old_value: Value,
    pub new_value: Value,
    pub ts_ms: u64,
}

/// Errors produced during schema ingestion or setting mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    InvalidSchema(String),
    NotFound(String),
    ReadOnly(String),
    InvalidValue(String),
    RawSecretRejected(String),
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchema(msg) => write!(f, "invalid settings schema: {msg}"),
            Self::NotFound(key) => write!(f, "unknown setting key '{key}'"),
            Self::ReadOnly(key) => write!(f, "setting '{key}' is read-only"),
            Self::InvalidValue(msg) => write!(f, "invalid setting value: {msg}"),
            Self::RawSecretRejected(key) => write!(
                f,
                "setting '{key}' requires a keychain:// or x-owo-secret-ref:// reference (raw secret rejected)"
            ),
        }
    }
}

impl Error for SettingsError {}

const BORING_PALETTE_BUTTONS: [(&str, &str); 4] = [
    ("slate-dark", "Slate Dark"),
    ("graphite", "Graphite"),
    ("paper-light", "Paper Light"),
    ("nord-clean", "Nord Clean"),
];

const BUDDY_BRAIN_BUTTONS: [(&str, &str); 3] = [
    ("code", "code (0 MB)"),
    ("local_llm", "local_llm"),
    ("off", "off"),
];

const AUTH_PROVIDER_CHIP_COLS: usize = 5;
const MAX_AVAILABLE_AUTH_PROVIDERS: usize = 64;

const DEFAULT_AUTH_PROVIDER_CHIPS: [(&str, &str); 17] = [
    ("gh", "GitHub"),
    ("aws", "AWS"),
    ("tailscale", "Tailscale"),
    ("anthropic", "Anthropic"),
    ("openai", "OpenAI"),
    ("google", "Google"),
    ("bedrock", "Bedrock"),
    ("vertex", "Vertex"),
    ("openrouter", "OpenRouter"),
    ("xai", "xAI"),
    ("kimi", "Kimi"),
    ("local", "Local"),
    ("agy", "AGY"),
    ("gemini", "Gemini"),
    ("claude", "Claude"),
    ("codex", "Codex"),
    ("grok", "Grok"),
];

fn auth_provider_chip_label(id: &str) -> String {
    let lower = id.trim().to_ascii_lowercase();
    let lower_key = canonical_auth_provider_key(&lower);
    if let Some((_, label)) = DEFAULT_AUTH_PROVIDER_CHIPS
        .iter()
        .find(|(pid, _)| *pid == lower || canonical_auth_provider_key(pid) == lower_key)
    {
        return (*label).to_owned();
    }
    title_case_provider_id(&lower)
}

fn is_valid_auth_provider_slug(slug: &str) -> bool {
    slug != "shell" && is_valid_agent_kind(slug) && !contains_raw_secret(slug)
}

/// Unified VS Code-style Searchable Settings view (`Cmd+/` / `Cmd+1..9`).
#[derive(Debug, Clone)]
pub struct SettingsViewState {
    pub is_open: bool,
    buddy_installed: bool,
    search_query: String,
    active_category: String,
    config_rev: u64,
    scroll_offset: usize,
    categories: Vec<SettingCategory>,
    entries: Vec<SettingEntry>,
    history: Vec<ConfigHistoryEntry>,
    pub(crate) caffeine_request: Option<std::sync::mpsc::Sender<Value>>,
    focus_in_cards: bool,
    focused_card_idx: usize,
    active_edit: Option<SettingEditDraft>,
    buddy_brain_status_badge: Option<String>,
    custom_session_presets: Vec<CustomSessionPreset>,
    custom_registered_agents: Vec<(String, String)>,
    external_auth_providers: Vec<String>,
    agent_auth_providers: Vec<String>,
    available_auth_providers: Vec<(String, String)>,
    mac_permissions: Vec<PermissionHealthRow>,
    active_permission_guide: Option<PermissionGuideState>,
    last_visible_cards: Cell<usize>,
}

impl Default for SettingsViewState {
    fn default() -> Self {
        Self::with_core_defaults()
    }
}

impl SettingsViewState {
    /// Seeds Unified Settings with all 33 Variant `#16` OwO v2 core schema keys across all 8
    /// canonical categories (`Display & Identity` through `Control Plane / owod`).
    #[must_use]
    pub fn with_core_defaults() -> Self {
        let mut view = Self {
            is_open: false,
            buddy_installed: false,
            search_query: String::new(),
            active_category: "all".into(),
            config_rev: 0,
            scroll_offset: 0,
            categories: Vec::new(),
            entries: Vec::new(),
            history: Vec::new(),
            caffeine_request: None,
            focus_in_cards: false,
            focused_card_idx: 0,
            active_edit: None,
            buddy_brain_status_badge: None,
            custom_session_presets: Vec::new(),
            custom_registered_agents: Vec::new(),
            external_auth_providers: Vec::new(),
            agent_auth_providers: Vec::new(),
            available_auth_providers: DEFAULT_AUTH_PROVIDER_CHIPS
                .iter()
                .map(|(id, lbl)| ((*id).to_owned(), (*lbl).to_owned()))
                .collect(),
            mac_permissions: Vec::new(),
            active_permission_guide: None,
            last_visible_cards: Cell::new(5),
        };

        let core_schema = json!({
            "fields": [
                {
                    "key": "display.mode",
                    "title": "Identity Mode",
                    "value_type": { "enum": ["boring", "fun"] },
                    "default_value": "boring",
                    "description": "Switch between Fun (pixel-biome) and Boring (clean-studio) with strict layout invariance."
                },
                {
                    "key": "display.palette",
                    "title": "Boring Color Palette",
                    "value_type": { "enum": ["slate-dark", "graphite", "paper-light", "nord-clean"] },
                    "default_value": "slate-dark",
                    "description": "Corporate palette used when Identity is set to Boring (clean-studio)."
                },
                {
                    "key": "display.biome",
                    "title": "Living Pixel Biome",
                    "value_type": { "enum": ALL_BIOME_IDS },
                    "default_value": "ancient-temple",
                    "description": "Active Fun-mode biome synchronized across Mux, Speak, and OwO Terminal."
                },
                {
                    "key": "display.buddy_installed",
                    "title": "Simulate owo-buddy Uninstalled Gate",
                    "value_type": "bool",
                    "default_value": false,
                    "description": "When OFF, hides/disables Fun mode in Identity and forces Boring (clean-studio) with 0 MB owo-buddyd."
                },
                {
                    "key": "display.audio",
                    "title": "Buddy & UI Audio Cues",
                    "value_type": "bool",
                    "default_value": false,
                    "description": "Opt-in cross-surface WAV/Opus audio cues (muted automatically whenever OwO Speak is Listening)."
                },
                {
                    "key": "display.reduce_motion",
                    "title": "Reduce Motion",
                    "value_type": "bool",
                    "default_value": false,
                    "description": "Pauses biome particles, buddy roaming, >62% tile shake, and switches delete_fx to a static linear bar."
                },
                {
                    "key": "auth.enabled_providers",
                    "title": "Top-Bar Live Auth Status Pills",
                    "value_type": "string_array",
                    "default_value": ["gh", "aws", "tailscale", "agy", "gemini", "claude", "codex"],
                    "description": "Choose which owo-authd providers appear as live 26px top-bar status pills."
                },
                {
                    "key": "auth.switch_confirm",
                    "title": "Confirm Tier 2/3 Agent Handoff",
                    "value_type": "bool",
                    "default_value": true,
                    "description": "Require 1-click confirmation of <scratch>/handoff-<session>.md before switching agent auth profiles."
                },
                {
                    "key": "auth.mac_permissions",
                    "title": "Mac Permissions & Guided Approval",
                    "value_type": "string",
                    "default_value": "No permissions reported yet",
                    "description": "Live per-app macOS TCC permissions, DR signing health, latched folder scopes, and System Settings walkthroughs.",
                    "readOnly": true
                },
                {
                    "key": "mux.font_family",
                    "title": "Terminal Font Family",
                    "value_type": "string",
                    "default_value": DEFAULT_TERMINAL_FONT_FAMILY,
                    "description": "Monospace font family for the terminal viewport (falls back cleanly to bundled OFL-1.1 0xProto if unavailable)."
                },
                {
                    "key": "mux.font_size",
                    "title": "Terminal Font Size",
                    "value_type": "number",
                    "default_value": DEFAULT_TERMINAL_FONT_SIZE,
                    "minimum": MIN_TERMINAL_FONT_SIZE,
                    "maximum": MAX_TERMINAL_FONT_SIZE,
                    "description": "Terminal font size in logical points (⌘+ / ⌘- / ⌘0 to zoom, 8–36 pt)."
                },
                {
                    "key": crate::caffeine::KEY,
                    "title": "Caffeine",
                    "value_type": { "enum": ["Always", "AC only", "Battery only", "Off"] },
                    "default_value": "Always",
                    "description": "Keep your Mac awake while Mux runs. Uses more battery."
                },
                {
                    "key": "mux.buddy_gear",
                    "title": "Biome Auto Buddy Gear",
                    "value_type": "bool",
                    "default_value": true,
                    "description": "Automatically equip biome-matched hats on the habitat helper buddy in Fun mode."
                },
                {
                    "key": "mux.left_option_as_alt",
                    "title": "Left Option as Alt/Meta",
                    "value_type": "bool",
                    "default_value": false,
                    "description": "Send Escape/Alt sequences for Left Option in the terminal instead of macOS composed symbols & dead keys."
                },
                {
                    "key": "mux.right_option_as_alt",
                    "title": "Right Option as Alt/Meta",
                    "value_type": "bool",
                    "default_value": false,
                    "description": "Send Escape/Alt sequences for Right Option in the terminal instead of macOS composed symbols & dead keys."
                },
                {
                    "key": "mux.default_session_preset",
                    "title": "Default ⌘N Action",
                    "value_type": { "enum": ["shell"] },
                    "default_value": "shell",
                    "description": "Session tile launched on single-tap ⌘N (Shell or any saved custom tile)."
                },
                {
                    "key": "mux.session_presets",
                    "title": "Named Session Presets (⌘N×2)",
                    "value_type": "array",
                    "default_value": [],
                    "description": "Custom named launch presets with workspace folder creation, setup commands, and agent args."
                },
                {
                    "key": crate::screensaver::KEY_ENABLED,
                    "title": "Screensaver Auto-Start",
                    "value_type": "bool",
                    "default_value": true,
                    "description": "Start Screensaver automatically after human keyboard/mouse idle timeout."
                },
                {
                    "key": crate::screensaver::KEY_IDLE_MINUTES,
                    "title": "Screensaver Idle Timeout (min)",
                    "value_type": { "enum": ["Off", "2", "5", "10", "15"] },
                    "default_value": "5",
                    "description": "Minutes of human input idle before Screensaver starts (PTY output never resets idle)."
                },
                {
                    "key": crate::screensaver::KEY_POWER_MODE,
                    "title": "Screensaver Keep Display Awake",
                    "value_type": { "enum": ["Always", "AC only", "Battery only", "Off"] },
                    "default_value": "AC only",
                    "description": "Display sleep allowed. Releases on screen lock, lid close, or max-awake cap."
                },
                {
                    "key": crate::screensaver::KEY_MAX_AWAKE_MINUTES,
                    "title": "Screensaver Max Awake Cap (min)",
                    "value_type": "integer",
                    "default_value": crate::screensaver::DEFAULT_MAX_AWAKE_MINUTES,
                    "minimum": 0,
                    "maximum": crate::screensaver::MAX_AWAKE_MINUTES_LIMIT,
                    "description": "Maximum minutes Screensaver keeps display awake before fail-closed release (0 = unlimited)."
                },
                {
                    "key": "speak.encrypt",
                    "title": "Encrypt Vault (.owoe + Keychain)",
                    "value_type": "bool",
                    "default_value": false,
                    "description": "Default OFF uses 0600 local SQLite. Opt-in ON writes encrypted .owoe blobs with x-owo-secret-ref."
                },
                {
                    "key": "speak.hotkey",
                    "title": "Push-to-Talk Hotkey",
                    "value_type": "string",
                    "default_value": "Fn / Right Opt",
                    "description": "Local zero-network Whisper trigger; pill skin follows Identity (pixel-biome vs native-minimal).",
                    "readOnly": true
                },
                {
                    "key": "hardware.terminal_settle_ms",
                    "title": "OwO Terminal AMOLED Settle",
                    "value_type": "string",
                    "default_value": "250 ms · VID 0x303A",
                    "description": "Buttonless 600x450 RGB565 QSPI AMOLED over USB CDC (VID 0x303A).",
                    "readOnly": true
                },
                {
                    "key": "hardware.pad_layout",
                    "title": "OwO Pad (RP2040 3-Key HID)",
                    "value_type": "string",
                    "default_value": "Talk / Hop / Confirm",
                    "description": "Identical 3-key hardware macros across Fun and Boring modes.",
                    "readOnly": true
                },
                {
                    "key": "macros.cold_start",
                    "title": "Auto-Start via owod",
                    "value_type": "bool",
                    "default_value": true,
                    "description": "Launch owo-macros daemon on demand through owod socket activation."
                },
                {
                    "key": "macros.ax_hotkeys",
                    "title": "Global Hotkey Listener",
                    "value_type": "bool",
                    "default_value": true,
                    "description": "Route global chord triggers via macros/control.sock (0600)."
                },
                {
                    "key": "buddy.enabled",
                    "title": "Buddy Actor Enabled",
                    "value_type": "bool",
                    "default_value": true,
                    "description": "Pause or resume the buddy actor and SHM overlay without leaving Fun mode or uninstalling owo-buddy."
                },
                {
                    "key": "buddy.brain",
                    "title": "BuddyBrain Engine",
                    "value_type": { "enum": ["code", "local_llm", "off"] },
                    "default_value": "code",
                    "description": "code (0 MB deterministic default), local_llm (local Metal/CPU GGUF quips with code fallback), or off (pauses brain reactions without exiting owo-buddyd)."
                },
                {
                    "key": "buddy.roaming",
                    "title": "Habitat Autonomous Roaming",
                    "value_type": "bool",
                    "default_value": true,
                    "description": "Allow the 40x40 pixel helper to patrol alcove props when Reduce Motion is OFF."
                },
                {
                    "key": "owod.system_health",
                    "title": "System Health & Permissions",
                    "value_type": "string",
                    "default_value": "Checking fleet health…",
                    "description": "Live OwO v2 daemon versions, commit skew, and macOS TCC permissions via ⌘M System Monitor.",
                    "readOnly": true
                },
                {
                    "key": "owod.protocol",
                    "title": "Control Plane Wire Protocol",
                    "value_type": "string",
                    "default_value": "owo-ctl 2.0.0",
                    "description": "Zero-copy SCM_RIGHTS socketpairs + deterministic step(state, event) event log.",
                    "readOnly": true
                },
                {
                    "key": "owod.launchd_auth",
                    "title": "Warm Launchd Peer Auth",
                    "value_type": "string",
                    "default_value": "LOCAL_PEERTOKEN",
                    "description": "Same-UID peer verification over owod.sock via LOCAL_PEERTOKEN.",
                    "readOnly": true
                }
            ]
        });
        let _ = view.ingest_config_schema(&core_schema);
        view
    }

    pub fn set_buddy_installed(&mut self, installed: bool) {
        self.buddy_installed = installed;
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.key == "display.buddy_installed")
        {
            entry.current_value = Value::Bool(installed);
        }
    }

    #[must_use]
    pub const fn buddy_installed(&self) -> bool {
        self.buddy_installed
    }

    /// Returns whether `display.audio` (opt-in WAV/Opus audio cues) is currently enabled.
    #[must_use]
    pub fn display_audio(&self) -> bool {
        self.entries
            .iter()
            .find(|e| e.key == "display.audio")
            .and_then(|e| e.current_value.as_bool())
            .unwrap_or(false)
    }

    /// Updates `display.audio` in place without recording an undo entry.
    pub fn set_display_audio(&mut self, enabled: bool) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.key == "display.audio") {
            entry.current_value = Value::Bool(enabled);
        }
    }

    /// Updates the live fleet summary displayed on the `owod.system_health` Settings card.
    pub fn set_system_health_summary(&mut self, summary: impl Into<String>) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.key == "owod.system_health")
        {
            entry.current_value = Value::String(summary.into());
        }
    }

    /// Updates the unified Mac Permissions checklist & active guided approval walkthrough
    /// mirrored from `auth:permissions.local` and `<svc>:permissions`.
    pub fn set_mac_permissions(
        &mut self,
        rows: Vec<PermissionHealthRow>,
        guide: Option<PermissionGuideState>,
    ) {
        let total = rows.len();
        let granted = rows
            .iter()
            .filter(|r| r.status == "granted" && !r.requires_restart && !r.has_unstable_dr())
            .count();
        let dr_warns = rows
            .iter()
            .filter(|r| r.has_unstable_dr())
            .map(|r| r.bundle_id.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        let latched = rows.iter().filter(|r| r.is_latched_folder()).count();
        let summary = if total == 0 {
            "No permissions reported yet".to_owned()
        } else {
            let mut parts = vec![format!("{granted}/{total} granted")];
            if dr_warns > 0 {
                parts.push(format!("{dr_warns} DR warn"));
            }
            if latched > 0 {
                parts.push(format!("{latched} folder paused"));
            }
            parts.join(" · ")
        };
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.key == "auth.mac_permissions")
        {
            entry.current_value = Value::String(summary);
        }
        self.mac_permissions = rows;
        self.active_permission_guide = guide;
    }

    /// Returns the mirrored unified Mac Permissions rows rendered in Settings -> Auth.
    #[must_use]
    pub fn mac_permissions(&self) -> &[PermissionHealthRow] {
        &self.mac_permissions
    }

    /// Returns the active guided approval walkthrough mirrored in Settings -> Auth.
    #[must_use]
    pub const fn active_permission_guide(&self) -> Option<&PermissionGuideState> {
        self.active_permission_guide.as_ref()
    }

    /// Returns a snapshot of ALL writable generic Settings entries suitable for `owod` `config.set`
    /// diffing (including dynamically ingested `settings_meta` plugin keys such as `speak.*`,
    /// `macros.*`, `auth.*`, `hw.*`, and `updater.*`). Excludes UI-only simulation toggles and keys
    /// already persisted by dedicated sync paths (`PersistedDisplayState`, `PersistedWorkspaceState`,
    /// `PersistedSessionPresetsState`, and `mux.caffeine`) to avoid duplicate `config.set` revisions.
    #[must_use]
    pub fn snapshot_writable_values(&self) -> BTreeMap<String, Value> {
        let mut out = BTreeMap::new();
        for entry in &self.entries {
            if entry.read_only || entry.widget == SettingWidget::ReadOnly {
                continue;
            }
            if matches!(
                entry.key.as_str(),
                "display.buddy_installed"
                    | "display.mode"
                    | "display.palette"
                    | "display.biome"
                    | "display.audio"
                    | "display.reduce_motion"
                    | "mux.buddy_gear"
                    | "mux.left_option_as_alt"
                    | "mux.right_option_as_alt"
                    | "mux.font_family"
                    | "mux.font_size"
                    | "mux.default_session_preset"
                    | "mux.caffeine"
                    | "mux.session_presets"
                    | "mux.workspace"
                    | "buddy.roaming"
                    | "buddy.enabled"
                    | "buddy.brain"
            ) {
                continue;
            }
            if entry.secret || entry.widget == SettingWidget::Secret {
                if entry.current_value.is_null() {
                    out.insert(entry.key.clone(), Value::Null);
                    continue;
                }
                let valid = entry
                    .current_value
                    .as_str()
                    .is_some_and(is_valid_secret_ref);
                if !valid {
                    continue;
                }
            }
            out.insert(entry.key.clone(), entry.current_value.clone());
        }
        out
    }

    /// Returns whether `display.reduce_motion` is currently enabled (`ON`).
    #[must_use]
    pub fn reduce_motion(&self) -> bool {
        self.entries
            .iter()
            .find(|e| e.key == "display.reduce_motion")
            .and_then(|e| e.current_value.as_bool())
            .unwrap_or(false)
    }

    /// Returns whether `mux.buddy_gear` (biome-matched auto hats on the habitat helper buddy) is
    /// enabled (default `true`).
    #[must_use]
    pub fn mux_buddy_gear(&self) -> bool {
        self.entries
            .iter()
            .find(|e| e.key == "mux.buddy_gear")
            .and_then(|e| e.current_value.as_bool())
            .unwrap_or(true)
    }

    /// Returns whether `mux.left_option_as_alt` is enabled (default `false` so non-US composed
    /// characters and dead keys work natively out of the box).
    #[must_use]
    pub fn left_option_as_alt(&self) -> bool {
        self.entries
            .iter()
            .find(|e| e.key == "mux.left_option_as_alt")
            .and_then(|e| e.current_value.as_bool())
            .unwrap_or(false)
    }

    /// Returns whether `mux.right_option_as_alt` is enabled (default `false` so non-US composed
    /// characters and dead keys work natively out of the box).
    #[must_use]
    pub fn right_option_as_alt(&self) -> bool {
        self.entries
            .iter()
            .find(|e| e.key == "mux.right_option_as_alt")
            .and_then(|e| e.current_value.as_bool())
            .unwrap_or(false)
    }

    /// Returns the normalized `mux.font_family` setting (default `"0xProto"`).
    #[must_use]
    pub fn terminal_font_family(&self) -> String {
        self.entries
            .iter()
            .find(|e| e.key == "mux.font_family")
            .and_then(|e| e.current_value.as_str())
            .map(normalize_terminal_font_family)
            .unwrap_or_else(|| DEFAULT_TERMINAL_FONT_FAMILY.to_owned())
    }

    /// Returns the clamped `mux.font_size` setting in logical points (`8.0..=36.0`, default `13.0`).
    #[must_use]
    pub fn terminal_font_size(&self) -> f64 {
        self.entries
            .iter()
            .find(|e| e.key == "mux.font_size")
            .and_then(|e| e.current_value.as_f64())
            .map_or(DEFAULT_TERMINAL_FONT_SIZE, clamp_terminal_font_size)
    }

    /// Returns the active `mux.default_session_preset` ID (defaults to `"shell"`).
    #[must_use]
    pub fn default_session_preset(&self) -> &str {
        self.entries
            .iter()
            .find(|e| e.key == "mux.default_session_preset")
            .and_then(|e| e.current_value.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("shell")
    }

    /// Returns the currently synchronized custom session presets.
    #[must_use]
    pub fn custom_session_presets(&self) -> &[CustomSessionPreset] {
        &self.custom_session_presets
    }

    /// Returns the human display name for the built-in shell tile, saved custom tiles, or
    /// custom registered agents from [`AgentRegistry`].
    #[must_use]
    pub fn session_preset_display_name(&self, preset_id: &str) -> String {
        if let Some(custom) = self
            .custom_session_presets
            .iter()
            .find(|p| p.id == preset_id)
        {
            return custom.name.clone();
        }
        if let Some((_, name)) = self
            .custom_registered_agents
            .iter()
            .find(|(id, _)| id == preset_id)
        {
            return name.clone();
        }
        "Shell (zsh)".to_owned()
    }

    /// Returns the dynamic list of `(provider_id, label)` chips rendered for `auth.enabled_providers`.
    #[must_use]
    pub fn available_auth_providers(&self) -> &[(String, String)] {
        &self.available_auth_providers
    }

    fn rebuild_available_auth_providers(&mut self) {
        let mut chips: Vec<(String, String)> = DEFAULT_AUTH_PROVIDER_CHIPS
            .iter()
            .map(|(id, lbl)| ((*id).to_owned(), (*lbl).to_owned()))
            .collect();
        for raw in self
            .external_auth_providers
            .iter()
            .chain(self.agent_auth_providers.iter())
        {
            if chips.len() >= MAX_AVAILABLE_AUTH_PROVIDERS {
                break;
            }
            let canon = canonical_auth_provider_key(raw);
            if chips
                .iter()
                .any(|(existing, _)| canonical_auth_provider_key(existing) == canon)
            {
                continue;
            }
            chips.push((raw.clone(), auth_provider_chip_label(raw)));
        }
        self.available_auth_providers = chips;
    }

    /// Merges additional auth provider IDs (from `owo-authd` or config) into the dynamic
    /// `auth.enabled_providers` chip list, failing closed on invalid/secret/excess slugs.
    pub fn sync_available_auth_providers<I, S>(&mut self, providers: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for raw in providers {
            if self.external_auth_providers.len() >= MAX_AVAILABLE_AUTH_PROVIDERS {
                break;
            }
            let trimmed = raw.as_ref().trim().to_ascii_lowercase();
            if !is_valid_auth_provider_slug(&trimmed) {
                continue;
            }
            let canon = canonical_auth_provider_key(&trimmed);
            if self
                .external_auth_providers
                .iter()
                .any(|existing| canonical_auth_provider_key(existing) == canon)
            {
                continue;
            }
            self.external_auth_providers.push(trimmed);
        }
        self.rebuild_available_auth_providers();
    }

    /// Synchronizes custom launchable picker agents and agent-declared auth providers from
    /// [`AgentRegistry`]; removing an agent also removes its orphaned custom auth chip.
    pub fn sync_agent_registry(&mut self, registry: &AgentRegistry) {
        self.custom_registered_agents = registry
            .list()
            .iter()
            .filter(|m| {
                m.show_in_picker
                    && !is_builtin_preset_id(&m.id)
                    && m.command.as_deref().is_some_and(|c| !c.trim().is_empty())
            })
            .map(|m| (m.id.clone(), m.name.clone()))
            .collect();
        self.agent_auth_providers = registry
            .auth_providers()
            .into_iter()
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| is_valid_auth_provider_slug(p))
            .take(MAX_AVAILABLE_AUTH_PROVIDERS)
            .collect();
        self.rebuild_available_auth_providers();
        self.rebuild_default_preset_options();
    }

    fn rebuild_default_preset_options(&mut self) {
        let mut opts: Vec<String> = vec!["shell".to_owned()];
        for preset in &self.custom_session_presets {
            if !opts.iter().any(|o| o == &preset.id) {
                opts.push(preset.id.clone());
            }
        }
        for (agent_id, _) in &self.custom_registered_agents {
            if !opts.iter().any(|o| o == agent_id) {
                opts.push(agent_id.clone());
            }
        }
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.key == "mux.default_session_preset")
        {
            entry.options = opts.clone();
            let cur = entry.current_value.as_str().unwrap_or("shell");
            if !opts.iter().any(|o| o == cur) {
                entry.current_value = Value::String("shell".to_owned());
            }
        }
    }

    fn auth_providers_card_height(&self, visible_h: f64) -> f64 {
        let rows = self
            .available_auth_providers
            .len()
            .max(1)
            .div_ceil(AUTH_PROVIDER_CHIP_COLS);
        let desired = 62.0 + (rows as f64) * 24.0;
        if visible_h.is_finite() && visible_h > 82.0 {
            desired.min(visible_h)
        } else {
            desired
        }
    }

    /// Synchronizes custom session presets from shell or `owod` without recording an undo entry.
    pub fn sync_session_presets(&mut self, presets: &[CustomSessionPreset]) {
        self.custom_session_presets = presets.to_vec();
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.key == "mux.session_presets")
        {
            entry.current_value =
                serde_json::to_value(&self.custom_session_presets).unwrap_or_else(|_| json!([]));
        }
        self.rebuild_default_preset_options();
    }

    /// Updates `mux.default_session_preset` and records a settings revision.
    pub fn set_default_session_preset(
        &mut self,
        preset_id: &str,
        ts_ms: u64,
    ) -> Result<u64, SettingsError> {
        self.rebuild_default_preset_options();
        self.set_value(
            "mux.default_session_preset",
            Value::String(preset_id.to_owned()),
            ts_ms,
        )
    }

    /// Cycles `mux.default_session_preset` across built-in `Shell` and saved custom tiles.
    pub fn cycle_default_session_preset(&mut self, ts_ms: u64) -> Result<u64, SettingsError> {
        self.rebuild_default_preset_options();
        let next = self
            .entries
            .iter()
            .find(|e| e.key == "mux.default_session_preset")
            .and_then(|e| {
                if e.options.is_empty() {
                    return None;
                }
                let cur = e.current_value.as_str().unwrap_or("shell");
                let idx = e.options.iter().position(|o| o == cur).unwrap_or(0);
                Some(e.options[(idx + 1) % e.options.len()].clone())
            })
            .unwrap_or_else(|| "shell".to_owned());
        self.set_value("mux.default_session_preset", Value::String(next), ts_ms)
    }

    /// Updates `mux.session_presets` via Settings with full undo history support.
    pub fn set_custom_session_presets(
        &mut self,
        presets: Vec<CustomSessionPreset>,
        ts_ms: u64,
    ) -> Result<u64, SettingsError> {
        let encoded = serde_json::to_value(&presets)
            .map_err(|err| SettingsError::InvalidValue(err.to_string()))?;
        let rev = self.set_value("mux.session_presets", encoded, ts_ms)?;
        self.custom_session_presets = presets;
        self.rebuild_default_preset_options();
        Ok(rev)
    }

    /// Deletes a custom session preset by ID (never affects built-ins).
    pub fn delete_custom_session_preset(&mut self, preset_id: &str, ts_ms: u64) -> bool {
        let before = self.custom_session_presets.len();
        let remaining: Vec<CustomSessionPreset> = self
            .custom_session_presets
            .iter()
            .filter(|p| p.id != preset_id)
            .cloned()
            .collect();
        if remaining.len() == before {
            return false;
        }
        let was_default = self.default_session_preset() == preset_id;
        let ok = self.set_custom_session_presets(remaining, ts_ms).is_ok();
        if ok && was_default {
            let _ = self.set_default_session_preset("shell", ts_ms);
        }
        ok
    }

    /// Returns whether `buddy.roaming` (autonomous habitat patrol) is enabled (default `true`).
    #[must_use]
    pub fn buddy_roaming(&self) -> bool {
        self.entries
            .iter()
            .find(|e| e.key == "buddy.roaming")
            .and_then(|e| e.current_value.as_bool())
            .unwrap_or(true)
    }

    /// Returns whether `buddy.enabled` (independent buddy actor toggle) is enabled (default `true`).
    #[must_use]
    pub fn buddy_enabled(&self) -> bool {
        self.entries
            .iter()
            .find(|e| e.key == "buddy.enabled")
            .and_then(|e| e.current_value.as_bool())
            .unwrap_or(true)
    }

    /// Updates `buddy.enabled` in place without mutating `display.buddy_installed` or `display.mode`.
    pub fn set_buddy_enabled(&mut self, enabled: bool) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.key == "buddy.enabled") {
            entry.current_value = Value::Bool(enabled);
        }
    }

    /// Returns the active `buddy.brain` engine (`"code"` | `"local_llm"` | `"off"`, default `"code"`).
    #[must_use]
    pub fn buddy_brain(&self) -> &str {
        self.entries
            .iter()
            .find(|e| e.key == "buddy.brain")
            .and_then(|e| e.current_value.as_str())
            .filter(|s| matches!(*s, "code" | "local_llm" | "off"))
            .unwrap_or("code")
    }

    /// Updates `buddy.brain` in place when `brain` is `"code"`, `"local_llm"`, or `"off"`.
    pub fn set_buddy_brain(&mut self, brain: &str) -> bool {
        if !matches!(brain, "code" | "local_llm" | "off") {
            return false;
        }
        if let Some(entry) = self.entries.iter_mut().find(|e| e.key == "buddy.brain") {
            entry.current_value = Value::String(brain.to_owned());
            return true;
        }
        false
    }

    /// Updates the live brain readiness badge shown on the `buddy.brain` card (e.g. `LOCAL_LLM · METAL`).
    pub fn set_buddy_brain_status_badge(&mut self, badge: Option<String>) {
        self.buddy_brain_status_badge = badge;
    }

    #[must_use]
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    pub fn set_search_query(&mut self, query: impl Into<String>) {
        self.active_edit = None;
        self.search_query = query.into();
        self.scroll_offset = 0;
    }

    pub fn append_search_text(&mut self, text: &str) {
        self.active_edit = None;
        self.search_query.push_str(text);
        self.scroll_offset = 0;
    }

    pub fn backspace_search(&mut self) {
        self.search_query.pop();
        self.scroll_offset = 0;
    }

    #[must_use]
    pub const fn has_active_edit(&self) -> bool {
        self.active_edit.is_some()
    }

    #[must_use]
    pub fn active_edit(&self) -> Option<&SettingEditDraft> {
        self.active_edit.as_ref()
    }

    /// Starts inline editing for an editable generic widget (`Slider`, `Number`, `Text`, `Path`,
    /// `Secret`). Never prefills stored secret URIs into the draft buffer.
    pub fn begin_edit(&mut self, key: &str) -> bool {
        let Some(entry) = self.entries.iter().find(|e| e.key == key) else {
            return false;
        };
        if entry.read_only
            || entry.widget == SettingWidget::ReadOnly
            || !matches!(
                entry.widget,
                SettingWidget::Slider
                    | SettingWidget::Number
                    | SettingWidget::Text
                    | SettingWidget::Path
                    | SettingWidget::Secret
            )
        {
            return false;
        }
        let buffer = if entry.secret || entry.widget == SettingWidget::Secret {
            String::new()
        } else {
            match &entry.current_value {
                Value::String(s) if !is_valid_secret_ref(s) && !looks_like_secret_ref_uri(s) => {
                    s.clone()
                }
                Value::Number(n) => n.to_string(),
                Value::Null | Value::String(_) => String::new(),
                _ => entry.display_value(),
            }
        };
        self.active_edit = Some(SettingEditDraft {
            key: key.to_owned(),
            buffer,
            error: None,
        });
        if let Some(vis_idx) = self.visible_entries().iter().position(|e| e.key == key) {
            self.focus_in_cards = true;
            self.focused_card_idx = vis_idx;
        }
        true
    }

    pub fn append_edit_text(&mut self, text: &str) {
        if let Some(ref mut draft) = self.active_edit {
            for ch in text.chars().filter(|&c| c != '\n' && c != '\r') {
                draft.buffer.push(ch);
            }
            draft.error = None;
        }
    }

    pub fn backspace_edit_text(&mut self) {
        if let Some(ref mut draft) = self.active_edit {
            draft.buffer.pop();
            draft.error = None;
        }
    }

    pub fn cancel_active_edit(&mut self) -> bool {
        self.active_edit.take().is_some()
    }

    /// Parses, validates, and commits the active inline edit through [`Self::set_value`].
    /// On validation error, keeps the draft open with inline error text and leaves `config_rev`
    /// unchanged.
    pub fn commit_active_edit(&mut self, ts_ms: u64) -> Result<Option<String>, SettingsError> {
        let Some((key, raw)) = self
            .active_edit
            .as_ref()
            .map(|d| (d.key.clone(), d.buffer.clone()))
        else {
            return Ok(None);
        };
        let Some((widget, value_type, secret)) = self
            .entries
            .iter()
            .find(|e| e.key == key)
            .map(|e| (e.widget, e.value_type.clone(), e.secret))
        else {
            self.active_edit = None;
            return Err(SettingsError::NotFound(key));
        };

        let parsed: Result<Value, SettingsError> = if secret || widget == SettingWidget::Secret {
            Ok(Value::String(raw.trim().to_owned()))
        } else if value_type == "integer" {
            raw.trim().parse::<i64>().map(|n| json!(n)).map_err(|_| {
                SettingsError::InvalidValue(format!("'{key}' expects an integer"))
            })
        } else if value_type == "number"
            || value_type == "float"
            || matches!(widget, SettingWidget::Number | SettingWidget::Slider)
        {
            match raw.trim().parse::<f64>() {
                Ok(v) if v.is_finite() => serde_json::Number::from_f64(v)
                    .map(Value::Number)
                    .ok_or_else(|| {
                        SettingsError::InvalidValue(format!("'{key}' expects a finite number"))
                    }),
                _ => Err(SettingsError::InvalidValue(format!(
                    "'{key}' expects a number"
                ))),
            }
        } else {
            Ok(Value::String(raw))
        };

        let next_val = match parsed {
            Ok(v) => v,
            Err(err) => {
                if let Some(ref mut draft) = self.active_edit {
                    draft.error = Some(err.to_string());
                }
                return Err(err);
            }
        };

        match self.set_value(&key, next_val, ts_ms) {
            Ok(_) => {
                self.active_edit = None;
                Ok(Some(key))
            }
            Err(err) => {
                if let Some(ref mut draft) = self.active_edit {
                    draft.error = Some(err.to_string());
                }
                Err(err)
            }
        }
    }

    #[must_use]
    pub fn active_category(&self) -> &str {
        &self.active_category
    }

    pub fn select_category(&mut self, category: impl Into<String>) {
        self.active_edit = None;
        self.search_query.clear();
        self.active_category = category.into().to_ascii_lowercase();
        self.scroll_offset = 0;
        self.focused_card_idx = 0;
    }

    #[must_use]
    pub const fn focus_in_cards(&self) -> bool {
        self.focus_in_cards
    }

    #[must_use]
    pub const fn focused_card_idx(&self) -> usize {
        self.focused_card_idx
    }

    pub fn set_focus_in_cards(&mut self, in_cards: bool) {
        self.focus_in_cards = in_cards;
        let len = self.visible_entries().len();
        if len == 0 {
            self.focused_card_idx = 0;
        } else if self.focused_card_idx >= len {
            self.focused_card_idx = len - 1;
        }
    }

    /// Toggles keyboard focus between Left Categories rail and Right Setting Cards.
    pub fn toggle_focus_pane(&mut self) -> bool {
        let next = !self.focus_in_cards;
        self.set_focus_in_cards(next);
        self.focus_in_cards
    }

    /// Cycles the active category across `["all", cat_0..cat_N]` by `delta`.
    pub fn step_category(&mut self, delta: isize) -> String {
        let mut ids = Vec::with_capacity(1 + self.categories.len());
        ids.push("all".to_owned());
        for cat in &self.categories {
            ids.push(cat.id.clone());
        }
        let cur = ids
            .iter()
            .position(|id| id == &self.active_category)
            .unwrap_or(0) as isize;
        let next = ids[(cur + delta).rem_euclid(ids.len() as isize) as usize].clone();
        self.select_category(next.clone());
        next
    }

    /// Moves keyboard focus across the visible right-hand setting cards and keeps the card scrolled into view.
    pub fn step_focused_card(&mut self, delta: isize) -> Option<String> {
        let keys: Vec<String> = self
            .visible_entries()
            .into_iter()
            .map(|e| e.key.clone())
            .collect();
        let len = keys.len();
        if len == 0 {
            self.focused_card_idx = 0;
            return None;
        }
        let cur = self.focused_card_idx.min(len - 1) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.focused_card_idx = next;
        let visible_cards = self.last_visible_cards.get().max(1);
        if next < self.scroll_offset {
            self.scroll_offset = next;
        } else if next >= self.scroll_offset + visible_cards {
            self.scroll_offset = next.saturating_sub(visible_cards.saturating_sub(1));
        }
        Some(keys[next].clone())
    }

    /// Toggles, cycles, steps, or starts/commits inline editing on the currently focused setting
    /// card (`Enter` / `Right` on a card). Returns `Some(key)` when activated or changed.
    pub fn activate_focused_card(&mut self, ts_ms: u64) -> Option<String> {
        if self.active_edit.is_some() {
            return self.commit_active_edit(ts_ms).ok().flatten();
        }
        let (key, widget, val_type, current_val, options, read_only) = {
            let entries = self.visible_entries();
            let entry = entries.get(self.focused_card_idx)?;
            (
                entry.key.clone(),
                entry.widget,
                entry.value_type.clone(),
                entry.current_value.clone(),
                entry.options.clone(),
                entry.read_only,
            )
        };
        if read_only || widget == SettingWidget::ReadOnly {
            return None;
        }
        if key == "display.biome" {
            return self.cycle_biome(ts_ms).ok().map(|_| key);
        }
        if key == "display.mode" {
            let next = if current_val.as_str() == Some("fun") {
                "boring"
            } else if self.buddy_installed {
                "fun"
            } else {
                return None;
            };
            return self.set_value(&key, json!(next), ts_ms).ok().map(|_| key);
        }
        if widget == SettingWidget::Toggle || val_type == "bool" || current_val.is_boolean() {
            let next = !current_val.as_bool().unwrap_or(false);
            return self.set_value(&key, json!(next), ts_ms).ok().map(|_| key);
        }
        if !options.is_empty() {
            let cur_str = current_val.as_str().unwrap_or("");
            let cur_idx = options.iter().position(|o| o == cur_str).unwrap_or(0);
            let next_opt = options[(cur_idx + 1) % options.len()].clone();
            return self
                .set_value(&key, json!(next_opt), ts_ms)
                .ok()
                .map(|_| key);
        }
        if matches!(widget, SettingWidget::Slider | SettingWidget::Number) {
            return if self.step_numeric_entry(&key, 1, ts_ms) == Some(true) {
                Some(key)
            } else {
                None
            };
        }
        if matches!(
            widget,
            SettingWidget::Text | SettingWidget::Path | SettingWidget::Secret
        ) {
            return self.begin_edit(&key).then_some(key);
        }
        None
    }

    /// Selects a category by `1..=9` shortcut (`Cmd+1`..`Cmd+8`, `Cmd+9` -> `all`).
    pub fn select_category_shortcut(&mut self, index_1_based: usize) {
        if index_1_based == 0 || index_1_based > 9 {
            return;
        }
        self.active_edit = None;
        if index_1_based == 9 {
            self.search_query.clear();
            self.active_category = "all".into();
            self.scroll_offset = 0;
            return;
        }
        if let Some(cat) = self.categories.get(index_1_based - 1) {
            self.search_query.clear();
            self.active_category = cat.id.clone();
            self.scroll_offset = 0;
        }
    }

    #[must_use]
    pub const fn scroll_offset(&self) -> usize {
        self.scroll_offset
    }

    pub fn set_scroll_offset(&mut self, offset: usize) {
        self.scroll_offset = offset;
    }

    pub fn scroll_by(&mut self, delta: isize) {
        let max_off = self.visible_entries().len().saturating_sub(1);
        let next = (self.scroll_offset as isize + delta).clamp(0, max_off as isize);
        self.scroll_offset = next as usize;
    }

    #[must_use]
    pub const fn config_rev(&self) -> u64 {
        self.config_rev
    }

    #[must_use]
    pub fn categories(&self) -> &[SettingCategory] {
        &self.categories
    }

    #[must_use]
    pub fn entries(&self) -> &[SettingEntry] {
        &self.entries
    }

    #[must_use]
    pub fn history(&self) -> &[ConfigHistoryEntry] {
        &self.history
    }

    pub fn toggle_open(&mut self) {
        self.is_open = !self.is_open;
        if !self.is_open {
            self.active_edit = None;
        }
    }

    pub fn close(&mut self) {
        self.is_open = false;
        self.focus_in_cards = false;
        self.active_edit = None;
    }

    /// Cycles `display.biome` across installed Fun biomes, bumping `config_rev`.
    pub fn cycle_biome(&mut self, ts_ms: u64) -> Result<u64, SettingsError> {
        let cur = self
            .entries
            .iter()
            .find(|e| e.key == "display.biome")
            .and_then(|e| e.current_value.as_str())
            .unwrap_or("ancient-temple")
            .to_owned();
        let enum_choices: Vec<String> = self
            .entries
            .iter()
            .find(|e| e.key == "display.biome")
            .filter(|e| !e.options.is_empty())
            .map(|e| e.options.clone())
            .unwrap_or_else(|| ALL_BIOME_IDS.iter().map(|&s| s.to_owned()).collect());
        if enum_choices.is_empty() {
            return self.set_value("display.biome", json!(cur), ts_ms);
        }
        let idx = enum_choices.iter().position(|b| b == &cur).unwrap_or(0);
        let next = enum_choices[(idx + 1) % enum_choices.len()].clone();
        self.set_value("display.biome", json!(next), ts_ms)
    }

    /// Updates the `display.biome` enum choices from currently registered Fun biomes.
    pub fn sync_available_biomes(&mut self, biome_ids: &[String]) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.key == "display.biome") {
            entry.options = biome_ids.to_vec();
        }
    }

    /// Rolls back every change recorded after `target_rev`, restoring previous values in reverse
    /// order and advancing `config_rev` monotonically per `CHARTER.md` §7.
    pub fn rollback_to_rev(&mut self, target_rev: u64) -> usize {
        let mut rolled = 0usize;
        while self.history.last().is_some_and(|h| h.rev > target_rev) {
            if self.undo_last().is_some() {
                rolled = rolled.saturating_add(1);
            } else {
                break;
            }
        }
        rolled
    }

    /// Steps a numeric (`Number` / `Slider`) setting by `dir` (`-1` or `+1`), bounded by
    /// `[min, max]`. Returns `None` if not an editable numeric entry, `Some(true)` if mutated, or
    /// `Some(false)` if already clamped at the boundary.
    fn step_numeric_entry(&mut self, key: &str, dir: i8, ts_ms: u64) -> Option<bool> {
        let (widget, value_type, cur_val, min, max) = {
            let entry = self.entries.iter().find(|e| e.key == key)?;
            if entry.read_only
                || entry.widget == SettingWidget::ReadOnly
                || !matches!(entry.widget, SettingWidget::Slider | SettingWidget::Number)
            {
                return None;
            }
            (
                entry.widget,
                entry.value_type.clone(),
                entry.current_value.clone(),
                entry.min,
                entry.max,
            )
        };
        let sign = if dir < 0 { -1.0 } else { 1.0 };
        if value_type == "integer" {
            let cur = cur_val
                .as_i64()
                .or_else(|| min.map(|lo| lo.ceil() as i64))
                .unwrap_or(0);
            let mut next = cur.saturating_add(if dir < 0 { -1 } else { 1 });
            if let Some(lo) = min {
                next = next.max(lo.ceil() as i64);
            }
            if let Some(hi) = max {
                next = next.min(hi.floor() as i64);
            }
            if cur_val.as_i64() == Some(next) {
                return Some(false);
            }
            return Some(self.set_value(key, json!(next), ts_ms).is_ok());
        }
        let cur = cur_val.as_f64().or(min).unwrap_or(0.0);
        let step = if key == "mux.font_size" {
            1.0
        } else if widget == SettingWidget::Slider {
            match (min, max) {
                (Some(lo), Some(hi)) if hi > lo && (hi - lo).is_finite() => (hi - lo) * 0.1,
                _ => 0.1,
            }
        } else {
            0.1
        };
        let mut next = cur + sign * step;
        if let Some(lo) = min {
            next = next.max(lo);
        }
        if let Some(hi) = max {
            next = next.min(hi);
        }
        if !next.is_finite() {
            return None;
        }
        let rounded = (next * 10_000.0).round() / 10_000.0;
        let clamped = match (min, max) {
            (Some(lo), Some(hi)) => rounded.clamp(lo, hi),
            (Some(lo), None) => rounded.max(lo),
            (None, Some(hi)) => rounded.min(hi),
            (None, None) => rounded,
        };
        if cur_val
            .as_f64()
            .is_some_and(|prev| (prev - clamped).abs() < 1e-9)
        {
            return Some(false);
        }
        let num = serde_json::Number::from_f64(clamped)?;
        Some(self.set_value(key, Value::Number(num), ts_ms).is_ok())
    }

    fn format_history_value(&self, h: &ConfigHistoryEntry) -> String {
        let entry_match = self.entries.iter().find(|e| e.key == h.key);
        let entry_is_secret =
            entry_match.is_some_and(|e| e.secret || e.widget == SettingWidget::Secret);
        let value_type = entry_match.map_or("string", |e| e.value_type.as_str());
        let val_is_secret_ref = h
            .new_value
            .as_str()
            .is_some_and(|s| is_valid_secret_ref(s) || looks_like_secret_ref_uri(s));
        if entry_is_secret || val_is_secret_ref || key_looks_secret(&h.key, value_type) {
            "[REDACTED]".to_owned()
        } else {
            format_short_value(&h.new_value)
        }
    }

    /// Handles clicks on interactive Settings widgets (`settings_val_*`, `settings_toggle_*`,
    /// `settings_select_*`, `settings_dec_*`, `settings_inc_*`, `settings_edit_*`,
    /// `settings_auth_prov_*`, `settings_rev_*`, `settings_cat_*`, `settings_close`).
    pub fn apply_click(&mut self, target_id: &str, ts_ms: u64) -> bool {
        match target_id {
            "settings_close" => {
                self.close();
                return true;
            }
            "settings_undo" => {
                return self.undo_last().is_some();
            }
            "settings_search" => {
                return self.cancel_active_edit();
            }
            "settings_val_display.biome_cycle" => {
                self.active_edit = None;
                return self.cycle_biome(ts_ms).is_ok();
            }
            "settings_val_mux.default_session_preset_cycle" => {
                self.active_edit = None;
                return self.cycle_default_session_preset(ts_ms).is_ok();
            }
            _ => {}
        }
        if let Some(preset_id) = target_id.strip_prefix("settings_preset_default_") {
            self.active_edit = None;
            return self.set_default_session_preset(preset_id, ts_ms).is_ok();
        }
        if let Some(preset_id) = target_id.strip_prefix("settings_preset_delete_") {
            self.active_edit = None;
            return self.delete_custom_session_preset(preset_id, ts_ms);
        }
        if let Some(cat_id) = target_id.strip_prefix("settings_cat_") {
            self.select_category(cat_id);
            return true;
        }
        if let Some(rev_str) = target_id.strip_prefix("settings_rev_") {
            if let Ok(target_rev) = rev_str.parse::<u64>() {
                self.active_edit = None;
                return self.rollback_to_rev(target_rev) > 0;
            }
        }
        if let Some(mode_val) = target_id.strip_prefix("settings_val_display.mode_") {
            if mode_val == "fun" && !self.buddy_installed {
                return false;
            }
            self.active_edit = None;
            return self
                .set_value("display.mode", json!(mode_val), ts_ms)
                .is_ok();
        }
        if let Some(pal_val) = target_id.strip_prefix("settings_val_display.palette_") {
            self.active_edit = None;
            return self
                .set_value("display.palette", json!(pal_val), ts_ms)
                .is_ok();
        }
        if let Some(brain_val) = target_id.strip_prefix("settings_val_buddy.brain_") {
            self.active_edit = None;
            return self
                .set_value("buddy.brain", json!(brain_val), ts_ms)
                .is_ok();
        }
        if let Some(prov_id) = target_id.strip_prefix("settings_auth_prov_") {
            self.active_edit = None;
            let trimmed = prov_id.trim().to_ascii_lowercase();
            if !is_valid_auth_provider_slug(&trimmed) {
                return false;
            }
            let target_key = canonical_auth_provider_key(&trimmed);
            let Some(registered_pid) = self
                .available_auth_providers
                .iter()
                .find(|(pid, _)| canonical_auth_provider_key(pid) == target_key)
                .map(|(pid, _)| pid.clone())
            else {
                return false;
            };
            let mut active = self
                .entries
                .iter()
                .find(|e| e.key == "auth.enabled_providers")
                .and_then(|e| e.current_value.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let before_len = active.len();
            active.retain(|p| canonical_auth_provider_key(p) != target_key);
            if active.len() == before_len {
                active.push(registered_pid);
            }
            return self
                .set_value("auth.enabled_providers", json!(active), ts_ms)
                .is_ok();
        }
        if let Some(key) = target_id.strip_prefix("settings_toggle_") {
            self.active_edit = None;
            if let Some(cur) = self
                .entries
                .iter()
                .find(|e| {
                    e.key == key
                        && !e.read_only
                        && (e.widget == SettingWidget::Toggle || e.current_value.is_boolean())
                })
                .map(|e| e.current_value.as_bool().unwrap_or(false))
            {
                return self.set_value(key, json!(!cur), ts_ms).is_ok();
            }
        }
        if let Some(key) = target_id.strip_prefix("settings_select_") {
            self.active_edit = None;
            let next_opt = self
                .entries
                .iter()
                .find(|e| e.key == key && !e.read_only && !e.options.is_empty())
                .map(|e| {
                    let cur = e.current_value.as_str().unwrap_or("");
                    let idx = e.options.iter().position(|o| o == cur).unwrap_or(0);
                    e.options[(idx + 1) % e.options.len()].clone()
                });
            if let Some(next_val) = next_opt {
                return self.set_value(key, Value::String(next_val), ts_ms).is_ok();
            }
        }
        if let Some(key) = target_id.strip_prefix("settings_dec_") {
            self.active_edit = None;
            return self.step_numeric_entry(key, -1, ts_ms).is_some();
        }
        if let Some(key) = target_id.strip_prefix("settings_inc_") {
            self.active_edit = None;
            return self.step_numeric_entry(key, 1, ts_ms).is_some();
        }
        if let Some(key) = target_id.strip_prefix("settings_edit_") {
            if self.active_edit.as_ref().is_some_and(|d| d.key == key) {
                self.active_edit = None;
                return true;
            }
            return self.begin_edit(key);
        }
        false
    }

    /// Ingests an `owod` `config.schema` response (`{ "fields": [ ... ] }`).
    pub fn ingest_config_schema(&mut self, schema: &Value) -> Result<usize, SettingsError> {
        let fields = schema
            .get("fields")
            .and_then(Value::as_array)
            .ok_or_else(|| SettingsError::InvalidSchema("missing 'fields' array".into()))?;
        let mut count = 0usize;
        for field in fields {
            let obj = field.as_object().ok_or_else(|| {
                SettingsError::InvalidSchema("each config.schema field must be an object".into())
            })?;
            let key = obj
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| SettingsError::InvalidSchema("schema field missing 'key'".into()))?
                .to_owned();
            let category = category_from_key(&key);
            self.ensure_category(
                &category,
                &default_category_label(&category),
                default_category_order(&category),
            );

            let (value_type, options, type_min, type_max) =
                parse_config_value_type(obj.get("value_type"));
            let read_only = obj
                .get("readOnly")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let widget_raw = obj.get("x-owo-widget").and_then(Value::as_str);
            let is_secret = value_type == "secret"
                || widget_raw == Some("secret")
                || obj
                    .get("x-owo-secret-ref")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                || key_looks_secret(&key, &value_type);
            let scope = SettingScope::parse(obj.get("x-owo-scope").and_then(Value::as_str));
            let widget = SettingWidget::parse(
                widget_raw,
                &value_type,
                !options.is_empty(),
                read_only,
                is_secret,
            );
            let default_value =
                sanitize_default_value(obj.get("default_value").cloned(), is_secret);
            let current_value = default_value.clone().unwrap_or(Value::Null);
            let description = obj
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let explicit_title = obj.get("title").and_then(Value::as_str);
            let label = explicit_title
                .map(str::to_owned)
                .unwrap_or_else(|| label_from_key(&key));

            self.upsert_entry(
                SettingEntry {
                    key,
                    category,
                    label,
                    description,
                    scope,
                    widget,
                    value_type,
                    options,
                    min: obj.get("minimum").and_then(Value::as_f64).or(type_min),
                    max: obj.get("maximum").and_then(Value::as_f64).or(type_max),
                    read_only,
                    secret: is_secret,
                    default_value,
                    current_value,
                },
                explicit_title.is_some(),
            );
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    /// Ingests an `owo-component.json` manifest's `settings_meta` (`x-owo-scope`, `x-owo-widget`,
    /// `x-owo-secret-ref`, `readOnly`, `enum`, `minimum`, `maximum`).
    pub fn ingest_component_manifest(&mut self, manifest: &Value) -> Result<usize, SettingsError> {
        let meta = manifest
            .get("settings_meta")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                SettingsError::InvalidSchema(
                    "component manifest missing 'settings_meta' object".into(),
                )
            })?;
        let service_id = manifest
            .get("service_id")
            .and_then(Value::as_str)
            .unwrap_or("plugin");
        let cat_label = meta
            .get("category")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| title_case(service_id));
        let cat_id = cat_label.to_ascii_lowercase();
        let order = meta
            .get("order")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(100);
        let default_scope = meta.get("x-owo-scope").and_then(Value::as_str);
        let default_widget = meta.get("x-owo-widget").and_then(Value::as_str);
        self.ensure_category(&cat_id, &cat_label, order);

        let Some(props) = meta.get("properties").and_then(Value::as_object) else {
            if meta.get("properties").is_some() {
                return Err(SettingsError::InvalidSchema(
                    "settings_meta 'properties' must be an object".into(),
                ));
            }
            return Ok(0);
        };
        let mut count = 0usize;
        for (key, prop_val) in props {
            let prop = prop_val.as_object().ok_or_else(|| {
                SettingsError::InvalidSchema(format!(
                    "settings_meta property '{key}' must be an object"
                ))
            })?;
            let value_type = prop
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("string")
                .to_owned();
            let options: Vec<String> = prop
                .get("enum")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let read_only = prop
                .get("readOnly")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let widget_raw = prop
                .get("x-owo-widget")
                .and_then(Value::as_str)
                .or(default_widget);
            let is_secret = widget_raw == Some("secret")
                || prop
                    .get("x-owo-secret-ref")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                || key_looks_secret(key, &value_type);
            let scope = SettingScope::parse(
                prop.get("x-owo-scope")
                    .and_then(Value::as_str)
                    .or(default_scope),
            );
            let widget = SettingWidget::parse(
                widget_raw,
                &value_type,
                !options.is_empty(),
                read_only,
                is_secret,
            );
            let default_value = sanitize_default_value(prop.get("default").cloned(), is_secret);
            let current_value = default_value.clone().unwrap_or(Value::Null);
            let description = prop
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let explicit_title = prop.get("title").and_then(Value::as_str);
            let label = explicit_title
                .map(str::to_owned)
                .unwrap_or_else(|| label_from_key(key));

            self.upsert_entry(
                SettingEntry {
                    key: key.clone(),
                    category: cat_id.clone(),
                    label,
                    description,
                    scope,
                    widget,
                    value_type,
                    options,
                    min: prop.get("minimum").and_then(Value::as_f64),
                    max: prop.get("maximum").and_then(Value::as_f64),
                    read_only,
                    secret: is_secret,
                    default_value,
                    current_value,
                },
                explicit_title.is_some(),
            );
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    /// Resets any generic writable entry absent from an authoritative full `config.get` snapshot
    /// back to its `default_value` (used after `config.undo` deletes a previously-unset key).
    pub fn reset_omitted_generic_defaults(&mut self, cfg: &Map<String, Value>) {
        for entry in &mut self.entries {
            if entry.read_only || entry.widget == SettingWidget::ReadOnly {
                continue;
            }
            if matches!(
                entry.key.as_str(),
                "display.buddy_installed"
                    | "display.mode"
                    | "display.palette"
                    | "display.biome"
                    | "display.audio"
                    | "display.reduce_motion"
                    | "mux.buddy_gear"
                    | "mux.left_option_as_alt"
                    | "mux.right_option_as_alt"
                    | "mux.font_family"
                    | "mux.font_size"
                    | "mux.default_session_preset"
                    | "mux.caffeine"
                    | "mux.session_presets"
                    | "mux.workspace"
                    | "buddy.roaming"
                    | "buddy.enabled"
                    | "buddy.brain"
            ) {
                continue;
            }
            if !cfg.contains_key(&entry.key) {
                entry.current_value = entry.default_value.clone().unwrap_or(Value::Null);
            }
        }
    }

    /// Hydrates current values from an authoritative `owod` `config.get` map across all
    /// ingested entries without dropping unknown keys or recording spurious undo snapshots.
    pub fn sync_from_config_map(
        &mut self,
        cfg: &Map<String, Value>,
        config_rev: Option<u64>,
    ) -> usize {
        if let Some(rev) = config_rev {
            self.config_rev = self.config_rev.max(rev);
        }
        let mut updated = 0usize;
        // Hydrate custom session presets first so `mux.default_session_preset` options include
        // custom preset IDs before `validate_entry_value` checks it.
        if let Some(presets_val) = cfg.get("mux.session_presets") {
            let parsed = parse_presets_json(presets_val);
            self.sync_session_presets(&parsed);
            updated = updated.saturating_add(1);
        }
        if let Some(auth_provs) = cfg.get("auth.enabled_providers").and_then(Value::as_array) {
            let names: Vec<&str> = auth_provs.iter().filter_map(Value::as_str).collect();
            self.sync_available_auth_providers(names);
        }
        for (key, val) in cfg {
            if key == "mux.session_presets" {
                continue;
            }
            if let Some(entry) = self.entries.iter_mut().find(|e| e.key == *key) {
                if entry.secret || entry.widget == SettingWidget::Secret {
                    let sanitized =
                        sanitize_default_value(Some(val.clone()), true).unwrap_or(Value::Null);
                    entry.current_value = sanitized;
                    updated = updated.saturating_add(1);
                } else if key == "mux.font_family" {
                    if val.is_null() {
                        entry.current_value = Value::String(DEFAULT_TERMINAL_FONT_FAMILY.to_owned());
                        updated = updated.saturating_add(1);
                    } else if let Some(fam) = val.as_str() {
                        entry.current_value = Value::String(normalize_terminal_font_family(fam));
                        updated = updated.saturating_add(1);
                    }
                } else if key == "mux.font_size" {
                    if val.is_null() {
                        entry.current_value = json!(DEFAULT_TERMINAL_FONT_SIZE);
                        updated = updated.saturating_add(1);
                    } else if let Some(sz) = val.as_f64() {
                        entry.current_value = json!(clamp_terminal_font_size(sz));
                        updated = updated.saturating_add(1);
                    }
                } else if key == crate::screensaver::KEY_IDLE_MINUTES {
                    if let Some(parsed) = crate::screensaver::IdleMinutes::from_json_value(val) {
                        entry.current_value = Value::String(parsed.as_str().to_owned());
                        updated = updated.saturating_add(1);
                    }
                } else if key == crate::screensaver::KEY_MAX_AWAKE_MINUTES {
                    if let Some(mins) = crate::screensaver::parse_max_awake_minutes(val) {
                        entry.current_value = json!(mins);
                        updated = updated.saturating_add(1);
                    }
                } else if validate_entry_value(entry, val).is_ok() {
                    let effective_val = if key == "display.mode"
                        && val.as_str() == Some("fun")
                        && !self.buddy_installed
                    {
                        Value::String("boring".to_owned())
                    } else {
                        val.clone()
                    };
                    entry.current_value = effective_val;
                    if key == "display.buddy_installed" {
                        if let Some(installed) = val.as_bool() {
                            self.buddy_installed = installed;
                        }
                    }
                    updated = updated.saturating_add(1);
                }
                continue;
            }
            let trimmed = key.trim();
            if trimmed.is_empty() {
                continue;
            }
            let category = category_from_key(trimmed);
            self.ensure_category(
                &category,
                &default_category_label(&category),
                default_category_order(&category),
            );
            let value_type = infer_value_type_from_json(val);
            let is_secret = key_looks_secret(trimmed, value_type);
            let current_value =
                sanitize_default_value(Some(val.clone()), is_secret).unwrap_or(Value::Null);
            let widget = SettingWidget::parse(None, value_type, false, false, is_secret);
            self.entries.push(SettingEntry {
                key: trimmed.to_owned(),
                category,
                label: label_from_key(trimmed),
                description: "Live owod config key".to_owned(),
                scope: SettingScope::Global,
                widget,
                value_type: value_type.to_owned(),
                options: Vec::new(),
                min: None,
                max: None,
                read_only: false,
                secret: is_secret,
                default_value: None,
                current_value,
            });
            updated = updated.saturating_add(1);
        }
        updated
    }

    /// Returns filtered settings matching search/category while hiding Fun `buddy.*` entries
    /// and `display.biome` whenever `owo-buddy` is absent (`CHARTER.md` §5).
    #[must_use]
    pub fn visible_entries(&self) -> Vec<&SettingEntry> {
        let q = self.search_query.trim().to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|e| {
                if !self.buddy_installed && (e.category == "buddy" || e.key == "display.biome") {
                    return false;
                }
                if !q.is_empty() {
                    e.key.to_ascii_lowercase().contains(&q)
                        || e.label.to_ascii_lowercase().contains(&q)
                        || e.description.to_ascii_lowercase().contains(&q)
                        || e.category.to_ascii_lowercase().contains(&q)
                } else {
                    self.active_category == "all" || e.category == self.active_category
                }
            })
            .collect()
    }

    /// Validates and updates a setting value, bumping `config_rev` and appending an undo entry.
    pub fn set_value(&mut self, key: &str, value: Value, ts_ms: u64) -> Result<u64, SettingsError> {
        let Some(entry) = self.entries.iter_mut().find(|e| e.key == key) else {
            return Err(SettingsError::NotFound(key.to_owned()));
        };
        if entry.read_only || entry.widget == SettingWidget::ReadOnly {
            return Err(SettingsError::ReadOnly(key.to_owned()));
        }
        if entry.secret || entry.widget == SettingWidget::Secret {
            match &value {
                Value::Null => {}
                Value::String(s) if is_valid_secret_ref(s) => {}
                _ => return Err(SettingsError::RawSecretRejected(key.to_owned())),
            }
        }
        let value = if key == crate::screensaver::KEY_IDLE_MINUTES {
            match crate::screensaver::IdleMinutes::from_json_value(&value) {
                Some(parsed) => Value::String(parsed.as_str().to_owned()),
                None => value,
            }
        } else {
            value
        };
        validate_entry_value(entry, &value)?;

        let value = if key == "mux.font_family" {
            match value.as_str() {
                Some(fam) => Value::String(normalize_terminal_font_family(fam)),
                None => Value::String(DEFAULT_TERMINAL_FONT_FAMILY.to_owned()),
            }
        } else if key == "mux.font_size" {
            let clamped = value
                .as_f64()
                .map_or(DEFAULT_TERMINAL_FONT_SIZE, clamp_terminal_font_size);
            json!(clamped)
        } else {
            value
        };

        if key == crate::caffeine::KEY {
            if let Some(request) = &self.caffeine_request {
                if request.send(value.clone()).is_err() {
                    entry.description = "Control unavailable. Reopen Mux and retry.".into();
                    return Err(SettingsError::InvalidSchema("Control unavailable".into()));
                }
            }
        }
        let old_value = std::mem::replace(&mut entry.current_value, value.clone());
        if key == "display.buddy_installed" {
            if let Some(installed) = value.as_bool() {
                self.buddy_installed = installed;
            }
        }
        self.config_rev = self.config_rev.saturating_add(1);
        self.history.push(ConfigHistoryEntry {
            rev: self.config_rev,
            key: key.to_owned(),
            old_value,
            new_value: value,
            ts_ms,
        });
        Ok(self.config_rev)
    }

    /// Undoes the most recent config write and restores the previous value, advancing
    /// `config_rev` monotonically per `CHARTER.md` §7.
    pub fn undo_last(&mut self) -> Option<ConfigHistoryEntry> {
        self.active_edit = None;
        let last = self.history.pop()?;
        if let Some(entry) = self.entries.iter_mut().find(|e| e.key == last.key) {
            if last.key == crate::caffeine::KEY {
                if let Some(request) = &self.caffeine_request {
                    if request.send(last.old_value.clone()).is_err() {
                        entry.description = "Control unavailable. Reopen Mux and retry.".into();
                        self.history.push(last);
                        return None;
                    }
                }
            }
            entry.current_value = last.old_value.clone();
        }
        if last.key == "display.buddy_installed" {
            if let Some(installed) = last.old_value.as_bool() {
                self.buddy_installed = installed;
            }
        } else if last.key == "mux.session_presets" {
            self.custom_session_presets = parse_presets_json(&last.old_value);
            self.rebuild_default_preset_options();
        }
        self.config_rev = self.config_rev.saturating_add(1);
        Some(last)
    }

    pub(crate) fn show_caffeine(&mut self, mode: crate::caffeine::Mode, description: String) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.key == crate::caffeine::KEY)
        {
            entry.current_value = json!(mode);
            entry.description = description;
        }
    }

    pub(crate) fn show_screensaver_power_description(&mut self, description: String) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.key == crate::screensaver::KEY_POWER_MODE)
        {
            entry.description = description;
        }
    }

    /// Reads the current typed Screensaver configuration from Unified Settings entries.
    #[must_use]
    pub fn screensaver_config(&self) -> crate::screensaver::ScreensaverConfig {
        let mut cfg = crate::screensaver::ScreensaverConfig::default();
        for entry in &self.entries {
            match entry.key.as_str() {
                crate::screensaver::KEY_ENABLED => {
                    if let Some(b) = entry.current_value.as_bool() {
                        cfg.enabled = b;
                    }
                }
                crate::screensaver::KEY_IDLE_MINUTES => {
                    if let Some(m) =
                        crate::screensaver::IdleMinutes::from_json_value(&entry.current_value)
                    {
                        cfg.idle_minutes = m;
                    }
                }
                crate::screensaver::KEY_POWER_MODE => {
                    if let Ok(mode) =
                        serde_json::from_value::<crate::caffeine::Mode>(entry.current_value.clone())
                    {
                        cfg.power_mode = mode;
                    }
                }
                crate::screensaver::KEY_MAX_AWAKE_MINUTES => {
                    if let Some(mins) =
                        crate::screensaver::parse_max_awake_minutes(&entry.current_value)
                    {
                        cfg.max_awake_minutes = mins;
                    }
                }
                _ => {}
            }
        }
        cfg
    }

    fn ensure_category(&mut self, id: &str, label: &str, order: u32) {
        if !self.categories.iter().any(|c| c.id == id) {
            self.categories.push(SettingCategory {
                id: id.to_owned(),
                label: label.to_owned(),
                order,
            });
            self.categories
                .sort_by(|a, b| a.order.cmp(&b.order).then(a.id.cmp(&b.id)));
        }
    }

    fn upsert_entry(&mut self, mut entry: SettingEntry, has_explicit_title: bool) {
        if let Some(existing) = self.entries.iter_mut().find(|e| e.key == entry.key) {
            if !has_explicit_title && !existing.label.is_empty() {
                entry.label = existing.label.clone();
            }
            if entry.description.is_empty() && !existing.description.is_empty() {
                entry.description = existing.description.clone();
            }
            // Preserve built-in richer enum options when owod config.schema advertises a generic string slug.
            if entry.options.is_empty()
                && !existing.options.is_empty()
                && entry.value_type == "string"
            {
                entry.options = existing.options.clone();
                entry.value_type = existing.value_type.clone();
                entry.widget = existing.widget;
                if existing.default_value.is_some() {
                    entry.default_value = existing.default_value.clone();
                }
            }
            let prev_valid = (!entry.secret
                || matches!(&existing.current_value, Value::Null)
                || existing
                    .current_value
                    .as_str()
                    .is_some_and(is_valid_secret_ref))
                && validate_entry_value(&entry, &existing.current_value).is_ok();
            if prev_valid && !existing.current_value.is_null() {
                entry.current_value = existing.current_value.clone();
            }
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
    }

    fn count_matching_in_category(&self, cat_id: Option<&str>) -> usize {
        let q = self.search_query.trim().to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|e| {
                if !self.buddy_installed && (e.category == "buddy" || e.key == "display.biome") {
                    return false;
                }
                if let Some(cid) = cat_id {
                    if e.category != cid {
                        return false;
                    }
                }
                if q.is_empty() {
                    true
                } else {
                    e.key.to_ascii_lowercase().contains(&q)
                        || e.label.to_ascii_lowercase().contains(&q)
                        || e.description.to_ascii_lowercase().contains(&q)
                        || e.category.to_ascii_lowercase().contains(&q)
                }
            })
            .count()
    }

    /// Appends the biome-overgrown `780px` Unified OwO Settings modal (`Cmd+/`, `22-modal-settings.png`)
    /// at `Z_MODAL_SCRIM` / `Z_MODAL` with Fun-mode `biome_art::append_modal_ornaments` at
    /// `Z_MODAL_ORNAMENT`.
    pub fn append_settings_modal_scene(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        if !self.is_open
            || !viewport_w.is_finite()
            || !viewport_h.is_finite()
            || viewport_w < 120.0
            || viewport_h < 120.0
        {
            return;
        }
        let t = &theme.tokens;
        let is_fun = theme.mode == DisplayMode::Fun;

        let modal_w = (viewport_w * 0.94).min(780.0).min(viewport_w);
        let my = (viewport_h * 0.08).floor().clamp(12.0, 72.0);
        let modal_h = (viewport_h * 0.84)
            .max(640.0)
            .min((viewport_h - my - 16.0).max(120.0));
        if modal_w < 120.0 || modal_h < 120.0 {
            return;
        }
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let modal_rect = Rect::new(mx, my, modal_w, modal_h);

        scene.push_quad(
            SceneQuad::new(
                "settings_scrim",
                "scrim",
                0.0,
                0.0,
                viewport_w,
                viewport_h,
                modal_scrim_color(theme),
            )
            .with_z_layer(Z_MODAL_SCRIM),
        );

        let modal_border = if is_fun { t.accent } else { t.border };
        let modal_quad = SceneQuad::v16_modal_frame(
            "settings_view",
            modal_rect,
            t.panel,
            modal_border,
            &theme.palette_id,
            is_fun,
        );
        hit_rects.push(modal_quad.to_layout_rect());
        scene.push_quad(modal_quad);

        // 1. Header bar: PxIcon::Gear + UNIFIED OWO SETTINGS + ⌘/ · ⌘1-9 pill + PxIcon::Close
        let hdr_h = 38.0;
        scene.push_quad(
            SceneQuad::new(
                "settings_header",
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
                "settings_header_rule",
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
            theme.mode,
            "settings_title_icon",
            PxIcon::Gear,
            Rect::new(mx + 14.0, my + 14.0, 12.0, 12.0),
            Some(t.accent),
            Z_MODAL,
        );
        scene.push_text(SceneText {
            id: "settings_title".into(),
            x: mx + 32.0,
            y: my + 10.0,
            width: (modal_w - 76.0).clamp(40.0, 184.0),
            height: 20.0,
            text: "UNIFIED OWO SETTINGS".into(),
            font_size: 11.0,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        if modal_w >= 400.0 {
            let pill_x = mx + 206.0;
            scene.push_quad(
                SceneQuad::new(
                    "settings_shortcut_pill",
                    "decoration",
                    pill_x,
                    my + 11.0,
                    82.0,
                    18.0,
                    pill_bg(theme),
                )
                .with_border(t.border, 1.0)
                .with_z_layer(Z_MODAL),
            );
            scene.push_text(SceneText {
                id: "settings_shortcut_txt".into(),
                x: pill_x + 2.0,
                y: my + 11.0,
                width: 78.0,
                height: 18.0,
                text: "⌘/ · ⌘1-9".into(),
                font_size: 9.0,
                bold: false,
                color: t.muted,
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
        }

        let close_x = mx + modal_w - 36.0;
        let close_y = my + 8.0;
        let close_quad = SceneQuad::new(
            "settings_close",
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
            theme.mode,
            "settings_close_icon",
            PxIcon::Close,
            Rect::new(close_x + 8.0, close_y + 8.0, 10.0, 10.0),
            Some(t.text),
            Z_MODAL,
        );

        // 2. Storage bar (row 1): Storage: ~/.owo/db/owo.db (SQLite WAL) | config_rev: #N · history: M snapshots
        let db_y = my + hdr_h + 3.0;
        let db_h = 26.0;
        scene.push_quad(
            SceneQuad::new(
                "settings_dbbar",
                "decoration",
                mx + 2.0,
                db_y,
                (modal_w - 4.0).max(12.0),
                db_h,
                t.panel_2,
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "settings_dbbar_rule",
                "decoration",
                mx + 2.0,
                db_y + db_h - 1.0,
                (modal_w - 4.0).max(12.0),
                1.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_text(SceneText {
            id: "settings_storage_txt".into(),
            x: mx + 14.0,
            y: db_y + 4.0,
            width: (modal_w * 0.52).max(20.0),
            height: 17.0,
            text: "Storage: ~/.owo/db/owo.db (SQLite WAL)".into(),
            font_size: 9.5,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        let db_right = mx + modal_w - 14.0;
        let rev_head = "config_rev: ";
        let rev_num = format!("#{}", self.config_rev);
        let rev_tail = format!(" · history: {} snapshots", self.history.len());
        let tail_w = (rev_tail.chars().count() as f64) * 5.8 + 2.0;
        let num_w = (rev_num.chars().count() as f64) * 6.0 + 2.0;
        let head_w = (rev_head.chars().count() as f64) * 5.8 + 2.0;
        let tail_x = (db_right - tail_w).max(mx + modal_w * 0.48);
        let num_x = (tail_x - num_w).max(mx + modal_w * 0.44);
        let head_x = (num_x - head_w).max(mx + modal_w * 0.40);
        scene.push_text(SceneText {
            id: "settings_dbbar_head".into(),
            x: head_x,
            y: db_y + 4.0,
            width: head_w,
            height: 17.0,
            text: rev_head.into(),
            font_size: 9.5,
            bold: false,
            color: t.muted,
            align: TextAlign::Right,
            z_layer: Z_MODAL,
        });
        scene.push_text(SceneText {
            id: "settings_dbbar_txt".into(),
            x: num_x,
            y: db_y + 4.0,
            width: num_w,
            height: 17.0,
            text: rev_num,
            font_size: 9.5,
            bold: true,
            color: t.accent,
            align: TextAlign::Right,
            z_layer: Z_MODAL,
        });
        scene.push_text(SceneText {
            id: "settings_dbbar_tail".into(),
            x: tail_x,
            y: db_y + 4.0,
            width: tail_w,
            height: 17.0,
            text: rev_tail,
            font_size: 9.5,
            bold: false,
            color: t.muted,
            align: TextAlign::Right,
            z_layer: Z_MODAL,
        });

        // 3. History & Snapshot Rollback bar (row 2): Last change + rev #N-3..N-1 + amber Undo
        let hist_y = db_y + db_h;
        let hist_h = 30.0;
        scene.push_quad(
            SceneQuad::new(
                "settings_histbar",
                "decoration",
                mx + 2.0,
                hist_y,
                (modal_w - 4.0).max(12.0),
                hist_h,
                hist_bar_bg(theme),
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "settings_histbar_rule",
                "decoration",
                mx + 2.0,
                hist_y + hist_h - 1.0,
                (modal_w - 4.0).max(12.0),
                1.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );

        let has_hist = !self.history.is_empty();
        let undo_w = 50.0;
        let undo_x = (mx + modal_w - 14.0 - undo_w).max(mx + 14.0);
        let undo_quad = SceneQuad::new(
            "settings_undo",
            "settings_action",
            undo_x,
            hist_y + 4.0,
            undo_w,
            21.0,
            if has_hist { t.accent } else { t.panel_2 },
        )
        .with_border(if has_hist { t.accent } else { t.border }, 1.0)
        .with_z_layer(Z_MODAL);
        hit_rects.push(undo_quad.to_layout_rect());
        scene.push_quad(undo_quad);
        scene.push_text(SceneText {
            id: "settings_undo_txt".into(),
            x: undo_x + 2.0,
            y: hist_y + 5.0,
            width: undo_w - 4.0,
            height: 19.0,
            text: "Undo".into(),
            font_size: 9.5,
            bold: true,
            color: if has_hist {
                contrast_on_accent(theme)
            } else {
                t.muted
            },
            align: TextAlign::Center,
            z_layer: Z_MODAL,
        });

        // Up to 3 clickable recent snapshot rollback buttons (`rev #(h.rev - 1)`)
        let recent_start = self.history.len().saturating_sub(3);
        let recent_revs = &self.history[recent_start..];
        let rev_btn_w = 56.0;
        let mut cur_right = undo_x - 6.0;
        for h in recent_revs.iter().rev() {
            let target_rev = h.rev.saturating_sub(1);
            let rx = cur_right - rev_btn_w;
            if rx < mx + 140.0 {
                break;
            }
            let rid = format!("settings_rev_{target_rev}");
            let rquad = SceneQuad::new(
                &rid,
                "settings_action",
                rx,
                hist_y + 4.0,
                rev_btn_w,
                21.0,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL);
            hit_rects.push(rquad.to_layout_rect());
            scene.push_quad(rquad);
            scene.push_text(SceneText {
                id: format!("{rid}_txt"),
                x: rx + 2.0,
                y: hist_y + 5.0,
                width: rev_btn_w - 4.0,
                height: 19.0,
                text: format!("rev #{target_rev}"),
                font_size: 9.0,
                bold: false,
                color: t.muted,
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
            cur_right = rx - 5.0;
        }

        let last_change_txt = match self.history.last() {
            Some(h) => format!(
                "Last change (rev #{}): {} -> {}",
                h.rev,
                h.key,
                self.format_history_value(h)
            ),
            None => "Last change: clean defaults (0 snapshots)".to_owned(),
        };
        let max_hist_chars = ((cur_right - (mx + 14.0)) / 5.9).floor().max(12.0) as usize;
        scene.push_text(SceneText {
            id: "settings_last_change_txt".into(),
            x: mx + 14.0,
            y: hist_y + 6.0,
            width: (cur_right - (mx + 14.0)).max(20.0),
            height: 17.0,
            text: truncate_setting_text(&last_change_txt, max_hist_chars),
            font_size: 9.5,
            bold: false,
            color: t.text,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        // 4. Full-width Search bar with 13x13 PxIcon::Search
        let search_y = hist_y + hist_h;
        let search_h = 34.0;
        let search_quad = SceneQuad::new(
            "settings_search",
            "settings_search",
            mx + 2.0,
            search_y,
            (modal_w - 4.0).max(12.0),
            search_h,
            t.term_bg,
        )
        .with_z_layer(Z_MODAL);
        hit_rects.push(search_quad.to_layout_rect());
        scene.push_quad(search_quad);
        scene.push_quad(
            SceneQuad::new(
                "settings_search_rule",
                "decoration",
                mx + 2.0,
                search_y + search_h - 2.0,
                (modal_w - 4.0).max(12.0),
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        push_px_icon_themed(
            scene,
            theme.mode,
            "settings_search_icon",
            PxIcon::Search,
            Rect::new(mx + 14.0, search_y + 10.5, 13.0, 13.0),
            Some(t.muted),
            Z_MODAL,
        );
        let search_text = if self.search_query.is_empty() {
            "Search all OwO settings (mode, auth, encrypt, buddy.brain, motion...)".to_owned()
        } else {
            self.search_query.clone()
        };
        scene.push_text(SceneText {
            id: "settings_search_txt".into(),
            x: mx + 34.0,
            y: search_y + 7.0,
            width: (modal_w - 48.0).max(20.0),
            height: 20.0,
            text: search_text,
            font_size: 11.5,
            bold: false,
            color: if self.search_query.is_empty() {
                t.muted
            } else {
                t.text
            },
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        // 5. Left 196px 8-category nav rail + Right scrollable setting cards
        let body_y = search_y + search_h;
        let body_h = (my + modal_h - 2.0 - body_y).max(40.0);
        let rail_w = 196.0_f64.min(modal_w * 0.30);
        let rail_x = mx + 2.0;

        scene.push_quad(
            SceneQuad::new(
                "settings_category_rail",
                "decoration",
                rail_x,
                body_y,
                rail_w,
                body_h,
                rail_bg(theme),
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "settings_category_rail_rule",
                "decoration",
                rail_x + rail_w - 2.0,
                body_y,
                2.0,
                body_h,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );

        let all_count = self.count_matching_in_category(None);
        let all_active = self.search_query.is_empty() && self.active_category == "all";
        let cat_h = 28.0;
        let all_quad = SceneQuad::new(
            "settings_cat_all",
            "settings_category",
            rail_x + 8.0,
            body_y + 8.0,
            (rail_w - 18.0).max(24.0),
            cat_h,
            if all_active {
                t.panel_2
            } else {
                ColorRgba::rgba(0, 0, 0, 0)
            },
        )
        .with_border(
            if all_active {
                t.accent
            } else {
                ColorRgba::rgba(0, 0, 0, 0)
            },
            if all_active { 1.0 } else { 0.0 },
        )
        .with_z_layer(Z_MODAL);
        hit_rects.push(all_quad.to_layout_rect());
        scene.push_quad(all_quad);
        scene.push_text(SceneText {
            id: "settings_cat_all_lbl".into(),
            x: rail_x + 14.0,
            y: body_y + 13.0,
            width: (rail_w - 56.0).max(16.0),
            height: 18.0,
            text: "All Settings".into(),
            font_size: 10.5,
            bold: all_active,
            color: if all_active { t.text } else { t.muted },
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        let badge_w = 24.0;
        let badge_x = rail_x + rail_w - 16.0 - badge_w;
        scene.push_quad(
            SceneQuad::new(
                "settings_cat_all_count_bg",
                "decoration",
                badge_x,
                body_y + 13.0,
                badge_w,
                17.0,
                pill_bg(theme),
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_MODAL),
        );
        scene.push_text(SceneText {
            id: "settings_cat_all_count".into(),
            x: badge_x,
            y: body_y + 13.0,
            width: badge_w,
            height: 17.0,
            text: all_count.to_string(),
            font_size: 9.0,
            bold: true,
            color: t.muted,
            align: TextAlign::Center,
            z_layer: Z_MODAL,
        });

        let cat_step = cat_h + 4.0;
        let max_visible_cats = ((body_h - 16.0 - cat_step) / cat_step).floor().max(1.0) as usize;
        let active_cat_idx = if self.search_query.is_empty() {
            self.categories
                .iter()
                .position(|c| c.id == self.active_category)
        } else {
            None
        };
        let cat_start = active_cat_idx
            .filter(|&i| i >= max_visible_cats)
            .map_or(0, |i| i + 1 - max_visible_cats)
            .min(self.categories.len().saturating_sub(max_visible_cats));

        for (vis_idx, (idx, cat)) in self
            .categories
            .iter()
            .enumerate()
            .skip(cat_start)
            .enumerate()
        {
            let cy = body_y + 12.0 + ((vis_idx + 1) as f64) * cat_step;
            if cy + cat_h > body_y + body_h - 4.0 {
                break;
            }
            let is_active = self.search_query.is_empty() && self.active_category == cat.id;
            let cat_quad = SceneQuad::new(
                format!("settings_cat_{}", cat.id),
                "settings_category",
                rail_x + 8.0,
                cy,
                (rail_w - 18.0).max(24.0),
                cat_h,
                if is_active {
                    t.panel_2
                } else {
                    ColorRgba::rgba(0, 0, 0, 0)
                },
            )
            .with_border(
                if is_active {
                    t.accent
                } else {
                    ColorRgba::rgba(0, 0, 0, 0)
                },
                if is_active { 1.0 } else { 0.0 },
            )
            .with_z_layer(Z_MODAL);
            hit_rects.push(cat_quad.to_layout_rect());
            scene.push_quad(cat_quad);
            scene.push_text(SceneText {
                id: format!("settings_cat_{}_lbl", cat.id),
                x: rail_x + 14.0,
                y: cy + 5.0,
                width: (rail_w - 50.0).max(16.0),
                height: 18.0,
                text: cat.label.clone(),
                font_size: 10.0,
                bold: is_active,
                color: if is_active { t.text } else { t.muted },
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            if self.search_query.is_empty() && idx < 8 {
                push_px_icon_themed(
                    scene,
                    theme.mode,
                    &format!("settings_cat_{}_cmd", cat.id),
                    PxIcon::Cmd,
                    Rect::new(rail_x + rail_w - 34.0, cy + 10.0, 8.0, 8.0),
                    Some(t.muted),
                    Z_MODAL,
                );
                scene.push_text(SceneText {
                    id: format!("settings_cat_{}_kb", cat.id),
                    x: rail_x + rail_w - 25.0,
                    y: cy + 5.0,
                    width: 14.0,
                    height: 18.0,
                    text: format!("{}", idx + 1),
                    font_size: 9.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
            } else {
                let match_cnt = self.count_matching_in_category(Some(&cat.id));
                scene.push_text(SceneText {
                    id: format!("settings_cat_{}_kb", cat.id),
                    x: rail_x + rail_w - 38.0,
                    y: cy + 5.0,
                    width: 24.0,
                    height: 18.0,
                    text: match_cnt.to_string(),
                    font_size: 9.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Right,
                    z_layer: Z_MODAL,
                });
            }
        }

        // Right scrollable setting cards
        let main_x = rail_x + rail_w + 10.0;
        let full_main_w = (mx + modal_w - 14.0 - main_x).max(60.0);
        let cards_top = body_y + 10.0;
        let max_body_y = body_y + body_h - 6.0;
        let visible_h = (max_body_y - cards_top).max(0.0);
        let entries = self.visible_entries();
        let start_idx = self.scroll_offset.min(entries.len());
        let max_preset_rows = ((visible_h - 70.0).max(26.0) / 26.0).floor().max(1.0) as usize;
        let entry_height = |e: &SettingEntry| {
            if e.key == "auth.enabled_providers" {
                self.auth_providers_card_height(visible_h)
            } else if e.key == "auth.mac_permissions" {
                self.mac_permissions_card_height(visible_h)
            } else if e.key == "mux.session_presets" {
                let rows = self.custom_session_presets.len().min(max_preset_rows);
                if rows == 0 {
                    84.0
                } else {
                    62.0 + (rows as f64) * 26.0 + 8.0
                }
            } else {
                78.0
            }
        };
        let total_content_h = if entries.is_empty() {
            0.0
        } else {
            entries.iter().map(|e| entry_height(e) + 8.0).sum::<f64>() - 8.0
        };
        let scroll_offset_px: f64 = entries
            .iter()
            .take(start_idx)
            .map(|e| entry_height(e) + 8.0)
            .sum();
        let needs_scrollbar = total_content_h > visible_h && visible_h > 8.0;
        let main_w = if needs_scrollbar {
            (full_main_w - 10.0).max(50.0)
        } else {
            full_main_w
        };
        let mut ry = cards_top;

        let mut sink = SettingsSink {
            theme,
            scene,
            hit_rects,
        };
        let mut rendered_cards = 0usize;
        for (offset, entry) in entries.into_iter().skip(start_idx).enumerate() {
            let abs_idx = start_idx + offset;
            let is_focused = self.focus_in_cards && abs_idx == self.focused_card_idx;
            let card_h = entry_height(entry);
            if ry + card_h > max_body_y {
                break;
            }
            self.append_setting_card(
                entry,
                Rect::new(main_x, ry, main_w, card_h),
                is_focused,
                &mut sink,
            );
            ry += card_h + 8.0;
            rendered_cards += 1;
        }
        let estimated_cards = ((visible_h + 8.0) / 86.0).floor().max(1.0) as usize;
        self.last_visible_cards
            .set(rendered_cards.max(estimated_cards).max(1));
        if needs_scrollbar {
            let track_rect = Rect::new(
                mx + modal_w - 14.0 - PIXEL_SCROLLBAR_WIDTH,
                cards_top,
                PIXEL_SCROLLBAR_WIDTH,
                visible_h,
            );
            let _ = push_pixel_scrollbar(
                scene,
                "settings_scrollbar",
                PixelScrollbarParams {
                    track_rect,
                    total: total_content_h,
                    visible: visible_h,
                    offset: scroll_offset_px,
                    border: t.border,
                    thumb: t.border_hi,
                    is_fun,
                    z_layer: Z_MODAL,
                },
            );
        }

        if is_fun {
            biome_art::append_modal_ornaments(
                scene,
                &theme.palette_id,
                modal_rect,
                scene.frame_time_ms,
                self.reduce_motion(),
            );
        }
    }

    fn mac_permissions_guide_height(&self) -> f64 {
        let Some(ref guide) = self.active_permission_guide else {
            return 0.0;
        };
        let steps = guide.steps.len().min(3) as f64;
        62.0 + steps * 13.0 + if guide.status_note.is_some() { 13.0 } else { 0.0 }
    }

    fn mac_permissions_visible_row_cap(&self, avail_h: f64) -> usize {
        let mut overhead = 64.0;
        if self.mac_permissions.iter().any(|r| r.has_unstable_dr()) {
            overhead += 34.0;
        }
        if self.mac_permissions.iter().any(|r| r.is_latched_folder()) {
            overhead += 30.0;
        }
        let guide_h = self.mac_permissions_guide_height();
        if guide_h > 0.0 {
            overhead += guide_h + 6.0;
        }
        let budget = (avail_h - overhead).max(0.0);
        let fit = (budget / 36.0).floor() as usize;
        let hard_cap = if guide_h > 0.0 { 3 } else { 6 };
        fit.min(hard_cap)
    }

    fn mac_permissions_card_height(&self, visible_h: f64) -> f64 {
        let cap_h = visible_h.max(120.0);
        let mut h = 64.0;
        if self.mac_permissions.iter().any(|r| r.has_unstable_dr()) {
            h += 34.0;
        }
        if self.mac_permissions.iter().any(|r| r.is_latched_folder()) {
            h += 30.0;
        }
        let max_rows = self.mac_permissions_visible_row_cap(cap_h);
        let shown_rows = self.mac_permissions.len().min(max_rows);
        if self.mac_permissions.is_empty() {
            h += 24.0;
        } else {
            h += (shown_rows as f64) * 36.0;
            if self.mac_permissions.len() > shown_rows {
                h += 16.0;
            }
        }
        let guide_h = self.mac_permissions_guide_height();
        if guide_h > 0.0 {
            h += guide_h + 6.0;
        }
        h.min(cap_h)
    }

    fn append_mac_permissions_card(&self, rect: Rect, sink: &mut SettingsSink<'_>) {
        let t = &sink.theme.tokens;
        let inner_x = rect.x + 11.0;
        let inner_w = (rect.width - 22.0).max(80.0);
        let max_y = rect.bottom() - 6.0;

        // Top-right action buttons ("Audit DR", "Refresh") aligned with the card header.
        let refresh_w = 56.0;
        let audit_w = 66.0;
        push_seg_button(
            sink,
            "settings_perm_audit",
            Rect::new(
                rect.right() - 11.0 - refresh_w - 4.0 - audit_w,
                rect.y + 8.0,
                audit_w,
                20.0,
            ),
            "Audit DR",
            self.mac_permissions.iter().any(|r| r.has_unstable_dr()),
        );
        push_seg_button(
            sink,
            "settings_perm_refresh",
            Rect::new(rect.right() - 11.0 - refresh_w, rect.y + 8.0, refresh_w, 20.0),
            "Refresh",
            false,
        );

        let mut cy = rect.y + 58.0;

        // Stale-DR and bare-daemon DR warning banner.
        let mut daemon_names = std::collections::BTreeSet::new();
        let mut app_names = std::collections::BTreeSet::new();
        for row in &self.mac_permissions {
            if row.has_unstable_dr() {
                if row.is_bare_daemon {
                    daemon_names.insert(row.app_name.clone());
                } else {
                    app_names.insert(row.app_name.clone());
                }
            }
        }
        if (!daemon_names.is_empty() || !app_names.is_empty()) && cy + 30.0 <= max_y {
            let banner_h = 30.0;
            sink.scene.push_quad(
                SceneQuad::new(
                    "settings_perm_dr_banner",
                    "decoration",
                    inner_x,
                    cy,
                    inner_w,
                    banner_h,
                    t.panel_2,
                )
                .with_border(t.err, 1.0)
                .with_z_layer(Z_MODAL),
            );
            let mut headline = String::new();
            if !daemon_names.is_empty() {
                let list: Vec<String> = daemon_names.into_iter().collect();
                headline.push_str(&format!("BARE-DAEMON DR: {}", list.join(", ")));
            }
            if !app_names.is_empty() {
                let list: Vec<String> = app_names.into_iter().collect();
                if !headline.is_empty() {
                    headline.push_str(" · ");
                }
                headline.push_str(&format!("STALE DR: {}", list.join(", ")));
            }
            let btn_w = 82.0;
            sink.scene.push_text(SceneText {
                id: "settings_perm_dr_banner_txt".into(),
                x: inner_x + 8.0,
                y: cy + 7.0,
                width: (inner_w - btn_w - 20.0).max(40.0),
                height: 15.0,
                text: truncate_setting_text(&headline, 62),
                font_size: 8.5,
                bold: true,
                color: t.err,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            push_seg_button(
                sink,
                "settings_perm_audit_banner",
                Rect::new(inner_x + inner_w - btn_w - 6.0, cy + 5.0, btn_w, 20.0),
                "Re-Audit DR",
                true,
            );
            cy += banner_h + 4.0;
        }

        // Single non-intrusive Unlock `<Folder>` Access banner when workspace scans are paused.
        if let Some(latched) = self.mac_permissions.iter().find(|r| r.is_latched_folder()) {
            if cy + 26.0 <= max_y {
                let folder = latched.folder_display_name().unwrap_or("Folder");
                let banner_h = 26.0;
                sink.scene.push_quad(
                    SceneQuad::new(
                        "settings_perm_latch_banner",
                        "decoration",
                        inner_x,
                        cy,
                        inner_w,
                        banner_h,
                        t.panel_2,
                    )
                    .with_border(t.warn, 1.0)
                    .with_z_layer(Z_MODAL),
                );
                let btn_w = 144.0;
                sink.scene.push_text(SceneText {
                    id: "settings_perm_latch_banner_txt".into(),
                    x: inner_x + 8.0,
                    y: cy + 6.0,
                    width: (inner_w - btn_w - 20.0).max(40.0),
                    height: 14.0,
                    text: truncate_setting_text(
                        &format!(
                            "Background {folder} scan paused ({}) — unlock after DR check.",
                            latched.app_name
                        ),
                        54,
                    ),
                    font_size: 8.5,
                    bold: true,
                    color: t.warn,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                push_seg_button(
                    sink,
                    &format!(
                        "settings_perm_unlock_banner_{}:{}",
                        latched.bundle_id, latched.id
                    ),
                    Rect::new(inner_x + inner_w - btn_w - 6.0, cy + 3.0, btn_w, 20.0),
                    &format!("Unlock {folder} Access"),
                    true,
                );
                cy += banner_h + 4.0;
            }
        }

        // Unified per-app Mac Permissions checklist rows (do not return early on empty so an
        // active walkthrough panel still renders cleanly).
        if self.mac_permissions.is_empty() {
            if cy + 18.0 <= max_y {
                sink.scene.push_text(SceneText {
                    id: "settings_perm_empty".into(),
                    x: inner_x + 4.0,
                    y: cy + 2.0,
                    width: (inner_w - 8.0).max(40.0),
                    height: 16.0,
                    text: "No macOS permissions reported yet — click Refresh or Audit DR.".into(),
                    font_size: 8.5,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
            }
            cy += 22.0;
        } else {
            let max_rows = self.mac_permissions_visible_row_cap(rect.height);
            let guide_reserve = self.mac_permissions_guide_height();
            let rows_max_y = if guide_reserve > 0.0 {
                (max_y - guide_reserve - 4.0).max(cy)
            } else {
                max_y
            };
            let row_h = 32.0;
            let btn_w = 96.0;
            let status_w = 78.0;
            let mut rendered_rows = 0usize;
            for perm in self.mac_permissions.iter().take(max_rows) {
                if cy + row_h > rows_max_y {
                    break;
                }
                let (pip_col, status_lbl) = if perm.has_unstable_dr() {
                    (t.err, "DR UNSTABLE")
                } else if perm.is_latched_folder() {
                    (t.warn, "PAUSED")
                } else if perm.status == "granted" && !perm.requires_restart {
                    (t.ok, "GRANTED")
                } else if perm.status == "granted" && perm.requires_restart {
                    (t.warn, "RESTART")
                } else if matches!(perm.status.as_str(), "denied" | "restricted") {
                    (t.err, "DENIED")
                } else {
                    (t.warn, "PENDING")
                };
                let bundle_key = format!("{}:{}", perm.bundle_id, perm.id);
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("settings_perm_row_{bundle_key}"),
                        "decoration",
                        inner_x,
                        cy,
                        inner_w,
                        row_h,
                        pill_bg(sink.theme),
                    )
                    .with_border(if perm.needs_action() { pip_col } else { t.border }, 1.0)
                    .with_z_layer(Z_MODAL),
                );
                sink.scene.push_quad(
                    SceneQuad::new(
                        format!("settings_perm_pip_{bundle_key}"),
                        "decoration",
                        inner_x + 7.0,
                        cy + 8.0,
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
                let show_btn = perm.needs_action() || perm.status != "granted" || show_restart_btn;
                let right_reserve = status_w + if show_btn { btn_w + 10.0 } else { 0.0 };
                let text_w = (inner_w - 28.0 - right_reserve).max(60.0);
                let max_chars = (text_w / 5.5).floor().max(16.0) as usize;
                sink.scene.push_text(SceneText {
                    id: format!("settings_perm_lbl_{bundle_key}"),
                    x: inner_x + 18.0,
                    y: cy + 2.0,
                    width: text_w,
                    height: 14.0,
                    text: truncate_setting_text(
                        &format!("{} · {}", perm.app_name, perm.label),
                        max_chars,
                    ),
                    font_size: 9.0,
                    bold: true,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                sink.scene.push_text(SceneText {
                    id: format!("settings_perm_why_{bundle_key}"),
                    x: inner_x + 18.0,
                    y: cy + 16.0,
                    width: text_w,
                    height: 13.0,
                    text: truncate_setting_text(perm.row_subtitle(), max_chars + 6),
                    font_size: 8.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                let status_x = inner_x + inner_w - 8.0 - right_reserve;
                sink.scene.push_text(SceneText {
                    id: format!("settings_perm_status_{bundle_key}"),
                    x: status_x,
                    y: cy + 8.0,
                    width: status_w,
                    height: 15.0,
                    text: status_lbl.to_owned(),
                    font_size: 8.0,
                    bold: true,
                    color: pip_col,
                    align: TextAlign::Right,
                    z_layer: Z_MODAL,
                });
                if show_btn {
                    let (btn_id, btn_lbl) = if perm.is_latched_folder() {
                        let folder = perm.folder_display_name().unwrap_or("Folder");
                        (
                            format!("settings_perm_unlock_{bundle_key}"),
                            format!("Unlock {folder}"),
                        )
                    } else if perm.has_unstable_dr() {
                        (
                            format!("settings_perm_guide_{bundle_key}"),
                            "Fix DR Guide".to_owned(),
                        )
                    } else if show_restart_btn {
                        (
                            format!("settings_perm_restart_{}", perm.service_id),
                            "Restart".to_owned(),
                        )
                    } else {
                        (
                            format!("settings_perm_guide_{bundle_key}"),
                            "Open Settings".to_owned(),
                        )
                    };
                    push_seg_button(
                        sink,
                        &btn_id,
                        Rect::new(inner_x + inner_w - btn_w - 6.0, cy + 6.0, btn_w, 20.0),
                        &btn_lbl,
                        true,
                    );
                }
                cy += row_h + 4.0;
                rendered_rows += 1;
            }
            let hidden = self.mac_permissions.len().saturating_sub(rendered_rows);
            if hidden > 0 && cy + 14.0 <= rows_max_y {
                sink.scene.push_text(SceneText {
                    id: "settings_perm_overflow".into(),
                    x: inner_x + 4.0,
                    y: cy,
                    width: (inner_w - 8.0).max(40.0),
                    height: 13.0,
                    text: format!("+{hidden} more — open ⌘M System Health for full list"),
                    font_size: 8.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                cy += 15.0;
            }
        }

        // Inline Guided Approval Walkthrough panel inside Settings -> Auth.
        if let Some(ref guide) = self.active_permission_guide {
            let panel_h = self.mac_permissions_guide_height();
            if cy + panel_h <= max_y + 4.0 {
                let border_col = if guide.dr_blocked || guide.dr_stable == Some(false) {
                    t.err
                } else {
                    t.accent
                };
                sink.scene.push_quad(
                    SceneQuad::new(
                        "settings_perm_guide_panel",
                        "decoration",
                        inner_x,
                        cy,
                        inner_w,
                        panel_h,
                        t.panel_2,
                    )
                    .with_border(border_col, 1.0)
                    .with_z_layer(Z_MODAL),
                );
                let title = if guide.dr_blocked {
                    format!("UNLOCK BLOCKED (UNSTABLE DR) · {}", guide.app_name)
                } else {
                    format!("WALKTHROUGH · {} — {}", guide.app_name, guide.label)
                };
                sink.scene.push_text(SceneText {
                    id: "settings_perm_guide_title".into(),
                    x: inner_x + 8.0,
                    y: cy + 4.0,
                    width: (inner_w - 76.0).max(60.0),
                    height: 14.0,
                    text: truncate_setting_text(&title, 58),
                    font_size: 8.5,
                    bold: true,
                    color: border_col,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                push_seg_button(
                    sink,
                    "settings_perm_guide_close",
                    Rect::new(inner_x + inner_w - 60.0, cy + 3.0, 54.0, 16.0),
                    "Dismiss",
                    false,
                );
                let pane_meta = if guide.requires_app_restart {
                    format!(
                        "Pane: {} · Restart required · Why: {}",
                        guide.settings_pane, guide.why
                    )
                } else {
                    format!("Pane: {} · Why: {}", guide.settings_pane, guide.why)
                };
                sink.scene.push_text(SceneText {
                    id: "settings_perm_guide_pane".into(),
                    x: inner_x + 8.0,
                    y: cy + 19.0,
                    width: (inner_w - 16.0).max(60.0),
                    height: 13.0,
                    text: truncate_setting_text(&pane_meta, 76),
                    font_size: 8.0,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                let mut sy = cy + 33.0;
                for (si, step) in guide.steps.iter().take(3).enumerate() {
                    sink.scene.push_text(SceneText {
                        id: format!("settings_perm_guide_step_{si}"),
                        x: inner_x + 10.0,
                        y: sy,
                        width: (inner_w - 20.0).max(60.0),
                        height: 13.0,
                        text: truncate_setting_text(&format!("{}. {}", si + 1, step), 76),
                        font_size: 8.0,
                        bold: false,
                        color: t.text,
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                    sy += 13.0;
                }
                if let Some(ref note) = guide.status_note {
                    sink.scene.push_text(SceneText {
                        id: "settings_perm_guide_note".into(),
                        x: inner_x + 10.0,
                        y: sy,
                        width: (inner_w - 20.0).max(60.0),
                        height: 13.0,
                        text: truncate_setting_text(note, 76),
                        font_size: 8.0,
                        bold: true,
                        color: if guide.dr_blocked { t.err } else { t.ok },
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                    sy += 13.0;
                }
                let dr_remediation_only = guide.dr_blocked
                    || guide.permission == "code_signing"
                    || guide.dr_stable == Some(false);
                if dr_remediation_only {
                    push_seg_button(
                        sink,
                        "settings_perm_audit_guide",
                        Rect::new(inner_x + 8.0, sy + 3.0, 108.0, 18.0),
                        "Re-Audit DR",
                        true,
                    );
                } else {
                    push_seg_button(
                        sink,
                        "settings_perm_open_url",
                        Rect::new(inner_x + 8.0, sy + 3.0, 140.0, 18.0),
                        "Open System Settings",
                        true,
                    );
                }
                push_seg_button(
                    sink,
                    "settings_perm_refresh_guide",
                    Rect::new(inner_x + 154.0, sy + 3.0, 76.0, 18.0),
                    "Re-check",
                    false,
                );
            }
        }
    }

    fn append_setting_card(
        &self,
        entry: &SettingEntry,
        rect: Rect,
        is_focused: bool,
        sink: &mut SettingsSink<'_>,
    ) {
        let t = &sink.theme.tokens;
        let row_id = format!("settings_row_{}", entry.key);
        if is_focused {
            sink.scene.push_quad(
                SceneQuad::new(
                    format!("{row_id}_kb_glow"),
                    "glow",
                    rect.x - 2.0,
                    rect.y - 2.0,
                    rect.width + 4.0,
                    rect.height + 4.0,
                    t.glow,
                )
                .with_z_layer(Z_MODAL),
            );
        }
        let row_quad = SceneQuad::new(
            &row_id,
            "settings_row",
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            if is_focused {
                t.panel_2
            } else {
                card_bg(sink.theme)
            },
        )
        .with_border(
            if is_focused { t.accent } else { t.border },
            if is_focused { 2.0 } else { 1.0 },
        )
        .with_z_layer(Z_MODAL);
        sink.hit_rects.push(row_quad.to_layout_rect());
        sink.scene.push_quad(row_quad);

        let active_draft = self.active_edit.as_ref().filter(|d| d.key == entry.key);
        let draft_err = active_draft.and_then(|d| d.error.as_deref());
        let ctrl_reserve = match entry.key.as_str() {
            "display.palette" => (rect.width * 0.60).clamp(160.0, 326.0),
            "buddy.brain" => (rect.width * 0.48).clamp(150.0, 240.0),
            "speak.encrypt" => (rect.width * 0.42).clamp(140.0, 210.0),
            "display.biome" => 154.0,
            "mux.default_session_preset" => 176.0,
            "auth.mac_permissions" => 136.0,
            "auth.enabled_providers" | "mux.session_presets" => 0.0,
            _ if !entry.read_only
                && matches!(
                    entry.widget,
                    SettingWidget::Slider
                        | SettingWidget::Number
                        | SettingWidget::Text
                        | SettingWidget::Path
                        | SettingWidget::Secret
                ) =>
            {
                148.0
            }
            _ => 116.0,
        };
        let text_w = (rect.width - ctrl_reserve - 22.0).max(72.0);

        // Line 1: monospace setting key in accent
        sink.scene.push_text(SceneText {
            id: format!("{row_id}_key"),
            x: rect.x + 11.0,
            y: rect.y + 8.0,
            width: text_w,
            height: 14.0,
            text: entry.key.clone(),
            font_size: 9.5,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        // Line 2: bold human label
        sink.scene.push_text(SceneText {
            id: format!("{row_id}_lbl"),
            x: rect.x + 11.0,
            y: rect.y + 23.0,
            width: text_w,
            height: 16.0,
            text: entry.label.clone(),
            font_size: 11.0,
            bold: true,
            color: t.text,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        // Lines 3-4: wrapped muted description (clamped to 1 line when an inline validation error
        // renders on line 4).
        let max_desc_chars = (text_w / 6.0).floor().max(16.0) as usize;
        let desc_lines = wrap_setting_lines(
            &entry.description,
            max_desc_chars,
            if entry.key == "auth.enabled_providers"
                || entry.key == "auth.mac_permissions"
                || entry.key == "mux.session_presets"
                || draft_err.is_some()
            {
                1
            } else {
                2
            },
        );
        for (li, line) in desc_lines.into_iter().enumerate() {
            sink.scene.push_text(SceneText {
                id: if li == 0 {
                    format!("{row_id}_desc")
                } else {
                    format!("{row_id}_desc_{li}")
                },
                x: rect.x + 11.0,
                y: rect.y + 41.0 + (li as f64) * 14.0,
                width: text_w,
                height: 14.0,
                text: line,
                font_size: 9.5,
                bold: false,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
        }
        if let Some(err_msg) = draft_err {
            let err_w = (rect.width - 22.0).max(24.0);
            let max_err_chars = (err_w / 5.4).floor().max(16.0) as usize;
            sink.scene.push_text(SceneText {
                id: format!("settings_edit_err_{}", entry.key),
                x: rect.x + 11.0,
                y: rect.y + 56.0,
                width: err_w,
                height: 14.0,
                text: truncate_setting_text(err_msg, max_err_chars),
                font_size: 8.5,
                bold: true,
                color: t.err,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
        }

        let ctrl_mid_y = rect.y + (rect.height - 26.0) * 0.5;
        match entry.key.as_str() {
            "display.mode" => {
                let is_fun_val = entry.current_value.as_str() == Some("fun");
                let btn_w = 50.0;
                let right_x = rect.right() - 11.0;
                push_seg_button(
                    sink,
                    "settings_val_display.mode_boring",
                    Rect::new(right_x - btn_w, ctrl_mid_y, btn_w, 26.0),
                    "Boring",
                    !is_fun_val,
                );
                push_seg_button(
                    sink,
                    "settings_val_display.mode_fun",
                    Rect::new(right_x - btn_w * 2.0 - 5.0, ctrl_mid_y, btn_w, 26.0),
                    "Fun",
                    is_fun_val && self.buddy_installed,
                );
            }
            "display.palette" => {
                let active_pal = entry.current_value.as_str().unwrap_or("slate-dark");
                let gap = 4.0;
                let natural_widths: Vec<f64> = BORING_PALETTE_BUTTONS
                    .iter()
                    .map(|(_, lbl)| ((lbl.len() as f64) * 6.2 + 16.0).ceil())
                    .collect();
                let natural_sum: f64 = natural_widths.iter().sum();
                let total_gaps = gap * ((BORING_PALETTE_BUTTONS.len().saturating_sub(1)) as f64);
                let avail_btns = (ctrl_reserve - 6.0 - total_gaps).max(112.0);
                let scale = if natural_sum > avail_btns && natural_sum > 0.0 {
                    avail_btns / natural_sum
                } else {
                    1.0
                };
                let widths: Vec<f64> = natural_widths
                    .iter()
                    .map(|w| (w * scale).max(28.0))
                    .collect();
                let group_w: f64 = widths.iter().sum::<f64>() + total_gaps;
                let mut bx = (rect.right() - 11.0 - group_w).max(rect.x + 11.0);
                for ((slug, lbl), btn_w) in BORING_PALETTE_BUTTONS.iter().zip(widths) {
                    push_seg_button(
                        sink,
                        &format!("settings_val_display.palette_{slug}"),
                        Rect::new(bx, ctrl_mid_y, btn_w, 25.0),
                        lbl,
                        active_pal == *slug,
                    );
                    bx += btn_w + gap;
                }
            }
            "display.biome" => {
                let active_biome = entry.current_value.as_str().unwrap_or("ancient-temple");
                let sel_w = 144.0_f64.min((rect.width - 24.0).max(60.0));
                let sel_x = (rect.right() - 11.0 - sel_w).max(rect.x + 11.0);
                let sel_quad = SceneQuad::new(
                    "settings_val_display.biome_cycle",
                    "settings_action",
                    sel_x,
                    ctrl_mid_y,
                    sel_w,
                    26.0,
                    t.term_bg,
                )
                .with_border(t.border_hi, 1.0)
                .with_z_layer(Z_MODAL);
                sink.hit_rects.push(sel_quad.to_layout_rect());
                sink.scene.push_quad(sel_quad);
                sink.scene.push_text(SceneText {
                    id: "settings_val_display.biome_txt".into(),
                    x: sel_x + 8.0,
                    y: ctrl_mid_y + 4.0,
                    width: (sel_w - 24.0).max(24.0),
                    height: 18.0,
                    text: biome_display_name(active_biome).to_owned(),
                    font_size: 10.0,
                    bold: false,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                push_px_icon_themed(
                    sink.scene,
                    sink.theme.mode,
                    "settings_val_display.biome_chev",
                    PxIcon::ChevronDown,
                    Rect::new(sel_x + sel_w - 15.0, ctrl_mid_y + 9.0, 8.0, 8.0),
                    Some(t.muted),
                    Z_MODAL,
                );
            }
            "mux.default_session_preset" => {
                let active_id = entry.current_value.as_str().unwrap_or("shell");
                let display_lbl = self.session_preset_display_name(active_id);
                let sel_w = 166.0_f64.min((rect.width - 24.0).max(60.0));
                let sel_x = (rect.right() - 11.0 - sel_w).max(rect.x + 11.0);
                let sel_quad = SceneQuad::new(
                    "settings_val_mux.default_session_preset_cycle",
                    "settings_action",
                    sel_x,
                    ctrl_mid_y,
                    sel_w,
                    26.0,
                    t.term_bg,
                )
                .with_border(t.border_hi, 1.0)
                .with_z_layer(Z_MODAL);
                sink.hit_rects.push(sel_quad.to_layout_rect());
                sink.scene.push_quad(sel_quad);
                let max_lbl_chars = ((sel_w - 24.0) / 5.8).floor().max(8.0) as usize;
                sink.scene.push_text(SceneText {
                    id: "settings_val_mux.default_session_preset_txt".into(),
                    x: sel_x + 8.0,
                    y: ctrl_mid_y + 4.0,
                    width: (sel_w - 24.0).max(24.0),
                    height: 18.0,
                    text: truncate_setting_text(&display_lbl, max_lbl_chars),
                    font_size: 9.5,
                    bold: false,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                push_px_icon_themed(
                    sink.scene,
                    sink.theme.mode,
                    "settings_val_mux.default_session_preset_chev",
                    PxIcon::ChevronDown,
                    Rect::new(sel_x + sel_w - 15.0, ctrl_mid_y + 9.0, 8.0, 8.0),
                    Some(t.muted),
                    Z_MODAL,
                );
            }
            "mux.session_presets" => {
                let active_default = self.default_session_preset().to_owned();
                if self.custom_session_presets.is_empty() {
                    sink.scene.push_text(SceneText {
                        id: "settings_presets_empty".into(),
                        x: rect.x + 11.0,
                        y: rect.y + 58.0,
                        width: (rect.width - 22.0).max(40.0),
                        height: 16.0,
                        text: "No custom presets yet — press ⌘N×2 and click + New Preset.".into(),
                        font_size: 8.8,
                        bold: false,
                        color: t.muted,
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                } else {
                    for (pi, preset) in self.custom_session_presets.iter().enumerate() {
                        let py = rect.y + 58.0 + (pi as f64) * 26.0;
                        if py + 22.0 > rect.bottom() - 4.0 {
                            break;
                        }
                        let is_def = active_default == preset.id;
                        let del_w = 22.0;
                        let def_w = 72.0;
                        let del_x = (rect.right() - 11.0 - del_w).max(rect.x + 11.0);
                        let def_x = (del_x - 5.0 - def_w).max(rect.x + 11.0);
                        let lbl_w = (def_x - (rect.x + 17.0)).max(40.0);

                        sink.scene.push_quad(
                            SceneQuad::new(
                                format!("settings_preset_row_{}", preset.id),
                                "decoration",
                                rect.x + 11.0,
                                py,
                                (rect.width - 22.0).max(40.0),
                                22.0,
                                pill_bg(sink.theme),
                            )
                            .with_border(if is_def { t.accent } else { t.border }, 1.0)
                            .with_z_layer(Z_MODAL),
                        );
                        let max_chars = (lbl_w / 5.6).floor().max(10.0) as usize;
                        let row_txt = format!("{} — {}", preset.name, preset.summary_subtitle());
                        sink.scene.push_text(SceneText {
                            id: format!("settings_preset_row_{}_txt", preset.id),
                            x: rect.x + 17.0,
                            y: py + 3.0,
                            width: lbl_w,
                            height: 16.0,
                            text: truncate_setting_text(&row_txt, max_chars),
                            font_size: 8.8,
                            bold: is_def,
                            color: if is_def { t.text } else { t.muted },
                            align: TextAlign::Left,
                            z_layer: Z_MODAL,
                        });
                        push_seg_button(
                            sink,
                            &format!("settings_preset_default_{}", preset.id),
                            Rect::new(def_x, py + 1.0, def_w, 20.0),
                            if is_def { "★ Default" } else { "Set Default" },
                            is_def,
                        );
                        push_seg_button(
                            sink,
                            &format!("settings_preset_delete_{}", preset.id),
                            Rect::new(del_x, py + 1.0, del_w, 20.0),
                            "×",
                            false,
                        );
                    }
                }
            }
            "display.buddy_installed" => {
                let installed = entry
                    .current_value
                    .as_bool()
                    .unwrap_or(self.buddy_installed);
                let btn_w = 88.0;
                push_seg_button(
                    sink,
                    "settings_toggle_display.buddy_installed",
                    Rect::new(rect.right() - 11.0 - btn_w, ctrl_mid_y, btn_w, 26.0),
                    if installed {
                        "INSTALLED"
                    } else {
                        "UNINSTALLED"
                    },
                    !installed,
                );
            }
            "display.reduce_motion" => {
                let on = entry.current_value.as_bool().unwrap_or(false);
                let btn_w = 48.0;
                push_seg_button(
                    sink,
                    "settings_toggle_display.reduce_motion",
                    Rect::new(rect.right() - 11.0 - btn_w, ctrl_mid_y, btn_w, 26.0),
                    if on { "ON" } else { "OFF" },
                    on,
                );
            }
            "buddy.brain" => {
                let cur = entry.current_value.as_str().unwrap_or("code");
                let status_lbl = self
                    .buddy_brain_status_badge
                    .clone()
                    .unwrap_or_else(|| match cur {
                        "local_llm" => "LOCAL_LLM · METAL".to_owned(),
                        "off" => "OFF".to_owned(),
                        _ => "CODE · 0 MB".to_owned(),
                    });
                let pill_w = ((status_lbl.len() as f64) * 5.2 + 12.0)
                    .clamp(56.0, 148.0)
                    .min((rect.width - 24.0).max(56.0));
                let pill_x = (rect.right() - 11.0 - pill_w).max(rect.x + 11.0);
                let pill_y = rect.y + 7.0;
                let is_fallback = status_lbl.contains("FALLBACK");
                let is_metal = status_lbl.contains("METAL");
                let pill_border = if is_fallback {
                    t.warn
                } else if is_metal {
                    t.ok
                } else {
                    t.border
                };
                let pill_fg = if is_fallback {
                    t.warn
                } else if is_metal {
                    t.ok
                } else {
                    t.muted
                };
                sink.scene.push_quad(
                    SceneQuad::new(
                        "settings_buddy_brain_status_pill",
                        "decoration",
                        pill_x,
                        pill_y,
                        pill_w,
                        16.0,
                        pill_bg(sink.theme),
                    )
                    .with_border(pill_border, 1.0)
                    .with_z_layer(Z_MODAL),
                );
                sink.scene.push_text(SceneText {
                    id: "settings_buddy_brain_status_txt".into(),
                    x: pill_x + 2.0,
                    y: pill_y + 1.0,
                    width: (pill_w - 4.0).max(8.0),
                    height: 14.0,
                    text: status_lbl,
                    font_size: 8.0,
                    bold: true,
                    color: pill_fg,
                    align: TextAlign::Center,
                    z_layer: Z_MODAL,
                });

                let gap = 4.0;
                let total_w = (ctrl_reserve - 10.0).max(110.0);
                let btn_w = ((total_w - gap * 2.0) / 3.0).max(32.0);
                let start_x = (rect.right() - 11.0 - (btn_w * 3.0 + gap * 2.0)).max(rect.x + 11.0);
                let btn_y = (ctrl_mid_y + 6.0).min(rect.bottom() - 28.0);
                for (bi, (bid, lbl)) in BUDDY_BRAIN_BUTTONS.iter().enumerate() {
                    let bx = start_x + (bi as f64) * (btn_w + gap);
                    push_seg_button(
                        sink,
                        &format!("settings_val_buddy.brain_{bid}"),
                        Rect::new(bx, btn_y, btn_w, 25.0),
                        lbl,
                        cur == *bid,
                    );
                }
            }
            "speak.encrypt" => {
                let enc = entry.current_value.as_bool().unwrap_or(false);
                let btn_w = 86.0;
                let pill_w = 96.0;
                let btn_x = (rect.right() - 11.0 - btn_w).max(rect.x + 11.0);
                let pill_x = (btn_x - 6.0 - pill_w).max(rect.x + 11.0);
                let pill_border = if enc { t.ok } else { t.border };
                let pill_fg = if enc { t.ok } else { t.muted };
                sink.scene.push_quad(
                    SceneQuad::new(
                        "settings_speak_enc_pill",
                        "decoration",
                        pill_x,
                        ctrl_mid_y + 3.0,
                        pill_w,
                        20.0,
                        pill_bg(sink.theme),
                    )
                    .with_border(pill_border, 1.0)
                    .with_z_layer(Z_MODAL),
                );
                sink.scene.push_text(SceneText {
                    id: "settings_speak_enc_pill_txt".into(),
                    x: pill_x + 2.0,
                    y: ctrl_mid_y + 4.0,
                    width: pill_w - 4.0,
                    height: 18.0,
                    text: if enc {
                        "x-owo-secret-ref"
                    } else {
                        "0600 SQLite"
                    }
                    .into(),
                    font_size: 8.5,
                    bold: false,
                    color: pill_fg,
                    align: TextAlign::Center,
                    z_layer: Z_MODAL,
                });
                push_seg_button(
                    sink,
                    "settings_toggle_speak.encrypt",
                    Rect::new(btn_x, ctrl_mid_y, btn_w, 26.0),
                    if enc { "ON (.owoe)" } else { "OFF (0600)" },
                    enc,
                );
            }
            "auth.enabled_providers" => {
                let enabled_keys: Vec<String> = entry
                    .current_value
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(canonical_auth_provider_key)
                            .collect()
                    })
                    .unwrap_or_default();
                let chip_gap = 5.0;
                let cols = AUTH_PROVIDER_CHIP_COLS;
                let chip_w = (((rect.width - 22.0) - chip_gap * ((cols - 1) as f64))
                    / (cols as f64))
                    .max(44.0);
                let chip_h = 20.0;
                for (ci, (pid, plbl)) in self.available_auth_providers.iter().enumerate() {
                    let row = ci / cols;
                    let col = ci % cols;
                    let cx = rect.x + 11.0 + (col as f64) * (chip_w + chip_gap);
                    let cy = rect.y + 58.0 + (row as f64) * (chip_h + 4.0);
                    if cy + chip_h > rect.bottom() - 2.0 {
                        break;
                    }
                    let pid_key = canonical_auth_provider_key(pid);
                    let on = enabled_keys.iter().any(|k| k == &pid_key);
                    let cid = format!("settings_auth_prov_{pid}");
                    let cquad = SceneQuad::new(
                        &cid,
                        "settings_action",
                        cx,
                        cy,
                        chip_w,
                        chip_h,
                        if on { t.panel_2 } else { pill_bg(sink.theme) },
                    )
                    .with_border(if on { t.accent } else { t.border }, 1.0)
                    .with_z_layer(Z_MODAL);
                    sink.hit_rects.push(cquad.to_layout_rect());
                    sink.scene.push_quad(cquad);
                    sink.scene.push_text(SceneText {
                        id: format!("{cid}_txt"),
                        x: cx + 4.0,
                        y: cy + 2.0,
                        width: (chip_w - 8.0).max(16.0),
                        height: 16.0,
                        text: format!("{} {plbl}", if on { "[x]" } else { "[ ]" }),
                        font_size: 8.5,
                        bold: on,
                        color: if on { t.text } else { t.muted },
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                }
            }
            "auth.mac_permissions" => {
                self.append_mac_permissions_card(rect, sink);
            }
            "owod.system_health" => {
                let btn_w = 132.0_f64.min((rect.width - 22.0).max(40.0));
                let btn_x = (rect.right() - 11.0 - btn_w).max(rect.x + 11.0);
                let val_txt = entry.display_value();
                let val_w = (btn_x - (rect.x + 11.0) - 8.0).max(0.0);
                if val_w >= 48.0 {
                    sink.scene.push_text(SceneText {
                        id: "settings_ctrl_txt_owod.system_health".into(),
                        x: rect.x + 11.0,
                        y: ctrl_mid_y + 4.0,
                        width: val_w,
                        height: 18.0,
                        text: truncate_setting_text(&val_txt, 46),
                        font_size: 9.0,
                        bold: true,
                        color: t.text,
                        align: TextAlign::Left,
                        z_layer: Z_MODAL,
                    });
                }
                push_seg_button(
                    sink,
                    "settings_open_monitor",
                    Rect::new(btn_x, ctrl_mid_y, btn_w, 25.0),
                    "Open Monitor (⌘M)",
                    true,
                );
            }
            _ => {
                if entry.read_only || entry.widget == SettingWidget::ReadOnly {
                    let (ctrl_label, ctrl_bg, ctrl_border, ctrl_fg) =
                        setting_widget_style(entry, sink.theme);
                    let ctrl_w = (ctrl_label.chars().count() as f64 * 6.0 + 18.0)
                        .clamp(54.0, 128.0)
                        .min((rect.width - 22.0).max(24.0));
                    let ctrl_x = (rect.right() - 11.0 - ctrl_w).max(rect.x + 11.0);
                    let ctrl_quad = SceneQuad::new(
                        format!("settings_ctrl_{}", entry.key),
                        "decoration",
                        ctrl_x,
                        ctrl_mid_y,
                        ctrl_w,
                        25.0,
                        ctrl_bg,
                    )
                    .with_border(ctrl_border, 1.0)
                    .with_z_layer(Z_MODAL);
                    sink.scene.push_quad(ctrl_quad);
                    sink.scene.push_text(SceneText {
                        id: format!("settings_ctrl_txt_{}", entry.key),
                        x: ctrl_x + 4.0,
                        y: ctrl_mid_y + 3.0,
                        width: (ctrl_w - 8.0).max(16.0),
                        height: 19.0,
                        text: truncate_setting_text(&ctrl_label, 18),
                        font_size: 9.0,
                        bold: true,
                        color: ctrl_fg,
                        align: TextAlign::Center,
                        z_layer: Z_MODAL,
                    });
                } else if matches!(entry.widget, SettingWidget::Slider | SettingWidget::Number) {
                    let avail_w = (rect.width - 22.0).max(24.0);
                    let gap = 3.0;
                    let step_w = 24.0_f64.min(((avail_w - gap * 2.0) * 0.25).max(8.0));
                    let val_w = (avail_w - step_w * 2.0 - gap * 2.0).clamp(8.0, 88.0);
                    let total_w = (step_w * 2.0 + val_w + gap * 2.0).min(avail_w);
                    let start_x = (rect.right() - 11.0 - total_w).max(rect.x + 11.0);
                    push_seg_button(
                        sink,
                        &format!("settings_dec_{}", entry.key),
                        Rect::new(start_x, ctrl_mid_y, step_w, 25.0),
                        "-",
                        false,
                    );
                    let val_x = start_x + step_w + gap;
                    let (val_txt, val_bg, val_border, val_fg) = if let Some(draft) = active_draft {
                        (
                            format!("{}_", tail_truncate_text(&draft.buffer, 12)),
                            t.term_bg,
                            if draft.error.is_some() {
                                t.err
                            } else {
                                t.accent
                            },
                            t.text,
                        )
                    } else {
                        (entry.display_value(), t.panel_2, t.border_hi, t.text)
                    };
                    let val_quad = SceneQuad::new(
                        format!("settings_edit_{}", entry.key),
                        "settings_action",
                        val_x,
                        ctrl_mid_y,
                        val_w,
                        25.0,
                        val_bg,
                    )
                    .with_border(val_border, 1.0)
                    .with_z_layer(Z_MODAL);
                    sink.hit_rects.push(val_quad.to_layout_rect());
                    sink.scene.push_quad(val_quad);
                    sink.scene.push_text(SceneText {
                        id: format!("settings_ctrl_txt_{}", entry.key),
                        x: val_x + 3.0,
                        y: ctrl_mid_y + 3.0,
                        width: (val_w - 6.0).max(8.0),
                        height: 19.0,
                        text: truncate_setting_text(&val_txt, 14),
                        font_size: 9.0,
                        bold: true,
                        color: val_fg,
                        align: TextAlign::Center,
                        z_layer: Z_MODAL,
                    });
                    push_seg_button(
                        sink,
                        &format!("settings_inc_{}", entry.key),
                        Rect::new(val_x + val_w + gap, ctrl_mid_y, step_w, 25.0),
                        "+",
                        false,
                    );
                } else {
                    let (ctrl_label, ctrl_bg, ctrl_border, ctrl_fg) =
                        if let Some(draft) = active_draft {
                            let is_secret = entry.secret || entry.widget == SettingWidget::Secret;
                            let txt = if is_secret {
                                let count = draft.buffer.chars().count();
                                if count == 0 {
                                    "set ref...".to_owned()
                                } else {
                                    format!("{}_", "*".repeat(count.min(12)))
                                }
                            } else {
                                format!("{}_", tail_truncate_text(&draft.buffer, 17))
                            };
                            (
                                txt,
                                t.term_bg,
                                if draft.error.is_some() {
                                    t.err
                                } else {
                                    t.accent
                                },
                                if is_secret { t.warn } else { t.text },
                            )
                        } else {
                            setting_widget_style(entry, sink.theme)
                        };
                    let ctrl_id = match entry.widget {
                        SettingWidget::Toggle => format!("settings_toggle_{}", entry.key),
                        SettingWidget::Select => format!("settings_select_{}", entry.key),
                        SettingWidget::Text
                        | SettingWidget::Path
                        | SettingWidget::Secret
                        | SettingWidget::Slider
                        | SettingWidget::Number
                        | SettingWidget::ReadOnly => format!("settings_edit_{}", entry.key),
                    };
                    let ctrl_w = (ctrl_label.chars().count() as f64 * 6.0 + 18.0)
                        .clamp(58.0, 144.0)
                        .min((rect.width - 22.0).max(24.0));
                    let ctrl_x = (rect.right() - 11.0 - ctrl_w).max(rect.x + 11.0);
                    let ctrl_quad = SceneQuad::new(
                        &ctrl_id,
                        "settings_action",
                        ctrl_x,
                        ctrl_mid_y,
                        ctrl_w,
                        25.0,
                        ctrl_bg,
                    )
                    .with_border(ctrl_border, 1.0)
                    .with_z_layer(Z_MODAL);
                    sink.hit_rects.push(ctrl_quad.to_layout_rect());
                    sink.scene.push_quad(ctrl_quad);
                    sink.scene.push_text(SceneText {
                        id: format!("settings_ctrl_txt_{}", entry.key),
                        x: ctrl_x + 4.0,
                        y: ctrl_mid_y + 3.0,
                        width: (ctrl_w - 8.0).max(16.0),
                        height: 19.0,
                        text: truncate_setting_text(&ctrl_label, 18),
                        font_size: 9.0,
                        bold: true,
                        color: ctrl_fg,
                        align: TextAlign::Center,
                        z_layer: Z_MODAL,
                    });
                }
            }
        }
    }
}

struct SettingsSink<'a> {
    theme: &'a ResolvedTheme,
    scene: &'a mut RenderScene,
    hit_rects: &'a mut Vec<LayoutRect>,
}

fn push_seg_button(sink: &mut SettingsSink<'_>, id: &str, rect: Rect, label: &str, active: bool) {
    let t = &sink.theme.tokens;
    let quad = SceneQuad::new(
        id,
        "settings_action",
        rect.x,
        rect.y,
        rect.width,
        rect.height,
        if active { t.accent } else { t.panel_2 },
    )
    .with_border(if active { t.accent } else { t.border }, 1.0)
    .with_z_layer(Z_MODAL);
    sink.hit_rects.push(quad.to_layout_rect());
    sink.scene.push_quad(quad);
    sink.scene.push_text(SceneText {
        id: format!("{id}_txt"),
        x: rect.x + 2.0,
        y: rect.y + 3.0,
        width: (rect.width - 4.0).max(12.0),
        height: (rect.height - 6.0).max(12.0),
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

fn pill_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        theme.tokens.surface
    } else {
        ColorRgba::rgba(0, 0, 0, 97)
    }
}

fn hist_bar_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        theme.tokens.surface
    } else {
        ColorRgba::rgba(0, 0, 0, 56)
    }
}

fn rail_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        theme.tokens.surface
    } else {
        ColorRgba::rgba(0, 0, 0, 41)
    }
}

fn card_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        theme.tokens.surface
    } else {
        ColorRgba::rgba(0, 0, 0, 62)
    }
}

fn biome_display_name(slug: &str) -> &'static str {
    match slug {
        "ancient-temple" => "Ancient Temple",
        "space" => "Space",
        "christmas" => "Christmas",
        "cozy-studio" => "Cozy Studio",
        "deep-ocean" => "Deep Ocean",
        "sakura-shrine" => "Sakura Shrine",
        "cyber-arcade" => "Cyber Arcade",
        "enchanted-forest" => "Enchanted Forest",
        "fourth-of-july" => "4th of July",
        "halloween" => "Halloween",
        _ => "Ancient Temple",
    }
}

fn format_short_value(val: &Value) -> String {
    match val {
        Value::Bool(b) => if *b { "ON" } else { "OFF" }.to_owned(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(arr) => format!("[{} items]", arr.len()),
        Value::Null => "unset".to_owned(),
        Value::Object(_) => "{...}".to_owned(),
    }
}

fn setting_widget_style(
    entry: &SettingEntry,
    theme: &ResolvedTheme,
) -> (String, ColorRgba, ColorRgba, ColorRgba) {
    let t = &theme.tokens;
    if entry.secret || entry.widget == SettingWidget::Secret {
        return (entry.display_value(), pill_bg(theme), t.warn, t.warn);
    }
    if entry.read_only || entry.widget == SettingWidget::ReadOnly {
        return (entry.display_value(), pill_bg(theme), t.border, t.muted);
    }
    match entry.widget {
        SettingWidget::Toggle => {
            let on = entry.current_value.as_bool().unwrap_or(false);
            if on {
                (
                    "ON".to_owned(),
                    t.accent,
                    t.accent,
                    contrast_on_accent(theme),
                )
            } else {
                ("OFF".to_owned(), t.panel_2, t.border, t.text)
            }
        }
        SettingWidget::Select => (
            format!("{} ▾", entry.display_value()),
            t.panel_2,
            t.accent,
            t.accent,
        ),
        _ => (entry.display_value(), t.panel_2, t.border_hi, t.text),
    }
}

fn tail_truncate_text(text: &str, max_chars: usize) -> String {
    let max_c = max_chars.max(4);
    let count = text.chars().count();
    if count <= max_c {
        return text.to_owned();
    }
    let skip = count.saturating_sub(max_c.saturating_sub(3));
    let tail: String = text.chars().skip(skip).collect();
    format!("...{tail}")
}

fn truncate_setting_text(text: &str, max_chars: usize) -> String {
    let max_c = max_chars.max(4);
    if text.chars().count() <= max_c {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_c.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn wrap_setting_lines(text: &str, max_chars: usize, max_lines: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let max_c = max_chars.max(8);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let wl = word.chars().count();
        let cl = cur.chars().count();
        let needed = if cur.is_empty() { wl } else { cl + 1 + wl };
        if needed <= max_c {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(word);
        } else if lines.len() + 1 >= max_lines {
            let combined = if cur.is_empty() {
                word.to_owned()
            } else {
                format!("{cur} {word}")
            };
            lines.push(truncate_setting_text(&combined, max_c));
            return lines;
        } else {
            if !cur.is_empty() {
                lines.push(cur);
                cur = String::new();
            }
            cur.push_str(&truncate_setting_text(word, max_c));
        }
    }
    if !cur.is_empty() && lines.len() < max_lines {
        lines.push(cur);
    }
    lines
}

fn validate_entry_value(entry: &SettingEntry, value: &Value) -> Result<(), SettingsError> {
    if !entry.options.is_empty() {
        let Some(s) = value.as_str() else {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' must be one of {:?}",
                entry.key, entry.options
            )));
        };
        if !entry.options.iter().any(|opt| opt == s) {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' value '{s}' is not in {:?}",
                entry.key, entry.options
            )));
        }
        return Ok(());
    }
    match entry.value_type.as_str() {
        "boolean" | "bool" if !value.is_boolean() => {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' expects a boolean",
                entry.key
            )));
        }
        "integer" => {
            let Some(num) = value.as_i64() else {
                return Err(SettingsError::InvalidValue(format!(
                    "'{}' expects an integer",
                    entry.key
                )));
            };
            check_bounds(&entry.key, num as f64, entry.min, entry.max)?;
        }
        "number" | "float" => {
            let Some(num) = value.as_f64() else {
                return Err(SettingsError::InvalidValue(format!(
                    "'{}' expects a number",
                    entry.key
                )));
            };
            check_bounds(&entry.key, num, entry.min, entry.max)?;
        }
        "string_array" => match value.as_array() {
            Some(items) if items.iter().all(Value::is_string) => {}
            _ => {
                return Err(SettingsError::InvalidValue(format!(
                    "'{}' expects a JSON array of strings",
                    entry.key
                )));
            }
        },
        "array" if !value.is_array() => {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' expects a JSON array",
                entry.key
            )));
        }
        "string" if !value.is_string() && !value.is_null() => {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' expects a string",
                entry.key
            )));
        }
        "object" if !value.is_object() && !value.is_null() => {
            return Err(SettingsError::InvalidValue(format!(
                "'{}' expects a JSON object",
                entry.key
            )));
        }
        _ => {}
    }
    Ok(())
}

fn check_bounds(
    key: &str,
    v: f64,
    min: Option<f64>,
    max: Option<f64>,
) -> Result<(), SettingsError> {
    if !v.is_finite() {
        return Err(SettingsError::InvalidValue(format!(
            "'{key}' must be finite"
        )));
    }
    if let Some(lo) = min {
        if v < lo {
            return Err(SettingsError::InvalidValue(format!(
                "'{key}' value {v} is below minimum {lo}"
            )));
        }
    }
    if let Some(hi) = max {
        if v > hi {
            return Err(SettingsError::InvalidValue(format!(
                "'{key}' value {v} exceeds maximum {hi}"
            )));
        }
    }
    Ok(())
}

fn infer_value_type_from_json(val: &Value) -> &'static str {
    match val {
        Value::Bool(_) => "bool",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "integer"
            } else {
                "number"
            }
        }
        Value::Array(items) => {
            if items.iter().all(Value::is_string) {
                "string_array"
            } else {
                "array"
            }
        }
        Value::Object(_) => "object",
        Value::String(_) | Value::Null => "string",
    }
}

fn parse_config_value_type(raw: Option<&Value>) -> (String, Vec<String>, Option<f64>, Option<f64>) {
    match raw {
        Some(Value::String(s)) => (s.to_ascii_lowercase(), Vec::new(), None, None),
        Some(Value::Object(map)) => {
            if let Some(arr) = map.get("enum").and_then(Value::as_array) {
                let opts = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                return ("enum".to_owned(), opts, None, None);
            }
            if let Some(int_obj) = map.get("integer").and_then(Value::as_object) {
                let min = int_obj.get("min").and_then(Value::as_f64);
                let max = int_obj.get("max").and_then(Value::as_f64);
                return ("integer".to_owned(), Vec::new(), min, max);
            }
            if let Some(flt_obj) = map.get("float").and_then(Value::as_object) {
                let min = flt_obj.get("min").and_then(Value::as_f64);
                let max = flt_obj.get("max").and_then(Value::as_f64);
                return ("number".to_owned(), Vec::new(), min, max);
            }
            ("string".to_owned(), Vec::new(), None, None)
        }
        _ => ("string".to_owned(), Vec::new(), None, None),
    }
}

fn looks_like_secret_ref_uri(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with("keychain://") || trimmed.starts_with("x-owo-secret-ref://")
}

fn is_valid_secret_ref(raw: &str) -> bool {
    let Some(rest) = raw
        .strip_prefix("keychain://")
        .or_else(|| raw.strip_prefix("x-owo-secret-ref://"))
    else {
        return false;
    };
    let mut parts = rest.split('/');
    let Some(service) = parts.next() else {
        return false;
    };
    let Some(account) = parts.next() else {
        return false;
    };
    parts.next().is_none()
        && !service.is_empty()
        && !account.is_empty()
        && !service.chars().any(char::is_whitespace)
        && !account.chars().any(char::is_whitespace)
}

fn sanitize_default_value(val: Option<Value>, is_secret: bool) -> Option<Value> {
    if !is_secret {
        return val;
    }
    match val {
        Some(Value::String(s)) if is_valid_secret_ref(&s) => Some(Value::String(s)),
        _ => None,
    }
}

fn category_from_key(key: &str) -> String {
    key.split('.')
        .next()
        .unwrap_or("general")
        .to_ascii_lowercase()
}

fn default_category_label(cat: &str) -> String {
    match cat {
        "display" => "Display & Identity".to_owned(),
        "auth" => "Auth & Providers".to_owned(),
        "mux" => "OwO Mux".to_owned(),
        "speak" => "OwO Speak".to_owned(),
        "hardware" | "hw" => "OwO Hardware".to_owned(),
        "macros" => "OwO Macros".to_owned(),
        "buddy" => "OwO Buddy".to_owned(),
        "owod" => "Control Plane / owod".to_owned(),
        _ => title_case(cat),
    }
}

fn default_category_order(cat: &str) -> u32 {
    match cat {
        "display" => 10,
        "auth" => 20,
        "mux" => 30,
        "speak" => 40,
        "hardware" | "hw" => 50,
        "macros" => 60,
        "buddy" => 70,
        "owod" => 80,
        _ => 90,
    }
}

fn title_case(raw: &str) -> String {
    let mut chars = raw.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn label_from_key(key: &str) -> String {
    key.split('.')
        .next_back()
        .unwrap_or(key)
        .split('_')
        .map(title_case)
        .collect::<Vec<_>>()
        .join(" ")
}

fn key_looks_secret(key: &str, value_type: &str) -> bool {
    let lower = key.to_ascii_lowercase().replace('-', "_");
    let always_secret = lower.contains("secret")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("passphrase")
        || lower.contains("credential")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("private_key")
        || lower.contains("access_key")
        || lower.contains("signing_key")
        || lower.contains("authorization")
        || lower.contains("cookie")
        || lower.contains("bearer");
    if always_secret {
        return true;
    }
    matches!(value_type, "string" | "secret")
        && (lower.ends_with("token") || lower.contains("_token"))
}
