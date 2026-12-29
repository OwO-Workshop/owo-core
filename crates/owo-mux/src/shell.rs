//! Variant `#16` Metal Shell coordinator (`OwO-Workshop/owo-core-v2#10`, `#65`, `#77`).
//!
//! Unifies [`PaletteRegistry`], [`TopBarState`], [`LeftRailState`], [`TerminalWorkspace`]
//! (multi-session live PTY map), [`crate::surface_registry::SurfaceRegistry`] (non-PTY surfaces),
//! [`RightPanelState`], [`MonitorWireState`], [`SettingsViewState`],
//! runtime pack-loaded biomes (`biome_art`) and buddy sprite
//! sheets (`BuddyCatalog`), all overgrown core v2 modals (Command Palette, Master OwO Helper Hallway,
//! New OwO Session Picker, 456px Buddy Customizer, Ticket Detail, System Monitor, Wire Inspector,
//! Unified Settings), 300 ms double-tap chords, keyboard panel focus ring, and the 6
//! biome/buddy [`MuxSlotBridge`] slots into a single pure scene builder + interactive input router
//! shared by headless (`mux.capture`) and live AppKit (`OwoMuxView`) surfaces with 100% pixel
//! parity and strict §3.4 layout invariance.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use owo_ctl::agent_profile::{
    normalize_agent_slug, OscProgramStatusKind, OscProgramStatusState, ProviderQuotaReading,
    SessionTelemetry,
};
use owo_ctl::agent_registry::{AgentManifest, AgentRegistry};
use owo_ctl::{
    CaptureRequest, CaptureResult, Clock, CtlError, InjectBatchParams, InjectEvent, LayoutRect,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::anim::{derive_anim_seed, OrganicAnim, SeededAnimation};
use crate::atlas_cache::{
    AtlasError, AtlasSpriteSheet, BuddyBadge, BuddyCatalog, BuddyEntryMeta, BuddyPose, BuddyStyle,
    ALL_BUDDIES,
};
use crate::biome_art::{self, BiomeArtHandle, PrimaryFrameRects};
use crate::clock::is_within_window;
use crate::display_pack_store::DisplayPackStore;
use crate::headless::{
    resolve_owo_home, CaptureModal, CapturePopover, DispatchedInput, HeadlessCaptureState,
    HeadlessMuxHost, InputInjector, DOUBLE_TAP_WINDOW_MS, HOLD_DELETE_THRESHOLD_MS,
    LEFT_RAIL_WIDTH, RIGHT_PANEL_WIDTH, SHELL_GAP_X, SHELL_GAP_Y, SHELL_PAD_X, SHELL_PAD_Y,
    STATUS_STRIP_HEIGHT, TOP_BAR_HEIGHT,
};
use crate::left_rail::{
    resolve_habitat_hat_with_art, DropTarget, FolderGroup, HabitatPropSide, KeybarKeyId,
    LeftRailRenderOptions, LeftRailState, SessionDropOutcome, SessionItem, SessionKind,
    SessionLinkState, SessionStatus, KEYBAR_ROWS, KEYCAP_GAP, KEYCAP_HEIGHT,
};
use crate::live_data::{
    local_hostname, user_home_dir, workspace_name_from_cwd, LivePtyFolderMeta, LivePtySessionMeta,
};
use crate::monitor_wire::{
    format_attention_kind, format_cost_usd, format_token_breakdown, sanitize_telemetry_display,
    MonitorAction, MonitorWireState,
};
use crate::pack_loader::{load_buddy_sheet_from_dir, RuntimePackLoadReport};
use crate::palette::{PaletteRegistry, ResolvedTheme, DEFAULT_BIOME};
use crate::pty_pool::{PollTerminalResult, PtyWorkerPool};
use crate::px_icon::{
    buddy_accessory_preview_sprite, buddy_hat_preview_sprite, BuddyAccessory, BuddyHat, PxIcon,
};
use crate::raster::{
    clamp_terminal_font_size, measure_terminal_font_metrics, normalize_terminal_font_family,
    TerminalCellMetrics, DEFAULT_TERMINAL_FONT_FAMILY, DEFAULT_TERMINAL_FONT_SIZE,
};
use crate::render_target::{
    BoringSlotBridge, ColorRgba, MuxRenderTarget, MuxSlotBridge, Rect, RenderError, RenderScene,
    SceneQuad, SceneText, TextAlign, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_SCALE,
    DEFAULT_CAPTURE_WIDTH, Z_BACKDROP, Z_MODAL, Z_MODAL_SCRIM, Z_PANEL, Z_POPOVER,
};
use crate::right_panel::{
    contrast_on_accent, is_light_theme, modal_scrim_color, push_px_icon_themed, AgentLogKind,
    ContextualAgentState, RightPanelState, RightPanelTab,
};
use crate::session_ledger::{
    is_valid_session_id, CwdUpdate, ExplicitUsageOutcome, LayerBOutcome, LayerBProbe,
    SessionLedger, TelemetryRejectReason,
};
use crate::session_presets::{
    is_builtin_preset_id, is_valid_agent_kind, is_valid_preset_icon, sanitize_folder_prefix,
    slugify_preset_id, split_command_args, validate_preset_list, PRESET_ICON_SLUGS,
};
pub use crate::session_presets::{CustomSessionPreset, SessionPresetError, SessionWorkspaceMode};
use crate::settings_view::SettingsViewState;
use crate::terminal_input::{
    encode_focus_event, encode_key_event, is_appkit_function_pua, TerminalKey,
    TerminalKeyEventKind, TerminalModifiers,
};
use crate::terminal_surface::{main_frame_rect, SurfaceScrollAction};
use crate::terminal_vt::{
    sanitize_terminal_title, PromptJumpDirection, PromptJumpResult, TermModes,
};
use crate::terminal_workspace::{
    terminal_grid_for_pane_with_metrics, ReplayFrameDecoder, ResizeRequest, TelemetryStripData,
    TerminalError, TerminalMouseAction, TerminalMouseButton, TerminalRenderOptions,
    TerminalSession, TerminalWorkspace,
};
use crate::text_editor::{
    append_text_editor_visuals, format_dropped_payload, text_editor_point_to_visual,
    DroppedPayload, FormattedDrop, TextEditor, TextEditorRenderSpec,
};
use crate::top_bar::{AuthFocusItem, TopBarState};
use crate::{chrome_style_as_str, ChromeStyle, MonitorOverlay};

/// Double-tap arrow window unified with [`DOUBLE_TAP_WINDOW_MS`] (`300ms`).
pub const ARROW_DOUBLE_TAP_WINDOW_MS: u64 = DOUBLE_TAP_WINDOW_MS;

/// Tactile keycap depress flash duration (`220ms`).
pub const KEYCAP_FLASH_DURATION_MS: u64 = 220;

/// Canonical hold-to-delete animation duration (`1600ms`).
pub const HOLD_DELETE_DURATION_MS: u64 = HOLD_DELETE_THRESHOLD_MS;

/// Tactile click-depress impulse duration (`170ms`).
pub const CLICK_BOUNCE_DURATION_MS: u64 = 170;

/// Minimum pointer drag movement before promoting a session press to drag-to-reorder (`6px`).
pub const SESSION_DRAG_THRESHOLD_PX: f64 = 6.0;

/// Input source that initiated an active hold-to-delete gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldDeleteTrigger {
    CloseButton,
    EscapeKey,
}

/// Active live `1600ms` hold-to-delete state on a left-rail session card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveHoldDelete {
    pub session_id: String,
    pub started_ms: u64,
    pub trigger: HoldDeleteTrigger,
}

/// Recent tactile click-depress impulse applied only to the clicked button/tile.
#[derive(Debug, Clone, PartialEq)]
pub struct ClickBounce {
    pub origin_hit_id: String,
    pub origin_rect: Rect,
    pub origin_z_min: u8,
    pub started_ms: u64,
    pub duration_ms: u64,
}

const V16_DEMO_TERMINAL_BYTES: &[u8] =
    b"\x1b[2J\x1b[H\x1b[1;33m$ cargo test -p owo-mux-core\x1b[0m\r\n\
      \x1b[32mrunning 42 tests ... ok (0.18s)\x1b[0m\r\n\
      \x1b[37m\xe2\x9c\x93 0xProto bundled & registered via CoreText\x1b[0m\r\n\
      \x1b[37m\xe2\x9c\x93 DEFAULT_TERMINAL_FONT_FAMILY = \"0xProto\"\x1b[0m\r\n\
      \x1b[1;33m$ owo status\x1b[0m\r\n\
      \x1b[32mowod: online (0.0% idle CPU, warm launchd handoff ok)\x1b[0m\r\n\
      ptyd: online \xc2\xb7 authd: online \xc2\xb7 buddyd: online \xc2\xb7 hw-broker: online \xc2\xb7 speak: online \xc2\xb7 macros: online\r\n";

/// Canonical `512x256` PNG-32 buddy sprite sheet grid (`8` columns x `4` rows of `64x64` frames).
pub const BUDDY_SHEET_COLS: u32 = 8;
pub const BUDDY_SHEET_ROWS: u32 = 4;

const HELPER_NAMED_ANIM_DURATION_MS: u64 = 2_600;
const HELPER_LOG_CAPACITY: usize = 80;
const HELPER_REPLY_WRAP_COLS: usize = 76;
const HELPER_REPLY_MAX_LINES: usize = 24;
const HELPER_THINKING_LINE: &str = "[...] thinking...";

/// Loads a real RGBA8 PNG-32 buddy sprite sheet (`8x4` `64x64` frames or custom pack grid)
/// from `<owo_home>/buddy/global/buddies/<buddy_id>/` or `<owo_home>/packs/` (fail-closed `O_NOFOLLOW`).
pub fn load_buddy_sprite_sheet(
    owo_home: Option<&Path>,
    buddy_id: &str,
    pack_rev: u64,
) -> Result<AtlasSpriteSheet, AtlasError> {
    let safe_id = if !buddy_id.is_empty()
        && buddy_id.len() <= 48
        && buddy_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        buddy_id
    } else {
        "owo_bot"
    };

    if let Ok(root) = resolve_owo_home(owo_home) {
        if let Some(sheet) = load_buddy_sheet_from_dir(&root, safe_id, pack_rev) {
            return Ok(sheet);
        }
    }

    Err(AtlasError::InvalidPng(format!(
        "buddy sheet '{safe_id}' not found in runtime packs"
    )))
}

/// Exact Variant `#16` shell pane rectangles (`12px` top/bottom, `14px` left/right, `10px`/`12px` gaps).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct V16ShellLayout {
    pub top_bar: [f64; 4],
    pub left_rail: [f64; 4],
    pub habitat: [f64; 4],
    pub terminal: [f64; 4],
    pub right_panel: Option<[f64; 4]>,
}

/// Computes exact Variant `#16` pane bounds (`100%` identical across Boring & Fun modes per §3.4).
#[must_use]
pub fn compute_v16_layout(
    logical_width: u32,
    logical_height: u32,
    right_panel_open: bool,
) -> V16ShellLayout {
    let w = f64::from(logical_width);
    let h = f64::from(logical_height);
    let pad_x = SHELL_PAD_X.min((w * 0.1).max(0.0));
    let pad_y = SHELL_PAD_Y.min((h * 0.1).max(0.0));
    let inner_w = (w - pad_x * 2.0).max(1.0);
    let top_h = TOP_BAR_HEIGHT.min((h - pad_y * 2.0).max(1.0));
    let ws_y = pad_y + top_h + SHELL_GAP_Y;
    let ws_h = (h - ws_y - pad_y).max(1.0);

    let left_w = LEFT_RAIL_WIDTH.min(inner_w * 0.4);
    let right_w = if right_panel_open {
        RIGHT_PANEL_WIDTH.min(inner_w * 0.4)
    } else {
        0.0
    };
    let term_x = pad_x + left_w + SHELL_GAP_X;
    let term_w = if right_panel_open {
        (inner_w - left_w - right_w - SHELL_GAP_X * 2.0).max(1.0)
    } else {
        (inner_w - left_w - SHELL_GAP_X).max(1.0)
    };
    let right_panel = if right_panel_open {
        Some([pad_x + inner_w - right_w, ws_y, right_w, ws_h])
    } else {
        None
    };

    let rail_pad = 10.0;
    let habitat = [
        pad_x + rail_pad,
        ws_y + rail_pad,
        (left_w - rail_pad * 2.0).max(32.0),
        STATUS_STRIP_HEIGHT,
    ];

    V16ShellLayout {
        top_bar: [pad_x, pad_y, inner_w, top_h],
        left_rail: [pad_x, ws_y, left_w, ws_h],
        habitat,
        terminal: [term_x, ws_y, term_w, ws_h],
        right_panel,
    }
}

/// Computes active VT100 terminal `(cols, rows)` fitting the Variant `#16` terminal viewport
/// at the renderer's `21.0px` line height (full `.v16-main` height, connected link).
#[must_use]
pub fn terminal_grid_for_viewport(
    logical_width: u32,
    logical_height: u32,
    right_panel_open: bool,
) -> (u16, u16) {
    let [x, y, w, h] = compute_v16_layout(logical_width, logical_height, right_panel_open).terminal;
    terminal_grid_for_pane_with_metrics(
        Rect::new(x, y, w, h),
        false,
        TerminalCellMetrics::default(),
    )
}

/// Remote SSH / AWS SSM host slot discovered from `owo-ptyd` (`box_status` / `session_list`)
/// or `owod` config (zero hardcoded fake hosts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRemoteHostSlot {
    pub host_id: String,
    /// `"ssh"` or `"ssm"`.
    pub transport: String,
    /// Optional explicit SSH target (`user@host`) or AWS SSM instance ID (`i-...`).
    pub target: Option<String>,
    /// Optional live link status (`"connected"`, `"reconnecting"`, `"disconnected"`).
    pub link_state: Option<String>,
}

/// Discoverable plugin / component slot populated from `owod` `service.component.list` /
/// `service.discover` (zero hardcoded parked plugins).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivePluginSlot {
    pub service_id: String,
    pub display_name: String,
    pub description: String,
    /// Optional launch action on the service (e.g. `"open"`); `None` starts via `service.start`.
    pub launch_action: Option<String>,
    pub running: bool,
    /// Optional session-picker icon key from component/surface metadata (`print`, `gear`, …).
    pub icon_key: Option<String>,
    /// Optional Mux adapter kind (`print`, `external_app`, …).
    pub surface_kind: Option<String>,
    /// When `true`, a stopped component starts with `service.start` and no launch action.
    pub start_without_launch_action: bool,
}

/// Outbound PTY intent queued by [`BoringShell`] for [`crate::runtime_bridge::MuxRuntime`] to send to `owo-ptyd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyShellAction {
    CreateSession {
        preset_id: Option<String>,
        session_id: String,
        title: String,
        folder_id: Option<String>,
        cols: u16,
        rows: u16,
        cwd: Option<String>,
        host_id: Option<String>,
        transport: Option<String>,
        ssh_target: Option<String>,
        agent: Option<String>,
        program: Option<String>,
        args: Vec<String>,
    },
    RenameSession {
        session_id: String,
        title: String,
    },
    MoveSession {
        session_id: String,
        folder_id: Option<String>,
    },
    SetSessionCwd {
        session_id: String,
        cwd: String,
    },
    CreateFolder {
        folder_id: String,
        name: String,
        sort_order: i64,
    },
    RenameFolder {
        folder_id: String,
        name: String,
    },
    DeleteFolder {
        folder_id: String,
    },
    ResizeSession {
        session_id: String,
        cols: u16,
        rows: u16,
    },
    ReconnectActive {
        session_id: String,
    },
    CloseSession {
        session_id: String,
    },
    CloseExternalApp {
        service_id: String,
    },
    SendInput {
        session_id: String,
        data: String,
    },
    LaunchPlugin {
        service_id: String,
        action: Option<String>,
    },
    FilePush {
        session_id: String,
        host_id: String,
        ssh_target: Option<String>,
        local_path: String,
    },
    ArtifactPull {
        artifact: owo_ctl::ArtifactRef,
        ssh_target: Option<String>,
    },
    /// Idempotent ensure of a persistent contextual PTY for `context_key`.
    EnsureContextual {
        context_key: String,
        title: String,
        briefing: String,
        agent: Option<String>,
        effort: Option<String>,
        cols: u16,
        rows: u16,
        cwd: Option<String>,
    },
    /// Close and re-ensure a contextual session with a fresh briefing.
    ResetContextual {
        context_key: String,
        session_id: String,
    },
    /// Promote a contextual session onto the primary left rail without restarting the PTY.
    PromoteContextual {
        session_id: String,
        title: String,
    },
}

/// Outbound Fleet Auth RPC intent queued by [`BoringShell`] for
/// [`crate::runtime_bridge::MuxRuntime`] to dispatch to `owo-authd` over `owod`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthShellAction {
    Switch {
        provider: String,
        profile: String,
        active_sessions: Vec<String>,
    },
    SwitchConfirm {
        handoff_id: String,
        approve: bool,
    },
    Login {
        provider: String,
        profile: String,
    },
    Logout {
        provider: String,
        profile: Option<String>,
    },
    Probe {
        provider: Option<String>,
        profile: Option<String>,
    },
}

/// Queued `owo-buddyd` RPC action drained by `runtime_bridge.rs` for `owod` `service.call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuddyShellAction {
    PropEvent {
        prop_id: String,
        event: String,
    },
    Select {
        buddy_id: String,
    },
    Equip {
        buddy_id: String,
        slot: String,
        gear_id: Option<String>,
    },
    Care {
        action: String,
    },
    Animate {
        animation: String,
    },
    Ask {
        request_id: u64,
        prompt: String,
        workspace_context: Value,
    },
}

/// Queued `owo-speak` RPC action drained by `runtime_bridge.rs` for `owod` `service.call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeakShellAction {
    DictationToggle,
    MeetingStart,
    MeetingStop,
}

/// Hard character cap for secret-redacted prompts emitted on `mux.prompt_submitted`.
pub const MAX_MUX_PROMPT_SUMMARY_CHARS: usize = 80;

/// Minimum deduplication window (`ms`) for identical `(topic, summary)` outbound buddy events.
pub const MUX_BUDDY_EVENT_DEDUP_MS: u64 = 1_500;

/// Minimum cooldown (`ms`) between PTY output-triggered buddy reactions per session (`4 s`).
pub const MUX_OUTPUT_REACTION_COOLDOWN_MS: u64 = 4_000;

const MAX_PENDING_MUX_BUDDY_EVENTS: usize = 32;

/// Outbound workspace/prompt/output reaction event drained by `runtime_bridge.rs` and emitted
/// over `owod.sock` via `events.emit` (`topic = "mux.<kind>"`) for `owo-buddyd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxBuddyEvent {
    pub topic: String,
    pub summary: String,
    pub session_id: Option<String>,
    pub biome: Option<String>,
}

/// Sanitizes and redacts potential secrets/tokens/env-vars from user prompts or terminal lines
/// before emitting `mux.*` events to `owod`.
#[must_use]
pub fn sanitize_mux_event_summary(raw: &str, max_chars: usize) -> String {
    let mut redacted = String::with_capacity(raw.len().min(max_chars.saturating_mul(2)));
    let mut redact_next = false;
    for (idx, tok) in raw.split_whitespace().enumerate() {
        if idx > 0 {
            redacted.push(' ');
        }
        if redact_next {
            redacted.push_str("[redacted]");
            redact_next = false;
            continue;
        }
        let lower_tok = tok.trim_end_matches(':').to_ascii_lowercase();
        if matches!(lower_tok.as_str(), "bearer" | "basic") {
            redacted.push_str(tok);
            redact_next = true;
            continue;
        }
        if let Some((k, v)) = tok.split_once('=') {
            if !v.is_empty() && (mux_env_key_sensitive(k) || mux_token_looks_secret(v)) {
                redacted.push_str(k);
                redacted.push_str("=[redacted]");
                continue;
            }
        }
        if mux_token_looks_secret(tok) {
            redacted.push_str("[redacted]");
        } else {
            redacted.push_str(tok);
        }
    }
    let mut out = String::with_capacity(redacted.len().min(max_chars));
    let mut prev_space = true;
    for ch in redacted.chars() {
        if out.chars().count() >= max_chars {
            break;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

fn mux_env_key_sensitive(key: &str) -> bool {
    let upper = key
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .to_ascii_uppercase();
    if upper.is_empty() {
        return false;
    }
    const PARTS: &[&str] = &[
        "TOKEN",
        "SECRET",
        "API_KEY",
        "APIKEY",
        "PRIVATE_KEY",
        "ACCESS_KEY",
        "PASS",
        "PWD",
        "AUTH",
        "COOKIE",
        "CREDENTIAL",
        "BEARER",
        "JWT",
    ];
    PARTS.iter().any(|p| upper.contains(p)) || upper.ends_with("_KEY") || upper == "KEY"
}

fn mux_token_looks_secret(tok: &str) -> bool {
    let trimmed =
        tok.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '(' | '[' | ']'));
    if trimmed.is_empty() {
        return false;
    }
    const PREFIXES: &[&str] = &[
        "sk-",
        "pk_live_",
        "rk_live_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "AIza",
        "AKIA",
        "ASIA",
        "eyJ",
        "npm_",
        "hf_",
        "whsec_",
        "pypi-",
    ];
    if PREFIXES.iter().any(|p| trimmed.starts_with(p)) {
        return true;
    }
    if trimmed.len() >= 28
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains("://")
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'=' | b'.'))
    {
        let has_digit = trimmed.bytes().any(|b| b.is_ascii_digit());
        let has_alpha = trimmed.bytes().any(|b| b.is_ascii_alphabetic());
        if has_digit && has_alpha {
            return true;
        }
    }
    false
}

/// Active Master OwO Helper brain selector (`auto | buddy | agy | claude | codex | pi | off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HelperBrainSelection {
    #[default]
    Auto,
    Buddy,
    Agy,
    Claude,
    Codex,
    Pi,
    Off,
}

impl HelperBrainSelection {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if let Some(kind) = owo_ctl::helper::HelperAgentKind::parse_preference(raw) {
            return Some(match kind {
                owo_ctl::helper::HelperAgentKind::Buddy => Self::Buddy,
                owo_ctl::helper::HelperAgentKind::Agy => Self::Agy,
                owo_ctl::helper::HelperAgentKind::Claude => Self::Claude,
                owo_ctl::helper::HelperAgentKind::Codex => Self::Codex,
                owo_ctl::helper::HelperAgentKind::Pi => Self::Pi,
            });
        }
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "off" | "none" | "disabled" => Some(Self::Off),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Buddy => "buddy",
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::Off => "off",
        }
    }

    #[must_use]
    pub const fn badge_label(self) -> Option<&'static str> {
        match self {
            Self::Buddy => Some("BUDDY"),
            Self::Agy => Some("AGY"),
            Self::Claude => Some("CLAUDE"),
            Self::Codex => Some("CODEX"),
            Self::Pi => Some("PI"),
            Self::Auto | Self::Off => None,
        }
    }
}

/// Interactive Pillar 5 Micro-Approval Card method surfaced by `owo-ptyd` (`pi --mode rpc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperApprovalMethod {
    Confirm,
    Select,
    Input,
    Editor,
}

impl HelperApprovalMethod {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "confirm" => Some(Self::Confirm),
            "select" => Some(Self::Select),
            "input" => Some(Self::Input),
            "editor" => Some(Self::Editor),
            _ => None,
        }
    }
}

/// Decision dispatched strictly via `ptyd.helper { op: "approve" }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperApprovalDecision {
    Allow,
    Deny,
    Value,
}

impl HelperApprovalDecision {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Value => "value",
        }
    }
}

/// Sanitized inline Pillar 5 Micro-Approval Card rendered inside the Master OwO Helper modal.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct HelperPendingApproval {
    pub turn_id: u64,
    pub approval_id: String,
    pub method: HelperApprovalMethod,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub placeholder: Option<String>,
    #[serde(default)]
    pub prefill: Option<String>,
    #[serde(default)]
    pub expires_unix_ms: Option<u64>,
}

/// Queued user decision from the inline Master OwO Helper Micro-Approval Card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperApprovalAction {
    pub turn_id: u64,
    pub approval_id: String,
    pub decision: HelperApprovalDecision,
    pub value: Option<String>,
}

/// Strips ANSI escapes (7-bit + 8-bit C1 via `owo_ctl::strip_ansi`), C0/C1 controls, and Unicode
/// bidi overrides/isolates from untrusted approval text before rendering inside OwO Mux.
#[must_use]
pub fn sanitize_helper_approval_text(raw: &str, max_bytes: usize, allow_newlines: bool) -> String {
    let stripped = owo_ctl::strip_ansi(raw);
    let mut out = String::with_capacity(stripped.len().min(max_bytes));
    let mut chars = stripped.chars().peekable();
    while let Some(ch) = chars.next() {
        if matches!(
            ch,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        ) {
            continue;
        }
        if ch == '\r' || ch == '\n' || ch == '\u{2028}' || ch == '\u{2029}' {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            if allow_newlines {
                if out.len() >= max_bytes {
                    break;
                }
                out.push('\n');
            } else if !out.ends_with(' ') && !out.is_empty() && out.len() < max_bytes {
                out.push(' ');
            }
            continue;
        }
        if ch == '\t' {
            if out.len() >= max_bytes {
                break;
            }
            out.push(' ');
            continue;
        }
        if ch.is_control() {
            continue;
        }
        let len = ch.len_utf8();
        if out.len().saturating_add(len) > max_bytes {
            break;
        }
        out.push(ch);
    }
    out.trim().to_owned()
}

/// Structured workspace action returned by `owo-buddyd` `buddy.ask`
/// (shared canonical wire type from `owo_ctl::helper::WorkspaceAction`).
pub use owo_ctl::helper::WorkspaceAction as HelperWorkspaceAction;

/// Decoded `buddy.ask` response returned by `owo-buddyd`
/// (wire-compatible with `owo_buddyd::brain::BuddyAskResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuddyAskPayload {
    pub reply: String,
    #[serde(default)]
    pub pose: String,
    #[serde(default)]
    pub quip: String,
    #[serde(default)]
    pub action: Option<HelperWorkspaceAction>,
    #[serde(default)]
    pub brain_used: String,
    #[serde(default)]
    pub latency_ms: u64,
}

const fn persisted_workspace_version() -> u32 {
    1
}

/// Persisted optional folder state stored inside `owod` `"mux.workspace"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedFolder {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub collapsed: bool,
}

/// Persisted per-session UI metadata stored inside `owod` `"mux.workspace"` and merged with live
/// `ptyd.session_list` on boot/hot-reload so closed sessions never reopen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSessionMeta {
    pub session_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SessionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buddy_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessory: Option<String>,
}

/// Complete `owo-mux` workspace layout snapshot persisted under `owod` global key `"mux.workspace"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedMuxWorkspace {
    #[serde(default = "persisted_workspace_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session_id: Option<String>,
    #[serde(default = "default_right_panel_open")]
    pub right_panel_open: bool,
    #[serde(default = "default_right_panel_tab")]
    pub right_panel_tab: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<PersistedFolder>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<PersistedSessionMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub habitat_buddy_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub habitat_hat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub habitat_accessory: Option<String>,
}

const fn default_right_panel_open() -> bool {
    true
}

fn default_right_panel_tab() -> String {
    RightPanelTab::Tickets.as_str().to_owned()
}

/// User-initiated refresh intent queued by [`BoringShell`] (`Cmd+R`, `Cmd+Shift+R`, or `⌘R` click).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshRequest {
    /// Immediate live data + daemon sync + PTY redraw; hot-reload binary only if updated on disk.
    LiveRefresh,
    /// Unconditional in-place binary hot-reload (`Cmd+Shift+R`).
    ForceBinaryReload,
}

/// Active biome/buddy slot delegating strictly through [`MuxSlotBridge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MuxSlotId {
    HabitatStrip = 0,
}

impl MuxSlotId {
    pub const ALL: [Self; 1] = [Self::HabitatStrip];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HabitatStrip => "status_strip",
        }
    }
}

/// Keyboard panel focus target (`Cmd+ArrowLeft` / `Cmd+ArrowRight`), cleared on mouse click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelFocus {
    LeftRail,
    Center,
    RightPanel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArrowSingleTapUndo {
    RightTab(RightPanelTab),
    LeftFolder(String),
    LeftSession(String),
}

/// Single mutually-exclusive active modal/popover overlay (`A1.1`).
/// Prevents stacked popovers and guarantees at most one overlay owns input at a time.
#[derive(Debug, Clone, PartialEq)]
enum ActiveOverlay {
    None,
    CommandPalette,
    HelperModal,
    SessionPicker,
    BuddyPicker(BuddyPickerTarget),
    LeftRailContextMenu(LeftRailContextMenu),
}

/// Target entity being customized inside the `456px` Buddy Customizer modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuddyPickerTarget {
    Helper,
    Session(String),
}

/// Active tab inside the `456px` Buddy Customizer modal (`23`, `23b`, `23c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BuddyPickerTab {
    #[default]
    Buddy,
    Hat,
    Accessory,
}

/// Severity/role of one log line inside the Master OwO Helper modal (`18-modal-helper-hallway.png`).
/// Disjoint request ID base for Right Panel Contextual Agent turns (`>= 1 << 48`) so
/// `⌘K` Master Helper `/clear` watermarks and late/cancelled replies can never cross-bleed.
const CTX_AGENT_REQUEST_ID_BASE: u64 = 1u64 << 48;

const fn is_ctx_agent_request_id(request_id: u64) -> bool {
    request_id >= CTX_AGENT_REQUEST_ID_BASE
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperLogKind {
    Sys,
    Cmd,
    Ok,
    Err,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperLogLine {
    pub kind: HelperLogKind,
    pub text: String,
}

pub use owo_ctl::helper::HelperAgentRequest;

/// Completed async reply from the background Helper agent runner delivered back into [`BoringShell`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperAgentResponse {
    pub request_id: u64,
    pub agent_label: Option<String>,
    pub reply: Result<String, String>,
}

/// Adapter A live macOS AppKit / `OwoMuxView` window host seam.
pub trait WindowSurfaceSeam {
    fn logical_size(&self) -> (u32, u32);
    fn backing_scale(&self) -> f64;
    fn present_scene(&mut self, scene: &RenderScene) -> Result<(), RenderError>;
}

/// Summary returned by [`BoringShell::inject_batch`].
#[derive(Debug, Clone, PartialEq)]
pub struct ShellInjectOutcome {
    pub dispatched: Vec<DispatchedInput>,
    pub end_clock_ms: u64,
    pub focused_id: Option<String>,
    pub monitor_overlay: MonitorOverlay,
    pub settings_open: bool,
    pub command_palette_open: bool,
    pub helper_modal_open: bool,
    pub session_picker_open: bool,
    pub buddy_picker_open: bool,
    pub ticket_modal_open: bool,
    pub auth_popover_open: bool,
    pub right_panel_open: bool,
    pub hold_delete_triggered: bool,
}

#[derive(Debug, Clone)]
struct CommandPaletteItem {
    id: String,
    label: String,
    category: &'static str,
    shortcut: &'static str,
    icon: PxIcon,
}

#[derive(Debug, Clone, Copy)]
struct CoreSessionTemplate {
    id: &'static str,
    name: &'static str,
    folder: &'static str,
    host: &'static str,
    workspace: &'static str,
    agent_type: &'static str,
    icon: PxIcon,
    buddy_id: &'static str,
    default_ctx: Option<u8>,
}

/// Strictly the 6 Core v2 sessions (`19-modal-session-picker.png`, zero parked plugin studios).
const CORE_V2_SESSIONS: [CoreSessionTemplate; 6] = [
    CoreSessionTemplate {
        id: "mux-dev",
        name: "owo-mux",
        folder: "OwO",
        host: "mbp",
        workspace: "owo-core-v2",
        agent_type: "claude",
        icon: PxIcon::Terminal,
        buddy_id: "neko",
        default_ctx: Some(34),
    },
    CoreSessionTemplate {
        id: "prod-api",
        name: "prod-api",
        folder: "Remote",
        host: "aws-ssm",
        workspace: "prod-api",
        agent_type: "agy",
        icon: PxIcon::Terminal,
        buddy_id: "spark",
        default_ctx: Some(52),
    },
    CoreSessionTemplate {
        id: "mini-shell",
        name: "mini-shell",
        folder: "OwO",
        host: "mini",
        workspace: "owo-mux",
        agent_type: "shell",
        icon: PxIcon::Terminal,
        buddy_id: "pip",
        default_ctx: None,
    },
    CoreSessionTemplate {
        id: "hw-lab",
        name: "owo-hardware",
        folder: "OwO",
        host: "mbp",
        workspace: "hw-studio",
        agent_type: "codex",
        icon: PxIcon::Hardware,
        buddy_id: "owo_bot",
        default_ctx: Some(19),
    },
    CoreSessionTemplate {
        id: "owo-speak",
        name: "owo-speak",
        folder: "OwO",
        host: "mini",
        workspace: "speak-local",
        agent_type: "claude",
        icon: PxIcon::Mic,
        buddy_id: "moth",
        default_ctx: Some(12),
    },
    CoreSessionTemplate {
        id: "owo-macros",
        name: "owo-macros",
        folder: "OwO",
        host: "mbp",
        workspace: "macros-v2",
        agent_type: "shell",
        icon: PxIcon::Macros,
        buddy_id: "wisp",
        default_ctx: None,
    },
];

/// Live-mode local shell session templates (`OwO-Workshop/owo-core-v2#95`, zero fake hosts,
/// zero SSH/credential file reads per `RULE-036`).
#[derive(Debug, Clone, Copy)]
struct LiveSessionTemplate {
    id: &'static str,
    name: &'static str,
    icon: PxIcon,
}

const LIVE_SESSION_TEMPLATES: [LiveSessionTemplate; 1] = [LiveSessionTemplate {
    id: "live-local-cwd",
    name: "Local Shell (zsh)",
    icon: PxIcon::Terminal,
}];

const PANEL_SCROLL_PX_PER_LINE: f64 = 24.0;

#[derive(Debug, Clone, PartialEq, Eq)]
enum LeftRailContextTarget {
    Session(String),
    Folder(String),
    EmptyRail,
}

#[derive(Debug, Clone, PartialEq)]
struct LeftRailContextMenu {
    target: LeftRailContextTarget,
    anchor_x: f64,
    anchor_y: f64,
}

#[derive(Debug, Clone)]
enum ContextMenuAction {
    RenameSession(String),
    CustomizeBuddy(String),
    MoveSessionToFolder { session_id: String, folder: String },
    UngroupSession(String),
    CloseSession(String),
    NewSessionInFolder(String),
    ToggleFolderCollapsed(String),
    RenameFolder(String),
    DeleteFolder(String),
    NewAgent,
    NewFolder,
    OpenStudio(String),
}

#[derive(Debug, Clone)]
struct ContextMenuItem {
    id: String,
    label: String,
    danger: bool,
    separator_before: bool,
    action: ContextMenuAction,
}

#[inline]
fn point_in_v16_rect(r: [f64; 4], x: f64, y: f64) -> bool {
    x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresetDraftField {
    Name,
    Command,
    WorkspacePath,
    WorkspacePrefix,
    Setup,
}

fn infer_agent_kind(registry: &AgentRegistry, command: &str, args: &[String]) -> String {
    if let Some(matched) = registry.match_process(command, args, None) {
        return matched.id.clone();
    }
    let cmd_stem = Path::new(command)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(command)
        .to_ascii_lowercase();
    if let Some(found) = registry.get(&cmd_stem) {
        return found.id.clone();
    }
    "shell".to_owned()
}

fn slugify_preset_id_avoiding_agents(
    name: &str,
    existing: &[CustomSessionPreset],
    registry: &AgentRegistry,
) -> String {
    let base = slugify_preset_id(name, existing);
    let collides_with_agent = |candidate: &str| {
        !is_builtin_preset_id(candidate) && registry.list().iter().any(|m| m.id == candidate)
    };
    if !collides_with_agent(&base) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}-{n}");
        if !existing.iter().any(|p| p.id == candidate)
            && !is_builtin_preset_id(&candidate)
            && !collides_with_agent(&candidate)
        {
            return candidate;
        }
        n += 1;
    }
}

#[derive(Debug, Clone)]
struct PresetCreatorDraft {
    original: Option<CustomSessionPreset>,
    name: TextEditor,
    command_line: TextEditor,
    icon: Option<String>,
    /// `0` = Current, `1` = New Folder, `2` = Fixed Path.
    ws_mode_idx: u8,
    ws_path: TextEditor,
    ws_prefix: TextEditor,
    setup: TextEditor,
    set_as_default: bool,
    focused: PresetDraftField,
    error: Option<String>,
}

impl PresetCreatorDraft {
    fn edit(preset: &CustomSessionPreset, is_default: bool) -> Self {
        let mut draft = Self::new(&preset.name);
        draft.name.set_text(&preset.name);
        draft.name.select_all();
        draft.original = Some(preset.clone());
        draft.icon = preset.icon.clone();
        draft.command_line.set_text(
            std::iter::once(&preset.command)
                .chain(&preset.args)
                .map(|word| crate::session_presets::shell_single_quote(word))
                .collect::<Vec<_>>()
                .join(" "),
        );
        draft.setup.set_text(preset.setup_commands.join("\n"));
        draft.set_as_default = is_default;
        match &preset.workspace_mode {
            SessionWorkspaceMode::Current => {}
            SessionWorkspaceMode::FixedPath(path) => {
                draft.ws_mode_idx = 2;
                draft.ws_path.set_text(path);
            }
            SessionWorkspaceMode::NewFolder { parent_dir, prefix } => {
                draft.ws_mode_idx = 1;
                draft.ws_path.set_text(parent_dir);
                draft.ws_prefix.set_text(prefix);
            }
        }
        draft
    }

    fn new(initial_name: &str) -> Self {
        let mut name = TextEditor::new();
        if !initial_name.trim().is_empty() {
            name.insert_str(initial_name.trim());
        }
        let mut command_line = TextEditor::new();
        command_line.insert_str("zsh");
        let mut ws_path = TextEditor::new();
        ws_path.insert_str("~/Documents/workspace");
        let mut ws_prefix = TextEditor::new();
        ws_prefix.insert_str("workspace");
        Self {
            original: None,
            name,
            command_line,
            icon: None,
            ws_mode_idx: 0,
            ws_path,
            ws_prefix,
            setup: TextEditor::new(),
            set_as_default: false,
            focused: PresetDraftField::Name,
            error: None,
        }
    }

    fn effective_icon(&self) -> &str {
        self.icon.as_deref().unwrap_or("terminal")
    }

    const fn active_editor(&self) -> &TextEditor {
        match self.focused {
            PresetDraftField::Name => &self.name,
            PresetDraftField::Command => &self.command_line,
            PresetDraftField::WorkspacePath => &self.ws_path,
            PresetDraftField::WorkspacePrefix => &self.ws_prefix,
            PresetDraftField::Setup => &self.setup,
        }
    }

    fn active_editor_mut(&mut self) -> &mut TextEditor {
        match self.focused {
            PresetDraftField::Name => &mut self.name,
            PresetDraftField::Command => &mut self.command_line,
            PresetDraftField::WorkspacePath => &mut self.ws_path,
            PresetDraftField::WorkspacePrefix => &mut self.ws_prefix,
            PresetDraftField::Setup => &mut self.setup,
        }
    }

    fn visible_fields(&self) -> Vec<PresetDraftField> {
        match self.ws_mode_idx {
            1 => vec![
                PresetDraftField::Name,
                PresetDraftField::Command,
                PresetDraftField::WorkspacePath,
                PresetDraftField::WorkspacePrefix,
                PresetDraftField::Setup,
            ],
            2 => vec![
                PresetDraftField::Name,
                PresetDraftField::Command,
                PresetDraftField::WorkspacePath,
                PresetDraftField::Setup,
            ],
            _ => vec![
                PresetDraftField::Name,
                PresetDraftField::Command,
                PresetDraftField::Setup,
            ],
        }
    }

    fn step_focus(&mut self, reverse: bool) {
        let fields = self.visible_fields();
        let idx = fields.iter().position(|f| *f == self.focused).unwrap_or(0);
        let next = if reverse {
            (idx + fields.len() - 1) % fields.len()
        } else {
            (idx + 1) % fields.len()
        };
        self.focused = fields[next];
    }

    fn cycle_ws_mode(&mut self) {
        self.ws_mode_idx = (self.ws_mode_idx + 1) % 3;
        let visible = self.visible_fields();
        if !visible.contains(&self.focused) {
            self.focused = PresetDraftField::Command;
        }
    }

    const fn ws_mode_label(&self) -> &'static str {
        match self.ws_mode_idx {
            1 => "New Folder",
            2 => "Fixed Path",
            _ => "Current",
        }
    }

    fn to_preset(
        &self,
        existing: &[CustomSessionPreset],
        agent_registry: &AgentRegistry,
    ) -> Result<CustomSessionPreset, SessionPresetError> {
        let name = self.name.text().trim().to_owned();
        if name.is_empty() {
            return Err(SessionPresetError::InvalidField(
                "preset name cannot be empty".into(),
            ));
        }
        let (command, args) = split_command_args(self.command_line.text())?;
        let agent_kind = if let Some(original) = self
            .original
            .as_ref()
            .filter(|p| p.command == command && p.args == args)
        {
            original.agent_kind.clone()
        } else {
            infer_agent_kind(agent_registry, &command, &args)
        };
        let workspace_mode = match self.ws_mode_idx {
            1 => {
                let raw_prefix = self.ws_prefix.text().trim();
                let prefix = if raw_prefix.is_empty() {
                    sanitize_folder_prefix(&name, &agent_kind)
                } else {
                    raw_prefix.to_owned()
                };
                SessionWorkspaceMode::NewFolder {
                    parent_dir: self.ws_path.text().trim().to_owned(),
                    prefix,
                }
            }
            2 => SessionWorkspaceMode::FixedPath(self.ws_path.text().trim().to_owned()),
            _ => SessionWorkspaceMode::Current,
        };
        let setup_raw = self.setup.text().trim();
        let setup_commands = if let Some(original) = self
            .original
            .as_ref()
            .filter(|p| p.setup_commands.join("\n") == self.setup.text())
        {
            original.setup_commands.clone()
        } else if setup_raw.is_empty() {
            Vec::new()
        } else {
            setup_raw
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let id = if let Some(original) = &self.original {
            if !existing.contains(original) {
                return Err(SessionPresetError::InvalidField(
                    "Preset changed. Cancel and reopen to edit the latest version.".into(),
                ));
            }
            original.id.clone()
        } else {
            slugify_preset_id_avoiding_agents(&name, existing, agent_registry)
        };
        let preset = CustomSessionPreset {
            id,
            name,
            agent_kind,
            icon: self.icon.clone(),
            workspace_mode,
            setup_commands,
            command,
            args,
            auth_providers: self
                .original
                .as_ref()
                .map(|o| o.auth_providers.clone())
                .unwrap_or_default(),
        };
        preset.validate()?;
        Ok(preset)
    }
}

// Only pure, isolated shell fixtures lack a broker. Live windows wait for Control.
#[derive(Default)]
pub(crate) enum SessionControl {
    #[default]
    Fixture,
    AutoRepeat,
    Offline,
    Connected(std::sync::mpsc::SyncSender<(u64, SessionIntent)>),
}

pub(crate) enum SessionIntent {
    Next,
    Previous,
    Select(String),
    PromptJump {
        direction: PromptJumpDirection,
        session: Option<String>,
    },
    SelectOutput {
        row: Option<usize>,
        session: Option<String>,
    },
}

/// Lightweight per-session in-band VT OSC metadata (`OSC 7501`, `OSC 9;4`, `OSC 7577`)
/// tracked orthogonally from explicit `ptyd.telemetry` so legacy Layer A/B fallback remains
/// intact when only in-band VT status/progress/resume is present.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionVtTelemetry {
    pub attention_kind: Option<OscProgramStatusKind>,
    pub attention_message: Option<String>,
    pub progress: Option<u8>,
    pub resume_id: Option<String>,
}

impl SessionVtTelemetry {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.attention_kind.is_none()
            && self.attention_message.is_none()
            && self.progress.is_none()
            && self.resume_id.is_none()
    }
}

/// Maps an explicit `OSC 7501` / `ptyd.telemetry` status into a left-rail [`SessionStatus`].
/// Returns `None` for [`OscProgramStatusState::Clear`] so callers fall back to live PTY activity.
pub(crate) const fn explicit_status_to_session_status(
    state: OscProgramStatusState,
) -> Option<SessionStatus> {
    match state {
        OscProgramStatusState::Working => Some(SessionStatus::Running),
        OscProgramStatusState::Blocked => Some(SessionStatus::NeedsAttention),
        OscProgramStatusState::Error => Some(SessionStatus::Error),
        OscProgramStatusState::Idle | OscProgramStatusState::Done => Some(SessionStatus::Idle),
        OscProgramStatusState::Clear => None,
    }
}

/// Formats truthful, sanitized tooltip lines for a hovered left-rail session card using explicit
/// `ptyd.telemetry` and/or in-band VT `OSC 7501`/`9;4` metadata. Returns an empty `Vec` when no
/// telemetry fields are present so plain shells never render an empty tooltip.
#[must_use]
pub fn format_session_telemetry_tooltip_lines(
    session: &SessionItem,
    explicit: Option<&SessionTelemetry>,
    vt_meta: Option<&SessionVtTelemetry>,
) -> Vec<String> {
    let model = explicit
        .and_then(|t| t.model.as_deref())
        .map(|m| sanitize_telemetry_display(m, 44))
        .filter(|m| !m.is_empty());
    let ctx_pct = explicit
        .and_then(SessionTelemetry::effective_ctx_pct)
        .or_else(|| explicit.is_none().then_some(session.ctx_pct).flatten());
    let cost = explicit.and_then(|t| t.cost_usd).and_then(format_cost_usd);
    let tokens = explicit
        .and_then(|t| t.tokens.as_ref())
        .and_then(format_token_breakdown);
    let progress = vt_meta
        .and_then(|v| v.progress)
        .or_else(|| explicit.and_then(|t| t.progress));
    let attention_kind = vt_meta
        .and_then(|v| v.attention_kind)
        .or_else(|| explicit.and_then(|t| t.attention_kind))
        .and_then(format_attention_kind);
    let attention_msg = vt_meta
        .and_then(|v| v.attention_message.as_deref())
        .or_else(|| explicit.and_then(|t| t.attention_message.as_deref()))
        .map(|m| sanitize_telemetry_display(m, 56))
        .filter(|m| !m.is_empty());

    let has_any_value = model.is_some()
        || ctx_pct.is_some()
        || cost.is_some()
        || tokens.is_some()
        || progress.is_some()
        || attention_kind.is_some()
        || attention_msg.is_some();
    if !has_any_value || (explicit.is_none() && vt_meta.is_none()) {
        return Vec::new();
    }

    let mut lines = Vec::with_capacity(3);
    let agent_tag = explicit
        .and_then(|t| t.agent.as_deref())
        .map(normalize_agent_slug)
        .filter(|s| s != "shell")
        .unwrap_or_else(|| normalize_agent_slug(&session.agent_type));
    let title_head = if agent_tag != "shell" {
        agent_tag.to_ascii_uppercase()
    } else {
        sanitize_telemetry_display(&session.name, 24)
    };
    let header = match model {
        Some(m) if !title_head.is_empty() => format!("{title_head} · {m}"),
        Some(m) => m,
        None => title_head,
    };
    if !header.is_empty() {
        lines.push(header);
    }

    let mut metrics = Vec::with_capacity(3);
    if let Some(pct) = ctx_pct {
        metrics.push(format!("CTX {}%", pct.min(100)));
    }
    if let Some(c) = cost {
        metrics.push(c);
    }
    if let Some(tok) = tokens {
        metrics.push(tok);
    }
    if !metrics.is_empty() {
        lines.push(metrics.join(" · "));
    }

    let mut status_parts = Vec::with_capacity(2);
    if let Some(p) = progress {
        status_parts.push(format!("progress {}%", p.min(100)));
    }
    match (attention_kind, attention_msg) {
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

/// Native macOS cursor shape resolved from current shell/terminal hover state (`#350`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MuxCursorKind {
    #[default]
    Arrow,
    IBeam,
    PointingHand,
}

/// Hub and `owo-ptyd` connection/bootstrap status surfaced when the live terminal buffer is empty.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TerminalBootstrapStatus {
    pub hub_connected: bool,
    pub ptyd_available: bool,
    pub last_ptyd_error: Option<String>,
}

fn concise_terminal_error(raw: &str) -> String {
    const MAX_CHARS: usize = 80;
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

/// Config undo intent triggered from the Unified Settings bar (`owod` `config.undo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigUndoAction {
    UndoLast { key: String },
}

/// Coordinator-owned effect buffers. [`BoringShell`] writes intents here; [`crate::mux_controller::MuxController`] drains them into typed [`crate::mux_controller::MuxEffects`].
#[derive(Debug, Default)]
pub(crate) struct MuxOutbox {
    pub(crate) helper_agent_requests: Vec<HelperAgentRequest>,
    pub(crate) helper_approval_actions: Vec<HelperApprovalAction>,
    pub(crate) hyperlink_open: Option<crate::terminal_link::Activation>,
    pub(crate) clipboard_copy: Option<String>,
    pub(crate) arrow_undo: Option<(String, ArrowSingleTapUndo, u64)>,
    pub(crate) cmd_n_deadline: Option<u64>,
    pub(crate) pty_actions: Vec<PtyShellAction>,
    pub(crate) auth_actions: Vec<AuthShellAction>,
    pub(crate) buddy_actions: Vec<BuddyShellAction>,
    pub(crate) monitor_actions: Vec<crate::monitor_wire::MonitorAction>,
    pub(crate) speak_actions: Vec<SpeakShellAction>,
    pub(crate) config_undo_actions: Vec<ConfigUndoAction>,
    pub(crate) mux_buddy_events: Vec<MuxBuddyEvent>,
    pub(crate) refresh: Option<RefreshRequest>,
    pub(crate) workspace_restore: Option<PersistedMuxWorkspace>,
    pub(crate) external_activate_pid: Option<u32>,
}

/// Variant `#16` Metal Shell state machine and pure scene builder.
pub struct BoringShell {
    pack_store: DisplayPackStore,
    last_pack_owo_home: Option<PathBuf>,
    buddy_enabled: bool,
    active_biome_id: String,
    active_color_scheme: String,
    active_custom_palette: Option<Value>,
    buddy_sheet: Option<AtlasSpriteSheet>,
    top_bar: TopBarState,
    left_rail: LeftRailState,
    workspace: TerminalWorkspace,
    right_panel: RightPanelState,
    monitor_wire: MonitorWireState,
    settings: SettingsViewState,
    pub(crate) screensaver_control_tx: Option<std::sync::mpsc::Sender<Value>>,
    screensaver_phase: crate::screensaver::ScreensaverPhase,
    screensaver_roam: crate::screensaver_roam::ScreensaverRoamState,
    habitat_has_shm_quad: bool,
    last_pty_output_ms: Option<u64>,
    active_overlay: ActiveOverlay,
    command_palette_query: String,
    command_palette_selected_idx: usize,
    command_palette_scroll: usize,
    helper_lines: Vec<HelperLogLine>,
    helper_editor: TextEditor,
    helper_selecting: bool,
    helper_walk_x: f64,
    helper_target_x: f64,
    helper_walk_hop_y: f64,
    helper_facing_right: bool,
    helper_named_anim: Option<(String, u64)>,
    helper_focused_chip: Option<usize>,
    helper_brain_selection: HelperBrainSelection,
    helper_brain_selection_dirty: bool,
    helper_agent_badge: Option<String>,
    helper_thinking_request_id: Option<u64>,
    next_helper_request_id: u64,
    helper_cleared_through_request_id: u64,
    effect_outbox: Arc<Mutex<MuxOutbox>>,
    helper_pending_approval: Option<HelperPendingApproval>,
    helper_approval_selected_idx: usize,
    helper_approval_input: TextEditor,
    helper_approval_submitting_id: Option<String>,
    terminal_mouse_button_down: Option<TerminalMouseButton>,
    last_terminal_mouse_cell: Option<(u16, u16)>,
    synced_pty_dims: HashMap<String, (u16, u16)>,
    link_press: Option<crate::terminal_link::Activation>,
    output_select_press: bool,
    last_hit_rects: Vec<LayoutRect>,
    last_hit_rects_fingerprint: Option<u64>,
    hit_rect_rebuilds: u64,
    session_picker_idx: usize,
    session_picker_agent_id: String,
    session_picker_name_editor: TextEditor,
    session_picker_name_selecting: bool,
    session_picker_preset_creator: Option<PresetCreatorDraft>,
    default_session_preset: Option<String>,
    custom_session_presets: Vec<CustomSessionPreset>,
    agent_registry: AgentRegistry,
    live_remote_hosts: Vec<LiveRemoteHostSlot>,
    live_plugin_slots: Vec<LivePluginSlot>,
    buddy_picker_tab: BuddyPickerTab,
    buddy_picker_idx: usize,
    focused_id: Option<String>,
    focused_panel: Option<PanelFocus>,
    hovered_id: Option<String>,
    window_active: bool,
    allow_inactive_scroll: bool,
    modal_scroll_accum: f64,
    shift_held: bool,
    alt_held: bool,
    ctrl_held: bool,
    file_drag_hover: bool,
    last_viewport: (u32, u32),
    last_scale: f64,
    last_cursor_activity_ms: u64,
    terminal_font_family_cache: String,
    terminal_font_size_cache: f64,
    hold_delete_triggered: bool,
    active_hold_delete: Option<ActiveHoldDelete>,
    click_bounces: Vec<ClickBounce>,
    drag_origin: Option<(String, f64, f64)>,
    drag_cursor: Option<(f64, f64)>,
    anim_boot_seed: u64,
    anim_dirty: bool,
    wire_scrub_dragging: bool,
    seeded_demo_terminal: bool,
    live_workspace: bool,
    local_hostname: String,
    home_dir: Option<PathBuf>,
    env_username: Option<String>,
    workspace_root_cwd: PathBuf,
    session_ledger: SessionLedger,
    provider_quotas: HashMap<String, ProviderQuotaReading>,
    authoritative_quota_providers: HashSet<String>,
    last_tap: Option<(String, Vec<String>, u64)>,
    last_arrow_tap: Option<(String, bool, u64)>,
    keycap_flash_until_ms: Option<u64>,
    keycap_tap_until_ms: Option<u64>,
    last_click_tap: Option<(String, u64)>,
    live_pty_enabled: bool,
    broadcast_input: String,
    last_mux_buddy_event: Option<(String, String, u64)>,
    last_shell_now_ms: u64,
    last_prop_click: Option<(HabitatPropSide, u64)>,
    session_selection_initialized: bool,
    pub(crate) session_control: SessionControl,
    live_ptyd_folders: Option<Vec<LivePtyFolderMeta>>,
    terminal_status: TerminalBootstrapStatus,
    habitat_slot: Box<dyn MuxSlotBridge>,
    surfaces: crate::surface_registry::SurfaceRegistry,
    print_ctx_agents: BTreeMap<String, ContextualAgentState>,
    ctx_agent_selecting: bool,
    ctx_agent_request_ids: HashMap<u64, String>,
    buddy_ctx_agent: ContextualAgentState,
    context_agent_pref: String,
    context_agent_effort: String,
    contextual_ensure_keys: HashSet<String>,
    contextual_pty_by_key: BTreeMap<String, String>,
}

impl Default for BoringShell {
    fn default() -> Self {
        Self::new()
    }
}

impl BoringShell {
    fn lock_outbox(&self) -> MutexGuard<'_, MuxOutbox> {
        self.effect_outbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Rebinds this shell onto the coordinator-owned outbox, preserving queued intents.
    pub(crate) fn bind_effect_outbox(&mut self, outbox: Arc<Mutex<MuxOutbox>>) {
        if Arc::ptr_eq(&self.effect_outbox, &outbox) {
            return;
        }
        {
            let mut src = self.lock_outbox();
            let mut dst = outbox.lock().unwrap_or_else(PoisonError::into_inner);
            dst.helper_agent_requests
                .append(&mut src.helper_agent_requests);
            dst.helper_approval_actions
                .append(&mut src.helper_approval_actions);
            if dst.hyperlink_open.is_none() {
                dst.hyperlink_open = src.hyperlink_open.take();
            }
            if dst.clipboard_copy.is_none() {
                dst.clipboard_copy = src.clipboard_copy.take();
            }
            if dst.arrow_undo.is_none() {
                dst.arrow_undo = src.arrow_undo.take();
            }
            if dst.cmd_n_deadline.is_none() {
                dst.cmd_n_deadline = src.cmd_n_deadline.take();
            }
            dst.pty_actions.append(&mut src.pty_actions);
            dst.auth_actions.append(&mut src.auth_actions);
            dst.buddy_actions.append(&mut src.buddy_actions);
            dst.monitor_actions.append(&mut src.monitor_actions);
            dst.speak_actions.append(&mut src.speak_actions);
            dst.config_undo_actions.append(&mut src.config_undo_actions);
            dst.mux_buddy_events.append(&mut src.mux_buddy_events);
            if dst.refresh.is_none() {
                dst.refresh = src.refresh.take();
            }
            if dst.workspace_restore.is_none() {
                dst.workspace_restore = src.workspace_restore.take();
            }
            if dst.external_activate_pid.is_none() {
                dst.external_activate_pid = src.external_activate_pid.take();
            }
        }
        self.effect_outbox = outbox;
    }

    /// Boots into 100% Boring Variant `#16` (`clean-studio` / `slate-dark`, `0` Fun assets),
    /// seeded with baseline integration test folders (`OwO` + `Lab`).
    #[must_use]
    pub fn new() -> Self {
        Self::from_left_rail(LeftRailState::default_seeded(), false)
    }

    /// Boots Variant `#16` with the full 6-session showcase layout (`01-fun-ancient-temple.png` /
    /// `02-boring-slate-dark.png`: `OWO` 5 sessions + `REMOTE` `prod-api` DISCONNECTED) and rich
    /// seeded terminal + 6-gauge telemetry for live UX & `--headless-capture`.
    #[must_use]
    pub fn with_v16_demo_workspace() -> Self {
        Self::from_left_rail(LeftRailState::with_v16_demo_sessions(), true)
    }

    /// Boots Variant `#16` into a 100% real dogfooding workspace (`OwO-Workshop/owo-core-v2#95`,
    /// Pillar 6 Truthful Omission) with ZERO placeholder sessions, terminal lines, agent gauges,
    /// tickets, dictations, files, auth providers, or synthetic wire frames.
    #[must_use]
    pub fn with_v16_live_workspace(cwd: Option<PathBuf>, hostname: Option<String>) -> Self {
        let root_cwd =
            resolve_live_workspace_cwd(cwd, std::env::current_dir().ok(), user_home_dir());
        let host = hostname
            .map(|h| h.trim().to_owned())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(local_hostname);
        let home_dir = user_home_dir();
        let env_user = current_env_username();
        let ws_name = session_workspace_label_for_cwd(&root_cwd, home_dir.as_deref());
        let initial_title = fallback_session_label_for_cwd(
            Some(&root_cwd),
            "shell",
            home_dir.as_deref(),
            env_user.as_deref(),
        );
        let left_rail = LeftRailState::live_local(&initial_title, &host, &ws_name);
        let active_id = left_rail.active_session_id().to_owned();
        let mut workspace = TerminalWorkspace::new(active_id.clone(), true);
        {
            let terminal = workspace.active_session_mut();
            terminal.set_session_name(initial_title);
            terminal.set_show_agent_gauges(false);
            terminal.set_telemetry(TelemetryStripData {
                ctx_pct: None,
                five_h_pct: None,
                seven_d_pct: None,
                pace_delta_pct: None,
                cpu_pct: 0,
                ram_pct: 0,
                ssd_pct: 0,
                link_offline: false,
            });
        }
        let mut session_ledger = SessionLedger::new();
        let _ = session_ledger.mark_tracked(&active_id);
        let _ = session_ledger.seed_cwd(&active_id, root_cwd.clone());
        let mut monitor_wire = MonitorWireState::new_live();
        monitor_wire.set_live_scm_info(Some(active_id), None, false);

        Self {
            pack_store: DisplayPackStore::new(),
            last_pack_owo_home: None,
            buddy_enabled: true,
            active_biome_id: DEFAULT_BIOME.to_owned(),
            active_color_scheme: crate::palette::DEFAULT_COLOR_SCHEME.to_owned(),
            active_custom_palette: None,
            buddy_sheet: None,
            top_bar: TopBarState::empty_live(),
            left_rail,
            workspace,
            right_panel: RightPanelState::empty_live(),
            monitor_wire,
            settings: SettingsViewState::with_core_defaults(),
            screensaver_control_tx: None,
            screensaver_phase: crate::screensaver::ScreensaverPhase::Inactive,
            screensaver_roam: crate::screensaver_roam::ScreensaverRoamState::new(),
            habitat_has_shm_quad: false,
            last_pty_output_ms: None,
            active_overlay: ActiveOverlay::None,
            command_palette_query: String::new(),
            command_palette_selected_idx: 0,
            command_palette_scroll: 0,
            helper_lines: vec![HelperLogLine {
                kind: HelperLogKind::Sys,
                text: "OwO Helper v2 | live workspace | type /status or /help".into(),
            }],
            helper_editor: TextEditor::new(),
            helper_selecting: false,
            helper_walk_x: 0.78,
            helper_target_x: 0.78,
            helper_walk_hop_y: 0.0,
            helper_facing_right: false,
            helper_named_anim: None,
            helper_focused_chip: None,
            helper_brain_selection: HelperBrainSelection::Auto,
            helper_brain_selection_dirty: false,
            helper_agent_badge: None,
            helper_thinking_request_id: None,
            next_helper_request_id: 1,
            helper_cleared_through_request_id: 0,
            effect_outbox: Arc::new(Mutex::new(MuxOutbox::default())),
            helper_pending_approval: None,
            helper_approval_selected_idx: 0,
            helper_approval_input: TextEditor::new(),
            helper_approval_submitting_id: None,
            terminal_mouse_button_down: None,
            last_terminal_mouse_cell: None,
            synced_pty_dims: HashMap::new(),
            link_press: None,
            output_select_press: false,
            last_hit_rects: Vec::new(),
            last_hit_rects_fingerprint: None,
            hit_rect_rebuilds: 0,
            session_picker_idx: 0,
            session_picker_agent_id: "shell".to_owned(),
            session_picker_name_editor: TextEditor::new(),
            session_picker_name_selecting: false,
            session_picker_preset_creator: None,
            default_session_preset: None,
            custom_session_presets: Vec::new(),
            agent_registry: AgentRegistry::with_builtins(),
            live_remote_hosts: Vec::new(),
            live_plugin_slots: Vec::new(),
            buddy_picker_tab: BuddyPickerTab::Buddy,
            buddy_picker_idx: 0,
            focused_id: Some("terminal_viewport".into()),
            focused_panel: None,
            hovered_id: None,
            window_active: true,
            allow_inactive_scroll: false,
            modal_scroll_accum: 0.0,
            shift_held: false,
            alt_held: false,
            ctrl_held: false,
            file_drag_hover: false,
            last_viewport: (DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT),
            last_scale: DEFAULT_CAPTURE_SCALE,
            last_cursor_activity_ms: 0,
            terminal_font_family_cache: DEFAULT_TERMINAL_FONT_FAMILY.to_owned(),
            terminal_font_size_cache: DEFAULT_TERMINAL_FONT_SIZE,
            hold_delete_triggered: false,
            active_hold_delete: None,
            click_bounces: Vec::new(),
            drag_origin: None,
            drag_cursor: None,
            anim_boot_seed: 0,
            anim_dirty: false,
            wire_scrub_dragging: false,
            seeded_demo_terminal: false,
            live_workspace: true,
            local_hostname: host,
            home_dir,
            env_username: env_user,
            workspace_root_cwd: root_cwd,
            session_ledger,
            provider_quotas: HashMap::new(),
            authoritative_quota_providers: HashSet::new(),
            last_tap: None,
            last_arrow_tap: None,
            keycap_flash_until_ms: None,
            keycap_tap_until_ms: None,
            last_click_tap: None,
            live_pty_enabled: true,
            broadcast_input: String::new(),
            last_mux_buddy_event: None,
            last_shell_now_ms: 0,
            last_prop_click: None,
            session_selection_initialized: false,
            session_control: SessionControl::Fixture,
            live_ptyd_folders: None,
            terminal_status: TerminalBootstrapStatus::default(),
            habitat_slot: Box::new(BoringSlotBridge),
            surfaces: crate::surface_registry::SurfaceRegistry::new(),
            print_ctx_agents: BTreeMap::new(),
            ctx_agent_selecting: false,
            ctx_agent_request_ids: HashMap::new(),
            buddy_ctx_agent: ContextualAgentState::for_buddy("Workspace"),
            context_agent_pref: "auto".to_owned(),
            context_agent_effort: "low".to_owned(),
            contextual_ensure_keys: HashSet::new(),
            contextual_pty_by_key: BTreeMap::new(),
        }
    }

    fn from_left_rail(left_rail: LeftRailState, seed_demo_terminal: bool) -> Self {
        let active_id = left_rail.active_session_id().to_owned();
        let active_name = left_rail
            .active_session()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| active_id.clone());
        let mut workspace = TerminalWorkspace::new(active_id, false);
        {
            let terminal = workspace.active_session_mut();
            terminal.set_session_name(active_name);
            if seed_demo_terminal {
                let (cols, rows) =
                    terminal_grid_for_viewport(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, true);
                let _ = terminal.resize(cols, rows);
                terminal.feed_bytes(V16_DEMO_TERMINAL_BYTES);
                terminal.set_telemetry(TelemetryStripData {
                    ctx_pct: Some(34),
                    five_h_pct: Some(28),
                    seven_d_pct: Some(46),
                    pace_delta_pct: None,
                    cpu_pct: 18,
                    ram_pct: 44,
                    ssd_pct: 62,
                    link_offline: false,
                });
            }
        }
        let mut session_ledger = SessionLedger::new();
        for sess in left_rail.sessions() {
            let _ = session_ledger.mark_tracked(&sess.id);
        }
        Self {
            pack_store: DisplayPackStore::new(),
            last_pack_owo_home: None,
            buddy_enabled: true,
            active_biome_id: DEFAULT_BIOME.to_owned(),
            active_color_scheme: crate::palette::DEFAULT_COLOR_SCHEME.to_owned(),
            active_custom_palette: None,
            buddy_sheet: None,
            top_bar: TopBarState::default_boring(),
            left_rail,
            workspace,
            right_panel: RightPanelState::default_seeded(),
            monitor_wire: MonitorWireState::new(),
            settings: SettingsViewState::with_core_defaults(),
            screensaver_control_tx: None,
            screensaver_phase: crate::screensaver::ScreensaverPhase::Inactive,
            screensaver_roam: crate::screensaver_roam::ScreensaverRoamState::new(),
            habitat_has_shm_quad: false,
            last_pty_output_ms: None,
            active_overlay: ActiveOverlay::None,
            command_palette_query: String::new(),
            command_palette_selected_idx: 0,
            command_palette_scroll: 0,
            helper_lines: vec![HelperLogLine {
                kind: HelperLogKind::Sys,
                text: "OwO Helper v2 | 0xProto online | type /help".into(),
            }],
            helper_editor: TextEditor::new(),
            helper_selecting: false,
            helper_walk_x: 0.78,
            helper_target_x: 0.78,
            helper_walk_hop_y: 0.0,
            helper_facing_right: false,
            helper_named_anim: None,
            helper_focused_chip: None,
            helper_brain_selection: HelperBrainSelection::Auto,
            helper_brain_selection_dirty: false,
            helper_agent_badge: None,
            helper_thinking_request_id: None,
            next_helper_request_id: 1,
            helper_cleared_through_request_id: 0,
            effect_outbox: Arc::new(Mutex::new(MuxOutbox::default())),
            helper_pending_approval: None,
            helper_approval_selected_idx: 0,
            helper_approval_input: TextEditor::new(),
            helper_approval_submitting_id: None,
            terminal_mouse_button_down: None,
            last_terminal_mouse_cell: None,
            synced_pty_dims: HashMap::new(),
            link_press: None,
            output_select_press: false,
            last_hit_rects: Vec::new(),
            last_hit_rects_fingerprint: None,
            hit_rect_rebuilds: 0,
            session_picker_idx: 0,
            session_picker_agent_id: "shell".to_owned(),
            session_picker_name_editor: TextEditor::new(),
            session_picker_name_selecting: false,
            session_picker_preset_creator: None,
            default_session_preset: None,
            custom_session_presets: Vec::new(),
            agent_registry: AgentRegistry::with_builtins(),
            live_remote_hosts: Vec::new(),
            live_plugin_slots: Vec::new(),
            buddy_picker_tab: BuddyPickerTab::Buddy,
            buddy_picker_idx: 0,
            focused_id: Some("terminal_viewport".into()),
            focused_panel: None,
            hovered_id: None,
            window_active: true,
            allow_inactive_scroll: false,
            modal_scroll_accum: 0.0,
            shift_held: false,
            alt_held: false,
            ctrl_held: false,
            file_drag_hover: false,
            last_viewport: (DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT),
            last_scale: DEFAULT_CAPTURE_SCALE,
            last_cursor_activity_ms: 0,
            terminal_font_family_cache: DEFAULT_TERMINAL_FONT_FAMILY.to_owned(),
            terminal_font_size_cache: DEFAULT_TERMINAL_FONT_SIZE,
            hold_delete_triggered: false,
            active_hold_delete: None,
            click_bounces: Vec::new(),
            drag_origin: None,
            drag_cursor: None,
            anim_boot_seed: 0,
            anim_dirty: false,
            wire_scrub_dragging: false,
            seeded_demo_terminal: seed_demo_terminal,
            live_workspace: false,
            local_hostname: "mbp".to_owned(),
            home_dir: user_home_dir(),
            env_username: current_env_username(),
            workspace_root_cwd: PathBuf::from("."),
            session_ledger,
            provider_quotas: HashMap::new(),
            authoritative_quota_providers: HashSet::new(),
            last_tap: None,
            last_arrow_tap: None,
            keycap_flash_until_ms: None,
            keycap_tap_until_ms: None,
            last_click_tap: None,
            live_pty_enabled: false,
            broadcast_input: String::new(),
            last_mux_buddy_event: None,
            last_shell_now_ms: 0,
            last_prop_click: None,
            session_selection_initialized: false,
            session_control: SessionControl::Fixture,
            live_ptyd_folders: None,
            terminal_status: TerminalBootstrapStatus::default(),
            habitat_slot: Box::new(BoringSlotBridge),
            surfaces: crate::surface_registry::SurfaceRegistry::new(),
            print_ctx_agents: BTreeMap::new(),
            ctx_agent_selecting: false,
            ctx_agent_request_ids: HashMap::new(),
            buddy_ctx_agent: ContextualAgentState::for_buddy("Workspace"),
            context_agent_pref: "auto".to_owned(),
            context_agent_effort: "low".to_owned(),
            contextual_ensure_keys: HashSet::new(),
            contextual_pty_by_key: BTreeMap::new(),
        }
    }

    /// Returns a read-only reference to the contested session CWD/telemetry [`SessionLedger`].
    #[must_use]
    pub const fn session_ledger(&self) -> &SessionLedger {
        &self.session_ledger
    }

    pub(crate) fn session_ledger_mut(&mut self) -> &mut SessionLedger {
        &mut self.session_ledger
    }

    #[cfg(test)]
    pub(crate) fn synced_pty_dims_for(&self, sid: &str) -> Option<(u16, u16)> {
        self.synced_pty_dims.get(sid).copied()
    }

    pub(crate) fn ensure_ledger_tracked(&mut self, session_id: &str) {
        if self.left_rail.sessions().iter().any(|s| s.id == session_id) {
            let _ = self.session_ledger.mark_tracked(session_id);
        }
    }

    fn cleanup_removed_session_state(&mut self, sid: &str) {
        let _ = self.workspace.remove_session(sid);
        self.synced_pty_dims.remove(sid);
        self.session_ledger.remove(sid);
        if let Some(dev_id) = sid.strip_prefix(crate::print_view::PRINT_SESSION_ID_PREFIX) {
            self.print_ctx_agents.remove(dev_id);
            self.ctx_agent_request_ids.retain(|_, dev| dev != dev_id);
            if self
                .right_panel
                .ctx_agent
                .as_ref()
                .is_some_and(|a| a.device_id == dev_id)
            {
                self.right_panel.ctx_agent = None;
                self.clear_ctx_agent_focus();
            }
        }
    }

    /// Rolls back an optimistic local session whose deferred preset creation failed, cleaning up
    /// `left_rail`, `SessionLedger`, `synced_pty_dims`, and parked workspace sessions atomically.
    pub(crate) fn rollback_optimistic_session(&mut self, sid: &str) {
        let was_active = self.left_rail.active_session_id() == sid;
        if self.left_rail.delete_session(sid) {
            self.cleanup_removed_session_state(sid);
            if was_active {
                self.terminal_mut().detach_stream();
            }
            self.sync_terminal_session();
            self.anim_dirty = true;
        }
    }

    /// Re-keys an optimistic local session ID to the authoritative `owo-ptyd` ID while
    /// preserving active focus, cached terminal, synced PTY dimensions, queued PTY actions,
    /// and ledger CWD/telemetry (projecting any merged early explicit/VT telemetry immediately).
    pub fn rekey_session_id(&mut self, old_id: &str, new_id: &str) -> bool {
        if !is_valid_session_id(old_id)
            || !is_valid_session_id(new_id)
            || old_id == new_id
            || self.session_ledger.is_tracked(new_id)
        {
            return false;
        }
        if !self.left_rail.rekey_session_id(old_id, new_id) {
            return false;
        }
        let _ = self.session_ledger.mark_tracked(old_id);
        let _ = self.session_ledger.rekey(old_id, new_id);
        let _ = self.workspace.rekey_session(old_id, new_id);
        if let Some(dims) = self.synced_pty_dims.remove(old_id) {
            self.synced_pty_dims.insert(new_id.to_owned(), dims);
        }
        {
            let mut actions = std::mem::take(&mut self.lock_outbox().pty_actions);
            for action in &mut actions {
                match action {
                    PtyShellAction::CreateSession { session_id, .. }
                    | PtyShellAction::RenameSession { session_id, .. }
                    | PtyShellAction::MoveSession { session_id, .. }
                    | PtyShellAction::SetSessionCwd { session_id, .. }
                    | PtyShellAction::ResizeSession { session_id, .. }
                    | PtyShellAction::ReconnectActive { session_id }
                    | PtyShellAction::CloseSession { session_id }
                    | PtyShellAction::SendInput { session_id, .. }
                    | PtyShellAction::FilePush { session_id, .. }
                        if session_id == old_id =>
                    {
                        *session_id = new_id.to_owned();
                    }
                    _ => {}
                }
            }
            self.lock_outbox().pty_actions = actions;
        }
        if self.session_ledger.has_explicit_telemetry(new_id) {
            let _ = self.project_explicit_telemetry(new_id);
        } else if self.session_ledger.vt_telemetry(new_id).is_some()
            && self.left_rail.active_session_id() == new_id
        {
            self.sync_active_agent_telemetry();
        }
        true
    }

    #[must_use]
    pub const fn terminal_bootstrap_status(&self) -> &TerminalBootstrapStatus {
        &self.terminal_status
    }

    pub fn set_terminal_hub_connected(&mut self, connected: bool) -> bool {
        if self.terminal_status.hub_connected == connected {
            return false;
        }
        self.terminal_status.hub_connected = connected;
        true
    }

    pub fn set_terminal_ptyd_available(&mut self, available: bool) -> bool {
        if self.terminal_status.ptyd_available == available {
            return false;
        }
        self.terminal_status.ptyd_available = available;
        true
    }

    pub fn set_terminal_ptyd_error(&mut self, error: Option<String>) -> bool {
        if self.terminal_status.last_ptyd_error == error {
            return false;
        }
        self.terminal_status.last_ptyd_error = error;
        true
    }

    /// Computes the diagnostic status line shown when a live terminal buffer is empty and not yet
    /// attached to live PTY output. Returns `None` to fall back to `"$ waiting for owo-ptyd shell..."`.
    #[must_use]
    pub fn empty_terminal_placeholder(&self) -> Option<String> {
        if !self.live_workspace || self.terminal().is_attached() {
            return None;
        }
        if !self.terminal_status.hub_connected {
            return Some(
                "$ owod disconnected - reconnecting (run `owo daemon status`)...".to_owned(),
            );
        }
        if !self.terminal_status.ptyd_available {
            return Some("$ waiting for owo-ptyd service...".to_owned());
        }
        if let Some(err) = self
            .terminal_status
            .last_ptyd_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(format!(
                "$ owo-ptyd error: {} (retrying...)",
                concise_terminal_error(err)
            ));
        }
        if self.left_rail.active_session_id().is_empty() {
            return Some("$ no active session (press Cmd+N for a new shell)".to_owned());
        }
        None
    }

    #[must_use]
    pub fn chrome_style(&self) -> ChromeStyle {
        self.resolved_theme().chrome_style
    }

    #[must_use]
    pub fn show_habitat(&self) -> bool {
        self.resolved_theme().show_habitat
    }

    #[must_use]
    pub fn habitat_active(&self) -> bool {
        self.show_habitat() && self.buddy_enabled
    }

    #[must_use]
    pub const fn buddy_enabled(&self) -> bool {
        self.buddy_enabled
    }

    /// Toggles the buddy actor independently of `display.biome`.
    pub fn set_buddy_enabled(&mut self, enabled: bool) {
        self.buddy_enabled = enabled;
        self.settings.set_buddy_enabled(enabled);
        if !enabled {
            self.buddy_sheet = None;
            self.clear_buddy_picker_overlay();
        }
    }

    #[must_use]
    pub fn reduce_motion(&self) -> bool {
        self.settings.reduce_motion()
    }

    #[must_use]
    pub fn mux_buddy_gear(&self) -> bool {
        self.settings.mux_buddy_gear()
    }

    #[must_use]
    pub fn buddy_roaming(&self) -> bool {
        self.settings.buddy_roaming()
    }

    #[must_use]
    pub fn buddy_brain(&self) -> &str {
        self.settings.buddy_brain()
    }

    /// Updates `buddy.brain` (`"code"` | `"local_llm"` | `"off"`) in Settings and refreshes the
    /// live brain status badge without waiting for a round-trip from `owo-buddyd`.
    pub fn set_buddy_brain(&mut self, brain: &str, ts_ms: u64) -> bool {
        if !matches!(brain, "code" | "local_llm" | "off") {
            return false;
        }
        let changed = self.settings.buddy_brain() != brain;
        let _ = self
            .settings
            .set_value("buddy.brain", Value::String(brain.to_owned()), ts_ms);
        let amb = self.left_rail.habitat_mut().ambient_mut();
        if amb.brain.as_deref() != Some(brain) {
            amb.brain = Some(brain.to_owned());
            if changed {
                amb.model_loaded = None;
                amb.inference_device = None;
                amb.fallback_reason = None;
            }
        }
        self.sync_settings_brain_badge();
        self.anim_dirty = true;
        true
    }

    /// Cycles `buddy.brain` (`code` -> `local_llm` -> `off` -> `code`).
    pub fn cycle_buddy_brain(&mut self, ts_ms: u64) -> &'static str {
        let next = match self.buddy_brain() {
            "code" => "local_llm",
            "local_llm" => "off",
            _ => "code",
        };
        let _ = self.set_buddy_brain(next, ts_ms);
        next
    }

    /// Projects a full `owo-buddyd` `buddy.ambient` payload into the single [`BuddyBubble`] store
    /// and live brain readiness badges.
    pub fn apply_buddy_ambient(&mut self, obj: &serde_json::Map<String, Value>, now_ms: u64) {
        if self.left_rail.apply_buddy_ambient(obj, now_ms).is_some() {
            self.anim_dirty = true;
        }
        self.sync_settings_brain_badge();
    }

    fn sync_settings_brain_badge(&mut self) {
        let (upper, _) = self.current_helper_brain_label();
        self.settings.set_buddy_brain_status_badge(Some(upper));
    }

    pub fn set_reduce_motion(&mut self, reduce: bool, ts_ms: u64) {
        let _ = self
            .settings
            .set_value("display.reduce_motion", json!(reduce), ts_ms);
        self.monitor_wire.set_constellation_clock_ms(ts_ms);
        self.monitor_wire.set_reduce_motion(reduce);
        self.right_panel.reduce_motion = reduce;
    }

    #[must_use]
    pub fn resolved_theme(&self) -> ResolvedTheme {
        self.pack_store.resolve_with_scheme(
            &self.active_biome_id,
            Some(&self.active_color_scheme),
            self.active_custom_palette.as_ref(),
        )
    }

    #[must_use]
    pub fn skin(&self) -> String {
        self.resolved_theme().skin
    }

    #[must_use]
    pub fn active_biome_id(&self) -> &str {
        &self.active_biome_id
    }

    #[must_use]
    pub fn active_color_scheme(&self) -> &str {
        &self.active_color_scheme
    }

    #[must_use]
    pub fn active_custom_palette(&self) -> Option<&Value> {
        self.active_custom_palette.as_ref()
    }

    #[must_use]
    pub fn palette_id(&self) -> &str {
        &self.active_biome_id
    }

    /// Base `owo-mux` never embeds Fun sprites/biomes/audio (always `0`).
    #[must_use]
    pub const fn fun_assets_loaded(&self) -> usize {
        0
    }

    /// Selects any unified biome (Biome #1 Minimal or pixel biomes #2–#11) by ID from the registry.
    /// Legacy minimal preset slugs (`slate-dark`, `paper-light`, `classic`, etc.) and custom user
    /// scheme IDs normalize seamlessly to Biome #1 (`minimal`) + the matching color scheme.
    pub fn select_biome(&mut self, id: &str) -> bool {
        self.select_biome_inner(id, true)
    }

    /// Applies a persisted/remote `display.biome` config value without queueing a synthetic
    /// `mux.biome_changed` buddy event (startup hydration & `owod` config sync).
    pub fn apply_biome_from_config(&mut self, id: &str) -> bool {
        self.select_biome_inner(id, false)
    }

    /// Selects a Biome #1 (`minimal`) color scheme preset (`slate-dark`, `graphite`, `paper-light`,
    /// `nord-clean`, `high-contrast`, user preset, or `custom`).
    pub fn select_color_scheme(&mut self, scheme_id: &str) -> bool {
        let norm = scheme_id.trim().to_ascii_lowercase();
        if !owo_packs::is_valid_color_scheme_slug(&norm) {
            return false;
        }
        let known = norm == owo_packs::CUSTOM_COLOR_SCHEME_ID
            || self.pack_store.palettes().get_color_scheme(&norm).is_some();
        if !known {
            return false;
        }
        self.active_biome_id = DEFAULT_BIOME.to_owned();
        self.active_color_scheme = norm;
        self.buddy_sheet = None;
        self.clear_buddy_picker_overlay();
        self.left_rail.set_habitat_biome(DEFAULT_BIOME);
        self.sync_terminal_theme_colors();
        true
    }

    /// Selects a Biome #1 color scheme AND records `display.biome` + `display.color_scheme`
    /// atomically in Settings (single Undo entry).
    pub fn select_color_scheme_recorded(&mut self, scheme_id: &str, ts_ms: u64) -> bool {
        if self.select_color_scheme(scheme_id) {
            let _ = self.settings.set_values_atomic(
                &[
                    ("display.biome", json!(DEFAULT_BIOME)),
                    (
                        "display.color_scheme",
                        json!(self.active_color_scheme.clone()),
                    ),
                ],
                ts_ms,
            );
            true
        } else {
            false
        }
    }

    /// Applies a persisted/remote `display.color_scheme` value without mutating `display.biome`.
    pub fn apply_color_scheme_from_config(&mut self, scheme_id: &str) -> bool {
        let norm = scheme_id.trim().to_ascii_lowercase();
        if !owo_packs::is_valid_color_scheme_slug(&norm) {
            return false;
        }
        if self.active_color_scheme != norm {
            self.active_color_scheme = norm;
            self.sync_terminal_theme_colors();
        }
        true
    }

    /// Validates and applies `display.custom_palette` (`None` clears it; `Some` validates fail-closed
    /// for CSS colors + WCAG 2.1 AA >= 4.5:1 via `owo-packs`).
    pub fn apply_custom_palette_from_config(
        &mut self,
        palette: Option<Value>,
    ) -> Result<(), String> {
        match palette {
            None | Some(Value::Null) => {
                if self.active_custom_palette.is_some() {
                    self.active_custom_palette = None;
                    self.sync_terminal_theme_colors();
                }
                Ok(())
            }
            Some(val) => {
                owo_packs::validate_custom_palette_value(&val)
                    .map_err(|err| err.to_three_part_message())?;
                self.active_custom_palette = Some(val);
                self.sync_terminal_theme_colors();
                Ok(())
            }
        }
    }

    fn select_biome_inner(&mut self, id: &str, emit_buddy_event: bool) -> bool {
        let trimmed = id.trim();
        let (canonical_id, inferred_scheme) = if let Some(specific_scheme) =
            owo_packs::resolve_legacy_minimal_scheme_override(trimmed)
        {
            (DEFAULT_BIOME, Some(specific_scheme.to_owned()))
        } else if owo_packs::is_builtin_minimal_biome(trimmed) {
            (DEFAULT_BIOME, None)
        } else if self.pack_store.palettes().get(trimmed).is_none()
            && self
                .pack_store
                .palettes()
                .get_color_scheme(trimmed)
                .is_some()
        {
            (DEFAULT_BIOME, Some(trimmed.to_ascii_lowercase()))
        } else {
            (trimmed, None)
        };

        let Some(desc) = self.pack_store.palettes().get(canonical_id) else {
            return false;
        };
        let show_habitat = desc.show_habitat;
        let changed = self.active_biome_id != canonical_id
            || inferred_scheme
                .as_deref()
                .is_some_and(|s| self.active_color_scheme != s);
        self.active_biome_id = canonical_id.to_owned();
        if let Some(scheme) = inferred_scheme {
            self.active_color_scheme = scheme.clone();
            self.settings.set_color_scheme_silently(&scheme);
        }
        if !show_habitat {
            self.buddy_sheet = None;
            self.clear_buddy_picker_overlay();
        }
        self.left_rail.set_habitat_biome(canonical_id);
        self.sync_terminal_theme_colors();
        if changed && emit_buddy_event {
            let now_ms = self.last_shell_now_ms;
            self.queue_mux_buddy_event(
                "mux.biome_changed",
                canonical_id,
                None,
                Some(canonical_id),
                now_ms,
            );
        }
        true
    }

    /// Selects a unified biome AND records `display.biome` in [`SettingsViewState`].
    pub fn select_biome_recorded(&mut self, id: &str, ts_ms: u64) -> bool {
        if self.select_biome(id) {
            self.record_biome_in_settings(ts_ms);
            true
        } else {
            false
        }
    }

    /// Cycles cyclically through all unified biomes (Biome #1 Minimal + pixel biomes) by `delta`.
    pub fn step_palette(&mut self, delta: isize) -> String {
        let next = self
            .pack_store
            .palettes()
            .step_biome(&self.active_biome_id, delta);
        let _ = self.select_biome(&next);
        self.active_biome_id.clone()
    }

    /// Synchronizes the active palette RGBs onto all terminal screens so OSC 10/11/12 queries
    /// reply with the exact active theme foreground/background colors.
    pub fn sync_terminal_theme_colors(&mut self) {
        let theme = self.resolved_theme();
        self.workspace.set_theme_colors(&theme);
    }

    fn record_biome_in_settings(&mut self, ts_ms: u64) {
        let id = self.active_biome_id.clone();
        let _ = self.settings.set_value("display.biome", json!(id), ts_ms);
    }

    /// Synchronizes shell biome, color scheme, custom palette, buddy actor, reduce-motion, auth
    /// providers, and Speak encryption flags from [`SettingsViewState`] after any Settings click,
    /// Undo, or Rollback.
    pub fn sync_shell_from_settings(&mut self) {
        let enabled = self.settings.buddy_enabled();
        if enabled != self.buddy_enabled {
            self.set_buddy_enabled(enabled);
        }

        let scheme = self.settings.display_color_scheme().to_owned();
        let _ = self.apply_color_scheme_from_config(&scheme);
        let custom_pal = self.settings.display_custom_palette().cloned();
        let _ = self.apply_custom_palette_from_config(custom_pal);

        if let Some((slug, payload)) = self.settings.take_pending_save_custom_palette() {
            match self.persist_custom_color_scheme_file(&slug, &payload) {
                Ok(saved_id) => {
                    let now_ms = self.last_shell_now_ms;
                    let _ = self.select_color_scheme(&saved_id);
                    // Atomically switch Settings to Biome #1 + saved preset so saving from a pixel
                    // biome never snaps back to the pixel biome on the next sync line.
                    let _ = self.settings.set_values_atomic(
                        &[
                            ("display.biome", json!(DEFAULT_BIOME)),
                            ("display.color_scheme", json!(saved_id.clone())),
                        ],
                        now_ms,
                    );
                    self.settings
                        .set_custom_palette_save_notice(Some(format!("Saved preset '{saved_id}'")));
                }
                Err(err) => {
                    self.settings
                        .set_custom_palette_save_notice(Some(format!("Save failed: {err}")));
                }
            }
        }

        if let Some(biome) = self
            .settings
            .entries()
            .iter()
            .find(|e| e.key == "display.biome")
            .and_then(|e| e.current_value.as_str())
            .map(str::to_owned)
        {
            let _ = self.select_biome(&biome);
        }

        let reduce = self.settings.reduce_motion();
        self.monitor_wire.set_reduce_motion(reduce);
        self.right_panel.reduce_motion = reduce;

        let brain = self.settings.buddy_brain().to_owned();
        let amb = self.left_rail.habitat_mut().ambient_mut();
        if amb.brain.as_deref() != Some(brain.as_str()) {
            amb.brain = Some(brain);
            amb.model_loaded = None;
            amb.inference_device = None;
            amb.fallback_reason = None;
        }
        self.sync_settings_brain_badge();

        let settings_presets = self.settings.custom_session_presets().to_vec();
        if settings_presets != self.custom_session_presets {
            self.custom_session_presets = settings_presets;
        }
        let def_preset = self.settings.default_session_preset();
        self.default_session_preset = if def_preset == "shell" || def_preset.trim().is_empty() {
            None
        } else {
            Some(def_preset.to_owned())
        };
        self.sync_terminal_typography_from_settings();

        if let Some(enc) = self
            .settings
            .entries()
            .iter()
            .find(|e| e.key == "speak.encrypt")
            .and_then(|e| e.current_value.as_bool())
        {
            self.right_panel.speak_encrypted = enc;
        }

        if let Some(enabled_arr) = self
            .settings
            .entries()
            .iter()
            .find(|e| e.key == "auth.enabled_providers")
            .and_then(|e| e.current_value.as_array())
        {
            let enabled: Vec<String> = enabled_arr
                .iter()
                .filter_map(Value::as_str)
                .map(crate::live_data::canonical_auth_provider_key)
                .collect();
            for prov in &mut self.top_bar.auth_providers {
                let key = crate::live_data::canonical_auth_provider_key(&prov.id);
                prov.enabled = enabled.iter().any(|e| e == &key);
            }
            if !self
                .top_bar
                .auth_providers
                .iter()
                .any(|p| p.enabled && p.id == self.top_bar.active_auth_provider_id)
            {
                self.top_bar.active_auth_provider_id = self
                    .top_bar
                    .auth_providers
                    .iter()
                    .find(|p| p.enabled)
                    .map(|p| p.id.clone())
                    .unwrap_or_default();
            }
        }
    }

    /// Applies validated `--headless-capture` preset flags (`--biome`, `--palette`, `--popover`,
    /// `--modal`, `--tab`, `--collapse-right`) cleanly before rendering.
    pub fn apply_capture_state(&mut self, state: &HeadlessCaptureState, now_ms: u64) {
        if let Some(ref biome) = state.biome {
            let _ = self.select_biome_recorded(biome, now_ms);
        }
        if let Some(ref palette) = state.palette {
            if state.biome.is_none() || self.active_biome_id == DEFAULT_BIOME {
                let _ = self.select_color_scheme_recorded(palette, now_ms);
            }
        }

        if let Some(tab) = state.tab {
            self.right_panel.set_tab(tab);
        }
        if state.collapse_right {
            self.right_panel.is_open = false;
            let (cols, rows) =
                terminal_grid_for_viewport(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, false);
            let _ = self.terminal_mut().resize(cols, rows);
            if self.seeded_demo_terminal {
                self.terminal_mut().feed_bytes(V16_DEMO_TERMINAL_BYTES);
            }
        }

        self.close_all_overlays();
        if let Some(pop) = state.popover {
            match pop {
                CapturePopover::Auth => self.top_bar.auth_popover_open = true,
                CapturePopover::Biome => self.top_bar.palette_popover_open = true,
            }
        }
        if let Some(modal) = state.modal {
            self.close_all_overlays();
            match modal {
                CaptureModal::Palette => {
                    self.active_overlay = ActiveOverlay::CommandPalette;
                    self.command_palette_selected_idx = 0;
                    self.command_palette_scroll = 0;
                }
                CaptureModal::Helper => {
                    self.active_overlay = ActiveOverlay::HelperModal;
                    if self.helper_lines.len() == 1 {
                        self.run_helper_command("/status", now_ms);
                    }
                }
                CaptureModal::Picker => {
                    self.open_session_picker();
                }
                CaptureModal::Sysmon => {
                    self.monitor_wire.set_constellation_clock_ms(now_ms);
                    let _ = self.monitor_wire.on_cmd_m(false);
                }
                CaptureModal::Wire => {
                    self.monitor_wire.set_constellation_clock_ms(now_ms);
                    let _ = self.monitor_wire.on_cmd_m(true);
                }
                CaptureModal::Settings => {
                    self.settings.is_open = true;
                }
                CaptureModal::Buddy => {
                    self.open_buddy_picker_for_active(BuddyPickerTab::Buddy);
                }
                CaptureModal::BuddyHats => {
                    self.open_buddy_picker_for_active(BuddyPickerTab::Hat);
                }
                CaptureModal::BuddyAccessories => {
                    self.open_buddy_picker_for_active(BuddyPickerTab::Accessory);
                }
                CaptureModal::Ticket => {
                    self.right_panel.open_ticket(0);
                }
            }
        }
    }

    fn open_buddy_picker_for_active(&mut self, tab: BuddyPickerTab) {
        if !self.habitat_active() {
            return;
        }
        let sid = self.left_rail.active_session_id().to_owned();
        let target = if sid.is_empty() {
            BuddyPickerTarget::Helper
        } else {
            BuddyPickerTarget::Session(sid)
        };
        self.open_buddy_picker(target, tab);
    }

    fn open_buddy_picker(&mut self, target: BuddyPickerTarget, tab: BuddyPickerTab) {
        if !self.habitat_active() {
            return;
        }
        self.close_all_overlays();
        self.active_overlay = ActiveOverlay::BuddyPicker(target);
        self.buddy_picker_tab = tab;
        self.buddy_picker_idx = self.current_buddy_picker_active_index();
    }

    #[inline]
    fn is_command_palette_open(&self) -> bool {
        matches!(self.active_overlay, ActiveOverlay::CommandPalette)
    }

    #[inline]
    fn is_helper_modal_open(&self) -> bool {
        matches!(self.active_overlay, ActiveOverlay::HelperModal)
    }

    #[inline]
    fn is_session_picker_open(&self) -> bool {
        matches!(self.active_overlay, ActiveOverlay::SessionPicker)
    }

    #[inline]
    fn buddy_picker_target(&self) -> Option<&BuddyPickerTarget> {
        match &self.active_overlay {
            ActiveOverlay::BuddyPicker(target) => Some(target),
            _ => None,
        }
    }

    #[inline]
    fn left_rail_context_menu(&self) -> Option<&LeftRailContextMenu> {
        match &self.active_overlay {
            ActiveOverlay::LeftRailContextMenu(menu) => Some(menu),
            _ => None,
        }
    }

    #[inline]
    fn clear_buddy_picker_overlay(&mut self) {
        if matches!(self.active_overlay, ActiveOverlay::BuddyPicker(_)) {
            self.active_overlay = ActiveOverlay::None;
        }
    }

    #[inline]
    fn take_left_rail_context_menu(&mut self) -> Option<LeftRailContextMenu> {
        if matches!(self.active_overlay, ActiveOverlay::LeftRailContextMenu(_)) {
            match std::mem::replace(&mut self.active_overlay, ActiveOverlay::None) {
                ActiveOverlay::LeftRailContextMenu(menu) => Some(menu),
                _ => None,
            }
        } else {
            None
        }
    }

    /// Plugs a custom [`MuxSlotBridge`] into the Habitat biome/buddy slot.
    pub fn register_slot_bridge(&mut self, slot: MuxSlotId, bridge: Box<dyn MuxSlotBridge>) {
        match slot {
            MuxSlotId::HabitatStrip => self.habitat_slot = bridge,
        }
    }

    pub fn notify_pack_rev(&mut self, pack_rev: u64) {
        if pack_rev > self.pack_store.pack_rev() {
            self.pack_store.set_pack_rev(pack_rev);
        }
        self.habitat_slot.on_pack_rev(pack_rev);
    }

    #[must_use]
    pub const fn pack_rev(&self) -> u64 {
        self.pack_store.pack_rev()
    }

    /// Supplies a decoded `512x256` PNG-32 buddy sheet for active habitat sprites (ignored when
    /// `!show_habitat` or when the buddy actor is paused via `buddy.enabled = false`).
    pub fn set_buddy_sheet(&mut self, sheet: Option<AtlasSpriteSheet>) {
        if self.habitat_active() {
            self.buddy_sheet = sheet;
        } else {
            self.buddy_sheet = None;
        }
    }

    /// Returns the currently loaded Fun-mode buddy sprite sheet, if any.
    #[must_use]
    pub const fn buddy_sheet(&self) -> Option<&AtlasSpriteSheet> {
        self.buddy_sheet.as_ref()
    }

    /// Live `Command` modifier hold state for left-rail keybar highlight.
    #[must_use]
    pub const fn cmd_held(&self) -> bool {
        self.left_rail.cmd_held
    }

    pub fn set_cmd_held(&mut self, held: bool) {
        self.left_rail.cmd_held = held;
    }

    /// Live `Shift` modifier hold state for `Shift+Click` selection extension and TUI mouse bypass.
    #[must_use]
    pub const fn shift_held(&self) -> bool {
        self.shift_held
    }

    pub fn set_shift_held(&mut self, held: bool) {
        self.shift_held = held;
    }

    pub fn set_alt_held(&mut self, held: bool) {
        self.alt_held = held;
    }

    pub fn set_ctrl_held(&mut self, held: bool) {
        self.ctrl_held = held;
    }

    #[must_use]
    pub const fn current_terminal_modifiers(&self) -> TerminalModifiers {
        TerminalModifiers {
            shift: self.shift_held,
            alt: self.alt_held,
            ctrl: self.ctrl_held,
            super_key: false,
        }
    }

    /// Returns the active mouse button captured by PTY mouse reporting, if any.
    #[must_use]
    pub const fn terminal_mouse_button_down(&self) -> Option<TerminalMouseButton> {
        self.terminal_mouse_button_down
    }

    /// Returns `true` when the latest `PointerDown` was captured by the terminal viewport
    /// (PTY mouse reporting, text selection anchor, or terminal link press).
    #[must_use]
    pub fn terminal_pointer_captured(&self) -> bool {
        self.terminal_mouse_button_down.is_some()
            || self.terminal().surface().is_selecting()
            || self.link_press.is_some()
            || self.output_select_press
    }

    /// Exact logical cursor rectangle inside the active terminal viewport for IME candidate placement.
    #[must_use]
    pub fn cursor_viewport_rect(&self) -> Option<Rect> {
        let pane = self.terminal_pane_rect(self.last_viewport);
        self.terminal()
            .surface()
            .cursor_viewport_rect_in_rect(self.terminal().grid_content_rect(pane))
    }

    /// Sets or clears inline IME composition preedit text rendered at the live terminal cursor cell.
    pub fn set_ime_preedit(&mut self, preedit: Option<String>) {
        self.terminal_mut().surface_mut().set_ime_preedit(preedit);
    }

    /// Returns the active inline IME composition preedit text, if any.
    #[must_use]
    pub fn ime_preedit(&self) -> Option<&str> {
        self.terminal().surface().ime_preedit()
    }

    /// Returns `true` while the `⌘F` in-terminal search bar is open.
    #[must_use]
    pub fn is_terminal_search_open(&self) -> bool {
        if self.contextual_terminal_input_active() {
            if let Some(sid) = self.focused_contextual_pty_session_id() {
                if let Some(term) = self.terminal_for_session(&sid) {
                    return term.surface().search_state().open;
                }
            }
        }
        self.terminal().surface().search_state().open
    }

    /// Returns the active `⌘F` in-terminal search query.
    #[must_use]
    pub fn terminal_search_query(&self) -> &str {
        &self.terminal().surface().search_state().query
    }

    /// Returns `(current_1_based, total_matches)` for the `⌘F` in-terminal search bar.
    #[must_use]
    pub fn terminal_search_match_summary(&self) -> (usize, usize) {
        self.terminal().surface().search_state().match_summary()
    }

    /// Lightweight fingerprint of interactive terminal surface overlays (selection, hover link,
    /// search highlights, IME preedit, empty-buffer status) for redraw dirty checks without busting hit-rect caches.
    #[must_use]
    pub fn terminal_overlay_fingerprint(&self) -> u64 {
        let mut h = self.terminal().surface().overlay_fingerprint();
        if let Some(placeholder) = self.empty_terminal_placeholder() {
            for &b in placeholder.as_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
        h
    }

    /// Returns whether `mux.left_option_as_alt` is enabled in Settings.
    #[must_use]
    pub fn left_option_as_alt(&self) -> bool {
        self.settings.left_option_as_alt()
    }

    /// Returns whether `mux.right_option_as_alt` is enabled in Settings.
    #[must_use]
    pub fn right_option_as_alt(&self) -> bool {
        self.settings.right_option_as_alt()
    }

    /// Returns the normalized active `mux.font_family` (default `"0xProto"`).
    #[must_use]
    pub fn terminal_font_family(&self) -> String {
        self.settings.terminal_font_family()
    }

    /// Returns the clamped active `mux.font_size` in logical points (`8.0..=36.0`, default `13.0`).
    #[must_use]
    pub fn terminal_font_size(&self) -> f64 {
        self.settings.terminal_font_size()
    }

    /// Returns the active font-measured physical-pixel-aligned cell metrics for the terminal viewport.
    #[must_use]
    pub fn terminal_cell_metrics(&self) -> TerminalCellMetrics {
        self.terminal().surface().cell_metrics()
    }

    /// Updates `mux.font_family` in Settings, re-measures cell metrics, and recomputes grid `(cols, rows)`.
    pub fn set_terminal_font_family(&mut self, family: &str, now_ms: u64) {
        let norm = normalize_terminal_font_family(family);
        let _ = self
            .settings
            .set_value("mux.font_family", Value::String(norm), now_ms);
        self.sync_terminal_typography_from_settings();
    }

    /// Updates `mux.font_size` in Settings (`8.0..=36.0`), re-measures cell metrics, and recomputes grid `(cols, rows)`.
    pub fn set_terminal_font_size(&mut self, size: f64, now_ms: u64) {
        let clamped = clamp_terminal_font_size(size);
        let _ = self
            .settings
            .set_value("mux.font_size", json!(clamped), now_ms);
        self.sync_terminal_typography_from_settings();
    }

    /// Zooms terminal font size in by `+1.0 pt` (`⌘+` / `⌘=`), clamping to `36.0 pt`.
    pub fn zoom_terminal_in(&mut self, now_ms: u64) -> f64 {
        let next = clamp_terminal_font_size(self.terminal_font_size() + 1.0);
        self.set_terminal_font_size(next, now_ms);
        next
    }

    /// Zooms terminal font size out by `-1.0 pt` (`⌘-`), clamping to `8.0 pt`.
    pub fn zoom_terminal_out(&mut self, now_ms: u64) -> f64 {
        let next = clamp_terminal_font_size(self.terminal_font_size() - 1.0);
        self.set_terminal_font_size(next, now_ms);
        next
    }

    /// Resets terminal font size to default `13.0 pt` (`⌘0`).
    pub fn zoom_terminal_reset(&mut self, now_ms: u64) -> f64 {
        self.set_terminal_font_size(DEFAULT_TERMINAL_FONT_SIZE, now_ms);
        DEFAULT_TERMINAL_FONT_SIZE
    }

    /// Updates cached display backing scale (`1.0..=4.0`), re-measuring physical-pixel-aligned
    /// cell metrics and resizing the terminal grid whenever the effective scale changes.
    pub fn sync_display_scale(&mut self, scale: f64) -> bool {
        if !scale.is_finite() || scale <= 0.0 {
            return false;
        }
        let eff_scale = scale.clamp(1.0, 4.0);
        if (eff_scale - self.last_scale).abs() <= 1e-3 {
            return false;
        }
        self.last_scale = eff_scale;
        self.sync_terminal_typography_from_settings()
    }

    /// Re-measures `TerminalCellMetrics` whenever `mux.font_family`, `mux.font_size`, or scale
    /// changes, propagates metrics to every terminal surface, and recomputes/dispatches PTY grid resize.
    pub fn sync_terminal_typography_from_settings(&mut self) -> bool {
        let family = self.settings.terminal_font_family();
        let size = self.settings.terminal_font_size();
        let cur_metrics = self.terminal().surface().cell_metrics();
        let changed = family != self.terminal_font_family_cache
            || (size - self.terminal_font_size_cache).abs() > 1e-6
            || (self.last_scale - cur_metrics.scale).abs() > 1e-3;
        if !changed {
            return false;
        }
        let metrics = measure_terminal_font_metrics(&family, size, self.last_scale);
        self.terminal_font_family_cache = family;
        self.terminal_font_size_cache = size;
        if cur_metrics != metrics {
            self.workspace.set_cell_metrics(metrics);
            let (w, h) = self.last_viewport;
            let (cols, rows) = self.terminal_grid_for_current_state(w, h);
            let _ = self.resize_active_terminal(cols, rows);
        }
        true
    }

    #[must_use]
    const fn is_key_repeat(&self) -> bool {
        matches!(self.session_control, SessionControl::AutoRepeat)
    }

    #[must_use]
    const fn current_key_event_kind(&self) -> TerminalKeyEventKind {
        if self.is_key_repeat() {
            TerminalKeyEventKind::Repeat
        } else {
            TerminalKeyEventKind::Press
        }
    }

    /// Allows scoped native macOS hover-scroll delivery while the window is unfocused.
    pub fn set_allow_inactive_scroll(&mut self, allow: bool) {
        self.allow_inactive_scroll = allow;
    }

    /// Returns raw Unix FDs for all currently attached PTY `socketpair` streams (active + cached tabs).
    #[must_use]
    pub fn attached_pty_fds(&self) -> Vec<i32> {
        let mut fds: Vec<i32> = self
            .workspace
            .attached_pty_fds()
            .into_iter()
            .map(|(_, fd)| fd)
            .collect();
        fds.sort_unstable();
        fds.dedup();
        fds
    }

    /// Resolves the desired native macOS cursor at logical pointer coordinate `pt`.
    #[must_use]
    pub fn cursor_kind_at(&self, pt: (f64, f64), viewport: (u32, u32)) -> MuxCursorKind {
        if self.any_overlay_open() {
            return MuxCursorKind::Arrow;
        }
        if self.terminal().surface().hovered_link().is_some() {
            return MuxCursorKind::PointingHand;
        }
        let pane = self.terminal_pane_rect(viewport);
        let grid = self.terminal().grid_content_rect(pane);
        if pt.0 >= grid.x
            && pt.0 < grid.x + grid.width
            && pt.1 >= grid.y
            && pt.1 < grid.y + grid.height
        {
            return MuxCursorKind::IBeam;
        }
        MuxCursorKind::Arrow
    }

    fn consume_modal_scroll_lines(&mut self, dy: f64) -> isize {
        if !dy.is_finite() || dy == 0.0 {
            return 0;
        }
        if dy.abs() >= 1.0 {
            self.modal_scroll_accum = 0.0;
            return dy.round().clamp(-24.0, 24.0) as isize;
        }
        if self.modal_scroll_accum != 0.0 && self.modal_scroll_accum.signum() != dy.signum() {
            self.modal_scroll_accum = 0.0;
        }
        self.modal_scroll_accum += dy;
        if self.modal_scroll_accum.abs() >= 0.5 {
            let step = if self.modal_scroll_accum > 0.0 { 1 } else { -1 };
            self.modal_scroll_accum -= (step as f64) * 0.5;
            step
        } else {
            0
        }
    }

    fn sync_terminal_surface_rect(&mut self, viewport: (u32, u32)) {
        let pane = self.terminal_pane_rect(viewport);
        let grid_rect = self.terminal().grid_content_rect(pane);
        self.terminal_mut()
            .surface_mut()
            .set_grid_content_rect(grid_rect);
    }

    /// Whether a native file drag-and-drop operation is currently hovering over the window.
    #[must_use]
    pub const fn file_drag_hover(&self) -> bool {
        self.file_drag_hover
    }

    /// Updates native file drag-over highlight state; returns `true` when visual state changed.
    pub fn set_file_drag_hover(
        &mut self,
        hovering: bool,
        _point: Option<(f64, f64)>,
        logical_width: u32,
        logical_height: u32,
    ) -> bool {
        self.last_viewport = (logical_width, logical_height);
        let changed = self.file_drag_hover != hovering;
        self.file_drag_hover = hovering;
        changed
    }

    /// Returns the active terminal viewport text selection for clipboard copy (`Cmd+C`), if any.
    #[must_use]
    pub fn terminal_copy_selection(&self) -> Option<String> {
        if !self.any_overlay_open() && self.left_rail.inline_edit().is_none() {
            self.terminal().surface().selected_text()
        } else {
            None
        }
    }

    /// Returns the active text selection for clipboard copy (`Cmd+C`): Left Rail inline rename,
    /// Session Picker custom name, Helper modal, Contextual Agent terminal,
    /// or terminal viewport selection.
    #[must_use]
    pub fn copy_selection(&self) -> Option<String> {
        if let Some(edit) = self.left_rail.inline_edit() {
            return edit.editor.selected_text().map(str::to_owned);
        }
        if self.is_session_picker_open() {
            if let Some(creator) = self.session_picker_preset_creator.as_ref() {
                return creator.active_editor().selected_text().map(str::to_owned);
            }
            return self
                .session_picker_name_editor
                .selected_text()
                .map(str::to_owned);
        }
        if self.helper_pty_input_active() || self.ctx_agent_input_active() {
            return self.focused_contextual_pty_session_id().and_then(|sid| {
                self.terminal_for_session(&sid)
                    .and_then(|term| term.surface().selected_text())
            });
        }
        if self.is_helper_modal_open() {
            return self
                .active_helper_editor()
                .selected_text()
                .map(str::to_owned);
        }
        self.terminal_copy_selection()
    }

    /// Consumes the activated terminal text. The owner validates it again before opening.
    pub fn take_pending_hyperlink_open(&mut self) -> Option<String> {
        self.take_link_activation().map(|a| a.text)
    }

    pub(crate) fn take_link_activation(&mut self) -> Option<crate::terminal_link::Activation> {
        self.lock_outbox().hyperlink_open.take()
    }

    /// Capture the native destination before asking AppKit for text. AppKit may
    /// block on a pasteboard provider while a Control client changes sessions.
    #[must_use]
    pub fn paste_destination(&self) -> Option<(String, Option<String>, bool)> {
        self.is_window_active().then(|| {
            (
                self.left_rail.active_session_id().to_owned(),
                self.focused_id.clone(),
                self.terminal_viewport_focused(),
            )
        })
    }

    /// Pastes clipboard text into the active modal, inline edit, Contextual Agent terminal, or attached PTY.
    ///
    /// When targeting an attached PTY viewport with bracketed paste (`?2004h`) enabled,
    /// frames the sanitized payload in `\x1b[200~...\x1b[201~`; otherwise writes directly to the PTY.
    pub fn paste_clipboard(&mut self, text: &str) -> Result<String, RenderError> {
        if text.is_empty() {
            return Ok("paste:empty".to_owned());
        }
        self.route_text_input(text, true)
    }

    fn route_text_input(&mut self, text: &str, is_paste: bool) -> Result<String, RenderError> {
        let prefix = if is_paste { "paste" } else { "text" };
        if self.left_rail.inline_edit().is_some() {
            self.left_rail.append_edit_text(text);
            Ok(format!("{prefix}:inline_edit"))
        } else if self.is_session_picker_open() {
            let clean = sanitize_single_line_text(text);
            if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                creator.error = None;
                creator.active_editor_mut().insert_str(&clean);
                Ok(format!("{prefix}:session_picker_preset_draft"))
            } else {
                self.session_picker_name_editor.insert_str(&clean);
                Ok(format!("{prefix}:session_picker_name"))
            }
        } else if self.is_command_palette_open() {
            self.command_palette_query.push_str(text);
            self.command_palette_selected_idx = 0;
            self.command_palette_scroll = 0;
            Ok(format!("{prefix}:command_palette"))
        } else if self.is_helper_modal_open() {
            if self.helper_approval_uses_text_input() {
                self.helper_approval_input.insert_str(text);
                Ok(format!("{prefix}:helper_approval_input"))
            } else if self.helper_pty_input_active() && self.is_terminal_search_open() {
                let clean = sanitize_single_line_text(text);
                if let Some(sid) = self.focused_contextual_pty_session_id() {
                    if let Some(term) = self.terminal_for_session_mut(&sid) {
                        let mut next = term.surface().search_state().query.clone();
                        next.push_str(&clean);
                        term.surface_mut().set_search_query(next);
                    }
                }
                Ok(format!("{prefix}:helper_terminal_search"))
            } else if self.helper_pty_input_active() {
                if let Some(sid) = self.focused_contextual_pty_session_id() {
                    self.write_contextual_pty_or_mark_offline(&sid, text.as_bytes());
                }
                Ok(format!("{prefix}:helper_terminal"))
            } else {
                self.helper_focused_chip = None;
                self.helper_editor.insert_str(text);
                Ok(format!("{prefix}:helper_input"))
            }
        } else if self.settings.is_open {
            if self.settings.has_active_edit() {
                self.settings.append_edit_text(text);
                Ok(format!("{prefix}:settings_edit"))
            } else {
                self.settings.append_search_text(text);
                Ok(format!("{prefix}:settings_search"))
            }
        } else if self.monitor_wire.mode() == MonitorOverlay::WireInspector {
            let mut next = self.monitor_wire.wire_filter().to_owned();
            next.push_str(text);
            self.monitor_wire.set_wire_filter(next);
            Ok(format!("{prefix}:wire_filter"))
        } else if self.ctx_agent_input_active() && self.is_terminal_search_open() {
            let clean = sanitize_single_line_text(text);
            if let Some(sid) = self.focused_contextual_pty_session_id() {
                if let Some(term) = self.terminal_for_session_mut(&sid) {
                    let mut next = term.surface().search_state().query.clone();
                    next.push_str(&clean);
                    term.surface_mut().set_search_query(next);
                }
            }
            Ok(format!("{prefix}:ctx_agent_terminal_search"))
        } else if self.ctx_agent_input_active() {
            if let Some(sid) = self.focused_contextual_pty_session_id() {
                self.write_contextual_pty_or_mark_offline(&sid, text.as_bytes());
            }
            Ok(format!("{prefix}:ctx_agent_terminal"))
        } else if self.left_rail.is_multi_select_active()
            && !self.any_overlay_open()
            && self.left_rail.inline_edit().is_none()
        {
            let clean = sanitize_single_line_text(text);
            self.broadcast_input.push_str(&clean);
            Ok(format!("{prefix}:broadcast_input"))
        } else if self.is_terminal_search_open() && !self.any_overlay_open() {
            let clean = sanitize_single_line_text(text);
            let mut next = self.terminal().surface().search_state().query.clone();
            next.push_str(&clean);
            self.terminal_mut().surface_mut().set_search_query(next);
            Ok(format!("{prefix}:terminal_search"))
        } else if is_paste && self.any_overlay_open() {
            Ok("paste:blocked".to_owned())
        } else if !self.any_overlay_open() {
            if self.active_is_print_surface() {
                return Ok(format!("{prefix}:print_readonly"));
            }
            if !self.active_accepts_pty_input() {
                return Ok(format!("{prefix}:external_app_readonly"));
            }
            if self.focused_panel.is_some() {
                self.set_focused_panel(None);
            }
            self.focused_id = Some("terminal_viewport".to_owned());
            if self.terminal().is_attached() {
                self.terminal_mut().surface_mut().clear_selection();
                self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                let res = if is_paste {
                    self.terminal_mut().send_paste(text)
                } else {
                    let filtered: String = text
                        .chars()
                        .filter(|&c| !is_appkit_function_pua(c))
                        .collect();
                    if filtered.is_empty() {
                        Ok(0)
                    } else {
                        let mode = self.terminal().with_vt(|vt| vt.modes());
                        let mut chars = filtered.chars();
                        let kitty_text_key = mode.contains(TermModes::REPORT_ALL_KEYS_AS_ESC)
                            || (self.is_key_repeat()
                                && mode.contains(TermModes::REPORT_EVENT_TYPES));
                        if kitty_text_key {
                            if let (Some(ch), None) = (chars.next(), chars.next()) {
                                let base = if ch.is_ascii_uppercase() {
                                    ch.to_ascii_lowercase()
                                } else {
                                    ch
                                };
                                let shifted = if ch != base { Some(ch) } else { None };
                                let mods = TerminalModifiers {
                                    shift: self.shift_held || ch.is_ascii_uppercase(),
                                    ..Default::default()
                                };
                                if let Some(seq) = encode_key_event(
                                    TerminalKey::Char {
                                        base,
                                        shifted,
                                        text: Some(ch),
                                    },
                                    mods,
                                    self.current_key_event_kind(),
                                    mode,
                                ) {
                                    self.terminal_mut().send_input(&seq)
                                } else {
                                    self.terminal_mut().send_input(filtered.as_bytes())
                                }
                            } else {
                                self.terminal_mut().send_input(filtered.as_bytes())
                            }
                        } else {
                            self.terminal_mut().send_input(filtered.as_bytes())
                        }
                    }
                };
                res.map_err(|err| RenderError::CommandExecution(err.to_string()))?;
                self.record_cursor_activity(self.last_shell_now_ms);
                Ok(format!("{prefix}:pty_stream"))
            } else {
                Ok(format!("{prefix}:detached"))
            }
        } else {
            Ok(format!("{prefix}:ignored"))
        }
    }

    /// Cuts and returns the active text selection for clipboard cut (`Cmd+X`) across
    /// Left Rail inline rename, Session Picker name, Helper modal, or Contextual Agent terminal.
    pub fn cut_selection(&mut self) -> Option<String> {
        if let Some(edit) = self.left_rail.inline_edit_mut() {
            return edit.editor.cut_selection();
        }
        if self.is_session_picker_open() {
            if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                return creator.active_editor_mut().cut_selection();
            }
            return self.session_picker_name_editor.cut_selection();
        }
        if self.helper_pty_input_active() || self.ctx_agent_input_active() {
            return None;
        }
        if self.is_helper_modal_open() {
            return self.helper_editor.cut_selection();
        }
        None
    }

    /// Handles a native file drop at logical viewport point `pt`, formatting paths safely and
    /// routing into the focused modal, Contextual Agent terminal, or attached PTY.
    pub fn handle_dropped_files(
        &mut self,
        paths: &[String],
        pt: (f64, f64),
        logical_width: u32,
        logical_height: u32,
    ) -> String {
        self.handle_dropped_payload(
            &DroppedPayload::LocalFiles(paths.to_vec()),
            pt,
            logical_width,
            logical_height,
        )
    }

    /// Handles a native drag-and-drop payload (local file URLs, remote URLs, or plain text /
    /// remote paths) at logical viewport point `pt`, routing cleanly into the active editor or PTY.
    pub fn handle_dropped_payload(
        &mut self,
        payload: &DroppedPayload,
        pt: (f64, f64),
        logical_width: u32,
        logical_height: u32,
    ) -> String {
        self.last_viewport = (logical_width, logical_height);
        self.sync_print_context_agent();
        let rects = self.build_hit_rects(logical_width, logical_height);
        self.handle_dropped_payload_with_rects(payload, pt, &rects)
            .1
    }

    /// Returns `true` when the terminal viewport (not sidebars, inline edits, or overlays)
    /// owns direct keyboard focus for driving the attached PTY.
    #[must_use]
    pub fn terminal_viewport_focused(&self) -> bool {
        !self.ctx_agent_input_active()
            && matches!(self.focused_panel, None | Some(PanelFocus::Center))
            && !self.any_overlay_open()
            && self.left_rail.inline_edit().is_none()
            && !self.is_terminal_search_open()
    }

    fn ctx_agent_input_active(&self) -> bool {
        self.right_panel.is_open
            && self.right_panel.ctx_agent.is_some()
            && self.right_panel.ctx_agent_focused
            && !self.any_overlay_open()
            && self.left_rail.inline_edit().is_none()
    }

    fn helper_pty_input_active(&self) -> bool {
        self.is_helper_modal_open()
            && self.helper_pending_approval.is_none()
            && self
                .buddy_ctx_agent
                .pty_session_id
                .as_deref()
                .is_some_and(|sid| self.terminal_for_session(sid).is_some())
    }

    fn contextual_terminal_input_active(&self) -> bool {
        self.ctx_agent_input_active() || self.helper_pty_input_active()
    }

    fn right_panel_rect(&self, viewport: (u32, u32)) -> Option<Rect> {
        let [x, y, w, h] =
            compute_v16_layout(viewport.0, viewport.1, self.right_panel.is_open).right_panel?;
        Some(Rect::new(x, y, w, h))
    }

    fn clear_ctx_agent_focus(&mut self) {
        self.right_panel.ctx_agent_focused = false;
        self.ctx_agent_selecting = false;
        if matches!(
            self.focused_id.as_deref(),
            Some("ctx_agent_input" | "ctx_agent_terminal")
        ) {
            self.focused_id = None;
        }
    }

    // Control text actions never read the macOS pasteboard or target unrelated editors.
    pub(crate) fn terminal_text_target(&self, session: &str) -> bool {
        self.left_rail.active_session_id() == session
            && self.terminal().session_id() == session
            && self.terminal_viewport_focused()
    }

    fn terminal_pty_input_active(&self) -> bool {
        self.terminal().is_attached() && self.terminal_viewport_focused()
    }

    fn helper_input_geometry(&self, viewport: (u32, u32)) -> (f64, Rect, Rect, usize) {
        let viewport_w = f64::from(viewport.0);
        let viewport_h = f64::from(viewport.1);
        let is_pixel = self.chrome_style() == ChromeStyle::Pixel;
        let modal_w = (viewport_w * 0.92).clamp(240.0, 600.0).min(viewport_w);
        let hallway_h = if is_pixel { 88.0 } else { 0.0 };
        let desired_h: f64 = 38.0 + hallway_h + 44.0 + 218.0 + 62.0;
        let my = (viewport_h * 0.08).floor().clamp(12.0, 72.0);
        let modal_h = desired_h.min((viewport_h - my - 16.0).max(220.0));
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let text_w = (modal_w - 36.0).max(40.0);
        let cell_w = 11.0 * 0.62;
        let line_h = 16.0;
        let max_cols = ((text_w / cell_w).floor() as usize).max(1);
        let lines = self.helper_editor.layout(max_cols).line_count().clamp(1, 4);
        let input_wrap_h = ((lines as f64) * line_h + 34.0).clamp(58.0, 102.0);
        let input_wrap_y = my + modal_h - 2.0 - input_wrap_h;
        let input_box = Rect::new(
            mx + 10.0,
            input_wrap_y + 8.0,
            modal_w - 20.0,
            input_wrap_h - 16.0,
        );
        let text_rect = Rect::new(
            mx + 18.0,
            input_box.y + 8.0,
            text_w,
            (input_box.height - 16.0).max(16.0),
        );
        (input_wrap_h, input_box, text_rect, max_cols)
    }

    fn preset_icon_grid_cols(modal_width: f64) -> usize {
        let box_w = (modal_width - 28.0 - 88.0).max(120.0);
        if box_w >= (PRESET_ICON_SLUGS.len() as f64) * 28.0 - 4.0 {
            PRESET_ICON_SLUGS.len()
        } else {
            5
        }
    }

    fn session_picker_modal_rect(&self, viewport: (u32, u32)) -> Rect {
        let viewport_w = f64::from(viewport.0);
        let viewport_h = f64::from(viewport.1);
        let modal_w = if self.live_workspace || self.session_picker_preset_creator.is_some() {
            (viewport_w * 0.92).clamp(240.0, 560.0).min(viewport_w)
        } else {
            (viewport_w * 0.92).clamp(240.0, 520.0).min(viewport_w)
        };
        let desired_h: f64 = if let Some(creator) = self.session_picker_preset_creator.as_ref() {
            let icon_cols = Self::preset_icon_grid_cols(modal_w);
            let icon_rows = PRESET_ICON_SLUGS.len().div_ceil(icon_cols);
            let base = 294.0 + (icon_rows as f64) * 28.0 + 8.0;
            let extra = match creator.ws_mode_idx {
                1 => 68.0,
                2 => 36.0,
                _ => 0.0,
            };
            base + extra + if creator.error.is_some() { 20.0 } else { 0.0 }
        } else if self.live_workspace {
            let custom_rows = self.custom_session_presets.len().div_ceil(3);
            let custom_agent_rows = self.custom_picker_agents().count().div_ceil(3);
            let local_agent_rows = LIVE_SESSION_TEMPLATES.len().div_ceil(3);
            let host_rows = self.live_remote_hosts.len().div_ceil(3);
            let print_rows = self.live_print_picker_entries().len().div_ceil(3);
            let plugin_rows = self.live_plugin_slots.len().div_ceil(3);
            let mut h = 38.0 + 34.0 + 22.0 + (local_agent_rows as f64) * 82.0 + 18.0;
            if custom_rows > 0 {
                h += 24.0 + (custom_rows as f64) * 82.0;
            }
            if custom_agent_rows > 0 {
                h += 24.0 + (custom_agent_rows as f64) * 82.0;
            }
            if host_rows > 0 {
                h += 24.0 + (host_rows as f64) * 82.0;
            }
            if print_rows > 0 {
                h += 24.0 + (print_rows as f64) * 82.0;
            }
            if plugin_rows > 0 {
                h += 24.0 + (plugin_rows as f64) * 82.0;
            }
            h
        } else if !self.custom_session_presets.is_empty() {
            let custom_rows = self.custom_session_presets.len().div_ceil(3);
            290.0 + 24.0 + (custom_rows as f64) * 82.0
        } else {
            290.0
        };
        let my = (viewport_h * 0.08).floor().clamp(12.0, 72.0);
        let modal_h = desired_h.min((viewport_h - my - 16.0).max(180.0));
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        Rect::new(mx, my, modal_w, modal_h)
    }

    fn session_picker_name_geometry(&self, viewport: (u32, u32)) -> (Rect, Rect) {
        let modal_rect = self.session_picker_modal_rect(viewport);
        let hdr_h = 38.0;
        let name_y = modal_rect.y + hdr_h + 10.0;
        let input_box = Rect::new(
            modal_rect.x + 64.0,
            name_y,
            (modal_rect.width - 78.0).max(120.0),
            24.0,
        );
        let text_rect = Rect::new(
            input_box.x + 6.0,
            input_box.y + 4.0,
            (input_box.width - 12.0).max(40.0),
            16.0,
        );
        (input_box, text_rect)
    }

    fn terminal_pane_rect(&self, viewport: (u32, u32)) -> Rect {
        let [cx, cy, cw, ch] =
            compute_v16_layout(viewport.0, viewport.1, self.right_panel.is_open).terminal;
        Rect::new(cx, cy, cw, ch)
    }

    fn handle_dropped_files_with_rects(
        &mut self,
        paths: &[String],
        pt: (f64, f64),
        rects: &[LayoutRect],
    ) -> (Option<String>, String) {
        self.handle_dropped_payload_with_rects(
            &DroppedPayload::LocalFiles(paths.to_vec()),
            pt,
            rects,
        )
    }

    fn handle_dropped_payload_with_rects(
        &mut self,
        payload: &DroppedPayload,
        pt: (f64, f64),
        rects: &[LayoutRect],
    ) -> (Option<String>, String) {
        self.file_drag_hover = false;
        let hit = hit_test_interactive(rects, pt.0, pt.1).map(|r| r.id.clone());
        let Some(formatted) = format_dropped_payload(payload) else {
            return (hit, "drop_files:0".to_owned());
        };
        let prefix = match payload {
            DroppedPayload::LocalFiles(_) => "drop_files",
            DroppedPayload::RemoteUrls(_) => "drop_urls",
            DroppedPayload::PlainText(_) => "drop_text",
        };
        let was_ctx_agent_active = self.ctx_agent_input_active();
        self.set_focused_panel(None);
        let _ = self.left_rail.cancel_inline_edit();
        if self.helper_pty_input_active() {
            if let Some(sid) = self.focused_contextual_pty_session_id() {
                self.write_contextual_pty_or_mark_offline(&sid, formatted.text.as_bytes());
            }
            self.focused_id = Some("helper_terminal".to_owned());
            return (
                hit,
                format!("{prefix}:helper_terminal:{}", formatted.item_count),
            );
        }
        if self.is_helper_modal_open() || hit.as_deref() == Some("helper_input") {
            self.helper_focused_chip = None;
            insert_dropped_into_editor(&mut self.helper_editor, &formatted);
            self.focused_id = Some("helper_input".to_owned());
            return (
                hit,
                format!("{prefix}:helper_input:{}", formatted.item_count),
            );
        }
        let over_ctx_agent = matches!(
            hit.as_deref(),
            Some("ctx_agent_input" | "ctx_agent_terminal")
        );
        if self.right_panel.is_open
            && self.right_panel.ctx_agent.is_some()
            && (over_ctx_agent || was_ctx_agent_active)
        {
            if let Some(sid) = self
                .right_panel
                .ctx_agent
                .as_ref()
                .and_then(|agent| agent.pty_session_id.clone())
            {
                self.write_contextual_pty_or_mark_offline(&sid, formatted.text.as_bytes());
            }
            self.right_panel.ctx_agent_focused = true;
            self.focused_id = Some("ctx_agent_terminal".to_owned());
            return (
                hit,
                format!("{prefix}:ctx_agent_terminal:{}", formatted.item_count),
            );
        }
        if let DroppedPayload::LocalFiles(paths) = payload {
            if let Some((host_id, ssh_target)) = self.active_remote_ssh_host() {
                let active_sid = self.left_rail.active_session_id().to_owned();
                let mut queued = 0usize;
                for raw in paths {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    self.lock_outbox()
                        .pty_actions
                        .push(PtyShellAction::FilePush {
                            session_id: active_sid.clone(),
                            host_id: host_id.clone(),
                            ssh_target: ssh_target.clone(),
                            local_path: trimmed.to_owned(),
                        });
                    queued = queued.saturating_add(1);
                }
                if queued > 0 {
                    return (hit, format!("drop_files:remote_push:{queued}"));
                }
            }
        }
        self.focused_id = Some("terminal_viewport".to_owned());
        if self.terminal().is_attached() {
            self.terminal_mut().surface_mut().clear_selection();
            self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
            self.paste_pty_or_mark_offline(&formatted.text);
            (hit, format!("{prefix}:pty:{}", formatted.item_count))
        } else {
            (hit, format!("{prefix}:detached:{}", formatted.item_count))
        }
    }

    /// Returns `(host_id, ssh_target)` when the active session targets a remote SSH host
    /// (excluding `"local"`, local hostname, and `"ssm"` transports).
    #[must_use]
    pub fn active_remote_ssh_host(&self) -> Option<(String, Option<String>)> {
        let active = self.left_rail.active_session()?;
        let host = active.host.trim();
        if host.is_empty() || host.eq_ignore_ascii_case("local") || host == self.local_hostname() {
            return None;
        }
        if let Some(slot) = self.live_remote_hosts.iter().find(|h| h.host_id == host) {
            if slot.transport.eq_ignore_ascii_case("ssh") {
                return Some((slot.host_id.clone(), slot.target.clone()));
            }
            return None;
        }
        if self.live_pty_enabled {
            return Some((host.to_owned(), None));
        }
        None
    }

    /// Updates both `left_rail` and terminal `link_state` for `session_id` without optimistic override.
    pub fn apply_session_link_state(
        &mut self,
        session_id: &str,
        link_state: SessionLinkState,
    ) -> bool {
        let disconnected = link_state == SessionLinkState::Disconnected;
        let current_status = self
            .left_rail
            .sessions()
            .iter()
            .find(|s| s.id == session_id)
            .map(|s| s.status);
        let mut changed = false;
        if let Some(status) = current_status {
            if self
                .left_rail
                .set_session_live_status(session_id, status, link_state, disconnected)
            {
                changed = true;
            }
        }
        if let Some(term) = self.workspace.session_mut(session_id) {
            if term.link_state() != link_state {
                term.set_link_state(link_state);
                changed = true;
            }
        }
        if self.left_rail.active_session_id() == session_id
            || self.terminal().session_id() == session_id
        {
            if self.terminal().link_state() != link_state {
                self.terminal_mut().set_link_state(link_state);
                changed = true;
            }
            if changed {
                let (w, h) = self.last_viewport;
                let _ = self.sync_terminal_grid_for_viewport(w, h);
            }
        }
        changed
    }

    /// Inserts an uploaded remote path returned by `ptyd.file_push` cleanly into the attached
    /// PTY using `#113` POSIX-safe formatting.
    pub fn insert_remote_pushed_path(&mut self, remote_path: &str) {
        let Some(formatted) =
            format_dropped_payload(&DroppedPayload::LocalFiles(vec![remote_path.to_owned()]))
        else {
            return;
        };
        self.set_focused_panel(None);
        self.focused_id = Some("terminal_viewport".to_owned());
        if self.terminal().is_attached() {
            self.terminal_mut().surface_mut().clear_selection();
            self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
            self.paste_pty_or_mark_offline(&formatted.text);
        }
    }

    fn enqueue_pending_artifact_pull(&mut self) {
        if let Some(artifact) = self.right_panel.take_pending_artifact_pull() {
            let ssh_target = artifact.host_id.as_deref().and_then(|hid| {
                self.live_remote_hosts
                    .iter()
                    .find(|h| h.host_id == hid)
                    .and_then(|h| h.target.clone())
            });
            self.lock_outbox()
                .pty_actions
                .push(PtyShellAction::ArtifactPull {
                    artifact,
                    ssh_target,
                });
        }
    }

    /// Sets the boot animation seed (random OS entropy in windowed app; deterministic in tests).
    pub fn set_anim_boot_seed(&mut self, seed: u64) {
        self.anim_boot_seed = seed;
    }

    #[must_use]
    pub const fn anim_boot_seed(&self) -> u64 {
        self.anim_boot_seed
    }

    #[must_use]
    pub fn hovered_id(&self) -> Option<&str> {
        self.hovered_id.as_deref()
    }

    /// Clears pointer hover state across shell panels and terminal links; returns `true` if hover or close-hold changed.
    pub fn clear_hover(&mut self) -> bool {
        let changed = self.hovered_id.take().is_some();
        let term_hover = self.terminal().surface().hovered_link().is_some();
        self.terminal_mut().surface_mut().clear_hover();
        self.right_panel.hovered_id = None;
        let cancelled = self
            .active_hold_delete
            .as_ref()
            .is_some_and(|h| h.trigger == HoldDeleteTrigger::CloseButton)
            && self.cancel_hold_delete();
        changed || term_hover || cancelled
    }

    #[must_use]
    pub const fn active_hold_delete(&self) -> Option<&ActiveHoldDelete> {
        self.active_hold_delete.as_ref()
    }

    /// Cancels any active hold-to-delete immediately with zero side effects.
    pub fn cancel_hold_delete(&mut self) -> bool {
        let had = self.active_hold_delete.take().is_some();
        if had {
            self.anim_dirty = true;
        }
        had
    }

    #[must_use]
    pub fn active_click_bounces(&self) -> &[ClickBounce] {
        &self.click_bounces
    }

    /// Drains any pending clipboard write requested by a UI button (e.g. Ticket Modal `Copy Issue URL`).
    pub fn take_pending_clipboard_copy(&mut self) -> Option<String> {
        self.lock_outbox().clipboard_copy.take()
    }

    /// Consumes the animation-completion dirty flag so the host renders the final settled frame.
    pub fn take_animation_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.anim_dirty, false)
    }

    /// Returns whether the host window is currently active/key (`true` by default for headless/tests).
    #[must_use]
    pub const fn is_window_active(&self) -> bool {
        self.window_active
    }

    /// Sets whether the host window is active/key; returns `true` if the active state changed.
    pub fn set_window_active(&mut self, active: bool) -> bool {
        if self.window_active == active {
            return false;
        }
        self.window_active = active;
        true
    }

    /// Marks the host window active/key (`windowDidBecomeKey:`) and emits `?1004` focus-in if enabled.
    pub fn on_window_focus(&mut self) -> bool {
        let changed = self.set_window_active(true);
        if changed && self.terminal().is_attached() {
            if let Some(seq) = encode_focus_event(true, self.terminal().with_vt(|vt| vt.modes())) {
                self.write_pty_or_mark_offline(seq);
            }
        }
        changed
    }

    /// Resets transient modifier, hover, hold-delete, and drag state on window resign-key/blur
    /// and emits `?1004` focus-out if enabled.
    pub fn on_window_blur(&mut self) -> bool {
        let mut changed = self.set_window_active(false);
        if changed && self.terminal().is_attached() {
            if let Some(seq) = encode_focus_event(false, self.terminal().with_vt(|vt| vt.modes())) {
                self.write_pty_or_mark_offline(seq);
            }
        }
        self.last_tap = None;
        changed |= self.lock_outbox().cmd_n_deadline.take().is_some();
        if self.left_rail.cmd_held {
            self.left_rail.cmd_held = false;
            changed = true;
        }
        if self.left_rail.pressed_key.take().is_some() {
            changed = true;
        }
        if self.left_rail.keycap_tap_state.take().is_some() {
            changed = true;
        }
        self.keycap_flash_until_ms = None;
        self.keycap_tap_until_ms = None;
        self.lock_outbox().arrow_undo = None;
        if self.take_left_rail_context_menu().is_some() {
            changed = true;
        }
        if self.clear_hover() {
            changed = true;
        }
        if self.ime_preedit().is_some() {
            self.set_ime_preedit(None);
            changed = true;
        }
        if self.cancel_hold_delete() {
            changed = true;
        }
        if self.drag_origin.take().is_some()
            || self.drag_cursor.take().is_some()
            || self.left_rail.dragged_session_id().is_some()
        {
            self.left_rail.cancel_session_drag();
            changed = true;
        }
        self.shift_held = false;
        self.alt_held = false;
        self.ctrl_held = false;
        self.terminal_mouse_button_down = None;
        self.last_terminal_mouse_cell = None;
        self.link_press = None;
        self.lock_outbox().hyperlink_open = None;
        self.output_select_press = false;
        self.terminal_mut().surface_mut().reset_transient_gestures();
        if self.file_drag_hover {
            self.file_drag_hover = false;
            changed = true;
        }
        self.wire_scrub_dragging = false;
        changed
    }

    fn flash_keycap(&mut self, key: KeybarKeyId, now_ms: u64) {
        self.left_rail.pressed_key = Some(key);
        self.keycap_flash_until_ms = Some(now_ms.saturating_add(KEYCAP_FLASH_DURATION_MS));
        self.left_rail.keycap_tap_state = None;
        self.keycap_tap_until_ms = None;
    }

    fn flash_keycap_tap(&mut self, key: KeybarKeyId, taps: u8, window_ms: u64, now_ms: u64) {
        self.left_rail.pressed_key = Some(key);
        self.keycap_flash_until_ms = Some(now_ms.saturating_add(KEYCAP_FLASH_DURATION_MS));
        self.left_rail.keycap_tap_state = Some((key, taps.clamp(1, 2)));
        self.keycap_tap_until_ms =
            Some(now_ms.saturating_add(window_ms.max(KEYCAP_FLASH_DURATION_MS)));
    }

    fn release_keycap_depress(&mut self) {
        if self.left_rail.pressed_key.take().is_some() {
            self.anim_dirty = true;
        }
        self.keycap_flash_until_ms = None;
    }

    fn clear_keycap_flash(&mut self) {
        if self.left_rail.pressed_key.take().is_some() {
            self.anim_dirty = true;
        }
        if self.left_rail.keycap_tap_state.take().is_some() {
            self.anim_dirty = true;
        }
        self.keycap_flash_until_ms = None;
        self.keycap_tap_until_ms = None;
        self.lock_outbox().arrow_undo = None;
    }

    fn expire_keycap_flash(&mut self, now_ms: u64) -> bool {
        let mut expired = false;
        if let Some(until_ms) = self.keycap_flash_until_ms {
            if now_ms >= until_ms {
                self.keycap_flash_until_ms = None;
                self.left_rail.pressed_key = None;
                self.anim_dirty = true;
                expired = true;
            }
        }
        if let Some(until_ms) = self.keycap_tap_until_ms {
            if now_ms >= until_ms {
                self.keycap_tap_until_ms = None;
                self.left_rail.keycap_tap_state = None;
                self.anim_dirty = true;
                expired = true;
            }
        }
        expired
    }

    #[must_use]
    pub const fn left_rail_context_menu_open(&self) -> bool {
        matches!(self.active_overlay, ActiveOverlay::LeftRailContextMenu(_))
    }

    pub(crate) fn any_overlay_open(&self) -> bool {
        self.active_overlay != ActiveOverlay::None
            || self.top_bar.auth_popover_open
            || self.top_bar.palette_popover_open
            || self.settings.is_open
            || self.right_panel.open_ticket_idx.is_some()
            || self.monitor_wire.mode() != MonitorOverlay::Closed
    }

    fn can_close_session(&self, sid: &str) -> bool {
        self.left_rail.sessions().len() > 1
            || self
                .left_rail
                .sessions()
                .iter()
                .any(|s| s.id == sid && matches!(s.kind, SessionKind::ExternalApp(_)))
    }

    fn can_escape_hold_delete(&self) -> bool {
        self.focused_panel == Some(PanelFocus::LeftRail)
            && !self.any_overlay_open()
            && self.left_rail.inline_edit().is_none()
            && self.can_close_session(self.left_rail.active_session_id())
    }

    /// Returns the center stage backdrop [`Rect`] in top-left logical view coordinates (excluding
    /// the `30px` bottom telemetry strip) for `mux.stage` screen-rect conversion.
    #[must_use]
    pub fn stage_pane_rect(&self, viewport: (u32, u32)) -> Rect {
        let layout = compute_v16_layout(viewport.0, viewport.1, self.right_panel.is_open);
        let [cx, cy, cw, ch] = layout.terminal;
        crate::terminal_surface::main_frame_rect(Rect::new(cx, cy, cw, ch))
    }

    /// Takes a queued external-app PID activation request triggered by clicking an external tab or
    /// stage backdrop (fulfilled by AppKit `NSRunningApplication.activateWithOptions` with 0 TCC).
    pub fn take_pending_external_activate_pid(&mut self) -> Option<u32> {
        self.lock_outbox().external_activate_pid.take()
    }

    fn queue_close_session_action(&mut self, sid: &str, external_svc: Option<String>) {
        if let Some(service_id) = external_svc {
            self.surfaces.external_views_mut().remove(sid);
            self.lock_outbox()
                .pty_actions
                .push(PtyShellAction::CloseExternalApp { service_id });
        } else {
            self.lock_outbox()
                .pty_actions
                .push(PtyShellAction::CloseSession {
                    session_id: sid.to_owned(),
                });
        }
    }

    fn delete_session_and_sync(&mut self, sid: &str) -> bool {
        if !self.can_close_session(sid) {
            return false;
        }
        let external_svc = self
            .left_rail
            .sessions()
            .iter()
            .find(|s| s.id == sid)
            .and_then(|s| s.kind.external_app_service_id().map(ToOwned::to_owned));
        let was_active = self.left_rail.active_session_id() == sid;
        if self.left_rail.delete_session(sid) {
            self.hold_delete_triggered = true;
            self.anim_dirty = true;
            self.cleanup_removed_session_state(sid);
            if was_active {
                self.terminal_mut().detach_stream();
            }
            self.queue_close_session_action(sid, external_svc);
            self.enqueue_dissolved_folder_deletes();
            self.sync_terminal_session();
            let now_ms = self.last_shell_now_ms;
            self.queue_mux_buddy_event("mux.session_closed", "session closed", None, None, now_ms);
            true
        } else {
            false
        }
    }

    fn poll_active_hold_delete(&mut self, now_ms: u64) -> bool {
        let Some(ref hold) = self.active_hold_delete else {
            return false;
        };
        let elapsed = now_ms.saturating_sub(hold.started_ms);
        if elapsed >= HOLD_DELETE_DURATION_MS {
            let sid = hold.session_id.clone();
            self.active_hold_delete = None;
            let _ = self.delete_session_and_sync(&sid);
            self.anim_dirty = true;
            false
        } else {
            true
        }
    }

    fn record_click_bounce(&mut self, hit_id: &str, rects: &[LayoutRect], now_ms: u64) {
        // Keycaps apply their own rigid +2px mechanical depress in left_rail.rs (avoid double-shift).
        if self.reduce_motion()
            || is_non_bouncing_container(hit_id)
            || hit_id.starts_with("keycap_")
        {
            return;
        }
        let Some(rect) = rects.iter().rev().find(|r| r.id == hit_id) else {
            return;
        };
        let origin_z_min = if matches!(
            self.active_overlay,
            ActiveOverlay::CommandPalette
                | ActiveOverlay::HelperModal
                | ActiveOverlay::SessionPicker
                | ActiveOverlay::BuddyPicker(_)
        ) || self.right_panel.open_ticket_idx.is_some()
            || self.monitor_wire.mode() != MonitorOverlay::Closed
            || self.settings.is_open
        {
            Z_MODAL
        } else if self.top_bar.auth_popover_open
            || self.top_bar.palette_popover_open
            || self.left_rail_context_menu_open()
        {
            if is_popover_target(hit_id) {
                Z_POPOVER
            } else {
                Z_PANEL
            }
        } else {
            Z_PANEL
        };
        if self.click_bounces.len() >= 4 {
            self.click_bounces.remove(0);
        }
        self.click_bounces.push(ClickBounce {
            origin_hit_id: hit_id.to_owned(),
            origin_rect: Rect::from(rect),
            origin_z_min,
            started_ms: now_ms,
            duration_ms: CLICK_BOUNCE_DURATION_MS,
        });
    }

    #[must_use]
    pub const fn focused_panel(&self) -> Option<PanelFocus> {
        self.focused_panel
    }

    #[must_use]
    pub const fn buddy_picker_open(&self) -> bool {
        matches!(self.active_overlay, ActiveOverlay::BuddyPicker(_))
    }

    #[must_use]
    pub const fn buddy_picker_tab(&self) -> BuddyPickerTab {
        self.buddy_picker_tab
    }

    #[must_use]
    pub fn helper_lines(&self) -> &[HelperLogLine] {
        &self.helper_lines
    }

    #[must_use]
    pub(crate) const fn cleared_helper_id(&self) -> u64 {
        self.helper_cleared_through_request_id
    }

    #[must_use]
    pub const fn is_helper_thinking(&self) -> bool {
        self.helper_thinking_request_id.is_some()
    }

    pub(crate) fn helper_thinking_request_id(&self) -> Option<u64> {
        self.helper_thinking_request_id
            .or_else(|| self.ctx_agent_request_ids.keys().max().copied())
    }

    /// Returns the single authoritative `owo-buddyd` buddy bubble store.
    #[must_use]
    pub const fn buddy_bubble(&self) -> &crate::left_rail::BuddyBubble {
        self.left_rail.habitat().bubble()
    }

    #[must_use]
    pub fn helper_bubble_text(&self) -> &str {
        self.left_rail
            .habitat()
            .bubble()
            .text
            .as_deref()
            .unwrap_or("")
    }

    #[must_use]
    pub fn helper_agent_badge(&self) -> Option<&str> {
        self.helper_agent_badge.as_deref()
    }

    #[must_use]
    pub const fn helper_brain_selection(&self) -> HelperBrainSelection {
        self.helper_brain_selection
    }

    /// Applies a `helper.agent` brain policy synced from `owod` config without re-marking dirty.
    pub fn set_helper_brain_selection(&mut self, selection: HelperBrainSelection) {
        if self.helper_brain_selection != selection {
            self.helper_brain_selection = selection;
            self.anim_dirty = true;
        }
    }

    /// Drains any user-initiated `/brain` or `BRAIN:` pill change so `MuxRuntime` can sync
    /// `helper_agent_pref`.
    pub fn take_helper_brain_selection_change(&mut self) -> Option<HelperBrainSelection> {
        if self.helper_brain_selection_dirty {
            self.helper_brain_selection_dirty = false;
            Some(self.helper_brain_selection)
        } else {
            None
        }
    }

    /// Returns `true` when `owo-buddyd` reports `buddy.brain == "local_llm"` and `model_loaded == true`.
    #[must_use]
    pub fn is_buddy_local_llm_ready(&self) -> bool {
        let amb = self.left_rail.habitat().ambient();
        let brain = amb
            .brain
            .as_deref()
            .unwrap_or_else(|| self.settings.buddy_brain());
        brain == "local_llm" && amb.model_loaded == Some(true)
    }

    /// Returns `true` when Master OwO Helper should dispatch NL prompts to `owo-buddyd` `buddy.ask`.
    #[must_use]
    pub fn is_helper_brain_buddy_active(&self) -> bool {
        match self.helper_brain_selection {
            HelperBrainSelection::Buddy => true,
            HelperBrainSelection::Auto => self.is_buddy_local_llm_ready(),
            HelperBrainSelection::Agy
            | HelperBrainSelection::Claude
            | HelperBrainSelection::Codex
            | HelperBrainSelection::Pi
            | HelperBrainSelection::Off => false,
        }
    }

    fn effective_helper_brain_badge(&self) -> String {
        match self.helper_brain_selection {
            HelperBrainSelection::Buddy => "BRAIN: BUDDY".to_owned(),
            HelperBrainSelection::Agy => "BRAIN: AGY".to_owned(),
            HelperBrainSelection::Claude => "BRAIN: CLAUDE".to_owned(),
            HelperBrainSelection::Codex => "BRAIN: CODEX".to_owned(),
            HelperBrainSelection::Pi => "BRAIN: PI".to_owned(),
            HelperBrainSelection::Off => {
                let (brain_upper, _) = self.current_helper_brain_label();
                format!("BRAIN: {brain_upper}")
            }
            HelperBrainSelection::Auto => {
                if self.is_buddy_local_llm_ready() {
                    "BRAIN: BUDDY".to_owned()
                } else if let Some(ref badge) = self.helper_agent_badge {
                    format!("BRAIN: {badge}")
                } else {
                    let (brain_upper, _) = self.current_helper_brain_label();
                    format!("BRAIN: {brain_upper}")
                }
            }
        }
    }

    fn can_route_to_helper_brain(&self) -> bool {
        self.is_helper_brain_buddy_active()
            || self.live_workspace
            || self.helper_agent_badge.is_some()
            || matches!(
                self.helper_brain_selection,
                HelperBrainSelection::Agy
                    | HelperBrainSelection::Claude
                    | HelperBrainSelection::Codex
                    | HelperBrainSelection::Pi
            )
    }

    fn select_helper_brain_from_ui(&mut self, next: HelperBrainSelection) {
        self.helper_brain_selection = next;
        self.helper_brain_selection_dirty = true;
        self.anim_dirty = true;
    }

    fn cycle_helper_brain_selection(&mut self) -> &'static str {
        let effective = self.effective_helper_brain_badge();
        let next = match effective.as_str() {
            "BRAIN: BUDDY" => HelperBrainSelection::Agy,
            "BRAIN: AGY" => HelperBrainSelection::Claude,
            "BRAIN: CLAUDE" => HelperBrainSelection::Codex,
            "BRAIN: CODEX" => HelperBrainSelection::Pi,
            _ => HelperBrainSelection::Buddy,
        };
        self.select_helper_brain_from_ui(next);
        next.as_str()
    }

    /// Returns the currently displayed Pillar 5 inline Micro-Approval Card, if any.
    #[must_use]
    pub fn helper_pending_approval(&self) -> Option<&HelperPendingApproval> {
        self.helper_pending_approval.as_ref()
    }

    /// Updates the inline Master OwO Helper Micro-Approval Card from `ptyd.helper.approvals`
    /// or `ptyd.helper.approval_required`, sanitizing all untrusted display fields.
    pub fn set_helper_pending_approval(&mut self, approval: Option<HelperPendingApproval>) {
        let sanitized = approval.map(|a| HelperPendingApproval {
            turn_id: a.turn_id,
            approval_id: a.approval_id,
            method: a.method,
            title: sanitize_helper_approval_text(&a.title, 256, false),
            message: sanitize_helper_approval_text(&a.message, 2048, true),
            options: a
                .options
                .into_iter()
                .map(|o| sanitize_helper_approval_text(&o, 256, false))
                .filter(|o| !o.is_empty())
                .take(32)
                .collect(),
            placeholder: a
                .placeholder
                .map(|p| sanitize_helper_approval_text(&p, 256, false))
                .filter(|p| !p.is_empty()),
            prefill: a
                .prefill
                .map(|p| {
                    sanitize_helper_approval_text(
                        &p,
                        4096,
                        a.method == HelperApprovalMethod::Editor,
                    )
                })
                .filter(|p| !p.is_empty()),
            expires_unix_ms: a.expires_unix_ms,
        });
        match (&self.helper_pending_approval, &sanitized) {
            (Some(cur), Some(next)) if cur.approval_id == next.approval_id => {
                self.helper_pending_approval = sanitized;
                return;
            }
            (None, None) => return,
            _ => {}
        }
        self.helper_approval_selected_idx = 0;
        self.helper_approval_submitting_id = None;
        self.helper_approval_input.clear();
        if let Some(ref next) = sanitized {
            if let Some(ref prefill) = next.prefill {
                self.helper_approval_input.insert_str(prefill);
            }
        }
        self.helper_pending_approval = sanitized;
        self.anim_dirty = true;
    }

    /// Drains queued inline Micro-Approval Card decisions for `ptyd.helper { op: "approve" }`.
    pub fn take_helper_approval_actions(&mut self) -> Vec<HelperApprovalAction> {
        std::mem::take(&mut self.lock_outbox().helper_approval_actions)
    }

    /// Unlocks in-flight approval submission state on hub reconnect/resync so open cards remain
    /// interactive if an in-flight `ptyd.helper { op: "approve" }` was dropped mid-reconnect.
    pub fn clear_helper_approval_submitting(&mut self) {
        self.helper_approval_submitting_id = None;
    }

    /// Applies the `ptyd.helper { op: "approve" }` RPC outcome to the inline Micro-Approval Card.
    pub fn apply_helper_approval_result(&mut self, approval_id: &str, result: Result<&str, &str>) {
        if self.helper_approval_submitting_id.as_deref() == Some(approval_id) {
            self.helper_approval_submitting_id = None;
        }
        match result {
            Ok(decision) => {
                if self
                    .helper_pending_approval
                    .as_ref()
                    .is_some_and(|a| a.approval_id == approval_id)
                {
                    self.helper_pending_approval = None;
                    self.helper_approval_input.clear();
                }
                self.push_helper_line(HelperLogKind::Ok, format!("[OK] approval {decision}"));
            }
            Err(err) => {
                let clean = sanitize_helper_approval_text(err, 256, false);
                if self
                    .helper_pending_approval
                    .as_ref()
                    .is_some_and(|a| a.approval_id == approval_id)
                    && (clean.contains("CONFLICT")
                        || clean.contains("expired")
                        || clean.contains("already resolved")
                        || clean.contains("not found")
                        || clean.contains("Unknown helper turn")
                        || clean.contains("no pending approval"))
                {
                    self.helper_pending_approval = None;
                    self.helper_approval_input.clear();
                }
                self.push_helper_line(
                    HelperLogKind::Err,
                    format!("[ERR] approval failed: {clean}"),
                );
            }
        }
        self.anim_dirty = true;
    }

    fn helper_approval_uses_text_input(&self) -> bool {
        self.helper_pending_approval.as_ref().is_some_and(|a| {
            matches!(
                a.method,
                HelperApprovalMethod::Input | HelperApprovalMethod::Editor
            )
        })
    }

    fn active_helper_editor(&self) -> &TextEditor {
        if self.helper_approval_uses_text_input() {
            &self.helper_approval_input
        } else {
            &self.helper_editor
        }
    }

    fn active_helper_editor_mut(&mut self) -> &mut TextEditor {
        if self.helper_approval_uses_text_input() {
            &mut self.helper_approval_input
        } else {
            &mut self.helper_editor
        }
    }

    fn queue_helper_approval_decision(
        &mut self,
        decision: HelperApprovalDecision,
        value: Option<String>,
    ) {
        let Some(ref pending) = self.helper_pending_approval else {
            return;
        };
        if self.helper_approval_submitting_id.as_deref() == Some(pending.approval_id.as_str()) {
            return;
        }
        self.helper_approval_submitting_id = Some(pending.approval_id.clone());
        self.lock_outbox()
            .helper_approval_actions
            .push(HelperApprovalAction {
                turn_id: pending.turn_id,
                approval_id: pending.approval_id.clone(),
                decision,
                value,
            });
        self.anim_dirty = true;
    }

    fn submit_helper_approval_primary(&mut self) {
        let Some(pending) = self.helper_pending_approval.clone() else {
            return;
        };
        match pending.method {
            HelperApprovalMethod::Confirm => {
                self.queue_helper_approval_decision(HelperApprovalDecision::Allow, None);
            }
            HelperApprovalMethod::Select => {
                if let Some(opt) = pending.options.get(
                    self.helper_approval_selected_idx
                        .min(pending.options.len().saturating_sub(1)),
                ) {
                    self.queue_helper_approval_decision(
                        HelperApprovalDecision::Value,
                        Some(opt.clone()),
                    );
                } else {
                    self.queue_helper_approval_decision(HelperApprovalDecision::Deny, None);
                }
            }
            HelperApprovalMethod::Input | HelperApprovalMethod::Editor => {
                let text = self.helper_approval_input.text().to_owned();
                self.queue_helper_approval_decision(HelperApprovalDecision::Value, Some(text));
            }
        }
    }

    fn submit_helper_approval_deny(&mut self) {
        self.queue_helper_approval_decision(HelperApprovalDecision::Deny, None);
    }

    /// Applies an async `owo-buddyd` `buddy.ask` response, updating reply transcript, buddy pose,
    /// hallway quip bubble, and executing any returned structured [`HelperWorkspaceAction`].
    pub fn apply_buddy_ask_response(
        &mut self,
        request_id: u64,
        result: Result<BuddyAskPayload, String>,
        now_ms: u64,
    ) -> bool {
        if is_ctx_agent_request_id(request_id) {
            let Some(device_id) = self.ctx_agent_request_ids.remove(&request_id) else {
                return false;
            };
            match result {
                Ok(payload) => {
                    let trimmed_reply = payload.reply.trim();
                    let reply = if trimmed_reply.is_empty() {
                        Err("buddy returned an empty reply".to_owned())
                    } else {
                        Ok(format!(
                            "{trimmed_reply}{}",
                            format_buddy_brain_tag(&payload.brain_used, payload.latency_ms)
                        ))
                    };
                    if !self.apply_ctx_agent_reply(&device_id, Some(request_id), reply) {
                        return false;
                    }
                    if let Some(action) = payload.action {
                        self.execute_helper_workspace_action(action, now_ms);
                    }
                    self.left_rail
                        .apply_buddy_ask_bubble(&payload.pose, &payload.quip);
                }
                Err(err) => {
                    if !self.apply_ctx_agent_reply(&device_id, Some(request_id), Err(err)) {
                        return false;
                    }
                }
            }
            self.anim_dirty = true;
            return true;
        }
        if request_id <= self.helper_cleared_through_request_id {
            return false;
        }
        if self
            .helper_thinking_request_id
            .is_some_and(|active_id| active_id > request_id)
        {
            return false;
        }
        if self.helper_thinking_request_id == Some(request_id) {
            self.helper_thinking_request_id = None;
        }
        if self
            .helper_lines
            .last()
            .is_some_and(|l| l.kind == HelperLogKind::Sys && l.text == HELPER_THINKING_LINE)
        {
            self.helper_lines.pop();
        }
        match result {
            Ok(payload) => {
                let trimmed_reply = payload.reply.trim();
                let brain_tag = format_buddy_brain_tag(&payload.brain_used, payload.latency_ms);
                if trimmed_reply.is_empty() {
                    self.push_helper_line(
                        HelperLogKind::Err,
                        "[ERR] buddy returned an empty reply",
                    );
                } else {
                    let full_reply = format!("{trimmed_reply}{brain_tag}");
                    let wrapped = wrap_helper_reply_lines(
                        &full_reply,
                        HELPER_REPLY_WRAP_COLS,
                        HELPER_REPLY_MAX_LINES,
                    );
                    for line in wrapped {
                        self.push_helper_line(HelperLogKind::Ok, line);
                    }
                }
                if let Some(action) = payload.action {
                    self.execute_helper_workspace_action(action, now_ms);
                }
                self.left_rail
                    .apply_buddy_ask_bubble(&payload.pose, &payload.quip);
            }
            Err(err) => {
                let err_lines =
                    wrap_helper_reply_lines(&format!("[ERR] {err}"), HELPER_REPLY_WRAP_COLS, 6);
                for line in err_lines {
                    self.push_helper_line(HelperLogKind::Err, line);
                }
            }
        }
        self.anim_dirty = true;
        true
    }

    fn execute_helper_workspace_action(&mut self, action: HelperWorkspaceAction, now_ms: u64) {
        match action {
            HelperWorkspaceAction::SetBiome { biome } => {
                if let Some(found) = self.resolve_biome_id(&biome) {
                    let _ = self.select_biome_recorded(&found, now_ms);
                }
            }
            HelperWorkspaceAction::SetMode { .. } => {}
            HelperWorkspaceAction::SelectBuddy { buddy_id } => {
                let norm = buddy_id.trim().to_ascii_lowercase();
                if norm.is_empty() {
                    return;
                }
                let resolved = self
                    .pack_store
                    .buddies()
                    .all_entries()
                    .into_iter()
                    .find(|s| {
                        s.id == norm
                            || s.id.contains(&norm)
                            || s.title.to_ascii_lowercase().contains(&norm)
                    })
                    .map(|s| s.id)
                    .unwrap_or(norm);
                self.left_rail.habitat_mut().set_helper_buddy_id(&resolved);
                self.lock_outbox()
                    .buddy_actions
                    .push(BuddyShellAction::Select { buddy_id: resolved });
            }
            HelperWorkspaceAction::Care { action } => {
                self.trigger_buddy_care(&action);
            }
            HelperWorkspaceAction::OpenSettings => {
                self.close_all_overlays();
                self.settings.is_open = true;
            }
            HelperWorkspaceAction::ShowTickets => {
                self.open_right_panel_tab(RightPanelTab::Tickets);
            }
            HelperWorkspaceAction::ShowArtifacts => {
                self.open_right_panel_tab(RightPanelTab::Files);
            }
            HelperWorkspaceAction::NewSession => {
                let _ = self.spawn_quick_session(now_ms);
            }
            HelperWorkspaceAction::LaunchComponent { service_id } => {
                let _ = self.launch_discovered_component(&service_id, true);
            }
            HelperWorkspaceAction::UpsertTile {
                id,
                name,
                command,
                args,
                setup_commands,
                icon,
                set_as_default,
            } => {
                self.execute_helper_upsert_tile(
                    id,
                    name,
                    command,
                    args,
                    setup_commands,
                    icon,
                    set_as_default,
                    now_ms,
                );
            }
            HelperWorkspaceAction::SetDefaultTile { tile_id } => {
                self.execute_helper_set_default_tile(&tile_id, now_ms);
            }
        }
    }

    /// Surfaces a component launch failure reported asynchronously by `owod` into the Helper log.
    pub fn push_helper_plugin_launch_error(&mut self, service_id: &str, message: &str) {
        if self.active_overlay == ActiveOverlay::HelperModal {
            self.push_helper_line(
                HelperLogKind::Err,
                format!("[ERR] failed to launch {service_id}: {message}"),
            );
            self.anim_dirty = true;
        }
    }

    fn find_live_plugin_slot(&self, query: &str) -> Option<&LivePluginSlot> {
        self.live_plugin_slots.iter().find(|slot| {
            owo_ctl::helper::matches_component_query(query, &slot.service_id, &slot.display_name)
        })
    }

    fn launch_discovered_component(&mut self, query: &str, log_missing: bool) -> bool {
        let Some(slot) = self.find_live_plugin_slot(query).cloned() else {
            if log_missing {
                let installed: Vec<&str> = self
                    .live_plugin_slots
                    .iter()
                    .map(|p| p.service_id.as_str())
                    .collect();
                let detail = if installed.is_empty() {
                    "no launchable apps discovered".to_owned()
                } else {
                    format!("installed: {}", installed.join(", "))
                };
                self.push_helper_line(
                    HelperLogKind::Err,
                    format!("[ERR] component '{query}' is not installed ({detail})"),
                );
            }
            return false;
        };
        self.lock_outbox()
            .pty_actions
            .push(PtyShellAction::LaunchPlugin {
                service_id: slot.service_id.clone(),
                action: slot.launch_action,
            });
        let label = if slot.display_name.eq_ignore_ascii_case(&slot.service_id) {
            slot.service_id.clone()
        } else {
            format!("{} ({})", slot.display_name, slot.service_id)
        };
        self.push_helper_line(HelperLogKind::Ok, format!("[OK] launching {label}"));
        true
    }

    // Why: helper tile upsert takes the wire payload as separate fields.
    #[allow(clippy::too_many_arguments)]
    fn execute_helper_upsert_tile(
        &mut self,
        id: Option<String>,
        name: String,
        command: Option<String>,
        args: Vec<String>,
        setup_commands: Vec<String>,
        icon: Option<String>,
        set_as_default: bool,
        now_ms: u64,
    ) {
        let clean_name = name.trim().to_owned();
        if clean_name.is_empty() {
            self.push_helper_line(HelperLogKind::Err, "[ERR] tile name cannot be empty");
            return;
        }
        let existing = id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|eid| {
                self.custom_session_presets
                    .iter()
                    .find(|p| p.id.eq_ignore_ascii_case(eid))
            })
            .or_else(|| {
                self.custom_session_presets.iter().find(|p| {
                    p.name.eq_ignore_ascii_case(&clean_name)
                        || p.id.eq_ignore_ascii_case(&clean_name)
                })
            })
            .cloned();

        let raw_cmd = command.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let (cmd, cmd_args) = match (raw_cmd, existing.as_ref()) {
            (Some(line), _) if args.is_empty() => match split_command_args(line) {
                Ok(pair) => pair,
                Err(err) => {
                    self.push_helper_line(
                        HelperLogKind::Err,
                        format!("[ERR] invalid tile command '{line}': {err}"),
                    );
                    return;
                }
            },
            (Some(program), _) => (program.to_owned(), args),
            (None, Some(prev)) => (
                prev.command.clone(),
                if args.is_empty() {
                    prev.args.clone()
                } else {
                    args
                },
            ),
            (None, None) => ("zsh".to_owned(), args),
        };

        let (tile_id, agent_kind, workspace_mode, tile_setup, tile_icon, tile_auth_providers) =
            if let Some(prev) = existing {
                let next_agent = if prev.command == cmd && prev.args == cmd_args {
                    prev.agent_kind
                } else {
                    infer_agent_kind(&self.agent_registry, &cmd, &cmd_args)
                };
                let next_setup = if setup_commands.is_empty() {
                    prev.setup_commands
                } else {
                    setup_commands
                };
                let next_icon = icon.or(prev.icon);
                (
                    prev.id,
                    next_agent,
                    prev.workspace_mode,
                    next_setup,
                    next_icon,
                    prev.auth_providers,
                )
            } else {
                let explicit_id = id
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| owo_ctl::session_presets::is_valid_custom_preset_id(s));
                let tile_id = explicit_id.unwrap_or_else(|| {
                    slugify_preset_id_avoiding_agents(
                        &clean_name,
                        &self.custom_session_presets,
                        &self.agent_registry,
                    )
                });
                let agent_kind = infer_agent_kind(&self.agent_registry, &cmd, &cmd_args);
                (
                    tile_id,
                    agent_kind,
                    SessionWorkspaceMode::Current,
                    setup_commands,
                    icon,
                    Vec::new(),
                )
            };

        let preset = CustomSessionPreset {
            id: tile_id.clone(),
            name: clean_name.clone(),
            agent_kind,
            icon: tile_icon.clone(),
            workspace_mode,
            setup_commands: tile_setup,
            command: cmd.clone(),
            args: cmd_args,
            auth_providers: tile_auth_providers,
        };

        match self.upsert_custom_session_preset(preset, set_as_default, now_ms) {
            Ok(()) => {
                let icon_part = tile_icon
                    .as_deref()
                    .map(|ic| format!(" · icon {ic}"))
                    .unwrap_or_default();
                let default_part = if set_as_default { " · default" } else { "" };
                self.push_helper_line(
                    HelperLogKind::Ok,
                    format!(
                        "[OK] saved tile '{clean_name}' ({tile_id} · {cmd}{icon_part}{default_part})"
                    ),
                );
            }
            Err(err) => {
                self.push_helper_line(
                    HelperLogKind::Err,
                    format!("[ERR] could not save tile '{clean_name}': {err}"),
                );
            }
        }
    }

    fn execute_helper_set_default_tile(&mut self, tile_id: &str, now_ms: u64) {
        let norm = tile_id.trim();
        let resolved = if norm.eq_ignore_ascii_case("shell") {
            Some("shell".to_owned())
        } else {
            self.custom_session_presets
                .iter()
                .find(|p| p.id.eq_ignore_ascii_case(norm) || p.name.eq_ignore_ascii_case(norm))
                .map(|p| p.id.clone())
        };
        let Some(target_id) = resolved else {
            self.push_helper_line(
                HelperLogKind::Err,
                format!("[ERR] unknown tile '{tile_id}'"),
            );
            return;
        };
        if self.set_default_session_preset(Some(&target_id), now_ms) {
            self.push_helper_line(
                HelperLogKind::Ok,
                format!("[OK] default tile -> {target_id}"),
            );
        } else {
            self.push_helper_line(
                HelperLogKind::Err,
                format!("[ERR] could not set default tile to '{target_id}'"),
            );
        }
    }

    /// Updates the active Helper agent header badge (e.g. `Some("AGY")`, `Some("CLAUDE")`,
    /// `Some("CODEX")`, or `None` for the `CODE · 0 MB` fallback).
    pub fn set_helper_agent_badge(&mut self, badge: Option<&str>) {
        let next = badge
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if self.helper_agent_badge != next {
            self.helper_agent_badge = next;
            self.anim_dirty = true;
        }
    }

    /// Drains queued non-blocking Helper agent requests for background dispatch.
    pub fn take_helper_agent_requests(&mut self) -> Vec<HelperAgentRequest> {
        std::mem::take(&mut self.lock_outbox().helper_agent_requests)
    }

    /// Applies an async Helper agent response onto the transcript and restores idle state.
    /// Returns `true` if the transcript or thinking state changed and needs repaint.
    pub fn apply_helper_agent_response(&mut self, response: HelperAgentResponse) -> bool {
        if is_ctx_agent_request_id(response.request_id) {
            let Some(device_id) = self.ctx_agent_request_ids.remove(&response.request_id) else {
                return false;
            };
            let reply = match response.reply {
                Ok(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        let who = response.agent_label.as_deref().unwrap_or("agent");
                        Err(format!("{who} returned an empty reply"))
                    } else {
                        Ok(trimmed.to_owned())
                    }
                }
                Err(err) => Err(err),
            };
            if !self.apply_ctx_agent_reply(&device_id, Some(response.request_id), reply) {
                return false;
            }
            self.anim_dirty = true;
            return true;
        }
        if response.request_id <= self.helper_cleared_through_request_id {
            return false;
        }
        if self
            .helper_thinking_request_id
            .is_some_and(|active_id| active_id > response.request_id)
        {
            return false;
        }
        if self.helper_thinking_request_id == Some(response.request_id) {
            self.helper_thinking_request_id = None;
        }
        if self
            .helper_lines
            .last()
            .is_some_and(|l| l.kind == HelperLogKind::Sys && l.text == HELPER_THINKING_LINE)
        {
            self.helper_lines.pop();
        }
        match response.reply {
            Ok(text) => {
                let wrapped =
                    wrap_helper_reply_lines(&text, HELPER_REPLY_WRAP_COLS, HELPER_REPLY_MAX_LINES);
                if wrapped.is_empty() {
                    let who = response.agent_label.as_deref().unwrap_or("agent");
                    self.push_helper_line(
                        HelperLogKind::Err,
                        format!("[ERR] {who} returned an empty reply"),
                    );
                } else {
                    for line in wrapped {
                        self.push_helper_line(HelperLogKind::Ok, line);
                    }
                }
            }
            Err(err) => {
                let err_lines =
                    wrap_helper_reply_lines(&format!("[ERR] {err}"), HELPER_REPLY_WRAP_COLS, 6);
                for line in err_lines {
                    self.push_helper_line(HelperLogKind::Err, line);
                }
            }
        }
        self.anim_dirty = true;
        true
    }

    #[must_use]
    pub fn session_picker_name_draft(&self) -> &str {
        self.session_picker_name_editor.text()
    }

    #[must_use]
    pub const fn session_picker_name_editor(&self) -> &TextEditor {
        &self.session_picker_name_editor
    }

    pub fn session_picker_name_editor_mut(&mut self) -> &mut TextEditor {
        &mut self.session_picker_name_editor
    }

    #[must_use]
    pub fn helper_draft(&self) -> &str {
        self.helper_editor.text()
    }

    #[must_use]
    pub const fn helper_editor(&self) -> &TextEditor {
        &self.helper_editor
    }

    pub fn helper_editor_mut(&mut self) -> &mut TextEditor {
        &mut self.helper_editor
    }

    #[must_use]
    pub fn has_pending_chords(&self) -> bool {
        self.lock_outbox().cmd_n_deadline.is_some()
    }

    /// Returns `true` when any blinking warning/`in_progress` status pip is currently visible.
    #[must_use]
    pub fn has_blinking_status_pip(&self) -> bool {
        self.right_panel.has_blinking_pip() || self.left_rail.has_blinking_pip()
    }

    /// Records terminal input/output activity at `now_ms`, keeping a blinking cursor steady
    /// for 500 ms so active typing and streaming output never flicker mid-keystroke.
    pub fn record_cursor_activity(&mut self, now_ms: u64) {
        self.last_cursor_activity_ms = self.last_cursor_activity_ms.max(now_ms);
    }

    /// Records live PTY output streaming at `now_ms` so `#404` Buddy cursor inspection stays
    /// strictly clear of the bottom 3 lines around an actively scrolling terminal cursor.
    pub fn record_pty_output_activity(&mut self, now_ms: u64) {
        self.last_pty_output_ms = Some(
            self.last_pty_output_ms
                .map_or(now_ms, |prev| prev.max(now_ms)),
        );
    }

    /// Returns `true` when the active live terminal cursor has blinking enabled (`DEC ?12h`),
    /// the window and terminal viewport are focused at the live bottom, and `display.reduce_motion` is off.
    #[must_use]
    pub fn has_blinking_terminal_cursor(&self) -> bool {
        if !self.window_active || self.reduce_motion() || !self.terminal_viewport_focused() {
            return false;
        }
        let screen = self.terminal();
        let cur = screen.with_vt(|vt| vt.cursor());
        screen.with_vt(|vt| vt.scroll_offset()) == 0
            && cur.visible
            && cur.blinking
            && cur.shape != crate::terminal_vt::CursorShape::Hidden
    }

    /// Evaluates deterministic 500 ms cursor blink visibility at `now_ms` (always visible when
    /// blinking is off, `reduce_motion` is on, unfocused, or within 500 ms of recent activity).
    #[must_use]
    pub fn is_terminal_cursor_blink_visible(&self, now_ms: u64) -> bool {
        if !self.has_blinking_terminal_cursor() {
            return true;
        }
        let elapsed = now_ms.saturating_sub(self.last_cursor_activity_ms);
        (elapsed / 500).is_multiple_of(2)
    }

    fn set_focused_panel(&mut self, focus: Option<PanelFocus>) {
        self.focused_panel = focus;
        self.lock_outbox().arrow_undo = None;
        self.right_panel.is_focused = focus == Some(PanelFocus::RightPanel);
        if focus == Some(PanelFocus::RightPanel) {
            if self.right_panel.ctx_agent.is_some() {
                self.right_panel.ctx_agent_focused = true;
                self.right_panel.focused_item_idx = None;
                self.focused_id = Some("ctx_agent_terminal".to_owned());
            } else if self.right_panel.focused_item_idx.is_none()
                && self.right_panel.active_tab_item_len() > 0
            {
                self.right_panel.focused_item_idx = Some(0);
            }
        } else {
            self.right_panel.focused_item_idx = None;
            self.clear_ctx_agent_focus();
        }
    }

    /// Advances habitat patrol, helper hallway walking, keycap flash, hold-to-delete, click-bounce,
    /// screensaver roaming/poof, and named animation timers. Returns `true` when 60Hz+ high-rate
    /// motion is in progress.
    pub fn tick_animations(&mut self, now_ms: u64) -> bool {
        let reduce = self.reduce_motion();
        let theme = self.resolved_theme();
        let is_pixel = theme.is_pixel();
        let habitat_active = theme.show_habitat && self.buddy_enabled;
        let _ = self.tick_screensaver_roam(now_ms);
        let roam_active = self.screensaver_roam.is_active();
        if habitat_active && !roam_active {
            let roaming = self.buddy_roaming();
            self.left_rail.tick_habitat(now_ms, reduce, roaming);
        }

        let _ = self.expire_keycap_flash(now_ms);
        let hold_active = self.poll_active_hold_delete(now_ms);

        let before_bounces = self.click_bounces.len();
        if reduce {
            self.click_bounces.clear();
        } else {
            self.click_bounces
                .retain(|b| now_ms < b.started_ms.saturating_add(b.duration_ms));
        }
        if self.click_bounces.len() < before_bounces {
            self.anim_dirty = true;
        }

        if let Some((_, expires_at)) = self.helper_named_anim {
            if now_ms >= expires_at {
                self.helper_named_anim = None;
                self.anim_dirty = true;
            }
        }

        let prev_term_gen = self.terminal().with_vt(|vt| vt.generation());
        let kitty_anim_active = self
            .terminal_mut()
            .surface_mut()
            .tick_kitty_animations(now_ms)
            .is_some();
        if self.terminal().with_vt(|vt| vt.generation()) != prev_term_gen {
            self.anim_dirty = true;
        }

        let wire_open = self.monitor_wire.mode() == MonitorOverlay::WireInspector;
        let had_constellation_motion = wire_open
            && self
                .monitor_wire
                .constellation()
                .has_active_motion(self.monitor_wire.constellation().now_ms(), false);
        self.monitor_wire.set_reduce_motion(reduce);
        let constellation_active = self.monitor_wire.tick_constellation(now_ms);
        if constellation_active || had_constellation_motion {
            self.anim_dirty = true;
        }

        let mut fast_motion = kitty_anim_active
            || constellation_active
            || self.helper_named_anim.is_some()
            || (!reduce
                && self.is_helper_modal_open()
                && self.helper_thinking_request_id.is_some())
            || hold_active
            || self.keycap_flash_until_ms.is_some()
            || self.keycap_tap_until_ms.is_some()
            || (!reduce && !self.click_bounces.is_empty());
        if is_pixel && !reduce {
            // Habitat walking/hopping/marquee bubbles run on the 8 Hz ambient cadence (#415)
            // instead of escalating to 120 Hz CVDisplayLink.
            if self.is_helper_modal_open() {
                let delta = self.helper_target_x - self.helper_walk_x;
                if delta.abs() > 0.005 {
                    let step = delta.signum() * delta.abs().min(0.025);
                    self.helper_walk_x = (self.helper_walk_x + step).clamp(0.08, 0.92);
                    self.helper_facing_right = delta > 0.0;
                    let hop_anim = OrganicAnim::new(320, 8);
                    let hop_seed = derive_anim_seed(self.anim_boot_seed, "helper_walk_hop");
                    let phase_rad =
                        hop_anim.phase_unit(now_ms, hop_seed, false) * std::f64::consts::PI;
                    self.helper_walk_hop_y = -(phase_rad.sin() * 4.0).round();
                    fast_motion = true;
                } else {
                    self.helper_walk_hop_y = 0.0;
                }
            } else {
                self.helper_walk_hop_y = 0.0;
            }
        } else {
            self.helper_walk_hop_y = 0.0;
        }
        fast_motion
    }

    /// Flushes any deferred single-tap chord (`Cmd+N` 300 ms window) once its deadline expires.
    /// Returns `true` if a pending chord fired and dirtied the UI.
    pub fn poll_pending_chords(&mut self, now_ms: u64) -> bool {
        let due = self
            .lock_outbox()
            .cmd_n_deadline
            .is_some_and(|deadline| now_ms >= deadline);
        if due {
            self.lock_outbox().cmd_n_deadline = None;
            self.monitor_wire.set_constellation_clock_ms(now_ms);
            let _ = self.spawn_quick_session(now_ms);
            return true;
        }
        false
    }

    /// Scrolls the active terminal scrollback viewport (`delta_lines > 0` scrolls up into history).
    pub fn scroll_terminal(&mut self, delta_lines: isize) {
        self.terminal_mut()
            .with_vt_mut(|vt| vt.scroll_lines(delta_lines));
    }

    /// Returns the live `#v16Telemetry` strip snapshot (`CTX/5H/7D/CPU/RAM/SSD`).
    #[must_use]
    pub fn telemetry(&self) -> &TelemetryStripData {
        self.terminal().telemetry()
    }

    /// Updates live `#v16Telemetry` strip values (`CTX/5H/7D/CPU/RAM/SSD`) across active & cached
    /// sessions' host metrics.
    pub fn set_telemetry(&mut self, snapshot: TelemetryStripData) {
        let was_offline = Self::session_offline_banner_visible(self.terminal());
        self.workspace.set_host_telemetry(snapshot);
        self.terminal_mut().set_telemetry(snapshot);
        if Self::session_offline_banner_visible(self.terminal()) != was_offline {
            let _ = self.sync_terminal_grid_for_current_viewport();
        }
    }

    /// Drains queued PTY actions (`session_create`, `session_resize`, `reconnect`) for `owod` dispatch.
    pub fn take_pty_actions(&mut self) -> Vec<PtyShellAction> {
        std::mem::take(&mut self.lock_outbox().pty_actions)
    }

    /// Drains queued Fleet Auth RPC actions (`switch`, `switch_confirm`, `login`, `logout`, `probe`)
    /// for `owod` `service.call` dispatch to `owo-authd`.
    pub fn take_auth_actions(&mut self) -> Vec<AuthShellAction> {
        std::mem::take(&mut self.lock_outbox().auth_actions)
    }

    /// Drains queued `owo-buddyd` RPC actions (`prop_event`) for `owod` `service.call` dispatch.
    pub fn take_buddy_actions(&mut self) -> Vec<BuddyShellAction> {
        std::mem::take(&mut self.lock_outbox().buddy_actions)
    }

    /// Drains queued `Cmd+M` System Health & Permissions actions (`updater.check`, `service.start`/
    /// `service.stop`, `<svc>.request_permission`) for `owod` dispatch.
    pub fn take_monitor_actions(&mut self) -> Vec<MonitorAction> {
        std::mem::take(&mut self.lock_outbox().monitor_actions)
    }

    /// Drains queued `owo-speak` RPC actions (`dictation_toggle`, `meeting_start`, `meeting_stop`)
    /// for `owod` `service.call` dispatch.
    pub fn take_speak_actions(&mut self) -> Vec<SpeakShellAction> {
        std::mem::take(&mut self.lock_outbox().speak_actions)
    }

    /// Drains queued Settings `Undo` / `Rollback` actions for `owod` `config.undo` / `config.rollback`.
    pub fn take_config_undo_actions(&mut self) -> Vec<ConfigUndoAction> {
        std::mem::take(&mut self.lock_outbox().config_undo_actions)
    }

    /// Synchronizes the `top_bar_brand_dot` attention tint, Settings `owod.system_health` card,
    /// and Settings `auth.mac_permissions` checklist + walkthrough from the live [`MonitorSnapshot`].
    pub fn sync_system_health_surfaces(&mut self) {
        let attention = self.monitor_wire.snapshot().fleet_attention();
        let summary = self.monitor_wire.snapshot().health_summary_line();
        let perms = self.monitor_wire.snapshot().permissions.clone();
        let guide = self.monitor_wire.snapshot().active_permission_guide.clone();
        self.top_bar.system_attention = attention;
        self.settings.set_system_health_summary(summary);
        self.settings.set_mac_permissions(perms, guide);
    }

    /// Detaches the live PTY stream for `session_id` (preserving scrollback) after `stream.close`.
    pub fn detach_pty_stream(&mut self, session_id: &str) {
        if self.left_rail.active_session_id() == session_id {
            self.terminal_mut().detach_stream();
        }
        if let Some(term) = self.workspace.session_mut(session_id) {
            term.detach_stream();
        }
    }

    /// Detaches all live PTY streams (preserving scrollback) when `owo-ptyd` restarts or drops offline.
    pub fn detach_all_pty_streams(&mut self) {
        self.workspace.detach_all();
    }

    /// Queues a rate-limited, secret-redacted workspace event for `owod` `events.emit` (`mux.*`).
    pub fn queue_mux_buddy_event(
        &mut self,
        topic: &str,
        summary: &str,
        session_id: Option<&str>,
        biome: Option<&str>,
        now_ms: u64,
    ) {
        if !topic.starts_with("mux.") {
            return;
        }
        let max_len = if topic == "mux.prompt_submitted" {
            MAX_MUX_PROMPT_SUMMARY_CHARS
        } else {
            120
        };
        let clean_summary = sanitize_mux_event_summary(summary, max_len);
        if let Some((ref prev_topic, ref prev_summary, prev_ms)) = self.last_mux_buddy_event {
            if prev_topic == topic
                && prev_summary == &clean_summary
                && now_ms.saturating_sub(prev_ms) < MUX_BUDDY_EVENT_DEDUP_MS
            {
                return;
            }
        }
        self.last_mux_buddy_event = Some((topic.to_owned(), clean_summary.clone(), now_ms));
        if self.lock_outbox().mux_buddy_events.len() >= MAX_PENDING_MUX_BUDDY_EVENTS {
            let _ = self.lock_outbox().mux_buddy_events.remove(0);
        }
        self.lock_outbox().mux_buddy_events.push(MuxBuddyEvent {
            topic: topic.to_owned(),
            summary: clean_summary,
            session_id: session_id.filter(|s| !s.is_empty()).map(str::to_owned),
            biome: biome.filter(|b| !b.is_empty()).map(str::to_owned),
        });
    }

    /// Drains queued outbound `mux.*` reaction events for `runtime_bridge.rs` (`events.emit`).
    pub fn take_mux_buddy_events(&mut self) -> Vec<MuxBuddyEvent> {
        std::mem::take(&mut self.lock_outbox().mux_buddy_events)
    }

    /// Records a ticket status change or completion (`mux.ticket_done` / `mux.ticket_updated`)
    /// and forwards it to `owo-buddyd` (which owns bubble text and dwell timing).
    pub fn notify_ticket_update(&mut self, done: bool, title: &str, now_ms: u64) {
        self.last_shell_now_ms = self.last_shell_now_ms.max(now_ms);
        if done {
            self.queue_mux_buddy_event("mux.ticket_done", title, None, None, now_ms);
        } else {
            self.queue_mux_buddy_event("mux.ticket_updated", title, None, None, now_ms);
        }
    }

    /// Returns whether Tier 2/3 profile switching requires confirmation (`auth.switch_confirm`,
    /// defaulting fail-closed to `true`).
    #[must_use]
    pub fn auth_switch_confirm_enabled(&self) -> bool {
        self.settings
            .entries()
            .iter()
            .find(|e| e.key == "auth.switch_confirm")
            .and_then(|e| e.current_value.as_bool())
            .unwrap_or(true)
    }

    fn is_live_auth_mode(&self) -> bool {
        self.live_workspace || self.top_bar.auth_live_rpc
    }

    fn canonical_authd_provider(provider_id: &str) -> String {
        match provider_id.trim().to_ascii_lowercase().as_str() {
            "github" => "gh".to_owned(),
            "ts" => "tailscale".to_owned(),
            other => other.to_owned(),
        }
    }

    fn active_auth_provider_and_profile(&self) -> Option<(String, String)> {
        let id = self.top_bar.active_auth_provider_id.as_str();
        let prov = self.top_bar.auth_providers.iter().find(|p| p.id == id)?;
        let profile = if prov.profile.trim().is_empty() {
            prov.profiles
                .first()
                .cloned()
                .unwrap_or_else(|| "default".to_owned())
        } else {
            prov.profile.clone()
        };
        Some((Self::canonical_authd_provider(&prov.id), profile))
    }

    fn trigger_auth_profile_switch(&mut self, prov_id: &str, prof: &str) -> String {
        let active_sess = self.left_rail.active_session_id().to_owned();
        let active_sessions = if active_sess.trim().is_empty() {
            Vec::new()
        } else {
            vec![active_sess.clone()]
        };
        self.lock_outbox()
            .auth_actions
            .push(AuthShellAction::Switch {
                provider: Self::canonical_authd_provider(prov_id),
                profile: prof.to_owned(),
                active_sessions,
            });
        if self.is_live_auth_mode() {
            let _ = self.top_bar.mark_provider_switching(prov_id);
            format!("rpc:auth.switch:{prov_id}:{prof}")
        } else {
            let require_confirm = self.auth_switch_confirm_enabled();
            let outcome =
                self.top_bar
                    .request_profile_switch(prov_id, prof, &active_sess, require_confirm);
            format!("{outcome:?}")
        }
    }

    fn trigger_auth_handoff_confirm(&mut self, approve: bool) -> String {
        if let Some(handoff_id) = self
            .top_bar
            .pending_handoff
            .as_ref()
            .and_then(|h| h.handoff_id.clone())
        {
            self.lock_outbox()
                .auth_actions
                .push(AuthShellAction::SwitchConfirm {
                    handoff_id,
                    approve,
                });
        }
        if self.is_live_auth_mode() {
            if approve {
                if let Some(prov_id) = self
                    .top_bar
                    .pending_handoff
                    .as_ref()
                    .map(|h| h.provider_id.clone())
                {
                    let _ = self.top_bar.mark_provider_switching(&prov_id);
                }
                "rpc:auth.switch_confirm:approve".to_owned()
            } else {
                self.top_bar.cancel_pending_handoff();
                "rpc:auth.switch_confirm:cancel".to_owned()
            }
        } else if approve {
            let confirmed = self.top_bar.confirm_pending_handoff();
            format!("{confirmed:?}")
        } else {
            self.top_bar.cancel_pending_handoff();
            "cancelled".to_owned()
        }
    }

    fn trigger_auth_relogin(&mut self) -> String {
        let active_id = self.top_bar.active_auth_provider_id.clone();
        if let Some((provider, profile)) = self.active_auth_provider_and_profile() {
            self.lock_outbox()
                .auth_actions
                .push(AuthShellAction::Login {
                    provider: provider.clone(),
                    profile,
                });
            self.lock_outbox()
                .auth_actions
                .push(AuthShellAction::Probe {
                    provider: Some(provider),
                    profile: None,
                });
        }
        if !self.is_live_auth_mode() {
            let _ = self.top_bar.relogin_active_provider();
        }
        active_id
    }

    fn trigger_auth_logout_or_expire(&mut self) -> String {
        if self.live_workspace || self.top_bar.live_mode {
            return String::new();
        }
        let active_id = self.top_bar.active_auth_provider_id.clone();
        if let Some((provider, profile)) = self.active_auth_provider_and_profile() {
            self.lock_outbox()
                .auth_actions
                .push(AuthShellAction::Logout {
                    provider,
                    profile: Some(profile),
                });
        }
        if !self.is_live_auth_mode() {
            let _ = self.top_bar.simulate_expired_active_provider();
        }
        active_id
    }

    /// Returns `true` if a `Cmd+R` / `Cmd+Shift+R` refresh request is waiting to be drained.
    #[must_use]
    pub fn has_pending_refresh(&self) -> bool {
        self.lock_outbox().refresh.is_some()
    }

    /// Drains any pending user refresh / binary hot-reload request queued by `Cmd+R` or `Cmd+Shift+R`.
    pub fn take_refresh_request(&mut self) -> Option<RefreshRequest> {
        self.lock_outbox().refresh.take()
    }

    fn queue_refresh_request(&mut self, req: RefreshRequest) {
        let current = self.lock_outbox().refresh;
        self.lock_outbox().refresh = match (current, req) {
            (Some(RefreshRequest::ForceBinaryReload), _)
            | (_, RefreshRequest::ForceBinaryReload) => Some(RefreshRequest::ForceBinaryReload),
            (_, RefreshRequest::LiveRefresh) => Some(RefreshRequest::LiveRefresh),
        };
    }

    #[must_use]
    pub const fn top_bar(&self) -> &TopBarState {
        &self.top_bar
    }

    pub fn top_bar_mut(&mut self) -> &mut TopBarState {
        &mut self.top_bar
    }

    /// Read-only Screensaver phase mirror for `#404` habitat roaming and biome-poof FX.
    #[must_use]
    pub const fn screensaver_phase(&self) -> crate::screensaver::ScreensaverPhase {
        self.screensaver_phase
    }

    /// Read-only Screensaver Buddy roaming & biome-poof state machine (`#404`).
    #[must_use]
    pub const fn screensaver_roam(&self) -> &crate::screensaver_roam::ScreensaverRoamState {
        &self.screensaver_roam
    }

    /// Requested low-power Fun ambient pacing for Screensaver roaming (`20 Hz`) or poof/hop
    /// bursts (`60 Hz`), or `None` when Buddy is dormant in the habitat (`#404`).
    #[must_use]
    pub fn screensaver_roam_pacing(
        &self,
        now_ms: u64,
    ) -> Option<crate::frame_pacing::FunAmbientState> {
        if !self.habitat_active() || self.habitat_has_shm_quad || self.reduce_motion() {
            return None;
        }
        self.screensaver_roam.pacing_state(now_ms)
    }

    /// Updates Screensaver lifecycle phase at explicit monotonic `now_ms` and triggers immediate
    /// entry/exit biome poof transitions without blocking input (`0ms`).
    pub fn sync_screensaver_phase_at(
        &mut self,
        phase: crate::screensaver::ScreensaverPhase,
        now_ms: u64,
    ) -> bool {
        self.screensaver_phase = phase;
        self.last_shell_now_ms = self.last_shell_now_ms.max(now_ms);
        let show_habitat = self.show_habitat();
        let reduce = self.reduce_motion();
        let roam_allowed =
            show_habitat && self.buddy_enabled && !self.habitat_has_shm_quad && !reduce;
        if !roam_allowed {
            let reset = self.screensaver_roam.reset_dormant();
            if reset {
                self.anim_dirty = true;
            }
            return reset;
        }
        if phase != crate::screensaver::ScreensaverPhase::Active
            && !self.screensaver_roam.is_active()
        {
            return false;
        }
        let layout = self.build_screensaver_roam_layout(
            self.last_viewport.0,
            self.last_viewport.1,
            &self.last_hit_rects,
            now_ms,
        );
        let poof_ms =
            biome_art::biome_poof_duration_ms(self.pack_store.biome_art(&self.active_biome_id));
        let changed = self.screensaver_roam.sync_phase(
            phase,
            poof_ms,
            crate::screensaver_roam::RoamTickCtx {
                show_habitat,
                buddy_enabled: self.buddy_enabled && !self.habitat_has_shm_quad,
                reduce_motion: reduce,
                now_ms,
                anim_seed: self.anim_boot_seed,
                layout: &layout,
            },
        );
        if changed {
            self.anim_dirty = true;
        }
        changed
    }

    /// Advances only Screensaver roaming & poof state at `now_ms` (zero allocations / zero
    /// `RwLock` reads when `!show_habitat`, `!buddy_enabled`, `Reduce Motion`, or dormant).
    pub fn tick_screensaver_roam(&mut self, now_ms: u64) -> bool {
        let viewport = self.last_viewport;
        let hit_rects = std::mem::take(&mut self.last_hit_rects);
        let biome_id = self.active_biome_id.clone();
        let active = self.sync_and_tick_screensaver_roam(viewport, &hit_rects, now_ms, &biome_id);
        self.last_hit_rects = hit_rects;
        active
    }

    fn sync_and_tick_screensaver_roam(
        &mut self,
        viewport: (u32, u32),
        hit_rects: &[LayoutRect],
        now_ms: u64,
        biome_id: &str,
    ) -> bool {
        let show_habitat = self.show_habitat();
        let reduce = self.reduce_motion();
        let roam_allowed =
            show_habitat && self.buddy_enabled && !self.habitat_has_shm_quad && !reduce;
        if !roam_allowed {
            if self.screensaver_roam.reset_dormant() {
                self.anim_dirty = true;
            }
            return false;
        }
        if self.screensaver_phase != crate::screensaver::ScreensaverPhase::Active
            && !self.screensaver_roam.is_active()
        {
            return false;
        }
        let layout = self.build_screensaver_roam_layout(viewport.0, viewport.1, hit_rects, now_ms);
        let poof_ms = biome_art::biome_poof_duration_ms(self.pack_store.biome_art(biome_id));
        let ctx = crate::screensaver_roam::RoamTickCtx {
            show_habitat,
            buddy_enabled: true,
            reduce_motion: false,
            now_ms,
            anim_seed: self.anim_boot_seed,
            layout: &layout,
        };
        let sync_changed = self
            .screensaver_roam
            .sync_phase(self.screensaver_phase, poof_ms, ctx);
        let was_active = self.screensaver_roam.is_active();
        let tick_active = self.screensaver_roam.tick(ctx);
        if sync_changed || (was_active && !tick_active) {
            self.anim_dirty = true;
        }
        tick_active
    }

    fn build_screensaver_roam_layout(
        &self,
        logical_width: u32,
        logical_height: u32,
        hit_rects: &[LayoutRect],
        now_ms: u64,
    ) -> crate::screensaver_roam::RoamLayoutSnapshot {
        use crate::left_rail::HABITAT_STAGE_MIN_X;
        use crate::screensaver_roam::{
            RoamLayoutSnapshot, RoamLedge, RoamLedgeKind, SessionCardAnchor,
            STREAMING_OUTPUT_COOLDOWN_MS,
        };
        use crate::terminal_surface::telemetry_frame_rect;

        let vw = f64::from(logical_width.max(320));
        let vh = f64::from(logical_height.max(240));
        let layout = compute_v16_layout(logical_width, logical_height, self.right_panel.is_open);
        let [tx, ty, tw, th] = layout.top_bar;
        let [lx, ly, lw, _lh] = layout.left_rail;
        let [cx, cy, cw, ch] = layout.terminal;
        let top_bar = Rect::new(tx, ty, tw, th);
        let term_pane = Rect::new(cx, cy, cw, ch);
        let main_term = main_frame_rect(term_pane);
        let tele_bar = telemetry_frame_rect(term_pane);

        let pad = 10.0;
        let inner_w = (lw - pad * 2.0).max(32.0);
        let stage_rect = Rect::new(lx + pad, ly + pad, inner_w, STATUS_STRIP_HEIGHT);
        let max_local_x = (stage_rect.width - 62.0).max(HABITAT_STAGE_MIN_X);
        let clamped_x = self
            .left_rail
            .habitat()
            .x
            .clamp(HABITAT_STAGE_MIN_X, max_local_x)
            .min((stage_rect.width - 40.0).max(0.0));
        let habitat_buddy_pos = (
            stage_rect.x + clamped_x,
            stage_rect.bottom() - 14.0 - 40.0 + self.left_rail.habitat().hop_y,
        );

        let mut ledges = Vec::with_capacity(8);
        ledges.push(RoamLedge {
            kind: RoamLedgeKind::TopBar,
            x_min: top_bar.x + 12.0,
            x_max: (top_bar.right() - 12.0).max(top_bar.x + 52.0),
            surface_y: top_bar.bottom(),
        });
        ledges.push(RoamLedge {
            kind: RoamLedgeKind::PanelDivider,
            x_min: main_term.x + 8.0,
            x_max: (main_term.right() - 8.0).max(main_term.x + 48.0),
            surface_y: main_term.y,
        });
        if tele_bar.width > 48.0 && tele_bar.height > 0.0 {
            ledges.push(RoamLedge {
                kind: RoamLedgeKind::BottomBar,
                x_min: tele_bar.x + 8.0,
                x_max: (tele_bar.right() - 8.0).max(tele_bar.x + 48.0),
                surface_y: tele_bar.y,
            });
        }

        let mut busy_alert_cards = Vec::new();
        let mut right_panel_cards = Vec::new();
        for rect in hit_rects {
            if let Some(sid) = rect.id.strip_prefix("session_tile_") {
                let r = Rect::new(rect.x, rect.y, rect.width, rect.height);
                if r.width >= 48.0 {
                    ledges.push(RoamLedge {
                        kind: RoamLedgeKind::SessionCard,
                        x_min: r.x + 4.0,
                        x_max: (r.right() - 4.0).max(r.x + 44.0),
                        surface_y: r.y,
                    });
                }
                if let Some(sess) = self.left_rail.sessions().iter().find(|s| s.id == sid) {
                    let is_alert = matches!(
                        sess.status,
                        SessionStatus::NeedsAttention | SessionStatus::Error
                    ) || sess.is_disconnected();
                    let is_busy = matches!(
                        sess.status,
                        SessionStatus::Running | SessionStatus::Thinking
                    );
                    if is_alert || is_busy {
                        busy_alert_cards.push(SessionCardAnchor { rect: r, is_alert });
                    }
                }
            } else if self.right_panel.is_open
                && rect.kind.as_deref() == Some("panel_item")
                && rect.width >= 40.0
                && rect.height >= 20.0
            {
                right_panel_cards.push(Rect::new(rect.x, rect.y, rect.width, rect.height));
            }
        }
        if self.right_panel.is_open && right_panel_cards.is_empty() {
            if let Some([rx, ry, rw, rh]) = layout.right_panel {
                right_panel_cards.push(Rect::new(
                    rx + 8.0,
                    ry + 72.0,
                    (rw - 16.0).max(40.0),
                    (rh * 0.25).clamp(48.0, 120.0),
                ));
            }
        }

        let grid_rect = self.terminal().grid_content_rect(term_pane);
        let terminal_viewport =
            (grid_rect.width > 40.0 && grid_rect.height > 40.0).then_some(grid_rect);
        let terminal_cursor = self
            .terminal()
            .surface()
            .cursor_viewport_rect_in_rect(self.terminal().grid_content_rect(term_pane));
        let terminal_line_height = self
            .terminal()
            .surface()
            .cell_metrics()
            .line_height
            .max(12.0);
        let terminal_streaming_active = self
            .last_pty_output_ms
            .is_some_and(|ts| now_ms.saturating_sub(ts) < STREAMING_OUTPUT_COOLDOWN_MS);

        RoamLayoutSnapshot {
            viewport_w: vw,
            viewport_h: vh,
            habitat_buddy_pos,
            ledges,
            busy_alert_cards,
            terminal_viewport,
            terminal_cursor,
            terminal_line_height,
            terminal_streaming_active,
            right_panel_cards,
        }
    }

    #[must_use]
    pub const fn left_rail(&self) -> &LeftRailState {
        &self.left_rail
    }

    pub fn left_rail_mut(&mut self) -> &mut LeftRailState {
        &mut self.left_rail
    }

    #[must_use]
    pub fn terminal(&self) -> &TerminalSession {
        self.workspace.active_session()
    }

    pub fn terminal_mut(&mut self) -> &mut TerminalSession {
        self.workspace.active_session_mut()
    }

    fn session_offline_banner_visible(term: &TerminalSession) -> bool {
        term.telemetry().link_offline
            || term.link_state() != crate::left_rail::SessionLinkState::Connected
    }

    fn session_grid_point(
        term: &TerminalSession,
        pane: Rect,
        pt: (f64, f64),
    ) -> Option<(u16, u16)> {
        term.surface()
            .point_to_grid_cell_in_rect(term.grid_content_rect(pane), pt)
    }

    fn encode_session_mouse(
        term: &TerminalSession,
        pane: Rect,
        pt: (f64, f64),
        button: TerminalMouseButton,
        action: TerminalMouseAction,
        mods: TerminalModifiers,
    ) -> Option<Vec<u8>> {
        let (vis_row, col) = Self::session_grid_point(term, pane, pt)?;
        let (cols, rows, modes) = term.with_vt(|vt| (vt.cols(), vt.rows(), vt.modes()));
        crate::terminal_input::encode_mouse_event(
            button, action, mods, col, vis_row, cols, rows, modes,
        )
    }

    fn apply_session_theme(term: &mut TerminalSession, theme: &crate::palette::ResolvedTheme) {
        term.with_vt_mut(|vt| vt.set_palette(crate::terminal_vt::vt_palette_from_theme(theme)));
    }

    pub(crate) fn link_at(&self, row: u16, col: u16) -> Option<crate::terminal_link::Activation> {
        let text = self.terminal().link_at(row, col)?;
        Some(crate::terminal_link::Activation {
            row,
            col,
            session: self.left_rail().active_session_id().into(),
            text,
        })
    }

    pub(crate) fn resolve_link(&self, text: &str) -> Option<String> {
        let screen = self.terminal();
        let fallback = self.active_session_cwd();
        let session_host = self
            .left_rail()
            .active_session()
            .map(|s| s.host.as_str())
            .unwrap_or("");
        crate::terminal_link::resolve_link_with_context(
            text,
            &crate::terminal_link::LinkResolveContext {
                cwd: screen.surface().cwd(),
                cwd_host: screen.surface().cwd_host(),
                session_host,
                local_hostname: self.local_hostname(),
                fallback_cwd: fallback,
            },
        )
    }

    #[must_use]
    pub fn terminal_for_session(&self, session_id: &str) -> Option<&TerminalSession> {
        self.workspace.session(session_id)
    }

    /// Updates a session's live observed `ctx_pct` (`0..=100`) on both its terminal telemetry
    /// strip and its left-rail metadata, and synchronizes the active session's Monitor projection.
    /// Ignored while explicit telemetry (`ptyd.telemetry`/`ptyd.usage`) owns `session_id`.
    pub fn set_session_ctx_pct(&mut self, session_id: &str, ctx_pct: u8) -> bool {
        if self.session_ledger.has_explicit_telemetry(session_id) {
            return false;
        }
        let clamped = ctx_pct.min(100);
        self.ensure_ledger_tracked(session_id);
        let _ = self
            .session_ledger
            .set_fallback_ctx_pct(session_id, clamped);
        self.project_session_ctx_pct(session_id, Some(clamped))
    }

    /// Clears a session's `ctx_pct` back to `None` (e.g. when returning to a plain shell).
    /// Ignored while explicit telemetry (`ptyd.telemetry`/`ptyd.usage`) owns `session_id`.
    pub fn clear_session_ctx_pct(&mut self, session_id: &str) -> bool {
        if self.session_ledger.has_explicit_telemetry(session_id) {
            return false;
        }
        let _ = self.session_ledger.clear_fallback_ctx_pct(session_id);
        self.project_session_ctx_pct(session_id, None)
    }

    fn project_session_ctx_pct(&mut self, session_id: &str, ctx_pct: Option<u8>) -> bool {
        let clamped = ctx_pct.map(|p| p.min(100));
        let mut changed = self.left_rail.set_session_ctx_pct(session_id, clamped);
        let term = self.workspace.session_mut(session_id);
        if let Some(term) = term {
            let mut tele = *term.telemetry();
            if tele.ctx_pct != clamped {
                tele.ctx_pct = clamped;
                term.set_telemetry(tele);
                changed = true;
            }
        }
        if self.left_rail.active_session_id() == session_id {
            self.sync_active_agent_telemetry();
        }
        changed
    }

    /// Records a Layer-A VT footer/OSC `ctx_pct` reading stamped at `now_ms`, updating
    /// [`SessionLedger`] and projecting onto left-rail/terminal telemetry unless explicit
    /// telemetry owns `session_id`.
    pub(crate) fn record_layer_a_ctx(
        &mut self,
        session_id: &str,
        ctx_pct: u8,
        now_ms: u64,
    ) -> bool {
        if self.session_ledger.has_explicit_telemetry(session_id) {
            return false;
        }
        self.ensure_ledger_tracked(session_id);
        let clamped = ctx_pct.min(100);
        let _ = self
            .session_ledger
            .record_layer_a_ctx(session_id, clamped, now_ms);
        self.project_session_ctx_pct(session_id, Some(clamped))
    }

    /// Reconciles a Layer-B (`LiveDataPoller`) telemetry tick through [`SessionLedger`] while
    /// split-borrowing the live terminal for lazy stale-TTL footer fallback inspection.
    pub(crate) fn apply_layer_b_probe<F>(
        &mut self,
        session_id: &str,
        probe: LayerBProbe<'_>,
        live_footer_ctx: F,
    ) -> LayerBOutcome
    where
        F: FnOnce(&TerminalSession, &str) -> Option<u8>,
    {
        self.ensure_ledger_tracked(session_id);
        let term_ref = self.workspace.session(session_id);
        let outcome = self
            .session_ledger
            .apply_layer_b_probe(session_id, probe, |canonical| {
                term_ref.and_then(|t| live_footer_ctx(t, canonical))
            });
        if let LayerBOutcome::Applied {
            ref effective_agent,
            effective_ctx_pct,
            ..
        } = outcome
        {
            let _ = self
                .left_rail
                .set_session_agent_profile(session_id, effective_agent);
            let _ = self.project_session_ctx_pct(session_id, effective_ctx_pct);
        }
        outcome
    }

    /// Updates a session's detected open/canonical agent profile (`agy`/`claude`/`codex`/`gemini`/
    /// `opencode`/`aider`/`kimi`/`grok`/`shell`, plus custom manifests) and projects matching quota.
    pub fn set_session_agent_profile(&mut self, session_id: &str, profile_id: &str) -> bool {
        let prev_slug = self
            .left_rail
            .sessions()
            .iter()
            .find(|s| s.id == session_id)
            .map(|s| normalize_agent_slug(&s.agent_type));
        let changed = self
            .left_rail
            .set_session_agent_profile(session_id, profile_id);
        let next_slug = normalize_agent_slug(profile_id);
        if next_slug == "shell"
            || next_slug == "print"
            || prev_slug.as_deref().is_some_and(|prev| prev != next_slug)
        {
            let _ = self.clear_session_ctx_pct(session_id);
        }
        if self.left_rail.active_session_id() == session_id {
            self.sync_active_agent_telemetry();
        }
        changed
    }

    /// Updates the per-provider quota cache (e.g. `agy`, `claude`, `codex`, or custom agents).
    ///
    /// When `authoritative` is `true` (sourced from `auth:quota` `StateTable`), it overrides CLI
    /// fallback readings for that provider until updated again; non-authoritative CLI fallbacks
    /// never overwrite an authoritative entry.
    pub fn set_provider_quota(
        &mut self,
        mut quota: ProviderQuotaReading,
        authoritative: bool,
    ) -> bool {
        let slug = normalize_agent_slug(&quota.provider);
        if slug == "shell" || slug == "print" {
            return false;
        }
        quota.provider = slug.clone();
        if authoritative {
            self.authoritative_quota_providers.insert(slug.clone());
        } else if self.authoritative_quota_providers.contains(&slug) {
            return false;
        }
        let changed = self.provider_quotas.get(&slug) != Some(&quota);
        if changed {
            self.provider_quotas.insert(slug, quota);
        }
        self.sync_active_agent_telemetry();
        changed
    }

    /// Returns the cached [`ProviderQuotaReading`] for `provider` (normalized), if any.
    #[must_use]
    pub fn provider_quota(&self, provider: &str) -> Option<&ProviderQuotaReading> {
        let slug = normalize_agent_slug(provider);
        self.provider_quotas.get(&slug)
    }

    /// Returns explicit [`SessionTelemetry`] stored for `session_id`, if active.
    #[must_use]
    pub fn session_telemetry(&self, session_id: &str) -> Option<&SessionTelemetry> {
        self.session_ledger.explicit_telemetry(session_id)
    }

    /// Returns `true` while explicit `ptyd.telemetry`/`ptyd.usage` owns `session_id`.
    #[must_use]
    pub fn has_explicit_session_telemetry(&self, session_id: &str) -> bool {
        self.session_ledger.has_explicit_telemetry(session_id)
    }

    /// Returns all session IDs currently holding explicit telemetry records.
    #[must_use]
    pub fn explicit_telemetry_session_ids(&self) -> Vec<String> {
        self.session_ledger.explicit_telemetry_session_ids()
    }

    /// Clears all explicit telemetry records (e.g. when `ptyd.telemetry` is removed).
    pub fn clear_all_explicit_session_telemetry(&mut self) -> bool {
        let ids = self.explicit_telemetry_session_ids();
        let mut changed = false;
        for sid in ids {
            changed |= self.clear_session_explicit_telemetry(&sid);
        }
        changed
    }

    /// Returns in-band VT OSC metadata (`OSC 7501`/`9;4`/`7577`) stored for `session_id`.
    #[must_use]
    pub fn session_vt_telemetry(&self, session_id: &str) -> Option<&SessionVtTelemetry> {
        self.session_ledger.vt_telemetry(session_id)
    }

    /// Stores validated explicit [`SessionTelemetry`] for `session_id`, atomically updating
    /// `agent_type` (without clearing `ctx_pct`), `ctx_pct`, and active Monitor/strip projections.
    pub fn set_session_explicit_telemetry(
        &mut self,
        session_id: &str,
        telemetry: SessionTelemetry,
    ) -> bool {
        self.set_session_explicit_telemetry_with_null(session_id, telemetry, false)
            .unwrap_or(false)
    }

    pub(crate) fn set_session_explicit_telemetry_with_null(
        &mut self,
        session_id: &str,
        telemetry: SessionTelemetry,
        explicit_ctx_null: bool,
    ) -> Result<bool, TelemetryRejectReason> {
        self.ensure_ledger_tracked(session_id);
        let mut changed =
            self.session_ledger
                .set_explicit_telemetry(session_id, telemetry, explicit_ctx_null)?;
        changed |= self.project_explicit_telemetry(session_id);
        Ok(changed)
    }

    pub(crate) fn apply_session_explicit_usage(
        &mut self,
        session_id: &str,
        telemetry: SessionTelemetry,
        explicit_ctx_null: bool,
    ) -> Result<ExplicitUsageOutcome, TelemetryRejectReason> {
        self.ensure_ledger_tracked(session_id);
        match self
            .session_ledger
            .apply_explicit_usage(session_id, telemetry, explicit_ctx_null)?
        {
            ExplicitUsageOutcome::IgnoredStale => Ok(ExplicitUsageOutcome::IgnoredStale),
            ExplicitUsageOutcome::Applied { mut changed } => {
                changed |= self.project_explicit_telemetry(session_id);
                Ok(ExplicitUsageOutcome::Applied { changed })
            }
        }
    }

    fn project_explicit_telemetry(&mut self, session_id: &str) -> bool {
        let mut changed = false;
        let explicit_agent = self
            .session_ledger
            .explicit_telemetry(session_id)
            .and_then(|t| t.agent.as_deref())
            .map(normalize_agent_slug)
            .filter(|s| s != "shell" && s != "print");
        let eff_ctx = self.session_ledger.effective_ctx_pct(session_id);
        if let Some(ref agent) = explicit_agent {
            changed |= self.left_rail.set_session_agent_profile(session_id, agent);
        }
        changed |= self.project_session_ctx_pct(session_id, eff_ctx);
        if self.left_rail.active_session_id() == session_id {
            self.sync_active_agent_telemetry();
        }
        changed
    }

    /// Clears explicit [`SessionTelemetry`] for `session_id` (e.g. on `clear: true`), resetting
    /// `ctx_pct` and active Monitor projections so legacy fallback can resume cleanly.
    pub fn clear_session_explicit_telemetry(&mut self, session_id: &str) -> bool {
        let removed = self.session_ledger.clear_explicit_telemetry(session_id);
        let ctx_cleared = self.clear_session_ctx_pct(session_id);
        if self.left_rail.active_session_id() == session_id {
            if !self.live_workspace {
                self.clear_monitor_explicit_detail_fields();
            }
            self.sync_active_agent_telemetry();
        }
        removed || ctx_cleared
    }

    /// Updates in-band VT OSC metadata (`OSC 7501` attention/progress, `OSC 9;4` progress,
    /// `OSC 7577` resume token) for `session_id` without disabling legacy Layer B `ctx_pct` fallback.
    pub fn set_session_vt_telemetry(&mut self, session_id: &str, meta: SessionVtTelemetry) -> bool {
        self.ensure_ledger_tracked(session_id);
        let changed = self.session_ledger.set_vt_telemetry(session_id, meta);
        if changed && self.left_rail.active_session_id() == session_id {
            if !self.live_workspace {
                self.clear_monitor_explicit_detail_fields();
            }
            self.sync_active_agent_telemetry();
        }
        changed
    }

    fn clear_monitor_explicit_detail_fields(&mut self) {
        let snap = self.monitor_wire.snapshot_mut();
        snap.model = None;
        snap.cost_usd = None;
        snap.tokens = None;
        snap.progress = None;
        snap.attention_kind = None;
        snap.attention_message = None;
    }

    /// Projects ONLY the active session's canonical provider telemetry (`CTX`, `5H`, `7D`, `PACE`,
    /// `model`, `cost_usd`, tokens, `progress`, attention metadata, reset labels) onto the bottom
    /// bar and `⌘M` System Monitor. Plain shells without explicit telemetry and print tiles clear
    /// all agent telemetry cells cleanly to `None`.
    pub fn sync_active_agent_telemetry(&mut self) {
        if !self.live_workspace
            && self.provider_quotas.is_empty()
            && !self.session_ledger.has_any_telemetry()
        {
            return;
        }
        let Some(active) = self.left_rail.active_session().cloned() else {
            let snap = self.monitor_wire.snapshot_mut();
            snap.has_agent_telemetry = false;
            snap.session_label.clear();
            snap.ctx_pct = None;
            snap.pace_5h_pct = None;
            snap.pace_7d_pct = None;
            snap.pace_delta_pct = None;
            snap.pace_5h_reset = None;
            snap.pace_7d_reset = None;
            snap.model = None;
            snap.cost_usd = None;
            snap.tokens = None;
            snap.progress = None;
            snap.attention_kind = None;
            snap.attention_message = None;
            return;
        };
        let explicit = self.session_ledger.explicit_telemetry(&active.id).cloned();
        let vt_meta = self.session_ledger.vt_telemetry(&active.id).cloned();
        let slug = explicit
            .as_ref()
            .and_then(|t| t.agent.as_deref())
            .map(normalize_agent_slug)
            .filter(|s| s != "shell")
            .unwrap_or_else(|| normalize_agent_slug(&active.agent_type));
        let is_plain_shell = active.kind.is_non_pty()
            || slug == "print"
            || (slug == "shell" && explicit.is_none() && vt_meta.is_none());

        let mut tele = *self.terminal().telemetry();
        if is_plain_shell {
            tele.ctx_pct = None;
            tele.five_h_pct = None;
            tele.seven_d_pct = None;
            tele.pace_delta_pct = None;
            self.terminal_mut().set_telemetry(tele);

            let snap = self.monitor_wire.snapshot_mut();
            snap.has_agent_telemetry = false;
            snap.session_label.clear();
            snap.ctx_pct = None;
            snap.pace_5h_pct = None;
            snap.pace_7d_pct = None;
            snap.pace_delta_pct = None;
            snap.pace_5h_reset = None;
            snap.pace_7d_reset = None;
            snap.model = None;
            snap.cost_usd = None;
            snap.tokens = None;
            snap.progress = None;
            snap.attention_kind = None;
            snap.attention_message = None;
            return;
        }

        let quota = explicit
            .as_ref()
            .and_then(|t| t.quota.clone())
            .or_else(|| self.provider_quotas.get(&slug).cloned());
        let ctx_pct = if explicit.is_some() {
            self.session_ledger.effective_ctx_pct(&active.id)
        } else {
            active.ctx_pct
        };
        tele.ctx_pct = ctx_pct;
        tele.five_h_pct = quota.as_ref().and_then(|q| q.five_h_pct);
        tele.seven_d_pct = quota.as_ref().and_then(|q| q.seven_d_pct);
        tele.pace_delta_pct = quota.as_ref().and_then(|q| q.pace_delta_pct);
        self.terminal_mut().set_telemetry(tele);

        let snap = self.monitor_wire.snapshot_mut();
        snap.ctx_pct = ctx_pct;
        snap.pace_5h_pct = tele.five_h_pct;
        snap.pace_7d_pct = tele.seven_d_pct;
        snap.pace_delta_pct = tele.pace_delta_pct;
        snap.pace_5h_reset = quota.as_ref().and_then(|q| q.five_h_reset_label.clone());
        snap.pace_7d_reset = quota.as_ref().and_then(|q| q.seven_d_reset_label.clone());
        snap.model = explicit.as_ref().and_then(|t| t.model.clone());
        snap.cost_usd = explicit.as_ref().and_then(|t| t.cost_usd);
        snap.tokens = explicit.as_ref().and_then(|t| t.tokens);
        snap.progress = vt_meta
            .as_ref()
            .and_then(|v| v.progress)
            .or_else(|| explicit.as_ref().and_then(|t| t.progress));
        snap.attention_kind = vt_meta
            .as_ref()
            .and_then(|v| v.attention_kind)
            .or_else(|| explicit.as_ref().and_then(|t| t.attention_kind));
        snap.attention_message = vt_meta
            .as_ref()
            .and_then(|v| v.attention_message.clone())
            .or_else(|| explicit.as_ref().and_then(|t| t.attention_message.clone()));
        let has_any = snap.has_any_agent_telemetry();
        snap.has_agent_telemetry = has_any;
        if has_any {
            let prov_upper = slug.to_ascii_uppercase();
            let ws_upper = active.workspace.to_ascii_uppercase();
            snap.session_label = format!("{ws_upper} · {prov_upper}");
        } else {
            snap.session_label.clear();
        }
    }

    #[must_use]
    pub const fn right_panel(&self) -> &RightPanelState {
        &self.right_panel
    }

    pub fn right_panel_mut(&mut self) -> &mut RightPanelState {
        &mut self.right_panel
    }

    #[must_use]
    pub const fn monitor_wire(&self) -> &MonitorWireState {
        &self.monitor_wire
    }

    pub fn monitor_wire_mut(&mut self) -> &mut MonitorWireState {
        &mut self.monitor_wire
    }

    #[must_use]
    pub const fn settings(&self) -> &SettingsViewState {
        &self.settings
    }

    pub fn settings_mut(&mut self) -> &mut SettingsViewState {
        &mut self.settings
    }

    #[must_use]
    pub const fn pack_store(&self) -> &DisplayPackStore {
        &self.pack_store
    }

    pub fn pack_store_mut(&mut self) -> &mut DisplayPackStore {
        &mut self.pack_store
    }

    #[must_use]
    pub fn biome_art(&self, biome_id: &str) -> Option<&BiomeArtHandle> {
        self.pack_store.biome_art(biome_id)
    }

    #[must_use]
    pub const fn palette_registry(&self) -> &PaletteRegistry {
        self.pack_store.palettes()
    }

    pub fn palette_registry_mut(&mut self) -> &mut PaletteRegistry {
        self.pack_store.palettes_mut()
    }

    #[must_use]
    pub const fn buddy_catalog(&self) -> &BuddyCatalog {
        self.pack_store.buddies()
    }

    pub fn buddy_catalog_mut(&mut self) -> &mut BuddyCatalog {
        self.pack_store.buddies_mut()
    }

    /// Non-fatal pack/palette validation notices recorded during the latest runtime pack load.
    #[must_use]
    pub fn pack_load_notices(&self) -> &[String] {
        self.pack_store.notices()
    }

    /// Returns `true` when at least one runtime pixel biome or buddy pack is loaded.
    #[must_use]
    pub fn has_fun_packs(&self) -> bool {
        self.pack_store.has_fun_packs()
    }

    /// Scans `owo_home` for custom minimal palettes (`$OWO_HOME/global/palettes/*.json`) and
    /// runtime packs (`$OWO_HOME/packs/`, `$OWO_HOME/buddy/global/buddies/`,
    /// `$OWO_HOME/buddy/products/mux/`).
    pub fn load_runtime_packs_from(&mut self, owo_home: &Path) -> RuntimePackLoadReport {
        self.last_pack_owo_home = Some(owo_home.to_path_buf());
        let report = self.pack_store.load_runtime_packs_from(owo_home);
        let biome_ids: Vec<String> = self
            .pack_store
            .palettes()
            .all_biomes()
            .into_iter()
            .map(|d| d.id.clone())
            .collect();
        self.settings.sync_available_biomes(&biome_ids);
        self.settings
            .sync_available_color_schemes(self.pack_store.color_schemes());
        self.top_bar.sync_biomes(self.pack_store.palettes());
        report
    }

    fn persist_custom_color_scheme_file(
        &mut self,
        slug: &str,
        payload: &Value,
    ) -> Result<String, String> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SAVE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

        let raw_json =
            serde_json::to_string_pretty(payload).map_err(|e| format!("encode JSON: {e}"))?;
        let preset = owo_packs::parse_named_custom_palette_json(&raw_json)
            .map_err(|e| e.to_three_part_message())?;
        if preset.id != slug.trim().to_ascii_lowercase() {
            return Err(format!(
                "palette payload id '{}' does not match requested slug '{slug}'",
                preset.id
            ));
        }

        let owo_home = resolve_owo_home(self.last_pack_owo_home.as_deref())
            .map_err(|e| format!("resolve OWO_HOME: {e}"))?;
        let global_dir = owo_home.join("global");
        let palettes_dir = global_dir.join("palettes");

        let ensure_private_real_dir = |dir: &Path| -> Result<(), String> {
            match std::fs::symlink_metadata(dir) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        return Err(format!(
                            "refusing symlink or non-directory at '{}'",
                            dir.display()
                        ));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(dir)
                        .map_err(|e| format!("create dir '{}': {e}", dir.display()))?;
                }
                Err(err) => {
                    return Err(format!("stat '{}': {err}", dir.display()));
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| format!("chmod 0700 '{}': {e}", dir.display()))?;
            }
            Ok(())
        };

        ensure_private_real_dir(&owo_home)?;
        ensure_private_real_dir(&global_dir)?;
        ensure_private_real_dir(&palettes_dir)?;

        let target = palettes_dir.join(format!("{}.json", preset.id));
        match std::fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
                return Err(format!(
                    "refusing symlink or non-file target '{}'",
                    target.display()
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("stat target '{}': {err}", target.display())),
        }

        let seq = SAVE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = palettes_dir.join(format!(".{}.{}.{seq}.tmp", preset.id, std::process::id()));
        let write_result: Result<(), String> = (|| {
            #[cfg(unix)]
            let mut file = {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&tmp)
                    .map_err(|e| format!("create temp palette: {e}"))?
            };
            #[cfg(not(unix))]
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| format!("create temp palette: {e}"))?;
            file.write_all(raw_json.as_bytes())
                .map_err(|e| format!("write palette: {e}"))?;
            file.sync_all().map_err(|e| format!("fsync palette: {e}"))?;
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }

        if let Err(err) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("rename palette: {err}"));
        }
        #[cfg(unix)]
        if let Ok(dir_file) = std::fs::File::open(&palettes_dir) {
            let _ = dir_file.sync_all();
        }

        let saved_id = preset.id.clone();
        self.pack_store.palettes_mut().register_color_scheme(preset);
        self.settings
            .sync_available_color_schemes(self.pack_store.color_schemes());
        self.top_bar.sync_biomes(self.pack_store.palettes());
        Ok(saved_id)
    }

    /// Selects a helper buddy by canonical or runtime-loaded pack ID.
    pub fn select_helper_buddy(&mut self, buddy_id: &str) -> bool {
        if self.pack_store.buddies().has_buddy(buddy_id) {
            self.left_rail.habitat_mut().set_helper_buddy_id(buddy_id);
            true
        } else {
            false
        }
    }

    /// Returns `true` when this shell booted via [`Self::with_v16_live_workspace`].
    #[must_use]
    pub const fn is_live_workspace(&self) -> bool {
        self.live_workspace
    }

    /// Returns the local machine hostname recorded for live workspace sessions.
    #[must_use]
    pub fn local_hostname(&self) -> &str {
        &self.local_hostname
    }

    /// Replaces discovered SSH/SSM remote host slots shown in the live Session Picker.
    pub fn set_live_remote_hosts(&mut self, hosts: Vec<LiveRemoteHostSlot>) {
        self.live_remote_hosts = hosts;
    }

    /// Returns discovered SSH/SSM remote host slots for the live Session Picker.
    #[must_use]
    pub fn live_remote_hosts(&self) -> &[LiveRemoteHostSlot] {
        &self.live_remote_hosts
    }

    /// Replaces discovered plugin/component launch slots shown in the live Session Picker.
    pub fn set_live_plugin_slots(&mut self, plugins: Vec<LivePluginSlot>) {
        self.live_plugin_slots = plugins;
    }

    /// Returns discovered plugin/component launch slots for the live Session Picker.
    #[must_use]
    pub fn live_plugin_slots(&self) -> &[LivePluginSlot] {
        &self.live_plugin_slots
    }

    /// Returns the currently highlighted slot index in the Session Picker (`⌘N×2`).
    #[must_use]
    pub const fn session_picker_selected_idx(&self) -> usize {
        self.session_picker_idx
    }

    /// Returns the active printer `device_id` when a `SessionKind::Print` tile is focused.
    #[must_use]
    pub fn active_print_device_id(&self) -> Option<&str> {
        self.left_rail
            .active_session()
            .filter(|s| s.kind == SessionKind::Print)
            .and_then(|s| {
                s.id.strip_prefix(crate::print_view::PRINT_SESSION_ID_PREFIX)
            })
            .filter(|id| !id.is_empty())
    }

    /// Returns the active [`crate::print_view::PrintViewState`] when a `print:<device_id>` tile is focused.
    #[must_use]
    pub fn active_print_view(&self) -> Option<&crate::print_view::PrintViewState> {
        let device_id = self.active_print_device_id()?;
        self.surfaces.print_views().get(device_id)
    }

    /// Returns the owning `service_id` when a `SessionKind::ExternalApp` tile is focused.
    #[must_use]
    pub fn active_external_service_id(&self) -> Option<&str> {
        self.left_rail
            .active_session()
            .and_then(|s| s.kind.external_app_service_id())
    }

    /// Returns the active [`crate::external_view::ExternalAppViewState`] when an `ExternalApp` tile is focused.
    #[must_use]
    pub fn active_external_view(&self) -> Option<&crate::external_view::ExternalAppViewState> {
        let active = self.left_rail.active_session()?;
        active.kind.external_app_service_id()?;
        self.surfaces.external_views().get(&active.id)
    }

    /// Returns the OS PID of the currently focused docked external app (when known and `> 0`),
    /// so macOS AppKit / `main.rs` can count it toward `mux_frontmost` and activate it with 0 TCC.
    #[must_use]
    pub fn active_external_pid(&self) -> Option<u32> {
        self.active_external_view()
            .map(|v| v.pid)
            .filter(|&pid| pid > 0)
    }

    pub(crate) fn remove_registered_session(&mut self, session_id: &str) -> bool {
        self.cleanup_removed_session_state(session_id);
        let was_active = self.left_rail.active_session_id() == session_id;
        if self.left_rail.delete_session(session_id) && was_active {
            self.sync_terminal_session();
            self.anim_dirty = true;
            return true;
        }
        false
    }

    pub(crate) fn remove_external_session(&mut self, session_id: &str) -> bool {
        self.surfaces.external_views_mut().remove(session_id);
        self.cleanup_removed_session_state(session_id);
        let was_active = self.left_rail.active_session_id() == session_id;
        if self.left_rail.delete_session(session_id) && was_active {
            self.sync_terminal_session();
            self.anim_dirty = true;
            return true;
        }
        false
    }

    fn ordered_print_views(&self, limit: usize) -> Vec<&crate::print_view::PrintViewState> {
        let mut out = Vec::with_capacity(self.surfaces.print_views().len().min(limit));
        let active_id = self.active_print_view().map(|pv| {
            out.push(pv);
            pv.device_id.as_str()
        });
        for pv in self.surfaces.print_views().values() {
            if out.len() >= limit {
                break;
            }
            if active_id != Some(pv.device_id.as_str()) {
                out.push(pv);
            }
        }
        out
    }

    pub(crate) fn remove_print_device(&mut self, device_id: &str) -> bool {
        self.surfaces.print_views_mut().remove(device_id);
        self.print_ctx_agents.remove(device_id);
        self.ctx_agent_request_ids.retain(|_, dev| dev != device_id);
        if self
            .right_panel
            .ctx_agent
            .as_ref()
            .is_some_and(|a| a.device_id == device_id)
        {
            self.right_panel.ctx_agent = None;
            self.clear_ctx_agent_focus();
        }
        let sid = format!("{}{device_id}", crate::print_view::PRINT_SESSION_ID_PREFIX);
        self.cleanup_removed_session_state(&sid);
        let was_active = self.left_rail.active_session_id() == sid;
        if self.left_rail.delete_session(&sid) && was_active {
            self.sync_terminal_session();
            self.anim_dirty = true;
            return true;
        }
        self.sync_print_context_agent();
        false
    }

    #[cfg(test)]
    pub(crate) fn clear_print_devices(&mut self) -> bool {
        self.surfaces.print_views_mut().clear();
        self.print_ctx_agents.clear();
        self.ctx_agent_request_ids.clear();
        self.right_panel.ctx_agent = None;
        self.clear_ctx_agent_focus();
        let print_ids: Vec<String> = self
            .left_rail
            .sessions()
            .iter()
            .filter(|s| s.kind == SessionKind::Print)
            .map(|s| s.id.clone())
            .collect();
        for sid in &print_ids {
            self.cleanup_removed_session_state(sid);
        }
        let was_active_print = self.active_is_print_surface();
        self.left_rail
            .remove_surface_tiles_matching(|s| s.kind == SessionKind::Print);
        if was_active_print {
            self.sync_terminal_session();
            self.anim_dirty = true;
            return true;
        }
        false
    }

    fn print_device_exists(&self, device_id: &str) -> bool {
        self.surfaces.print_views().contains_key(device_id)
            || self.left_rail.sessions().iter().any(|s| {
                s.kind == SessionKind::Print
                    && s.id
                        .strip_prefix(crate::print_view::PRINT_SESSION_ID_PREFIX)
                        == Some(device_id)
            })
    }

    fn stash_active_ctx_agent(&mut self) {
        if let Some(prev) = self.right_panel.ctx_agent.take() {
            if self.print_device_exists(&prev.device_id) {
                self.print_ctx_agents.insert(prev.device_id.clone(), prev);
            } else {
                self.ctx_agent_request_ids
                    .retain(|_, dev| dev != &prev.device_id);
            }
        }
        self.clear_ctx_agent_focus();
    }

    /// Synchronizes [`RightPanelState::ctx_agent`] with the active session:
    /// - Active `print:<device_id>` (`SessionKind::Print`) shows the tab-less Contextual Agent
    ///   grounded in the active [`crate::print_view::PrintViewState`], preserving the per-printer
    ///   PTY binding across session switches.
    /// - Non-print sessions clear `right_panel.ctx_agent` so `Tickets | Speak | Artifacts` render
    ///   unchanged.
    fn sync_print_context_agent(&mut self) {
        let Some(descriptor) = self.active_context_descriptor() else {
            if self.right_panel.ctx_agent.is_some() || self.right_panel.ctx_agent_focused {
                self.stash_active_ctx_agent();
            }
            return;
        };
        if !self.active_is_print_surface() {
            self.sync_registered_context_agent(&descriptor);
            return;
        }

        let device_id = self
            .active_print_device_id()
            .unwrap_or(descriptor.device_id.as_str())
            .to_owned();

        let (session_name, status_badge, context_status_line, context_temps_line, ams_slots) =
            if let Some(pv) = self.surfaces.print_views().get(&device_id) {
                let name = if pv.device_name.trim().is_empty() {
                    self.left_rail
                        .active_session()
                        .map(|s| self.left_rail.effective_session_title(s).to_owned())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| device_id.clone())
                } else {
                    pv.device_name.clone()
                };
                let badge = pv
                    .stage
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(pv.state.trim())
                    .to_ascii_uppercase();
                let status_line = format_print_context_status(pv);
                let temps_line = format_print_context_temps(pv);
                let ams = pv.ams.iter().take(8).cloned().collect();
                (name, badge, status_line, temps_line, ams)
            } else {
                let fallback_name = self
                    .left_rail
                    .active_session()
                    .map(|s| self.left_rail.effective_session_title(s).to_owned())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| device_id.clone());
                let fallback_state = self
                    .left_rail
                    .active_session()
                    .map(|s| s.workspace.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "offline".to_owned());
                let badge = fallback_state.to_ascii_uppercase();
                let status_line = format!("{fallback_state} · waiting for owo-printd");
                (fallback_name, badge, status_line, None, Vec::new())
            };

        if self
            .right_panel
            .ctx_agent
            .as_ref()
            .is_some_and(|existing| existing.device_id != device_id)
        {
            self.stash_active_ctx_agent();
        }

        let agent = if let Some(active) = self.right_panel.ctx_agent.as_mut() {
            active
        } else {
            let restored = self.print_ctx_agents.remove(&device_id).unwrap_or_else(|| {
                ContextualAgentState::for_print(device_id.clone(), session_name.clone())
            });
            self.right_panel.ctx_agent.insert(restored)
        };
        agent.session_name = session_name;
        agent.status_badge = if status_badge.is_empty() {
            "CONTEXT".to_owned()
        } else {
            status_badge
        };
        agent.context_status_line = context_status_line;
        agent.context_temps_line = context_temps_line;
        agent.ams_slots = ams_slots;
        if let Some(sid) = self
            .contextual_pty_by_key
            .get(&format!("print:{device_id}"))
            .cloned()
        {
            let pill = self.context_agent_pill();
            if let Some(agent) = self.right_panel.ctx_agent.as_mut() {
                agent.pty_session_id = Some(sid);
                agent.agent_pill = pill;
            }
        }
        let briefing = self.build_print_contextual_briefing(&device_id);
        self.queue_contextual_ensure(
            &format!("print:{device_id}"),
            &format!("{device_id} Agent"),
            briefing,
        );
    }

    fn sync_registered_context_agent(
        &mut self,
        descriptor: &crate::surface_registry::SurfaceContextDescriptor,
    ) {
        if self
            .right_panel
            .ctx_agent
            .as_ref()
            .is_some_and(|existing| existing.device_id != descriptor.device_id)
        {
            self.stash_active_ctx_agent();
        }
        let agent = if let Some(active) = self.right_panel.ctx_agent.as_mut() {
            active
        } else {
            let restored = self
                .print_ctx_agents
                .remove(&descriptor.device_id)
                .unwrap_or_else(|| {
                    ContextualAgentState::for_print(
                        descriptor.device_id.clone(),
                        descriptor.title.clone(),
                    )
                });
            self.right_panel.ctx_agent.insert(restored)
        };
        agent.session_name = descriptor.title.clone();
        agent.status_badge = if descriptor.badge.is_empty() {
            "CONTEXT".to_owned()
        } else {
            descriptor.badge.clone()
        };
        agent.context_status_line = descriptor.status_summary.clone();
        agent.context_temps_line = descriptor.temps_line.clone();
        agent.ams_slots = descriptor.ams_slots.clone();
        agent.context_key = descriptor.key.clone();
        if let Some(sid) = self.contextual_pty_by_key.get(&descriptor.key).cloned() {
            let pill = self.context_agent_pill();
            if let Some(agent) = self.right_panel.ctx_agent.as_mut() {
                agent.pty_session_id = Some(sid);
                agent.agent_pill = pill;
            }
        }
        self.queue_contextual_ensure(
            &descriptor.key,
            &format!("{} Agent", descriptor.title),
            descriptor.status_summary.clone(),
        );
    }

    /// Applies `context_agent.agent` / `context_agent.effort` from `owod` config.
    pub fn set_context_agent_config(
        &mut self,
        agent: impl Into<String>,
        effort: impl Into<String>,
    ) {
        self.context_agent_pref = agent.into();
        self.context_agent_effort = effort.into();
        let pill = self.context_agent_pill();
        if let Some(agent) = self.right_panel.ctx_agent.as_mut() {
            agent.agent_pill = pill.clone();
        }
        self.buddy_ctx_agent.agent_pill = pill;
    }

    fn context_agent_pill(&self) -> String {
        format!(
            "{} · {}",
            self.context_agent_pref.to_ascii_uppercase(),
            self.context_agent_effort.to_ascii_uppercase()
        )
    }

    fn build_print_contextual_briefing(&self, device_id: &str) -> String {
        let (name, status_json) = if let Some(pv) = self.surfaces.print_views().get(device_id) {
            (pv.device_name.clone(), pv.helper_context_json().to_string())
        } else {
            (device_id.to_owned(), "{}".to_owned())
        };
        owo_ctl::helper::build_print_context_briefing(device_id, &name, &status_json).text
    }

    fn queue_contextual_ensure(&mut self, context_key: &str, title: &str, briefing: String) {
        if self.context_agent_pref.eq_ignore_ascii_case("off") {
            return;
        }
        if self.contextual_pty_by_key.contains_key(context_key) {
            return;
        }
        if !self.contextual_ensure_keys.insert(context_key.to_owned()) {
            return;
        }
        let cols = 40;
        let rows = 16;
        self.lock_outbox()
            .pty_actions
            .push(PtyShellAction::EnsureContextual {
                context_key: context_key.to_owned(),
                title: title.to_owned(),
                briefing,
                agent: Some(self.context_agent_pref.clone()),
                effort: Some(self.context_agent_effort.clone()),
                cols,
                rows,
                cwd: Some(self.active_session_cwd().display().to_string()),
            });
    }

    fn queue_buddy_contextual_ensure(&mut self) {
        let briefing =
            owo_ctl::helper::build_buddy_context_briefing(&self.build_helper_workspace_summary())
                .text;
        if let Some(sid) = self.contextual_pty_by_key.get("buddy:workspace") {
            self.buddy_ctx_agent.pty_session_id = Some(sid.clone());
            self.buddy_ctx_agent.agent_pill = self.context_agent_pill();
        }
        self.queue_contextual_ensure("buddy:workspace", "Buddy Agent", briefing);
    }

    /// Binds a live contextual PTY session id after `session_create` / reattach.
    pub fn bind_contextual_pty_session(
        &mut self,
        context_key: &str,
        session_id: &str,
        agent_pill: Option<&str>,
    ) {
        self.contextual_ensure_keys.remove(context_key);
        self.contextual_pty_by_key
            .insert(context_key.to_owned(), session_id.to_owned());
        let pill = agent_pill
            .map(str::to_owned)
            .unwrap_or_else(|| self.context_agent_pill());
        if let Some(agent) = self.right_panel.ctx_agent.as_mut() {
            if agent.context_key == context_key {
                agent.pty_session_id = Some(session_id.to_owned());
                agent.agent_pill = pill.clone();
            }
        }
        for agent in self.print_ctx_agents.values_mut() {
            if agent.context_key == context_key {
                agent.pty_session_id = Some(session_id.to_owned());
                agent.agent_pill = pill.clone();
            }
        }
        if self.buddy_ctx_agent.context_key == context_key {
            self.buddy_ctx_agent.pty_session_id = Some(session_id.to_owned());
            self.buddy_ctx_agent.agent_pill = pill;
        }
        self.sync_contextual_pool_activity();
        self.anim_dirty = true;
    }

    /// Clears a contextual binding after reset/close.
    pub fn clear_contextual_pty_session(&mut self, context_key: &str) {
        if let Some(sid) = self.contextual_pty_by_key.remove(context_key) {
            let _ = self.workspace.remove_session(&sid);
        }
        self.contextual_ensure_keys.remove(context_key);
        if let Some(agent) = self.right_panel.ctx_agent.as_mut() {
            if agent.context_key == context_key {
                agent.pty_session_id = None;
            }
        }
        if self.buddy_ctx_agent.context_key == context_key {
            self.buddy_ctx_agent.pty_session_id = None;
        }
    }

    /// Bound contextual PTY session id for `context_key`, if one is live.
    #[must_use]
    pub fn contextual_session_id_for_key(&self, context_key: &str) -> Option<&str> {
        self.contextual_pty_by_key
            .get(context_key)
            .map(String::as_str)
    }

    /// Returns `true` when `session_id` is a live contextual PTY owned by this shell.
    #[must_use]
    pub fn is_contextual_pty_session(&self, session_id: &str) -> bool {
        self.contextual_pty_by_key
            .values()
            .any(|sid| sid == session_id)
    }

    /// Visible contextual PTY session id, if the right panel or helper modal is showing one.
    #[must_use]
    pub fn visible_contextual_pty_session_id(&self) -> Option<&str> {
        if self.is_helper_modal_open() {
            return self.buddy_ctx_agent.pty_session_id.as_deref();
        }
        if self.right_panel.is_open {
            return self
                .right_panel
                .ctx_agent
                .as_ref()
                .and_then(|agent| agent.pty_session_id.as_deref());
        }
        None
    }

    fn focused_contextual_pty_session_id(&self) -> Option<String> {
        if self.helper_pty_input_active() {
            return self.buddy_ctx_agent.pty_session_id.clone();
        }
        if self.ctx_agent_input_active() {
            return self
                .right_panel
                .ctx_agent
                .as_ref()
                .and_then(|agent| agent.pty_session_id.clone());
        }
        None
    }

    fn contextual_terminal_pane_rect(&self, viewport: (u32, u32)) -> Option<Rect> {
        if self.helper_pty_input_active() {
            let viewport_w = f64::from(viewport.0);
            let viewport_h = f64::from(viewport.1);
            let is_pixel = self.chrome_style() == ChromeStyle::Pixel;
            let modal_w = (viewport_w * 0.92).clamp(240.0, 600.0).min(viewport_w);
            let hallway_h = if is_pixel { 88.0 } else { 0.0 };
            let desired_h: f64 = 38.0 + hallway_h + 44.0 + 218.0 + 62.0;
            let my = (viewport_h * 0.08).floor().clamp(12.0, 72.0);
            let modal_h = desired_h.min((viewport_h - my - 16.0).max(220.0));
            let mx = ((viewport_w - modal_w) * 0.5).floor();
            let cursor_y = my + 38.0 + hallway_h + 44.0;
            let log_h = (my + modal_h - 8.0 - cursor_y).max(40.0);
            return Some(Rect::new(mx + 2.0, cursor_y, modal_w - 4.0, log_h));
        }
        let panel_rect = self.right_panel_rect(viewport)?;
        self.right_panel.ctx_agent_terminal_rect(panel_rect)
    }

    fn sync_contextual_terminal_surface_rect(&mut self, viewport: (u32, u32)) {
        let Some(pane) = self.contextual_terminal_pane_rect(viewport) else {
            return;
        };
        let Some(sid) = self.focused_contextual_pty_session_id() else {
            return;
        };
        if let Some(term) = self.terminal_for_session_mut(&sid) {
            let grid = term.grid_content_rect(pane);
            term.surface_mut().set_grid_content_rect(grid);
        }
    }

    fn sync_contextual_pool_activity(&mut self) {
        let visible = self.visible_contextual_pty_session_id().map(str::to_owned);
        let contextual_ids: Vec<String> = self.contextual_pty_by_key.values().cloned().collect();
        for sid in contextual_ids {
            let active = visible.as_deref() == Some(sid.as_str());
            if let Some(term) = self.workspace.session_mut(&sid) {
                term.set_pool_active(active);
            }
        }
    }

    fn write_contextual_pty_or_mark_offline(&mut self, session_id: &str, bytes: &[u8]) {
        if let Some(term) = self.terminal_for_session_mut(session_id) {
            if let Err(err) = term.send_input(bytes) {
                eprintln!("owo-mux contextual pty write error: {err}");
            } else {
                self.record_cursor_activity(self.last_shell_now_ms);
            }
        }
    }

    fn promote_visible_contextual_session(&mut self) {
        let Some(agent) = self.right_panel.ctx_agent.as_ref() else {
            return;
        };
        let Some(session_id) = agent.pty_session_id.clone() else {
            return;
        };
        let title = format!("{} Agent", agent.session_name);
        self.lock_outbox()
            .pty_actions
            .push(PtyShellAction::PromoteContextual { session_id, title });
    }

    fn reset_visible_contextual_session(&mut self) {
        let Some(agent) = self.right_panel.ctx_agent.as_ref() else {
            return;
        };
        let context_key = agent.context_key.clone();
        let Some(session_id) = agent.pty_session_id.clone() else {
            let briefing = if context_key.starts_with("print:") {
                let device_id = context_key.trim_start_matches("print:");
                self.build_print_contextual_briefing(device_id)
            } else {
                owo_ctl::helper::build_buddy_context_briefing(
                    &self.build_helper_workspace_summary(),
                )
                .text
            };
            self.contextual_ensure_keys.remove(&context_key);
            self.queue_contextual_ensure(&context_key, "Context Agent", briefing);
            return;
        };
        self.lock_outbox()
            .pty_actions
            .push(PtyShellAction::ResetContextual {
                context_key,
                session_id,
            });
    }

    fn apply_ctx_agent_reply(
        &mut self,
        device_id: &str,
        request_id: Option<u64>,
        reply: Result<String, String>,
    ) -> bool {
        let target = if self
            .right_panel
            .ctx_agent
            .as_ref()
            .is_some_and(|a| a.device_id == device_id)
        {
            self.right_panel.ctx_agent.as_mut()
        } else {
            self.print_ctx_agents.get_mut(device_id)
        };
        let Some(agent) = target else {
            return false;
        };
        if let Some(req_id) = request_id {
            if agent
                .latest_request_id
                .is_some_and(|active_id| active_id > req_id)
            {
                return false;
            }
            if agent.latest_request_id == Some(req_id) {
                agent.latest_request_id = None;
            }
        }
        agent.strip_trailing_thinking(HELPER_THINKING_LINE);
        match reply {
            Ok(text) => agent.push_log(AgentLogKind::Agent, text, HELPER_LOG_CAPACITY),
            Err(err) => agent.push_log(AgentLogKind::Err, err, HELPER_LOG_CAPACITY),
        }
        true
    }

    fn live_print_picker_entries(&self) -> Vec<(&str, &str, &str)> {
        let mut by_device: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
        for (device_id, pv) in self.surfaces.print_views() {
            if !device_id.is_empty() {
                by_device.insert(
                    device_id.as_str(),
                    (pv.device_name.as_str(), pv.state.as_str()),
                );
            }
        }
        for s in self.left_rail.sessions() {
            if s.kind == SessionKind::Print {
                if let Some(device_id) =
                    s.id.strip_prefix(crate::print_view::PRINT_SESSION_ID_PREFIX)
                        .filter(|d| !d.is_empty())
                {
                    by_device
                        .entry(device_id)
                        .or_insert((s.name.as_str(), s.workspace.as_str()));
                }
            }
        }
        by_device
            .into_iter()
            .map(|(dev, (name, state))| (dev, name, state))
            .collect()
    }

    fn focus_print_picker_entry(&mut self, device_id: &str) -> String {
        let sid = format!("{}{device_id}", crate::print_view::PRINT_SESSION_ID_PREFIX);
        let mut exists = self.left_rail.sessions().iter().any(|s| s.id == sid);
        if !exists {
            if let Some(pv) = self.surfaces.print_views().get(device_id) {
                self.left_rail
                    .upsert_surface_tile(crate::surface_registry::print_tile_projection(pv));
                exists = true;
            }
        }
        if !exists {
            return format!("session_picker:unknown:live-print-{device_id}");
        }
        if self.request_selection(SessionIntent::Select(sid.clone())) {
            format!("session_picker:focus:{sid}")
        } else {
            format!("session_picker:focus_blocked:{sid}")
        }
    }

    /// Returns the active [`AgentRegistry`] driving monograms, custom picker agents, preset
    /// command matching, and dynamic Settings auth chips.
    #[must_use]
    pub fn agent_registry(&self) -> &AgentRegistry {
        &self.agent_registry
    }

    /// Replaces the active [`AgentRegistry`] (synced from `ptyd.agent --op list` or
    /// `$OWO_HOME/agents`), refreshing Settings options and auth chips.
    pub fn set_agent_registry(&mut self, registry: AgentRegistry) {
        self.agent_registry = registry;
        self.settings.sync_agent_registry(&self.agent_registry);
        if !self.session_picker_agent_id.is_empty()
            && self.session_picker_agent_id != "shell"
            && !self
                .custom_picker_agents()
                .any(|m| m.id == self.session_picker_agent_id)
        {
            self.session_picker_agent_id = "shell".to_owned();
        }
        if let Some(ref def_id) = self.default_session_preset {
            let valid_custom = self.custom_session_presets.iter().any(|p| &p.id == def_id);
            let valid_agent = self.custom_picker_agents().any(|m| &m.id == def_id);
            if !valid_custom && !valid_agent {
                self.default_session_preset = None;
                let now_ms = self.last_shell_now_ms;
                let _ = self.settings.set_default_session_preset("shell", now_ms);
            }
        }
    }

    /// Returns the currently selected agent slug inside the Session Picker (defaults to `"shell"`).
    #[must_use]
    pub fn session_picker_agent_id(&self) -> &str {
        &self.session_picker_agent_id
    }

    fn custom_picker_agents(&self) -> impl Iterator<Item = &AgentManifest> + '_ {
        self.agent_registry.list().iter().filter(|m| {
            m.show_in_picker
                && !is_builtin_preset_id(&m.id)
                && m.command.as_deref().is_some_and(|c| !c.trim().is_empty())
        })
    }

    fn live_picker_slot_ids(&self) -> Vec<String> {
        let custom_agent_count = self.custom_picker_agents().count();
        let print_entries = self.live_print_picker_entries();
        let mut ids = Vec::with_capacity(
            self.custom_session_presets.len()
                + custom_agent_count
                + LIVE_SESSION_TEMPLATES.len()
                + self.live_remote_hosts.len()
                + print_entries.len()
                + self.live_plugin_slots.len(),
        );
        for preset in &self.custom_session_presets {
            ids.push(format!("custom-{}", preset.id));
        }
        for agent in self.custom_picker_agents() {
            ids.push(format!("agent-{}", agent.id));
        }
        for tpl in &LIVE_SESSION_TEMPLATES {
            ids.push(tpl.id.to_owned());
        }
        for host in &self.live_remote_hosts {
            ids.push(format!("live-host-{}", host.host_id));
        }
        for (device_id, _, _) in &print_entries {
            ids.push(format!("live-print-{device_id}"));
        }
        for plugin in &self.live_plugin_slots {
            ids.push(format!("live-plugin-{}", plugin.service_id));
        }
        ids
    }

    fn selected_live_picker_slot(&self) -> Option<String> {
        let slots = self.live_picker_slot_ids();
        let idx = self.session_picker_idx % slots.len().max(1);
        slots.get(idx).cloned()
    }

    fn toggle_selected_session_picker_default(&mut self, prefix: &str, now_ms: u64) -> String {
        if let Some(slot) = self.selected_live_picker_slot() {
            if let Some(pid) = slot
                .strip_prefix("custom-")
                .or_else(|| slot.strip_prefix("agent-"))
            {
                let target = if self.default_session_preset() == Some(pid) {
                    None
                } else {
                    Some(pid)
                };
                let _ = self.set_default_session_preset(target, now_ms);
                return format!(
                    "{prefix}->session_picker_default:{}",
                    self.effective_default_session_preset()
                );
            } else if slot == "live-local-cwd" {
                let _ = self.set_default_session_preset(Some("shell"), now_ms);
                return format!("{prefix}->session_picker_default:shell");
            }
        }
        format!("{prefix}->session_picker_default:noop")
    }

    /// Returns the configured default `⌘N` session preset ID (`None` means quick shell).
    #[must_use]
    pub fn default_session_preset(&self) -> Option<&str> {
        self.default_session_preset.as_deref()
    }

    /// Returns the canonical `mux.default_session_preset` wire value (`"shell"` when unset).
    #[must_use]
    pub fn effective_default_session_preset(&self) -> &str {
        self.default_session_preset.as_deref().unwrap_or("shell")
    }

    /// Returns all saved user-defined custom session launch presets.
    #[must_use]
    pub fn custom_session_presets(&self) -> &[CustomSessionPreset] {
        &self.custom_session_presets
    }

    /// Returns `true` when the inline `+ New Preset` creator is open inside `⌘N×2`.
    #[must_use]
    pub const fn session_picker_creating_preset(&self) -> bool {
        self.session_picker_preset_creator.is_some()
    }

    /// Sets `mux.default_session_preset` if it refers to `"shell"`, a saved custom tile, or a
    /// custom registered agent manifest (normalizing legacy built-in agent IDs cleanly to
    /// `"shell"`); syncs `SettingsViewState`.
    pub fn set_default_session_preset(&mut self, preset_id: Option<&str>, now_ms: u64) -> bool {
        let normalized = preset_id.map(str::trim).filter(|s| !s.is_empty());
        let resolved = match normalized {
            None | Some("shell") => None,
            Some(id) if self.custom_session_presets.iter().any(|p| p.id == id) => {
                Some(id.to_owned())
            }
            Some(id) if self.custom_picker_agents().any(|m| m.id == id) => Some(id.to_owned()),
            Some(id) if is_builtin_preset_id(id) => None,
            Some(_) => return false,
        };
        self.default_session_preset = resolved;
        let wire_val = self.default_session_preset.as_deref().unwrap_or("shell");
        let _ = self.settings.set_default_session_preset(wire_val, now_ms);
        true
    }

    /// Replaces the saved custom session presets from the owner,
    /// synchronizing `SettingsViewState` and resetting stale defaults to `"shell"`.
    pub fn set_custom_session_presets(&mut self, presets: Vec<CustomSessionPreset>, now_ms: u64) {
        let mut valid = Vec::new();
        for p in presets {
            if p.validate().is_ok() && !valid.iter().any(|e: &CustomSessionPreset| e.id == p.id) {
                valid.push(p);
            }
            if valid.len() >= crate::session_presets::MAX_CUSTOM_SESSION_PRESETS {
                break;
            }
        }
        self.custom_session_presets = valid;
        if let Some(ref def_id) = self.default_session_preset {
            let valid_custom = self.custom_session_presets.iter().any(|p| &p.id == def_id);
            let valid_agent = self.custom_picker_agents().any(|m| &m.id == def_id);
            if !valid_custom && !valid_agent {
                self.default_session_preset = None;
                let _ = self.settings.set_default_session_preset("shell", now_ms);
            }
        }
        self.settings
            .sync_session_presets(&self.custom_session_presets);
    }

    /// Validates and saves (insert or update by `id`) a custom session launch preset.
    pub fn upsert_custom_session_preset(
        &mut self,
        preset: CustomSessionPreset,
        set_as_default: bool,
        now_ms: u64,
    ) -> Result<(), SessionPresetError> {
        preset.validate()?;
        let mut next = self.custom_session_presets.clone();
        if let Some(existing) = next.iter_mut().find(|p| p.id == preset.id) {
            *existing = preset.clone();
        } else {
            next.push(preset.clone());
        }
        validate_preset_list(&next)?;
        self.custom_session_presets = next;
        let _ = self
            .settings
            .set_custom_session_presets(self.custom_session_presets.clone(), now_ms);
        if set_as_default {
            let _ = self.set_default_session_preset(Some(&preset.id), now_ms);
        }
        Ok(())
    }

    /// Deletes a saved custom session preset by ID (never affects built-ins).
    pub fn delete_custom_session_preset(&mut self, preset_id: &str, now_ms: u64) -> bool {
        let before = self.custom_session_presets.len();
        self.custom_session_presets.retain(|p| p.id != preset_id);
        if self.custom_session_presets.len() == before {
            return false;
        }
        let was_default = self.default_session_preset.as_deref() == Some(preset_id);
        let _ = self
            .settings
            .set_custom_session_presets(self.custom_session_presets.clone(), now_ms);
        if was_default {
            self.default_session_preset = None;
            let _ = self.settings.set_default_session_preset("shell", now_ms);
        }
        true
    }

    pub(crate) fn apply_session_cwd(&mut self, id: &str, cwd: &str) {
        if !id.trim().is_empty() && !cwd.trim().is_empty() {
            self.ensure_ledger_tracked(id);
            let _ = self
                .session_ledger
                .record_explicit_ptyd_cwd(id, PathBuf::from(cwd), None);
        }
    }

    pub(crate) fn is_local_session_host(&self, host: &str) -> bool {
        let trimmed = host.trim();
        trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("local")
            || trimmed.eq_ignore_ascii_case(&self.local_hostname)
    }

    fn push_set_session_cwd_action(&mut self, session_id: String, cwd: String) {
        let mut outbox = self.lock_outbox();
        if let Some(existing) = outbox.pty_actions.iter_mut().rev().find_map(|a| match a {
            PtyShellAction::SetSessionCwd {
                session_id: sid,
                cwd: c,
            } if *sid == session_id => Some(c),
            _ => None,
        }) {
            *existing = cwd;
            return;
        }
        outbox
            .pty_actions
            .push(PtyShellAction::SetSessionCwd { session_id, cwd });
    }

    fn apply_osc7_cwd_change(&mut self, session_id: &str, raw_path: &str, host: &str) -> bool {
        let Some(session) = self
            .left_rail
            .sessions()
            .iter()
            .find(|s| s.id == session_id)
        else {
            return false;
        };
        if !self.is_local_session_host(&session.host)
            || !is_local_osc7_host(host, &self.local_hostname)
        {
            return false;
        }
        let Some(validated) = validate_local_osc7_cwd(raw_path) else {
            return false;
        };
        let old_cwd = self.session_ledger.cwd(session_id).map(Path::to_path_buf);
        let _ = self.session_ledger.mark_tracked(session_id);
        let CwdUpdate::Changed { .. } = self.session_ledger.record_osc7_cwd(session_id, &validated)
        else {
            return false;
        };
        let cwd_str = validated.to_string_lossy().into_owned();
        let home_dir = self.home_dir.as_deref();
        let env_user = self.env_username.as_deref();
        let next_ws = session_workspace_label_for_cwd(&validated, home_dir);
        let next_fallback = if !session.title_pinned {
            let current_name = session.name.clone();
            let current_agent = session.agent_type.clone();
            let old_ws = old_cwd
                .as_deref()
                .map(|p| session_workspace_label_for_cwd(p, home_dir));
            let old_fallback = old_cwd.as_deref().map(|p| {
                fallback_session_label_for_cwd(Some(p), &current_agent, home_dir, env_user)
            });
            let base_current_name = strip_numeric_disambiguator(&current_name);
            let should_refresh_fallback =
                is_generic_session_title_with_env(&current_name, home_dir, env_user)
                    || old_ws.as_deref() == Some(base_current_name)
                    || old_fallback.as_deref() == Some(base_current_name);
            should_refresh_fallback.then(|| {
                fallback_session_label_for_cwd(Some(&validated), &current_agent, home_dir, env_user)
            })
        } else {
            None
        };
        let _ = self.left_rail.update_session_fallback_identity(
            session_id,
            Some(&next_ws),
            next_fallback.as_deref(),
        );
        if session_id == self.left_rail.active_session_id() {
            if let Some(eff) = self
                .left_rail
                .effective_title_for_id(session_id)
                .map(str::to_owned)
            {
                self.terminal_mut().set_session_name(eff);
            }
        }
        self.push_set_session_cwd_action(session_id.to_owned(), cwd_str);
        true
    }

    /// Drains any pending OSC 7 CWD notifications from active and background terminals,
    /// updating [`SessionLedger`] and queuing `ptyd.session_set_cwd` for changed local sessions.
    pub(crate) fn sync_terminal_cwds(&mut self) -> bool {
        let mut changed = false;
        if let Some((path, host)) = self.terminal_mut().take_pending_cwd_change() {
            let sid = self.left_rail.active_session_id().to_owned();
            changed |= self.apply_osc7_cwd_change(&sid, &path, &host);
        }
        let mut bg_cwds: Vec<(String, String, String)> = Vec::new();
        let active_sid = self.workspace.active_session_id().to_owned();
        for (sid, term) in self.workspace.sessions_mut() {
            if sid == &active_sid {
                continue;
            }
            if let Some((path, host)) = term.take_pending_cwd_change() {
                bg_cwds.push((sid.clone(), path, host));
            }
        }
        for (sid, path, host) in bg_cwds {
            changed |= self.apply_osc7_cwd_change(&sid, &path, &host);
        }
        changed
    }

    fn filtered_vt_activity_title(&self, term: &TerminalSession) -> Option<String> {
        let home_dir = self.home_dir.as_deref();
        let env_user = self.env_username.as_deref();
        for candidate in [
            term.active_program_title(),
            term.surface().title(),
            term.active_command(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(filtered) = filter_dynamic_activity_title(candidate, home_dir, env_user) {
                return Some(filtered);
            }
        }
        None
    }

    /// Syncs pending OSC 0/2 title, OSC 7501 status title, and OSC 133 active command signals
    /// from active and background terminals onto `left_rail` without clobbering user-pinned names.
    /// Zero allocations on steady-state idle ticks when no terminal signaled a title change.
    pub(crate) fn sync_terminal_titles(&mut self) -> bool {
        let mut changed = false;
        if self.terminal_mut().take_pending_title_signal_dirty() {
            let sid = self.left_rail.active_session_id().to_owned();
            if !sid.is_empty() {
                let filtered = self.filtered_vt_activity_title(self.terminal());
                if self
                    .left_rail
                    .set_session_dynamic_title(&sid, filtered.as_deref())
                {
                    if let Some(eff) = self
                        .left_rail
                        .effective_title_for_id(&sid)
                        .map(str::to_owned)
                    {
                        self.terminal_mut().set_session_name(eff);
                    }
                    changed = true;
                }
            }
        }
        let home_dir = self.home_dir.as_deref();
        let env_user = self.env_username.as_deref();
        let mut bg_titles: Vec<(String, Option<String>)> = Vec::new();
        let active_sid = self.workspace.active_session_id().to_owned();
        for (sid, term) in self.workspace.sessions_mut() {
            if sid == &active_sid {
                continue;
            }
            if term.take_pending_title_signal_dirty() {
                let filtered = [
                    term.active_program_title(),
                    term.surface().title(),
                    term.active_command(),
                ]
                .into_iter()
                .flatten()
                .find_map(|raw| filter_dynamic_activity_title(raw, home_dir, env_user));
                bg_titles.push((sid.clone(), filtered));
            }
        }
        for (sid, filtered) in bg_titles {
            if self
                .left_rail
                .set_session_dynamic_title(&sid, filtered.as_deref())
            {
                changed = true;
            }
        }
        changed
    }

    /// Applies `owo-ptyd` dynamic title / active command / pinned metadata onto `left_rail`
    /// without clobbering explicitly user-pinned session names or truncating live attached VT titles.
    pub fn apply_ptyd_session_title_metadata(
        &mut self,
        session_id: &str,
        pinned_title: Option<&str>,
        dynamic_title: Option<&str>,
        active_command: Option<&str>,
        title_pinned: bool,
    ) -> bool {
        let mut changed = false;
        if title_pinned {
            if let Some(ext_title) = pinned_title.and_then(|t| sanitize_terminal_title(t, 96)) {
                let already_longer_prefix = self
                    .left_rail
                    .sessions()
                    .iter()
                    .find(|s| s.id == session_id)
                    .is_some_and(|s| {
                        s.name.len() > ext_title.len() && s.name.starts_with(ext_title.as_str())
                    });
                if already_longer_prefix {
                    changed |= self.left_rail.set_session_title_pinned(session_id, true);
                } else {
                    changed |= self.left_rail.rename_session(session_id, &ext_title);
                }
            } else {
                changed |= self.left_rail.set_session_title_pinned(session_id, true);
            }
        }

        let live_vt_title = self
            .terminal_for_session(session_id)
            .filter(|t| t.is_attached())
            .and_then(|t| self.filtered_vt_activity_title(t));
        // If an attached live VT already holds a valid filtered title, keep it authoritative so
        // truncated or lagging `ptyd.overview` snapshots never flap or downgrade the live title.
        if live_vt_title.is_some() {
            if changed && session_id == self.left_rail.active_session_id() {
                if let Some(eff) = self
                    .left_rail
                    .effective_title_for_id(session_id)
                    .map(str::to_owned)
                {
                    self.terminal_mut().set_session_name(eff);
                }
            }
            return changed;
        }

        let home_dir = self.home_dir.as_deref();
        let env_user = self.env_username.as_deref();
        let filtered = [dynamic_title, active_command]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .find_map(|raw| {
                if self.left_rail.session_dynamic_title(session_id) == Some(raw) {
                    Some(raw.to_owned())
                } else {
                    filter_dynamic_activity_title(raw, home_dir, env_user)
                }
            });
        changed |= self
            .left_rail
            .set_session_dynamic_title(session_id, filtered.as_deref());
        if changed && session_id == self.left_rail.active_session_id() {
            if let Some(eff) = self
                .left_rail
                .effective_title_for_id(session_id)
                .map(str::to_owned)
            {
                self.terminal_mut().set_session_name(eff);
            }
        }
        changed
    }

    pub(crate) fn report_preset_error(&mut self, message: &str) {
        self.push_helper_line(
            HelperLogKind::Err,
            format!("[ERR] Session preset: {message}"),
        );
    }

    /// Returns the working directory associated with a specific session, if known.
    #[must_use]
    pub fn session_cwd(&self, id: &str) -> Option<&Path> {
        self.session_ledger.cwd(id)
    }

    /// Returns the working directory associated with the currently active session.
    #[must_use]
    pub fn active_session_cwd(&self) -> &Path {
        let active_id = self.left_rail.active_session_id();
        self.session_ledger
            .cwd(active_id)
            .unwrap_or(self.workspace_root_cwd.as_path())
    }

    /// Captures the current workspace layout (sessions, optional user folders, active session,
    /// right-panel state, and habitat customization) for persistence in `owod` `"mux.workspace"`.
    #[must_use]
    pub fn persisted_workspace_state(&self) -> PersistedMuxWorkspace {
        let active_id = self.left_rail.active_session_id().trim();
        let active_session_id = (!active_id.is_empty()).then(|| active_id.to_owned());
        let folders = self
            .left_rail
            .folders()
            .iter()
            .filter(|f| !f.name.trim().is_empty())
            .map(|f| PersistedFolder {
                id: Some(f.id.clone()),
                name: f.name.clone(),
                collapsed: f.collapsed,
            })
            .collect();
        let sessions = self
            .left_rail
            .sessions()
            .iter()
            .map(|s| PersistedSessionMeta {
                session_id: s.id.clone(),
                name: s.name.clone(),
                title_pinned: s.title_pinned,
                folder: s.folder_id().map(ToOwned::to_owned),
                cwd: self
                    .session_ledger
                    .cwd(&s.id)
                    .map(|p| p.to_string_lossy().into_owned()),
                host: (!s.host.trim().is_empty()).then(|| s.host.clone()),
                workspace: (!s.workspace.trim().is_empty()).then(|| s.workspace.clone()),
                agent_type: (!s.agent_type.trim().is_empty()).then(|| s.agent_type.clone()),
                kind: Some(s.kind.clone()),
                buddy_id: (!s.buddy_id.trim().is_empty()).then(|| s.buddy_id.clone()),
                hat: (s.hat != BuddyHat::None).then(|| s.hat.id().to_owned()),
                accessory: (s.accessory != BuddyAccessory::None)
                    .then(|| s.accessory.id().to_owned()),
            })
            .collect();
        let habitat = self.left_rail.habitat();
        PersistedMuxWorkspace {
            version: persisted_workspace_version(),
            active_session_id,
            right_panel_open: self.right_panel.is_open,
            right_panel_tab: self.right_panel.active_tab.as_str().to_owned(),
            folders,
            sessions,
            habitat_buddy_id: Some(habitat.helper_buddy_id().to_owned()),
            habitat_hat: (habitat.hat != BuddyHat::Auto).then(|| habitat.hat.id().to_owned()),
            habitat_accessory: (habitat.accessory != BuddyAccessory::None)
                .then(|| habitat.accessory.id().to_owned()),
        }
    }

    /// Applies a persisted `"mux.workspace"` snapshot restored from `owod` global settings:
    /// immediately restores right-panel & habitat state and queues session/folder metadata to
    /// merge with live `ptyd.session_list` without resurrecting closed sessions.
    pub fn apply_persisted_workspace(&mut self, ws: PersistedMuxWorkspace) {
        let prev_right_open = self.right_panel.is_open;
        self.right_panel.is_open = ws.right_panel_open;
        if let Some(tab) = RightPanelTab::from_slug(&ws.right_panel_tab) {
            self.right_panel.set_tab(tab);
        }
        if prev_right_open != self.right_panel.is_open {
            let _ = self.sync_terminal_grid_for_current_viewport();
        }

        if let Some(ref bid) = ws.habitat_buddy_id {
            if let Some(spec) = ALL_BUDDIES.iter().find(|b| b.id == bid) {
                self.left_rail.habitat_mut().helper_buddy_idx = spec.index;
            }
        }
        if let Some(ref hat_id) = ws.habitat_hat {
            self.left_rail.habitat_mut().hat = BuddyHat::from_id(hat_id);
        }
        if let Some(ref acc_id) = ws.habitat_accessory {
            self.left_rail.habitat_mut().accessory = BuddyAccessory::from_id(acc_id);
        }

        if self.left_rail.folders().is_empty() && !ws.folders.is_empty() {
            let folders: Vec<FolderGroup> = ws
                .folders
                .iter()
                .filter(|f| !f.name.trim().is_empty())
                .map(|f| FolderGroup {
                    id: f
                        .id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map_or_else(|| f.name.clone(), ToOwned::to_owned),
                    name: f.name.clone(),
                    collapsed: f.collapsed,
                })
                .collect();
            let sessions = self.left_rail.sessions().to_vec();
            let active = self.left_rail.active_session_id().to_owned();
            let active_opt = (!active.is_empty()).then_some(active.as_str());
            self.left_rail
                .replace_sessions(folders, sessions, active_opt);
        }

        self.lock_outbox().workspace_restore = Some(ws);
    }

    /// Clears any unconsumed boot workspace restore snapshot (e.g. when `ptyd.session_list`
    /// returned zero live sessions so subsequent `Cmd+R` refreshes use current live state).
    pub fn clear_pending_workspace_restore(&mut self) {
        self.lock_outbox().workspace_restore = None;
    }

    fn collect_folder_collapsed_map(
        &self,
        restored: Option<&PersistedMuxWorkspace>,
    ) -> HashMap<String, bool> {
        let mut collapsed = HashMap::new();
        for f in self.left_rail.folders() {
            collapsed.insert(f.name.clone(), f.collapsed);
            collapsed.insert(f.id.clone(), f.collapsed);
        }
        if let Some(ws) = restored {
            for f in &ws.folders {
                let name = f.name.trim();
                if !name.is_empty() {
                    collapsed.insert(name.to_owned(), f.collapsed);
                }
                if let Some(fid) = f.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    collapsed.insert(fid.to_owned(), f.collapsed);
                }
            }
        }
        collapsed
    }

    /// Applies authoritative `owo-ptyd` `folder_list` entries, preserving only UI `collapsed`
    /// state from existing/persisted workspace snapshots.
    pub fn apply_live_ptyd_folders(&mut self, ptyd_folders: &[LivePtyFolderMeta]) {
        self.live_ptyd_folders = Some(ptyd_folders.to_vec());
        let restored = self.lock_outbox().workspace_restore.clone();
        let collapsed_by_key = self.collect_folder_collapsed_map(restored.as_ref());
        let mut folders: Vec<FolderGroup> = Vec::with_capacity(ptyd_folders.len());
        for f in ptyd_folders {
            let fid = f.folder_id.trim();
            if fid.is_empty() || folders.iter().any(|existing| existing.id == fid) {
                continue;
            }
            let name = if f.name.trim().is_empty() {
                fid.to_owned()
            } else {
                f.name.trim().to_owned()
            };
            let collapsed = collapsed_by_key
                .get(fid)
                .or_else(|| collapsed_by_key.get(&name))
                .copied()
                .unwrap_or(false);
            folders.push(FolderGroup {
                id: fid.to_owned(),
                name,
                collapsed,
            });
        }
        let mut sessions = self.left_rail.sessions().to_vec();
        if self.left_rail.optional_folders() {
            for sess in &mut sessions {
                if !sess.folder.is_empty() && !folders.iter().any(|f| f.id == sess.folder) {
                    sess.folder.clear();
                }
            }
        }
        let active = self.left_rail.active_session_id().to_owned();
        let active_opt = (!active.is_empty()).then_some(active.as_str());
        self.left_rail
            .replace_sessions(folders, sessions, active_opt);
    }

    /// Hydrates the left rail from live `owo-ptyd` `session_list` entries during `owo-mux`
    /// hot-reload or live refresh. `owo-ptyd` is authoritative for session titles, folder
    /// membership (including `None` ungroup), folder names, and 0-session empty state;
    /// `PersistedMuxWorkspace` contributes only UI presentation (`collapsed`, ordering, buddy
    /// skin/hat/accessory, active selection).
    pub fn hydrate_live_pty_sessions(&mut self, sessions: &[LivePtySessionMeta]) {
        let restored = self.lock_outbox().workspace_restore.take();
        let prev_active_id = self.left_rail.active_session_id().to_owned();
        let prev_active_is_non_pty = !self.active_accepts_pty_input();
        let existing_sessions: HashMap<String, SessionItem> = self
            .left_rail
            .sessions()
            .iter()
            .map(|s| (s.id.clone(), s.clone()))
            .collect();
        let existing_collapsed = self.collect_folder_collapsed_map(restored.as_ref());

        let mut folders: Vec<FolderGroup> = Vec::new();
        if let Some(ref ptyd_folders) = self.live_ptyd_folders {
            for f in ptyd_folders {
                let fid = f.folder_id.trim();
                if fid.is_empty() || folders.iter().any(|existing| existing.id == fid) {
                    continue;
                }
                let name = if f.name.trim().is_empty() {
                    fid.to_owned()
                } else {
                    f.name.trim().to_owned()
                };
                let collapsed = existing_collapsed
                    .get(fid)
                    .or_else(|| existing_collapsed.get(&name))
                    .copied()
                    .unwrap_or(false);
                folders.push(FolderGroup {
                    id: fid.to_owned(),
                    name,
                    collapsed,
                });
            }
        }

        let restored_by_id: HashMap<&str, (usize, &PersistedSessionMeta)> = restored
            .as_ref()
            .map(|ws| {
                ws.sessions
                    .iter()
                    .enumerate()
                    .map(|(i, s)| (s.session_id.as_str(), (i, s)))
                    .collect()
            })
            .unwrap_or_default();

        let surface_ids = self.live_surface_session_ids();
        let _ = self.session_ledger.retain_live(
            sessions
                .iter()
                .map(|s| s.session_id.as_str())
                .chain(surface_ids.iter().map(String::as_str)),
        );

        let home_dir = self.home_dir.clone();
        let env_user = self.env_username.clone();
        let mut indexed_items: Vec<(usize, usize, SessionItem)> =
            Vec::with_capacity(sessions.len());
        for (idx, meta) in sessions.iter().enumerate() {
            let prev = existing_sessions.get(&meta.session_id);
            let persisted = restored_by_id.get(meta.session_id.as_str()).copied();
            let persisted_meta = persisted.map(|(_, m)| m);

            let folder_id = meta
                .folder_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_default();

            if !folder_id.is_empty() && !folders.iter().any(|f| f.id == folder_id) {
                let collapsed = existing_collapsed.get(&folder_id).copied().unwrap_or(false);
                folders.push(FolderGroup {
                    id: folder_id.clone(),
                    name: folder_id.clone(),
                    collapsed,
                });
            }

            let is_pinned = persisted_meta.is_some_and(|p| p.title_pinned)
                || meta.title_pinned
                || prev.is_some_and(|p| p.title_pinned);
            let dynamic_title = prev.and_then(|p| p.dynamic_title.clone());

            let pending_cwd = self
                .lock_outbox()
                .pty_actions
                .iter()
                .rev()
                .find_map(|a| match a {
                    PtyShellAction::SetSessionCwd { session_id, cwd }
                        if *session_id == meta.session_id =>
                    {
                        Some(PathBuf::from(cwd))
                    }
                    _ => None,
                });
            let fallback_dir = pending_cwd
                .clone()
                .or_else(|| meta.cwd.clone())
                .or_else(|| {
                    persisted_meta
                        .and_then(|p| p.cwd.as_deref())
                        .filter(|s| !s.trim().is_empty())
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| self.workspace_root_cwd.clone());
            if let Some(pending) = pending_cwd {
                let _ =
                    self.session_ledger
                        .record_explicit_ptyd_cwd(&meta.session_id, pending, None);
            } else {
                let _ = self
                    .session_ledger
                    .seed_cwd(&meta.session_id, fallback_dir.clone());
            }
            let dir = self
                .session_ledger
                .cwd(&meta.session_id)
                .map(Path::to_path_buf)
                .unwrap_or(fallback_dir);
            let workspace_label = if is_home_dir_path(&dir, home_dir.as_deref())
                && is_home_username_noise(&meta.workspace, home_dir.as_deref(), env_user.as_deref())
            {
                "~".to_owned()
            } else {
                meta.workspace.clone()
            };

            let raw_name = if !meta.title.trim().is_empty() {
                meta.title.trim().to_owned()
            } else {
                workspace_label.clone()
            };

            let buddy_id = persisted_meta
                .and_then(|p| p.buddy_id.as_deref())
                .filter(|bid| BuddyCatalog::index_of(bid).is_some())
                .map(ToOwned::to_owned)
                .or_else(|| {
                    if restored.is_none() {
                        prev.map(|p| p.buddy_id.clone())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| ALL_BUDDIES[idx % ALL_BUDDIES.len()].id.to_owned());

            let hat = persisted_meta
                .and_then(|p| p.hat.as_deref())
                .map(BuddyHat::from_id)
                .unwrap_or_else(|| {
                    if restored.is_none() {
                        prev.map_or(BuddyHat::None, |p| p.hat)
                    } else {
                        BuddyHat::None
                    }
                });

            let accessory = persisted_meta
                .and_then(|p| p.accessory.as_deref())
                .map(BuddyAccessory::from_id)
                .unwrap_or_else(|| {
                    if restored.is_none() {
                        prev.map_or(BuddyAccessory::None, |p| p.accessory)
                    } else {
                        BuddyAccessory::None
                    }
                });

            let ptyd_profile = meta
                .agent_profile
                .as_deref()
                .map(normalize_agent_slug)
                .filter(|p| p != "shell");
            let mut agent_type = ptyd_profile
                .or_else(|| {
                    persisted_meta
                        .and_then(|p| p.agent_type.as_deref())
                        .filter(|s| !s.trim().is_empty())
                        .map(normalize_agent_slug)
                })
                .or_else(|| {
                    if restored.is_none() {
                        prev.map(|p| p.agent_type.clone())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| "shell".into());

            let explicit_tele = self.session_ledger.explicit_telemetry(&meta.session_id);
            let mut normalized_agent = normalize_agent_slug(&agent_type);
            if let Some(exp_agent) = explicit_tele
                .and_then(|t| t.agent.as_deref())
                .map(normalize_agent_slug)
                .filter(|s| s != "shell" && s != "print")
            {
                agent_type = exp_agent.clone();
                normalized_agent = exp_agent;
            }
            let kind = if normalized_agent != "shell" {
                SessionKind::from_agent_type(&normalized_agent)
            } else {
                persisted_meta
                    .and_then(|p| p.kind.clone())
                    .unwrap_or_else(|| {
                        if restored.is_none() {
                            prev.map_or(SessionKind::Shell, |p| p.kind.clone())
                        } else {
                            SessionKind::Shell
                        }
                    })
            };

            let link_state = if meta.disconnected {
                SessionLinkState::Disconnected
            } else {
                meta.link_state
            };

            let sort_order = persisted.map_or(usize::MAX, |(order, _)| order);
            let carried_ctx_pct = if explicit_tele.is_some() {
                self.session_ledger.effective_ctx_pct(&meta.session_id)
            } else {
                prev.filter(|p| {
                    normalized_agent != "shell"
                        && normalize_agent_slug(&p.agent_type) == normalized_agent
                })
                .and_then(|p| p.ctx_pct)
            };
            let initial_status = explicit_tele
                .and_then(|t| t.status)
                .and_then(explicit_status_to_session_status)
                .unwrap_or(SessionStatus::Running);
            let name = if !is_pinned
                && is_home_username_title_noise(&raw_name, home_dir.as_deref(), env_user.as_deref())
            {
                fallback_session_label_for_cwd(
                    Some(&dir),
                    &normalized_agent,
                    home_dir.as_deref(),
                    env_user.as_deref(),
                )
            } else {
                raw_name
            };
            indexed_items.push((
                sort_order,
                idx,
                SessionItem {
                    id: meta.session_id.clone(),
                    name,
                    folder: folder_id,
                    host: meta.host.clone(),
                    workspace: workspace_label,
                    agent_type,
                    kind,
                    status: initial_status,
                    link_state,
                    disconnected: meta.disconnected,
                    ctx_pct: carried_ctx_pct,
                    buddy_id,
                    hat,
                    accessory,
                    dynamic_title,
                    title_pinned: is_pinned,
                },
            ));
        }

        indexed_items.sort_by_key(|(order, idx, _)| (*order, *idx));
        let items: Vec<SessionItem> = indexed_items.into_iter().map(|(_, _, item)| item).collect();

        let restored_active = restored
            .as_ref()
            .and_then(|ws| ws.active_session_id.as_deref())
            .filter(|id| {
                items.iter().any(|s| s.id == *id)
                    || existing_sessions
                        .get(*id)
                        .is_some_and(|s| s.kind.is_non_pty())
            })
            .map(ToOwned::to_owned);
        // A config.get echo can arrive long after the user has selected another
        // session. Only the initial list may restore focus from disk.
        let active_id = restored_active
            .as_ref()
            .filter(|_| !self.session_selection_initialized)
            .cloned()
            .or_else(|| {
                (items.iter().any(|s| s.id == prev_active_id) || prev_active_is_non_pty)
                    .then_some(prev_active_id)
            })
            .or_else(|| items.first().map(|s| s.id.clone()));

        let live_ids: std::collections::HashSet<&str> =
            items.iter().map(|s| s.id.as_str()).collect();
        self.workspace.retain_sessions(|id| live_ids.contains(id));
        self.synced_pty_dims
            .retain(|id, _| live_ids.contains(id.as_str()));
        self.session_selection_initialized |= !items.is_empty() || restored_active.is_some();
        self.left_rail
            .replace_sessions(folders, items, active_id.as_deref());
        self.sync_terminal_session();
    }

    /// Installs a sharded P-core [`PtyWorkerPool`] so newly attached PTY streams drain and
    /// VT-parse in parallel across `QOS_CLASS_USER_INTERACTIVE` shards instead of Thread 1 (`#463`).
    pub fn set_pty_worker_pool(&mut self, pool: Arc<PtyWorkerPool>) {
        self.workspace.set_pty_pool(pool);
    }

    /// Returns the installed [`PtyWorkerPool`], if any.
    #[must_use]
    pub fn pty_worker_pool(&self) -> Option<&Arc<PtyWorkerPool>> {
        self.workspace.pty_pool()
    }

    pub fn attach_active_pty_stream(&mut self, stream: UnixStream) -> Result<(), TerminalError> {
        self.attach_active_pty_stream_with_decoder(stream, ReplayFrameDecoder::Live)
    }

    pub fn attach_active_pty_stream_with_decoder(
        &mut self,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
    ) -> Result<(), TerminalError> {
        self.attach_active_pty_stream_with_decoder_and_initial(stream, decoder, &[])
    }

    fn attach_stream_to_terminal(
        pool: Option<&Arc<PtyWorkerPool>>,
        term: &mut TerminalSession,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
        initial_bytes: &[u8],
        initial_is_raw_replay: bool,
        is_active: bool,
    ) -> Result<(), TerminalError> {
        if let Some(pool) = pool {
            term.attach_stream_pooled_with_initial(
                pool,
                stream,
                decoder,
                initial_bytes,
                initial_is_raw_replay,
                is_active,
            )
        } else {
            term.attach_stream_with_decoder(stream, decoder)?;
            if !initial_bytes.is_empty() {
                if initial_is_raw_replay {
                    term.feed_replay_bytes(initial_bytes);
                } else if let Err(err) = term.feed_framed_bytes(initial_bytes) {
                    term.detach_stream();
                    return Err(err);
                }
            }
            Ok(())
        }
    }

    /// Attaches a live `owo-ptyd` stream to the active session, atomically feeding any
    /// pre-drained `initial_bytes` through `decoder` before handing the stream to a
    /// [`PtyWorkerPool`] shard (when installed).
    pub fn attach_active_pty_stream_with_decoder_and_initial(
        &mut self,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
        initial_bytes: &[u8],
    ) -> Result<(), TerminalError> {
        self.attach_active_pty_stream_inner(stream, decoder, initial_bytes, false)
    }

    fn attach_active_pty_stream_inner(
        &mut self,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
        initial_bytes: &[u8],
        initial_is_raw_replay: bool,
    ) -> Result<(), TerminalError> {
        self.live_pty_enabled = true;
        let was_offline = Self::session_offline_banner_visible(self.terminal());
        let pool = self.workspace.pty_pool().cloned();
        Self::attach_stream_to_terminal(
            pool.as_ref(),
            self.terminal_mut(),
            stream,
            decoder,
            initial_bytes,
            initial_is_raw_replay,
            true,
        )?;
        let theme = self.resolved_theme();
        Self::apply_session_theme(self.terminal_mut(), &theme);
        let sid = self.terminal().session_id().to_owned();
        self.synced_pty_dims.remove(&sid);
        let mut tele = *self.terminal().telemetry();
        tele.link_offline = false;
        self.terminal_mut().set_telemetry(tele);
        if Self::session_offline_banner_visible(self.terminal()) != was_offline {
            let _ = self.sync_terminal_grid_for_current_viewport();
        }
        if self.live_workspace {
            let live_sid = self.terminal().session_id().to_owned();
            let live_fd = self.terminal().attached_fd();
            self.monitor_wire.set_live_pty_info(Some(live_sid), live_fd);
        }
        Ok(())
    }

    /// Attaches a live `owo-ptyd` `socketpair` stream directly to `session_id` (active or
    /// background), preserving every session's independent VT100 screen & scrollback.
    pub fn attach_pty_stream_for_session(
        &mut self,
        session_id: &str,
        stream: UnixStream,
    ) -> Result<(), TerminalError> {
        self.attach_pty_stream_for_session_with_decoder(
            session_id,
            stream,
            ReplayFrameDecoder::Live,
        )
    }

    /// Attaches a live `owo-ptyd` `socketpair` stream with explicit [`ReplayFrameDecoder`]
    /// (`pty-framed.<session_id>` `OWOR` v1 replay boundary or raw fallback).
    pub fn attach_pty_stream_for_session_with_decoder(
        &mut self,
        session_id: &str,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
    ) -> Result<(), TerminalError> {
        self.attach_pty_stream_for_session_with_decoder_and_initial(
            session_id,
            stream,
            decoder,
            &[],
        )
    }

    /// Attaches a live `owo-ptyd` `socketpair` stream with explicit [`ReplayFrameDecoder`] and
    /// optional pre-drained `initial_bytes` (atomically decoded before shard registration).
    pub fn attach_pty_stream_for_session_with_decoder_and_initial(
        &mut self,
        session_id: &str,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
        initial_bytes: &[u8],
    ) -> Result<(), TerminalError> {
        self.attach_pty_stream_for_session_inner(session_id, stream, decoder, initial_bytes, false)
    }

    pub(crate) fn attach_pty_stream_for_session_inner(
        &mut self,
        session_id: &str,
        stream: UnixStream,
        decoder: ReplayFrameDecoder,
        initial_bytes: &[u8],
        initial_is_raw_replay: bool,
    ) -> Result<(), TerminalError> {
        self.live_pty_enabled = true;
        if self.terminal().session_id() == session_id || session_id.is_empty() {
            return self.attach_active_pty_stream_inner(
                stream,
                decoder,
                initial_bytes,
                initial_is_raw_replay,
            );
        }
        let cols = self.terminal().with_vt(|vt| vt.cols());
        let rows = self.terminal().with_vt(|vt| vt.rows());
        let host_tele = *self.terminal().telemetry();
        let sess_name = self
            .left_rail
            .sessions()
            .iter()
            .find(|s| s.id == session_id)
            .map(|s| self.left_rail.effective_session_title(s).to_owned())
            .unwrap_or_else(|| session_id.to_owned());
        let active_metrics = self.terminal().surface().cell_metrics();
        let theme = self.resolved_theme();
        let pool_opt = self.workspace.pty_pool().cloned();
        if self.workspace.session(session_id).is_none() {
            let entry = self.workspace.ensure_session(session_id);
            let _ = entry.resize(cols, rows);
            entry.surface_mut().set_cell_metrics(active_metrics);
            entry.set_session_name(sess_name);
            entry.set_telemetry(TelemetryStripData {
                ctx_pct: None,
                five_h_pct: None,
                seven_d_pct: None,
                pace_delta_pct: None,
                cpu_pct: host_tele.cpu_pct,
                ram_pct: host_tele.ram_pct,
                ssd_pct: host_tele.ssd_pct,
                link_offline: false,
            });
        }
        let entry = self.workspace.ensure_session(session_id);
        Self::attach_stream_to_terminal(
            pool_opt.as_ref(),
            entry,
            stream,
            decoder,
            initial_bytes,
            initial_is_raw_replay,
            false,
        )?;
        Self::apply_session_theme(entry, &theme);
        self.synced_pty_dims.remove(session_id);
        let mut tele = *entry.telemetry();
        tele.link_offline = false;
        entry.set_telemetry(tele);
        Ok(())
    }

    pub fn terminal_for_session_mut(&mut self, session_id: &str) -> Option<&mut TerminalSession> {
        if session_id.is_empty() {
            Some(self.workspace.active_session_mut())
        } else {
            self.workspace.session_mut(session_id)
        }
    }

    /// Drains active and hidden-tab terminal state, separating `active_bytes`, `bg_bytes`, and
    /// `status_changed` so background output never wakes 120 Hz `CVDisplayLink` (`#463`).
    pub fn poll_terminal_result(&mut self) -> Result<PollTerminalResult, TerminalError> {
        let active_res = if self.terminal().is_pooled() {
            self.terminal_mut().sync_pooled_output()
        } else {
            self.terminal_mut()
                .poll_output()
                .map(|n| (n, 0usize, false))
        };
        if let Some(clip) = self.terminal_mut().take_pending_clipboard_store() {
            self.lock_outbox().clipboard_copy = Some(clip);
        }
        let mut bg_total = 0usize;
        let mut bg_status_changed = false;
        let active_sid = self.workspace.active_session_id().to_owned();
        for (sid, term) in self.workspace.sessions_mut() {
            if sid == &active_sid {
                continue;
            }
            if term.is_pooled() {
                match term.sync_pooled_output() {
                    Ok((a, b, sc)) => {
                        bg_total = bg_total.saturating_add(a).saturating_add(b);
                        bg_status_changed |= sc;
                    }
                    Err(_) => {
                        bg_status_changed = true;
                    }
                }
                let _ = term.take_pending_clipboard_store();
            } else if term.is_attached() {
                if let Ok(n) = term.poll_output() {
                    bg_total = bg_total.saturating_add(n);
                }
                let _ = term.take_pending_clipboard_store();
            }
        }
        let cwds_changed = self.sync_terminal_cwds();
        let titles_changed = self.sync_terminal_titles();
        active_res.map(|(active_bytes, extra_bg, active_sc)| PollTerminalResult {
            active_bytes,
            bg_bytes: bg_total.saturating_add(extra_bg),
            status_changed: active_sc || bg_status_changed || cwds_changed || titles_changed,
        })
    }

    /// Syncs ONLY hidden pooled sessions (without touching the active terminal's dirty state)
    /// so `run_owod_mux_loop`'s 500ms parked check propagates hidden-tab OSC 0/2/7/133/7501/7577
    /// metadata onto `left_rail` while the active tab is idle (`#463`).
    pub(crate) fn sync_background_pooled_sessions(&mut self) -> (usize, bool) {
        let mut bg_bytes = 0usize;
        let mut status_changed = false;
        let active_sid = self.workspace.active_session_id().to_owned();
        for (sid, term) in self.workspace.sessions_mut() {
            if sid == &active_sid {
                continue;
            }
            if term.is_pooled() {
                match term.sync_pooled_output() {
                    Ok((a, b, sc)) => {
                        bg_bytes = bg_bytes.saturating_add(a).saturating_add(b);
                        status_changed |= sc;
                    }
                    Err(_) => {
                        status_changed = true;
                    }
                }
                let _ = term.take_pending_clipboard_store();
            }
        }
        let cwds_changed = self.sync_terminal_cwds();
        let titles_changed = self.sync_terminal_titles();
        (bg_bytes, status_changed || cwds_changed || titles_changed)
    }

    pub fn poll_active_terminal(&mut self) -> Result<usize, TerminalError> {
        self.poll_terminal_result()
            .map(PollTerminalResult::total_bytes)
    }

    #[must_use]
    pub fn surfaces(&self) -> &crate::surface_registry::SurfaceRegistry {
        &self.surfaces
    }

    pub fn surfaces_mut(&mut self) -> &mut crate::surface_registry::SurfaceRegistry {
        &mut self.surfaces
    }

    /// Live non-PTY IDs from the registry plus any surviving left-rail surface tiles.
    #[must_use]
    pub fn live_surface_session_ids(&self) -> Vec<String> {
        let mut ids = self.surfaces.all_live_session_ids();
        for session in self.left_rail.sessions() {
            if session.kind.is_non_pty() && !ids.iter().any(|id| id == &session.id) {
                ids.push(session.id.clone());
            }
        }
        ids
    }

    #[must_use]
    pub fn active_accepts_pty_input(&self) -> bool {
        self.left_rail.active_session().is_none_or(|s| {
            crate::surface_registry::SurfaceRegistry::capabilities_for_kind(&s.kind)
                .accepts_pty_input
        })
    }

    #[must_use]
    pub fn active_is_print_surface(&self) -> bool {
        self.left_rail
            .active_session()
            .is_some_and(|s| s.kind == SessionKind::Print)
    }

    #[must_use]
    pub fn active_is_docked_stage(&self) -> bool {
        self.left_rail
            .active_session()
            .is_some_and(|s| matches!(s.kind, SessionKind::ExternalApp(_)))
    }

    #[must_use]
    pub fn active_context_descriptor(
        &self,
    ) -> Option<crate::surface_registry::SurfaceContextDescriptor> {
        let active = self.left_rail.active_session()?;
        self.surfaces
            .context_descriptor_for_session(&active.id, &active.kind)
    }

    pub fn send_terminal_input(&mut self, bytes: &[u8]) -> Result<usize, TerminalError> {
        if !self.active_accepts_pty_input() {
            return Ok(0);
        }
        let written = self.terminal_mut().send_input(bytes)?;
        self.record_cursor_activity(self.last_shell_now_ms);
        Ok(written)
    }

    /// Computes the exact VT100 `(cols, rows)` for `(logical_width, logical_height)` given the
    /// current right-panel state and offline banner visibility.
    #[must_use]
    pub fn terminal_grid_for_current_state(
        &self,
        logical_width: u32,
        logical_height: u32,
    ) -> (u16, u16) {
        let pane = self.terminal_pane_rect((logical_width, logical_height));
        crate::terminal_workspace::terminal_grid_for_pane_with_metrics(
            pane,
            Self::session_offline_banner_visible(self.terminal()),
            self.terminal().surface().cell_metrics(),
        )
    }

    /// Re-syncs active VT100/PTY dimensions to match `(logical_width, logical_height)`,
    /// current right-panel state, and offline banner visibility.
    ///
    /// Idempotent: emits `PtyShellAction::ResizeSession` only when `(cols, rows)` changes.
    pub fn sync_terminal_grid_for_viewport(
        &mut self,
        logical_width: u32,
        logical_height: u32,
    ) -> bool {
        self.last_viewport = (logical_width, logical_height);
        let (cols, rows) = self.terminal_grid_for_current_state(logical_width, logical_height);
        let cur = self.terminal();
        if cur.with_vt(|vt| vt.cols()) == cols && cur.with_vt(|vt| vt.rows()) == rows {
            return false;
        }
        self.resize_active_terminal(cols, rows).is_ok()
    }

    fn sync_terminal_grid_for_current_viewport(&mut self) -> bool {
        let (w, h) = self.last_viewport;
        self.sync_terminal_grid_for_viewport(w, h)
    }

    fn push_resize_session_action(&mut self, session_id: String, cols: u16, rows: u16) {
        self.synced_pty_dims
            .insert(session_id.clone(), (cols, rows));
        {
            let mut outbox = self.lock_outbox();
            if let Some(existing) = outbox.pty_actions.iter_mut().rev().find_map(|a| match a {
                PtyShellAction::ResizeSession {
                    session_id: sid,
                    cols: c,
                    rows: r,
                } if *sid == session_id => Some((c, r)),
                _ => None,
            }) {
                *existing.0 = cols;
                *existing.1 = rows;
                return;
            }
            outbox.pty_actions.push(PtyShellAction::ResizeSession {
                session_id,
                cols,
                rows,
            });
        }
    }

    /// Resizes ONLY the active terminal grid during live window resize drags, deferring
    /// background-tab reflow until resize settles or the background tab is activated (`#350`).
    pub fn resize_active_local_terminal_grid(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Result<ResizeRequest, TerminalError> {
        self.terminal_mut().resize(cols, rows)
    }

    pub fn resize_active_terminal(
        &mut self,
        cols: u16,
        rows: u16,
    ) -> Result<ResizeRequest, TerminalError> {
        let req = self.terminal_mut().resize(cols, rows)?;
        self.workspace.resize_all(cols, rows);
        self.push_resize_session_action(req.session_id.clone(), req.cols, req.rows);
        Ok(req)
    }

    fn current_helper_brain_label(&self) -> (String, String) {
        let amb = self.left_rail.habitat().ambient();
        let brain = amb
            .brain
            .as_deref()
            .unwrap_or_else(|| self.settings.buddy_brain());
        format_buddy_brain_status(
            brain,
            amb.model_loaded,
            amb.inference_device.as_deref(),
            amb.fallback_reason.as_deref(),
        )
    }

    fn current_buddy_picker_state(&self) -> (String, String, BuddyHat, BuddyAccessory) {
        match self.buddy_picker_target() {
            Some(BuddyPickerTarget::Session(sid)) => {
                if let Some(sess) = self.left_rail.sessions().iter().find(|s| s.id == *sid) {
                    return (
                        format!(
                            "CUSTOMIZE {}",
                            self.left_rail
                                .effective_session_title(sess)
                                .to_ascii_uppercase()
                        ),
                        sess.buddy_id.clone(),
                        sess.hat,
                        sess.accessory,
                    );
                }
            }
            Some(BuddyPickerTarget::Helper) | None => {}
        }
        let hab = self.left_rail.habitat();
        (
            "CUSTOMIZE PET BUDDY".to_owned(),
            hab.helper_buddy_id().to_owned(),
            hab.hat,
            hab.accessory,
        )
    }

    fn current_buddy_picker_active_index(&self) -> usize {
        let (_, buddy_id, hat, acc) = self.current_buddy_picker_state();
        match self.buddy_picker_tab {
            BuddyPickerTab::Buddy => self
                .pack_store
                .buddies()
                .all_entries()
                .iter()
                .position(|e| e.id == buddy_id)
                .unwrap_or(0),
            BuddyPickerTab::Hat => BuddyHat::ALL.iter().position(|&h| h == hat).unwrap_or(0),
            BuddyPickerTab::Accessory => BuddyAccessory::ALL
                .iter()
                .position(|&a| a == acc)
                .unwrap_or(0),
        }
    }

    fn apply_buddy_picker_selection(
        &mut self,
        buddy_id: Option<&str>,
        hat: Option<BuddyHat>,
        accessory: Option<BuddyAccessory>,
    ) {
        let (_, cur_buddy, cur_hat, cur_acc) = self.current_buddy_picker_state();
        let next_buddy = buddy_id.unwrap_or(&cur_buddy).to_owned();
        let next_hat = hat.unwrap_or(cur_hat);
        let next_acc = accessory.unwrap_or(cur_acc);
        match self.buddy_picker_target().cloned() {
            Some(BuddyPickerTarget::Session(sid)) => {
                let _ = self
                    .left_rail
                    .set_session_buddy(&sid, &next_buddy, next_hat, next_acc);
            }
            Some(BuddyPickerTarget::Helper) => {
                let hab = self.left_rail.habitat_mut();
                hab.set_helper_buddy_id(&next_buddy);
                hab.hat = next_hat;
                hab.accessory = next_acc;
                if buddy_id.is_some() && next_buddy != cur_buddy {
                    self.lock_outbox()
                        .buddy_actions
                        .push(BuddyShellAction::Select {
                            buddy_id: next_buddy.clone(),
                        });
                    let now_ms = self.last_shell_now_ms;
                    self.queue_mux_buddy_event(
                        "mux.action",
                        &format!("species:{next_buddy}"),
                        None,
                        None,
                        now_ms,
                    );
                }
                if hat.is_some() {
                    let prev_gear = match cur_hat {
                        BuddyHat::None | BuddyHat::Auto => None,
                        other => Some(other.id()),
                    };
                    let next_gear = match next_hat {
                        BuddyHat::None | BuddyHat::Auto => None,
                        other => Some(other.id()),
                    };
                    if next_gear != prev_gear {
                        self.lock_outbox()
                            .buddy_actions
                            .push(BuddyShellAction::Equip {
                                buddy_id: next_buddy.clone(),
                                slot: "hat".to_owned(),
                                gear_id: next_gear.map(str::to_owned),
                            });
                        let now_ms = self.last_shell_now_ms;
                        let hat_label = next_gear.unwrap_or("none");
                        self.queue_mux_buddy_event(
                            "mux.action",
                            &format!("hat:{hat_label}"),
                            None,
                            None,
                            now_ms,
                        );
                    }
                }
                if accessory.is_some() {
                    let prev_gear = match cur_acc {
                        BuddyAccessory::None => None,
                        other => Some(other.id()),
                    };
                    let next_gear = match next_acc {
                        BuddyAccessory::None => None,
                        other => Some(other.id()),
                    };
                    if next_gear != prev_gear {
                        self.lock_outbox()
                            .buddy_actions
                            .push(BuddyShellAction::Equip {
                                buddy_id: next_buddy,
                                slot: "accessory".to_owned(),
                                gear_id: next_gear.map(str::to_owned),
                            });
                    }
                }
            }
            None => {}
        }
    }

    fn trigger_named_buddy_anim(&mut self, anim: &str, now_ms: u64) {
        self.helper_named_anim = Some((
            anim.to_owned(),
            now_ms.saturating_add(HELPER_NAMED_ANIM_DURATION_MS),
        ));
        self.lock_outbox()
            .buddy_actions
            .push(BuddyShellAction::Animate {
                animation: anim.to_owned(),
            });
        self.queue_mux_buddy_event("mux.action", &format!("animate:{anim}"), None, None, now_ms);
        let brain = self.settings.buddy_brain();
        if !self.live_workspace {
            self.monitor_wire.record_wire_frame(
                now_ms,
                "owo-mux",
                "owo-buddyd",
                "buddy.animate",
                48,
                96,
                json!({ "anim": anim, "brain": brain }),
            );
        }
    }

    fn trigger_buddy_care(&mut self, action: &str) {
        if !matches!(action, "pet" | "feed" | "play" | "nap" | "wake") {
            return;
        }
        self.lock_outbox()
            .buddy_actions
            .push(BuddyShellAction::Care {
                action: action.to_owned(),
            });
        self.anim_dirty = true;
    }

    fn push_helper_line(&mut self, kind: HelperLogKind, text: impl Into<String>) {
        self.helper_lines.push(HelperLogLine {
            kind,
            text: text.into(),
        });
        if self.helper_lines.len() > HELPER_LOG_CAPACITY {
            let overflow = self.helper_lines.len() - HELPER_LOG_CAPACITY;
            self.helper_lines.drain(0..overflow);
        }
    }

    fn run_helper_command(&mut self, raw: &str, now_ms: u64) {
        let cmd = raw.trim();
        if cmd.is_empty() {
            return;
        }
        let is_slash = cmd.starts_with('/');
        self.push_helper_line(HelperLogKind::Cmd, format!("> {cmd}"));
        match parse_helper_intent(cmd) {
            HelperIntent::Clear => {
                self.helper_lines.clear();
                self.helper_cleared_through_request_id = self
                    .helper_cleared_through_request_id
                    .max(self.next_helper_request_id.saturating_sub(1));
                self.helper_thinking_request_id = None;
                self.lock_outbox()
                    .helper_agent_requests
                    .retain(|r| is_ctx_agent_request_id(r.request_id));
                self.helper_pending_approval = None;
                self.helper_approval_submitting_id = None;
                self.helper_approval_input.clear();
                self.lock_outbox().helper_approval_actions.clear();
                self.lock_outbox().buddy_actions.retain(|a| {
                    !matches!(
                        a,
                        BuddyShellAction::Ask { request_id, .. }
                            if !is_ctx_agent_request_id(*request_id)
                    )
                });
                self.push_helper_line(HelperLogKind::Sys, "OwO Helper v2 | cleared | type /help");
            }
            HelperIntent::Help => {
                self.push_helper_line(
                    HelperLogKind::Ok,
                    "[OK] /biome [name] · /<biome> · /scheme [name] · /buddy [name|picker]",
                );
                self.push_helper_line(
                    HelperLogKind::Ok,
                    "[OK] /brain <auto|buddy|agy|claude|codex|pi|off> · /status · /tickets · /artifacts · /speak · /settings",
                );
                self.push_helper_line(
                    HelperLogKind::Ok,
                    "[OK] /new [name] · /launch <app> · /organize · /clear-sessions · /refresh · /clear · /help · or ask in plain English",
                );
            }
            HelperIntent::Brain(arg) => self.execute_helper_brain(arg.as_deref()),
            HelperIntent::Status => self.execute_helper_status(),
            HelperIntent::Tickets => self.execute_helper_tickets(),
            HelperIntent::Artifacts => {
                self.open_right_panel_tab(RightPanelTab::Files);
                let count = self.right_panel.artifacts.len();
                self.push_helper_line(
                    HelperLogKind::Ok,
                    format!("[OK] opened Right Panel -> Artifacts ({count} artifacts)"),
                );
            }
            HelperIntent::Speak => {
                self.open_right_panel_tab(RightPanelTab::Speak);
                let count = self.right_panel.dictations.len();
                let status = self.right_panel.speak_status.label();
                self.push_helper_line(
                    HelperLogKind::Ok,
                    format!("[OK] opened Right Panel -> Speak ({count} transcripts · {status})"),
                );
            }
            HelperIntent::Settings => {
                self.close_all_overlays();
                self.settings.is_open = true;
                let count = self.settings.entries().len();
                self.push_helper_line(
                    HelperLogKind::Ok,
                    format!("[OK] opened Unified Settings ({count} entries)"),
                );
            }
            HelperIntent::Refresh => {
                self.queue_refresh_request(RefreshRequest::LiveRefresh);
                self.push_helper_line(HelperLogKind::Ok, "[OK] live refresh triggered");
            }
            HelperIntent::NewSession(name) => self.execute_helper_new_session(name, now_ms),
            HelperIntent::LaunchComponent(target) => {
                let fallback = !is_slash && self.can_route_to_helper_brain();
                if !self.launch_discovered_component(&target, !fallback) && fallback {
                    self.queue_helper_agent_request(cmd);
                }
            }
            HelperIntent::OrganizeSessions => self.execute_helper_organize_sessions(),
            HelperIntent::ClearAllSessions => self.execute_helper_clear_all_sessions(),
            HelperIntent::Biome(arg) => {
                self.execute_helper_biome(arg.as_deref(), is_slash, cmd, now_ms)
            }
            HelperIntent::Buddy(arg) => {
                self.execute_helper_buddy(arg.as_deref(), is_slash, cmd, now_ms)
            }
            HelperIntent::Animate(anim) => {
                self.trigger_named_buddy_anim(anim, now_ms);
                self.push_helper_line(HelperLogKind::Ok, format!("[OK] buddy.animate -> {anim}"));
            }
            HelperIntent::Care(action) => {
                self.trigger_buddy_care(action);
                self.push_helper_line(HelperLogKind::Ok, format!("[OK] buddy.care -> {action}"));
            }
            HelperIntent::SlashShorthand(slug) => {
                if self.resolve_biome_id(&slug).is_some() || is_known_biome_shorthand(&slug) {
                    self.execute_helper_biome(Some(&slug), true, cmd, now_ms);
                } else {
                    self.execute_helper_unknown(cmd);
                }
            }
            HelperIntent::AgentPrompt(prompt) => {
                if self.can_route_to_helper_brain() {
                    self.queue_helper_agent_request(&prompt);
                } else {
                    self.execute_helper_unknown(cmd);
                }
            }
            HelperIntent::Unknown(_) => {
                if self.can_route_to_helper_brain() && !is_slash {
                    self.queue_helper_agent_request(cmd);
                } else {
                    self.execute_helper_unknown(cmd);
                }
            }
        }
    }

    fn execute_helper_organize_sessions(&mut self) {
        struct OrganizeSessionSnapshot {
            sid: String,
            name: String,
            current_folder: String,
            workspace: String,
            agent_type: String,
            cwd: Option<String>,
            has_dynamic_title: bool,
            pinned: bool,
        }
        let snapshots: Vec<OrganizeSessionSnapshot> = self
            .left_rail
            .sessions()
            .iter()
            .map(|s| OrganizeSessionSnapshot {
                sid: s.id.clone(),
                name: s.name.clone(),
                current_folder: s.folder.clone(),
                workspace: s.workspace.clone(),
                agent_type: s.agent_type.clone(),
                cwd: self
                    .session_ledger
                    .cwd(&s.id)
                    .map(|p| p.to_string_lossy().into_owned()),
                has_dynamic_title: s.dynamic_title.is_some(),
                pinned: s.title_pinned,
            })
            .collect();

        if snapshots.is_empty() {
            self.push_helper_line(HelperLogKind::Ok, "[OK] no open sessions to organize");
            return;
        }

        let mut name_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for snap in &snapshots {
            let key = snap.name.trim().to_ascii_lowercase();
            *name_counts.entry(key).or_insert(0) += 1;
        }

        let mut used_titles: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut target_folder_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut folders_created = 0usize;
        let mut sessions_renamed = 0usize;
        let mut sessions_moved = 0usize;

        for OrganizeSessionSnapshot {
            sid,
            name,
            current_folder,
            workspace,
            agent_type,
            cwd,
            has_dynamic_title,
            pinned,
        } in &snapshots
        {
            let group_label = derive_session_group_label_with_env(
                cwd.as_deref(),
                workspace,
                agent_type,
                name,
                self.home_dir.as_deref(),
                self.env_username.as_deref(),
            );
            let (folder_id, created) = self.left_rail.ensure_folder_named(&group_label);
            if created {
                self.enqueue_created_folder(&folder_id);
                folders_created += 1;
            }
            target_folder_ids.insert(folder_id.clone());

            let trimmed_name = name.trim();
            let is_duplicate = name_counts
                .get(&trimmed_name.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                > 1;
            let desired_title = if *pinned || *has_dynamic_title {
                trimmed_name.to_owned()
            } else if is_generic_session_title_with_env(
                trimmed_name,
                self.home_dir.as_deref(),
                self.env_username.as_deref(),
            ) || is_duplicate
            {
                let agent_clean = agent_type.trim();
                let base = if !agent_clean.is_empty()
                    && !agent_clean.eq_ignore_ascii_case("shell")
                    && !agent_clean.eq_ignore_ascii_case("local")
                    && !group_label.eq_ignore_ascii_case(agent_clean)
                {
                    format!("{group_label} ({agent_clean})")
                } else {
                    group_label.clone()
                };
                let mut candidate = base.clone();
                let mut suffix = 2u32;
                while used_titles.contains(&candidate.to_ascii_lowercase()) {
                    candidate = format!("{base} #{suffix}");
                    suffix = suffix.saturating_add(1);
                }
                candidate
            } else {
                trimmed_name.to_owned()
            };
            used_titles.insert(desired_title.to_ascii_lowercase());

            if !*pinned
                && !*has_dynamic_title
                && desired_title != trimmed_name
                && self
                    .left_rail
                    .update_session_fallback_identity(sid, None, Some(&desired_title))
            {
                self.lock_outbox()
                    .pty_actions
                    .push(PtyShellAction::RenameSession {
                        session_id: sid.clone(),
                        title: desired_title,
                    });
                sessions_renamed += 1;
            }

            if current_folder != &folder_id
                && self.left_rail.move_session_to_folder(sid, &folder_id)
            {
                self.lock_outbox()
                    .pty_actions
                    .push(PtyShellAction::MoveSession {
                        session_id: sid.clone(),
                        folder_id: Some(folder_id),
                    });
                sessions_moved += 1;
            }
        }

        if sessions_renamed > 0 {
            self.sync_terminal_session();
        }

        // Capture any folders auto-dissolved during moves in optional-folders mode.
        let mut deleted_folder_ids: Vec<String> = self.left_rail.take_dissolved_folder_ids();
        for fid in &deleted_folder_ids {
            self.lock_outbox()
                .pty_actions
                .push(PtyShellAction::DeleteFolder {
                    folder_id: fid.clone(),
                });
        }

        // Delete any remaining empty folders (e.g. in mandatory-folder mode or pre-existing stale folders).
        let stale_empty_ids: Vec<String> = self
            .left_rail
            .folders()
            .iter()
            .filter(|f| {
                !target_folder_ids.contains(&f.id)
                    && !self.left_rail.sessions().iter().any(|s| s.folder == f.id)
            })
            .map(|f| f.id.clone())
            .collect();
        for fid in stale_empty_ids {
            if let Some(outcome) = self.left_rail.delete_folder_safe(&fid) {
                if !deleted_folder_ids
                    .iter()
                    .any(|id| id == &outcome.deleted_folder_id)
                {
                    deleted_folder_ids.push(outcome.deleted_folder_id.clone());
                    self.lock_outbox()
                        .pty_actions
                        .push(PtyShellAction::DeleteFolder {
                            folder_id: outcome.deleted_folder_id,
                        });
                }
            }
        }

        self.anim_dirty = true;
        self.push_helper_line(
            HelperLogKind::Ok,
            format!(
                "[OK] organized {} sessions into {} folders ({} created, {} renamed, {} moved, {} empty removed)",
                snapshots.len(),
                target_folder_ids.len(),
                folders_created,
                sessions_renamed,
                sessions_moved,
                deleted_folder_ids.len()
            ),
        );
    }

    fn execute_helper_clear_all_sessions(&mut self) {
        let session_ids: Vec<String> = self
            .left_rail
            .sessions()
            .iter()
            .map(|s| s.id.clone())
            .collect();
        if session_ids.is_empty() {
            self.push_helper_line(HelperLogKind::Ok, "[OK] no open sessions to close");
            return;
        }

        let mut closed = 0usize;
        for sid in session_ids {
            let external_svc = self
                .left_rail
                .sessions()
                .iter()
                .find(|s| s.id == sid)
                .and_then(|s| s.kind.external_app_service_id().map(ToOwned::to_owned));
            if self.left_rail.delete_session(&sid) {
                self.cleanup_removed_session_state(&sid);
                self.queue_close_session_action(&sid, external_svc);
                closed += 1;
            }
        }

        self.terminal_mut().detach_stream();
        self.enqueue_dissolved_folder_deletes();
        self.sync_terminal_session();
        self.anim_dirty = true;
        let now_ms = self.last_shell_now_ms;
        self.queue_mux_buddy_event(
            "mux.sessions_cleared",
            "all sessions closed",
            None,
            None,
            now_ms,
        );
        self.push_helper_line(
            HelperLogKind::Ok,
            format!("[OK] closed {closed} session(s)"),
        );
    }

    fn execute_helper_brain(&mut self, arg: Option<&str>) {
        match arg.map(str::trim).filter(|s| !s.is_empty()) {
            None => {
                let badge = self.effective_helper_brain_badge();
                self.push_helper_line(
                    HelperLogKind::Ok,
                    format!(
                        "[OK] {badge} (mode: {} — use /brain auto|buddy|agy|claude|codex|pi|off)",
                        self.helper_brain_selection.as_str()
                    ),
                );
            }
            Some(raw) => match HelperBrainSelection::parse(raw) {
                Some(sel) => {
                    self.select_helper_brain_from_ui(sel);
                    let badge = self.effective_helper_brain_badge();
                    self.push_helper_line(
                        HelperLogKind::Ok,
                        format!("[OK] helper brain -> {} ({badge})", sel.as_str()),
                    );
                }
                None => {
                    self.push_helper_line(
                        HelperLogKind::Sys,
                        format!(
                            "[?] Unknown brain '{raw}' — use /brain auto|buddy|agy|claude|codex|pi|off"
                        ),
                    );
                }
            },
        }
    }

    fn open_right_panel_tab(&mut self, tab: RightPanelTab) {
        let was_open = self.right_panel.is_open;
        self.right_panel.is_open = true;
        self.right_panel.set_tab(tab);
        if !was_open {
            let _ = self.sync_terminal_grid_for_current_viewport();
        }
    }

    fn execute_helper_status(&mut self) {
        let chrome = chrome_style_as_str(self.chrome_style());
        let active_theme = if self.active_biome_id == DEFAULT_BIOME {
            format!("{} ({})", self.active_biome_id, self.active_color_scheme)
        } else {
            self.active_biome_id.clone()
        };
        let enabled_auth = self
            .top_bar
            .auth_providers
            .iter()
            .filter(|p| p.enabled)
            .count();
        if self.live_workspace {
            let line = {
                let snap = self.monitor_wire.snapshot();
                let total_daemons = snap.daemons.len();
                let online_names: Vec<&str> = snap
                    .daemons
                    .iter()
                    .filter(|d| d.online)
                    .map(|d| d.name.as_str())
                    .collect();
                let online_cnt = online_names.len();
                let online_summary = if online_names.is_empty() {
                    "none".to_owned()
                } else {
                    online_names.join(", ")
                };
                let tele = *self.terminal().telemetry();
                let sess_names: Vec<&str> = self
                    .left_rail
                    .sessions()
                    .iter()
                    .map(|s| self.left_rail.effective_session_title(s))
                    .collect();
                let line = format!(
                    "[OK] daemons {online_cnt}/{total_daemons} online ({online_summary}) | CPU {}% RAM {}% SSD {}% | {} sessions ({}) | biome {active_theme} ({chrome}) | {enabled_auth} auth",
                    tele.cpu_pct,
                    tele.ram_pct,
                    tele.ssd_pct,
                    sess_names.len(),
                    sess_names.join(", ")
                );
                let _ = (online_cnt, total_daemons);
                line
            };
            self.push_helper_line(HelperLogKind::Ok, line);
            return;
        }
        let degraded = self
            .left_rail
            .sessions()
            .iter()
            .filter(|s| s.is_disconnected())
            .count();
        let sess_count = self.left_rail.sessions().len();
        self.push_helper_line(
            HelperLogKind::Ok,
            format!(
                "[OK] owod 0.0% idle | {enabled_auth} auth pills live | {degraded} remote link degraded | biome {active_theme} ({chrome}) | {sess_count} sessions"
            ),
        );
    }

    fn execute_helper_tickets(&mut self) {
        self.open_right_panel_tab(RightPanelTab::Tickets);
        let total = self.right_panel.tickets.len();
        let mut open_cnt = 0usize;
        let mut in_progress_cnt = 0usize;
        let mut done_cnt = 0usize;
        for t in &self.right_panel.tickets {
            match t.status.trim().to_ascii_lowercase().as_str() {
                "in_progress" | "in-progress" | "active" => in_progress_cnt += 1,
                "done" | "closed" | "completed" => done_cnt += 1,
                _ => open_cnt += 1,
            }
        }
        self.push_helper_line(
            HelperLogKind::Ok,
            format!(
                "[OK] opened Right Panel -> Tickets ({total} total: {open_cnt} open, {in_progress_cnt} in_progress, {done_cnt} done)"
            ),
        );
    }

    fn execute_helper_new_session(&mut self, name: Option<String>, now_ms: u64) {
        let id = self.spawn_quick_session(now_ms);
        let display_name = if let Some(custom_name) = name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        {
            if self.left_rail.start_rename_session(&id) {
                self.left_rail.set_inline_rename_draft(&custom_name);
                let _ = self.left_rail.commit_inline_rename();
            }
            {
                let mut actions = std::mem::take(&mut self.lock_outbox().pty_actions);
                for action in actions.iter_mut().rev() {
                    if let PtyShellAction::CreateSession {
                        session_id, title, ..
                    } = action
                    {
                        if *session_id == id {
                            *title = custom_name.clone();
                            break;
                        }
                    }
                }
                self.lock_outbox().pty_actions = actions;
            }
            self.sync_terminal_session();
            custom_name
        } else {
            id.clone()
        };
        self.push_helper_line(
            HelperLogKind::Ok,
            format!("[OK] created session -> {display_name}"),
        );
    }

    fn execute_helper_biome(
        &mut self,
        arg: Option<&str>,
        is_slash: bool,
        raw_cmd: &str,
        now_ms: u64,
    ) {
        let chosen = match arg.map(str::trim).filter(|s| !s.is_empty()) {
            None => {
                let id = self.step_palette(1);
                self.record_biome_in_settings(now_ms);
                self.push_helper_line(HelperLogKind::Ok, format!("[OK] biome -> {id}"));
                return;
            }
            Some(query) => {
                if let Some(found) = self.resolve_biome_id(query) {
                    let _ = self.select_biome(&found);
                    found
                } else {
                    if !is_slash && self.can_route_to_helper_brain() {
                        self.queue_helper_agent_request(raw_cmd);
                        return;
                    }
                    let loaded_biomes: Vec<&str> = self
                        .pack_store
                        .palettes()
                        .all_biomes()
                        .into_iter()
                        .map(|b| b.id.as_str())
                        .collect();
                    let detail = format!("available: {}", loaded_biomes.join(", "));
                    self.push_helper_line(
                        HelperLogKind::Sys,
                        format!("[?] Unknown biome '{query}' ({detail})"),
                    );
                    return;
                }
            }
        };
        self.record_biome_in_settings(now_ms);
        self.push_helper_line(HelperLogKind::Ok, format!("[OK] biome -> {chosen}"));
    }

    fn execute_helper_buddy(
        &mut self,
        arg: Option<&str>,
        is_slash: bool,
        raw_cmd: &str,
        now_ms: u64,
    ) {
        let query = arg.map(str::trim).filter(|s| !s.is_empty());
        match query {
            None => {
                self.left_rail.habitat_click_buddy();
            }
            Some("picker" | "customize" | "customizer" | "open") => {
                if !self.habitat_active() {
                    self.push_helper_line(
                        HelperLogKind::Sys,
                        "[?] Buddy Picker requires an active habitat biome (select a pixel biome with buddy.enabled = true)",
                    );
                    return;
                }
                self.open_buddy_picker(BuddyPickerTarget::Helper, BuddyPickerTab::Buddy);
                self.push_helper_line(HelperLogKind::Ok, "[OK] opened Buddy Picker");
                return;
            }
            Some(name) => {
                let norm = name.to_ascii_lowercase();
                if let Some(spec) = self.pack_store.buddies().all_entries().into_iter().find(|s| {
                    s.id == norm
                        || s.id.contains(&norm)
                        || s.title.to_ascii_lowercase().contains(&norm)
                }) {
                    self.left_rail.habitat_mut().set_helper_buddy_id(&spec.id);
                } else {
                    if !is_slash && self.can_route_to_helper_brain() {
                        self.queue_helper_agent_request(raw_cmd);
                        return;
                    }
                    let loaded: Vec<String> = self
                        .pack_store
                        .buddies()
                        .all_entries()
                        .into_iter()
                        .map(|s| s.id)
                        .collect();
                    let detail = if loaded.is_empty() {
                        "no buddy packs loaded".to_owned()
                    } else {
                        format!("loaded: {}", loaded.join(", "))
                    };
                    self.push_helper_line(
                        HelperLogKind::Sys,
                        format!("[?] Unknown buddy '{name}' ({detail})"),
                    );
                    return;
                }
            }
        }
        let active = self.left_rail.habitat().helper_buddy_id().to_owned();
        self.lock_outbox()
            .buddy_actions
            .push(BuddyShellAction::Select {
                buddy_id: active.clone(),
            });
        self.queue_mux_buddy_event(
            "mux.action",
            &format!("species:{active}"),
            None,
            None,
            now_ms,
        );
        self.push_helper_line(HelperLogKind::Ok, format!("[OK] helper buddy -> {active}"));
    }

    fn execute_helper_unknown(&mut self, cmd: &str) {
        self.push_helper_line(
            HelperLogKind::Sys,
            format!(
                "[?] Unknown command '{cmd}' — try /biome space, /biome slate-dark, /status, /tickets, /help"
            ),
        );
    }

    fn build_helper_workspace_summary(&self) -> String {
        let mode = chrome_style_as_str(self.chrome_style());
        let active_theme = self.palette_id();
        let cwd = self.active_session_cwd().display();
        let active_sid = self.left_rail.active_session_id();
        let sess_list: Vec<String> = self
            .left_rail
            .sessions()
            .iter()
            .take(16)
            .map(|s| {
                let star = if s.id == active_sid { "*" } else { "" };
                let title = self.left_rail.effective_session_title(s);
                let cwd_str = self
                    .session_ledger
                    .cwd(&s.id)
                    .map(|p| p.display().to_string())
                    .filter(|p| !p.trim().is_empty())
                    .unwrap_or_else(|| s.workspace.clone());
                let pinned_tag = if s.title_pinned { " [pinned]" } else { "" };
                format!("{}{star}={title} cwd={cwd_str}{pinned_tag}", s.id)
            })
            .collect();
        let snap = self.monitor_wire.snapshot();
        let online_daemons = snap.daemons.iter().filter(|d| d.online).count();
        let total_daemons = snap.daemons.len();
        let tickets = self.right_panel.tickets.len();
        let comp_list: Vec<String> = self
            .live_plugin_slots
            .iter()
            .take(12)
            .map(|p| {
                let st = if p.running { "running" } else { "stopped" };
                format!("{}({st})", p.service_id)
            })
            .collect();
        let tile_list: Vec<String> = self
            .custom_session_presets
            .iter()
            .take(12)
            .map(|t| {
                let icon = t.icon.as_deref().unwrap_or("terminal");
                format!("{}:{}[{icon}]", t.id, t.name)
            })
            .collect();
        let default_tile = self.effective_default_session_preset();
        let mut summary = format!(
            "mode={mode} theme={active_theme} cwd={cwd} sessions={} ({}) daemons={online_daemons}/{total_daemons} tickets={tickets} components=[{}] tiles=[{}] default_tile={default_tile}",
            self.left_rail.sessions().len(),
            sess_list.join(", "),
            comp_list.join(", "),
            tile_list.join(", ")
        );
        for pv in self.ordered_print_views(8) {
            summary.push(' ');
            summary.push_str(&pv.helper_summary());
        }
        summary
    }

    fn build_helper_buddy_workspace_context(&self) -> Value {
        let active_sid = self.left_rail.active_session_id();
        let sessions: Vec<Value> = self
            .left_rail
            .sessions()
            .iter()
            .take(16)
            .map(|s| Value::String(self.left_rail.effective_session_title(s).to_owned()))
            .collect();
        let session_details: Vec<Value> = self
            .left_rail
            .sessions()
            .iter()
            .take(16)
            .map(|s| {
                let cwd_val = self
                    .session_ledger
                    .cwd(&s.id)
                    .map(|p| p.display().to_string());
                json!({
                    "session_id": s.id,
                    "title": self.left_rail.effective_session_title(s),
                    "cwd": cwd_val,
                    "dynamic_title": s.dynamic_title.as_deref(),
                    "title_pinned": s.title_pinned,
                    "active": s.id == active_sid,
                })
            })
            .collect();
        let components: Vec<Value> = self
            .live_plugin_slots
            .iter()
            .take(24)
            .map(|p| {
                json!({
                    "service_id": p.service_id,
                    "display_name": p.display_name,
                    "running": p.running,
                })
            })
            .collect();
        let default_tile = self.effective_default_session_preset();
        let tiles: Vec<Value> = self
            .custom_session_presets
            .iter()
            .take(24)
            .map(|t| {
                json!({
                    "id": t.id,
                    "name": t.name,
                    "command": t.command,
                    "icon": t.icon,
                    "default": self.default_session_preset() == Some(t.id.as_str()),
                })
            })
            .collect();
        let mut workspace_context = json!({
            "biome": self.active_biome_id(),
            "chrome_style": chrome_style_as_str(self.chrome_style()),
            "show_habitat": self.show_habitat(),
            "active_buddy": self.left_rail.habitat().helper_buddy_id(),
            "sessions": sessions,
            "session_details": session_details,
            "components": components,
            "tiles": tiles,
            "default_tile": default_tile,
        });
        let ordered_prints = self.ordered_print_views(8);
        if let Some(primary_pv) = ordered_prints.first() {
            let prints: Vec<Value> = ordered_prints
                .iter()
                .map(|pv| pv.helper_context_json())
                .collect();
            if let Some(obj) = workspace_context.as_object_mut() {
                obj.insert("print".to_owned(), primary_pv.helper_context_json());
                obj.insert("prints".to_owned(), Value::Array(prints));
            }
        }
        workspace_context
    }

    fn queue_helper_agent_request(&mut self, prompt: &str) {
        let request_id = self.next_helper_request_id;
        self.next_helper_request_id = self.next_helper_request_id.saturating_add(1);
        if self
            .helper_lines
            .last()
            .is_some_and(|l| l.kind == HelperLogKind::Sys && l.text == HELPER_THINKING_LINE)
        {
            self.helper_lines.pop();
        }
        self.helper_thinking_request_id = Some(request_id);
        self.push_helper_line(HelperLogKind::Sys, HELPER_THINKING_LINE);
        if self.live_workspace {
            if let Some(sid) = self.buddy_ctx_agent.pty_session_id.clone() {
                let mut bytes = prompt.as_bytes().to_vec();
                bytes.push(b'\r');
                self.write_contextual_pty_or_mark_offline(&sid, &bytes);
                self.anim_dirty = true;
                return;
            }
        }
        if self.is_helper_brain_buddy_active() {
            let workspace_context = self.build_helper_buddy_workspace_context();
            self.lock_outbox()
                .buddy_actions
                .push(BuddyShellAction::Ask {
                    request_id,
                    prompt: prompt.to_owned(),
                    workspace_context,
                });
        } else {
            let req = HelperAgentRequest {
                request_id,
                prompt: prompt.to_owned(),
                cwd: self.active_session_cwd().to_path_buf(),
                workspace_summary: self.build_helper_workspace_summary(),
            };
            self.lock_outbox().helper_agent_requests.push(req);
        }
        self.anim_dirty = true;
    }

    fn resolve_biome_id(&self, raw_query: &str) -> Option<String> {
        let norm_space = raw_query.trim().to_ascii_lowercase();
        if norm_space.is_empty() {
            return None;
        }
        let norm_slug = norm_space
            .split(|c: char| c.is_ascii_whitespace() || c == '_')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        let biomes = self.pack_store.palettes().all_biomes();
        let schemes = self.pack_store.palettes().color_schemes();
        if biomes.is_empty() {
            return None;
        }
        if let Some(exact) = biomes.iter().find(|b| {
            b.id == norm_slug
                || b.short_label.eq_ignore_ascii_case(&norm_space)
                || b.label.eq_ignore_ascii_case(&norm_space)
        }) {
            return Some(exact.id.clone());
        }
        if let Some(exact_scheme) = schemes.iter().find(|s| {
            s.id.eq_ignore_ascii_case(&norm_slug)
                || s.short_label.eq_ignore_ascii_case(&norm_space)
                || s.name.eq_ignore_ascii_case(&norm_space)
        }) {
            return Some(exact_scheme.id.clone());
        }
        if let Some(legacy_scheme) = owo_packs::resolve_legacy_minimal_alias(&norm_slug) {
            return Some(legacy_scheme.to_owned());
        }
        for alias in palette_alias_candidates(&norm_slug) {
            if let Some(found) = biomes
                .iter()
                .find(|b| b.id == *alias || b.id.contains(alias))
            {
                return Some(found.id.clone());
            }
            if let Some(found_scheme) = schemes
                .iter()
                .find(|s| s.id == *alias || s.id.contains(alias))
            {
                return Some(found_scheme.id.clone());
            }
        }
        let query_words: Vec<&str> = norm_space
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .filter(|w| !w.is_empty())
            .collect();
        for candidate in std::iter::once(norm_slug.as_str()).chain(query_words.iter().copied()) {
            for alias in biome_alias_candidates(candidate) {
                if let Some(found) = biomes.iter().find(|b| {
                    b.id == *alias
                        || b.id.contains(alias)
                        || b.short_label.to_ascii_lowercase().contains(alias)
                        || b.label.to_ascii_lowercase().contains(alias)
                }) {
                    return Some(found.id.clone());
                }
            }
        }
        if let Some(found) = biomes.iter().find(|b| {
            let label_low = b.label.to_ascii_lowercase();
            let short_low = b.short_label.to_ascii_lowercase();
            b.id.contains(&norm_slug)
                || short_low.contains(&norm_space)
                || label_low.contains(&norm_space)
                || (!query_words.is_empty()
                    && query_words
                        .iter()
                        .all(|w| b.id.contains(w) || label_low.contains(w)))
        }) {
            return Some(found.id.clone());
        }
        // Fuzzy typo tolerance across all biome synonyms & loaded biome slug segments.
        for &word in &query_words {
            if let Some(target_slug) = fuzzy_biome_alias_match(word) {
                if let Some(found) = biomes
                    .iter()
                    .find(|b| b.id == target_slug || b.id.contains(target_slug))
                {
                    return Some(found.id.clone());
                }
            }
            for biome in &biomes {
                for part in biome.id.split('-') {
                    if is_fuzzy_word_match(word, part) {
                        return Some(biome.id.clone());
                    }
                }
            }
        }
        None
    }

    fn command_palette_items(&self) -> Vec<CommandPaletteItem> {
        let active_name = self
            .left_rail
            .active_session()
            .map(|s| self.left_rail.effective_session_title(s).to_owned())
            .unwrap_or_else(|| "owo-mux".to_owned());
        let active_folder = self
            .left_rail
            .active_session()
            .and_then(|s| s.folder_id().map(str::to_owned))
            .or_else(|| self.left_rail.folders().first().map(|f| f.name.clone()));
        let habitat_active = self.habitat_active();
        let theme = self.resolved_theme();

        let mut items = vec![
            CommandPaletteItem {
                id: "open_auth".into(),
                label: "Open Fleet Auth Manager (Switch / Re-Auth)".into(),
                category: "AUTH",
                shortcut: "⌘U",
                icon: PxIcon::Gear,
            },
            CommandPaletteItem {
                id: "open_settings".into(),
                label: "Open Unified OwO Settings (Searchable, ~/.owo/db/owo.db)".into(),
                category: "SETTINGS",
                shortcut: "⌘/",
                icon: PxIcon::Gear,
            },
            CommandPaletteItem {
                id: "new_folder".into(),
                label: "New Folder (Zero-Chrome Left Rail Group)".into(),
                category: "FOLDERS",
                shortcut: "⌘⇧N",
                icon: PxIcon::Folder,
            },
            CommandPaletteItem {
                id: "rename_session".into(),
                label: format!("Rename Active Session ({active_name})"),
                category: "SESSIONS",
                shortcut: "INLINE",
                icon: PxIcon::Terminal,
            },
        ];
        if let Some(folder_name) = active_folder {
            items.push(CommandPaletteItem {
                id: "rename_folder".into(),
                label: format!("Rename Active Folder ({folder_name})"),
                category: "FOLDERS",
                shortcut: "INLINE",
                icon: PxIcon::Folder,
            });
        }

        items.extend([
            CommandPaletteItem {
                id: "open_wire".into(),
                label: "Open Control Plane Wire Stream & Replay Scrubber".into(),
                category: "MONITOR",
                shortcut: "⌘M x2",
                icon: PxIcon::Hardware,
            },
            CommandPaletteItem {
                id: "new_session".into(),
                label: "New Agent Session".into(),
                category: "ACTION",
                shortcut: "⌘N",
                icon: PxIcon::Plus,
            },
            CommandPaletteItem {
                id: "open_helper".into(),
                label: "Open Master OwO Helper".into(),
                category: "HELPER",
                shortcut: "⌘K x2",
                icon: PxIcon::Helper,
            },
            CommandPaletteItem {
                id: "cycle_biome".into(),
                label: format!("Cycle Biome ({})", theme.label),
                category: "BIOME",
                shortcut: "NEXT",
                icon: PxIcon::for_biome(&self.active_biome_id),
            },
        ]);

        if habitat_active {
            items.push(CommandPaletteItem {
                id: "open_buddy_customizer".into(),
                label: "Customize Active Buddy".into(),
                category: "BUDDY",
                shortcut: "AVATAR",
                icon: PxIcon::Buddy,
            });
        }

        items.extend([
            CommandPaletteItem {
                id: "open_monitor".into(),
                label: "Open System Monitor".into(),
                category: "MONITOR",
                shortcut: "⌘M",
                icon: PxIcon::Hardware,
            },
            CommandPaletteItem {
                id: "open_session_picker".into(),
                label: "Open New OwO Session Picker".into(),
                category: "SESSIONS",
                shortcut: "⌘N x2",
                icon: PxIcon::Terminal,
            },
            CommandPaletteItem {
                id: "toggle_right_panel".into(),
                label: "Toggle Right Panel (Tickets / Speak / Files)".into(),
                category: "LAYOUT",
                shortcut: "⌘B",
                icon: PxIcon::Panel,
            },
            CommandPaletteItem {
                id: "right_tab_speak".into(),
                label: "Right Panel: OwO Speak Transcripts".into(),
                category: "SPEAK",
                shortcut: "TAB",
                icon: PxIcon::Mic,
            },
            CommandPaletteItem {
                id: "right_tab_files".into(),
                label: "Right Panel: Workspace Files".into(),
                category: "FILES",
                shortcut: "TAB",
                icon: PxIcon::Files,
            },
            CommandPaletteItem {
                id: "clear_scrollback".into(),
                label: "Clear Terminal Scrollback".into(),
                category: "TERMINAL",
                shortcut: "⌘⌥K",
                icon: PxIcon::Terminal,
            },
            CommandPaletteItem {
                id: "find_in_terminal".into(),
                label: "Find in Terminal Scrollback".into(),
                category: "TERMINAL",
                shortcut: "⌘F",
                icon: PxIcon::Terminal,
            },
            CommandPaletteItem {
                id: "screensaver_start".into(),
                label: "Start Screensaver (Keep Display Awake)".into(),
                category: "SCREENSAVER",
                shortcut: "AWAKE",
                icon: PxIcon::Gear,
            },
            CommandPaletteItem {
                id: "screensaver_stop".into(),
                label: "Stop Screensaver".into(),
                category: "SCREENSAVER",
                shortcut: "WAKE",
                icon: PxIcon::Gear,
            },
            CommandPaletteItem {
                id: "screensaver_status".into(),
                label: "Inspect Screensaver & Display Awake Status".into(),
                category: "SCREENSAVER",
                shortcut: "INFO",
                icon: PxIcon::Gear,
            },
        ]);

        items
    }

    fn filtered_command_palette_items(&self) -> Vec<CommandPaletteItem> {
        let q = self.command_palette_query.trim().to_ascii_lowercase();
        self.command_palette_items()
            .into_iter()
            .filter(|e| {
                q.is_empty()
                    || e.label.to_ascii_lowercase().contains(&q)
                    || e.category.to_ascii_lowercase().contains(&q)
                    || e.id.to_ascii_lowercase().contains(&q)
            })
            .collect()
    }

    /// Pure scene & hit-rect assembly without touching slot bridges (used for hit testing).
    fn build_hit_rects(&self, logical_width: u32, logical_height: u32) -> Vec<LayoutRect> {
        let theme = self.resolved_theme();
        let mut scratch_scene = RenderScene::new(
            logical_width,
            logical_height,
            1.0,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        let mut hit_rects = Vec::with_capacity(128);
        self.append_primary_panes(
            logical_width,
            logical_height,
            &theme,
            0,
            &mut scratch_scene,
            &mut hit_rects,
        );
        self.append_overlays_and_modals(
            logical_width,
            logical_height,
            &theme,
            0,
            &mut scratch_scene,
            &mut hit_rects,
        );
        hit_rects
    }

    fn append_primary_panes_chrome_prefix(
        &self,
        layout: &V16ShellLayout,
        theme: &ResolvedTheme,
        now_ms: u64,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        // 1. Top Bar (46px, 14px/12px outer padding)
        let [tx, ty, tw, th] = layout.top_bar;
        hit_rects.push(make_rect("top_bar", "chrome", tx, ty, tw, th));
        self.top_bar
            .append_top_bar_scene(tx, ty, tw, th, theme, scene, hit_rects);

        // 2. Left Rail (288px) via Wave 2B full V16 renderer
        let [lx, ly, lw, lh] = layout.left_rail;
        hit_rects.push(make_rect("left_rail", "chrome", lx, ly, lw, lh));
        let pad = 10.0;
        let inner_w = (lw - pad * 2.0).max(32.0);
        let keybar_h = (7.0 + (KEYBAR_ROWS as f64) * KEYCAP_HEIGHT + KEYCAP_GAP + 5.0)
            .min((lh - pad * 2.0).max(24.0));
        let keybar_y = (ly + lh - pad - keybar_h).max(ly + pad);
        hit_rects.push(make_rect(
            "keybar",
            "keybar",
            lx + pad,
            keybar_y,
            inner_w,
            keybar_h,
        ));

        let hold_delete_arg = self
            .active_hold_delete
            .as_ref()
            .map(|h| (h.session_id.as_str(), now_ms.saturating_sub(h.started_ms)));
        let display_rev = self.settings.config_rev().max(self.pack_store.pack_rev());
        let mon_snap = self.monitor_wire.snapshot();
        let term_tele = self.terminal().telemetry();
        let ram_used_gb =
            (mon_snap.ram_active_gb + mon_snap.ram_wired_gb + mon_snap.ram_cached_gb).max(0.0);
        let is_live_sampled = !self.live_workspace
            || !mon_snap.cpu_cores.is_empty()
            || mon_snap.ram_total_gb > 0.0
            || mon_snap.sys_ssd_total_gb > 0.0
            || term_tele.cpu_pct > 0
            || term_tele.ram_pct > 0
            || term_tele.ssd_pct > 0;
        let live_sessions = self
            .left_rail
            .sessions()
            .iter()
            .filter(|s| !s.is_disconnected())
            .count();
        let metrics_strip = crate::left_rail::SystemMetricsStripSnapshot {
            cpu_pct: term_tele.cpu_pct,
            cpu_p_core_pct: mon_snap.cpu_p_core_pct,
            cpu_e_core_pct: mon_snap.cpu_e_core_pct,
            ram_used_gb,
            ram_total_gb: mon_snap.ram_total_gb,
            ram_pct: term_tele.ram_pct,
            ssd_used_gb: mon_snap.sys_ssd_used_gb,
            ssd_total_gb: mon_snap.sys_ssd_total_gb,
            ssd_pct: term_tele.ssd_pct,
            live_sessions,
            ctx_pct: mon_snap.ctx_pct,
            pace_5h_pct: mon_snap.pace_5h_pct,
            scheme_label: Some(theme.label.as_str()),
            is_live_sampled,
        };
        let lr_opts = LeftRailRenderOptions::new(self.buddy_enabled)
            .with_clock(now_ms, self.reduce_motion())
            .with_pack_rev(display_rev)
            .with_cmd_held(self.left_rail.cmd_held)
            .with_modals(self.top_bar.auth_popover_open, self.settings.is_open)
            .with_overlay_flags(
                self.is_command_palette_open(),
                self.is_helper_modal_open(),
                self.is_session_picker_open(),
                self.monitor_wire.mode() == MonitorOverlay::Monitor,
                self.monitor_wire.mode() == MonitorOverlay::WireInspector,
            )
            .with_hovered_id(self.hovered_id.as_deref())
            .with_hold_delete(hold_delete_arg)
            .with_buddy_catalog(self.pack_store.buddies())
            .with_buddy_gear(self.mux_buddy_gear())
            .with_agent_registry(&self.agent_registry)
            .with_system_metrics(metrics_strip);

        self.left_rail.append_v16_left_rail_scene(
            Rect::new(lx, ly, lw, lh),
            theme,
            lr_opts,
            scene,
            hit_rects,
        );
    }

    fn append_primary_panes_chrome_suffix(
        &self,
        layout: &V16ShellLayout,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let [lx, ly, lw, lh] = layout.left_rail;
        let [cx, cy, cw, ch] = layout.terminal;

        if self.file_drag_hover {
            let pane_rect = Rect::new(cx, cy, cw, ch);
            let highlight_rect = main_frame_rect(pane_rect);
            if highlight_rect.width > 0.0 && highlight_rect.height > 0.0 {
                let acc = theme.tokens.accent;
                scene.push_quad(
                    SceneQuad::new(
                        "file_drop_highlight",
                        "decoration",
                        highlight_rect.x,
                        highlight_rect.y,
                        highlight_rect.width,
                        highlight_rect.height,
                        ColorRgba::rgba(acc.r, acc.g, acc.b, 28),
                    )
                    .with_border(acc, 2.0)
                    .with_z_layer(Z_PANEL),
                );
            }
        }

        // 4. Right Panel (316px when open)
        if let Some([rx, ry, rw, rh]) = layout.right_panel {
            self.right_panel.append_right_panel_scene_with_catalog(
                rx,
                ry,
                rw,
                rh,
                theme,
                self.pack_store.buddies(),
                scene,
                hit_rects,
            );
            self.append_contextual_terminal_overlay(
                Rect::new(rx, ry, rw, rh),
                theme,
                scene,
                hit_rects,
            );
        }

        // 5. Keyboard Panel Focus Ring (`.v16-panel-focused`, 2px accent inset outline)
        if let Some(focus) = self.focused_panel {
            let focus_rect = match focus {
                PanelFocus::LeftRail => Some(Rect::new(lx, ly, lw, lh)),
                PanelFocus::Center => Some(main_frame_rect(Rect::new(cx, cy, cw, ch))),
                PanelFocus::RightPanel => layout
                    .right_panel
                    .map(|[rx, ry, rw, rh]| Rect::new(rx, ry, rw, rh)),
            };
            if let Some(r) = focus_rect {
                append_inset_focus_ring(scene, "panel_focus_ring", r, theme.tokens.accent, Z_PANEL);
            }
        }
    }

    fn append_contextual_terminal_overlay(
        &self,
        panel_rect: Rect,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let Some(term_rect) = self.right_panel.ctx_agent_terminal_rect(panel_rect) else {
            return;
        };
        let Some(sid) = self
            .right_panel
            .ctx_agent
            .as_ref()
            .and_then(|agent| agent.pty_session_id.as_deref())
        else {
            return;
        };
        let Some(term) = self.terminal_for_session(sid) else {
            return;
        };
        term.append_terminal_scene_with_options(
            term_rect,
            theme,
            TerminalRenderOptions {
                viewport_focused: self.ctx_agent_input_active(),
                cursor_blink_visible: self.is_terminal_cursor_blink_visible(self.last_shell_now_ms),
                empty_placeholder: None,
            },
            scene,
            hit_rects,
        );
    }

    fn append_buddy_contextual_terminal_overlay(
        &self,
        logical_width: f64,
        logical_height: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let Some(sid) = self.buddy_ctx_agent.pty_session_id.as_deref() else {
            return;
        };
        let Some(term) = self.terminal_for_session(sid) else {
            return;
        };
        let viewport_w = logical_width;
        let viewport_h = logical_height;
        let is_pixel = self.chrome_style() == ChromeStyle::Pixel;
        let modal_w = (viewport_w * 0.92).clamp(240.0, 600.0).min(viewport_w);
        let hallway_h = if is_pixel { 88.0 } else { 0.0 };
        let desired_h: f64 = 38.0 + hallway_h + 44.0 + 218.0 + 62.0;
        let my = (viewport_h * 0.08).floor().clamp(12.0, 72.0);
        let modal_h = desired_h.min((viewport_h - my - 16.0).max(220.0));
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let cursor_y = my + 38.0 + hallway_h + 44.0;
        let log_h = (my + modal_h - 8.0 - cursor_y).max(40.0);
        let term_rect = Rect::new(mx + 2.0, cursor_y, modal_w - 4.0, log_h);
        hit_rects.push(make_rect(
            "helper_terminal",
            "terminal_viewport",
            term_rect.x,
            term_rect.y,
            term_rect.width,
            term_rect.height,
        ));
        term.append_terminal_scene_with_options(
            term_rect,
            theme,
            TerminalRenderOptions {
                viewport_focused: self.focused_id.as_deref() == Some("helper_terminal")
                    || self.focused_id.as_deref() == Some("helper_input"),
                cursor_blink_visible: self.is_terminal_cursor_blink_visible(self.last_shell_now_ms),
                empty_placeholder: None,
            },
            scene,
            hit_rects,
        );
    }

    #[must_use]
    fn active_center_surface(&self) -> crate::surface_registry::CenterSurface<'_> {
        match self.left_rail.active_session() {
            Some(active) => self
                .surfaces
                .center_surface_for_session(&active.id, &active.kind),
            None => crate::surface_registry::CenterSurface::Terminal,
        }
    }

    fn append_primary_panes(
        &self,
        logical_width: u32,
        logical_height: u32,
        theme: &ResolvedTheme,
        now_ms: u64,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let layout = compute_v16_layout(logical_width, logical_height, self.right_panel.is_open);
        self.append_primary_panes_chrome_prefix(&layout, theme, now_ms, scene, hit_rects);

        // 3. Center flush Terminal + 8px gap + flush 6-gauge #v16Telemetry Strip
        let [cx, cy, cw, ch] = layout.terminal;
        let center = self.active_center_surface();
        if !matches!(center, crate::surface_registry::CenterSurface::Terminal) {
            self.surfaces.render_center(
                &center,
                Rect::new(cx, cy, cw, ch),
                theme,
                scene,
                hit_rects,
            );
        } else {
            let cursor_blink_visible = self.is_terminal_cursor_blink_visible(now_ms);
            let empty_placeholder = self.empty_terminal_placeholder();
            self.terminal().append_terminal_scene_with_options(
                Rect::new(cx, cy, cw, ch),
                theme,
                TerminalRenderOptions {
                    viewport_focused: self.terminal_viewport_focused(),
                    cursor_blink_visible,
                    empty_placeholder: empty_placeholder.as_deref(),
                },
                scene,
                hit_rects,
            );
        }

        self.append_primary_panes_chrome_suffix(&layout, theme, scene, hit_rects);
    }

    fn append_primary_panes_cached(
        &mut self,
        logical_width: u32,
        logical_height: u32,
        theme: &ResolvedTheme,
        now_ms: u64,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let layout = compute_v16_layout(logical_width, logical_height, self.right_panel.is_open);
        self.append_primary_panes_chrome_prefix(&layout, theme, now_ms, scene, hit_rects);

        // 3. Center flush Terminal using take_damage() + CachedRowDrawList (#463)
        let [cx, cy, cw, ch] = layout.terminal;
        let center = self.active_center_surface();
        if !matches!(center, crate::surface_registry::CenterSurface::Terminal) {
            self.surfaces.render_center(
                &center,
                Rect::new(cx, cy, cw, ch),
                theme,
                scene,
                hit_rects,
            );
        } else {
            let viewport_focused = self.terminal_viewport_focused();
            let cursor_blink_visible = self.is_terminal_cursor_blink_visible(now_ms);
            let empty_placeholder = self.empty_terminal_placeholder();
            self.terminal_mut()
                .append_terminal_scene_with_options_cached(
                    Rect::new(cx, cy, cw, ch),
                    theme,
                    TerminalRenderOptions {
                        viewport_focused,
                        cursor_blink_visible,
                        empty_placeholder: empty_placeholder.as_deref(),
                    },
                    scene,
                    hit_rects,
                );
        }

        self.append_primary_panes_chrome_suffix(&layout, theme, scene, hit_rects);
    }

    fn append_overlays_and_modals(
        &self,
        logical_width: u32,
        logical_height: u32,
        theme: &ResolvedTheme,
        now_ms: u64,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let w = f64::from(logical_width);
        let h = f64::from(logical_height);
        let layout = compute_v16_layout(logical_width, logical_height, self.right_panel.is_open);
        let [tx, ty, tw, th] = layout.top_bar;
        let pop_y = ty + th;
        let pop_h = (h - pop_y).max(1.0);

        // Top Bar Popovers (Auth Cmd+U / Biome & Palette Picker)
        self.top_bar
            .append_popover_scene(tx, pop_y, tw, pop_h, theme, scene, hit_rects);

        // Left Rail Right-Click Context Menu (`Z_POPOVER`)
        if let Some(menu) = self.left_rail_context_menu() {
            self.append_left_rail_context_menu(w, h, theme, menu, scene, hit_rects);
        }

        // Multi-Session Broadcast Input Overlay (`Z_POPOVER`)
        if self.left_rail.is_multi_select_active() {
            self.append_broadcast_overlay(layout.terminal, theme, scene, hit_rects);
        }

        let any_modal_open = matches!(
            self.active_overlay,
            ActiveOverlay::CommandPalette
                | ActiveOverlay::HelperModal
                | ActiveOverlay::SessionPicker
                | ActiveOverlay::BuddyPicker(_)
        ) || self.right_panel.open_ticket_idx.is_some()
            || self.monitor_wire.mode() != MonitorOverlay::Closed
            || self.settings.is_open;
        if !any_modal_open
            && self.left_rail_context_menu().is_none()
            && self.left_rail.dragged_session_id().is_none()
        {
            self.append_session_telemetry_tooltip(w, h, theme, scene, hit_rects);
        }
        if any_modal_open {
            // Scrim hit target absorbs and dismisses clicks outside open centered modals.
            hit_rects.push(make_rect("modal_scrim", "modal_scrim", 0.0, 0.0, w, h));
        }

        // 1. Overgrown Command Palette (Cmd+K, 17-modal-command-palette.png)
        if self.is_command_palette_open() {
            self.append_command_palette_modal(w, h, theme, now_ms, scene, hit_rects);
        }

        // 2. Overgrown Master OwO Helper Hallway (Cmd+K x2, 18-modal-helper-hallway.png)
        if self.is_helper_modal_open() {
            self.append_helper_modal(w, h, theme, now_ms, scene, hit_rects);
            self.append_buddy_contextual_terminal_overlay(w, h, theme, scene, hit_rects);
        }

        // 3. Overgrown New OwO Session Picker (Cmd+N x2 / Cmd+P, 19-modal-session-picker.png core v2)
        if self.is_session_picker_open() {
            self.append_session_picker_modal(w, h, theme, now_ms, scene, hit_rects);
        }

        // 4. Overgrown 456px Buddy Customizer (23/23b/23c-modal-buddy-*.png, active habitat only)
        if self.buddy_picker_open() && theme.show_habitat && self.buddy_enabled {
            self.append_buddy_customizer_modal(w, h, theme, now_ms, scene, hit_rects);
        }

        // 5. Overgrown Ticket Detail Modal (24-modal-ticket-detail.png)
        self.right_panel
            .append_ticket_detail_modal(w, h, theme, scene, hit_rects);

        // 6. Centered 680px System Monitor (Cmd+M) / Wire Inspector (Cmd+M x2)
        self.monitor_wire
            .append_modal_scene(w, h, theme, scene, hit_rects);

        // 7. Centered 780px Unified OwO Settings (Cmd+/)
        self.settings
            .append_settings_modal_scene(w, h, theme, scene, hit_rects);

        // 8. Pointer-following 68x68 Session Drag Ghost (`Z_MODAL + 2`, non-hit-blocking)
        if let (Some(drag_sid), Some((cx, cy))) =
            (self.left_rail.dragged_session_id(), self.drag_cursor)
        {
            self.append_session_drag_ghost(drag_sid, (cx, cy), (w, h), theme, now_ms, scene);
        }
    }

    fn append_session_telemetry_tooltip(
        &self,
        vw: f64,
        vh: f64,
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &[LayoutRect],
    ) {
        let Some(hovered) = self.hovered_id.as_deref() else {
            return;
        };
        let Some(sid) = hovered
            .strip_prefix("session_tile_")
            .or_else(|| hovered.strip_prefix("session_avatar_"))
        else {
            return;
        };
        let Some(sess) = self.left_rail.sessions().iter().find(|s| s.id == sid) else {
            return;
        };
        let lines = format_session_telemetry_tooltip_lines(
            sess,
            self.session_ledger.explicit_telemetry(sid),
            self.session_ledger.vt_telemetry(sid),
        );
        if lines.is_empty() {
            return;
        }
        let Some(tile) = hit_rects
            .iter()
            .rev()
            .find(|r| r.id.strip_prefix("session_tile_") == Some(sid))
        else {
            return;
        };
        let max_chars = lines.iter().map(|l| l.chars().count()).max().unwrap_or(16);
        let tip_w = ((max_chars as f64) * 6.0 + 18.0).clamp(160.0, 340.0);
        let tip_h = 12.0 + (lines.len() as f64) * 15.0;
        let tip_x = (tile.x + tile.width + 8.0).min((vw - tip_w - 8.0).max(8.0));
        let tip_y = tile.y.clamp(8.0, (vh - tip_h - 8.0).max(8.0));
        let t = &theme.tokens;
        scene.push_quad(
            SceneQuad::new(
                "session_telemetry_tooltip",
                "decoration",
                tip_x,
                tip_y,
                tip_w,
                tip_h,
                t.panel,
            )
            .with_border(t.border_hi, 1.0)
            .with_z_layer(Z_POPOVER),
        );
        for (i, line) in lines.into_iter().enumerate() {
            scene.push_text(SceneText {
                id: format!("session_tooltip_line_{i}"),
                x: tip_x + 9.0,
                y: tip_y + 6.0 + (i as f64) * 15.0,
                width: (tip_w - 18.0).max(24.0),
                height: 14.0,
                text: line,
                font_size: if i == 0 { 9.5 } else { 8.5 },
                bold: i == 0,
                color: if i == 0 { t.text } else { t.muted },
                align: TextAlign::Left,
                z_layer: Z_POPOVER,
            });
        }
    }

    fn append_session_drag_ghost(
        &self,
        drag_sid: &str,
        cursor: (f64, f64),
        viewport: (f64, f64),
        theme: &ResolvedTheme,
        now_ms: u64,
        scene: &mut RenderScene,
    ) {
        const GHOST_SIZE: f64 = 68.0;
        let (cx, cy) = cursor;
        let (vw, vh) = viewport;
        if !cx.is_finite() || !cy.is_finite() || !vw.is_finite() || !vh.is_finite() {
            return;
        }
        let gx = (cx - GHOST_SIZE * 0.5).clamp(0.0, (vw - GHOST_SIZE).max(0.0));
        let gy = (cy - GHOST_SIZE * 0.5).clamp(0.0, (vh - GHOST_SIZE).max(0.0));
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let z = Z_MODAL + 2;
        let drop_cyan = ColorRgba::rgb(0x38, 0xbd, 0xf8);

        scene.push_quad(
            SceneQuad::new(
                "session_drag_ghost",
                "drag_ghost",
                gx,
                gy,
                GHOST_SIZE,
                GHOST_SIZE,
                ColorRgba::rgba(t.panel_2.r, t.panel_2.g, t.panel_2.b, 232),
            )
            .with_border(drop_cyan, 2.0)
            .with_radius(if is_pixel { 0.0 } else { 6.0 })
            .with_shadow(0.0, 4.0, 96)
            .with_z_layer(z),
        );

        let Some(sess) = self.left_rail.sessions().iter().find(|s| s.id == drag_sid) else {
            return;
        };
        if is_pixel {
            let (pose, badge) = sess.buddy_pose_and_badge();
            let frame_idx = pose.col_index(now_ms, self.reduce_motion());
            let style = BuddyStyle {
                flip_x: false,
                hat: sess.hat,
                accessory: sess.accessory,
                badge,
                biome_id: &theme.palette_id,
                z_layer: z,
            };
            self.pack_store.buddies().push_buddy_composite(
                scene,
                "session_drag_ghost_buddy",
                &sess.buddy_id,
                (pose, frame_idx),
                Rect::new(gx + 14.0, gy + 5.0, 40.0, 40.0),
                style,
            );
        } else {
            scene.push_quad(
                SceneQuad::new(
                    "session_drag_ghost_mono_bg",
                    "decoration",
                    gx + 16.0,
                    gy + 9.0,
                    36.0,
                    34.0,
                    t.panel,
                )
                .with_border(t.border, 1.0)
                .with_radius(4.0)
                .with_z_layer(z),
            );
            scene.push_text(SceneText {
                id: "session_drag_ghost_mono".into(),
                x: gx + 16.0,
                y: gy + 18.0,
                width: 36.0,
                height: 16.0,
                text: sess.monogram_with_registry(&self.agent_registry),
                font_size: 11.0,
                bold: true,
                color: t.accent,
                align: TextAlign::Center,
                z_layer: z,
            });
        }
        let label: String = self
            .left_rail
            .effective_session_title(sess)
            .chars()
            .take(10)
            .collect();
        scene.push_text(SceneText {
            id: "session_drag_ghost_label".into(),
            x: gx + 4.0,
            y: gy + 49.0,
            width: GHOST_SIZE - 8.0,
            height: 14.0,
            text: label,
            font_size: 9.0,
            bold: true,
            color: t.text,
            align: TextAlign::Center,
            z_layer: z,
        });
    }

    fn resolve_left_rail_context_target(
        &self,
        hit_id: Option<&str>,
    ) -> Option<LeftRailContextTarget> {
        let tid = hit_id?;
        if let Some(sid) = tid
            .strip_prefix("session_tile_")
            .or_else(|| tid.strip_prefix("session_avatar_"))
            .or_else(|| tid.strip_prefix("session_close_"))
            .or_else(|| tid.strip_prefix("session_reconnect_"))
        {
            if self.left_rail.sessions().iter().any(|s| s.id == sid) {
                return Some(LeftRailContextTarget::Session(sid.to_owned()));
            }
        }
        if let Some(folder) = tid
            .strip_prefix("folder_hdr_")
            .or_else(|| tid.strip_prefix("folder_delete_"))
            .or_else(|| tid.strip_prefix("folder_empty_"))
        {
            if let Some(found) = self
                .left_rail
                .folders()
                .iter()
                .find(|f| f.id == folder || f.name == folder)
            {
                return Some(LeftRailContextTarget::Folder(found.id.clone()));
            }
        }
        if tid == "left_rail" {
            return Some(LeftRailContextTarget::EmptyRail);
        }
        None
    }

    fn left_rail_context_menu_items(&self, menu: &LeftRailContextMenu) -> Vec<ContextMenuItem> {
        let mut items = Vec::new();
        match &menu.target {
            LeftRailContextTarget::Session(sid) => {
                let Some(sess) = self.left_rail.sessions().iter().find(|s| s.id == *sid) else {
                    return items;
                };
                let current_folder = sess.folder.as_str();
                items.push(ContextMenuItem {
                    id: "ctx_menu_rename_session".into(),
                    label: "Rename Session".into(),
                    danger: false,
                    separator_before: false,
                    action: ContextMenuAction::RenameSession(sid.clone()),
                });
                if self.habitat_active() {
                    items.push(ContextMenuItem {
                        id: "ctx_menu_customize_buddy".into(),
                        label: "Customize Buddy".into(),
                        danger: false,
                        separator_before: false,
                        action: ContextMenuAction::CustomizeBuddy(sid.clone()),
                    });
                }
                let mut added_move_group = false;
                for folder in self.left_rail.folders() {
                    if folder.id != current_folder {
                        items.push(ContextMenuItem {
                            id: format!("ctx_menu_move_{}", folder.id),
                            label: format!("Move to {}", folder.name),
                            danger: false,
                            separator_before: !added_move_group,
                            action: ContextMenuAction::MoveSessionToFolder {
                                session_id: sid.clone(),
                                folder: folder.id.clone(),
                            },
                        });
                        added_move_group = true;
                    }
                }
                if self.left_rail.optional_folders() && !current_folder.is_empty() {
                    items.push(ContextMenuItem {
                        id: "ctx_menu_ungroup_session".into(),
                        label: "Ungroup Session".into(),
                        danger: false,
                        separator_before: !added_move_group,
                        action: ContextMenuAction::UngroupSession(sid.clone()),
                    });
                    added_move_group = true;
                }
                items.push(ContextMenuItem {
                    id: "ctx_menu_new_folder".into(),
                    label: "New Folder".into(),
                    danger: false,
                    separator_before: !added_move_group,
                    action: ContextMenuAction::NewFolder,
                });
                if self.can_close_session(sid) {
                    items.push(ContextMenuItem {
                        id: "ctx_menu_close_session".into(),
                        label: "Close Session".into(),
                        danger: true,
                        separator_before: true,
                        action: ContextMenuAction::CloseSession(sid.clone()),
                    });
                }
            }
            LeftRailContextTarget::Folder(folder_key) => {
                let Some(folder) = self
                    .left_rail
                    .folders()
                    .iter()
                    .find(|f| f.id == *folder_key || f.name == *folder_key)
                else {
                    return items;
                };
                let folder_id = folder.id.clone();
                items.push(ContextMenuItem {
                    id: "ctx_menu_folder_new_session".into(),
                    label: "New Session Here".into(),
                    danger: false,
                    separator_before: false,
                    action: ContextMenuAction::NewSessionInFolder(folder_id.clone()),
                });
                items.push(ContextMenuItem {
                    id: "ctx_menu_folder_toggle_collapse".into(),
                    label: if folder.collapsed {
                        "Expand Folder".into()
                    } else {
                        "Collapse Folder".into()
                    },
                    danger: false,
                    separator_before: false,
                    action: ContextMenuAction::ToggleFolderCollapsed(folder_id.clone()),
                });
                items.push(ContextMenuItem {
                    id: "ctx_menu_folder_rename".into(),
                    label: "Rename Folder".into(),
                    danger: false,
                    separator_before: false,
                    action: ContextMenuAction::RenameFolder(folder_id.clone()),
                });
                items.push(ContextMenuItem {
                    id: "ctx_menu_new_folder".into(),
                    label: "New Folder".into(),
                    danger: false,
                    separator_before: true,
                    action: ContextMenuAction::NewFolder,
                });
                items.push(ContextMenuItem {
                    id: "ctx_menu_folder_delete".into(),
                    label: "Delete Folder".into(),
                    danger: true,
                    separator_before: true,
                    action: ContextMenuAction::DeleteFolder(folder_id),
                });
            }
            LeftRailContextTarget::EmptyRail => {
                items.push(ContextMenuItem {
                    id: "ctx_menu_new_agent".into(),
                    label: "New Agent".into(),
                    danger: false,
                    separator_before: false,
                    action: ContextMenuAction::NewAgent,
                });
                items.push(ContextMenuItem {
                    id: "ctx_menu_new_folder".into(),
                    label: "New Folder".into(),
                    danger: false,
                    separator_before: false,
                    action: ContextMenuAction::NewFolder,
                });
                if self.live_workspace {
                    let mut sep_emitted = false;
                    for preset in &self.custom_session_presets {
                        items.push(ContextMenuItem {
                            id: format!("ctx_menu_studio_custom-{}", preset.id),
                            label: preset.name.clone(),
                            danger: false,
                            separator_before: !sep_emitted,
                            action: ContextMenuAction::OpenStudio(format!("custom-{}", preset.id)),
                        });
                        sep_emitted = true;
                    }
                    for agent in self.custom_picker_agents() {
                        items.push(ContextMenuItem {
                            id: format!("ctx_menu_studio_agent-{}", agent.id),
                            label: agent.effective_short_label().to_owned(),
                            danger: false,
                            separator_before: !sep_emitted,
                            action: ContextMenuAction::OpenStudio(format!("agent-{}", agent.id)),
                        });
                        sep_emitted = true;
                    }
                } else {
                    for (idx, tpl) in CORE_V2_SESSIONS.iter().enumerate() {
                        items.push(ContextMenuItem {
                            id: format!("ctx_menu_studio_{}", tpl.id),
                            label: tpl.name.to_owned(),
                            danger: false,
                            separator_before: idx == 0,
                            action: ContextMenuAction::OpenStudio(tpl.id.to_owned()),
                        });
                    }
                }
            }
        }
        items
    }

    fn execute_left_rail_context_action(
        &mut self,
        action: ContextMenuAction,
        now_ms: u64,
    ) -> String {
        match action {
            ContextMenuAction::RenameSession(sid) => {
                let _ = self.left_rail.start_rename_session(&sid);
                format!("ctx_menu:rename_session:{sid}")
            }
            ContextMenuAction::CustomizeBuddy(sid) => {
                if self.habitat_active() {
                    self.open_buddy_picker(
                        BuddyPickerTarget::Session(sid.clone()),
                        BuddyPickerTab::Buddy,
                    );
                }
                format!("ctx_menu:customize_buddy:{sid}")
            }
            ContextMenuAction::MoveSessionToFolder { session_id, folder } => {
                if self.left_rail.move_session_to_folder(&session_id, &folder) {
                    let target_fid = self
                        .left_rail
                        .sessions()
                        .iter()
                        .find(|s| s.id == session_id)
                        .and_then(|s| s.folder_id().map(ToOwned::to_owned));
                    self.lock_outbox()
                        .pty_actions
                        .push(PtyShellAction::MoveSession {
                            session_id: session_id.clone(),
                            folder_id: target_fid,
                        });
                    self.enqueue_dissolved_folder_deletes();
                }
                format!("ctx_menu:move_session:{session_id}->{folder}")
            }
            ContextMenuAction::UngroupSession(sid) => {
                let ungrouped_count = self
                    .left_rail
                    .sessions()
                    .iter()
                    .filter(|s| s.folder_id().is_none())
                    .count();
                if self.left_rail.ungroup_session(&sid, ungrouped_count) {
                    self.lock_outbox()
                        .pty_actions
                        .push(PtyShellAction::MoveSession {
                            session_id: sid.clone(),
                            folder_id: None,
                        });
                    self.enqueue_dissolved_folder_deletes();
                }
                format!("ctx_menu:ungroup_session:{sid}")
            }
            ContextMenuAction::CloseSession(sid) => {
                let _ = self.delete_session_and_sync(&sid);
                format!("ctx_menu:close_session:{sid}")
            }
            ContextMenuAction::NewSessionInFolder(folder) => {
                let id = self.spawn_quick_session_in_folder(Some(&folder), now_ms);
                format!("ctx_menu:folder_new_session:{folder}->{id}")
            }
            ContextMenuAction::ToggleFolderCollapsed(folder) => {
                let _ = self.left_rail.toggle_folder_collapsed(&folder);
                format!("ctx_menu:folder_toggle:{folder}")
            }
            ContextMenuAction::RenameFolder(folder) => {
                let _ = self.left_rail.start_rename_folder(&folder);
                format!("ctx_menu:folder_rename:{folder}")
            }
            ContextMenuAction::DeleteFolder(folder) => {
                if let Some(outcome) = self.left_rail.delete_folder_safe(&folder) {
                    self.lock_outbox()
                        .pty_actions
                        .push(PtyShellAction::DeleteFolder {
                            folder_id: outcome.deleted_folder_id.clone(),
                        });
                    if !self.live_workspace {
                        self.monitor_wire.record_wire_frame(
                            now_ms,
                            "owo-mux",
                            "owod",
                            "service.call",
                            44,
                            88,
                            json!({
                                "service_id": "ptyd",
                                "action": "folder_delete",
                                "folder": outcome.deleted_folder,
                                "delete_mode": "safe_ungroup",
                                "moved_to": outcome.fallback_folder,
                                "moved_count": outcome.moved_session_ids.len(),
                            }),
                        );
                    }
                }
                format!("ctx_menu:folder_delete:{folder}")
            }
            ContextMenuAction::NewAgent => {
                let id = self.spawn_quick_session(now_ms);
                format!("ctx_menu:new_agent:{id}")
            }
            ContextMenuAction::NewFolder => {
                let folder_id = self.left_rail.create_folder(None);
                self.enqueue_created_folder(&folder_id);
                format!("ctx_menu:new_folder:{folder_id}")
            }
            ContextMenuAction::OpenStudio(tpl_id) => self.open_core_v2_session(&tpl_id, now_ms),
        }
    }

    fn append_left_rail_context_menu(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        menu: &LeftRailContextMenu,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let items = self.left_rail_context_menu_items(menu);
        if items.is_empty() {
            return;
        }
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let pad = 6.0;
        let row_h = 26.0;
        let sep_h = 7.0;
        let sep_count = items.iter().filter(|item| item.separator_before).count();
        let raw_h = pad * 2.0 + (items.len() as f64) * row_h + (sep_count as f64) * sep_h;
        let menu_w = 196.0_f64.min((viewport_w - 16.0).max(120.0));
        let menu_h = raw_h.min((viewport_h - 16.0).max(40.0));
        let edge = 8.0;
        let max_x = (viewport_w - menu_w - edge).max(edge);
        let max_y = (viewport_h - menu_h - edge).max(edge);
        let mx = menu.anchor_x.clamp(edge, max_x).floor();
        let my = menu.anchor_y.clamp(edge, max_y).floor();
        let card_rect = Rect::new(mx, my, menu_w, menu_h);

        let mut frame = SceneQuad::v16_frame_for_biome(
            "left_rail_context_menu",
            card_rect,
            t.panel,
            t.border_hi,
            &theme.palette_id,
            is_pixel,
        )
        .with_z_layer(Z_POPOVER);
        frame.kind = "popover".to_owned();
        let frame = if is_pixel {
            frame.with_shadow(6.0, 6.0, 184)
        } else {
            frame
                .with_border(t.border_hi, 2.0)
                .with_soft_shadow(24.0, ColorRgba::rgba(0, 0, 0, 92))
                .with_shadow(0.0, 4.0, 72)
        };
        hit_rects.push(frame.to_layout_rect());
        scene.push_quad(frame);

        let inner_w = (menu_w - pad * 2.0).max(20.0);
        let mut cursor_y = my + pad;
        for (idx, item) in items.iter().enumerate() {
            if item.separator_before {
                if cursor_y + sep_h + row_h > my + menu_h - pad + 1.0 {
                    break;
                }
                scene.push_quad(
                    SceneQuad::new(
                        format!("ctx_menu_sep_{idx}"),
                        "decoration",
                        mx + pad,
                        cursor_y + 3.0,
                        inner_w,
                        1.0,
                        t.border,
                    )
                    .with_z_layer(Z_POPOVER),
                );
                cursor_y += sep_h;
            }
            if cursor_y + row_h > my + menu_h - pad + 1.0 {
                break;
            }
            let hovered = self.hovered_id.as_deref() == Some(item.id.as_str());
            let row_bg = if hovered {
                if item.danger {
                    ColorRgba::rgba(248, 113, 113, 36)
                } else {
                    t.panel_2
                }
            } else {
                t.panel
            };
            let mut row_quad = SceneQuad::new(
                &item.id,
                "popover_item",
                mx + pad,
                cursor_y,
                inner_w,
                row_h,
                row_bg,
            )
            .with_z_layer(Z_POPOVER);
            if hovered {
                row_quad = row_quad.with_border(if item.danger { t.err } else { t.accent }, 1.0);
            }
            hit_rects.push(row_quad.to_layout_rect());
            scene.push_quad(row_quad);

            let text_color = if item.danger {
                t.err
            } else if hovered {
                t.accent
            } else {
                t.text
            };
            scene.push_text(SceneText {
                id: format!("{}_label", item.id),
                x: mx + pad + 8.0,
                y: cursor_y + 5.0,
                width: (inner_w - 16.0).max(12.0),
                height: 16.0,
                text: truncate_ellipsis(&item.label, 24),
                font_size: 11.0,
                bold: hovered,
                color: text_color,
                align: TextAlign::Left,
                z_layer: Z_POPOVER,
            });
            cursor_y += row_h;
        }
    }

    fn append_command_palette_modal(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        now_ms: u64,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let items = self.filtered_command_palette_items();
        let row_h = 34.0;
        let row_gap = 4.0;
        let max_visible_rows = 8usize;
        let visible_rows = items.len().clamp(1, max_visible_rows);
        let list_h = if items.is_empty() {
            52.0
        } else {
            ((visible_rows as f64) * (row_h + row_gap) + 8.0).min(316.0)
        };
        let hdr_h = 38.0;
        let search_h = 38.0;
        let footer_h = 28.0;
        let desired_h = hdr_h + search_h + list_h + footer_h + 4.0;

        let modal_w = (viewport_w * 0.92).clamp(220.0, 560.0).min(viewport_w);
        let my = (viewport_h * 0.08).floor().clamp(12.0, 72.0);
        let modal_h = desired_h.min((viewport_h - my - 16.0).max(160.0));
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let modal_rect = Rect::new(mx, my, modal_w, modal_h);

        scene.push_quad(
            SceneQuad::new(
                "cmd_palette_scrim",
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
        let mut modal = SceneQuad::v16_modal_frame(
            "command_palette",
            modal_rect,
            t.panel,
            modal_border,
            &theme.palette_id,
            is_pixel,
        );
        modal.kind = "overlay".to_owned();
        hit_rects.push(modal.to_layout_rect());
        scene.push_quad(modal);

        // Header: PxIcon::Cmd + "COMMAND PALETTE" + 26x26 PxIcon::Close
        scene.push_quad(
            SceneQuad::new(
                "cmd_palette_hdr",
                "decoration",
                mx + 2.0,
                my + 2.0,
                modal_w - 4.0,
                hdr_h,
                t.panel_2,
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "cmd_palette_hdr_rule",
                "decoration",
                mx + 2.0,
                my + hdr_h + 1.0,
                modal_w - 4.0,
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "cmd_palette_hdr_icon",
            PxIcon::Cmd,
            Rect::new(mx + 14.0, my + 15.0, 12.0, 12.0),
            Some(t.accent),
            Z_MODAL,
        );
        scene.push_text(SceneText {
            id: "cmd_palette_title".into(),
            x: mx + 33.0,
            y: my + 11.0,
            width: (modal_w - 78.0).max(40.0),
            height: 20.0,
            text: "COMMAND PALETTE".into(),
            font_size: 11.0,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        let close_x = mx + modal_w - 36.0;
        let close_y = my + 8.0;
        let close_hovered = self.hovered_id.as_deref() == Some("cmd_palette_close");
        let close = SceneQuad::new(
            "cmd_palette_close",
            "modal_close",
            close_x,
            close_y,
            26.0,
            26.0,
            pill_bg(theme),
        )
        .with_border(if close_hovered { t.accent } else { t.border }, 2.0)
        .with_z_layer(Z_MODAL);
        hit_rects.push(close.to_layout_rect());
        scene.push_quad(close);
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "cmd_palette_close_icon",
            PxIcon::Close,
            Rect::new(close_x + 8.0, close_y + 8.0, 10.0, 10.0),
            Some(if close_hovered { t.accent } else { t.muted }),
            Z_MODAL,
        );

        // Full-bleed search bar with PxIcon::Search
        let search_y = my + hdr_h + 3.0;
        let search_quad = SceneQuad::new(
            "cmd_palette_search",
            "input",
            mx + 2.0,
            search_y,
            modal_w - 4.0,
            search_h,
            t.term_bg,
        )
        .with_z_layer(Z_MODAL);
        hit_rects.push(search_quad.to_layout_rect());
        scene.push_quad(search_quad);
        scene.push_quad(
            SceneQuad::new(
                "cmd_palette_search_rule",
                "decoration",
                mx + 2.0,
                search_y + search_h - 2.0,
                modal_w - 4.0,
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "cmd_palette_search_icon",
            PxIcon::Search,
            Rect::new(mx + 14.0, search_y + 12.0, 13.0, 13.0),
            Some(t.muted),
            Z_MODAL,
        );
        let query_w = (modal_w - 50.0).max(40.0);
        let query_max_cols = ((query_w / (12.0 * 0.62)).floor() as usize).max(1);
        let query_txt = if self.command_palette_query.is_empty() {
            "Jump to session, settings, wire, biome, identity, tickets...".to_owned()
        } else {
            tail_fit_single_line(&self.command_palette_query, query_max_cols)
        };
        scene.push_text(SceneText {
            id: "cmd_palette_query".into(),
            x: mx + 35.0,
            y: search_y + 9.0,
            width: query_w,
            height: 20.0,
            text: query_txt,
            font_size: 12.0,
            bold: false,
            color: if self.command_palette_query.is_empty() {
                t.muted
            } else {
                t.text
            },
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        // Filtered rows
        let list_top = search_y + search_h + 6.0;
        let footer_y = my + modal_h - footer_h - 2.0;
        let list_bottom = (footer_y - 4.0).max(list_top);

        if items.is_empty() {
            scene.push_text(SceneText {
                id: "cmd_palette_empty".into(),
                x: mx + 14.0,
                y: list_top + 14.0,
                width: modal_w - 28.0,
                height: 18.0,
                text: format!(
                    "No matching commands for \"{}\"",
                    self.command_palette_query.trim()
                ),
                font_size: 11.0,
                bold: false,
                color: t.muted,
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
        } else {
            let selected = self
                .command_palette_selected_idx
                .min(items.len().saturating_sub(1));
            let scroll = self
                .command_palette_scroll
                .min(items.len().saturating_sub(1));
            let mut row_y = list_top;
            for (rel_idx, item) in items.iter().enumerate().skip(scroll) {
                if row_y + row_h > list_bottom {
                    break;
                }
                let is_active = rel_idx == selected;
                let row_id = format!("cmd_palette_item_{}", item.id);
                let row_x = mx + 8.0;
                let row_w = (modal_w - 16.0).max(60.0);
                let row_bg = if is_active {
                    t.panel_2
                } else {
                    ColorRgba::rgba(0, 0, 0, 66)
                };
                let mut row_quad =
                    SceneQuad::new(&row_id, "modal_item", row_x, row_y, row_w, row_h, row_bg)
                        .with_z_layer(Z_MODAL);
                if is_active {
                    row_quad = row_quad.with_border(t.accent, 2.0);
                }
                hit_rects.push(row_quad.to_layout_rect());
                scene.push_quad(row_quad);

                if is_active {
                    scene.push_quad(
                        SceneQuad::new(
                            format!("{row_id}_stripe"),
                            "decoration",
                            row_x + 2.0,
                            row_y + 2.0,
                            3.0,
                            row_h - 4.0,
                            t.accent,
                        )
                        .with_z_layer(Z_MODAL),
                    );
                }

                push_px_icon_themed(
                    scene,
                    theme.chrome_style,
                    &format!("{row_id}_icon"),
                    item.icon,
                    Rect::new(row_x + 11.0, row_y + 10.0, 14.0, 14.0),
                    Some(if is_active { t.accent } else { t.text }),
                    Z_MODAL,
                );

                let hint_w = ((item.shortcut.len() as f64) * 6.5 + 10.0).clamp(36.0, 68.0);
                let cat_w = ((item.category.len() as f64) * 5.8 + 12.0).clamp(40.0, 76.0);
                let max_lbl_w = (row_w - 34.0 - cat_w - hint_w - 30.0).max(40.0);
                let max_chars = ((max_lbl_w / 7.3).floor() as usize).max(8);
                let display_lbl = truncate_ellipsis(&item.label, max_chars);
                let lbl_est_w = ((display_lbl.chars().count() as f64) * 7.3).min(max_lbl_w);

                scene.push_text(SceneText {
                    id: format!("{row_id}_lbl"),
                    x: row_x + 32.0,
                    y: row_y + 8.0,
                    width: max_lbl_w,
                    height: 18.0,
                    text: display_lbl,
                    font_size: 11.5,
                    bold: true,
                    color: t.text,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });

                let badge_x =
                    (row_x + 32.0 + lbl_est_w + 10.0).min(row_x + row_w - hint_w - cat_w - 14.0);
                scene.push_quad(
                    SceneQuad::new(
                        format!("{row_id}_cat_box"),
                        "decoration",
                        badge_x,
                        row_y + 9.0,
                        cat_w,
                        16.0,
                        ColorRgba::rgba(0, 0, 0, 90),
                    )
                    .with_border(t.border, 1.0)
                    .with_z_layer(Z_MODAL),
                );
                scene.push_text(SceneText {
                    id: format!("{row_id}_cat"),
                    x: badge_x,
                    y: row_y + 10.0,
                    width: cat_w,
                    height: 14.0,
                    text: item.category.to_owned(),
                    font_size: 8.5,
                    bold: true,
                    color: t.muted,
                    align: TextAlign::Center,
                    z_layer: Z_MODAL,
                });

                scene.push_text(SceneText {
                    id: format!("{row_id}_key"),
                    x: row_x + row_w - hint_w - 10.0,
                    y: row_y + 9.0,
                    width: hint_w,
                    height: 16.0,
                    text: item.shortcut.to_owned(),
                    font_size: 9.5,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Right,
                    z_layer: Z_MODAL,
                });

                row_y += row_h + row_gap;
            }
        }

        // Footer bar: ↑↓ navigate | ↵ execute | ESC close
        scene.push_quad(
            SceneQuad::new(
                "cmd_palette_ftr",
                "decoration",
                mx + 2.0,
                footer_y,
                modal_w - 4.0,
                footer_h,
                t.panel_2,
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "cmd_palette_ftr_rule",
                "decoration",
                mx + 2.0,
                footer_y,
                modal_w - 4.0,
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "cmd_palette_ftr_up",
            PxIcon::ArrowUp,
            Rect::new(mx + 14.0, footer_y + 10.0, 9.0, 9.0),
            Some(t.muted),
            Z_MODAL,
        );
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "cmd_palette_ftr_down",
            PxIcon::ArrowDown,
            Rect::new(mx + 25.0, footer_y + 10.0, 9.0, 9.0),
            Some(t.muted),
            Z_MODAL,
        );
        scene.push_text(SceneText {
            id: "cmd_palette_ftr_nav".into(),
            x: mx + 38.0,
            y: footer_y + 7.0,
            width: 84.0,
            height: 14.0,
            text: "navigate".into(),
            font_size: 9.5,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        let exec_x = mx + (modal_w * 0.5) - 34.0;
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "cmd_palette_ftr_enter",
            PxIcon::Enter,
            Rect::new(exec_x, footer_y + 9.0, 10.0, 10.0),
            Some(t.muted),
            Z_MODAL,
        );
        scene.push_text(SceneText {
            id: "cmd_palette_ftr_exec".into(),
            x: exec_x + 14.0,
            y: footer_y + 7.0,
            width: 72.0,
            height: 14.0,
            text: "execute".into(),
            font_size: 9.5,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        scene.push_text(SceneText {
            id: "cmd_palette_ftr_esc".into(),
            x: mx + modal_w - 86.0,
            y: footer_y + 7.0,
            width: 72.0,
            height: 14.0,
            text: "ESC close".into(),
            font_size: 9.5,
            bold: false,
            color: t.muted,
            align: TextAlign::Right,
            z_layer: Z_MODAL,
        });

        if is_pixel {
            biome_art::append_modal_ornaments(
                scene,
                theme.biome_art(),
                modal_rect,
                now_ms,
                self.reduce_motion(),
            );
        }
    }

    fn append_helper_modal(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        now_ms: u64,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let modal_w = (viewport_w * 0.92).clamp(240.0, 600.0).min(viewport_w);
        let hallway_h = if is_pixel { 88.0 } else { 0.0 };
        let desired_h: f64 = 38.0 + hallway_h + 44.0 + 218.0 + 62.0;
        let my = (viewport_h * 0.08).floor().clamp(12.0, 72.0);
        let modal_h = desired_h.min((viewport_h - my - 16.0).max(220.0));
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let modal_rect = Rect::new(mx, my, modal_w, modal_h);

        scene.push_quad(
            SceneQuad::new(
                "helper_modal_scrim",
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
        let mut modal = SceneQuad::v16_modal_frame(
            "helper_modal",
            modal_rect,
            t.panel,
            modal_border,
            &theme.palette_id,
            is_pixel,
        );
        modal.kind = "overlay".to_owned();
        hit_rects.push(modal.to_layout_rect());
        scene.push_quad(modal);

        // Header: PxIcon::Buddy + "MASTER OWO HELPER" + BRAIN pill + PxIcon::Close
        let hdr_h = 38.0;
        scene.push_quad(
            SceneQuad::new(
                "helper_modal_hdr",
                "decoration",
                mx + 2.0,
                my + 2.0,
                modal_w - 4.0,
                hdr_h,
                t.panel_2,
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "helper_modal_hdr_rule",
                "decoration",
                mx + 2.0,
                my + hdr_h + 1.0,
                modal_w - 4.0,
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "helper_modal_icon",
            PxIcon::Helper,
            Rect::new(mx + 20.0, my + 15.0, 12.0, 12.0),
            Some(t.accent),
            Z_MODAL,
        );
        scene.push_text(SceneText {
            id: "helper_modal_title".into(),
            x: mx + 38.0,
            y: my + 11.0,
            width: 146.0,
            height: 20.0,
            text: "MASTER OWO HELPER".into(),
            font_size: 11.0,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        let brain_txt = self.effective_helper_brain_badge();
        let brain_w = ((brain_txt.len() as f64) * 5.8 + 14.0).clamp(90.0, 152.0);
        let brain_x = mx + 180.0;
        let brain_pill = SceneQuad::new(
            "helper_brain_pill",
            "modal_action",
            brain_x,
            my + 11.0,
            brain_w,
            18.0,
            ColorRgba::rgba(0, 0, 0, 96),
        )
        .with_border(
            if self.is_helper_brain_buddy_active() {
                t.accent
            } else {
                t.border
            },
            1.0,
        )
        .with_z_layer(Z_MODAL);
        hit_rects.push(brain_pill.to_layout_rect());
        scene.push_quad(brain_pill);
        scene.push_text(SceneText {
            id: "helper_brain_txt".into(),
            x: brain_x,
            y: my + 13.0,
            width: brain_w,
            height: 14.0,
            text: brain_txt,
            font_size: 8.5,
            bold: true,
            color: if self.is_helper_brain_buddy_active() {
                t.accent
            } else {
                t.muted
            },
            align: TextAlign::Center,
            z_layer: Z_MODAL,
        });

        let close_x = mx + modal_w - 36.0;
        let close_y = my + 8.0;
        let close = SceneQuad::new(
            "helper_modal_close",
            "modal_close",
            close_x,
            close_y,
            26.0,
            26.0,
            pill_bg(theme),
        )
        .with_border(t.border, 2.0)
        .with_z_layer(Z_MODAL);
        hit_rects.push(close.to_layout_rect());
        scene.push_quad(close);
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "helper_modal_close_icon",
            PxIcon::Close,
            Rect::new(close_x + 8.0, close_y + 8.0, 10.0, 10.0),
            Some(t.muted),
            Z_MODAL,
        );

        let mut cursor_y = my + hdr_h + 3.0;

        // Interactive 88px Biome Hallway Stage (pixel chrome biomes only)
        if is_pixel {
            let hallway_rect = Rect::new(mx + 2.0, cursor_y, modal_w - 4.0, hallway_h);
            hit_rects.push(make_rect(
                "helper_hallway_stage",
                "button",
                hallway_rect.x,
                hallway_rect.y,
                hallway_rect.width,
                hallway_rect.height,
            ));
            biome_art::append_helper_hallway_scene(
                scene,
                theme.biome_art(),
                hallway_rect,
                now_ms,
                self.reduce_motion(),
            );
            scene.push_quad(
                SceneQuad::new(
                    "helper_hallway_rule",
                    "decoration",
                    hallway_rect.x,
                    hallway_rect.bottom() - 2.0,
                    hallway_rect.width,
                    2.0,
                    t.border,
                )
                .with_z_layer(Z_MODAL + 2),
            );

            let hab = self.left_rail.habitat();
            let buddy_x = (hallway_rect.x + self.helper_walk_x * hallway_rect.width - 20.0)
                .clamp(hallway_rect.x + 12.0, hallway_rect.right() - 52.0);
            let buddy_y = hallway_rect.bottom() - 12.0 - 40.0 + self.helper_walk_hop_y;
            let (pose, badge) = if self.helper_thinking_request_id.is_some() {
                (BuddyPose::Typing, BuddyBadge::None)
            } else {
                match self.helper_named_anim.as_ref().map(|(a, _)| a.as_str()) {
                    Some("coffee_sip") => (BuddyPose::Snoozing, BuddyBadge::SleepZz),
                    Some("celebrate") => (BuddyPose::Waving, BuddyBadge::AlertBang),
                    _ if (self.helper_target_x - self.helper_walk_x).abs() > 0.01 => {
                        (BuddyPose::Typing, BuddyBadge::None)
                    }
                    _ => match hab.ambient().pose.as_deref() {
                        Some("snoozing") => (BuddyPose::Snoozing, BuddyBadge::SleepZz),
                        Some("alarmed") => (BuddyPose::Alarmed, BuddyBadge::AlertBang),
                        Some("working" | "thinking") => (BuddyPose::Typing, BuddyBadge::None),
                        _ => (BuddyPose::Waving, BuddyBadge::AlertBang),
                    },
                }
            };
            let helper_anim = OrganicAnim::new(pose.frame_duration_ms().saturating_mul(8), 10);
            let helper_seed = derive_anim_seed(scene.anim_seed, "helper_modal_buddy");
            let col = helper_anim.step(now_ms, helper_seed, 8, self.reduce_motion()) as u32;
            self.pack_store.buddies().push_buddy_composite(
                scene,
                "helper_hallway_buddy",
                hab.helper_buddy_id(),
                (pose, col),
                Rect::new(buddy_x, buddy_y, 40.0, 40.0),
                BuddyStyle {
                    flip_x: !self.helper_facing_right,
                    hat: hab.effective_hat_with_gear_and_art(
                        &theme.palette_id,
                        theme.biome_art(),
                        self.mux_buddy_gear(),
                    ),
                    accessory: hab.accessory,
                    badge,
                    biome_id: &theme.palette_id,
                    z_layer: Z_MODAL + 2,
                },
            );

            if let Some(bubble_txt) = hab
                .bubble()
                .text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let bubble_w = ((bubble_txt.len() as f64) * 5.8 + 16.0).clamp(80.0, 176.0);
                let bubble_x = (buddy_x + 20.0 - bubble_w * 0.5)
                    .clamp(hallway_rect.x + 8.0, hallway_rect.right() - bubble_w - 8.0);
                let bubble_y = hallway_rect.y + 10.0;
                scene.push_quad(
                    SceneQuad::new(
                        "helper_hallway_bubble",
                        "decoration",
                        bubble_x,
                        bubble_y,
                        bubble_w,
                        18.0,
                        ColorRgba::rgba(11, 13, 18, 232),
                    )
                    .with_border(t.accent, 1.0)
                    .with_z_layer(Z_MODAL + 2),
                );
                scene.push_text(SceneText {
                    id: "helper_hallway_bubble_txt".into(),
                    x: bubble_x + 4.0,
                    y: bubble_y + 2.0,
                    width: bubble_w - 8.0,
                    height: 14.0,
                    text: bubble_txt.to_owned(),
                    font_size: 9.0,
                    bold: true,
                    color: t.text,
                    align: TextAlign::Center,
                    z_layer: Z_MODAL + 2,
                });
            }

            if let Some((ref anim_name, _)) = self.helper_named_anim {
                let anim_lbl = format!("anim: {anim_name}");
                let aw = ((anim_lbl.len() as f64) * 5.8 + 14.0).clamp(72.0, 140.0);
                scene.push_quad(
                    SceneQuad::new(
                        "helper_anim_pill",
                        "decoration",
                        hallway_rect.x + 10.0,
                        hallway_rect.y + 10.0,
                        aw,
                        18.0,
                        t.panel_2,
                    )
                    .with_border(t.accent, 1.0)
                    .with_z_layer(Z_MODAL + 2),
                );
                scene.push_text(SceneText {
                    id: "helper_anim_txt".into(),
                    x: hallway_rect.x + 10.0,
                    y: hallway_rect.y + 12.0,
                    width: aw,
                    height: 14.0,
                    text: anim_lbl,
                    font_size: 8.5,
                    bold: true,
                    color: t.accent,
                    align: TextAlign::Center,
                    z_layer: Z_MODAL + 2,
                });
            }

            cursor_y += hallway_h;
        }

        // Quick chips bar: /status, /tickets, /biome, /buddy + Fun-only celebrate, coffee_sip
        let chips_h = 34.0;
        scene.push_quad(
            SceneQuad::new(
                "helper_chips_bar",
                "decoration",
                mx + 2.0,
                cursor_y,
                modal_w - 4.0,
                chips_h,
                ColorRgba::rgba(0, 0, 0, 72),
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "helper_chips_rule",
                "decoration",
                mx + 2.0,
                cursor_y + chips_h - 1.0,
                modal_w - 4.0,
                1.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        let mut chip_x = mx + 12.0;
        let left_chips = [
            ("helper_chip_status", "/status"),
            ("helper_chip_tickets", "/tickets"),
            ("helper_chip_biome", "/biome"),
            ("helper_chip_buddy", "/buddy"),
        ];
        for (chip_idx, (cid, label)) in left_chips.into_iter().enumerate() {
            let cw = ((label.len() as f64) * 6.0 + 14.0).max(52.0);
            let is_kb = self.helper_focused_chip == Some(chip_idx);
            if is_kb {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{cid}_kb_glow"),
                        "glow",
                        chip_x - 2.0,
                        cursor_y + 4.0,
                        cw + 4.0,
                        26.0,
                        t.glow,
                    )
                    .with_z_layer(Z_MODAL),
                );
            }
            let q = SceneQuad::new(
                cid,
                "modal_action",
                chip_x,
                cursor_y + 6.0,
                cw,
                22.0,
                if is_kb {
                    t.panel_2
                } else {
                    ColorRgba::rgba(0, 0, 0, 88)
                },
            )
            .with_border(
                if is_kb { t.accent } else { t.border },
                if is_kb { 2.0 } else { 1.0 },
            )
            .with_z_layer(Z_MODAL);
            hit_rects.push(q.to_layout_rect());
            scene.push_quad(q);
            scene.push_text(SceneText {
                id: format!("{cid}_txt"),
                x: chip_x,
                y: cursor_y + 9.0,
                width: cw,
                height: 16.0,
                text: label.to_owned(),
                font_size: 9.0,
                bold: true,
                color: if is_kb { t.accent } else { t.text },
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
            chip_x += cw + 6.0;
        }
        if is_pixel {
            // Visual order left-to-right on right side: `celebrate` (idx 4), `coffee_sip` (idx 5).
            let right_chips = [
                (5usize, "helper_chip_coffee_sip", "coffee_sip"),
                (4usize, "helper_chip_celebrate", "celebrate"),
            ];
            let mut rx = mx + modal_w - 12.0;
            for (chip_idx, cid, label) in right_chips {
                let cw = ((label.len() as f64) * 6.0 + 16.0).max(66.0);
                rx -= cw;
                let active_anim = self
                    .helper_named_anim
                    .as_ref()
                    .is_some_and(|(a, _)| a == label);
                let is_kb = self.helper_focused_chip == Some(chip_idx);
                if is_kb {
                    scene.push_quad(
                        SceneQuad::new(
                            format!("{cid}_kb_glow"),
                            "glow",
                            rx - 2.0,
                            cursor_y + 4.0,
                            cw + 4.0,
                            26.0,
                            t.glow,
                        )
                        .with_z_layer(Z_MODAL),
                    );
                }
                let q = SceneQuad::new(
                    cid,
                    "modal_action",
                    rx,
                    cursor_y + 6.0,
                    cw,
                    22.0,
                    if active_anim {
                        t.accent
                    } else if is_kb {
                        t.panel_2
                    } else {
                        ColorRgba::rgba(0, 0, 0, 88)
                    },
                )
                .with_border(
                    if active_anim || is_kb {
                        t.accent
                    } else {
                        t.border
                    },
                    if is_kb { 2.0 } else { 1.0 },
                )
                .with_z_layer(Z_MODAL);
                hit_rects.push(q.to_layout_rect());
                scene.push_quad(q);
                scene.push_text(SceneText {
                    id: format!("{cid}_txt"),
                    x: rx,
                    y: cursor_y + 9.0,
                    width: cw,
                    height: 16.0,
                    text: label.to_owned(),
                    font_size: 9.0,
                    bold: true,
                    color: if active_anim {
                        contrast_on_accent(theme)
                    } else {
                        t.text
                    },
                    align: TextAlign::Center,
                    z_layer: Z_MODAL,
                });
                rx -= 6.0;
            }
        }
        cursor_y += chips_h;

        // Helper terminal log body + optional inline Pillar 5 Micro-Approval Card + composer
        let (input_wrap_h, input_box_rect, text_rect, _helper_max_cols) =
            self.helper_input_geometry((viewport_w as u32, viewport_h as u32));
        let approval_card_h = self
            .helper_pending_approval
            .as_ref()
            .map_or(0.0, |card| match card.method {
                HelperApprovalMethod::Confirm => 104.0,
                HelperApprovalMethod::Select => {
                    let visible_opts = card.options.len().clamp(1, 4) as f64;
                    (86.0 + visible_opts * 24.0).min(196.0)
                }
                HelperApprovalMethod::Input | HelperApprovalMethod::Editor => 136.0,
            });
        let input_wrap_y = my + modal_h - 2.0 - input_wrap_h;
        let log_h = (input_wrap_y - approval_card_h - cursor_y).max(40.0);
        scene.push_quad(
            SceneQuad::new(
                "helper_log_body",
                "decoration",
                mx + 2.0,
                cursor_y,
                modal_w - 4.0,
                log_h,
                t.panel,
            )
            .with_z_layer(Z_MODAL),
        );
        let helper_pty_body = self.helper_pty_input_active();
        let line_h = 18.0;
        let max_lines = ((log_h - 16.0) / line_h).floor().max(1.0) as usize;
        let log_text_w = (modal_w - 28.0).max(40.0);
        let log_max_cols = ((log_text_w / (11.0 * 0.65)).floor() as usize).max(16);
        let mut visual_rows: Vec<(HelperLogKind, String)> = Vec::new();
        if !helper_pty_body {
            for line in &self.helper_lines {
                let wrapped = wrap_helper_log_lines(&line.text, log_max_cols);
                if wrapped.is_empty() {
                    visual_rows.push((line.kind, String::new()));
                } else {
                    for row in wrapped {
                        visual_rows.push((line.kind, row));
                    }
                }
            }
        }
        let start = visual_rows.len().saturating_sub(max_lines);
        let ok_color = if is_light_theme(theme) {
            ColorRgba::rgb(0x15, 0x80, 0x3d)
        } else {
            ColorRgba::rgb(0x86, 0xef, 0xac)
        };
        let mut ly = cursor_y + 10.0;
        for (idx, (kind, text)) in visual_rows[start..].iter().enumerate() {
            let (col, bold) = match kind {
                HelperLogKind::Sys => (t.muted, false),
                HelperLogKind::Cmd => (t.accent, true),
                HelperLogKind::Ok => (ok_color, false),
                HelperLogKind::Err => (t.err, false),
            };
            scene.push_text(SceneText {
                id: format!("helper_log_line_{idx}"),
                x: mx + 14.0,
                y: ly,
                width: log_text_w,
                height: line_h,
                text: text.clone(),
                font_size: 11.0,
                bold,
                color: col,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            ly += line_h;
        }

        // Inline Pillar 5 Micro-Approval Card (backed strictly by `ptyd.helper { op: "approve" }`)
        if let Some(ref card) = self.helper_pending_approval {
            let card_x = mx + 10.0;
            let card_w = modal_w - 20.0;
            let card_y = (input_wrap_y - approval_card_h + 4.0).max(cursor_y + 4.0);
            let card_h = (input_wrap_y - 4.0 - card_y).clamp(72.0, approval_card_h - 8.0);
            let card_quad = SceneQuad::new(
                "helper_approval_card",
                "overlay",
                card_x,
                card_y,
                card_w,
                card_h,
                t.panel_2,
            )
            .with_border(t.warn, 2.0)
            .with_z_layer(Z_MODAL + 1);
            hit_rects.push(card_quad.to_layout_rect());
            scene.push_quad(card_quad);

            let title_text = if card.title.is_empty() {
                "APPROVAL REQUIRED".to_owned()
            } else {
                card.title.clone()
            };
            scene.push_text(SceneText {
                id: "helper_approval_title".into(),
                x: card_x + 10.0,
                y: card_y + 7.0,
                width: (card_w - 110.0).max(80.0),
                height: 16.0,
                text: title_text,
                font_size: 10.0,
                bold: true,
                color: t.warn,
                align: TextAlign::Left,
                z_layer: Z_MODAL + 2,
            });
            scene.push_text(SceneText {
                id: "helper_approval_badge".into(),
                x: card_x + card_w - 98.0,
                y: card_y + 7.0,
                width: 88.0,
                height: 14.0,
                text: "PILLAR 5".into(),
                font_size: 8.5,
                bold: true,
                color: t.muted,
                align: TextAlign::Right,
                z_layer: Z_MODAL + 2,
            });

            let msg_display = if card.message.is_empty() {
                card.approval_id.clone()
            } else {
                card.message.clone()
            };
            let msg_h = if card.method == HelperApprovalMethod::Select {
                20.0
            } else {
                26.0
            };
            scene.push_text(SceneText {
                id: "helper_approval_message".into(),
                x: card_x + 10.0,
                y: card_y + 25.0,
                width: (card_w - 20.0).max(60.0),
                height: msg_h,
                text: msg_display,
                font_size: 9.5,
                bold: false,
                color: t.text,
                align: TextAlign::Left,
                z_layer: Z_MODAL + 2,
            });

            let btn_y = card_y + card_h - 28.0;
            match card.method {
                HelperApprovalMethod::Confirm => {}
                HelperApprovalMethod::Select => {
                    const VISIBLE_OPTS: usize = 4;
                    let total = card.options.len();
                    let sel = self
                        .helper_approval_selected_idx
                        .min(total.saturating_sub(1));
                    let win_start = if total <= VISIBLE_OPTS {
                        0
                    } else {
                        sel.saturating_sub(VISIBLE_OPTS - 1)
                            .min(total.saturating_sub(VISIBLE_OPTS))
                    };
                    let mut opt_y = card_y + 48.0;
                    for (offset, opt) in card
                        .options
                        .iter()
                        .skip(win_start)
                        .take(VISIBLE_OPTS)
                        .enumerate()
                    {
                        if opt_y + 20.0 > btn_y - 4.0 {
                            break;
                        }
                        let abs_idx = win_start + offset;
                        let is_sel = abs_idx == sel;
                        let opt_q = SceneQuad::new(
                            format!("helper_approval_opt_{abs_idx}"),
                            "modal_action",
                            card_x + 10.0,
                            opt_y,
                            (card_w - 20.0).max(80.0),
                            20.0,
                            if is_sel {
                                t.accent
                            } else {
                                ColorRgba::rgba(0, 0, 0, 88)
                            },
                        )
                        .with_border(if is_sel { t.accent } else { t.border }, 1.0)
                        .with_z_layer(Z_MODAL + 2);
                        hit_rects.push(opt_q.to_layout_rect());
                        scene.push_quad(opt_q);
                        scene.push_text(SceneText {
                            id: format!("helper_approval_opt_{abs_idx}_txt"),
                            x: card_x + 16.0,
                            y: opt_y + 2.0,
                            width: (card_w - 32.0).max(60.0),
                            height: 16.0,
                            text: opt.clone(),
                            font_size: 9.0,
                            bold: is_sel,
                            color: if is_sel {
                                contrast_on_accent(theme)
                            } else {
                                t.text
                            },
                            align: TextAlign::Left,
                            z_layer: Z_MODAL + 2,
                        });
                        opt_y += 24.0;
                    }
                }
                HelperApprovalMethod::Input | HelperApprovalMethod::Editor => {
                    let in_y = card_y + 54.0;
                    let in_h = (btn_y - 6.0 - in_y).clamp(24.0, 36.0);
                    let in_rect = Rect::new(card_x + 10.0, in_y, (card_w - 20.0).max(80.0), in_h);
                    let in_q = SceneQuad::new(
                        "helper_approval_input",
                        "input",
                        in_rect.x,
                        in_rect.y,
                        in_rect.width,
                        in_rect.height,
                        t.bg,
                    )
                    .with_border(t.accent, 1.5)
                    .with_z_layer(Z_MODAL + 2);
                    hit_rects.push(in_q.to_layout_rect());
                    scene.push_quad(in_q);
                    let ph = card
                        .placeholder
                        .as_deref()
                        .unwrap_or("Enter value and press Enter...");
                    append_text_editor_visuals(
                        &self.helper_approval_input,
                        &TextEditorRenderSpec {
                            id_prefix: "helper_approval_input_txt",
                            placeholder: ph,
                            rect: Rect::new(
                                in_rect.x + 6.0,
                                in_rect.y + 4.0,
                                (in_rect.width - 12.0).max(40.0),
                                (in_rect.height - 8.0).max(16.0),
                            ),
                            font_size: 10.0,
                            line_height: 14.0,
                            cell_width: 10.0 * 0.62,
                            max_visible_lines: 2,
                            focused: true,
                            z_layer: Z_MODAL + 2,
                        },
                        theme,
                        scene,
                    );
                }
            }

            let (primary_id, primary_txt_id, primary_label) = match card.method {
                HelperApprovalMethod::Confirm => (
                    "helper_approval_allow",
                    "helper_approval_allow_txt",
                    "Allow [Enter]",
                ),
                HelperApprovalMethod::Select => (
                    "helper_approval_allow",
                    "helper_approval_allow_txt",
                    "Select [Enter]",
                ),
                HelperApprovalMethod::Input | HelperApprovalMethod::Editor => (
                    "helper_approval_submit",
                    "helper_approval_submit_txt",
                    "Submit [Enter]",
                ),
            };
            let primary_q = SceneQuad::new(
                primary_id,
                "modal_action",
                card_x + 10.0,
                btn_y,
                116.0,
                22.0,
                t.accent,
            )
            .with_border(t.accent, 1.0)
            .with_z_layer(Z_MODAL + 2);
            hit_rects.push(primary_q.to_layout_rect());
            scene.push_quad(primary_q);
            scene.push_text(SceneText {
                id: primary_txt_id.into(),
                x: card_x + 10.0,
                y: btn_y + 3.0,
                width: 116.0,
                height: 16.0,
                text: primary_label.into(),
                font_size: 9.0,
                bold: true,
                color: contrast_on_accent(theme),
                align: TextAlign::Center,
                z_layer: Z_MODAL + 2,
            });
            let deny_q = SceneQuad::new(
                "helper_approval_deny",
                "modal_action",
                card_x + 134.0,
                btn_y,
                98.0,
                22.0,
                ColorRgba::rgba(0, 0, 0, 88),
            )
            .with_border(t.err, 1.0)
            .with_z_layer(Z_MODAL + 2);
            hit_rects.push(deny_q.to_layout_rect());
            scene.push_quad(deny_q);
            scene.push_text(SceneText {
                id: "helper_approval_deny_txt".into(),
                x: card_x + 134.0,
                y: btn_y + 3.0,
                width: 98.0,
                height: 16.0,
                text: "Deny [Esc]".into(),
                font_size: 9.0,
                bold: true,
                color: t.err,
                align: TextAlign::Center,
                z_layer: Z_MODAL + 2,
            });
        }

        // Interactive helper command composer (unified TextEditor)
        if !self.helper_pty_input_active() {
            scene.push_quad(
                SceneQuad::new(
                    "helper_input_wrap",
                    "decoration",
                    mx + 2.0,
                    input_wrap_y,
                    modal_w - 4.0,
                    input_wrap_h,
                    t.panel_2,
                )
                .with_z_layer(Z_MODAL),
            );
            scene.push_quad(
                SceneQuad::new(
                    "helper_input_rule",
                    "decoration",
                    mx + 2.0,
                    input_wrap_y,
                    modal_w - 4.0,
                    2.0,
                    t.border,
                )
                .with_z_layer(Z_MODAL),
            );
            let helper_focused = self.helper_focused_chip.is_none();
            let input_box = SceneQuad::new(
                "helper_input",
                "input",
                input_box_rect.x,
                input_box_rect.y,
                input_box_rect.width,
                input_box_rect.height,
                t.bg,
            )
            .with_border(if helper_focused { t.accent } else { t.border }, 2.0)
            .with_z_layer(Z_MODAL);
            hit_rects.push(input_box.to_layout_rect());
            scene.push_quad(input_box);
            append_text_editor_visuals(
                &self.helper_editor,
                &TextEditorRenderSpec {
                    id_prefix: "helper_input_txt",
                    placeholder: "Ask Master OwO Helper or run /status, /tickets, /biome space...",
                    rect: text_rect,
                    font_size: 11.0,
                    line_height: 16.0,
                    cell_width: 11.0 * 0.62,
                    max_visible_lines: 4,
                    focused: helper_focused,
                    z_layer: Z_MODAL,
                },
                theme,
                scene,
            );
        }

        if is_pixel {
            biome_art::append_modal_ornaments(
                scene,
                theme.biome_art(),
                modal_rect,
                now_ms,
                self.reduce_motion(),
            );
        }
    }

    fn append_session_picker_modal(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        now_ms: u64,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let is_pixel = theme.is_pixel();
        let viewport = (viewport_w as u32, viewport_h as u32);
        let modal_rect = self.session_picker_modal_rect(viewport);
        let (name_box_rect, name_text_rect) = self.session_picker_name_geometry(viewport);
        let mx = modal_rect.x;
        let my = modal_rect.y;
        let modal_w = modal_rect.width;
        let modal_h = modal_rect.height;

        scene.push_quad(
            SceneQuad::new(
                "session_picker_scrim",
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
        let mut modal = SceneQuad::v16_modal_frame(
            "session_picker",
            modal_rect,
            t.panel,
            modal_border,
            &theme.palette_id,
            is_pixel,
        );
        modal.kind = "overlay".to_owned();
        hit_rects.push(modal.to_layout_rect());
        scene.push_quad(modal);

        // Header: PxIcon::Terminal + "NEW OWO SESSION" + "+ New Folder" + 26x26 PxIcon::Close
        let hdr_h = 38.0;
        scene.push_quad(
            SceneQuad::new(
                "session_picker_hdr",
                "decoration",
                mx + 2.0,
                my + 2.0,
                modal_w - 4.0,
                hdr_h,
                t.panel_2,
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "session_picker_hdr_rule",
                "decoration",
                mx + 2.0,
                my + hdr_h + 1.0,
                modal_w - 4.0,
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "session_picker_hdr_icon",
            PxIcon::Terminal,
            Rect::new(mx + 14.0, my + 15.0, 12.0, 12.0),
            Some(t.accent),
            Z_MODAL,
        );
        scene.push_text(SceneText {
            id: "session_picker_title".into(),
            x: mx + 33.0,
            y: my + 11.0,
            width: (modal_w - 270.0).max(40.0),
            height: 20.0,
            text: if modal_w < 308.0 {
                String::new()
            } else if modal_w < 406.0 {
                if self.session_picker_preset_creator.is_some() {
                    "PRESET".into()
                } else {
                    "NEW".into()
                }
            } else if let Some(draft) = &self.session_picker_preset_creator {
                if draft.original.is_some() {
                    "EDIT SESSION PRESET".into()
                } else {
                    "NEW SESSION PRESET".into()
                }
            } else {
                "NEW OWO SESSION".into()
            },
            font_size: 11.0,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        let preset_btn_active = self.session_picker_preset_creator.is_some();
        let preset_btn = SceneQuad::new(
            "session_picker_new_preset",
            "modal_action",
            mx + modal_w - 230.0,
            my + 9.0,
            90.0,
            24.0,
            if preset_btn_active {
                t.accent
            } else {
                pill_bg(theme)
            },
        )
        .with_border(
            if preset_btn_active {
                t.accent
            } else {
                t.border
            },
            1.5,
        )
        .with_z_layer(Z_MODAL);
        hit_rects.push(preset_btn.to_layout_rect());
        scene.push_quad(preset_btn);
        scene.push_text(SceneText {
            id: "session_picker_new_preset_txt".into(),
            x: mx + modal_w - 230.0,
            y: my + 13.0,
            width: 90.0,
            height: 16.0,
            text: if preset_btn_active {
                "← Presets".into()
            } else {
                "+ New Preset".into()
            },
            font_size: 9.0,
            bold: true,
            color: if preset_btn_active { t.bg } else { t.text },
            align: TextAlign::Center,
            z_layer: Z_MODAL,
        });

        let folder_btn = SceneQuad::new(
            "session_picker_new_folder",
            "modal_action",
            mx + modal_w - 134.0,
            my + 9.0,
            90.0,
            24.0,
            pill_bg(theme),
        )
        .with_border(t.border, 1.5)
        .with_z_layer(Z_MODAL);
        hit_rects.push(folder_btn.to_layout_rect());
        scene.push_quad(folder_btn);
        scene.push_text(SceneText {
            id: "session_picker_new_folder_txt".into(),
            x: mx + modal_w - 134.0,
            y: my + 13.0,
            width: 90.0,
            height: 16.0,
            text: "+ New Folder".into(),
            font_size: 9.0,
            bold: true,
            color: t.text,
            align: TextAlign::Center,
            z_layer: Z_MODAL,
        });

        let close_x = mx + modal_w - 36.0;
        let close_y = my + 8.0;
        let close = SceneQuad::new(
            "session_picker_close",
            "modal_close",
            close_x,
            close_y,
            26.0,
            26.0,
            pill_bg(theme),
        )
        .with_border(t.border, 2.0)
        .with_z_layer(Z_MODAL);
        hit_rects.push(close.to_layout_rect());
        scene.push_quad(close);
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "session_picker_close_icon",
            PxIcon::Close,
            Rect::new(close_x + 8.0, close_y + 8.0, 10.0, 10.0),
            Some(t.muted),
            Z_MODAL,
        );

        if let Some(creator) = self.session_picker_preset_creator.as_ref() {
            let mut y = my + hdr_h + 12.0;
            let lbl_w = 88.0;
            let box_x = mx + 14.0 + lbl_w;
            let box_w = (modal_w - 28.0 - lbl_w).max(120.0);
            let field_h = 24.0;
            let row_gap = 10.0;

            let draw_field = |scene: &mut RenderScene,
                              hit_rects: &mut Vec<LayoutRect>,
                              id: &str,
                              label: &str,
                              placeholder: &str,
                              editor: &TextEditor,
                              focused: bool,
                              ry: f64| {
                scene.push_text(SceneText {
                    id: format!("{id}_lbl"),
                    x: mx + 14.0,
                    y: ry + 4.0,
                    width: lbl_w - 4.0,
                    height: 16.0,
                    text: label.to_owned(),
                    font_size: 8.5,
                    bold: true,
                    color: if focused { t.accent } else { t.muted },
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                let box_quad = SceneQuad::new(id, "input", box_x, ry, box_w, field_h, t.bg)
                    .with_border(if focused { t.accent } else { t.border }, 1.5)
                    .with_z_layer(Z_MODAL);
                hit_rects.push(box_quad.to_layout_rect());
                scene.push_quad(box_quad);
                append_text_editor_visuals(
                    editor,
                    &TextEditorRenderSpec {
                        id_prefix: &format!("{id}_txt"),
                        placeholder,
                        rect: Rect::new(box_x + 6.0, ry + 4.0, (box_w - 12.0).max(40.0), 16.0),
                        font_size: 10.0,
                        line_height: 16.0,
                        cell_width: 10.0 * 0.62,
                        max_visible_lines: 1,
                        focused,
                        z_layer: Z_MODAL,
                    },
                    theme,
                    scene,
                );
            };

            draw_field(
                scene,
                hit_rects,
                "session_picker_preset_name",
                "PRESET NAME",
                "e.g. Agy + Matt Pocock Skills",
                &creator.name,
                creator.focused == PresetDraftField::Name,
                y,
            );
            y += field_h + row_gap;

            draw_field(
                scene,
                hit_rects,
                "session_picker_preset_cmd",
                "COMMAND",
                "e.g. agy --dangerously-skip-permissions",
                &creator.command_line,
                creator.focused == PresetDraftField::Command,
                y,
            );
            y += field_h + row_gap;

            // Workspace mode cycle pill (`Current` | `New Folder` | `Fixed Path`)
            scene.push_text(SceneText {
                id: "session_picker_preset_ws_lbl".into(),
                x: mx + 14.0,
                y: y + 4.0,
                width: lbl_w - 4.0,
                height: 16.0,
                text: "WORKSPACE".into(),
                font_size: 8.5,
                bold: true,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            let ws_btn = SceneQuad::new(
                "session_picker_preset_ws_mode",
                "modal_action",
                box_x,
                y,
                148.0,
                field_h,
                pill_bg(theme),
            )
            .with_border(t.border_hi, 1.5)
            .with_z_layer(Z_MODAL);
            hit_rects.push(ws_btn.to_layout_rect());
            scene.push_quad(ws_btn);
            scene.push_text(SceneText {
                id: "session_picker_preset_ws_mode_txt".into(),
                x: box_x + 6.0,
                y: y + 4.0,
                width: 136.0,
                height: 16.0,
                text: format!("{} ▾", creator.ws_mode_label()),
                font_size: 9.5,
                bold: true,
                color: t.text,
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
            y += field_h + row_gap;

            if creator.ws_mode_idx == 1 || creator.ws_mode_idx == 2 {
                let path_lbl = if creator.ws_mode_idx == 1 {
                    "PARENT DIR"
                } else {
                    "TARGET DIR"
                };
                draw_field(
                    scene,
                    hit_rects,
                    "session_picker_preset_ws_path",
                    path_lbl,
                    "~/Documents/workspace",
                    &creator.ws_path,
                    creator.focused == PresetDraftField::WorkspacePath,
                    y,
                );
                y += field_h + row_gap;
            }
            if creator.ws_mode_idx == 1 {
                draw_field(
                    scene,
                    hit_rects,
                    "session_picker_preset_ws_prefix",
                    "FOLDER SLUG",
                    "e.g. agy-ws",
                    &creator.ws_prefix,
                    creator.focused == PresetDraftField::WorkspacePrefix,
                    y,
                );
                y += field_h + row_gap;
            }

            draw_field(
                scene,
                hit_rects,
                "session_picker_preset_setup",
                "SETUP CMD",
                "Optional shell setup before launch...",
                &creator.setup,
                creator.focused == PresetDraftField::Setup,
                y,
            );
            y += field_h + row_gap;

            // Tile icon picker (`PRESET_ICON_SLUGS`)
            scene.push_text(SceneText {
                id: "session_picker_preset_icon_lbl".into(),
                x: mx + 14.0,
                y: y + 4.0,
                width: lbl_w - 4.0,
                height: 16.0,
                text: "ICON".into(),
                font_size: 8.5,
                bold: true,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            let icon_btn_size = 24.0;
            let icon_gap = 4.0;
            let icon_cols = Self::preset_icon_grid_cols(modal_w);
            let icon_rows = PRESET_ICON_SLUGS.len().div_ceil(icon_cols);
            let active_icon = creator.effective_icon();
            for (idx, slug) in PRESET_ICON_SLUGS.iter().enumerate() {
                let bx = box_x + ((idx % icon_cols) as f64) * (icon_btn_size + icon_gap);
                let by = y + ((idx / icon_cols) as f64) * (icon_btn_size + icon_gap);
                let is_sel = active_icon == *slug;
                let btn_id = format!("session_picker_preset_icon_{slug}");
                let btn_quad = SceneQuad::new(
                    &btn_id,
                    "modal_action",
                    bx,
                    by,
                    icon_btn_size,
                    icon_btn_size,
                    if is_sel { t.accent } else { pill_bg(theme) },
                )
                .with_border(if is_sel { t.accent } else { t.border }, 1.5)
                .with_z_layer(Z_MODAL);
                hit_rects.push(btn_quad.to_layout_rect());
                scene.push_quad(btn_quad);
                push_px_icon_themed(
                    scene,
                    theme.chrome_style,
                    &format!("{btn_id}_px"),
                    PxIcon::from_preset_icon_slug(Some(slug)),
                    Rect::new(bx + 6.0, by + 6.0, 12.0, 12.0),
                    Some(if is_sel { t.bg } else { t.text }),
                    Z_MODAL,
                );
            }
            y += (icon_rows as f64) * (icon_btn_size + icon_gap) + 6.0;

            // Default toggle (`Set as ⌘N Default`)
            let def_toggle = SceneQuad::new(
                "session_picker_preset_default_toggle",
                "modal_action",
                box_x,
                y,
                172.0,
                24.0,
                if creator.set_as_default {
                    t.accent
                } else {
                    pill_bg(theme)
                },
            )
            .with_border(
                if creator.set_as_default {
                    t.accent
                } else {
                    t.border
                },
                1.5,
            )
            .with_z_layer(Z_MODAL);
            hit_rects.push(def_toggle.to_layout_rect());
            scene.push_quad(def_toggle);
            scene.push_text(SceneText {
                id: "session_picker_preset_default_toggle_txt".into(),
                x: box_x + 4.0,
                y: y + 4.0,
                width: 164.0,
                height: 16.0,
                text: if creator.set_as_default {
                    "★ Set as ⌘N Default: ON".into()
                } else {
                    "☆ Set as ⌘N Default: OFF".into()
                },
                font_size: 9.0,
                bold: true,
                color: if creator.set_as_default { t.bg } else { t.text },
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
            y += 32.0;

            if let Some(ref err_msg) = creator.error {
                scene.push_text(SceneText {
                    id: "session_picker_preset_err".into(),
                    x: mx + 14.0,
                    y,
                    width: (modal_w - 28.0).max(80.0),
                    height: 16.0,
                    text: err_msg.clone(),
                    font_size: 8.8,
                    bold: true,
                    color: t.err,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                y += 18.0;
            }

            let save_w = 104.0;
            let cancel_w = 78.0;
            let save_x = mx + modal_w - 14.0 - save_w;
            let cancel_x = save_x - 8.0 - cancel_w;
            let cancel_btn = SceneQuad::new(
                "session_picker_preset_cancel",
                "modal_action",
                cancel_x,
                y,
                cancel_w,
                26.0,
                pill_bg(theme),
            )
            .with_border(t.border, 1.5)
            .with_z_layer(Z_MODAL);
            hit_rects.push(cancel_btn.to_layout_rect());
            scene.push_quad(cancel_btn);
            scene.push_text(SceneText {
                id: "session_picker_preset_cancel_txt".into(),
                x: cancel_x + 4.0,
                y: y + 5.0,
                width: cancel_w - 8.0,
                height: 16.0,
                text: "Cancel".into(),
                font_size: 9.5,
                bold: true,
                color: t.muted,
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });

            let save_btn = SceneQuad::new(
                "session_picker_preset_save",
                "modal_action",
                save_x,
                y,
                save_w,
                26.0,
                t.accent,
            )
            .with_border(t.accent, 1.5)
            .with_z_layer(Z_MODAL);
            hit_rects.push(save_btn.to_layout_rect());
            scene.push_quad(save_btn);
            scene.push_text(SceneText {
                id: "session_picker_preset_save_txt".into(),
                x: save_x + 4.0,
                y: y + 5.0,
                width: save_w - 8.0,
                height: 16.0,
                text: "Save Preset".into(),
                font_size: 9.5,
                bold: true,
                color: t.bg,
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
            return;
        }

        // Custom session name single-line TextEditor bar
        scene.push_text(SceneText {
            id: "session_picker_name_lbl".into(),
            x: mx + 14.0,
            y: name_box_rect.y + 4.0,
            width: 48.0,
            height: 16.0,
            text: "NAME".into(),
            font_size: 8.5,
            bold: true,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        let name_box = SceneQuad::new(
            "session_picker_name_input",
            "input",
            name_box_rect.x,
            name_box_rect.y,
            name_box_rect.width,
            name_box_rect.height,
            t.bg,
        )
        .with_border(t.accent, 1.5)
        .with_z_layer(Z_MODAL);
        hit_rects.push(name_box.to_layout_rect());
        scene.push_quad(name_box);
        append_text_editor_visuals(
            &self.session_picker_name_editor,
            &TextEditorRenderSpec {
                id_prefix: "session_picker_name_txt",
                placeholder: "Optional session name...",
                rect: name_text_rect,
                font_size: 10.0,
                line_height: 16.0,
                cell_width: 10.0 * 0.62,
                max_visible_lines: 1,
                focused: true,
                z_layer: Z_MODAL,
            },
            theme,
            scene,
        );

        // Section header & tile cards: live mode shows saved custom tiles, built-in Shell,
        // SSH/SSM hosts, and plugin slots; demo mode preserves the 6 Core v2 showcase cards.
        let gap = 8.0;
        let cols = 3usize;
        let grid_x = mx + 14.0;
        let card_w = ((modal_w - 28.0 - gap * ((cols - 1) as f64)) / (cols as f64)).max(64.0);
        let max_modal_y = my + modal_h - 8.0;

        if self.live_workspace {
            let custom_agents: Vec<&AgentManifest> = self.custom_picker_agents().collect();
            let print_entries = self.live_print_picker_entries();
            let total_live_slots = self.custom_session_presets.len()
                + custom_agents.len()
                + LIVE_SESSION_TEMPLATES.len()
                + self.live_remote_hosts.len()
                + print_entries.len()
                + self.live_plugin_slots.len();
            let selected = self.session_picker_idx % total_live_slots.max(1);
            let card_h = 74.0;
            let active_dir_name = workspace_name_from_cwd(self.active_session_cwd());
            let local_subtitles = [format!("{} · {}", self.local_hostname, active_dir_name)];
            let active_default = self.effective_default_session_preset();

            let mut cur_y = name_box_rect.bottom() + 10.0;
            let push_live_card = |scene: &mut RenderScene,
                                  hit_rects: &mut Vec<LayoutRect>,
                                  card_id: String,
                                  cx: f64,
                                  cy: f64,
                                  is_active: bool,
                                  is_default: bool,
                                  icon: PxIcon,
                                  icon_color: ColorRgba,
                                  name: String,
                                  sub: String| {
                let bg = if is_active {
                    ColorRgba::rgba(255, 255, 255, 16)
                } else if is_light_theme(theme) {
                    t.panel_2
                } else {
                    ColorRgba::rgba(0, 0, 0, 72)
                };
                let card = SceneQuad::new(&card_id, "modal_item", cx, cy, card_w, card_h, bg)
                    .with_border(
                        if is_active || is_default {
                            t.accent
                        } else {
                            t.border
                        },
                        2.0,
                    )
                    .with_z_layer(Z_MODAL);
                hit_rects.push(card.to_layout_rect());
                scene.push_quad(card);
                push_px_icon_themed(
                    scene,
                    theme.chrome_style,
                    &format!("{card_id}_icon"),
                    icon,
                    Rect::new(cx + (card_w - 16.0) * 0.5, cy + 22.0, 16.0, 16.0),
                    Some(if is_active || is_default {
                        t.accent
                    } else {
                        icon_color
                    }),
                    Z_MODAL,
                );
                scene.push_text(SceneText {
                    id: format!("{card_id}_name"),
                    x: cx + 4.0,
                    y: cy + 40.0,
                    width: card_w - 8.0,
                    height: 15.0,
                    text: truncate_ellipsis(&name, ((card_w - 8.0) / 7.0) as usize),
                    font_size: 10.0,
                    bold: true,
                    color: t.text,
                    align: TextAlign::Center,
                    z_layer: Z_MODAL,
                });
                scene.push_text(SceneText {
                    id: format!("{card_id}_sub"),
                    x: cx + 4.0,
                    y: cy + 56.0,
                    width: card_w - 8.0,
                    height: 13.0,
                    text: truncate_ellipsis(&sub, ((card_w - 8.0) / 6.0) as usize),
                    font_size: 8.2,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Center,
                    z_layer: Z_MODAL,
                });
            };

            let mut global_idx = 0usize;
            if !self.custom_session_presets.is_empty() && cur_y + 20.0 <= max_modal_y {
                scene.push_text(SceneText {
                    id: "session_picker_custom_lbl".into(),
                    x: mx + 14.0,
                    y: cur_y,
                    width: 220.0,
                    height: 16.0,
                    text: "CUSTOM PRESETS".into(),
                    font_size: 9.5,
                    bold: true,
                    color: t.accent,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                scene.push_text(SceneText {
                    id: "session_picker_custom_cnt".into(),
                    x: mx + modal_w - 114.0,
                    y: cur_y,
                    width: 100.0,
                    height: 16.0,
                    text: format!("{} SAVED", self.custom_session_presets.len()),
                    font_size: 9.5,
                    bold: true,
                    color: t.muted,
                    align: TextAlign::Right,
                    z_layer: Z_MODAL,
                });
                cur_y += 20.0;
                for (ci, preset) in self.custom_session_presets.iter().enumerate() {
                    let cx = grid_x + ((ci % cols) as f64) * (card_w + gap);
                    let cy = cur_y + ((ci / cols) as f64) * (card_h + gap);
                    let is_def = active_default == preset.id;
                    if cy + card_h <= max_modal_y {
                        push_live_card(
                            scene,
                            hit_rects,
                            format!("session_picker_custom_{}", preset.id),
                            cx,
                            cy,
                            global_idx == selected,
                            is_def,
                            PxIcon::from_preset_icon_slug(preset.icon.as_deref()),
                            t.accent,
                            preset.name.clone(),
                            preset.summary_subtitle(),
                        );
                        // Top action row: ★ default (left), compact Edit, × delete (right).
                        let show_shortcut = is_def && card_w >= 144.0;
                        let star_width = if show_shortcut { 34.0 } else { 18.0 };
                        let star_id = format!("session_picker_custom_default_{}", preset.id);
                        let star_q = SceneQuad::new(
                            &star_id,
                            "modal_action",
                            cx + 4.0,
                            cy + 4.0,
                            star_width,
                            16.0,
                            if is_def { t.accent } else { pill_bg(theme) },
                        )
                        .with_border(if is_def { t.accent } else { t.border }, 1.0)
                        .with_z_layer(Z_MODAL);
                        hit_rects.push(star_q.to_layout_rect());
                        scene.push_quad(star_q);
                        scene.push_text(SceneText {
                            id: format!("{star_id}_txt"),
                            x: cx + 4.0,
                            y: cy + 4.0,
                            width: star_width,
                            height: 16.0,
                            text: if show_shortcut { "★ ⌘N" } else { "★" }.into(),
                            font_size: 8.5,
                            bold: true,
                            color: if is_def { t.bg } else { t.muted },
                            align: TextAlign::Center,
                            z_layer: Z_MODAL,
                        });

                        let del_x = cx + card_w - 22.0;
                        let max_edit_w = (del_x - 3.0 - (cx + 4.0 + star_width + 2.0)).max(16.0);
                        let edit_w =
                            (if card_w >= 136.0 { 34.0_f64 } else { 24.0_f64 }).min(max_edit_w);
                        let edit_x = (del_x - 3.0 - edit_w).max(cx + 4.0 + star_width + 2.0);
                        let edit_id = format!("session_picker_edit_{}", preset.id);
                        let edit_q = SceneQuad::new(
                            &edit_id,
                            "modal_action",
                            edit_x,
                            cy + 4.0,
                            edit_w,
                            16.0,
                            pill_bg(theme),
                        )
                        .with_border(t.border, 1.0)
                        .with_z_layer(Z_MODAL);
                        hit_rects.push(edit_q.to_layout_rect());
                        scene.push_quad(edit_q);
                        scene.push_text(SceneText {
                            id: format!("{edit_id}_txt"),
                            x: edit_x,
                            y: cy + 4.0,
                            width: edit_w,
                            height: 16.0,
                            text: "Edit".into(),
                            font_size: if card_w < 136.0 { 7.5 } else { 8.5 },
                            bold: true,
                            color: t.text,
                            align: TextAlign::Center,
                            z_layer: Z_MODAL,
                        });

                        let del_id = format!("session_picker_custom_del_{}", preset.id);
                        let del_q = SceneQuad::new(
                            &del_id,
                            "modal_action",
                            del_x,
                            cy + 4.0,
                            18.0,
                            16.0,
                            pill_bg(theme),
                        )
                        .with_border(t.border, 1.0)
                        .with_z_layer(Z_MODAL);
                        hit_rects.push(del_q.to_layout_rect());
                        scene.push_quad(del_q);
                        scene.push_text(SceneText {
                            id: format!("{del_id}_txt"),
                            x: del_x,
                            y: cy + 4.0,
                            width: 18.0,
                            height: 16.0,
                            text: "×".into(),
                            font_size: 9.0,
                            bold: true,
                            color: t.muted,
                            align: TextAlign::Center,
                            z_layer: Z_MODAL,
                        });
                    }
                    global_idx += 1;
                }
                let custom_rows = self.custom_session_presets.len().div_ceil(cols);
                cur_y += (custom_rows as f64) * (card_h + gap) + 4.0;
            } else {
                global_idx += self.custom_session_presets.len();
            }

            let local_count = LIVE_SESSION_TEMPLATES.len();
            if !custom_agents.is_empty() && cur_y + 20.0 <= max_modal_y {
                scene.push_text(SceneText {
                    id: "session_picker_agents_lbl".into(),
                    x: mx + 14.0,
                    y: cur_y,
                    width: 220.0,
                    height: 16.0,
                    text: "AGENTS".into(),
                    font_size: 9.5,
                    bold: true,
                    color: t.accent,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                scene.push_text(SceneText {
                    id: "session_picker_agents_cnt".into(),
                    x: mx + modal_w - 114.0,
                    y: cur_y,
                    width: 100.0,
                    height: 16.0,
                    text: format!("{} AGENTS", custom_agents.len()),
                    font_size: 9.5,
                    bold: true,
                    color: t.muted,
                    align: TextAlign::Right,
                    z_layer: Z_MODAL,
                });
                cur_y += 20.0;
                for (ai, agent) in custom_agents.iter().enumerate() {
                    let cx = grid_x + ((ai % cols) as f64) * (card_w + gap);
                    let cy = cur_y + ((ai / cols) as f64) * (card_h + gap);
                    let is_def = active_default == agent.id;
                    if cy + card_h <= max_modal_y {
                        let sub = agent
                            .command
                            .as_deref()
                            .map(|cmd| format!("{} · {cmd}", agent.effective_monogram()))
                            .unwrap_or_else(|| agent.effective_monogram());
                        push_live_card(
                            scene,
                            hit_rects,
                            format!("session_picker_agent_{}", agent.id),
                            cx,
                            cy,
                            global_idx == selected,
                            is_def,
                            PxIcon::from_preset_icon_slug(agent.icon.as_deref()),
                            t.accent,
                            agent.effective_short_label().to_owned(),
                            sub,
                        );
                        let show_shortcut = is_def && card_w >= 144.0;
                        let star_width = if show_shortcut { 34.0 } else { 18.0 };
                        let star_id = format!("session_picker_default_agent_{}", agent.id);
                        let star_q = SceneQuad::new(
                            &star_id,
                            "modal_action",
                            cx + 4.0,
                            cy + 4.0,
                            star_width,
                            16.0,
                            if is_def { t.accent } else { pill_bg(theme) },
                        )
                        .with_border(if is_def { t.accent } else { t.border }, 1.0)
                        .with_z_layer(Z_MODAL);
                        hit_rects.push(star_q.to_layout_rect());
                        scene.push_quad(star_q);
                        scene.push_text(SceneText {
                            id: format!("{star_id}_txt"),
                            x: cx + 4.0,
                            y: cy + 4.0,
                            width: star_width,
                            height: 16.0,
                            text: if show_shortcut { "★ ⌘N" } else { "★" }.into(),
                            font_size: 8.5,
                            bold: true,
                            color: if is_def { t.bg } else { t.muted },
                            align: TextAlign::Center,
                            z_layer: Z_MODAL,
                        });
                    }
                    global_idx += 1;
                }
                let agent_rows = custom_agents.len().div_ceil(cols);
                cur_y += (agent_rows as f64) * (card_h + gap) + 4.0;
            } else {
                global_idx += custom_agents.len();
            }

            scene.push_text(SceneText {
                id: "session_picker_sec_lbl".into(),
                x: mx + 14.0,
                y: cur_y,
                width: 220.0,
                height: 16.0,
                text: "BUILT-IN SESSION".into(),
                font_size: 9.5,
                bold: true,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            scene.push_text(SceneText {
                id: "session_picker_sec_cnt".into(),
                x: mx + modal_w - 114.0,
                y: cur_y,
                width: 100.0,
                height: 16.0,
                text: format!("{local_count} SLOT"),
                font_size: 9.5,
                bold: true,
                color: t.muted,
                align: TextAlign::Right,
                z_layer: Z_MODAL,
            });
            cur_y += 20.0;

            for (li, tpl) in LIVE_SESSION_TEMPLATES.iter().enumerate() {
                let cx = grid_x + ((li % cols) as f64) * (card_w + gap);
                let cy = cur_y + ((li / cols) as f64) * (card_h + gap);
                let is_def = tpl.id == "live-local-cwd" && active_default == "shell";
                if cy + card_h <= max_modal_y {
                    push_live_card(
                        scene,
                        hit_rects,
                        format!("session_picker_core_{}", tpl.id),
                        cx,
                        cy,
                        global_idx == selected,
                        is_def,
                        tpl.icon,
                        t.text,
                        tpl.name.to_owned(),
                        local_subtitles[li].clone(),
                    );
                    if tpl.id == "live-local-cwd" {
                        let show_shortcut = is_def && card_w >= 144.0;
                        let star_width = if show_shortcut { 34.0 } else { 18.0 };
                        let star_id = "session_picker_default_shell";
                        let star_q = SceneQuad::new(
                            star_id,
                            "modal_action",
                            cx + 4.0,
                            cy + 4.0,
                            star_width,
                            16.0,
                            if is_def { t.accent } else { pill_bg(theme) },
                        )
                        .with_border(if is_def { t.accent } else { t.border }, 1.0)
                        .with_z_layer(Z_MODAL);
                        hit_rects.push(star_q.to_layout_rect());
                        scene.push_quad(star_q);
                        scene.push_text(SceneText {
                            id: format!("{star_id}_txt"),
                            x: cx + 4.0,
                            y: cy + 4.0,
                            width: star_width,
                            height: 16.0,
                            text: if show_shortcut { "★ ⌘N" } else { "★" }.into(),
                            font_size: 8.5,
                            bold: true,
                            color: if is_def { t.bg } else { t.muted },
                            align: TextAlign::Center,
                            z_layer: Z_MODAL,
                        });
                    }
                }
                global_idx += 1;
            }
            let local_rows = local_count.div_ceil(cols);
            cur_y += (local_rows as f64) * (card_h + gap) + 4.0;

            if !self.live_remote_hosts.is_empty() && cur_y + 20.0 <= max_modal_y {
                scene.push_text(SceneText {
                    id: "session_picker_hosts_lbl".into(),
                    x: mx + 14.0,
                    y: cur_y,
                    width: 220.0,
                    height: 16.0,
                    text: "SSH / SSM HOSTS".into(),
                    font_size: 9.5,
                    bold: true,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                scene.push_text(SceneText {
                    id: "session_picker_hosts_cnt".into(),
                    x: mx + modal_w - 114.0,
                    y: cur_y,
                    width: 100.0,
                    height: 16.0,
                    text: format!("{} HOSTS", self.live_remote_hosts.len()),
                    font_size: 9.5,
                    bold: true,
                    color: t.muted,
                    align: TextAlign::Right,
                    z_layer: Z_MODAL,
                });
                cur_y += 20.0;
                for (hi, host) in self.live_remote_hosts.iter().enumerate() {
                    let cx = grid_x + ((hi % cols) as f64) * (card_w + gap);
                    let cy = cur_y + ((hi / cols) as f64) * (card_h + gap);
                    if cy + card_h <= max_modal_y {
                        let tr_label = host.transport.to_ascii_uppercase();
                        let target_sub = host.target.as_deref().unwrap_or(host.host_id.as_str());
                        push_live_card(
                            scene,
                            hit_rects,
                            format!("session_picker_core_live-host-{}", host.host_id),
                            cx,
                            cy,
                            global_idx == selected,
                            false,
                            PxIcon::Terminal,
                            t.ok,
                            host.host_id.clone(),
                            format!("{tr_label} · {target_sub}"),
                        );
                    }
                    global_idx += 1;
                }
                let host_rows = self.live_remote_hosts.len().div_ceil(cols);
                cur_y += (host_rows as f64) * (card_h + gap) + 4.0;
            } else {
                global_idx += self.live_remote_hosts.len();
            }

            if !print_entries.is_empty() && cur_y + 20.0 + card_h <= max_modal_y {
                scene.push_text(SceneText {
                    id: "session_picker_prints_lbl".into(),
                    x: mx + 14.0,
                    y: cur_y,
                    width: 220.0,
                    height: 16.0,
                    text: "PRINTERS".into(),
                    font_size: 9.5,
                    bold: true,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                scene.push_text(SceneText {
                    id: "session_picker_prints_cnt".into(),
                    x: mx + modal_w - 114.0,
                    y: cur_y,
                    width: 100.0,
                    height: 16.0,
                    text: format!("{} PRINTERS", print_entries.len()),
                    font_size: 9.5,
                    bold: true,
                    color: t.muted,
                    align: TextAlign::Right,
                    z_layer: Z_MODAL,
                });
                cur_y += 20.0;
                for (pri, &(device_id, device_name, state)) in print_entries.iter().enumerate() {
                    let cx = grid_x + ((pri % cols) as f64) * (card_w + gap);
                    let cy = cur_y + ((pri / cols) as f64) * (card_h + gap);
                    if cy + card_h <= max_modal_y {
                        push_live_card(
                            scene,
                            hit_rects,
                            format!("session_picker_core_live-print-{device_id}"),
                            cx,
                            cy,
                            global_idx == selected,
                            false,
                            PxIcon::Print,
                            t.accent,
                            device_name.to_owned(),
                            format!("{state} · {device_id}"),
                        );
                    }
                    global_idx += 1;
                }
                let print_rows = print_entries.len().div_ceil(cols);
                cur_y += (print_rows as f64) * (card_h + gap) + 4.0;
            } else {
                global_idx += print_entries.len();
            }

            if !self.live_plugin_slots.is_empty() && cur_y + 20.0 <= max_modal_y {
                scene.push_text(SceneText {
                    id: "session_picker_plugins_lbl".into(),
                    x: mx + 14.0,
                    y: cur_y,
                    width: 220.0,
                    height: 16.0,
                    text: "PLUGIN SLOTS".into(),
                    font_size: 9.5,
                    bold: true,
                    color: t.muted,
                    align: TextAlign::Left,
                    z_layer: Z_MODAL,
                });
                scene.push_text(SceneText {
                    id: "session_picker_plugins_cnt".into(),
                    x: mx + modal_w - 114.0,
                    y: cur_y,
                    width: 100.0,
                    height: 16.0,
                    text: format!("{} PLUGINS", self.live_plugin_slots.len()),
                    font_size: 9.5,
                    bold: true,
                    color: t.muted,
                    align: TextAlign::Right,
                    z_layer: Z_MODAL,
                });
                cur_y += 20.0;
                for (pi, plugin) in self.live_plugin_slots.iter().enumerate() {
                    let cx = grid_x + ((pi % cols) as f64) * (card_w + gap);
                    let cy = cur_y + ((pi / cols) as f64) * (card_h + gap);
                    if cy + card_h <= max_modal_y {
                        let state_lbl = if plugin.running { "running" } else { "stopped" };
                        let icon = if plugin.icon_key.as_deref() == Some("print")
                            || plugin.surface_kind.as_deref() == Some("print")
                        {
                            PxIcon::Print
                        } else {
                            PxIcon::Gear
                        };
                        push_live_card(
                            scene,
                            hit_rects,
                            format!("session_picker_core_live-plugin-{}", plugin.service_id),
                            cx,
                            cy,
                            global_idx == selected,
                            false,
                            icon,
                            t.text,
                            plugin.display_name.clone(),
                            format!("{} · {state_lbl}", plugin.service_id),
                        );
                    }
                    global_idx += 1;
                }
            }
        } else {
            let sec_y = name_box_rect.bottom() + 10.0;
            scene.push_text(SceneText {
                id: "session_picker_sec_lbl".into(),
                x: mx + 14.0,
                y: sec_y,
                width: 180.0,
                height: 16.0,
                text: "CORE V2 SESSIONS".into(),
                font_size: 9.5,
                bold: true,
                color: t.muted,
                align: TextAlign::Left,
                z_layer: Z_MODAL,
            });
            scene.push_text(SceneText {
                id: "session_picker_sec_cnt".into(),
                x: mx + modal_w - 114.0,
                y: sec_y,
                width: 100.0,
                height: 16.0,
                text: "6 BUILT-IN".into(),
                font_size: 9.5,
                bold: true,
                color: t.muted,
                align: TextAlign::Right,
                z_layer: Z_MODAL,
            });

            let grid_y = sec_y + 22.0;
            let card_h = 82.0;
            let selected = self.session_picker_idx % CORE_V2_SESSIONS.len();

            for (idx, tpl) in CORE_V2_SESSIONS.iter().enumerate() {
                let col = idx % cols;
                let row = idx / cols;
                let cx = grid_x + (col as f64) * (card_w + gap);
                let cy = grid_y + (row as f64) * (card_h + gap);
                let is_active = idx == selected;
                let card_id = format!("session_picker_core_{}", tpl.id);
                let bg = if is_active {
                    ColorRgba::rgba(255, 255, 255, 16)
                } else if is_light_theme(theme) {
                    t.panel_2
                } else {
                    ColorRgba::rgba(0, 0, 0, 72)
                };
                let card = SceneQuad::new(&card_id, "modal_item", cx, cy, card_w, card_h, bg)
                    .with_border(if is_active { t.accent } else { t.border }, 2.0)
                    .with_z_layer(Z_MODAL);
                hit_rects.push(card.to_layout_rect());
                scene.push_quad(card);

                push_px_icon_themed(
                    scene,
                    theme.chrome_style,
                    &format!("{card_id}_icon"),
                    tpl.icon,
                    Rect::new(cx + (card_w - 20.0) * 0.5, cy + 12.0, 20.0, 20.0),
                    Some(if is_active { t.accent } else { t.text }),
                    Z_MODAL,
                );
                scene.push_text(SceneText {
                    id: format!("{card_id}_name"),
                    x: cx + 4.0,
                    y: cy + 38.0,
                    width: card_w - 8.0,
                    height: 16.0,
                    text: tpl.name.to_owned(),
                    font_size: 10.5,
                    bold: true,
                    color: t.text,
                    align: TextAlign::Center,
                    z_layer: Z_MODAL,
                });
                scene.push_text(SceneText {
                    id: format!("{card_id}_sub"),
                    x: cx + 4.0,
                    y: cy + 56.0,
                    width: card_w - 8.0,
                    height: 14.0,
                    text: format!("{} · {}", tpl.host, tpl.agent_type),
                    font_size: 8.5,
                    bold: false,
                    color: t.muted,
                    align: TextAlign::Center,
                    z_layer: Z_MODAL,
                });
            }
        }

        if is_pixel {
            biome_art::append_modal_ornaments(
                scene,
                theme.biome_art(),
                modal_rect,
                now_ms,
                self.reduce_motion(),
            );
        }
    }

    fn append_buddy_customizer_modal(
        &self,
        viewport_w: f64,
        viewport_h: f64,
        theme: &ResolvedTheme,
        now_ms: u64,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let t = &theme.tokens;
        let (title_text, active_buddy_id, active_hat, active_acc) =
            self.current_buddy_picker_state();
        let spec = self
            .pack_store
            .buddies()
            .entry_meta(&active_buddy_id)
            .unwrap_or_else(|| BuddyEntryMeta {
                id: ALL_BUDDIES[1].id.to_owned(),
                title: ALL_BUDDIES[1].title.to_owned(),
                tagline: ALL_BUDDIES[1].tagline.to_owned(),
            });

        let modal_w = (viewport_w * 0.92).clamp(280.0, 456.0).min(viewport_w);
        let grid_rows = match self.buddy_picker_tab {
            BuddyPickerTab::Buddy => 4usize,
            BuddyPickerTab::Hat => 4usize,       // 13 hats -> 4x4
            BuddyPickerTab::Accessory => 3usize, // 12 accessories -> 4x3
        };
        let tile_h = match self.buddy_picker_tab {
            BuddyPickerTab::Buddy => 72.0,
            BuddyPickerTab::Hat => 56.0,
            BuddyPickerTab::Accessory => 58.0,
        };
        let grid_gap = 6.0;
        let grid_h = (grid_rows as f64) * tile_h + ((grid_rows - 1) as f64) * grid_gap + 22.0;
        let desired_h = 38.0 + 82.0 + 30.0 + 28.0 + 30.0 + grid_h + 4.0;
        let my = (viewport_h * 0.08).floor().clamp(12.0, 72.0);
        let modal_h = desired_h.min((viewport_h - my - 16.0).max(240.0));
        let mx = ((viewport_w - modal_w) * 0.5).floor();
        let modal_rect = Rect::new(mx, my, modal_w, modal_h);

        scene.push_quad(
            SceneQuad::new(
                "buddy_picker_scrim",
                "scrim",
                0.0,
                0.0,
                viewport_w,
                viewport_h,
                modal_scrim_color(theme),
            )
            .with_z_layer(Z_MODAL_SCRIM),
        );

        let mut modal = SceneQuad::v16_modal_frame(
            "buddy_picker",
            modal_rect,
            t.panel,
            t.accent,
            &theme.palette_id,
            true,
        );
        modal.kind = "overlay".to_owned();
        hit_rects.push(modal.to_layout_rect());
        scene.push_quad(modal);

        // Header: PxIcon::Buddy + "CUSTOMIZE <SESSION>" + 26x26 PxIcon::Close
        let hdr_h = 38.0;
        scene.push_quad(
            SceneQuad::new(
                "buddy_picker_hdr",
                "decoration",
                mx + 2.0,
                my + 2.0,
                modal_w - 4.0,
                hdr_h,
                t.panel_2,
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "buddy_picker_hdr_rule",
                "decoration",
                mx + 2.0,
                my + hdr_h + 1.0,
                modal_w - 4.0,
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "buddy_picker_hdr_icon",
            PxIcon::Buddy,
            Rect::new(mx + 14.0, my + 15.0, 12.0, 12.0),
            Some(t.accent),
            Z_MODAL,
        );
        scene.push_text(SceneText {
            id: "buddy_picker_title".into(),
            x: mx + 32.0,
            y: my + 11.0,
            width: (modal_w - 76.0).max(40.0),
            height: 20.0,
            text: title_text,
            font_size: 11.0,
            bold: true,
            color: t.accent,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        let close_x = mx + modal_w - 36.0;
        let close_y = my + 8.0;
        let close = SceneQuad::new(
            "buddy_picker_close",
            "modal_close",
            close_x,
            close_y,
            26.0,
            26.0,
            pill_bg(theme),
        )
        .with_border(t.border, 2.0)
        .with_z_layer(Z_MODAL);
        hit_rects.push(close.to_layout_rect());
        scene.push_quad(close);
        push_px_icon_themed(
            scene,
            theme.chrome_style,
            "buddy_picker_close_icon",
            PxIcon::Close,
            Rect::new(close_x + 8.0, close_y + 8.0, 10.0, 10.0),
            Some(t.muted),
            Z_MODAL,
        );

        // 82px Spotlight Dressing Room Stage
        let stage_y = my + hdr_h + 3.0;
        let stage_h = 82.0;
        let stage_rect = Rect::new(mx + 2.0, stage_y, modal_w - 4.0, stage_h);
        biome_art::append_dressing_room_scene(scene, theme.biome_art(), stage_rect, Z_MODAL);
        scene.push_quad(
            SceneQuad::new(
                "buddy_stage_rule",
                "decoration",
                stage_rect.x,
                stage_rect.bottom() - 2.0,
                stage_rect.width,
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL + 1),
        );

        let preview_pose = match self.helper_named_anim.as_ref().map(|(a, _)| a.as_str()) {
            Some("coffee_sip") => BuddyPose::Snoozing,
            _ => BuddyPose::Waving,
        };
        let preview_badge = match preview_pose {
            BuddyPose::Snoozing => BuddyBadge::SleepZz,
            _ => BuddyBadge::AlertBang,
        };
        let preview_anim = OrganicAnim::new(preview_pose.frame_duration_ms().saturating_mul(8), 10);
        let preview_seed = derive_anim_seed(scene.anim_seed, "buddy_customizer_preview");
        let col = preview_anim.step(now_ms, preview_seed, 8, self.reduce_motion()) as u32;
        let resolved_hat = resolve_habitat_hat_with_art(
            active_hat,
            &theme.palette_id,
            theme.biome_art(),
            self.mux_buddy_gear(),
        );
        self.pack_store.buddies().push_buddy_composite(
            scene,
            "buddy_picker_spotlight_sprite",
            &spec.id,
            (preview_pose, col),
            Rect::new(
                stage_rect.x + (stage_rect.width - 40.0) * 0.5,
                stage_rect.bottom() - 16.0 - 40.0,
                40.0,
                40.0,
            ),
            BuddyStyle {
                flip_x: false,
                hat: resolved_hat,
                accessory: active_acc,
                badge: preview_badge,
                biome_id: &theme.palette_id,
                z_layer: Z_MODAL + 1,
            },
        );
        if let Some((ref anim_name, _)) = self.helper_named_anim {
            let lbl = format!("anim: {anim_name}");
            let pw = ((lbl.len() as f64) * 5.6 + 14.0).clamp(72.0, 140.0);
            let px = stage_rect.x + (stage_rect.width - pw) * 0.5;
            scene.push_quad(
                SceneQuad::new(
                    "buddy_stage_anim_pill",
                    "decoration",
                    px,
                    stage_rect.y + 6.0,
                    pw,
                    16.0,
                    t.panel_2,
                )
                .with_border(t.accent, 1.0)
                .with_z_layer(Z_MODAL + 1),
            );
            scene.push_text(SceneText {
                id: "buddy_stage_anim_txt".into(),
                x: px,
                y: stage_rect.y + 7.0,
                width: pw,
                height: 14.0,
                text: lbl,
                font_size: 8.5,
                bold: true,
                color: t.accent,
                align: TextAlign::Center,
                z_layer: Z_MODAL + 1,
            });
        }

        // 3 biome-styled Minecraft hearts along the bottom of the spotlight stage + simplified pet button.
        let ambient = self.left_rail.habitat().ambient();
        if ambient.sleeping {
            let sx = stage_rect.x + 8.0;
            let sy = stage_rect.y + 8.0;
            scene.push_quad(
                SceneQuad::new(
                    "buddy_sleep_pill",
                    "decoration",
                    sx,
                    sy,
                    38.0,
                    18.0,
                    ColorRgba::rgba(11, 13, 18, 212),
                )
                .with_border(t.border, 1.0)
                .with_z_layer(Z_MODAL + 1),
            );
            scene.push_text(SceneText {
                id: "buddy_sleep_txt".into(),
                x: sx + 2.0,
                y: sy + 2.0,
                width: 34.0,
                height: 14.0,
                text: "ZZZ".to_owned(),
                font_size: 8.0,
                bold: true,
                color: t.muted,
                align: TextAlign::Center,
                z_layer: Z_MODAL + 1,
            });
        }

        let picker_hearts_rect = biome_art::append_habitat_hearts(
            scene,
            theme.biome_art(),
            "buddy_picker_heart",
            stage_rect,
            self.left_rail.habitat().hearts(),
            t.accent,
            t.border,
            self.reduce_motion(),
            Z_MODAL + 1,
        );
        hit_rects.push(LayoutRect {
            id: "buddy_picker_hearts".to_owned(),
            x: picker_hearts_rect.x,
            y: picker_hearts_rect.y,
            width: picker_hearts_rect.width,
            height: picker_hearts_rect.height,
            kind: Some("modal_action".to_owned()),
            extra: serde_json::Map::new(),
        });

        let care_bw = 54.0;
        let care_bh = 18.0;
        let care_x = stage_rect.right() - care_bw - 8.0;
        let care_y = stage_rect.y + 8.0;
        let pet_btn = SceneQuad::new(
            "buddy_care_pet",
            "modal_action",
            care_x,
            care_y,
            care_bw,
            care_bh,
            ColorRgba::rgba(11, 13, 18, 204),
        )
        .with_border(t.border, 1.0)
        .with_z_layer(Z_MODAL + 1);
        hit_rects.push(pet_btn.to_layout_rect());
        scene.push_quad(pet_btn);
        scene.push_text(SceneText {
            id: "buddy_care_pet_txt".into(),
            x: care_x,
            y: care_y + 2.0,
            width: care_bw,
            height: 14.0,
            text: "pet".to_owned(),
            font_size: 8.0,
            bold: true,
            color: t.text,
            align: TextAlign::Center,
            z_layer: Z_MODAL + 1,
        });

        // Persona Row: slug + [TITLE] badge + tagline
        let persona_y = stage_rect.bottom();
        let persona_h = 30.0;
        scene.push_quad(
            SceneQuad::new(
                "buddy_persona_row",
                "decoration",
                mx + 2.0,
                persona_y,
                modal_w - 4.0,
                persona_h,
                ColorRgba::rgba(0, 0, 0, 88),
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "buddy_persona_rule",
                "decoration",
                mx + 2.0,
                persona_y + persona_h - 2.0,
                modal_w - 4.0,
                2.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        let slug_w = ((spec.id.len() as f64) * 6.8 + 6.0).clamp(32.0, 64.0);
        scene.push_text(SceneText {
            id: "buddy_persona_slug".into(),
            x: mx + 12.0,
            y: persona_y + 7.0,
            width: slug_w,
            height: 16.0,
            text: spec.id.to_owned(),
            font_size: 10.5,
            bold: true,
            color: t.text,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        let trait_txt = format!("[{}]", spec.title.to_ascii_uppercase());
        let trait_w = ((trait_txt.len() as f64) * 5.6 + 10.0).clamp(64.0, 118.0);
        let trait_x = mx + 14.0 + slug_w;
        scene.push_quad(
            SceneQuad::new(
                "buddy_persona_trait_box",
                "decoration",
                trait_x,
                persona_y + 6.0,
                trait_w,
                17.0,
                ColorRgba::rgba(0, 0, 0, 96),
            )
            .with_border(t.accent, 1.0)
            .with_z_layer(Z_MODAL),
        );
        scene.push_text(SceneText {
            id: "buddy_persona_trait".into(),
            x: trait_x,
            y: persona_y + 8.0,
            width: trait_w,
            height: 14.0,
            text: trait_txt,
            font_size: 8.5,
            bold: true,
            color: t.accent,
            align: TextAlign::Center,
            z_layer: Z_MODAL,
        });
        let tag_x = trait_x + trait_w + 8.0;
        scene.push_text(SceneText {
            id: "buddy_persona_tagline".into(),
            x: tag_x,
            y: persona_y + 7.0,
            width: (mx + modal_w - 10.0 - tag_x).max(40.0),
            height: 16.0,
            text: spec.tagline.to_owned(),
            font_size: 9.5,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });

        // BuddyBrain row + celebrate / coffee_sip buttons
        let brain_y = persona_y + persona_h;
        let brain_h = 28.0;
        scene.push_quad(
            SceneQuad::new(
                "buddy_brain_row",
                "decoration",
                mx + 2.0,
                brain_y,
                modal_w - 4.0,
                brain_h,
                ColorRgba::rgba(0, 0, 0, 52),
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_quad(
            SceneQuad::new(
                "buddy_brain_rule",
                "decoration",
                mx + 2.0,
                brain_y + brain_h - 1.0,
                modal_w - 4.0,
                1.0,
                t.border,
            )
            .with_z_layer(Z_MODAL),
        );
        scene.push_text(SceneText {
            id: "buddy_brain_lbl".into(),
            x: mx + 12.0,
            y: brain_y + 6.0,
            width: 72.0,
            height: 16.0,
            text: "BuddyBrain:".into(),
            font_size: 9.5,
            bold: false,
            color: t.muted,
            align: TextAlign::Left,
            z_layer: Z_MODAL,
        });
        let (brain_upper, _) = self.current_helper_brain_label();
        let bpill_w = ((brain_upper.len() as f64) * 5.4 + 14.0).clamp(64.0, 152.0);
        let bpill_border = if brain_upper.contains("FALLBACK") {
            t.warn
        } else if brain_upper.contains("METAL") {
            t.ok
        } else {
            t.border
        };
        let bpill = SceneQuad::new(
            "buddy_brain_val_pill",
            "modal_action",
            mx + 86.0,
            brain_y + 5.0,
            bpill_w,
            18.0,
            ColorRgba::rgba(0, 0, 0, 96),
        )
        .with_border(bpill_border, 1.0)
        .with_z_layer(Z_MODAL);
        hit_rects.push(bpill.to_layout_rect());
        scene.push_quad(bpill);
        scene.push_text(SceneText {
            id: "buddy_brain_val".into(),
            x: mx + 86.0,
            y: brain_y + 7.0,
            width: bpill_w,
            height: 14.0,
            text: brain_upper,
            font_size: 8.5,
            bold: true,
            color: t.text,
            align: TextAlign::Center,
            z_layer: Z_MODAL,
        });

        let mut anim_rx = mx + modal_w - 10.0;
        for (bid, label) in [
            ("buddy_anim_coffee_sip", "coffee_sip"),
            ("buddy_anim_celebrate", "celebrate"),
        ] {
            let bw = ((label.len() as f64) * 5.8 + 14.0).max(62.0);
            anim_rx -= bw;
            let is_on = self
                .helper_named_anim
                .as_ref()
                .is_some_and(|(a, _)| a == label);
            let btn = SceneQuad::new(
                bid,
                "modal_action",
                anim_rx,
                brain_y + 4.0,
                bw,
                20.0,
                if is_on {
                    t.accent
                } else {
                    ColorRgba::rgba(0, 0, 0, 88)
                },
            )
            .with_border(if is_on { t.accent } else { t.border }, 1.0)
            .with_z_layer(Z_MODAL);
            hit_rects.push(btn.to_layout_rect());
            scene.push_quad(btn);
            scene.push_text(SceneText {
                id: format!("{bid}_txt"),
                x: anim_rx,
                y: brain_y + 7.0,
                width: bw,
                height: 14.0,
                text: label.to_owned(),
                font_size: 8.5,
                bold: true,
                color: if is_on {
                    contrast_on_accent(theme)
                } else {
                    t.text
                },
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
            anim_rx -= 5.0;
        }

        // 3-column BUDDY | HAT | ACCESSORY tab strip
        let tab_y = brain_y + brain_h;
        let tab_h = 30.0;
        let tab_w = (modal_w - 4.0) / 3.0;
        let tabs = [
            (BuddyPickerTab::Buddy, "buddy_tab_buddy", "BUDDY"),
            (BuddyPickerTab::Hat, "buddy_tab_hat", "HAT"),
            (
                BuddyPickerTab::Accessory,
                "buddy_tab_accessory",
                "ACCESSORY",
            ),
        ];
        for (i, (tab, tid, label)) in tabs.into_iter().enumerate() {
            let tx = mx + 2.0 + (i as f64) * tab_w;
            let is_active = self.buddy_picker_tab == tab;
            let tq = SceneQuad::new(
                tid,
                "modal_tab",
                tx,
                tab_y,
                tab_w,
                tab_h,
                if is_active {
                    ColorRgba::rgba(255, 255, 255, 22)
                } else {
                    ColorRgba::rgba(0, 0, 0, 48)
                },
            )
            .with_z_layer(Z_MODAL);
            hit_rects.push(tq.to_layout_rect());
            scene.push_quad(tq);
            if i > 0 {
                scene.push_quad(
                    SceneQuad::new(
                        format!("{tid}_div"),
                        "decoration",
                        tx,
                        tab_y,
                        1.0,
                        tab_h,
                        t.border,
                    )
                    .with_z_layer(Z_MODAL),
                );
            }
            scene.push_quad(
                SceneQuad::new(
                    format!("{tid}_underline"),
                    "decoration",
                    tx,
                    tab_y + tab_h - 2.0,
                    tab_w,
                    2.0,
                    if is_active { t.accent } else { t.border },
                )
                .with_z_layer(Z_MODAL),
            );
            scene.push_text(SceneText {
                id: format!("{tid}_txt"),
                x: tx,
                y: tab_y + 8.0,
                width: tab_w,
                height: 16.0,
                text: label.to_owned(),
                font_size: 10.5,
                bold: true,
                color: if is_active { t.accent } else { t.muted },
                align: TextAlign::Center,
                z_layer: Z_MODAL,
            });
        }

        // 4-column grid body
        let grid_x = mx + 12.0;
        let grid_y = tab_y + tab_h + 10.0;
        let cols = 4usize;
        let cell_w = ((modal_w - 24.0 - grid_gap * ((cols - 1) as f64)) / (cols as f64)).max(56.0);
        let max_y = my + modal_h - 6.0;

        match self.buddy_picker_tab {
            BuddyPickerTab::Buddy => {
                let buddy_entries = self.pack_store.buddies().all_entries();
                for (idx, b) in buddy_entries.iter().enumerate() {
                    let cx = grid_x + ((idx % cols) as f64) * (cell_w + grid_gap);
                    let cy = grid_y + ((idx / cols) as f64) * (tile_h + grid_gap);
                    if cy + tile_h > max_y + 2.0 {
                        break;
                    }
                    let is_sel = b.id == active_buddy_id;
                    let is_focused = idx == self.buddy_picker_idx;
                    let oid = format!("buddy_opt_{}", b.id);
                    let cell = SceneQuad::new(
                        &oid,
                        "modal_item",
                        cx,
                        cy,
                        cell_w,
                        tile_h,
                        if is_sel || is_focused {
                            ColorRgba::rgba(255, 255, 255, 16)
                        } else {
                            ColorRgba::rgba(0, 0, 0, 72)
                        },
                    )
                    .with_border(
                        if is_sel {
                            t.accent
                        } else if is_focused {
                            t.warn
                        } else {
                            t.border
                        },
                        2.0,
                    )
                    .with_z_layer(Z_MODAL);
                    hit_rects.push(cell.to_layout_rect());
                    scene.push_quad(cell);
                    if is_focused {
                        append_inset_focus_ring(
                            scene,
                            "buddy_picker_focus_ring",
                            Rect::new(cx - 2.0, cy - 2.0, cell_w + 4.0, tile_h + 4.0),
                            if is_sel { t.text } else { t.accent },
                            Z_MODAL,
                        );
                    }

                    self.pack_store.buddies().push_buddy_composite(
                        scene,
                        &format!("{oid}_spr"),
                        &b.id,
                        (BuddyPose::Typing, 0),
                        Rect::new(cx + (cell_w - 32.0) * 0.5, cy + 5.0, 32.0, 32.0),
                        BuddyStyle::plain(&theme.palette_id, Z_MODAL),
                    );
                    scene.push_text(SceneText {
                        id: format!("{oid}_name"),
                        x: cx + 2.0,
                        y: cy + 39.0,
                        width: cell_w - 4.0,
                        height: 14.0,
                        text: b.id.clone(),
                        font_size: 9.5,
                        bold: true,
                        color: if is_sel { t.accent } else { t.text },
                        align: TextAlign::Center,
                        z_layer: Z_MODAL,
                    });
                    scene.push_text(SceneText {
                        id: format!("{oid}_title"),
                        x: cx + 2.0,
                        y: cy + 53.0,
                        width: cell_w - 4.0,
                        height: 12.0,
                        text: b.title.clone(),
                        font_size: 8.0,
                        bold: false,
                        color: t.muted,
                        align: TextAlign::Center,
                        z_layer: Z_MODAL,
                    });
                }
            }
            BuddyPickerTab::Hat => {
                for (idx, &hat) in BuddyHat::ALL.iter().enumerate() {
                    let cx = grid_x + ((idx % cols) as f64) * (cell_w + grid_gap);
                    let cy = grid_y + ((idx / cols) as f64) * (tile_h + grid_gap);
                    if cy + tile_h > max_y + 2.0 {
                        break;
                    }
                    let is_sel = hat == active_hat;
                    let is_focused = idx == self.buddy_picker_idx;
                    let hid = format!("buddy_hat_{}", hat.id());
                    let cell = SceneQuad::new(
                        &hid,
                        "modal_item",
                        cx,
                        cy,
                        cell_w,
                        tile_h,
                        if is_sel || is_focused {
                            ColorRgba::rgba(255, 255, 255, 16)
                        } else {
                            ColorRgba::rgba(0, 0, 0, 72)
                        },
                    )
                    .with_border(
                        if is_sel {
                            t.accent
                        } else if is_focused {
                            t.warn
                        } else {
                            t.border
                        },
                        2.0,
                    )
                    .with_z_layer(Z_MODAL);
                    hit_rects.push(cell.to_layout_rect());
                    scene.push_quad(cell);
                    if is_focused {
                        append_inset_focus_ring(
                            scene,
                            "buddy_picker_focus_ring",
                            Rect::new(cx - 2.0, cy - 2.0, cell_w + 4.0, tile_h + 4.0),
                            if is_sel { t.text } else { t.accent },
                            Z_MODAL,
                        );
                    }

                    scene.push_sprite(buddy_hat_preview_sprite(
                        &format!("{hid}_spr"),
                        hat,
                        &theme.palette_id,
                        cx + (cell_w - 28.0) * 0.5,
                        cy + 6.0,
                        28.0,
                        Z_MODAL,
                    ));
                    scene.push_text(SceneText {
                        id: format!("{hid}_lbl"),
                        x: cx + 2.0,
                        y: cy + 37.0,
                        width: cell_w - 4.0,
                        height: 14.0,
                        text: hat.label().to_owned(),
                        font_size: 8.5,
                        bold: true,
                        color: if is_sel { t.accent } else { t.text },
                        align: TextAlign::Center,
                        z_layer: Z_MODAL,
                    });
                }
            }
            BuddyPickerTab::Accessory => {
                for (idx, &acc) in BuddyAccessory::ALL.iter().enumerate() {
                    let cx = grid_x + ((idx % cols) as f64) * (cell_w + grid_gap);
                    let cy = grid_y + ((idx / cols) as f64) * (tile_h + grid_gap);
                    if cy + tile_h > max_y + 2.0 {
                        break;
                    }
                    let is_sel = acc == active_acc;
                    let is_focused = idx == self.buddy_picker_idx;
                    let aid = format!("buddy_acc_{}", acc.id());
                    let cell = SceneQuad::new(
                        &aid,
                        "modal_item",
                        cx,
                        cy,
                        cell_w,
                        tile_h,
                        if is_sel || is_focused {
                            ColorRgba::rgba(255, 255, 255, 16)
                        } else {
                            ColorRgba::rgba(0, 0, 0, 72)
                        },
                    )
                    .with_border(
                        if is_sel {
                            t.accent
                        } else if is_focused {
                            t.warn
                        } else {
                            t.border
                        },
                        2.0,
                    )
                    .with_z_layer(Z_MODAL);
                    hit_rects.push(cell.to_layout_rect());
                    scene.push_quad(cell);
                    if is_focused {
                        append_inset_focus_ring(
                            scene,
                            "buddy_picker_focus_ring",
                            Rect::new(cx - 2.0, cy - 2.0, cell_w + 4.0, tile_h + 4.0),
                            if is_sel { t.text } else { t.accent },
                            Z_MODAL,
                        );
                    }

                    scene.push_sprite(buddy_accessory_preview_sprite(
                        &format!("{aid}_spr"),
                        acc,
                        cx + (cell_w - 28.0) * 0.5,
                        cy + 6.0,
                        28.0,
                        Z_MODAL,
                    ));
                    scene.push_text(SceneText {
                        id: format!("{aid}_lbl"),
                        x: cx + 2.0,
                        y: cy + 38.0,
                        width: cell_w - 4.0,
                        height: 14.0,
                        text: acc.label().to_owned(),
                        font_size: 8.5,
                        bold: true,
                        color: if is_sel { t.accent } else { t.text },
                        align: TextAlign::Center,
                        z_layer: Z_MODAL,
                    });
                }
            }
        }

        biome_art::append_modal_ornaments(
            scene,
            theme.biome_art(),
            modal_rect,
            now_ms,
            self.reduce_motion(),
        );
    }

    /// Builds a full Variant `#16` [`RenderScene`] (biome backdrop + all Wave 2 builders + primary
    /// frame ornaments + sprites + `0xProto` texts + overgrown modals) and canonical §3.4 invariant
    /// [`LayoutRect`]s for the current state.
    pub fn build_scene(
        &mut self,
        logical_width: u32,
        logical_height: u32,
        scale: f64,
        now_ms: u64,
    ) -> Result<(RenderScene, Vec<LayoutRect>), RenderError> {
        self.last_viewport = (logical_width, logical_height);
        self.last_shell_now_ms = self.last_shell_now_ms.max(now_ms);
        self.top_bar.sync_biomes(self.pack_store.palettes());
        let reduce = self.reduce_motion();
        let _ = self.expire_keycap_flash(now_ms);
        let _ = self.poll_active_hold_delete(now_ms);
        self.monitor_wire.set_reduce_motion(reduce);
        let _ = self.monitor_wire.tick_constellation(now_ms);
        self.right_panel.reduce_motion = reduce;
        self.right_panel.speak_buddy_id = self.left_rail.habitat().helper_buddy_id().to_owned();
        self.right_panel.show_buddy_avatar = self.buddy_enabled;
        let (hab_pose, _) =
            self.left_rail
                .habitat_buddy_pose_and_col(now_ms, self.anim_boot_seed, reduce);
        let hab_badge = self.left_rail.habitat_buddy_badge();
        let (rp_pose, rp_badge) = match self.left_rail.active_session().map(|s| s.status) {
            Some(SessionStatus::Error) => (BuddyPose::Alarmed, BuddyBadge::AlarmQuestion),
            Some(SessionStatus::NeedsAttention) => (BuddyPose::Waving, BuddyBadge::AlertBang),
            _ => (hab_pose, hab_badge),
        };
        self.right_panel.buddy_pose = rp_pose;
        self.right_panel.buddy_badge = rp_badge;
        self.right_panel.buddy_quip = self
            .left_rail
            .habitat()
            .ambient()
            .quip
            .clone()
            .filter(|q| !q.trim().is_empty());
        self.right_panel.is_focused = self.focused_panel == Some(PanelFocus::RightPanel);
        self.sync_print_context_agent();
        if self.is_helper_modal_open() {
            self.queue_buddy_contextual_ensure();
        }
        self.sync_contextual_pool_activity();

        // Keep System Monitor agent context & pace gauges synced with live session telemetry
        // (explicit detail fields are already projected by `sync_active_agent_telemetry`).
        {
            let tele = *self.terminal().telemetry();
            let is_non_pty = !self.active_accepts_pty_input();
            let snap = self.monitor_wire.snapshot_mut();
            if self.live_workspace {
                if is_non_pty {
                    snap.ctx_pct = None;
                    snap.pace_5h_pct = None;
                    snap.pace_7d_pct = None;
                    snap.pace_delta_pct = None;
                    snap.has_agent_telemetry = false;
                } else {
                    snap.ctx_pct = tele.ctx_pct;
                    snap.pace_5h_pct = tele.five_h_pct;
                    snap.pace_7d_pct = tele.seven_d_pct;
                    snap.pace_delta_pct = tele.pace_delta_pct;
                    snap.has_agent_telemetry = snap.has_any_agent_telemetry();
                }
            } else {
                if let Some(c) = tele.ctx_pct {
                    snap.ctx_pct = Some(c);
                }
                if let Some(h5) = tele.five_h_pct {
                    snap.pace_5h_pct = Some(h5);
                }
                if let Some(d7) = tele.seven_d_pct {
                    snap.pace_7d_pct = Some(d7);
                }
                if let Some(pd) = tele.pace_delta_pct {
                    snap.pace_delta_pct = Some(pd);
                }
            }
            snap.ssd_used_pct = tele.ssd_pct;
            if snap.has_agent_telemetry && snap.session_label.is_empty() {
                if let Some(sess) = self.left_rail.active_session() {
                    snap.session_label = format!(
                        "{} · {}",
                        self.left_rail.effective_session_title(sess),
                        sess.agent_type
                    )
                    .to_ascii_uppercase();
                }
            }
        }

        if scale.is_finite() && scale > 0.0 {
            let eff_scale = scale.clamp(1.0, 4.0);
            if (eff_scale - self.last_scale).abs() > 1e-3 {
                self.last_scale = eff_scale;
                let metrics = measure_terminal_font_metrics(
                    &self.terminal_font_family_cache,
                    self.terminal_font_size_cache,
                    eff_scale,
                );
                self.workspace.set_cell_metrics(metrics);
            }
        }
        let theme = self.resolved_theme();
        let is_pixel = theme.is_pixel();
        let habitat_active = theme.show_habitat && self.buddy_enabled;
        let mut scene = RenderScene {
            logical_width,
            logical_height,
            scale,
            clear_color: theme.tokens.bg,
            skin: theme.skin.clone(),
            chrome_style: theme.chrome_style,
            slot_mode: theme.slot_mode,
            color_scheme: theme.color_scheme.clone(),
            frame_time_ms: now_ms,
            anim_seed: self.anim_boot_seed,
            terminal_font_family: Some(self.terminal_font_family_cache.clone()),
            glows: Vec::new(),
            quads: Vec::with_capacity(320),
            texts: Vec::with_capacity(256),
            sprites: Vec::with_capacity(64),
        };
        let mut hit_rects = Vec::with_capacity(128);

        // Layer 0 (`Z_BACKDROP`): Living pixel biome backdrop (pixel chrome ONLY).
        if is_pixel {
            biome_art::append_biome_backdrop(
                &mut scene,
                theme.biome_art(),
                f64::from(logical_width),
                f64::from(logical_height),
                now_ms,
                reduce,
            );
        }

        // Layer 1 (`Z_PANEL`): Primary Variant #16 panes (with VT damage row cache).
        self.append_primary_panes_cached(
            logical_width,
            logical_height,
            &theme,
            now_ms,
            &mut scene,
            &mut hit_rects,
        );

        // Layer 2 (`Z_CHROME_ORNAMENT`): Habitat slot + pixel biome frame ornaments.
        let buddy_gear = self.mux_buddy_gear();
        let mut habitat_has_shm_quad = false;
        if habitat_active {
            if let Some(mut desc) = self.habitat_slot.sync_frame(now_ms, true)? {
                let has_shm_quad = desc.quads.iter().any(|q| q.kind == "shm_quad");
                habitat_has_shm_quad = has_shm_quad;
                if !has_shm_quad {
                    // Ambient habitat mode (no active SHM minigame): sync `buddy_ambient_sprite`
                    // directly with `left_rail.rs`'s live roaming, hopping, flipping,
                    // 16-species `habitat_buddy_sprite` so the pet runs around & responds to
                    // clicks while keeping single-draw `buddy_ambient_sprite` parity!
                    let live_hab = scene
                        .sprites
                        .iter()
                        .find(|s| s.id == "habitat_buddy_sprite")
                        .cloned();
                    let live_shadow = scene
                        .sprites
                        .iter()
                        .find(|s| s.id == "habitat_buddy_sprite_shadow")
                        .cloned();
                    let mut ambient_buddy_rect: Option<(Rect, u8)> = None;
                    if let Some(live) = live_hab {
                        if let Some(amb) = desc
                            .sprites
                            .iter_mut()
                            .find(|s| s.id == "buddy_ambient_sprite")
                        {
                            amb.x = live.x;
                            amb.y = live.y;
                            amb.width = live.width;
                            amb.height = live.height;
                            amb.flip_x = live.flip_x;
                            amb.tex_w = live.tex_w;
                            amb.tex_h = live.tex_h;
                            amb.rgba_pixels = live.rgba_pixels;
                            let amb_z = amb.z_layer;
                            ambient_buddy_rect =
                                Some((Rect::new(amb.x, amb.y, amb.width, amb.height), amb_z));
                            scene.sprites.retain(|s| {
                                s.id != "habitat_buddy_sprite"
                                    && !s.id.starts_with("habitat_buddy_sprite_")
                            });
                            if let Some(glow) = scene
                                .glows
                                .iter_mut()
                                .find(|g| g.id == "habitat_buddy_sprite_rim_glow")
                            {
                                glow.z_layer = amb_z;
                            }
                            if let Some(mut shadow) = live_shadow {
                                shadow.z_layer = amb_z;
                                scene.sprites.push(shadow);
                            }
                        }
                    }
                    scene.quads.extend(desc.quads);
                    scene.sprites.extend(desc.sprites);
                    if let Some((ambient_rect, ambient_z)) = ambient_buddy_rect {
                        let hab = self.left_rail.habitat();
                        let has_alert = hab.is_alert
                            || self.left_rail.sessions().iter().any(|s| {
                                s.status == SessionStatus::NeedsAttention || s.is_disconnected()
                            });
                        let hab_pose_frame = self.left_rail.habitat_buddy_pose_and_col(
                            now_ms,
                            scene.anim_seed,
                            reduce,
                        );
                        self.pack_store.buddies().push_buddy_overlays(
                            &mut scene,
                            "habitat_buddy_sprite",
                            hab_pose_frame,
                            ambient_rect,
                            BuddyStyle {
                                flip_x: !hab.facing_right,
                                hat: hab.effective_hat_with_gear_and_art(
                                    &theme.palette_id,
                                    theme.biome_art(),
                                    buddy_gear,
                                ),
                                accessory: hab.accessory,
                                badge: if has_alert {
                                    BuddyBadge::AlertBang
                                } else {
                                    BuddyBadge::None
                                },
                                biome_id: &theme.palette_id,
                                z_layer: ambient_z,
                            },
                        );
                    }
                } else {
                    let replaces_buddy = has_shm_quad || !desc.sprites.is_empty();
                    if replaces_buddy {
                        scene.sprites.retain(|s| {
                            s.id != "habitat_buddy_sprite"
                                && !s.id.starts_with("habitat_buddy_sprite_")
                        });
                    }
                    scene.quads.extend(desc.quads);
                    scene.sprites.extend(desc.sprites);
                }
            }
        }
        self.habitat_has_shm_quad = habitat_has_shm_quad;
        if is_pixel {
            let layout =
                compute_v16_layout(logical_width, logical_height, self.right_panel.is_open);
            let [tx, ty, tw, th] = layout.top_bar;
            let [lx, ly, lw, lh] = layout.left_rail;
            let [cx, cy, cw, ch] = layout.terminal;
            let main_term = main_frame_rect(Rect::new(cx, cy, cw, ch));
            let right_rect = layout
                .right_panel
                .map(|[rx, ry, rw, rh]| Rect::new(rx, ry, rw, rh));
            biome_art::append_primary_frame_ornaments(
                &mut scene,
                theme.biome_art(),
                PrimaryFrameRects::new(
                    Rect::new(tx, ty, tw, th),
                    Rect::new(lx, ly, lw, lh),
                    main_term,
                    right_rect,
                ),
                now_ms,
                reduce,
            );
        }
        if habitat_active {
            let _ = self.sync_and_tick_screensaver_roam(
                (logical_width, logical_height),
                &hit_rects,
                now_ms,
                &theme.palette_id,
            );
            if self.screensaver_roam.is_active() {
                if self.screensaver_roam.hides_habitat_buddy(now_ms) {
                    scene.sprites.retain(|s| {
                        s.id != "habitat_buddy_sprite"
                            && !s.id.starts_with("habitat_buddy_sprite_")
                            && s.id != "buddy_ambient_sprite"
                    });
                    scene.quads.retain(|q| {
                        q.id != "habitat_buddy_shadow"
                            && q.id != "buddy_ambient_sprite"
                            && !q.id.starts_with("habitat_buddy_")
                    });
                    scene
                        .glows
                        .retain(|g| g.id != "habitat_buddy_sprite_rim_glow");
                }
                let hab = self.left_rail.habitat();
                self.screensaver_roam.append_overlay_scene(
                    &mut scene,
                    &crate::screensaver_roam::RoamRenderParams {
                        show_habitat: theme.show_habitat,
                        buddy_enabled: self.buddy_enabled && !habitat_has_shm_quad,
                        reduce_motion: reduce,
                        now_ms,
                        biome_id: &theme.palette_id,
                        biome_art: theme.biome_art(),
                        buddy_id: hab.helper_buddy_id(),
                        hat: hab.effective_hat_with_gear_and_art(
                            &theme.palette_id,
                            theme.biome_art(),
                            buddy_gear,
                        ),
                        accessory: hab.accessory,
                        fallback_poof_colors: [
                            theme.tokens.accent,
                            theme.tokens.accent_2,
                            theme.tokens.text,
                            theme.tokens.border_hi,
                        ],
                        buddy_catalog: self.pack_store.buddies(),
                    },
                );
            }
        } else {
            let _ = self.screensaver_roam.reset_dormant();
        }

        // Layer 3 (`Z_POPOVER` / `Z_MODAL_SCRIM` / `Z_MODAL` / `Z_MODAL_ORNAMENT`):
        // Strict z_layer compositing in `raster.rs` guarantees Z_MODAL_SCRIM (40) & Z_MODAL (50)
        // composite cleanly above Z_PANEL (10) & Z_CHROME_ORNAMENT (20) while letting dimmed
        // terminal lines peek naturally around modal margins (matching prototype-16.html).
        let mut overlay_scene = RenderScene::new(
            logical_width,
            logical_height,
            scale,
            theme.tokens.bg,
            theme.skin.clone(),
            theme.chrome_style,
        );
        overlay_scene.frame_time_ms = now_ms;
        overlay_scene.anim_seed = self.anim_boot_seed;
        self.append_overlays_and_modals(
            logical_width,
            logical_height,
            &theme,
            now_ms,
            &mut overlay_scene,
            &mut hit_rects,
        );
        scene.glows.extend(overlay_scene.glows);
        scene.quads.extend(overlay_scene.quads);
        scene.sprites.extend(overlay_scene.sprites);
        scene.texts.extend(overlay_scene.texts);

        if let Some(ref hov_id) = self.hovered_id {
            apply_universal_hover_highlight(&mut scene, hov_id, &theme);
        }
        if !reduce && !self.click_bounces.is_empty() {
            apply_click_bounce_postpass(&mut scene, &self.click_bounces, now_ms);
        }

        self.last_hit_rects = hit_rects.clone();
        self.last_hit_rects_fingerprint =
            Some(self.hit_rects_fingerprint(logical_width, logical_height));
        let canonical_rects = normalize_canonical_rects(hit_rects);
        Ok((scene, canonical_rects))
    }

    /// Number of times `inject_batch_in_viewport` had to rebuild hit rects instead of
    /// reusing the cached `last_hit_rects` from `build_scene` or skipping non-pointer events.
    #[must_use]
    pub const fn hit_rect_rebuild_count(&self) -> u64 {
        self.hit_rect_rebuilds
    }

    fn hit_rects_fingerprint(&self, logical_width: u32, logical_height: u32) -> u64 {
        struct Fnv(u64);
        impl Fnv {
            fn u64(&mut self, v: u64) {
                self.0 ^= v;
                self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
            }
            fn bytes(&mut self, bs: &[u8]) {
                self.u64(bs.len() as u64);
                for &b in bs {
                    self.u64(u64::from(b));
                }
            }
        }
        let mut h = Fnv(0xcbf2_9ce4_8422_2325);
        h.u64(u64::from(logical_width));
        h.u64(u64::from(logical_height));
        h.u64(self.chrome_style() as u64);
        h.u64(u64::from(self.show_habitat()));
        h.u64(u64::from(self.buddy_enabled));
        h.bytes(self.active_biome_id.as_bytes());
        h.bytes(self.active_color_scheme.as_bytes());
        h.u64(u64::from(self.active_custom_palette.is_some()));
        h.u64(self.pack_store.color_schemes().len() as u64);
        h.u64(u64::from(self.live_workspace));
        match &self.active_overlay {
            ActiveOverlay::None => h.u64(0),
            ActiveOverlay::CommandPalette => h.u64(1),
            ActiveOverlay::HelperModal => h.u64(2),
            ActiveOverlay::SessionPicker => h.u64(3),
            ActiveOverlay::BuddyPicker(_) => h.u64(4),
            ActiveOverlay::LeftRailContextMenu(m) => {
                h.u64(5);
                h.u64(m.anchor_x.to_bits());
                h.u64(m.anchor_y.to_bits());
            }
        }
        h.u64(self.buddy_picker_tab as u64);
        h.u64(self.buddy_picker_idx as u64);
        h.u64(u64::from(self.top_bar.auth_popover_open));
        h.u64(u64::from(self.top_bar.palette_popover_open));
        h.bytes(self.top_bar.active_auth_provider_id.as_bytes());
        h.u64(self.top_bar.auth_providers.len() as u64);
        h.u64(u64::from(self.top_bar.pending_handoff.is_some()));
        h.u64(u64::from(self.settings.is_open));
        h.bytes(self.settings.active_category().as_bytes());
        h.u64(self.settings.scroll_offset() as u64);
        h.bytes(self.settings.search_query().as_bytes());
        h.u64(u64::from(self.settings.has_active_edit()));
        h.u64(self.settings.history().len() as u64);
        h.u64(self.monitor_wire.mode() as u64);
        h.u64(self.monitor_wire.wire_scroll_offset() as u64);
        h.u64(self.monitor_wire.wire_frames().len() as u64);
        h.bytes(self.monitor_wire.wire_filter().as_bytes());
        h.bytes(
            self.monitor_wire.constellation().nodes()[3]
                .service_id
                .as_bytes(),
        );
        h.u64(u64::from(self.right_panel.is_open));
        h.u64(self.right_panel.active_tab as u64);
        h.u64(
            self.right_panel
                .open_ticket_idx
                .map_or(u64::MAX, |i| i as u64),
        );
        h.u64(self.right_panel.tickets.len() as u64);
        h.u64(self.right_panel.dictations.len() as u64);
        h.u64(self.right_panel.artifacts.len() as u64);
        h.u64(self.right_panel.scroll_offset_px().to_bits());
        if let Some(agent) = self.right_panel.ctx_agent.as_ref() {
            h.u64(1);
            h.bytes(agent.draft.text().as_bytes());
        } else {
            h.u64(0);
        }
        h.bytes(self.left_rail.active_session_id().as_bytes());
        h.u64(self.left_rail.sessions().len() as u64);
        for s in self.left_rail.sessions() {
            h.bytes(s.id.as_bytes());
            h.bytes(s.folder.as_bytes());
            h.u64(u64::from(s.disconnected));
        }
        h.u64(self.left_rail.folders().len() as u64);
        for f in self.left_rail.folders() {
            h.bytes(f.id.as_bytes());
            h.u64(u64::from(f.collapsed));
        }
        h.u64(u64::from(self.settings.buddy_enabled()));
        h.u64(self.left_rail.scroll_offset_px().to_bits());
        h.u64(u64::from(self.left_rail.inline_edit().is_some()));
        let hab = self.left_rail.habitat();
        h.u64(hab.x.to_bits());
        h.u64(hab.hop_y.to_bits());
        h.u64(u64::from(hab.is_alert));
        if let Some(ref sid) = hab.alert_session_id {
            h.bytes(sid.as_bytes());
        }
        h.u64(u64::from(hab.bubble().text.is_some()));
        h.u64(u64::from(self.left_rail.dragged_session_id().is_some()));
        h.bytes(self.command_palette_query.as_bytes());
        h.u64(self.command_palette_scroll as u64);
        match self.session_picker_preset_creator.as_ref() {
            None => h.u64(0),
            Some(c) => {
                h.u64(1);
                h.u64(c.ws_mode_idx as u64);
                h.u64(c.focused as u64);
                h.u64(u64::from(c.set_as_default));
                h.bytes(c.effective_icon().as_bytes());
                h.u64(u64::from(c.error.is_some()));
            }
        }
        h.u64(self.session_picker_idx as u64);
        h.bytes(self.session_picker_agent_id.as_bytes());
        h.bytes(self.effective_default_session_preset().as_bytes());
        h.u64(self.custom_session_presets.len() as u64);
        for p in &self.custom_session_presets {
            h.bytes(p.id.as_bytes());
            h.bytes(p.name.as_bytes());
            h.bytes(p.effective_icon().as_bytes());
        }
        let mut custom_agent_count = 0u64;
        for a in self.custom_picker_agents() {
            custom_agent_count += 1;
            h.bytes(a.id.as_bytes());
            h.bytes(a.effective_short_label().as_bytes());
            h.bytes(a.monogram.as_deref().unwrap_or("").as_bytes());
        }
        h.u64(custom_agent_count);
        h.u64(self.settings.available_auth_providers().len() as u64);
        h.u64(self.live_remote_hosts.len() as u64);
        for host in &self.live_remote_hosts {
            h.bytes(host.host_id.as_bytes());
        }
        h.bytes(&self.surfaces.fingerprint_bytes());
        h.u64(self.live_plugin_slots.len() as u64);
        for p in &self.live_plugin_slots {
            h.bytes(p.service_id.as_bytes());
        }
        if let Some(hov) = self
            .hovered_id
            .as_deref()
            .filter(|id| id.starts_with("folder_hdr_") || id.starts_with("folder_delete_"))
        {
            h.bytes(hov.as_bytes());
        }
        let screen = self.terminal();
        let (cr, cc) = screen.with_vt(|vt| {
            let cur = vt.cursor();
            (cur.row, cur.col)
        });
        h.u64(u64::from(cr));
        h.u64(u64::from(cc));
        h.u64(u64::from(screen.with_vt(|vt| vt.cols())));
        h.u64(u64::from(screen.with_vt(|vt| vt.rows())));
        h.u64(screen.with_vt(|vt| vt.scrollback_len()) as u64);
        h.u64(self.terminal().with_vt(|vt| vt.scroll_offset()) as u64);
        h.u64(u64::from(
            screen
                .with_vt(|vt| vt.modes())
                .contains(crate::terminal_vt::TermModes::ALT_SCREEN),
        ));
        h.u64(u64::from(self.terminal().is_attached()));
        h.u64(u64::from(self.is_terminal_search_open()));
        h.u64(self.left_rail.selected_session_ids().len() as u64);
        h.0
    }

    /// Captures the Variant `#16` shell through [`HeadlessMuxHost::capture_scene`],
    /// validating `req` and surface fail-closed before triggering any slot bridge frame sync.
    pub fn capture_with_host<T: MuxRenderTarget, C: Clock>(
        &mut self,
        host: &mut HeadlessMuxHost<T, C>,
        req: &CaptureRequest,
    ) -> Result<CaptureResult, RenderError> {
        req.validate()?;
        if let Some(ref surface) = req.surface {
            if surface != "mux" {
                return Err(RenderError::Ctl(CtlError::InvalidParams(format!(
                    "owo-mux only serves surface 'mux', got '{surface}'"
                ))));
            }
        }
        let logical_w = req.width.unwrap_or(DEFAULT_CAPTURE_WIDTH);
        let logical_h = req.height.unwrap_or(DEFAULT_CAPTURE_HEIGHT);
        let scale = req.scale.unwrap_or(DEFAULT_CAPTURE_SCALE);
        let now_ms = host.clock().now_ms();
        let _ = self.poll_pending_chords(now_ms);
        let (scene, layout_rects) = self.build_scene(logical_w, logical_h, scale, now_ms)?;
        host.capture_scene(req, &scene, &layout_rects)
    }

    /// Renders and presents the current shell state to an Adapter A live window host.
    pub fn render_to_window(
        &mut self,
        window: &mut impl WindowSurfaceSeam,
        clock: &impl Clock,
    ) -> Result<Vec<LayoutRect>, RenderError> {
        let (w, h) = window.logical_size();
        let scale = window.backing_scale();
        let now_ms = clock.now_ms();
        let _ = self.poll_pending_chords(now_ms);
        let (scene, rects) = self.build_scene(w, h, scale, now_ms)?;
        window.present_scene(&scene)?;
        Ok(rects)
    }

    /// Dispatches a batch of `mux.inject` events against canonical `1440x900` logical geometry.
    pub fn inject_batch(
        &mut self,
        batch: &InjectBatchParams,
        clock: &impl Clock,
    ) -> Result<ShellInjectOutcome, RenderError> {
        self.inject_batch_in_viewport(batch, clock, DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT)
    }

    /// Dispatches a batch of `mux.inject` events against explicit logical `(width, height)` bounds.
    pub fn inject_batch_in_viewport(
        &mut self,
        batch: &InjectBatchParams,
        clock: &impl Clock,
        logical_width: u32,
        logical_height: u32,
    ) -> Result<ShellInjectOutcome, RenderError> {
        batch.validate()?;
        if let Some(ref surface) = batch.surface {
            if surface != "mux" {
                return Err(RenderError::Ctl(CtlError::InvalidParams(format!(
                    "owo-mux only serves surface 'mux', got '{surface}'"
                ))));
            }
        }
        self.hold_delete_triggered = false;
        self.last_viewport = (logical_width, logical_height);
        self.last_shell_now_ms = self.last_shell_now_ms.max(clock.now_ms());
        self.monitor_wire
            .set_constellation_clock_ms(self.last_shell_now_ms);

        let mut dispatched = Vec::with_capacity(batch.events.len());
        for event in &batch.events {
            self.sync_print_context_agent();
            self.monitor_wire.set_constellation_clock_ms(clock.now_ms());
            let grid_before = self.terminal_grid_for_current_state(logical_width, logical_height);
            let outcome = if event_needs_hit_rects(event) {
                let fp = self.hit_rects_fingerprint(logical_width, logical_height);
                let rects = if self.last_hit_rects_fingerprint == Some(fp)
                    && !self.last_hit_rects.is_empty()
                {
                    std::mem::take(&mut self.last_hit_rects)
                } else {
                    self.hit_rect_rebuilds = self.hit_rect_rebuilds.saturating_add(1);
                    self.build_hit_rects(logical_width, logical_height)
                };
                let res = self.dispatch_event(event, &rects, clock, logical_width, logical_height);
                self.last_hit_rects = rects;
                self.last_hit_rects_fingerprint = Some(fp);
                res?
            } else {
                self.dispatch_event(event, &[], clock, logical_width, logical_height)?
            };
            dispatched.push(outcome);
            let grid_after = self.terminal_grid_for_current_state(logical_width, logical_height);
            if grid_after != grid_before {
                let _ = self.sync_terminal_grid_for_viewport(logical_width, logical_height);
            }
        }

        Ok(ShellInjectOutcome {
            dispatched,
            end_clock_ms: clock.now_ms(),
            focused_id: self.focused_id.clone(),
            monitor_overlay: self.monitor_wire.mode(),
            settings_open: self.settings.is_open,
            command_palette_open: self.is_command_palette_open(),
            helper_modal_open: self.is_helper_modal_open(),
            session_picker_open: self.is_session_picker_open(),
            buddy_picker_open: self.buddy_picker_open(),
            ticket_modal_open: self.right_panel.open_ticket_idx.is_some(),
            auth_popover_open: self.top_bar.auth_popover_open,
            right_panel_open: self.right_panel.is_open,
            hold_delete_triggered: self.hold_delete_triggered,
        })
    }

    fn dispatch_event(
        &mut self,
        event: &InjectEvent,
        rects: &[LayoutRect],
        clock: &impl Clock,
        logical_width: u32,
        logical_height: u32,
    ) -> Result<DispatchedInput, RenderError> {
        event.validate()?;
        match event {
            InjectEvent::KeyDown { key, modifiers } => {
                let norm = normalize_mods(modifiers);
                let now = clock.now_ms();
                if norm.iter().any(|m| m == "cmd") || key.eq_ignore_ascii_case("cmd") {
                    self.left_rail.cmd_held = true;
                }
                if norm.iter().any(|m| m == "shift") || key.eq_ignore_ascii_case("shift") {
                    self.shift_held = true;
                }
                if norm.iter().any(|m| m == "alt")
                    || key.eq_ignore_ascii_case("alt")
                    || key.eq_ignore_ascii_case("option")
                {
                    self.alt_held = true;
                }
                if norm.iter().any(|m| m == "ctrl" || m == "control")
                    || key.eq_ignore_ascii_case("ctrl")
                    || key.eq_ignore_ascii_case("control")
                {
                    self.ctrl_held = true;
                }
                let key_lower = key.to_ascii_lowercase();
                if norm.is_empty()
                    && matches!(key_lower.as_str(), "escape" | "esc")
                    && self.can_escape_hold_delete()
                    && self.active_hold_delete.is_none()
                {
                    let active_sid = self.left_rail.active_session_id().to_owned();
                    if !active_sid.is_empty() {
                        self.active_hold_delete = Some(ActiveHoldDelete {
                            session_id: active_sid,
                            started_ms: now,
                            trigger: HoldDeleteTrigger::EscapeKey,
                        });
                    }
                }
                Ok(DispatchedInput {
                    timestamp_ms: now,
                    action: format!("key_down:{key_lower}"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::KeyUp { key, modifiers } => {
                let norm = normalize_mods(modifiers);
                let key_lower = key.to_ascii_lowercase();
                let now = clock.now_ms();
                if key_lower == "cmd" {
                    self.left_rail.cmd_held = false;
                }
                if key_lower == "shift" {
                    self.shift_held = false;
                }
                if matches!(key_lower.as_str(), "alt" | "option") {
                    self.alt_held = false;
                }
                if matches!(key_lower.as_str(), "ctrl" | "control") {
                    self.ctrl_held = false;
                }
                if self.terminal_pty_input_active()
                    && !norm.iter().any(|m| m == "cmd")
                    && self
                        .terminal()
                        .with_vt(|vt| vt.modes())
                        .contains(TermModes::REPORT_EVENT_TYPES)
                {
                    let mut mods = TerminalModifiers::from_names(&norm);
                    mods.shift |= self.shift_held;
                    mods.alt |= self.alt_held;
                    mods.ctrl |= self.ctrl_held;
                    if let Some(tkey) = TerminalKey::from_name(&key_lower, mods.shift) {
                        if let Some(seq) = encode_key_event(
                            tkey,
                            mods,
                            TerminalKeyEventKind::Release,
                            self.terminal().with_vt(|vt| vt.modes()),
                        ) {
                            self.write_pty_or_mark_offline(&seq);
                        }
                    }
                }
                if matches!(key_lower.as_str(), "escape" | "esc")
                    && self
                        .active_hold_delete
                        .as_ref()
                        .is_some_and(|h| h.trigger == HoldDeleteTrigger::EscapeKey)
                {
                    self.active_hold_delete = None;
                    self.anim_dirty = true;
                }
                // Preserve the 220ms keycap tap flash across quick KeyUp; only release held
                // depresses that have no active flash window remaining.
                if self.keycap_flash_until_ms.is_none_or(|until| now >= until) {
                    self.release_keycap_depress();
                }
                Ok(DispatchedInput {
                    timestamp_ms: now,
                    action: format!("key_up:{key_lower}"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::KeyTap {
                key,
                modifiers,
                count,
            } => {
                let key_lower = key.to_ascii_lowercase();
                let norm = normalize_mods(modifiers);
                let now = clock.now_ms();
                let _ = self.poll_pending_chords(now);
                let is_double_chord_key = norm.iter().any(|m| m == "cmd")
                    && !norm.iter().any(|m| m == "shift")
                    && matches!(key_lower.as_str(), "k" | "n" | "m");
                let action = if *count >= 2 && is_double_chord_key {
                    self.last_tap = None;
                    self.lock_outbox().cmd_n_deadline = None;
                    self.apply_key_tap(&key_lower, &norm, true, now)
                } else {
                    let mut last_action = String::new();
                    for _ in 0..*count {
                        let is_double = self.last_tap.as_ref().is_some_and(|(lk, lm, lts)| {
                            *lk == key_lower
                                && *lm == norm
                                // At the deadline poll_pending_chords already emitted the single.
                                && (!(key_lower=="n" && is_double_chord_key) || self.lock_outbox().cmd_n_deadline.is_some())
                                && is_within_window(*lts, now, DOUBLE_TAP_WINDOW_MS)
                        });
                        if is_double {
                            self.last_tap = None;
                        } else {
                            self.last_tap = Some((key_lower.clone(), norm.clone(), now));
                        }
                        last_action = self.apply_key_tap(&key_lower, &norm, is_double, now);
                    }
                    last_action
                };
                Ok(DispatchedInput {
                    timestamp_ms: now,
                    action,
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::KeyHold {
                key,
                modifiers,
                duration_ms,
            } => {
                clock.sleep(Duration::from_millis(*duration_ms));
                let _ = self.poll_pending_chords(clock.now_ms());
                let key_lower = key.to_ascii_lowercase();
                if modifiers.is_empty()
                    && matches!(key_lower.as_str(), "escape" | "esc")
                    && self.can_escape_hold_delete()
                    && *duration_ms >= HOLD_DELETE_THRESHOLD_MS
                {
                    self.hold_delete_triggered = true;
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("key_hold:{key_lower}:{duration_ms}ms"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::Text { text } => {
                let action = self.route_text_input(text, false)?;
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action,
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::PointerClick {
                x,
                y,
                button,
                count,
                target_id,
                meta,
            } => {
                let refreshed_rects;
                let active_rects = if let Some(ref tid) = target_id {
                    if tid.starts_with("folder_delete_") && !rects.iter().any(|r| r.id == *tid) {
                        self.hovered_id = Some(tid.clone());
                        refreshed_rects = self.build_hit_rects(logical_width, logical_height);
                        &refreshed_rects[..]
                    } else {
                        rects
                    }
                } else {
                    rects
                };
                let pt = InputInjector::resolve_target_point(
                    active_rects,
                    *x,
                    *y,
                    target_id.as_deref(),
                )?;
                let hit = hit_test_interactive(active_rects, pt.0, pt.1).map(|r| r.id.clone());
                let is_primary = matches!(button.as_deref(), None | Some("left"));
                let is_secondary = matches!(button.as_deref(), Some("right"));
                let now = clock.now_ms();
                let _ = self.poll_pending_chords(now);
                let mut action = format!("pointer_click:x{count}");
                if is_secondary {
                    self.set_focused_panel(None);
                    if let Some(ctx_target) = self.resolve_left_rail_context_target(hit.as_deref())
                    {
                        let _ = self.left_rail.cancel_inline_edit();
                        self.close_all_overlays();
                        self.active_overlay =
                            ActiveOverlay::LeftRailContextMenu(LeftRailContextMenu {
                                target: ctx_target,
                                anchor_x: pt.0,
                                anchor_y: pt.1,
                            });
                        action = "pointer_click:right->context_menu".to_owned();
                    } else {
                        let _ = self.take_left_rail_context_menu();
                        self.top_bar.close_popovers();
                        action = "pointer_click:right->dismiss".to_owned();
                    }
                } else if is_primary {
                    // Mouse click clears keyboard panel focus ring per Variant #16 spec.
                    self.set_focused_panel(None);
                    self.focused_id.clone_from(&hit);
                    if let Some(menu) = self.left_rail_context_menu().cloned() {
                        if let Some(ref target) = hit {
                            if let Some(item) = self
                                .left_rail_context_menu_items(&menu)
                                .into_iter()
                                .find(|i| i.id == *target)
                            {
                                let _ = self.take_left_rail_context_menu();
                                action = self.execute_left_rail_context_action(item.action, now);
                            } else if target == "left_rail_context_menu" {
                                action = "click:context_menu_frame".to_owned();
                            } else {
                                let _ = self.take_left_rail_context_menu();
                                self.top_bar.close_popovers();
                                action = "click:context_menu->dismiss".to_owned();
                            }
                        } else {
                            let _ = self.take_left_rail_context_menu();
                            self.top_bar.close_popovers();
                            action = "click:context_menu->dismiss".to_owned();
                        }
                    } else if let Some(ref target) = hit {
                        self.record_click_bounce(target, active_rects, now);
                        if !is_popover_target(target) {
                            self.top_bar.close_popovers();
                        }
                        let effective_count = if *count >= 2 {
                            *count
                        } else if matches!(
                            target.as_str(),
                            "keycap_k" | "keycap_n" | "keycap_m" | "keycap_nav"
                        ) {
                            let window_ms = if target == "keycap_nav" {
                                ARROW_DOUBLE_TAP_WINDOW_MS
                            } else {
                                DOUBLE_TAP_WINDOW_MS
                            };
                            let rapid = self.last_click_tap.as_ref().is_some_and(|(lt, lts)| {
                                lt == target && is_within_window(*lts, now, window_ms)
                            });
                            if rapid {
                                self.last_click_tap = None;
                                2
                            } else {
                                self.last_click_tap = Some((target.clone(), now));
                                1
                            }
                        } else {
                            self.last_click_tap = None;
                            1
                        };
                        let prev_cmd = self.left_rail.cmd_held;
                        if *meta {
                            self.left_rail.cmd_held = true;
                        }
                        action = self.apply_pointer_click(
                            target,
                            effective_count,
                            pt,
                            rects,
                            (logical_width, logical_height),
                            now,
                        );
                        self.left_rail.cmd_held = prev_cmd;
                    } else {
                        self.top_bar.close_popovers();
                    }
                }
                Ok(DispatchedInput {
                    timestamp_ms: now,
                    action,
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::PointerHold {
                x,
                y,
                duration_ms,
                button,
                target_id,
            } => {
                let pt = InputInjector::resolve_target_point(rects, *x, *y, target_id.as_deref())?;
                let hit = hit_test_interactive(rects, pt.0, pt.1).map(|r| r.id.clone());
                clock.sleep(Duration::from_millis(*duration_ms));
                let _ = self.poll_pending_chords(clock.now_ms());
                let is_primary = matches!(button.as_deref(), None | Some("left"));
                if is_primary && *duration_ms >= HOLD_DELETE_THRESHOLD_MS {
                    if let Some(ref tid) = hit {
                        if let Some(sid) = tid
                            .strip_prefix("session_close_")
                            .or_else(|| tid.strip_prefix("session_tile_"))
                        {
                            let _ = self.delete_session_and_sync(sid);
                        }
                    }
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: format!("pointer_hold:{duration_ms}ms"),
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::AdvanceMs { ms } => {
                clock.sleep(Duration::from_millis(*ms));
                let now = clock.now_ms();
                let _ = self.poll_pending_chords(now);
                let _ = self.tick_animations(now);
                Ok(DispatchedInput {
                    timestamp_ms: now,
                    action: format!("advance_ms:{ms}"),
                    hit_target_id: self.focused_id.clone(),
                    point: None,
                })
            }
            InjectEvent::PointerDown {
                x,
                y,
                button,
                target_id,
            } => {
                let pt = InputInjector::resolve_target_point(rects, *x, *y, target_id.as_deref())?;
                let hit = hit_test_interactive(rects, pt.0, pt.1).map(|r| r.id.clone());
                let is_primary = matches!(button.as_deref(), None | Some("left"));
                let now = clock.now_ms();
                let mut action = "pointer_down".to_owned();
                self.set_focused_panel(None);
                self.focused_id.clone_from(&hit);
                self.helper_selecting = false;
                self.ctx_agent_selecting = false;
                self.terminal_mouse_button_down = None;
                self.output_select_press = false;

                let over_term_vp = hit.as_deref().is_some_and(|tid| {
                    matches!(tid, "terminal_viewport" | "terminal_pane")
                        || tid.starts_with("term_link_")
                });
                self.lock_outbox().hyperlink_open = None;
                self.link_press = if is_primary
                    && self.cmd_held()
                    && !self.shift_held
                    && over_term_vp
                    && !self.any_overlay_open()
                {
                    self.terminal()
                        .surface()
                        .point_to_grid_cell_in_rect(
                            self.terminal().grid_content_rect(
                                self.terminal_pane_rect((logical_width, logical_height)),
                            ),
                            pt,
                        )
                        .and_then(|(row, col)| self.link_at(row, col))
                } else {
                    None
                };
                if is_primary
                    && self.cmd_held()
                    && self.shift_held
                    && over_term_vp
                    && !self.any_overlay_open()
                    && !self.is_terminal_search_open()
                    && self.left_rail.inline_edit().is_none()
                {
                    let _ = self.left_rail.cancel_inline_edit();
                    self.terminal_mut().surface_mut().handle_pointer_up();
                    self.focused_id = Some("terminal_viewport".to_owned());
                    self.output_select_press = true;
                    let pane = self.terminal_pane_rect((logical_width, logical_height));
                    if let Some((vis_row, _col)) =
                        Self::session_grid_point(self.terminal(), pane, pt)
                    {
                        let session = self.active_session_opt();
                        let _ = self.request_selection(SessionIntent::SelectOutput {
                            row: Some(usize::from(vis_row)),
                            session,
                        });
                        action = format!("pointer_down:select_output:{vis_row}");
                    }
                } else if over_term_vp
                    && !(is_primary && self.shift_held)
                    && self.link_press.is_none()
                    && !self.any_overlay_open()
                    && self.terminal().is_attached()
                    && self
                        .terminal()
                        .with_vt(|vt| vt.modes())
                        .intersects(crate::terminal_vt::TermModes::MOUSE_MODE)
                {
                    let _ = self.left_rail.cancel_inline_edit();
                    self.terminal_mut().surface_mut().handle_pointer_up();
                    self.terminal_mut().surface_mut().clear_selection();
                    self.focused_id = Some("terminal_viewport".to_owned());
                    let btn = pointer_button_to_terminal(button.as_deref());
                    let pane = self.terminal_pane_rect((logical_width, logical_height));
                    let mods = self.current_terminal_modifiers();
                    if let Some(seq) = Self::encode_session_mouse(
                        self.terminal(),
                        pane,
                        pt,
                        btn,
                        TerminalMouseAction::Press,
                        mods,
                    ) {
                        self.terminal_mouse_button_down = Some(btn);
                        self.last_terminal_mouse_cell =
                            Self::session_grid_point(self.terminal(), pane, pt);
                        self.write_pty_or_mark_offline(&seq);
                        action = "pointer_down:pty_mouse".to_owned();
                    }
                } else if is_primary {
                    self.terminal_mut().surface_mut().handle_pointer_up();
                    let preserve_for_shift = over_term_vp
                        && self.shift_held
                        && self.terminal().surface().selection().is_some();
                    if !preserve_for_shift {
                        self.terminal_mut().surface_mut().clear_selection();
                    }
                    if let Some(ref tid) = hit {
                        if let Some(sid) = tid.strip_prefix("session_close_") {
                            if !self.any_overlay_open() && self.can_close_session(sid) {
                                self.active_hold_delete = Some(ActiveHoldDelete {
                                    session_id: sid.to_owned(),
                                    started_ms: now,
                                    trigger: HoldDeleteTrigger::CloseButton,
                                });
                            }
                        } else if let Some(sid) = tid.strip_prefix("session_tile_") {
                            if !self.any_overlay_open() {
                                self.drag_origin = Some((sid.to_owned(), pt.0, pt.1));
                            }
                        } else if tid == "wire_replay_track"
                            && self.monitor_wire.mode() == MonitorOverlay::WireInspector
                        {
                            self.wire_scrub_dragging = true;
                            self.scrub_wire_track_at(rects, pt.0);
                        } else if tid == "session_picker_name_input"
                            && self.is_session_picker_open()
                        {
                            let (_, text_rect) =
                                self.session_picker_name_geometry((logical_width, logical_height));
                            let (vrow, vcol, max_cols) = text_editor_point_to_visual(
                                &self.session_picker_name_editor,
                                text_rect,
                                16.0,
                                10.0 * 0.62,
                                1,
                                pt,
                            );
                            self.session_picker_name_editor.click_at(
                                vrow,
                                vcol,
                                max_cols,
                                self.shift_held,
                            );
                            self.session_picker_name_selecting = true;
                            self.focused_id = Some("session_picker_name_input".to_owned());
                        } else if tid == "helper_input" && self.is_helper_modal_open() {
                            self.helper_focused_chip = None;
                            let (_, _, text_rect, _) =
                                self.helper_input_geometry((logical_width, logical_height));
                            let (vrow, vcol, max_cols) = text_editor_point_to_visual(
                                &self.helper_editor,
                                text_rect,
                                16.0,
                                11.0 * 0.62,
                                4,
                                pt,
                            );
                            self.helper_editor
                                .click_at(vrow, vcol, max_cols, self.shift_held);
                            self.helper_selecting = true;
                            self.focused_id = Some("helper_input".to_owned());
                        } else if (tid == "ctx_agent_input" || tid == "ctx_agent_terminal")
                            && self.right_panel.is_open
                            && self.right_panel.ctx_agent.is_some()
                            && !self.any_overlay_open()
                        {
                            let _ = self.left_rail.cancel_inline_edit();
                            self.right_panel.ctx_agent_focused = true;
                            self.ctx_agent_selecting = true;
                            self.focused_id = Some("ctx_agent_terminal".to_owned());
                            self.sync_contextual_terminal_surface_rect((
                                logical_width,
                                logical_height,
                            ));
                            let mods = self.current_terminal_modifiers();
                            if let Some(sid) = self.focused_contextual_pty_session_id() {
                                if let Some(term) = self.terminal_for_session_mut(&sid) {
                                    let _ = term.surface_mut().handle_click_count(pt, 1, mods);
                                }
                            }
                        } else if tid == "helper_terminal" && self.helper_pty_input_active() {
                            self.focused_id = Some("helper_terminal".to_owned());
                            self.ctx_agent_selecting = true;
                            self.sync_contextual_terminal_surface_rect((
                                logical_width,
                                logical_height,
                            ));
                            let mods = self.current_terminal_modifiers();
                            if let Some(sid) = self.focused_contextual_pty_session_id() {
                                if let Some(term) = self.terminal_for_session_mut(&sid) {
                                    let _ = term.surface_mut().handle_click_count(pt, 1, mods);
                                }
                            }
                        } else if over_term_vp && !self.any_overlay_open() {
                            let _ = self.left_rail.cancel_inline_edit();
                            if self.link_press.is_none() {
                                self.sync_terminal_surface_rect((logical_width, logical_height));
                                let mods = self.current_terminal_modifiers();
                                let _ = self
                                    .terminal_mut()
                                    .surface_mut()
                                    .handle_click_count(pt, 1, mods);
                            }
                            self.focused_id = Some("terminal_viewport".to_owned());
                        }
                    }
                }
                Ok(DispatchedInput {
                    timestamp_ms: now,
                    action,
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::PointerMove { x, y } => {
                let hit = hit_test_interactive(rects, *x, *y).map(|r| r.id.clone());
                self.hovered_id.clone_from(&hit);
                self.right_panel.hovered_id.clone_from(&hit);
                let still_over_close = self
                    .active_hold_delete
                    .as_ref()
                    .filter(|h| h.trigger == HoldDeleteTrigger::CloseButton)
                    .is_none_or(|h| {
                        hit.as_deref()
                            .and_then(|id| id.strip_prefix("session_close_"))
                            == Some(h.session_id.as_str())
                    });
                if !still_over_close {
                    let _ = self.cancel_hold_delete();
                }
                if self.wire_scrub_dragging
                    && self.monitor_wire.mode() == MonitorOverlay::WireInspector
                {
                    self.scrub_wire_track_at(rects, *x);
                }
                if self.session_picker_name_selecting && self.is_session_picker_open() {
                    let (_, text_rect) =
                        self.session_picker_name_geometry((logical_width, logical_height));
                    let (vrow, vcol, max_cols) = text_editor_point_to_visual(
                        &self.session_picker_name_editor,
                        text_rect,
                        16.0,
                        10.0 * 0.62,
                        1,
                        (*x, *y),
                    );
                    self.session_picker_name_editor
                        .drag_to(vrow, vcol, max_cols);
                }
                if self.helper_selecting && self.is_helper_modal_open() {
                    let (_, _, text_rect, _) =
                        self.helper_input_geometry((logical_width, logical_height));
                    let (vrow, vcol, max_cols) = text_editor_point_to_visual(
                        &self.helper_editor,
                        text_rect,
                        16.0,
                        11.0 * 0.62,
                        4,
                        (*x, *y),
                    );
                    self.helper_editor.drag_to(vrow, vcol, max_cols);
                }
                if self.ctx_agent_selecting && self.contextual_terminal_input_active() {
                    let mods = self.current_terminal_modifiers();
                    if let Some(sid) = self.focused_contextual_pty_session_id() {
                        if let Some(term) = self.terminal_for_session_mut(&sid) {
                            let _ = term.surface_mut().handle_drag((*x, *y), mods);
                        }
                    }
                }
                if self.terminal().surface().is_selecting() {
                    self.sync_terminal_surface_rect((logical_width, logical_height));
                    let mods = self.current_terminal_modifiers();
                    let _ = self
                        .terminal_mut()
                        .surface_mut()
                        .handle_drag((*x, *y), mods);
                } else if !self.any_overlay_open() {
                    let over_term_vp = hit.as_deref().is_some_and(|tid| {
                        matches!(tid, "terminal_viewport" | "terminal_pane")
                            || tid.starts_with("term_link_")
                    });
                    if over_term_vp {
                        self.sync_terminal_surface_rect((logical_width, logical_height));
                        let _ = self.terminal_mut().surface_mut().handle_hover((*x, *y));
                    } else {
                        self.terminal_mut().surface_mut().clear_hover();
                    }
                    if self.terminal().is_attached() {
                        let mode = self.terminal().with_vt(|vt| vt.modes());
                        let pane = self.terminal_pane_rect((logical_width, logical_height));
                        let motion_btn = if let Some(btn) = self.terminal_mouse_button_down {
                            if mode.intersects(TermModes::MOUSE_DRAG | TermModes::MOUSE_MOTION) {
                                Some(btn)
                            } else {
                                None
                            }
                        } else if over_term_vp && mode.contains(TermModes::MOUSE_MOTION) {
                            Some(TerminalMouseButton::None)
                        } else {
                            None
                        };
                        if let Some(btn) = motion_btn {
                            if let Some(cell) =
                                Self::session_grid_point(self.terminal(), pane, (*x, *y))
                            {
                                if self.last_terminal_mouse_cell != Some(cell) {
                                    self.last_terminal_mouse_cell = Some(cell);
                                    let mods = self.current_terminal_modifiers();
                                    if let Some(seq) = Self::encode_session_mouse(
                                        self.terminal(),
                                        pane,
                                        (*x, *y),
                                        btn,
                                        TerminalMouseAction::Move,
                                        mods,
                                    ) {
                                        self.write_pty_or_mark_offline(&seq);
                                    }
                                }
                            }
                        }
                    }
                } else {
                    self.terminal_mut().surface_mut().clear_hover();
                }
                if self.is_command_palette_open() {
                    if let Some(action_id) = hit
                        .as_deref()
                        .and_then(|h| h.strip_prefix("cmd_palette_item_"))
                    {
                        let items = self.filtered_command_palette_items();
                        if let Some(idx) = items.iter().position(|it| it.id == action_id) {
                            self.command_palette_selected_idx = idx;
                        }
                    }
                }
                if self.left_rail.dragged_session_id().is_none() {
                    if let Some((ref sid, ox, oy)) = self.drag_origin {
                        if (*x - ox).hypot(*y - oy) > SESSION_DRAG_THRESHOLD_PX {
                            let sid_owned = sid.clone();
                            let _ = self.left_rail.begin_session_drag(&sid_owned);
                        }
                    }
                }
                if self.left_rail.dragged_session_id().is_some() {
                    self.drag_cursor = Some((*x, *y));
                    let target = self.compute_session_drop_target(rects, *x, *y, hit.as_deref());
                    self.left_rail.set_drop_target(target);
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action: "pointer_motion".into(),
                    hit_target_id: hit,
                    point: Some((*x, *y)),
                })
            }
            InjectEvent::PointerUp { x, y, button } => {
                let hit = hit_test_interactive(rects, *x, *y).map(|r| r.id.clone());
                let mut action = "pointer_up".to_owned();
                self.wire_scrub_dragging = false;
                self.helper_selecting = false;
                if self.ctx_agent_selecting {
                    if let Some(sid) = self.focused_contextual_pty_session_id() {
                        if let Some(term) = self.terminal_for_session_mut(&sid) {
                            term.surface_mut().handle_pointer_up();
                        }
                    }
                }
                self.ctx_agent_selecting = false;
                self.session_picker_name_selecting = false;
                self.lock_outbox().hyperlink_open = None;
                self.output_select_press = false;
                let pressed = self.link_press.take();
                if let Some(ref start) = pressed {
                    let pane = self.terminal_pane_rect((logical_width, logical_height));
                    if matches!(button.as_deref(), None | Some("left"))
                        && !self.any_overlay_open()
                        && self.terminal().surface().selection().is_none()
                        && hit.as_deref().is_some_and(|id| {
                            matches!(id, "terminal_viewport" | "terminal_pane")
                                || id.starts_with("term_link_")
                        })
                        && Self::session_grid_point(self.terminal(), pane, (*x, *y)).is_some_and(
                            |up_cell| {
                                self.terminal()
                                    .same_link_target((start.row, start.col), up_cell)
                            },
                        )
                        && self.link_at(start.row, start.col).as_ref() == Some(start)
                    {
                        self.lock_outbox().hyperlink_open = Some(start.clone());
                        action = "pointer_up:term_link".into();
                    }
                }
                self.terminal_mut().surface_mut().handle_pointer_up();
                self.drag_origin = None;
                self.drag_cursor = None;
                // A local Shift-drag must never send an unmatched release, even if
                // Shift was released first or the foreground app changed its mouse mode.
                if let Some(btn) = self.terminal_mouse_button_down.take() {
                    self.last_terminal_mouse_cell = None;
                    let pane = self.terminal_pane_rect((logical_width, logical_height));
                    let mods = self.current_terminal_modifiers();
                    if let Some(seq) = Self::encode_session_mouse(
                        self.terminal(),
                        pane,
                        (*x, *y),
                        btn,
                        TerminalMouseAction::Release,
                        mods,
                    ) {
                        self.write_pty_or_mark_offline(&seq);
                        action = "pointer_up:pty_mouse".to_owned();
                    }
                }
                if self
                    .active_hold_delete
                    .as_ref()
                    .is_some_and(|h| h.trigger == HoldDeleteTrigger::CloseButton)
                {
                    self.active_hold_delete = None;
                    self.anim_dirty = true;
                }
                if let Some(dragged_sid) = self.left_rail.dragged_session_id().map(str::to_owned) {
                    let prev_folder = self
                        .left_rail
                        .sessions()
                        .iter()
                        .find(|s| s.id == dragged_sid)
                        .and_then(|s| s.folder_id().map(ToOwned::to_owned));
                    let drop = self.compute_session_drop_target(rects, *x, *y, hit.as_deref());
                    if let Some(target) = drop {
                        if let Some(outcome) = self.left_rail.complete_session_drop(target) {
                            action = match outcome {
                                SessionDropOutcome::Reordered { folder, index } => {
                                    let new_folder = self
                                        .left_rail
                                        .sessions()
                                        .iter()
                                        .find(|s| s.id == dragged_sid)
                                        .and_then(|s| s.folder_id().map(ToOwned::to_owned));
                                    if prev_folder != new_folder {
                                        self.lock_outbox().pty_actions.push(
                                            PtyShellAction::MoveSession {
                                                session_id: dragged_sid.clone(),
                                                folder_id: new_folder,
                                            },
                                        );
                                    }
                                    self.enqueue_dissolved_folder_deletes();
                                    let label = folder.as_deref().unwrap_or("root");
                                    format!("drag_session->folder:{label}:idx:{index}")
                                }
                                SessionDropOutcome::MovedToFolder(folder) => {
                                    let new_folder = self
                                        .left_rail
                                        .sessions()
                                        .iter()
                                        .find(|s| s.id == dragged_sid)
                                        .and_then(|s| s.folder_id().map(ToOwned::to_owned))
                                        .or_else(|| Some(folder.clone()));
                                    self.lock_outbox().pty_actions.push(
                                        PtyShellAction::MoveSession {
                                            session_id: dragged_sid.clone(),
                                            folder_id: new_folder,
                                        },
                                    );
                                    self.enqueue_dissolved_folder_deletes();
                                    format!("drag_session->folder:{folder}")
                                }
                                SessionDropOutcome::CreatedFolder {
                                    folder,
                                    target_session_id,
                                    dragged_session_id,
                                } => {
                                    self.enqueue_created_folder(&folder);
                                    self.lock_outbox().pty_actions.push(
                                        PtyShellAction::MoveSession {
                                            session_id: target_session_id.clone(),
                                            folder_id: Some(folder.clone()),
                                        },
                                    );
                                    self.lock_outbox().pty_actions.push(
                                        PtyShellAction::MoveSession {
                                            session_id: dragged_session_id.clone(),
                                            folder_id: Some(folder.clone()),
                                        },
                                    );
                                    self.enqueue_dissolved_folder_deletes();
                                    format!(
                                        "drag_session->group:{folder}:{target_session_id}+{dragged_session_id}"
                                    )
                                }
                            };
                        }
                    } else {
                        self.left_rail.cancel_session_drag();
                    }
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action,
                    hit_target_id: hit,
                    point: Some((*x, *y)),
                })
            }
            InjectEvent::Scroll { x, y, dx, dy } => {
                if !self.window_active && !self.allow_inactive_scroll {
                    return Ok(DispatchedInput {
                        timestamp_ms: clock.now_ms(),
                        action: "scroll:ignored_inactive_window".to_owned(),
                        hit_target_id: None,
                        point: Some((*x, *y)),
                    });
                }
                let hit = hit_test_interactive(rects, *x, *y).map(|r| r.id.clone());
                let mut action = "scroll:ignored".to_owned();
                let has_dy = dy.is_finite() && *dy != 0.0;
                let has_dx = dx.is_finite() && *dx != 0.0;
                if has_dy || has_dx {
                    if self.is_command_palette_open() {
                        let lines = if has_dy {
                            self.consume_modal_scroll_lines(*dy)
                        } else {
                            0
                        };
                        if lines != 0 {
                            let max_scroll = self
                                .filtered_command_palette_items()
                                .len()
                                .saturating_sub(1);
                            if lines > 0 {
                                self.command_palette_scroll =
                                    self.command_palette_scroll.saturating_sub(1);
                            } else {
                                self.command_palette_scroll =
                                    (self.command_palette_scroll + 1).min(max_scroll);
                            }
                            action =
                                format!("scroll:command_palette={}", self.command_palette_scroll);
                        }
                    } else if self.settings.is_open {
                        let lines = if has_dy {
                            self.consume_modal_scroll_lines(*dy)
                        } else {
                            0
                        };
                        if lines != 0 {
                            self.settings.scroll_by(-lines.signum());
                            action = format!("scroll:settings={}", self.settings.scroll_offset());
                        }
                    } else if self.monitor_wire.mode() == MonitorOverlay::Monitor {
                        if has_dy {
                            let delta_px = (-*dy * PANEL_SCROLL_PX_PER_LINE).clamp(-600.0, 600.0);
                            let offset = self.monitor_wire.scroll_monitor_by(delta_px);
                            action = format!("scroll:monitor={offset:.1}");
                        }
                    } else if self.monitor_wire.mode() == MonitorOverlay::WireInspector {
                        let lines = if has_dy {
                            self.consume_modal_scroll_lines(*dy)
                        } else {
                            0
                        };
                        if lines != 0 {
                            let offset = self.monitor_wire.scroll_wire_frames_by(-lines);
                            action = format!("scroll:wire_inspector={offset}");
                        }
                    } else if self.any_overlay_open() {
                        action = "scroll:blocked_by_modal".to_owned();
                    } else {
                        let layout = compute_v16_layout(
                            logical_width,
                            logical_height,
                            self.right_panel.is_open,
                        );
                        let delta_px = (-*dy * PANEL_SCROLL_PX_PER_LINE).clamp(-600.0, 600.0);
                        if point_in_v16_rect(layout.left_rail, *x, *y) && has_dy {
                            let lr = layout.left_rail;
                            let list_rect =
                                LeftRailState::v16_list_rect(Rect::new(lr[0], lr[1], lr[2], lr[3]));
                            let offset = self.left_rail.scroll_by_px(delta_px, list_rect.height);
                            action = format!("scroll:left_rail={offset:.1}");
                        } else if self.ctx_agent_input_active()
                            && layout.right_panel.is_some_and(|rp| {
                                self.right_panel
                                    .ctx_agent_terminal_rect(Rect::new(rp[0], rp[1], rp[2], rp[3]))
                                    .is_some_and(|term| {
                                        *x >= term.x
                                            && *x <= term.x + term.width
                                            && *y >= term.y
                                            && *y <= term.y + term.height
                                    })
                            })
                        {
                            self.sync_contextual_terminal_surface_rect((
                                logical_width,
                                logical_height,
                            ));
                            let mods = self.current_terminal_modifiers();
                            if let Some(sid) = self.focused_contextual_pty_session_id() {
                                let scroll_action =
                                    self.terminal_for_session_mut(&sid).map(|term| {
                                        let attached = term.is_attached();
                                        term.surface_mut().handle_scroll_precise(
                                            (*x, *y),
                                            *dx,
                                            *dy,
                                            mods,
                                            attached,
                                        )
                                    });
                                match scroll_action {
                                    Some(SurfaceScrollAction::None) | None => {}
                                    Some(SurfaceScrollAction::Accumulated) => {
                                        action = "scroll:ctx_agent_accum".to_owned();
                                    }
                                    Some(SurfaceScrollAction::Scrollback { offset }) => {
                                        action = format!("scroll:ctx_agent={offset}");
                                    }
                                    Some(SurfaceScrollAction::PtyBytes(bytes)) => {
                                        self.write_contextual_pty_or_mark_offline(&sid, &bytes);
                                        action = "scroll:ctx_agent_pty".to_owned();
                                    }
                                }
                            }
                        } else if let Some(rp) = layout
                            .right_panel
                            .filter(|rp| point_in_v16_rect(*rp, *x, *y) && has_dy)
                        {
                            let offset = self
                                .right_panel
                                .scroll_by_px(delta_px, Rect::new(rp[0], rp[1], rp[2], rp[3]));
                            action = format!("scroll:right_panel={offset:.1}");
                        } else if point_in_v16_rect(layout.terminal, *x, *y) {
                            let pane = Rect::new(
                                layout.terminal[0],
                                layout.terminal[1],
                                layout.terminal[2],
                                layout.terminal[3],
                            );
                            let grid_rect = self.terminal().grid_content_rect(pane);
                            self.terminal_mut()
                                .surface_mut()
                                .set_grid_content_rect(grid_rect);
                            let mods = self.current_terminal_modifiers();
                            let attached = self.terminal().is_attached();
                            let is_mouse_mode = attached
                                && !mods.shift
                                && self
                                    .terminal()
                                    .with_vt(|vt| vt.modes())
                                    .intersects(crate::terminal_vt::TermModes::MOUSE_MODE);
                            match self.terminal_mut().surface_mut().handle_scroll_precise(
                                (*x, *y),
                                *dx,
                                *dy,
                                mods,
                                attached,
                            ) {
                                SurfaceScrollAction::None => {}
                                SurfaceScrollAction::Accumulated => {
                                    action = "scroll:terminal_accum".to_owned();
                                }
                                SurfaceScrollAction::Scrollback { offset } => {
                                    action = format!("scroll:terminal={offset}");
                                }
                                SurfaceScrollAction::PtyBytes(bytes) => {
                                    self.write_pty_or_mark_offline(&bytes);
                                    action = if is_mouse_mode {
                                        "scroll:pty_mouse".to_owned()
                                    } else {
                                        "scroll:alt_screen_arrows".to_owned()
                                    };
                                }
                            }
                        }
                    }
                }
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action,
                    hit_target_id: hit,
                    point: Some((*x, *y)),
                })
            }
            InjectEvent::DropFiles {
                x,
                y,
                paths,
                target_id,
            } => {
                let pt = InputInjector::resolve_target_point(rects, *x, *y, target_id.as_deref())?;
                let (hit, action) = self.handle_dropped_files_with_rects(paths, pt, rects);
                Ok(DispatchedInput {
                    timestamp_ms: clock.now_ms(),
                    action,
                    hit_target_id: hit,
                    point: Some(pt),
                })
            }
            InjectEvent::HardwareKey { key_id, pressed } => Ok(DispatchedInput {
                timestamp_ms: clock.now_ms(),
                action: format!(
                    "hardware_key:{key_id}:{}",
                    if *pressed { "down" } else { "up" }
                ),
                hit_target_id: self.focused_id.clone(),
                point: None,
            }),
            InjectEvent::AudioFixture { path } => Ok(DispatchedInput {
                timestamp_ms: clock.now_ms(),
                action: format!("audio_fixture:{path}"),
                hit_target_id: self.focused_id.clone(),
                point: None,
            }),
            _ => Err(RenderError::Ctl(CtlError::InvalidParams(
                "unsupported InjectEvent variant for BoringShell".into(),
            ))),
        }
    }

    fn mark_active_session_offline_if_needed(&mut self) {
        if !self.terminal().is_attached() {
            let was_offline = Self::session_offline_banner_visible(self.terminal());
            let mut tele = *self.terminal().telemetry();
            tele.link_offline = true;
            self.terminal_mut().set_telemetry(tele);
            if Self::session_offline_banner_visible(self.terminal()) != was_offline {
                let _ = self.sync_terminal_grid_for_current_viewport();
            }
        }
    }

    fn write_pty_or_mark_offline(&mut self, bytes: &[u8]) {
        if !self.active_accepts_pty_input() {
            return;
        }
        if let Err(err) = self.terminal_mut().send_input(bytes) {
            eprintln!("owo-mux pty write error: {err}");
            self.mark_active_session_offline_if_needed();
        } else {
            self.record_cursor_activity(self.last_shell_now_ms);
        }
    }

    fn paste_pty_or_mark_offline(&mut self, text: &str) {
        if !self.active_accepts_pty_input() {
            return;
        }
        if let Err(err) = self.terminal_mut().send_paste(text) {
            eprintln!("owo-mux pty paste error: {err}");
            self.mark_active_session_offline_if_needed();
        } else {
            self.record_cursor_activity(self.last_shell_now_ms);
        }
    }

    fn compute_session_drop_target(
        &self,
        rects: &[LayoutRect],
        pointer_x: f64,
        pointer_y: f64,
        hit: Option<&str>,
    ) -> Option<DropTarget> {
        if let Some(folder) = hit.and_then(|h| {
            h.strip_prefix("folder_hdr_")
                .or_else(|| h.strip_prefix("folder_empty_"))
                .or_else(|| h.strip_prefix("folder_delete_"))
        }) {
            return Some(DropTarget::IntoFolder(folder.to_owned()));
        }

        if let Some(sid) = hit.and_then(|h| {
            h.strip_prefix("session_tile_")
                .or_else(|| h.strip_prefix("session_close_"))
                .or_else(|| h.strip_prefix("session_avatar_"))
                .or_else(|| h.strip_prefix("session_reconnect_"))
        }) {
            if let Some(target_sess) = self.left_rail.sessions().iter().find(|s| s.id == sid) {
                let tile_id = format!("session_tile_{sid}");
                let rel_y = rects
                    .iter()
                    .find(|r| r.id == tile_id && r.height > 0.0)
                    .map_or(0.5, |r| ((pointer_y - r.y) / r.height).clamp(0.0, 1.0));

                if target_sess.is_ungrouped() {
                    let ungrouped_idx = self
                        .left_rail
                        .sessions()
                        .iter()
                        .filter(|s| s.is_ungrouped())
                        .position(|s| s.id == sid)
                        .unwrap_or(0);
                    if rel_y < 0.25 {
                        return Some(DropTarget::ReorderSlot {
                            folder: None,
                            insert_index: ungrouped_idx,
                        });
                    }
                    if rel_y > 0.75 {
                        return Some(DropTarget::ReorderSlot {
                            folder: None,
                            insert_index: ungrouped_idx + 1,
                        });
                    }
                    if self.left_rail.dragged_session_id() != Some(sid) {
                        return Some(DropTarget::GroupWithSession(sid.to_owned()));
                    }
                    return Some(DropTarget::ReorderSlot {
                        folder: None,
                        insert_index: ungrouped_idx,
                    });
                }

                let folder = target_sess.folder.clone();
                let folder_idx = self
                    .left_rail
                    .sessions()
                    .iter()
                    .filter(|s| s.folder == folder)
                    .position(|s| s.id == sid)
                    .unwrap_or(0);
                return Some(DropTarget::ReorderSlot {
                    folder: Some(folder),
                    insert_index: if rel_y >= 0.5 {
                        folder_idx + 1
                    } else {
                        folder_idx
                    },
                });
            }
        }

        // Open areas inside the left rail list: distinguish gaps inside a folder from the
        // top-level root area outside any folder (which ungroups the dragged session).
        let rail = rects.iter().find(|r| r.id == "left_rail")?;
        if pointer_x < rail.x
            || pointer_x > rail.x + rail.width
            || pointer_y < rail.y
            || pointer_y > rail.y + rail.height
        {
            return None;
        }
        let list_top = rects
            .iter()
            .find(|r| r.id == "habitat_stage")
            .map_or(rail.y, |r| r.y + r.height);
        let list_bottom = rects
            .iter()
            .find(|r| r.id == "keybar" || r.id == "keycap_k")
            .map_or(rail.y + rail.height, |r| r.y);
        if pointer_y < list_top || pointer_y > list_bottom {
            return None;
        }

        // Check gaps between tiles inside any expanded folder.
        for folder in self.left_rail.folders() {
            if folder.collapsed {
                continue;
            }
            let hdr_id = format!("folder_hdr_{}", folder.id);
            let Some(hdr_rect) = rects.iter().find(|r| r.id == hdr_id) else {
                continue;
            };
            let tile_rects: Vec<&LayoutRect> = self
                .left_rail
                .sessions()
                .iter()
                .filter(|s| s.folder == folder.id)
                .filter_map(|s| {
                    let tid = format!("session_tile_{}", s.id);
                    rects.iter().find(|r| r.id == tid)
                })
                .collect();
            let Some(last_r) = tile_rects.last() else {
                continue;
            };
            if pointer_y >= hdr_rect.y && pointer_y <= last_r.y + last_r.height {
                let slot = tile_rects
                    .iter()
                    .position(|r| pointer_y < r.y + r.height * 0.5)
                    .unwrap_or(tile_rects.len());
                return Some(DropTarget::ReorderSlot {
                    folder: Some(folder.id.clone()),
                    insert_index: slot,
                });
            }
        }

        // Otherwise, in optional-folders (live) mode resolve a top-level ungrouped slot
        // (root area outside any folder); in mandatory-folder demo mode cancel cleanly.
        if !self.left_rail.optional_folders() {
            return None;
        }
        let ungrouped_rects: Vec<&LayoutRect> = self
            .left_rail
            .sessions()
            .iter()
            .filter(|s| s.is_ungrouped())
            .filter_map(|s| {
                let tid = format!("session_tile_{}", s.id);
                rects.iter().find(|r| r.id == tid)
            })
            .collect();
        let ungrouped_slot = ungrouped_rects
            .iter()
            .position(|r| pointer_y < r.y + r.height * 0.5)
            .unwrap_or(ungrouped_rects.len());
        Some(DropTarget::ReorderSlot {
            folder: None,
            insert_index: ungrouped_slot,
        })
    }

    fn close_all_overlays(&mut self) {
        self.active_overlay = ActiveOverlay::None;
        self.top_bar.close_popovers();
        self.settings.close();
        self.terminal_mut().surface_mut().close_search();
        self.command_palette_query.clear();
        self.command_palette_selected_idx = 0;
        self.command_palette_scroll = 0;
        self.helper_focused_chip = None;
        self.helper_selecting = false;
        self.ctx_agent_selecting = false;
        self.session_picker_name_editor.clear();
        self.session_picker_name_selecting = false;
        self.session_picker_preset_creator = None;
        if self.focused_id.as_deref() == Some("session_picker_name_input") {
            self.focused_id = None;
        }
        self.right_panel.close_ticket();
        self.monitor_wire.close();
        self.wire_scrub_dragging = false;
        self.clear_keycap_flash();
    }

    fn open_session_picker(&mut self) {
        let _ = self.left_rail.cancel_inline_edit();
        self.close_all_overlays();
        self.active_overlay = ActiveOverlay::SessionPicker;
        self.session_picker_idx = 0;
        self.session_picker_name_editor.clear();
        self.session_picker_name_selecting = false;
        self.session_picker_preset_creator = None;
        self.focused_id = Some("session_picker_name_input".to_owned());
    }

    fn open_session_preset_creator(&mut self) {
        let seed_name = self.session_picker_name_editor.text().to_owned();
        self.session_picker_preset_creator = Some(PresetCreatorDraft::new(&seed_name));
        self.focused_id = Some("session_picker_preset_name".to_owned());
    }

    fn edit_session_preset(&mut self, id: &str) -> String {
        if self.is_session_picker_open() && self.session_picker_preset_creator.is_none() {
            if let Some(preset) = self.custom_session_presets.iter().find(|p| p.id == id) {
                self.session_picker_preset_creator = Some(PresetCreatorDraft::edit(
                    preset,
                    self.default_session_preset() == Some(id),
                ));
                self.focused_id = Some("session_picker_preset_name".into());
                return format!("session_picker_preset:edit:{id}");
            }
        }
        "session_picker_preset:unavailable".into()
    }

    fn commit_session_preset_creator(&mut self, now_ms: u64) -> String {
        let Some(draft) = self.session_picker_preset_creator.as_ref() else {
            return "session_picker_preset:none".to_owned();
        };
        let set_default = draft.set_as_default;
        match draft.to_preset(&self.custom_session_presets, &self.agent_registry) {
            Ok(preset) => {
                let id = preset.id.clone();
                match self.upsert_custom_session_preset(preset, set_default, now_ms) {
                    Ok(()) => {
                        if !set_default && self.default_session_preset() == Some(id.as_str()) {
                            self.set_default_session_preset(None, now_ms);
                        }
                        self.session_picker_preset_creator = None;
                        self.session_picker_name_editor.clear();
                        self.session_picker_idx = 0;
                        self.focused_id = Some("session_picker_name_input".to_owned());
                        format!("session_picker_preset:saved:{id}")
                    }
                    Err(err) => {
                        if let Some(d) = self.session_picker_preset_creator.as_mut() {
                            d.error = Some(err.to_string());
                        }
                        "session_picker_preset:error".to_owned()
                    }
                }
            }
            Err(err) => {
                if let Some(d) = self.session_picker_preset_creator.as_mut() {
                    d.error = Some(err.to_string());
                }
                "session_picker_preset:error".to_owned()
            }
        }
    }

    /// Cycles the active left-rail session by `delta` (`+1` next, `-1` previous),
    /// scrolls the newly selected session into view, and synchronizes the terminal pane.
    pub fn cycle_session(&mut self, delta: isize) -> Option<String> {
        let next_id = self.left_rail.cycle_session(delta)?;
        self.finish_selection();
        Some(next_id)
    }

    pub(crate) fn select_session(&mut self, id: &str) -> bool {
        if !self.left_rail.select_session(id) {
            return false;
        }
        self.finish_selection();
        true
    }

    pub(crate) fn prompt_jump(&mut self, direction: PromptJumpDirection) -> PromptJumpResult {
        self.terminal_mut().surface_mut().prompt_jump(direction)
    }

    pub(crate) fn select_command_output(&mut self, vis_row: Option<usize>) -> Option<String> {
        self.terminal_mut()
            .surface_mut()
            .select_command_output(vis_row)
    }

    fn active_session_opt(&self) -> Option<String> {
        let sid = self.left_rail.active_session_id();
        (!sid.is_empty()).then(|| sid.to_owned())
    }

    fn request_selection(&mut self, intent: SessionIntent) -> bool {
        match &self.session_control {
            SessionControl::Fixture => {
                return match intent {
                    SessionIntent::Next => self.cycle_session(1).is_some(),
                    SessionIntent::Previous => self.cycle_session(-1).is_some(),
                    SessionIntent::Select(id) => self.select_session(&id),
                    SessionIntent::PromptJump { direction, .. } => {
                        self.prompt_jump(direction).jumped
                    }
                    SessionIntent::SelectOutput { row, .. } => {
                        self.select_command_output(row).is_some()
                    }
                };
            }
            SessionControl::Offline => {}
            SessionControl::AutoRepeat => return false,
            SessionControl::Connected(sender) => {
                if sender.try_send((self.last_shell_now_ms, intent)).is_ok() {
                    return true;
                }
            }
        }
        eprintln!("OwO Control unavailable or busy. Session selection unchanged.");
        false
    }

    /// Require a broker even while an interactive window starts offline.
    pub fn require_selection_control(&mut self) {
        self.session_control = SessionControl::Offline;
    }

    fn request_cycle(&mut self, delta: isize) {
        self.request_selection(if delta < 0 {
            SessionIntent::Previous
        } else {
            SessionIntent::Next
        });
    }

    fn finish_selection(&mut self) {
        self.session_selection_initialized = true;
        let (w, h) = self.last_viewport;
        let lr = compute_v16_layout(w, h, self.right_panel.is_open).left_rail;
        let list_rect = LeftRailState::v16_list_rect(Rect::new(lr[0], lr[1], lr[2], lr[3]));
        self.left_rail
            .ensure_active_session_visible(list_rect.height);
        self.sync_terminal_session();
        self.anim_dirty = true;
    }

    fn enqueue_dissolved_folder_deletes(&mut self) {
        for folder_id in self.left_rail.take_dissolved_folder_ids() {
            self.lock_outbox()
                .pty_actions
                .push(PtyShellAction::DeleteFolder { folder_id });
        }
    }

    fn enqueue_created_folder(&mut self, folder_id: &str) {
        if let Some((idx, folder)) = self
            .left_rail
            .folders()
            .iter()
            .enumerate()
            .find(|(_, f)| f.id == folder_id)
        {
            self.lock_outbox()
                .pty_actions
                .push(PtyShellAction::CreateFolder {
                    folder_id: folder.id.clone(),
                    name: folder.name.clone(),
                    sort_order: i64::try_from(idx).unwrap_or(0),
                });
        }
    }

    fn sync_terminal_session(&mut self) {
        self.sync_terminal_session_inner(true);
    }

    fn sync_terminal_session_inner(&mut self, allow_reconnect: bool) {
        let active = self.left_rail.active_session_id().to_owned();
        if self.terminal().session_id() != active {
            self.link_press = None;
            self.lock_outbox().hyperlink_open = None;
            self.output_select_press = false;
        }
        if active.is_empty() {
            self.terminal_mut().surface_mut().reset_transient_gestures();
            self.terminal_mut().detach_stream();
            let cols = self.terminal().with_vt(|vt| vt.cols());
            let rows = self.terminal().with_vt(|vt| vt.rows());
            let active_metrics = self.terminal().surface().cell_metrics();
            let host_tele = *self.terminal().telemetry();
            let empty_term = self.workspace.ensure_session("");
            let _ = empty_term.resize(cols, rows);
            empty_term.surface_mut().set_cell_metrics(active_metrics);
            empty_term.set_session_name(String::new());
            empty_term.set_telemetry(TelemetryStripData {
                ctx_pct: None,
                five_h_pct: None,
                seven_d_pct: None,
                pace_delta_pct: None,
                cpu_pct: host_tele.cpu_pct,
                ram_pct: host_tele.ram_pct,
                ssd_pct: host_tele.ssd_pct,
                link_offline: false,
            });
            let _ = self.workspace.select_active("");
            self.sync_contextual_pool_activity();
            if self.live_workspace {
                self.monitor_wire.set_live_pty_info(None, None);
            }
            self.sync_print_context_agent();
            return;
        }
        let (vp_w, vp_h) = self.last_viewport;
        let grid_before = self.terminal_grid_for_current_state(vp_w, vp_h);
        let active_meta = self.left_rail.active_session().cloned();
        if self.terminal().session_id() == active {
            if let Some(ref s) = active_meta {
                let eff = self.left_rail.effective_session_title(s).to_owned();
                self.terminal_mut().set_session_name(eff);
                self.terminal_mut().set_link_state(s.link_state);
            }
            self.sync_active_agent_telemetry();
            if self.terminal_grid_for_current_state(vp_w, vp_h) != grid_before {
                let _ = self.sync_terminal_grid_for_current_viewport();
            }
            self.sync_print_context_agent();
            return;
        }

        let cols = self.terminal().with_vt(|vt| vt.cols());
        let rows = self.terminal().with_vt(|vt| vt.rows());
        let active_metrics = self.terminal().surface().cell_metrics();
        let host_tele = *self.terminal().telemetry();
        let prev_id = self.terminal().session_id().to_owned();
        self.terminal_mut().surface_mut().reset_transient_gestures();

        if self.workspace.session(&active).is_some() {
            let cached = self.workspace.ensure_session(&active);
            cached.surface_mut().set_cell_metrics(active_metrics);
            let _ = cached.resize(cols, rows);
            let mut t = *cached.telemetry();
            t.cpu_pct = host_tele.cpu_pct;
            t.ram_pct = host_tele.ram_pct;
            t.ssd_pct = host_tele.ssd_pct;
            cached.set_telemetry(t);
        } else {
            let fresh = self.workspace.ensure_session(&active);
            let _ = fresh.resize(cols, rows);
            fresh.surface_mut().set_cell_metrics(active_metrics);
            let (five_h_pct, seven_d_pct, pace_delta_pct) = if self.live_workspace {
                (None, None, None)
            } else {
                (
                    active_meta
                        .as_ref()
                        .filter(|s| s.kind.is_agent("claude") || s.kind.is_agent("agy"))
                        .map(|_| host_tele.five_h_pct.unwrap_or(28)),
                    active_meta
                        .as_ref()
                        .filter(|s| s.kind.is_agent("claude") || s.kind.is_agent("agy"))
                        .map(|_| host_tele.seven_d_pct.unwrap_or(46)),
                    None,
                )
            };
            fresh.set_telemetry(TelemetryStripData {
                ctx_pct: active_meta.as_ref().and_then(|s| s.ctx_pct),
                five_h_pct,
                seven_d_pct,
                pace_delta_pct,
                cpu_pct: host_tele.cpu_pct,
                ram_pct: host_tele.ram_pct,
                ssd_pct: host_tele.ssd_pct,
                link_offline: false,
            });
        }

        let _ = self.workspace.select_active(&active);
        self.sync_contextual_pool_activity();
        let pooled_disconnected = if self.terminal().is_pooled() {
            let _ = self.terminal_mut().sync_pooled_output();
            !self.terminal().is_attached()
        } else {
            false
        };
        if !prev_id.is_empty() && !self.left_rail.sessions().iter().any(|s| s.id == prev_id) {
            let _ = self.workspace.remove_session(&prev_id);
        }
        if let Some(ref s) = active_meta {
            let eff = self.left_rail.effective_session_title(s).to_owned();
            self.terminal_mut().set_session_name(eff);
            if !pooled_disconnected {
                self.terminal_mut().set_link_state(s.link_state);
            }
        }
        self.sync_active_agent_telemetry();
        let theme = self.resolved_theme();
        Self::apply_session_theme(self.terminal_mut(), &theme);
        if self.terminal_grid_for_current_state(vp_w, vp_h) != grid_before {
            let _ = self.sync_terminal_grid_for_current_viewport();
        }
        if self.terminal().is_attached() {
            let target_cols = self.terminal().with_vt(|vt| vt.cols());
            let target_rows = self.terminal().with_vt(|vt| vt.rows());
            if self.synced_pty_dims.get(&active).copied() != Some((target_cols, target_rows)) {
                self.push_resize_session_action(active.clone(), target_cols, target_rows);
            }
        }
        if self.live_workspace {
            let live_sid = self.terminal().session_id().to_owned();
            let live_fd = self.terminal().attached_fd();
            self.monitor_wire.set_live_pty_info(Some(live_sid), live_fd);
        }
        let active_is_non_pty = active_meta.as_ref().is_some_and(|s| s.kind.is_non_pty());
        if allow_reconnect
            && !active_is_non_pty
            && self.live_pty_enabled
            && !self.terminal().is_attached()
            && self.terminal().link_state() != SessionLinkState::Disconnected
        {
            self.lock_outbox()
                .pty_actions
                .push(PtyShellAction::ReconnectActive { session_id: active });
        }
        self.sync_print_context_agent();
    }

    fn spawn_live_local_session(
        &mut self,
        dir: PathBuf,
        agent: &str,
        custom_name: Option<&str>,
    ) -> String {
        self.spawn_live_local_session_in_folder(dir, agent, custom_name, None)
    }

    fn spawn_live_local_session_in_folder(
        &mut self,
        dir: PathBuf,
        agent: &str,
        custom_name: Option<&str>,
        folder: Option<&str>,
    ) -> String {
        let home_dir = self.home_dir.as_deref();
        let env_user = self.env_username.as_deref();
        let ws = session_workspace_label_for_cwd(&dir, home_dir);
        let host = self.local_hostname.clone();
        let agent_slug = if is_valid_agent_kind(agent) {
            agent
        } else {
            "shell"
        };
        let explicit_custom = custom_name.map(str::trim).filter(|s| !s.is_empty());
        let title = if let Some(name) = explicit_custom {
            name.to_owned()
        } else {
            fallback_session_label_for_cwd(Some(&dir), agent_slug, home_dir, env_user)
        };
        let id = self
            .left_rail
            .create_live_shell_session(folder, &title, &host, &ws);
        if explicit_custom.is_some() {
            let _ = self.left_rail.set_session_title_pinned(&id, true);
        }
        if agent_slug != "shell" {
            let folders = self.left_rail.folders().to_vec();
            let mut sessions = self.left_rail.sessions().to_vec();
            if let Some(item) = sessions.iter_mut().find(|s| s.id == id) {
                item.agent_type = agent_slug.to_owned();
                item.kind = SessionKind::from_agent_type(agent_slug);
            }
            self.left_rail
                .replace_sessions(folders, sessions, Some(&id));
        }
        let assigned_folder_id = self
            .left_rail
            .sessions()
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.folder_id().map(ToOwned::to_owned));
        let cwd_str = dir.to_string_lossy().into_owned();
        let _ = self.session_ledger.mark_tracked(&id);
        let _ = self.session_ledger.seed_cwd(&id, dir);
        self.sync_terminal_session_inner(false);
        let program = if agent_slug == "shell" {
            None
        } else {
            Some(agent_slug.to_owned())
        };
        let create_cols = self.terminal().with_vt(|vt| vt.cols());
        let create_rows = self.terminal().with_vt(|vt| vt.rows());
        self.lock_outbox()
            .pty_actions
            .push(PtyShellAction::CreateSession {
                preset_id: None,
                session_id: id.clone(),
                title: title.clone(),
                folder_id: assigned_folder_id,
                cols: create_cols,
                rows: create_rows,
                cwd: Some(cwd_str),
                host_id: None,
                transport: None,
                ssh_target: None,
                agent: Some(agent_slug.to_owned()),
                program,
                args: Vec::new(),
            });
        let now_ms = self.last_shell_now_ms;
        self.queue_mux_buddy_event("mux.session_created", &title, Some(&id), None, now_ms);
        id
    }

    fn spawn_live_remote_session(
        &mut self,
        host: &LiveRemoteHostSlot,
        agent: &str,
        custom_name: Option<&str>,
    ) -> String {
        let agent_slug = if is_valid_agent_kind(agent) {
            agent
        } else {
            "shell"
        };
        let ws = host.target.as_deref().unwrap_or(host.host_id.as_str());
        let title = if let Some(name) = custom_name {
            name.to_owned()
        } else if agent_slug == "shell" {
            host.host_id.clone()
        } else {
            format!("{agent_slug} · {}", host.host_id)
        };
        let id = self
            .left_rail
            .create_live_shell_session(None, &title, &host.host_id, ws);
        if agent_slug != "shell" {
            let folders = self.left_rail.folders().to_vec();
            let mut sessions = self.left_rail.sessions().to_vec();
            if let Some(item) = sessions.iter_mut().find(|s| s.id == id) {
                item.agent_type = agent_slug.to_owned();
                item.kind = SessionKind::from_agent_type(agent_slug);
            }
            self.left_rail
                .replace_sessions(folders, sessions, Some(&id));
        }
        let _ = self.session_ledger.mark_tracked(&id);
        self.sync_terminal_session_inner(false);
        let create_cols = self.terminal().with_vt(|vt| vt.cols());
        let create_rows = self.terminal().with_vt(|vt| vt.rows());
        self.lock_outbox()
            .pty_actions
            .push(PtyShellAction::CreateSession {
                preset_id: None,
                session_id: id.clone(),
                title: title.clone(),
                folder_id: None,
                cols: create_cols,
                rows: create_rows,
                cwd: None,
                host_id: Some(host.host_id.clone()),
                transport: Some(host.transport.clone()),
                ssh_target: host.target.clone(),
                agent: Some(agent_slug.to_owned()),
                program: None,
                args: Vec::new(),
            });
        let now_ms = self.last_shell_now_ms;
        self.queue_mux_buddy_event("mux.session_created", &title, Some(&id), None, now_ms);
        id
    }

    fn spawn_preset_or_agent_session(
        &mut self,
        preset_id: &str,
        default_title: &str,
        raw_agent_slug: &str,
        custom_name: Option<&str>,
        folder: Option<&str>,
        now_ms: u64,
    ) -> String {
        self.last_shell_now_ms = self.last_shell_now_ms.max(now_ms);
        // The owner resolves the actual workspace at launch. Keep the source
        // cwd for current-directory presets until the create reply arrives.
        let dir = self.active_session_cwd().to_path_buf();
        let ws = workspace_name_from_cwd(&dir);
        let host = self.local_hostname.clone();
        let agent_slug = if is_valid_agent_kind(raw_agent_slug) {
            raw_agent_slug
        } else {
            "shell"
        };
        let title = custom_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_title)
            .to_owned();
        let id = self
            .left_rail
            .create_live_shell_session(folder, &title, &host, &ws);
        if agent_slug != "shell" {
            let folders = self.left_rail.folders().to_vec();
            let mut sessions = self.left_rail.sessions().to_vec();
            if let Some(item) = sessions.iter_mut().find(|s| s.id == id) {
                item.agent_type = agent_slug.to_owned();
                item.kind = SessionKind::from_agent_type(agent_slug);
            }
            self.left_rail
                .replace_sessions(folders, sessions, Some(&id));
        }
        let assigned_folder_id = self
            .left_rail
            .sessions()
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.folder_id().map(ToOwned::to_owned));
        let cwd_str = dir.to_string_lossy().into_owned();
        let _ = self.session_ledger.mark_tracked(&id);
        let _ = self.session_ledger.seed_cwd(&id, dir);
        self.sync_terminal_session_inner(false);
        let create_cols = self.terminal().with_vt(|vt| vt.cols());
        let create_rows = self.terminal().with_vt(|vt| vt.rows());
        self.lock_outbox()
            .pty_actions
            .push(PtyShellAction::CreateSession {
                preset_id: Some(preset_id.to_owned()),
                session_id: id.clone(),
                title: title.clone(),
                folder_id: assigned_folder_id,
                cols: create_cols,
                rows: create_rows,
                cwd: Some(cwd_str),
                host_id: None,
                transport: None,
                ssh_target: None,
                agent: Some(agent_slug.to_owned()),
                program: None,
                args: Vec::new(),
            });
        self.queue_mux_buddy_event("mux.session_created", &title, Some(&id), None, now_ms);
        id
    }

    fn spawn_custom_session_preset(
        &mut self,
        preset: &CustomSessionPreset,
        custom_name: Option<&str>,
        folder: Option<&str>,
        now_ms: u64,
    ) -> String {
        self.spawn_preset_or_agent_session(
            &preset.id,
            &preset.name,
            &preset.agent_kind,
            custom_name,
            folder,
            now_ms,
        )
    }

    fn spawn_registered_agent_session(
        &mut self,
        manifest: &AgentManifest,
        custom_name: Option<&str>,
        folder: Option<&str>,
        now_ms: u64,
    ) -> String {
        self.spawn_preset_or_agent_session(
            &manifest.id,
            manifest.effective_short_label(),
            &manifest.id,
            custom_name,
            folder,
            now_ms,
        )
    }

    fn spawn_quick_session(&mut self, now_ms: u64) -> String {
        self.spawn_quick_session_in_folder(None, now_ms)
    }

    fn spawn_quick_session_in_folder(&mut self, folder: Option<&str>, now_ms: u64) -> String {
        self.last_shell_now_ms = self.last_shell_now_ms.max(now_ms);
        if let Some(default_id) = self.default_session_preset.clone() {
            if !default_id.is_empty() && default_id != "shell" {
                if let Some(preset) = self
                    .custom_session_presets
                    .iter()
                    .find(|p| p.id == default_id)
                    .cloned()
                {
                    return self.spawn_custom_session_preset(&preset, None, folder, now_ms);
                }
                let maybe_manifest = self
                    .custom_picker_agents()
                    .find(|m| m.id == default_id)
                    .cloned();
                if let Some(manifest) = maybe_manifest {
                    return self.spawn_registered_agent_session(&manifest, None, folder, now_ms);
                }
            }
        }
        if self.live_workspace {
            let dir = self.active_session_cwd().to_path_buf();
            return self.spawn_live_local_session_in_folder(dir, "shell", None, folder);
        }
        let id = self.left_rail.create_quick_session(folder);
        let assigned_folder_id = self
            .left_rail
            .sessions()
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.folder_id().map(ToOwned::to_owned));
        self.sync_terminal_session_inner(false);
        let create_cols = self.terminal().with_vt(|vt| vt.cols());
        let create_rows = self.terminal().with_vt(|vt| vt.rows());
        self.lock_outbox()
            .pty_actions
            .push(PtyShellAction::CreateSession {
                preset_id: None,
                session_id: id.clone(),
                title: id.clone(),
                folder_id: assigned_folder_id,
                cols: create_cols,
                rows: create_rows,
                cwd: None,
                host_id: None,
                transport: None,
                ssh_target: None,
                agent: Some("shell".to_owned()),
                program: None,
                args: Vec::new(),
            });
        self.queue_mux_buddy_event("mux.session_created", &id, Some(&id), None, now_ms);
        self.monitor_wire.record_wire_frame(
            now_ms,
            "owo-mux",
            "owod",
            "service.call",
            68,
            96,
            json!({ "service_id": "ptyd", "action": "session_create", "session": id }),
        );
        id
    }

    fn open_core_v2_session(&mut self, template_id: &str, now_ms: u64) -> String {
        let custom_name = {
            let raw = self.session_picker_name_editor.take_text();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        };
        self.active_overlay = ActiveOverlay::None;
        self.session_picker_name_selecting = false;
        self.session_picker_preset_creator = None;
        if let Some(custom_id) = template_id.strip_prefix("custom-") {
            if let Some(preset) = self
                .custom_session_presets
                .iter()
                .find(|p| p.id == custom_id)
                .cloned()
            {
                self.session_picker_agent_id = preset.agent_kind.clone();
                let id =
                    self.spawn_custom_session_preset(&preset, custom_name.as_deref(), None, now_ms);
                return format!("session_picker:spawn:{id}");
            }
            return format!("session_picker:unknown:{template_id}");
        }
        if let Some(agent_id) = template_id.strip_prefix("agent-") {
            let maybe_manifest = self
                .custom_picker_agents()
                .find(|m| m.id == agent_id)
                .cloned();
            if let Some(manifest) = maybe_manifest {
                self.session_picker_agent_id = manifest.id.clone();
                let id = self.spawn_registered_agent_session(
                    &manifest,
                    custom_name.as_deref(),
                    None,
                    now_ms,
                );
                return format!("session_picker:spawn:{id}");
            }
            return format!("session_picker:unknown:{template_id}");
        }
        if let Some(device_id) = template_id.strip_prefix("live-print-") {
            return self.focus_print_picker_entry(device_id);
        }
        if self.live_workspace {
            if let Some(host_id) = template_id.strip_prefix("live-host-") {
                if let Some(host) = self
                    .live_remote_hosts
                    .iter()
                    .find(|h| h.host_id == host_id)
                    .cloned()
                {
                    let id = self.spawn_live_remote_session(&host, "shell", custom_name.as_deref());
                    return format!("session_picker:spawn:{id}");
                }
                return format!("session_picker:unknown:{template_id}");
            }
            if let Some(service_id) = template_id.strip_prefix("live-plugin-") {
                if let Some(plugin) = self
                    .live_plugin_slots
                    .iter()
                    .find(|p| p.service_id == service_id)
                    .cloned()
                {
                    if (plugin.surface_kind.as_deref() == Some("print")
                        || plugin.icon_key.as_deref() == Some("print"))
                        && plugin.running
                    {
                        let target_dev = self
                            .active_print_view()
                            .map(|v| v.device_id.clone())
                            .or_else(|| {
                                self.live_print_picker_entries()
                                    .first()
                                    .map(|(dev, _, _)| (*dev).to_owned())
                            });
                        if let Some(dev_id) = target_dev {
                            return self.focus_print_picker_entry(&dev_id);
                        }
                    }
                    // If a live/in-flight docked ExternalApp tile (e.g. `osrs:*`) already exists,
                    // focus it; errored tiles fall through to retry `launch`.
                    let existing_ext_sid = self
                        .left_rail
                        .sessions()
                        .iter()
                        .find(|s| {
                            s.kind
                                .external_app_service_id()
                                .is_some_and(|svc| svc.eq_ignore_ascii_case(&plugin.service_id))
                                && s.status != SessionStatus::Error
                                && self
                                    .surfaces
                                    .external_views()
                                    .get(&s.id)
                                    .is_none_or(|v| v.is_focusable_running())
                        })
                        .map(|s| s.id.clone())
                        .or_else(|| {
                            self.surfaces
                                .external_views()
                                .values()
                                .find(|v| {
                                    v.service_id.eq_ignore_ascii_case(&plugin.service_id)
                                        && v.is_focusable_running()
                                })
                                .map(|v| v.session_id.clone())
                        });
                    if let Some(ext_sid) = existing_ext_sid {
                        if !self.left_rail.sessions().iter().any(|s| s.id == ext_sid) {
                            if let Some(view) =
                                self.surfaces.external_views().get(&ext_sid).cloned()
                            {
                                self.left_rail.upsert_surface_tile(
                                    crate::surface_registry::external_tile_projection(&view),
                                );
                            }
                        }
                        if self.request_selection(SessionIntent::Select(ext_sid.clone())) {
                            if let Some(pid) = self.active_external_pid() {
                                self.lock_outbox().external_activate_pid = Some(pid);
                            }
                            return format!("session_picker:focus:{ext_sid}");
                        }
                        return format!("session_picker:focus_blocked:{ext_sid}");
                    }
                    // Surfaces that declare `start_without_launch_action` cold-start via `service.start`.
                    // External-app surfaces keep `launch_action` so `owod` cold-start delivers start + launch.
                    let action = if plugin.start_without_launch_action && !plugin.running {
                        None
                    } else if plugin.surface_kind.as_deref() == Some("external_app") {
                        plugin
                            .launch_action
                            .clone()
                            .or_else(|| Some("launch".to_owned()))
                    } else {
                        plugin.launch_action.clone()
                    };
                    self.lock_outbox()
                        .pty_actions
                        .push(PtyShellAction::LaunchPlugin {
                            service_id: plugin.service_id.clone(),
                            action,
                        });
                    return format!("session_picker:plugin:{}", plugin.service_id);
                }
                return format!("session_picker:unknown:{template_id}");
            }
            let dir = match template_id {
                "live-local-cwd" => self.active_session_cwd().to_path_buf(),
                "live-workspace" => self.workspace_root_cwd.clone(),
                "live-home" => user_home_dir().unwrap_or_else(|| self.workspace_root_cwd.clone()),
                _ => return format!("session_picker:unknown:{template_id}"),
            };
            self.session_picker_agent_id = "shell".to_owned();
            let id = self.spawn_live_local_session(dir, "shell", custom_name.as_deref());
            return format!("session_picker:spawn:{id}");
        }
        let Some(tpl) = CORE_V2_SESSIONS.iter().find(|t| t.id == template_id) else {
            return format!("session_picker:unknown:{template_id}");
        };
        if custom_name.is_none() && self.left_rail.sessions().iter().any(|s| s.id == tpl.id) {
            self.request_selection(SessionIntent::Select(tpl.id.to_owned()));
            return format!("session_picker:focus:{}", tpl.id);
        }

        let mut folders = self.left_rail.folders().to_vec();
        let tpl_folder_id = if let Some(existing) = folders
            .iter()
            .find(|f| f.id == tpl.folder || f.name == tpl.folder)
        {
            existing.id.clone()
        } else {
            folders.push(FolderGroup {
                id: tpl.folder.to_owned(),
                name: tpl.folder.to_owned(),
                collapsed: false,
            });
            tpl.folder.to_owned()
        };
        let mut sessions = self.left_rail.sessions().to_vec();
        let next_id = if sessions.iter().any(|s| s.id == tpl.id) {
            let mut n = 2usize;
            loop {
                let candidate = format!("{}-{n}", tpl.id);
                if !sessions.iter().any(|s| s.id == candidate) {
                    break candidate;
                }
                n += 1;
            }
        } else {
            tpl.id.to_owned()
        };
        let display_name = custom_name.unwrap_or_else(|| tpl.name.to_owned());
        sessions.push(SessionItem {
            id: next_id.clone(),
            name: display_name.clone(),
            folder: tpl_folder_id.clone(),
            host: tpl.host.to_owned(),
            workspace: tpl.workspace.to_owned(),
            agent_type: tpl.agent_type.to_owned(),
            kind: SessionKind::from_agent_type(tpl.agent_type),
            status: SessionStatus::Running,
            link_state: SessionLinkState::Connected,
            disconnected: false,
            ctx_pct: tpl.default_ctx,
            buddy_id: tpl.buddy_id.to_owned(),
            hat: BuddyHat::None,
            accessory: BuddyAccessory::None,
            dynamic_title: None,
            title_pinned: false,
        });
        let _ = self.session_ledger.mark_tracked(&next_id);
        self.left_rail
            .replace_sessions(folders, sessions, Some(&next_id));
        self.sync_terminal_session_inner(false);
        let create_cols = self.terminal().with_vt(|vt| vt.cols());
        let create_rows = self.terminal().with_vt(|vt| vt.rows());
        self.lock_outbox()
            .pty_actions
            .push(PtyShellAction::CreateSession {
                preset_id: None,
                session_id: next_id.clone(),
                title: display_name.clone(),
                folder_id: Some(tpl_folder_id),
                cols: create_cols,
                rows: create_rows,
                cwd: None,
                host_id: None,
                transport: None,
                ssh_target: None,
                agent: Some(tpl.agent_type.to_owned()),
                program: None,
                args: Vec::new(),
            });
        self.queue_mux_buddy_event(
            "mux.session_created",
            &display_name,
            Some(&next_id),
            None,
            now_ms,
        );
        self.monitor_wire.record_wire_frame(
            now_ms,
            "owo-mux",
            "owod",
            "service.call",
            64,
            96,
            json!({ "service_id": "ptyd", "action": "session_create", "session": next_id }),
        );
        format!("session_picker:spawn:{next_id}")
    }

    fn execute_command_palette_action(&mut self, action_id: &str, now_ms: u64) -> String {
        self.active_overlay = ActiveOverlay::None;
        self.command_palette_query.clear();
        self.command_palette_selected_idx = 0;
        self.command_palette_scroll = 0;
        match action_id {
            "new_session" => {
                let id = self.spawn_quick_session(now_ms);
                format!("cmd_palette:new_session:{id}")
            }
            "new_folder" => self.apply_key_tap("n", &["cmd".into(), "shift".into()], false, now_ms),
            "rename_session" => {
                let sid = self.left_rail.active_session_id().to_owned();
                let _ = self.left_rail.start_rename_session(&sid);
                format!("cmd_palette:rename_session:{sid}")
            }
            "rename_folder" => {
                if let Some(folder) = self
                    .left_rail
                    .active_session()
                    .and_then(|s| s.folder_id().map(str::to_owned))
                    .or_else(|| self.left_rail.folders().first().map(|f| f.name.clone()))
                {
                    let _ = self.left_rail.start_rename_folder(&folder);
                    return format!("cmd_palette:rename_folder:{folder}");
                }
                "cmd_palette:rename_folder:none".to_owned()
            }
            "toggle_right_panel" => self.apply_key_tap("b", &["cmd".into()], false, now_ms),
            "right_tab_speak" => {
                self.right_panel.is_open = true;
                self.right_panel.set_tab(RightPanelTab::Speak);
                "cmd_palette:right_tab_speak".to_owned()
            }
            "right_tab_files" => {
                self.right_panel.is_open = true;
                self.right_panel.set_tab(RightPanelTab::Files);
                "cmd_palette:right_tab_files".to_owned()
            }
            "clear_scrollback" => {
                self.terminal_mut().surface_mut().clear_scrollback();
                "cmd_palette:clear_scrollback".to_owned()
            }
            "find_in_terminal" => {
                self.terminal_mut().surface_mut().open_search();
                "cmd_palette:find_in_terminal".to_owned()
            }
            "open_monitor" => self.apply_key_tap("m", &["cmd".into()], false, now_ms),
            "open_wire" => self.apply_key_tap("m", &["cmd".into()], true, now_ms),
            "open_auth" => {
                self.close_all_overlays();
                self.top_bar.auth_popover_open = true;
                "cmd_palette:open_auth".to_owned()
            }
            "open_settings" => self.apply_key_tap("/", &["cmd".into()], false, now_ms),
            "open_session_picker" => self.apply_key_tap("p", &["cmd".into()], false, now_ms),
            "open_helper" => {
                self.close_all_overlays();
                self.active_overlay = ActiveOverlay::HelperModal;
                "cmd_palette:open_helper".to_owned()
            }
            "open_buddy_customizer" => {
                self.open_buddy_picker_for_active(BuddyPickerTab::Buddy);
                "cmd_palette:open_buddy_customizer".to_owned()
            }
            "cycle_biome" => {
                let next = self.step_palette(1);
                self.record_biome_in_settings(now_ms);
                format!("cmd_palette:cycle_biome:{next}")
            }
            "screensaver_start" | "screensaver_stop" | "screensaver_status" => {
                if action_id == "screensaver_status" {
                    self.settings.is_open = true;
                    self.settings.set_search_query("mux.screensaver");
                }
                if let Some(tx) = &self.screensaver_control_tx {
                    if let Err(err) = tx.send(json!({ "action": action_id })) {
                        eprintln!("owo-mux screensaver control channel unavailable: {err}");
                    }
                }
                format!("cmd_palette:{action_id}")
            }
            other => format!("cmd_palette:{other}"),
        }
    }

    fn apply_key_tap(
        &mut self,
        key: &str,
        mods: &[String],
        is_double: bool,
        now_ms: u64,
    ) -> String {
        let has_cmd = mods.iter().any(|m| m == "cmd");
        let has_shift = mods.iter().any(|m| m == "shift");
        let has_ctrl = mods.iter().any(|m| m == "ctrl" || m == "control");
        let has_alt = mods.iter().any(|m| m == "alt");
        if !(has_cmd && key == "n" && !has_shift) {
            let expired = self.lock_outbox().cmd_n_deadline.take();
            if let Some(deadline) = expired {
                if now_ms >= deadline {
                    let _ = self.spawn_quick_session(now_ms);
                }
            }
        }

        if has_cmd {
            match key {
                "n" if has_shift => {
                    let folder_id = self.left_rail.create_folder(None);
                    self.enqueue_created_folder(&folder_id);
                    if !self.live_workspace {
                        self.monitor_wire.record_wire_frame(
                            now_ms,
                            "owo-mux",
                            "owod",
                            "service.call",
                            42,
                            64,
                            json!({ "service_id": "ptyd", "action": "folder_create", "name": folder_id }),
                        );
                    }
                    return format!("chord:cmd+shift+n->folder:{folder_id}");
                }
                "n" => {
                    if is_double {
                        // Cancel deferred tap-1 cleanly (zero orphan session / zero stray PTY!).
                        self.lock_outbox().cmd_n_deadline = None;
                        let was_open = self.is_session_picker_open();
                        if was_open {
                            self.close_all_overlays();
                        } else {
                            self.open_session_picker();
                            self.flash_keycap_tap(
                                KeybarKeyId::CmdN,
                                2,
                                DOUBLE_TAP_WINDOW_MS,
                                now_ms,
                            );
                        }
                        return format!("chord:cmd+nx2->picker:{}", self.is_session_picker_open());
                    }
                    if self.is_session_picker_open() {
                        self.active_overlay = ActiveOverlay::None;
                        self.session_picker_name_editor.clear();
                        self.session_picker_name_selecting = false;
                        self.lock_outbox().cmd_n_deadline = None;
                        self.clear_keycap_flash();
                        return "chord:cmd+n->picker_close".to_owned();
                    }
                    self.flash_keycap_tap(KeybarKeyId::CmdN, 1, DOUBLE_TAP_WINDOW_MS, now_ms);
                    // Defer single-tap quick spawn by DOUBLE_TAP_WINDOW_MS (300ms).
                    self.lock_outbox().cmd_n_deadline =
                        Some(now_ms.saturating_add(DOUBLE_TAP_WINDOW_MS));
                    return "chord:cmd+n->pending_300ms".to_owned();
                }
                "k" if has_alt => {
                    if !self.any_overlay_open() && self.left_rail.inline_edit().is_none() {
                        self.terminal_mut().surface_mut().clear_scrollback();
                        return "chord:cmd+alt+k->clear_scrollback".to_owned();
                    }
                }
                "k" if has_shift => {
                    let was_helper = self.is_helper_modal_open();
                    self.close_all_overlays();
                    if !was_helper {
                        self.active_overlay = ActiveOverlay::HelperModal;
                        self.flash_keycap_tap(KeybarKeyId::CmdK, 2, DOUBLE_TAP_WINDOW_MS, now_ms);
                    }
                    return format!("chord:cmd+shift+k->helper:{}", self.is_helper_modal_open());
                }
                "k" => {
                    if is_double {
                        let was_helper = self.is_helper_modal_open();
                        self.close_all_overlays();
                        if !was_helper {
                            self.active_overlay = ActiveOverlay::HelperModal;
                            self.flash_keycap_tap(
                                KeybarKeyId::CmdK,
                                2,
                                DOUBLE_TAP_WINDOW_MS,
                                now_ms,
                            );
                        }
                        return format!("chord:cmd+kx2->helper:{}", self.is_helper_modal_open());
                    }
                    if self.is_helper_modal_open() {
                        self.active_overlay = ActiveOverlay::None;
                        self.clear_keycap_flash();
                        return "chord:cmd+k->helper_close".to_owned();
                    }
                    let was_open = self.is_command_palette_open();
                    self.close_all_overlays();
                    if !was_open {
                        self.active_overlay = ActiveOverlay::CommandPalette;
                        self.flash_keycap_tap(KeybarKeyId::CmdK, 1, DOUBLE_TAP_WINDOW_MS, now_ms);
                    }
                    return format!("chord:cmd+k->palette:{}", self.is_command_palette_open());
                }
                "?" | "/" if has_shift => {
                    let was = self.is_helper_modal_open();
                    self.close_all_overlays();
                    if !was {
                        self.active_overlay = ActiveOverlay::HelperModal;
                    }
                    return format!("chord:cmd+?->helper:{}", self.is_helper_modal_open());
                }
                "p" => {
                    let was = self.is_session_picker_open();
                    if was {
                        self.close_all_overlays();
                    } else {
                        self.open_session_picker();
                    }
                    return format!("chord:cmd+p->picker:{}", self.is_session_picker_open());
                }
                "m" => {
                    if is_double {
                        let was_wire = self.monitor_wire.mode() == MonitorOverlay::WireInspector;
                        self.close_all_overlays();
                        if !was_wire {
                            self.monitor_wire.set_constellation_clock_ms(now_ms);
                            let _ = self.monitor_wire.on_cmd_m(true);
                            self.flash_keycap_tap(
                                KeybarKeyId::CmdM,
                                2,
                                DOUBLE_TAP_WINDOW_MS,
                                now_ms,
                            );
                        }
                        return format!("chord:cmd+m->mode:{:?}", self.monitor_wire.mode());
                    }
                    if self.monitor_wire.mode() != MonitorOverlay::Closed {
                        self.monitor_wire.close();
                        self.clear_keycap_flash();
                        return "chord:cmd+m->mode:Closed".to_owned();
                    }
                    self.close_all_overlays();
                    self.monitor_wire.set_constellation_clock_ms(now_ms);
                    let next = self.monitor_wire.on_cmd_m(false);
                    self.flash_keycap_tap(KeybarKeyId::CmdM, 1, DOUBLE_TAP_WINDOW_MS, now_ms);
                    return format!("chord:cmd+m->mode:{next:?}");
                }
                "u" => {
                    let was = self.top_bar.auth_popover_open;
                    self.close_all_overlays();
                    self.top_bar.auth_popover_open = !was;
                    if self.top_bar.auth_popover_open {
                        self.flash_keycap(KeybarKeyId::CmdU, now_ms);
                        if self.is_live_auth_mode() {
                            self.lock_outbox()
                                .auth_actions
                                .push(AuthShellAction::Probe {
                                    provider: None,
                                    profile: None,
                                });
                        }
                    }
                    return format!("chord:cmd+u->auth:{}", self.top_bar.auth_popover_open);
                }
                "/" | "," => {
                    let was = self.settings.is_open;
                    self.close_all_overlays();
                    self.settings.is_open = !was;
                    if self.settings.is_open {
                        self.flash_keycap(KeybarKeyId::CmdSlash, now_ms);
                    }
                    return format!("chord:cmd+/->settings:{}", self.settings.is_open);
                }
                "b" | "\\" => {
                    self.flash_keycap(KeybarKeyId::CmdB, now_ms);
                    self.right_panel.toggle_open();
                    if !self.right_panel.is_open {
                        self.clear_ctx_agent_focus();
                        if self.focused_panel == Some(PanelFocus::RightPanel) {
                            self.set_focused_panel(Some(PanelFocus::Center));
                        }
                    }
                    return format!("chord:cmd+b->right_panel:{}", self.right_panel.is_open);
                }
                "f" if has_shift => {
                    self.top_bar.close_popovers();
                    let next = self.step_palette(1);
                    self.record_biome_in_settings(now_ms);
                    return format!("chord:cmd+shift+f->biome:{next}");
                }
                "f" => {
                    if self.contextual_terminal_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            if let Some(term) = self.terminal_for_session_mut(&sid) {
                                term.surface_mut().open_search();
                            }
                        }
                        return "chord:cmd+f->ctx_agent_search:true".to_owned();
                    }
                    if !self.any_overlay_open() && self.left_rail.inline_edit().is_none() {
                        self.top_bar.close_popovers();
                        self.terminal_mut().surface_mut().open_search();
                        return "chord:cmd+f->terminal_search:true".to_owned();
                    }
                }
                "g" => {
                    if !self.any_overlay_open()
                        && self.left_rail.inline_edit().is_none()
                        && (self.is_terminal_search_open()
                            || !self.terminal_search_query().is_empty())
                    {
                        if has_shift {
                            let _ = self.terminal_mut().surface_mut().search_prev();
                            return "chord:cmd+shift+g->terminal_search_prev".to_owned();
                        }
                        let _ = self.terminal_mut().surface_mut().search_next();
                        return "chord:cmd+g->terminal_search_next".to_owned();
                    }
                }
                "r" if has_shift => {
                    self.flash_keycap(KeybarKeyId::CmdR, now_ms);
                    self.queue_refresh_request(RefreshRequest::ForceBinaryReload);
                    return "chord:cmd+shift+r->reload".to_owned();
                }
                "r" => {
                    self.flash_keycap(KeybarKeyId::CmdR, now_ms);
                    let sid = self.left_rail.active_session_id().to_owned();
                    if !self.live_workspace {
                        self.monitor_wire.record_wire_frame(
                            now_ms,
                            "owo-mux",
                            "owod",
                            "service.call",
                            36,
                            64,
                            json!({ "service_id": "ptyd", "action": "session_refresh", "session": sid }),
                        );
                    }
                    self.queue_refresh_request(RefreshRequest::LiveRefresh);
                    let cols = self.terminal().with_vt(|vt| vt.cols());
                    let rows = self.terminal().with_vt(|vt| vt.rows());
                    let _ = self.resize_active_terminal(cols, rows);
                    if !self.terminal().is_attached()
                        && self.active_accepts_pty_input()
                        && (self.live_workspace || self.live_pty_enabled)
                    {
                        self.lock_outbox()
                            .pty_actions
                            .push(PtyShellAction::ReconnectActive { session_id: sid });
                    }
                    return "chord:cmd+r->refresh".to_owned();
                }
                "+" | "=" if !self.any_overlay_open() && self.left_rail.inline_edit().is_none() => {
                    let next = self.zoom_terminal_in(now_ms);
                    return format!("chord:cmd+plus->font_size:{next:.1}");
                }
                "-" | "_" if !self.any_overlay_open() && self.left_rail.inline_edit().is_none() => {
                    let next = self.zoom_terminal_out(now_ms);
                    return format!("chord:cmd+minus->font_size:{next:.1}");
                }
                "0" if !self.any_overlay_open() && self.left_rail.inline_edit().is_none() => {
                    let next = self.zoom_terminal_reset(now_ms);
                    return format!("chord:cmd+0->font_size:{next:.1}");
                }
                "a" if self.left_rail.inline_edit().is_some() => {
                    if let Some(edit) = self.left_rail.inline_edit_mut() {
                        edit.editor.select_all();
                    }
                    return "chord:cmd+a->inline_edit_select_all".to_owned();
                }
                "c" if self.left_rail.inline_edit().is_some() => {
                    return "chord:cmd+c->inline_edit_copy".to_owned();
                }
                "x" if self.left_rail.inline_edit().is_some() => {
                    if let Some(edit) = self.left_rail.inline_edit_mut() {
                        let _ = edit.editor.cut_selection();
                    }
                    return "chord:cmd+x->inline_edit_cut".to_owned();
                }
                "backspace" if self.left_rail.inline_edit().is_some() => {
                    if let Some(edit) = self.left_rail.inline_edit_mut() {
                        let max_cols = edit.editor.len().max(1);
                        let _ = edit.editor.delete_to_line_start(max_cols);
                    }
                    return "chord:cmd+backspace->inline_edit_delete_line_start".to_owned();
                }
                "a" if self.is_session_picker_open() => {
                    if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                        creator.active_editor_mut().select_all();
                        return "chord:cmd+a->session_picker_preset_select_all".to_owned();
                    }
                    self.session_picker_name_editor.select_all();
                    return "chord:cmd+a->session_picker_select_all".to_owned();
                }
                "c" if self.is_session_picker_open() => {
                    return "chord:cmd+c->session_picker_copy".to_owned();
                }
                "x" if self.is_session_picker_open() => {
                    if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                        let _ = creator.active_editor_mut().cut_selection();
                        return "chord:cmd+x->session_picker_preset_cut".to_owned();
                    }
                    let _ = self.session_picker_name_editor.cut_selection();
                    return "chord:cmd+x->session_picker_cut".to_owned();
                }
                "backspace" if self.is_session_picker_open() => {
                    if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                        let ed = creator.active_editor_mut();
                        let max_cols = ed.len().max(1);
                        let _ = ed.delete_to_line_start(max_cols);
                        return "chord:cmd+backspace->session_picker_preset_delete_line_start"
                            .to_owned();
                    }
                    let max_cols = self.session_picker_name_editor.len().max(1);
                    let _ = self
                        .session_picker_name_editor
                        .delete_to_line_start(max_cols);
                    return "chord:cmd+backspace->session_picker_delete_line_start".to_owned();
                }
                "a" if self.helper_pty_input_active() => {
                    if let Some(sid) = self.focused_contextual_pty_session_id() {
                        if let Some(term) = self.terminal_for_session_mut(&sid) {
                            let _ = term.surface_mut().select_all();
                        }
                    }
                    return "chord:cmd+a->helper_terminal_select_all".to_owned();
                }
                "a" if self.is_helper_modal_open() => {
                    self.active_helper_editor_mut().select_all();
                    return "chord:cmd+a->helper_select_all".to_owned();
                }
                "a" if self.ctx_agent_input_active() => {
                    if let Some(sid) = self.focused_contextual_pty_session_id() {
                        if let Some(term) = self.terminal_for_session_mut(&sid) {
                            let _ = term.surface_mut().select_all();
                        }
                    }
                    return "chord:cmd+a->ctx_agent_select_all".to_owned();
                }
                "a" if has_shift && self.terminal_viewport_focused() => {
                    let session = self.active_session_opt();
                    let _ =
                        self.request_selection(SessionIntent::SelectOutput { row: None, session });
                    return "chord:cmd+shift+a->select_output".to_owned();
                }
                "a" if !has_shift
                    && !self.any_overlay_open()
                    && self.left_rail.inline_edit().is_none()
                    && !self.is_terminal_search_open() =>
                {
                    let _ = self.terminal_mut().surface_mut().select_all();
                    return "chord:cmd+a->terminal_select_all".to_owned();
                }
                "c" if self.helper_pty_input_active() => {
                    if let Some(sid) = self.focused_contextual_pty_session_id() {
                        if let Some(term) = self.terminal_for_session(&sid) {
                            if let Some(text) = term.surface().selected_text() {
                                self.lock_outbox().clipboard_copy = Some(text.to_owned());
                            }
                        }
                    }
                    return "chord:cmd+c->helper_terminal_copy".to_owned();
                }
                "c" if self.is_helper_modal_open() => {
                    return "chord:cmd+c->helper_copy".to_owned();
                }
                "c" if self.ctx_agent_input_active() => {
                    if let Some(sid) = self.focused_contextual_pty_session_id() {
                        if let Some(term) = self.terminal_for_session(&sid) {
                            if let Some(text) = term.surface().selected_text() {
                                self.lock_outbox().clipboard_copy = Some(text.to_owned());
                            }
                        }
                    }
                    return "chord:cmd+c->ctx_agent_copy".to_owned();
                }
                "x" if self.is_helper_modal_open() => {
                    let _ = self.active_helper_editor_mut().cut_selection();
                    return "chord:cmd+x->helper_cut".to_owned();
                }
                "x" if self.ctx_agent_input_active() => {
                    return "chord:cmd+x->ctx_agent_cut".to_owned();
                }
                "backspace" if self.is_helper_modal_open() => {
                    let max_cols = self.helper_input_geometry(self.last_viewport).3;
                    self.active_helper_editor_mut()
                        .delete_to_line_start(max_cols);
                    return "chord:cmd+backspace->helper_delete_line_start".to_owned();
                }
                "backspace" if self.ctx_agent_input_active() => {
                    if let Some(sid) = self.focused_contextual_pty_session_id() {
                        self.write_contextual_pty_or_mark_offline(&sid, b"\x15");
                    }
                    return "chord:cmd+backspace->ctx_agent_terminal".to_owned();
                }
                "backspace" if self.terminal_pty_input_active() => {
                    self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                    self.write_pty_or_mark_offline(b"\x15");
                    return "chord:cmd+backspace->pty_kill_line".to_owned();
                }
                "arrowleft" | "left" | "arrowright" | "right" | "arrowup" | "up" | "arrowdown"
                | "down" => {
                    let dir = canonical_arrow_dir(key);
                    if let Some(edit) = self.left_rail.inline_edit_mut() {
                        match dir {
                            "left" | "up" => {
                                edit.editor.move_doc_start(has_shift);
                                return format!("chord:cmd+{dir}->inline_edit_line_start");
                            }
                            _ => {
                                edit.editor.move_doc_end(has_shift);
                                return format!("chord:cmd+{dir}->inline_edit_line_end");
                            }
                        }
                    }
                    if self.is_session_picker_open() && matches!(dir, "left" | "right") {
                        if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                            if dir == "left" {
                                creator.active_editor_mut().move_doc_start(has_shift);
                                return "chord:cmd+left->session_picker_preset_line_start"
                                    .to_owned();
                            }
                            creator.active_editor_mut().move_doc_end(has_shift);
                            return "chord:cmd+right->session_picker_preset_line_end".to_owned();
                        }
                        if dir == "left" {
                            self.session_picker_name_editor.move_doc_start(has_shift);
                            return "chord:cmd+left->session_picker_line_start".to_owned();
                        }
                        self.session_picker_name_editor.move_doc_end(has_shift);
                        return "chord:cmd+right->session_picker_line_end".to_owned();
                    }
                    if self.helper_pty_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            let seq: &[u8] = match dir {
                                "up" => b"\x1b[A",
                                "down" => b"\x1b[B",
                                "right" => b"\x1b[C",
                                "left" => b"\x1b[D",
                                _ => b"",
                            };
                            if !seq.is_empty() {
                                self.write_contextual_pty_or_mark_offline(&sid, seq);
                            }
                        }
                        return format!("chord:cmd+{dir}->helper_terminal");
                    }
                    if self.is_helper_modal_open() && !self.active_helper_editor().is_empty() {
                        let max_cols = self.helper_input_geometry(self.last_viewport).3;
                        let tag = if self.helper_approval_uses_text_input() {
                            "helper_approval"
                        } else {
                            "helper"
                        };
                        if let Some(action) = apply_shared_editor_cmd_arrow(
                            self.active_helper_editor_mut(),
                            dir,
                            has_shift,
                            max_cols,
                            tag,
                        ) {
                            self.helper_focused_chip = None;
                            return action;
                        }
                    }
                    if self.ctx_agent_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            let seq: &[u8] = match dir {
                                "up" => b"\x1b[A",
                                "down" => b"\x1b[B",
                                "right" => b"\x1b[C",
                                "left" => b"\x1b[D",
                                _ => b"",
                            };
                            if !seq.is_empty() {
                                self.write_contextual_pty_or_mark_offline(&sid, seq);
                            }
                        }
                        return format!("chord:cmd+{dir}->ctx_agent_terminal");
                    }
                    if has_shift && matches!(dir, "up" | "down") && !self.any_overlay_open() {
                        if self.terminal_viewport_focused() {
                            let direction = if dir == "up" {
                                PromptJumpDirection::Prev
                            } else {
                                PromptJumpDirection::Next
                            };
                            let session = self.active_session_opt();
                            let _ = self.request_selection(SessionIntent::PromptJump {
                                direction,
                                session,
                            });
                            return format!(
                                "chord:cmd+shift+{dir}->prompt_jump:{}",
                                direction.as_str()
                            );
                        }
                        return format!("chord:cmd+shift+{dir}->noop");
                    }
                    let is_dbl = self.record_arrow_double_tap(dir, true, now_ms);
                    self.flash_keycap_tap(
                        KeybarKeyId::CmdNav,
                        if is_dbl { 2 } else { 1 },
                        ARROW_DOUBLE_TAP_WINDOW_MS,
                        now_ms,
                    );
                    if let Some(action) = self.handle_menu_arrow(dir, true, is_dbl, now_ms) {
                        return action;
                    }
                    return format!("chord:cmd+{dir}");
                }
                "d" if self.is_session_picker_open()
                    && self.session_picker_preset_creator.is_none()
                    && self.live_workspace =>
                {
                    return self.toggle_selected_session_picker_default("chord:cmd+d", now_ms);
                }
                "enter" | "return" => {
                    if self.is_session_picker_open()
                        && self.session_picker_preset_creator.is_none()
                        && self.live_workspace
                    {
                        if has_shift {
                            return self.toggle_selected_session_picker_default(
                                "chord:cmd+shift+enter",
                                now_ms,
                            );
                        }
                        if let Some(id) = self
                            .selected_live_picker_slot()
                            .as_deref()
                            .and_then(|s| s.strip_prefix("custom-"))
                            .map(str::to_owned)
                        {
                            return self.edit_session_preset(&id);
                        }
                    }
                    if let Some(action) = self.handle_menu_enter(true, has_shift, now_ms) {
                        return action;
                    }
                    if self.ctx_agent_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            self.write_contextual_pty_or_mark_offline(&sid, b"\n");
                        }
                        return "chord:cmd+enter->ctx_agent_terminal".to_owned();
                    }
                    return "chord:cmd+enter".to_owned();
                }
                d if d.len() == 1 && d.as_bytes()[0].is_ascii_digit() => {
                    let idx = usize::from(d.as_bytes()[0] - b'0');
                    if idx >= 1 {
                        if self.settings.is_open {
                            self.flash_keycap(KeybarKeyId::CmdSlash, now_ms);
                            self.settings.select_category_shortcut(idx);
                            return format!("chord:cmd+{d}->settings_cat");
                        }
                        if !self.any_overlay_open() && self.left_rail.inline_edit().is_none() {
                            if let Some(sid) =
                                self.left_rail.sessions().get(idx - 1).map(|s| s.id.clone())
                            {
                                self.request_selection(SessionIntent::Select(sid.clone()));
                                return format!("chord:cmd+{d}->session:{sid}");
                            }
                        }
                    }
                }
                _ => {}
            }
        } else if has_ctrl {
            let term_mods = TerminalModifiers {
                shift: has_shift,
                alt: has_alt,
                ctrl: true,
                super_key: false,
            };
            if self.terminal_pty_input_active() {
                if let Some(tkey) = TerminalKey::from_name(key, has_shift) {
                    if let Some(seq) = encode_key_event(
                        tkey,
                        term_mods,
                        self.current_key_event_kind(),
                        self.terminal().with_vt(|vt| vt.modes()),
                    ) {
                        self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                        self.write_pty_or_mark_offline(&seq);
                        return format!("ctrl:{key}->pty");
                    }
                }
            }
        } else {
            let term_mods = TerminalModifiers {
                shift: has_shift,
                alt: has_alt,
                ctrl: false,
                super_key: false,
            };
            match key {
                "escape" | "esc" => {
                    if self.left_rail.cancel_inline_edit() {
                        return "key_tap:escape->cancel_rename".to_owned();
                    }
                    if self.is_helper_modal_open() && self.helper_pending_approval.is_some() {
                        self.submit_helper_approval_deny();
                        return "key_tap:escape->helper_approval_deny".to_owned();
                    }
                    if self.is_helper_modal_open() && self.helper_editor.clear_selection() {
                        return "key_tap:escape->helper_clear_selection".to_owned();
                    }
                    if self.is_session_picker_open() && self.session_picker_preset_creator.is_some()
                    {
                        self.session_picker_preset_creator = None;
                        self.focused_id = Some("session_picker_name_input".to_owned());
                        return "key_tap:escape->session_picker_preset_cancel".to_owned();
                    }
                    if self.settings.is_open && self.settings.cancel_active_edit() {
                        return "key_tap:escape->settings_cancel_edit".to_owned();
                    }
                    if self.any_overlay_open() {
                        self.close_all_overlays();
                        return "key_tap:escape->close_overlays".to_owned();
                    }
                    if !self.left_rail.selected_session_ids().is_empty() {
                        self.left_rail.clear_multi_select();
                        self.broadcast_input.clear();
                        return "key_tap:escape->multi_select_clear".to_owned();
                    }
                    if self.is_terminal_search_open() {
                        self.terminal_mut().surface_mut().close_search();
                        return "key_tap:escape->terminal_search_close".to_owned();
                    }
                    if self.ctx_agent_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            if let Some(term) = self.terminal_for_session_mut(&sid) {
                                if term.surface().selected_text().is_some() {
                                    term.surface_mut().clear_selection();
                                    return "key_tap:escape->ctx_agent_clear_selection".to_owned();
                                }
                            }
                        }
                        self.right_panel.ctx_agent_focused = false;
                        self.focused_id = None;
                        if self.focused_panel == Some(PanelFocus::RightPanel) {
                            self.set_focused_panel(None);
                        }
                        return "key_tap:escape->ctx_agent_blur".to_owned();
                    }
                    // LeftRail/RightPanel clear focus (keeping any armed LeftRail Escape hold intact);
                    // Center Terminal falls through to forward 0x1b immediately to the attached PTY.
                    if matches!(
                        self.focused_panel,
                        Some(PanelFocus::LeftRail | PanelFocus::RightPanel)
                    ) {
                        self.set_focused_panel(None);
                        return "key_tap:escape->clear_focus".to_owned();
                    }
                    if self.terminal_pty_input_active() {
                        if let Some(seq) = encode_key_event(
                            TerminalKey::Escape,
                            term_mods,
                            self.current_key_event_kind(),
                            self.terminal().with_vt(|vt| vt.modes()),
                        ) {
                            self.write_pty_or_mark_offline(&seq);
                        }
                        return "key_tap:escape->pty".to_owned();
                    }
                    if self.focused_panel == Some(PanelFocus::Center) {
                        self.set_focused_panel(None);
                        return "key_tap:escape->clear_focus".to_owned();
                    }
                    return "key_tap:escape->close_overlays".to_owned();
                }
                "enter" | "return" => {
                    if let Some(action) = self.handle_menu_enter(false, has_shift, now_ms) {
                        return action;
                    }
                    if self.left_rail.is_multi_select_active()
                        && !self.any_overlay_open()
                        && self.left_rail.inline_edit().is_none()
                    {
                        let sent = self.submit_broadcast_input();
                        return format!("key_tap:enter->broadcast_send:{sent}");
                    }
                    if self.is_terminal_search_open()
                        && !self.any_overlay_open()
                        && self.left_rail.inline_edit().is_none()
                    {
                        if has_shift {
                            let _ = self.terminal_mut().surface_mut().search_prev();
                            return "key_tap:shift+enter->terminal_search_prev".to_owned();
                        }
                        let _ = self.terminal_mut().surface_mut().search_next();
                        return "key_tap:enter->terminal_search_next".to_owned();
                    }
                    if self.terminal_pty_input_active() {
                        self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                        if let Some(seq) = encode_key_event(
                            TerminalKey::Enter,
                            term_mods,
                            self.current_key_event_kind(),
                            self.terminal().with_vt(|vt| vt.modes()),
                        ) {
                            self.write_pty_or_mark_offline(&seq);
                        }
                        if !term_mods.any() {
                            let active_sid = self.left_rail.active_session_id().to_owned();
                            self.queue_mux_buddy_event(
                                "mux.prompt_submitted",
                                "enter",
                                Some(&active_sid),
                                None,
                                now_ms,
                            );
                        }
                        return "key_tap:enter->pty".to_owned();
                    }
                }
                "backspace" => {
                    if let Some(edit) = self.left_rail.inline_edit_mut() {
                        if has_alt {
                            let _ = edit.editor.delete_word_backward();
                            return "key_tap:alt+backspace->inline_edit".to_owned();
                        }
                        let _ = edit.editor.backspace();
                        return "key_tap:backspace->inline_edit".to_owned();
                    }
                    if self.is_session_picker_open() {
                        if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                            creator.error = None;
                            if has_alt {
                                let _ = creator.active_editor_mut().delete_word_backward();
                                return "key_tap:alt+backspace->session_picker_preset".to_owned();
                            }
                            let _ = creator.active_editor_mut().backspace();
                            return "key_tap:backspace->session_picker_preset".to_owned();
                        }
                        if has_alt {
                            let _ = self.session_picker_name_editor.delete_word_backward();
                            return "key_tap:alt+backspace->session_picker_name".to_owned();
                        }
                        let _ = self.session_picker_name_editor.backspace();
                        return "key_tap:backspace->session_picker_name".to_owned();
                    }
                    if self.is_command_palette_open() {
                        self.command_palette_query.pop();
                        self.command_palette_selected_idx = 0;
                        self.command_palette_scroll = 0;
                        return "key_tap:backspace->command_palette".to_owned();
                    }
                    if self.helper_pty_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            self.write_contextual_pty_or_mark_offline(&sid, b"\x7f");
                        }
                        return "key_tap:backspace->helper_terminal".to_owned();
                    }
                    if self.is_helper_modal_open() {
                        if self.helper_approval_uses_text_input() {
                            if has_alt {
                                self.helper_approval_input.delete_word_backward();
                                return "key_tap:alt+backspace->helper_approval_input".to_owned();
                            }
                            self.helper_approval_input.backspace();
                            return "key_tap:backspace->helper_approval_input".to_owned();
                        }
                        self.helper_focused_chip = None;
                        if has_alt {
                            self.helper_editor.delete_word_backward();
                            return "key_tap:alt+backspace->helper_input".to_owned();
                        }
                        self.helper_editor.backspace();
                        return "key_tap:backspace->helper_input".to_owned();
                    }
                    if self.settings.is_open {
                        if self.settings.has_active_edit() {
                            self.settings.backspace_edit_text();
                            return "key_tap:backspace->settings_edit".to_owned();
                        }
                        self.settings.backspace_search();
                        return "key_tap:backspace->settings_search".to_owned();
                    }
                    if self.monitor_wire.mode() == MonitorOverlay::WireInspector {
                        self.monitor_wire.pop_wire_filter_char();
                        return "key_tap:backspace->wire_filter".to_owned();
                    }
                    if self.ctx_agent_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            self.write_contextual_pty_or_mark_offline(&sid, b"\x7f");
                        }
                        return "key_tap:backspace->ctx_agent_terminal".to_owned();
                    }
                    if self.left_rail.is_multi_select_active()
                        && !self.any_overlay_open()
                        && self.left_rail.inline_edit().is_none()
                    {
                        self.broadcast_input.pop();
                        return "key_tap:backspace->broadcast_input".to_owned();
                    }
                    if self.is_terminal_search_open()
                        && !self.any_overlay_open()
                        && self.left_rail.inline_edit().is_none()
                    {
                        let mut next = self.terminal().surface().search_state().query.clone();
                        next.pop();
                        self.terminal_mut().surface_mut().set_search_query(next);
                        return "key_tap:backspace->terminal_search".to_owned();
                    }
                    if self.terminal_pty_input_active() {
                        self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                        if let Some(seq) = encode_key_event(
                            TerminalKey::Backspace,
                            term_mods,
                            self.current_key_event_kind(),
                            self.terminal().with_vt(|vt| vt.modes()),
                        ) {
                            self.write_pty_or_mark_offline(&seq);
                        }
                        return "key_tap:backspace->pty".to_owned();
                    }
                }
                "delete" | "forwarddelete" => {
                    if let Some(edit) = self.left_rail.inline_edit_mut() {
                        let _ = edit.editor.delete_forward();
                        return "key_tap:delete->inline_edit".to_owned();
                    }
                    if self.is_session_picker_open() {
                        if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                            creator.error = None;
                            let _ = creator.active_editor_mut().delete_forward();
                            return "key_tap:delete->session_picker_preset".to_owned();
                        }
                        let _ = self.session_picker_name_editor.delete_forward();
                        return "key_tap:delete->session_picker_name".to_owned();
                    }
                    if self.helper_pty_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            self.write_contextual_pty_or_mark_offline(&sid, b"\x1b[3~");
                        }
                        return "key_tap:delete->helper_terminal".to_owned();
                    }
                    if self.is_helper_modal_open() {
                        if self.helper_approval_uses_text_input() {
                            self.helper_approval_input.delete_forward();
                            return "key_tap:delete->helper_approval_input".to_owned();
                        }
                        self.helper_focused_chip = None;
                        self.helper_editor.delete_forward();
                        return "key_tap:delete->helper_input".to_owned();
                    }
                    if self.ctx_agent_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            self.write_contextual_pty_or_mark_offline(&sid, b"\x1b[3~");
                        }
                        return "key_tap:delete->ctx_agent_terminal".to_owned();
                    }
                    if self.terminal_pty_input_active() {
                        self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                        if let Some(seq) = encode_key_event(
                            TerminalKey::Delete,
                            term_mods,
                            self.current_key_event_kind(),
                            self.terminal().with_vt(|vt| vt.modes()),
                        ) {
                            self.write_pty_or_mark_offline(&seq);
                        }
                        return "key_tap:delete->pty".to_owned();
                    }
                }
                "insert" | "help" => {
                    if self.terminal_pty_input_active() {
                        self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                        if let Some(seq) = encode_key_event(
                            TerminalKey::Insert,
                            term_mods,
                            self.current_key_event_kind(),
                            self.terminal().with_vt(|vt| vt.modes()),
                        ) {
                            self.write_pty_or_mark_offline(&seq);
                        }
                        return "key_tap:insert->pty".to_owned();
                    }
                }
                "home" => {
                    if let Some(edit) = self.left_rail.inline_edit_mut() {
                        edit.editor.move_doc_start(has_shift);
                        return "key_tap:home->inline_edit".to_owned();
                    }
                    if self.is_session_picker_open() {
                        if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                            creator.active_editor_mut().move_doc_start(has_shift);
                            return "key_tap:home->session_picker_preset".to_owned();
                        }
                        self.session_picker_name_editor.move_doc_start(has_shift);
                        return "key_tap:home->session_picker_name".to_owned();
                    }
                    if self.helper_pty_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            self.write_contextual_pty_or_mark_offline(&sid, b"\x1b[H");
                        }
                        return "key_tap:home->helper_terminal".to_owned();
                    }
                    if self.is_helper_modal_open() {
                        let max_cols = self.helper_input_geometry(self.last_viewport).3;
                        let tag = if self.helper_approval_uses_text_input() {
                            "key_tap:home->helper_approval_input"
                        } else {
                            "key_tap:home->helper_input"
                        };
                        self.active_helper_editor_mut()
                            .move_line_start(max_cols, has_shift);
                        return tag.to_owned();
                    }
                    if self.ctx_agent_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            self.write_contextual_pty_or_mark_offline(&sid, b"\x1b[H");
                        }
                        return "key_tap:home->ctx_agent_terminal".to_owned();
                    }
                    if self.terminal_pty_input_active() {
                        self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                        if let Some(seq) = encode_key_event(
                            TerminalKey::Home,
                            term_mods,
                            self.current_key_event_kind(),
                            self.terminal().with_vt(|vt| vt.modes()),
                        ) {
                            self.write_pty_or_mark_offline(&seq);
                        }
                        return "key_tap:home->pty".to_owned();
                    }
                }
                "end" => {
                    if let Some(edit) = self.left_rail.inline_edit_mut() {
                        edit.editor.move_doc_end(has_shift);
                        return "key_tap:end->inline_edit".to_owned();
                    }
                    if self.is_session_picker_open() {
                        if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                            creator.active_editor_mut().move_doc_end(has_shift);
                            return "key_tap:end->session_picker_preset".to_owned();
                        }
                        self.session_picker_name_editor.move_doc_end(has_shift);
                        return "key_tap:end->session_picker_name".to_owned();
                    }
                    if self.helper_pty_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            self.write_contextual_pty_or_mark_offline(&sid, b"\x1b[F");
                        }
                        return "key_tap:end->helper_terminal".to_owned();
                    }
                    if self.is_helper_modal_open() {
                        let max_cols = self.helper_input_geometry(self.last_viewport).3;
                        let tag = if self.helper_approval_uses_text_input() {
                            "key_tap:end->helper_approval_input"
                        } else {
                            "key_tap:end->helper_input"
                        };
                        self.active_helper_editor_mut()
                            .move_line_end(max_cols, has_shift);
                        return tag.to_owned();
                    }
                    if self.ctx_agent_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            self.write_contextual_pty_or_mark_offline(&sid, b"\x1b[F");
                        }
                        return "key_tap:end->ctx_agent_terminal".to_owned();
                    }
                    if self.terminal_pty_input_active() {
                        self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                        if let Some(seq) = encode_key_event(
                            TerminalKey::End,
                            term_mods,
                            self.current_key_event_kind(),
                            self.terminal().with_vt(|vt| vt.modes()),
                        ) {
                            self.write_pty_or_mark_offline(&seq);
                        }
                        return "key_tap:end->pty".to_owned();
                    }
                }
                "tab" => {
                    if self.is_session_picker_open() {
                        if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                            creator.step_focus(has_shift);
                            return format!(
                                "key_tap:tab->session_picker_preset:{:?}",
                                creator.focused
                            );
                        }
                        let len = if self.live_workspace {
                            self.live_picker_slot_ids().len().max(1)
                        } else {
                            CORE_V2_SESSIONS.len()
                        };
                        self.session_picker_idx = if has_shift {
                            (self.session_picker_idx + len - 1) % len
                        } else {
                            (self.session_picker_idx + 1) % len
                        };
                        return format!(
                            "key_tap:tab->session_picker_slot:{}",
                            self.session_picker_idx
                        );
                    }
                    if self.buddy_picker_target().is_some() {
                        self.cycle_buddy_picker_tab(if has_shift { -1 } else { 1 });
                        return format!("key_tap:tab->buddy_tab:{:?}", self.buddy_picker_tab);
                    }
                    if self.helper_pty_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            self.write_contextual_pty_or_mark_offline(&sid, b"\t");
                        }
                        return if has_shift {
                            "key_tap:shift+tab->helper_terminal".to_owned()
                        } else {
                            "key_tap:tab->helper_terminal".to_owned()
                        };
                    }
                    if self.ctx_agent_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            self.write_contextual_pty_or_mark_offline(&sid, b"\t");
                        }
                        return if has_shift {
                            "key_tap:shift+tab->ctx_agent_terminal".to_owned()
                        } else {
                            "key_tap:tab->ctx_agent_terminal".to_owned()
                        };
                    }
                    if self.terminal_pty_input_active() {
                        self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                        if let Some(seq) = encode_key_event(
                            TerminalKey::Tab,
                            term_mods,
                            self.current_key_event_kind(),
                            self.terminal().with_vt(|vt| vt.modes()),
                        ) {
                            self.write_pty_or_mark_offline(&seq);
                        }
                        return if has_shift {
                            "key_tap:shift+tab->pty".to_owned()
                        } else {
                            "key_tap:tab->pty".to_owned()
                        };
                    }
                    if !self.any_overlay_open()
                        && self.left_rail.inline_edit().is_none()
                        && !self.is_terminal_search_open()
                    {
                        let delta = if has_shift { -1 } else { 1 };
                        self.request_cycle(delta);
                        return if has_shift {
                            "key_tap:shift+tab->session_prev".to_owned()
                        } else {
                            "key_tap:tab->session_next".to_owned()
                        };
                    }
                }
                "arrowup" | "up" | "arrowdown" | "down" | "arrowright" | "right" | "arrowleft"
                | "left" => {
                    let dir = canonical_arrow_dir(key);
                    if let Some(edit) = self.left_rail.inline_edit_mut() {
                        return apply_single_line_editor_arrow(
                            &mut edit.editor,
                            dir,
                            has_shift,
                            has_alt,
                            "inline_edit",
                        );
                    }
                    if self.is_session_picker_open() && matches!(dir, "left" | "right") {
                        if let Some(creator) = self.session_picker_preset_creator.as_mut() {
                            return apply_single_line_editor_arrow(
                                creator.active_editor_mut(),
                                dir,
                                has_shift,
                                has_alt,
                                "session_picker_preset",
                            );
                        }
                    }
                    if self.is_session_picker_open()
                        && matches!(dir, "left" | "right")
                        && (!self.session_picker_name_editor.is_empty() || has_shift || has_alt)
                    {
                        return apply_single_line_editor_arrow(
                            &mut self.session_picker_name_editor,
                            dir,
                            has_shift,
                            has_alt,
                            "session_picker_name",
                        );
                    }
                    if self.helper_pty_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            let seq: &[u8] = match dir {
                                "up" => b"\x1b[A",
                                "down" => b"\x1b[B",
                                "right" => b"\x1b[C",
                                "left" => b"\x1b[D",
                                _ => b"",
                            };
                            if !seq.is_empty() {
                                self.write_contextual_pty_or_mark_offline(&sid, seq);
                            }
                        }
                        return format!("key_tap:{dir}->helper_terminal");
                    }
                    if self.is_helper_modal_open() {
                        let is_select_nav =
                            self.helper_pending_approval.as_ref().is_some_and(|c| {
                                c.method == HelperApprovalMethod::Select && !c.options.is_empty()
                            }) && matches!(dir, "up" | "down");
                        if !is_select_nav
                            && (self.helper_approval_uses_text_input()
                                || !self.helper_editor.is_empty())
                        {
                            let max_cols = self.helper_input_geometry(self.last_viewport).3;
                            self.helper_focused_chip = None;
                            let tag = if self.helper_approval_uses_text_input() {
                                "helper_approval_input"
                            } else {
                                "helper_input"
                            };
                            return apply_shared_editor_plain_arrow(
                                self.active_helper_editor_mut(),
                                dir,
                                has_shift,
                                has_alt,
                                max_cols,
                                tag,
                            );
                        }
                    }
                    if self.ctx_agent_input_active() {
                        if let Some(sid) = self.focused_contextual_pty_session_id() {
                            let seq: &[u8] = match dir {
                                "up" => b"\x1b[A",
                                "down" => b"\x1b[B",
                                "right" => b"\x1b[C",
                                "left" => b"\x1b[D",
                                _ => b"",
                            };
                            if !seq.is_empty() {
                                self.write_contextual_pty_or_mark_offline(&sid, seq);
                            }
                        }
                        return format!("key_tap:{dir}->ctx_agent_terminal");
                    }
                    let is_dbl = self.record_arrow_double_tap(dir, false, now_ms);
                    if let Some(action) = self.handle_menu_arrow(dir, false, is_dbl, now_ms) {
                        return action;
                    }
                    if self.terminal_pty_input_active() {
                        let tkey = match dir {
                            "up" => Some(TerminalKey::ArrowUp),
                            "down" => Some(TerminalKey::ArrowDown),
                            "right" => Some(TerminalKey::ArrowRight),
                            "left" => Some(TerminalKey::ArrowLeft),
                            _ => None,
                        };
                        if let Some(tkey) = tkey {
                            if let Some(bytes) = encode_key_event(
                                tkey,
                                term_mods,
                                self.current_key_event_kind(),
                                self.terminal().with_vt(|vt| vt.modes()),
                            ) {
                                self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                                self.write_pty_or_mark_offline(&bytes);
                                return format!("key_tap:{dir}->pty");
                            }
                        }
                    }
                }
                "pageup" => {
                    if self.terminal_pty_input_active()
                        && (self
                            .terminal()
                            .with_vt(|vt| vt.modes())
                            .contains(crate::terminal_vt::TermModes::ALT_SCREEN)
                            || term_mods.any())
                    {
                        if let Some(bytes) = encode_key_event(
                            TerminalKey::PageUp,
                            term_mods,
                            self.current_key_event_kind(),
                            self.terminal().with_vt(|vt| vt.modes()),
                        ) {
                            self.write_pty_or_mark_offline(&bytes);
                            return "key_tap:pageup->pty".to_owned();
                        }
                    }
                    if self.terminal_viewport_focused() {
                        self.scroll_terminal(12);
                        return "key_tap:pageup->scroll".to_owned();
                    }
                }
                "pagedown" => {
                    if self.terminal_pty_input_active()
                        && (self
                            .terminal()
                            .with_vt(|vt| vt.modes())
                            .contains(crate::terminal_vt::TermModes::ALT_SCREEN)
                            || term_mods.any())
                    {
                        if let Some(bytes) = encode_key_event(
                            TerminalKey::PageDown,
                            term_mods,
                            self.current_key_event_kind(),
                            self.terminal().with_vt(|vt| vt.modes()),
                        ) {
                            self.write_pty_or_mark_offline(&bytes);
                            return "key_tap:pagedown->pty".to_owned();
                        }
                    }
                    if self.terminal_viewport_focused() {
                        self.scroll_terminal(-12);
                        return "key_tap:pagedown->scroll".to_owned();
                    }
                }
                "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10" | "f11"
                | "f12" => {
                    if self.terminal_pty_input_active() {
                        if let Some(tkey) = TerminalKey::from_name(key, has_shift) {
                            if let Some(bytes) = encode_key_event(
                                tkey,
                                term_mods,
                                self.current_key_event_kind(),
                                self.terminal().with_vt(|vt| vt.modes()),
                            ) {
                                self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                                self.write_pty_or_mark_offline(&bytes);
                                return format!("key_tap:{key}->pty");
                            }
                        }
                    }
                }
                _ => {
                    if has_alt && self.terminal_pty_input_active() {
                        if let Some(tkey) = TerminalKey::from_name(key, has_shift) {
                            if let Some(bytes) = encode_key_event(
                                tkey,
                                term_mods,
                                self.current_key_event_kind(),
                                self.terminal().with_vt(|vt| vt.modes()),
                            ) {
                                self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
                                self.write_pty_or_mark_offline(&bytes);
                                return format!("alt:{key}->pty");
                            }
                        }
                    }
                }
            }
        }
        format!("key_tap:{key}")
    }

    fn buddy_picker_tab_len(&self) -> usize {
        match self.buddy_picker_tab {
            BuddyPickerTab::Buddy => self.pack_store.buddies().len(),
            BuddyPickerTab::Hat => BuddyHat::ALL.len(),
            BuddyPickerTab::Accessory => BuddyAccessory::ALL.len(),
        }
    }

    fn record_arrow_double_tap(&mut self, dir: &str, has_cmd: bool, now_ms: u64) -> bool {
        let is_double = self.last_arrow_tap.as_ref().is_some_and(|(ld, lc, lts)| {
            ld == dir
                && *lc == has_cmd
                && is_within_window(*lts, now_ms, ARROW_DOUBLE_TAP_WINDOW_MS)
        });
        if is_double {
            self.last_arrow_tap = None;
        } else {
            self.last_arrow_tap = Some((dir.to_owned(), has_cmd, now_ms));
        }
        is_double
    }

    fn cycle_buddy_picker_tab(&mut self, delta: isize) {
        const TABS: [BuddyPickerTab; 3] = [
            BuddyPickerTab::Buddy,
            BuddyPickerTab::Hat,
            BuddyPickerTab::Accessory,
        ];
        let cur = TABS
            .iter()
            .position(|&t| t == self.buddy_picker_tab)
            .unwrap_or(0) as isize;
        self.buddy_picker_tab = TABS[(cur + delta).rem_euclid(TABS.len() as isize) as usize];
        self.buddy_picker_idx = self.current_buddy_picker_active_index();
    }

    fn toggle_active_left_folder(&mut self) -> Option<String> {
        let folder = self
            .left_rail
            .active_session()
            .and_then(|s| s.folder_id().map(str::to_owned))
            .or_else(|| self.left_rail.folders().first().map(|f| f.name.clone()))?;
        if self.left_rail.toggle_folder_collapsed(&folder) {
            Some(folder)
        } else {
            None
        }
    }

    fn insert_speak_transcript_into_terminal(&mut self, idx: usize) -> Option<String> {
        let text = self.right_panel.dictations.get(idx)?.text.clone();
        self.set_focused_panel(None);
        self.focused_id = Some("terminal_viewport".to_owned());
        if self.terminal().is_attached() {
            self.terminal_mut().surface_mut().clear_selection();
            self.terminal_mut().with_vt_mut(|vt| vt.scroll_to_bottom());
            self.paste_pty_or_mark_offline(&text);
        }
        Some(text)
    }

    fn run_helper_chip(&mut self, chip_idx: usize, now_ms: u64) -> String {
        match chip_idx {
            0 => {
                self.run_helper_command("/status", now_ms);
                "helper_chip:/status".to_owned()
            }
            1 => {
                self.run_helper_command("/tickets", now_ms);
                "helper_chip:/tickets".to_owned()
            }
            2 => {
                self.run_helper_command("/biome", now_ms);
                "helper_chip:/biome".to_owned()
            }
            3 => {
                self.run_helper_command("/buddy", now_ms);
                "helper_chip:/buddy".to_owned()
            }
            4 => {
                self.trigger_named_buddy_anim("celebrate", now_ms);
                self.push_helper_line(HelperLogKind::Ok, "[OK] buddy.animate -> celebrate");
                "helper_chip:celebrate".to_owned()
            }
            _ => {
                self.trigger_named_buddy_anim("coffee_sip", now_ms);
                self.push_helper_line(HelperLogKind::Ok, "[OK] buddy.animate -> coffee_sip");
                "helper_chip:coffee_sip".to_owned()
            }
        }
    }

    fn handle_menu_arrow(
        &mut self,
        dir: &str,
        has_cmd: bool,
        is_double: bool,
        now_ms: u64,
    ) -> Option<String> {
        let delta: isize = match dir {
            "left" | "up" => -1,
            _ => 1,
        };

        // 1. Command Palette (`Cmd+K`)
        if self.is_command_palette_open() {
            let len = self.filtered_command_palette_items().len();
            if matches!(dir, "up" | "down") && len > 0 {
                if dir == "up" {
                    self.command_palette_selected_idx =
                        (self.command_palette_selected_idx + len - 1) % len;
                    if self.command_palette_selected_idx < self.command_palette_scroll {
                        self.command_palette_scroll = self.command_palette_selected_idx;
                    }
                } else {
                    self.command_palette_selected_idx =
                        (self.command_palette_selected_idx + 1) % len;
                    if self.command_palette_selected_idx >= self.command_palette_scroll + 8 {
                        self.command_palette_scroll =
                            self.command_palette_selected_idx.saturating_sub(7);
                    } else if self.command_palette_selected_idx == 0 {
                        self.command_palette_scroll = 0;
                    }
                }
                return Some(format!("nav:{dir}->palette"));
            }
            if has_cmd {
                return Some(format!("nav:cmd+{dir}->palette"));
            }
            return None;
        }

        // 2. Auth Popover (`Cmd+U`)
        if self.top_bar.auth_popover_open {
            if matches!(dir, "up" | "down") {
                let idx = self.top_bar.step_auth_focus(delta);
                return Some(format!("nav:{dir}->auth_item:{idx:?}"));
            }
            if matches!(dir, "left" | "right") && (has_cmd || is_double) {
                let prov = self.top_bar.cycle_auth_provider(delta);
                return Some(format!("nav:{dir}->auth_provider:{prov:?}"));
            }
            return Some(format!("nav:{dir}->auth_arm"));
        }

        // 3. Biome / Palette Popover (Biome #1 is full-width at index 0; pixel grid starts at index 1 in 2 columns).
        if self.top_bar.palette_popover_open {
            let cur_id = self.active_biome_id.clone();
            self.top_bar.sync_biomes(self.pack_store.palettes());
            let cur_idx = self
                .top_bar
                .palette_focused_idx
                .unwrap_or_else(|| {
                    self.top_bar
                        .available_biomes()
                        .iter()
                        .position(|o| o.id == cur_id)
                        .unwrap_or(0)
                });
            let step = match dir {
                "up" => {
                    if cur_idx == 1 || cur_idx == 2 {
                        -(cur_idx as isize)
                    } else if cur_idx == 0 {
                        -1
                    } else {
                        -2
                    }
                }
                "down" => {
                    if cur_idx == 0 {
                        1
                    } else {
                        2
                    }
                }
                "left" => -1,
                _ => 1,
            };
            let idx = self.top_bar.step_palette_focus(&cur_id, step);
            return Some(format!("nav:{dir}->palette_popover:{idx}"));
        }

        // 4. Session Picker (`Cmd+N x2` / `Cmd+P`)
        if self.is_session_picker_open() {
            let len = if self.live_workspace {
                self.live_picker_slot_ids().len().max(1)
            } else {
                CORE_V2_SESSIONS.len()
            };
            let stride = 3usize.min(len);
            self.session_picker_idx = match dir {
                "up" => (self.session_picker_idx + len - stride) % len,
                "down" => (self.session_picker_idx + stride) % len,
                "left" => (self.session_picker_idx + len - 1) % len,
                _ => (self.session_picker_idx + 1) % len,
            };
            return Some(format!(
                "nav:{dir}->session_picker:{}",
                self.session_picker_idx
            ));
        }

        // 5. Buddy Customizer
        if self.buddy_picker_target().is_some() {
            if is_double && matches!(dir, "left" | "right") {
                self.cycle_buddy_picker_tab(delta);
                return Some(format!(
                    "nav:dbl_{dir}->buddy_tab:{:?}",
                    self.buddy_picker_tab
                ));
            }
            let len = self.buddy_picker_tab_len();
            if len == 0 {
                return Some("nav:buddy_picker_empty".to_owned());
            }
            self.buddy_picker_idx = match dir {
                "up" => (self.buddy_picker_idx + len - 4.min(len)) % len,
                "down" => (self.buddy_picker_idx + 4) % len,
                "left" => (self.buddy_picker_idx + len - 1) % len,
                _ => (self.buddy_picker_idx + 1) % len,
            };
            return Some(format!("nav:{dir}->buddy_picker:{}", self.buddy_picker_idx));
        }

        // 6. Unified Settings (`Cmd+/`)
        if self.settings.is_open {
            if self.settings.has_active_edit() {
                return Some(format!("nav:{dir}->settings_edit"));
            }
            if is_double && matches!(dir, "left" | "right") {
                let in_cards = self.settings.toggle_focus_pane();
                return Some(format!("nav:dbl_{dir}->settings_cards:{in_cards}"));
            }
            match dir {
                "up" | "down" => {
                    if self.settings.focus_in_cards() {
                        let key = self.settings.step_focused_card(delta);
                        return Some(format!("nav:{dir}->settings_card:{key:?}"));
                    }
                    let cat = self.settings.step_category(delta);
                    return Some(format!("nav:{dir}->settings_cat:{cat}"));
                }
                "right" if has_cmd || self.settings.search_query().is_empty() => {
                    if !self.settings.focus_in_cards() {
                        self.settings.set_focus_in_cards(true);
                        return Some("nav:right->settings_cards:true".to_owned());
                    }
                    if let Some(key) = self.settings.activate_focused_card(now_ms) {
                        self.sync_shell_from_settings();
                        return Some(format!("nav:right->settings_cycle:{key}"));
                    }
                    return Some("nav:right->settings_noop".to_owned());
                }
                "left" if has_cmd || self.settings.search_query().is_empty() => {
                    if self.settings.focus_in_cards() {
                        self.settings.set_focus_in_cards(false);
                        return Some("nav:left->settings_cards:false".to_owned());
                    }
                    return Some("nav:left->settings_cat_rail".to_owned());
                }
                _ => return None,
            }
        }

        // 7. System Monitor (`Cmd+M`) & Control Plane Wire (`Cmd+M x2`)
        if self.monitor_wire.mode() != MonitorOverlay::Closed {
            if is_double && matches!(dir, "left" | "right") {
                let next = self.monitor_wire.flip_overlay_mode();
                return Some(format!("nav:dbl_{dir}->monitor_mode:{next:?}"));
            }
            if has_cmd || self.monitor_wire.wire_filter().is_empty() {
                match dir {
                    "up" | "down" => {
                        let seq = self.monitor_wire.step_selected_frame(delta);
                        return Some(format!("nav:{dir}->wire_frame:{seq:?}"));
                    }
                    "left" => {
                        self.monitor_wire.scrub_prev();
                        return Some(format!(
                            "nav:left->wire_replay:{:?}",
                            self.monitor_wire.replay_seq()
                        ));
                    }
                    "right" => {
                        self.monitor_wire.scrub_next();
                        return Some(format!(
                            "nav:right->wire_replay:{:?}",
                            self.monitor_wire.replay_seq()
                        ));
                    }
                    _ => {}
                }
            }
            return None;
        }

        // 8. Ticket Detail Modal
        if self.right_panel.open_ticket_idx.is_some() {
            let next = self.right_panel.cycle_open_ticket(delta);
            return Some(format!("nav:{dir}->ticket_modal:{next:?}"));
        }

        // 9. Master OwO Helper (`Cmd+K x2` / `Cmd+Shift+K`)
        if self.is_helper_modal_open() {
            if let Some(ref card) = self.helper_pending_approval {
                if card.method == HelperApprovalMethod::Select && !card.options.is_empty() {
                    let len = card.options.len();
                    let next = ((self.helper_approval_selected_idx as isize + delta)
                        .rem_euclid(len as isize)) as usize;
                    self.helper_approval_selected_idx = next;
                    self.anim_dirty = true;
                    return Some(format!("nav:{dir}->helper_approval_opt:{next}"));
                }
            }
            if has_cmd || self.helper_editor.is_empty() {
                let count = if self.chrome_style() == ChromeStyle::Pixel {
                    6usize
                } else {
                    4usize
                };
                let next = match self.helper_focused_chip {
                    Some(cur) => ((cur as isize + delta).rem_euclid(count as isize)) as usize,
                    None => {
                        if delta < 0 {
                            count - 1
                        } else {
                            0
                        }
                    }
                };
                self.helper_focused_chip = Some(next);
                return Some(format!("nav:{dir}->helper_chip:{next}"));
            }
            return None;
        }

        // 10. Primary workspace panels:
        //     - First Cmd+Arrow from `None` enters `LeftRail`.
        //     - Single `Cmd+ArrowLeft`/`Cmd+ArrowRight` navigates intra-panel items/tabs.
        //     - Double-tap `Cmd+ArrowLeft x2`/`Cmd+ArrowRight x2` (<=300ms) switches side panels
        //       (`LeftRail` <-> `RightPanel`) and reverts any speculative tap-1 intra-panel change.
        if has_cmd {
            match dir {
                "left" | "right" => {
                    if is_double {
                        let undo = self.lock_outbox().arrow_undo.take();
                        if let Some((undo_dir, undo, ts)) = undo {
                            if undo_dir == dir
                                && is_within_window(ts, now_ms, ARROW_DOUBLE_TAP_WINDOW_MS)
                            {
                                match undo {
                                    ArrowSingleTapUndo::RightTab(prev_tab) => {
                                        self.right_panel.set_tab(prev_tab);
                                    }
                                    ArrowSingleTapUndo::LeftFolder(folder) => {
                                        let _ = self.left_rail.toggle_folder_collapsed(&folder);
                                    }
                                    ArrowSingleTapUndo::LeftSession(_) => {}
                                }
                            }
                        }
                        let next = if dir == "right" {
                            if !self.right_panel.is_open {
                                self.right_panel.is_open = true;
                            }
                            PanelFocus::RightPanel
                        } else {
                            PanelFocus::LeftRail
                        };
                        self.set_focused_panel(Some(next));
                        return Some(format!("chord:cmd+{dir}x2->focus:{:?}", self.focused_panel));
                    }
                    self.lock_outbox().arrow_undo = None;
                    match self.focused_panel {
                        None | Some(PanelFocus::Center) => {
                            self.set_focused_panel(Some(PanelFocus::LeftRail));
                            return Some(format!(
                                "chord:cmd+{dir}->focus:{:?}",
                                self.focused_panel
                            ));
                        }
                        Some(PanelFocus::LeftRail) => {
                            let toggled = self.toggle_active_left_folder();
                            if let Some(ref folder) = toggled {
                                self.lock_outbox().arrow_undo = Some((
                                    dir.to_owned(),
                                    ArrowSingleTapUndo::LeftFolder(folder.clone()),
                                    now_ms,
                                ));
                            }
                            return Some(format!("chord:cmd+{dir}->folder_toggle:{toggled:?}"));
                        }
                        Some(PanelFocus::RightPanel) => {
                            if self.right_panel.ctx_agent.is_some() {
                                return Some(format!("chord:cmd+{dir}->ctx_agent_noop"));
                            }
                            let prev_tab = self.right_panel.active_tab;
                            let tab = self.right_panel.cycle_tab(delta);
                            self.lock_outbox().arrow_undo = Some((
                                dir.to_owned(),
                                ArrowSingleTapUndo::RightTab(prev_tab),
                                now_ms,
                            ));
                            return Some(format!("chord:cmd+{dir}->right_tab:{tab:?}"));
                        }
                    }
                }
                "up" | "down" => {
                    if self.focused_panel == Some(PanelFocus::RightPanel) {
                        self.lock_outbox().arrow_undo = None;
                        if self.right_panel.ctx_agent.is_some() {
                            if let Some(rp) = self.right_panel_rect(self.last_viewport) {
                                let offset =
                                    self.right_panel.scroll_by_px((delta as f64) * 36.0, rp);
                                return Some(format!(
                                    "chord:cmd+{dir}->ctx_agent_scroll:{offset:.1}"
                                ));
                            }
                            return Some(format!("chord:cmd+{dir}->ctx_agent_noop"));
                        }
                        let idx = self.right_panel.step_focused_item(delta);
                        let (w, h) = self.last_viewport;
                        if let Some(rp) =
                            compute_v16_layout(w, h, self.right_panel.is_open).right_panel
                        {
                            self.right_panel
                                .ensure_focused_item_visible(Rect::new(rp[0], rp[1], rp[2], rp[3]));
                        }
                        return Some(format!("chord:cmd+{dir}->right_item:{idx:?}"));
                    }
                    if is_double && self.focused_panel == Some(PanelFocus::LeftRail) {
                        let undo = self.lock_outbox().arrow_undo.take();
                        let origin_id = if let Some((undo_dir, undo, ts)) = undo {
                            if undo_dir == dir
                                && is_within_window(ts, now_ms, ARROW_DOUBLE_TAP_WINDOW_MS)
                            {
                                match undo {
                                    ArrowSingleTapUndo::LeftSession(prev_id) => Some(prev_id),
                                    _ => None,
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        let start_id = origin_id
                            .as_deref()
                            .unwrap_or_else(|| self.left_rail.active_session_id());
                        let forward = dir == "down";
                        if let Some(target_id) =
                            self.left_rail.next_attention_session_id(start_id, forward)
                        {
                            self.request_selection(SessionIntent::Select(target_id.clone()));
                            return Some(format!("chord:cmd+{dir}x2->attention:{target_id}"));
                        }
                        if let Some(prev_id) = origin_id {
                            self.request_selection(SessionIntent::Select(prev_id));
                        }
                        return Some(format!("chord:cmd+{dir}x2->attention_noop"));
                    }
                    let prev_session = self.left_rail.active_session_id().to_owned();
                    self.set_focused_panel(Some(PanelFocus::LeftRail));
                    self.request_cycle(delta);
                    self.lock_outbox().arrow_undo = Some((
                        dir.to_owned(),
                        ArrowSingleTapUndo::LeftSession(prev_session),
                        now_ms,
                    ));
                    return Some(if delta < 0 {
                        "chord:cmd+up->session_prev".to_owned()
                    } else {
                        "chord:cmd+down->session_next".to_owned()
                    });
                }
                _ => return None,
            }
        }

        // Plain arrows when a side panel has keyboard focus (`RightPanel` / `LeftRail`)
        match self.focused_panel {
            Some(PanelFocus::RightPanel) => {
                if self.right_panel.ctx_agent.is_some() {
                    return match dir {
                        "up" | "down" => {
                            if let Some(rp) = self.right_panel_rect(self.last_viewport) {
                                let offset =
                                    self.right_panel.scroll_by_px((delta as f64) * 36.0, rp);
                                Some(format!("nav:{dir}->ctx_agent_scroll:{offset:.1}"))
                            } else {
                                Some(format!("nav:{dir}->ctx_agent_noop"))
                            }
                        }
                        "left" | "right" => Some(format!("nav:{dir}->ctx_agent_noop")),
                        _ => None,
                    };
                }
                match dir {
                    "up" | "down" => {
                        let idx = self.right_panel.step_focused_item(delta);
                        let (w, h) = self.last_viewport;
                        if let Some(rp) =
                            compute_v16_layout(w, h, self.right_panel.is_open).right_panel
                        {
                            self.right_panel
                                .ensure_focused_item_visible(Rect::new(rp[0], rp[1], rp[2], rp[3]));
                        }
                        Some(format!("nav:{dir}->right_item:{idx:?}"))
                    }
                    "left" | "right" => {
                        if is_double {
                            let tab = self.right_panel.cycle_tab(delta);
                            Some(format!("nav:dbl_{dir}->right_tab:{tab:?}"))
                        } else {
                            Some(format!("nav:{dir}->right_panel_arm"))
                        }
                    }
                    _ => None,
                }
            }
            Some(PanelFocus::LeftRail) => match dir {
                "up" | "down" => {
                    self.request_cycle(delta);
                    Some(format!("nav:{dir}->left_session"))
                }
                "left" | "right" => {
                    if is_double {
                        let toggled = self.toggle_active_left_folder();
                        Some(format!("nav:dbl_{dir}->folder_toggle:{toggled:?}"))
                    } else {
                        Some(format!("nav:{dir}->left_rail_arm"))
                    }
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn handle_menu_enter(&mut self, has_cmd: bool, has_shift: bool, now_ms: u64) -> Option<String> {
        if self.left_rail.inline_edit().is_some() {
            if let Some(outcome) = self.left_rail.commit_inline_edit() {
                let action = match &outcome {
                    crate::left_rail::RenameOutcome::Session { id, to, .. } => {
                        self.lock_outbox()
                            .pty_actions
                            .push(PtyShellAction::RenameSession {
                                session_id: id.clone(),
                                title: to.clone(),
                            });
                        "session_rename"
                    }
                    crate::left_rail::RenameOutcome::Folder { id, to, .. } => {
                        self.lock_outbox()
                            .pty_actions
                            .push(PtyShellAction::RenameFolder {
                                folder_id: id.clone(),
                                name: to.clone(),
                            });
                        "folder_rename"
                    }
                };
                self.sync_terminal_session();
                if !self.live_workspace {
                    self.monitor_wire.record_wire_frame(
                        now_ms,
                        "owo-mux",
                        "owod",
                        "service.call",
                        34,
                        72,
                        json!({ "service_id": "ptyd", "action": action, "outcome": format!("{outcome:?}") }),
                    );
                }
                return Some("key_tap:enter->commit_rename".to_owned());
            }
            return Some("key_tap:enter->keep_rename".to_owned());
        }
        if self.is_command_palette_open() {
            let items = self.filtered_command_palette_items();
            if !items.is_empty() {
                let idx = self
                    .command_palette_selected_idx
                    .min(items.len().saturating_sub(1));
                let id = items[idx].id.clone();
                return Some(self.execute_command_palette_action(&id, now_ms));
            }
            return Some("key_tap:enter->palette_empty".to_owned());
        }
        if self.top_bar.auth_popover_open {
            if let Some(item) = self.top_bar.focused_auth_item() {
                return Some(match item {
                    AuthFocusItem::Profile(prof) => {
                        let prov_id = self.top_bar.active_auth_provider_id.clone();
                        let res = self.trigger_auth_profile_switch(&prov_id, &prof);
                        format!("key_tap:enter->auth_profile:{prov_id}:{prof}:{res}")
                    }
                    AuthFocusItem::HandoffConfirm => {
                        let confirmed = self.trigger_auth_handoff_confirm(true);
                        format!("key_tap:enter->auth_handoff_confirm:{confirmed}")
                    }
                    AuthFocusItem::HandoffCancel => {
                        let _ = self.trigger_auth_handoff_confirm(false);
                        "key_tap:enter->auth_handoff_cancel".to_owned()
                    }
                    AuthFocusItem::Relogin => {
                        let _ = self.trigger_auth_relogin();
                        "key_tap:enter->auth_relogin".to_owned()
                    }
                    AuthFocusItem::SimulateExpired => {
                        if self.live_workspace || self.top_bar.live_mode {
                            "key_tap:enter->auth_expire_disabled".to_owned()
                        } else {
                            let _ = self.trigger_auth_logout_or_expire();
                            "key_tap:enter->auth_expire".to_owned()
                        }
                    }
                    AuthFocusItem::Configure => {
                        self.close_all_overlays();
                        self.settings.is_open = true;
                        self.settings.select_category("auth");
                        "key_tap:enter->auth_configure".to_owned()
                    }
                });
            }
            return Some("key_tap:enter->auth_noop".to_owned());
        }
        if self.top_bar.palette_popover_open {
            if let Some(opt_id) = self.top_bar.focused_palette_id() {
                let _ = self.select_biome_recorded(&opt_id, now_ms);
                self.top_bar.close_popovers();
                return Some(format!("key_tap:enter->palette_opt:{opt_id}"));
            }
            self.top_bar.close_popovers();
            return Some("key_tap:enter->palette_close".to_owned());
        }
        if self.helper_pty_input_active() {
            if let Some(sid) = self.focused_contextual_pty_session_id() {
                if has_cmd {
                    self.write_contextual_pty_or_mark_offline(&sid, b"\n");
                    return Some("chord:cmd+enter->helper_terminal".to_owned());
                }
                self.write_contextual_pty_or_mark_offline(&sid, b"\r");
            }
            return Some("key_tap:enter->helper_terminal".to_owned());
        }
        if self.is_helper_modal_open() {
            if let Some(ref card) = self.helper_pending_approval {
                if card.method == HelperApprovalMethod::Editor && (has_cmd || has_shift) {
                    self.helper_approval_input.insert_char('\n');
                    return Some("key_tap:shift+enter->helper_approval_newline".to_owned());
                }
                self.submit_helper_approval_primary();
                return Some("key_tap:enter->helper_approval_submit".to_owned());
            }
            if has_cmd || has_shift {
                self.helper_focused_chip = None;
                self.helper_editor.insert_char('\n');
                return Some(if has_cmd {
                    "chord:cmd+enter->helper_newline".to_owned()
                } else {
                    "key_tap:shift+enter->helper_newline".to_owned()
                });
            }
            if !self.helper_editor.is_empty() {
                let cmd = self.helper_editor.take_text();
                self.run_helper_command(&cmd, now_ms);
                return Some("key_tap:enter->helper_submit".to_owned());
            }
            if let Some(chip_idx) = self.helper_focused_chip {
                let res = self.run_helper_chip(chip_idx, now_ms);
                return Some(format!("key_tap:enter->{res}"));
            }
            return Some("key_tap:enter->helper_empty".to_owned());
        }
        if self.ctx_agent_input_active() {
            if let Some(sid) = self.focused_contextual_pty_session_id() {
                if has_cmd {
                    self.write_contextual_pty_or_mark_offline(&sid, b"\n");
                } else {
                    self.write_contextual_pty_or_mark_offline(&sid, b"\r");
                }
            }
            return Some(if has_cmd {
                "chord:cmd+enter->ctx_agent_terminal".to_owned()
            } else {
                "key_tap:enter->ctx_agent_terminal".to_owned()
            });
        }
        if self.is_session_picker_open() {
            if self.session_picker_preset_creator.is_some() {
                return Some(self.commit_session_preset_creator(now_ms));
            }
            let tpl_id = if self.live_workspace {
                self.selected_live_picker_slot()
                    .unwrap_or_else(|| "live-local-cwd".to_owned())
            } else {
                let idx = self.session_picker_idx % CORE_V2_SESSIONS.len();
                CORE_V2_SESSIONS[idx].id.to_owned()
            };
            return Some(self.open_core_v2_session(&tpl_id, now_ms));
        }
        if self.buddy_picker_target().is_some() {
            match self.buddy_picker_tab {
                BuddyPickerTab::Buddy => {
                    let entries = self.pack_store.buddies().all_entries();
                    if let Some(b) = entries.get(self.buddy_picker_idx % entries.len().max(1)) {
                        self.apply_buddy_picker_selection(Some(&b.id), None, None);
                    }
                }
                BuddyPickerTab::Hat => {
                    let h = BuddyHat::ALL[self.buddy_picker_idx % BuddyHat::ALL.len()];
                    self.apply_buddy_picker_selection(None, Some(h), None);
                }
                BuddyPickerTab::Accessory => {
                    let a = BuddyAccessory::ALL[self.buddy_picker_idx % BuddyAccessory::ALL.len()];
                    self.apply_buddy_picker_selection(None, None, Some(a));
                }
            }
            self.clear_buddy_picker_overlay();
            return Some("key_tap:enter->buddy_confirm".to_owned());
        }
        if self.settings.is_open {
            if self.settings.has_active_edit() {
                return Some(match self.settings.commit_active_edit(now_ms) {
                    Ok(Some(key)) => {
                        self.sync_shell_from_settings();
                        format!("key_tap:enter->settings_commit:{key}")
                    }
                    Ok(None) => "key_tap:enter->settings_noop".to_owned(),
                    Err(_) => "key_tap:enter->settings_edit_invalid".to_owned(),
                });
            }
            if !self.settings.focus_in_cards() {
                self.settings.set_focus_in_cards(true);
                return Some("key_tap:enter->settings_enter_cards".to_owned());
            }
            if let Some(key) = self.settings.activate_focused_card(now_ms) {
                self.sync_shell_from_settings();
                return Some(format!("key_tap:enter->settings_activate:{key}"));
            }
            return Some("key_tap:enter->settings_noop".to_owned());
        }
        if self.monitor_wire.mode() != MonitorOverlay::Closed {
            self.monitor_wire.toggle_wire_paused();
            return Some(format!(
                "key_tap:enter->wire_paused:{}",
                self.monitor_wire.wire_paused()
            ));
        }
        if self.right_panel.open_ticket_idx.is_some() {
            self.right_panel.close_ticket();
            return Some("key_tap:enter->ticket_modal_close".to_owned());
        }
        if self.focused_panel == Some(PanelFocus::RightPanel) {
            if self.right_panel.ctx_agent.is_some() {
                self.right_panel.ctx_agent_focused = true;
                self.focused_id = Some("ctx_agent_terminal".to_owned());
                return Some("key_tap:enter->ctx_agent_focus".to_owned());
            }
            let idx = self.right_panel.focused_item_idx.unwrap_or(0);
            return Some(match self.right_panel.active_tab {
                RightPanelTab::Tickets => {
                    self.close_all_overlays();
                    self.right_panel.open_ticket(idx);
                    format!("key_tap:enter->right_ticket:{idx}")
                }
                RightPanelTab::Speak => {
                    let _ = self.insert_speak_transcript_into_terminal(idx);
                    format!("key_tap:enter->right_speak_insert:{idx}")
                }
                RightPanelTab::Files => {
                    self.right_panel.select_artifact(idx);
                    self.enqueue_pending_artifact_pull();
                    format!("key_tap:enter->right_artifact:{idx}")
                }
            });
        }
        if self.focused_panel == Some(PanelFocus::LeftRail) {
            self.set_focused_panel(None);
            self.focused_id = Some("terminal_viewport".to_owned());
            return Some(format!(
                "key_tap:enter->left_activate:{}",
                self.left_rail.active_session_id()
            ));
        }
        None
    }

    fn scrub_wire_track_at(&mut self, rects: &[LayoutRect], x: f64) -> bool {
        let Some(track) = rects.iter().find(|r| r.id == "wire_replay_track") else {
            return false;
        };
        if !x.is_finite() || !track.width.is_finite() || track.width <= 0.0 {
            return false;
        }
        let frac = ((x - track.x) / track.width).clamp(0.0, 1.0);
        self.monitor_wire.scrub_to_fraction(frac);
        true
    }

    /// Current broadcast overlay input buffer.
    #[must_use]
    pub fn broadcast_input(&self) -> &str {
        &self.broadcast_input
    }

    fn submit_broadcast_input(&mut self) -> usize {
        if self.broadcast_input.is_empty() {
            return 0;
        }
        let payload = format!("{}\n", self.broadcast_input);
        let targets: Vec<String> = self.left_rail.selected_session_ids().to_vec();
        let count = targets.len();
        for session_id in targets {
            self.lock_outbox()
                .pty_actions
                .push(PtyShellAction::SendInput {
                    session_id,
                    data: payload.clone(),
                });
        }
        self.broadcast_input.clear();
        count
    }

    fn close_selected_sessions(&mut self) -> usize {
        let targets: Vec<String> = self.left_rail.selected_session_ids().to_vec();
        let count = targets.len();
        self.left_rail.clear_multi_select();
        self.broadcast_input.clear();
        for session_id in targets {
            if !self.delete_session_and_sync(&session_id) {
                self.lock_outbox()
                    .pty_actions
                    .push(PtyShellAction::CloseSession { session_id });
            }
        }
        count
    }

    fn append_broadcast_overlay(
        &self,
        terminal_rect: [f64; 4],
        theme: &ResolvedTheme,
        scene: &mut RenderScene,
        hit_rects: &mut Vec<LayoutRect>,
    ) {
        let [tx, ty, tw, th] = terminal_rect;
        let t = &theme.tokens;
        let count = self.left_rail.selected_session_ids().len();
        let card_w = (tw - 32.0).clamp(280.0, 560.0);
        let card_h = 112.0_f64.min((th - 24.0).max(88.0));
        let card_x = tx + ((tw - card_w) * 0.5).floor();
        let card_y = ty + (th - card_h - 18.0).max(12.0);

        scene.push_quad(
            SceneQuad::new(
                "broadcast_overlay",
                "popover",
                card_x,
                card_y,
                card_w,
                card_h,
                t.panel,
            )
            .with_border(t.accent, 2.0)
            .with_z_layer(Z_POPOVER),
        );
        hit_rects.push(LayoutRect {
            id: "broadcast_overlay".into(),
            x: card_x,
            y: card_y,
            width: card_w,
            height: card_h,
            kind: Some("popover".into()),
            extra: serde_json::Map::new(),
        });

        let pad = 12.0;
        let header_y = card_y + 10.0;
        scene.push_text(
            SceneText::new(
                "broadcast_header",
                Rect::new(card_x + pad, header_y, card_w - 110.0, 18.0),
                format!("{count} sessions selected"),
                11.0,
                true,
                t.accent,
                TextAlign::Left,
            )
            .with_z_layer(Z_POPOVER),
        );

        let clear_w = 68.0;
        let clear_h = 22.0;
        let clear_x = card_x + card_w - pad - clear_w;
        let clear_y = card_y + 8.0;
        scene.push_quad(
            SceneQuad::new(
                "broadcast_clear_btn",
                "button",
                clear_x,
                clear_y,
                clear_w,
                clear_h,
                t.panel_2,
            )
            .with_border(t.border, 1.0)
            .with_z_layer(Z_POPOVER),
        );
        scene.push_text(
            SceneText::new(
                "broadcast_clear_label",
                Rect::new(clear_x, clear_y + 4.0, clear_w, 14.0),
                "Esc Clear",
                10.0,
                false,
                t.muted,
                TextAlign::Center,
            )
            .with_z_layer(Z_POPOVER),
        );
        hit_rects.push(LayoutRect {
            id: "broadcast_clear_btn".into(),
            x: clear_x,
            y: clear_y,
            width: clear_w,
            height: clear_h,
            kind: Some("button".into()),
            extra: serde_json::Map::new(),
        });

        let input_y = card_y + 36.0;
        let input_h = 28.0;
        let input_w = (card_w - pad * 2.0).max(80.0);
        scene.push_quad(
            SceneQuad::new(
                "broadcast_input",
                "input",
                card_x + pad,
                input_y,
                input_w,
                input_h,
                t.bg,
            )
            .with_border(t.accent, 1.0)
            .with_z_layer(Z_POPOVER),
        );
        let (display_text, text_color) = if self.broadcast_input.is_empty() {
            (
                "Type command to broadcast to selected sessions…".to_owned(),
                t.muted,
            )
        } else {
            (format!("{}_", self.broadcast_input), t.text)
        };
        scene.push_text(
            SceneText::new(
                "broadcast_input_text",
                Rect::new(
                    card_x + pad + 8.0,
                    input_y + 7.0,
                    (input_w - 16.0).max(20.0),
                    16.0,
                ),
                display_text,
                11.0,
                false,
                text_color,
                TextAlign::Left,
            )
            .with_z_layer(Z_POPOVER),
        );
        hit_rects.push(LayoutRect {
            id: "broadcast_input".into(),
            x: card_x + pad,
            y: input_y,
            width: input_w,
            height: input_h,
            kind: Some("input".into()),
            extra: serde_json::Map::new(),
        });

        let btn_y = card_y + 72.0;
        let btn_h = 26.0;
        let send_w = 82.0;
        let send_x = card_x + pad;
        scene.push_quad(
            SceneQuad::new(
                "broadcast_send_btn",
                "button",
                send_x,
                btn_y,
                send_w,
                btn_h,
                t.accent,
            )
            .with_z_layer(Z_POPOVER),
        );
        scene.push_text(
            SceneText::new(
                "broadcast_send_label",
                Rect::new(send_x, btn_y + 6.0, send_w, 14.0),
                "Send",
                11.0,
                true,
                contrast_on_accent(theme),
                TextAlign::Center,
            )
            .with_z_layer(Z_POPOVER),
        );
        hit_rects.push(LayoutRect {
            id: "broadcast_send_btn".into(),
            x: send_x,
            y: btn_y,
            width: send_w,
            height: btn_h,
            kind: Some("button".into()),
            extra: serde_json::Map::new(),
        });

        let close_w = 122.0;
        let close_x = card_x + card_w - pad - close_w;
        scene.push_quad(
            SceneQuad::new(
                "broadcast_close_all_btn",
                "button",
                close_x,
                btn_y,
                close_w,
                btn_h,
                t.err,
            )
            .with_z_layer(Z_POPOVER),
        );
        scene.push_text(
            SceneText::new(
                "broadcast_close_all_label",
                Rect::new(close_x, btn_y + 6.0, close_w, 14.0),
                format!("Close All ({count})"),
                11.0,
                true,
                contrast_on_accent(theme),
                TextAlign::Center,
            )
            .with_z_layer(Z_POPOVER),
        );
        hit_rects.push(LayoutRect {
            id: "broadcast_close_all_btn".into(),
            x: close_x,
            y: btn_y,
            width: close_w,
            height: btn_h,
            kind: Some("button".into()),
            extra: serde_json::Map::new(),
        });
    }

    fn apply_pointer_click(
        &mut self,
        target_id: &str,
        count: u8,
        pt: (f64, f64),
        rects: &[LayoutRect],
        viewport: (u32, u32),
        now_ms: u64,
    ) -> String {
        let (logical_width, logical_height) = viewport;
        if !matches!(
            target_id,
            "ctx_agent_input" | "ctx_agent_terminal" | "ctx_agent_pop_out" | "ctx_agent_reset"
        ) {
            self.right_panel.ctx_agent_focused = false;
        }
        match target_id {
            "broadcast_send_btn" => {
                let sent = self.submit_broadcast_input();
                format!("click:broadcast_send:{sent}")
            }
            "broadcast_close_all_btn" => {
                let closed = self.close_selected_sessions();
                format!("click:broadcast_close_all:{closed}")
            }
            "broadcast_clear_btn" => {
                self.left_rail.clear_multi_select();
                self.broadcast_input.clear();
                "click:broadcast_clear".to_owned()
            }
            "broadcast_input" | "broadcast_overlay" => {
                self.focused_id = Some("broadcast_input".to_owned());
                "click:broadcast_input".to_owned()
            }
            "modal_scrim" | "ticket_modal_scrim" => {
                self.close_all_overlays();
                "click:modal_scrim->close".to_owned()
            }
            "top_bar_brand" => "click:top_bar_brand".to_owned(),
            "top_bar_auth" => {
                let was_open = self.top_bar.auth_popover_open;
                self.close_all_overlays();
                self.top_bar.auth_popover_open = !was_open;
                if self.top_bar.auth_popover_open {
                    if self.is_live_auth_mode() {
                        self.lock_outbox()
                            .auth_actions
                            .push(AuthShellAction::Probe {
                                provider: None,
                                profile: None,
                            });
                    }
                } else {
                    self.clear_keycap_flash();
                }
                format!(
                    "click:top_bar_auth->open:{}",
                    self.top_bar.auth_popover_open
                )
            }
            "top_bar_palette_picker" => {
                let was_open = self.top_bar.palette_popover_open;
                self.close_all_overlays();
                self.top_bar.palette_popover_open = !was_open;
                format!(
                    "click:top_bar_palette_picker->open:{}",
                    self.top_bar.palette_popover_open
                )
            }
            "top_bar_palette_prev" => {
                let next = self.step_palette(-1);
                self.record_biome_in_settings(now_ms);
                format!("click:top_bar_palette_prev->{next}")
            }
            "top_bar_palette_next" => {
                let next = self.step_palette(1);
                self.record_biome_in_settings(now_ms);
                format!("click:top_bar_palette_next->{next}")
            }
            "auth_handoff_confirm" => {
                let confirmed = self.trigger_auth_handoff_confirm(true);
                format!("click:auth_handoff_confirm->{confirmed}")
            }
            "auth_handoff_cancel" => {
                let _ = self.trigger_auth_handoff_confirm(false);
                "click:auth_handoff_cancel".to_owned()
            }
            "auth_action_relogin" => {
                let active_id = self.trigger_auth_relogin();
                format!("click:auth_action_relogin:{active_id}")
            }
            "auth_action_expire" => {
                if self.live_workspace || self.top_bar.live_mode {
                    "click:auth_action_expire:disabled".to_owned()
                } else {
                    let active_id = self.trigger_auth_logout_or_expire();
                    format!("click:auth_action_expire:{active_id}")
                }
            }
            "auth_action_configure" => {
                self.close_all_overlays();
                self.settings.is_open = true;
                self.settings.select_category("auth");
                "click:auth_action_configure->settings".to_owned()
            }
            "habitat_hearts" => {
                if self.habitat_active() {
                    let care = if self.left_rail.habitat().ambient().sleeping {
                        "wake"
                    } else {
                        "pet"
                    };
                    let (next_hearts, already_full) = self.left_rail.habitat_interact_hearts();
                    self.trigger_buddy_care(care);
                    return if already_full {
                        format!("click:habitat_hearts->sparkle:{next_hearts}")
                    } else {
                        format!("click:habitat_hearts->fill:{next_hearts}")
                    };
                }
                "click:habitat_hearts".to_owned()
            }
            "habitat_bubble" => {
                if let Some(sid) = self.left_rail.habitat_bubble_target() {
                    self.request_selection(SessionIntent::Select(sid.clone()));
                    return format!("click:habitat_bubble->session:{sid}");
                }
                if self.habitat_active() {
                    let care = if self.left_rail.habitat().ambient().sleeping {
                        "wake"
                    } else {
                        "pet"
                    };
                    let _ = self.left_rail.habitat_interact_hearts();
                    self.trigger_buddy_care(care);
                }
                "click:habitat_bubble".to_owned()
            }
            "habitat_buddy" => {
                if self.habitat_active() {
                    self.open_buddy_picker(BuddyPickerTarget::Helper, BuddyPickerTab::Buddy);
                    return format!(
                        "click:habitat_buddy->buddy_picker:{}",
                        self.left_rail.habitat().helper_buddy_id()
                    );
                }
                "click:habitat_buddy".to_owned()
            }
            "habitat_prop_left" | "habitat_prop_right" => {
                if self.habitat_active() {
                    let side = if target_id == "habitat_prop_left" {
                        HabitatPropSide::Left
                    } else {
                        HabitatPropSide::Right
                    };
                    let is_double = count >= 2
                        || self.last_prop_click.is_some_and(|(prev_side, prev_ms)| {
                            prev_side == side && now_ms.saturating_sub(prev_ms) <= 450
                        });
                    self.last_prop_click = if is_double {
                        None
                    } else {
                        Some((side, now_ms))
                    };
                    let event = if is_double { "double_tap" } else { "tap" };
                    let meta = self.left_rail.habitat_click_prop(side);
                    if !self.left_rail.habitat().ambient().sleeping {
                        let _ = self.left_rail.habitat_interact_hearts();
                    }
                    self.lock_outbox()
                        .buddy_actions
                        .push(BuddyShellAction::PropEvent {
                            prop_id: meta.prop_id.to_owned(),
                            event: event.to_owned(),
                        });
                    return format!("click:{target_id}->{event}:{}", meta.prop_id);
                }
                format!("click:{target_id}")
            }
            "habitat_stage" => {
                if self.habitat_active() {
                    let layout =
                        compute_v16_layout(logical_width, logical_height, self.right_panel.is_open);
                    let local_x = (pt.0 - layout.habitat[0]).clamp(0.0, layout.habitat[2]);
                    self.left_rail.habitat_click_ground(local_x);
                    return format!("click:habitat_stage->walk:{local_x:.1}");
                }
                self.monitor_wire.set_constellation_clock_ms(now_ms);
                let _ = self.monitor_wire.on_cmd_m(false);
                "click:habitat_stage->open_monitor".to_owned()
            }
            "helper_hallway_stage" => {
                let modal_w = (f64::from(logical_width) * 0.92).min(600.0);
                let mx = ((f64::from(logical_width) - modal_w) * 0.5).floor();
                let frac = ((pt.0 - (mx + 2.0)) / (modal_w - 4.0)).clamp(0.08, 0.92);
                self.helper_target_x = frac;
                self.helper_facing_right = frac >= self.helper_walk_x;
                format!("click:helper_hallway->walk:{frac:.2}")
            }
            "helper_brain_pill" => {
                let next = self.cycle_helper_brain_selection();
                format!("click:helper_brain->{next}")
            }
            "helper_approval_allow" | "helper_approval_submit" => {
                self.submit_helper_approval_primary();
                "click:helper_approval->submit".to_owned()
            }
            "helper_approval_deny" => {
                self.submit_helper_approval_deny();
                "click:helper_approval->deny".to_owned()
            }
            "helper_approval_input" => {
                self.focused_id = Some("helper_approval_input".to_owned());
                "click:helper_approval_input".to_owned()
            }
            "helper_chip_status" => {
                self.run_helper_command("/status", now_ms);
                "click:helper_chip:/status".to_owned()
            }
            "helper_chip_tickets" => {
                self.run_helper_command("/tickets", now_ms);
                "click:helper_chip:/tickets".to_owned()
            }
            "helper_chip_biome" => {
                self.run_helper_command("/biome", now_ms);
                "click:helper_chip:/biome".to_owned()
            }
            "helper_chip_buddy" => {
                self.run_helper_command("/buddy", now_ms);
                "click:helper_chip:/buddy".to_owned()
            }
            "helper_chip_celebrate" | "buddy_anim_celebrate" => {
                self.trigger_named_buddy_anim("celebrate", now_ms);
                if self.is_helper_modal_open() {
                    self.push_helper_line(HelperLogKind::Ok, "[OK] buddy.animate -> celebrate");
                }
                "click:anim:celebrate".to_owned()
            }
            "helper_chip_coffee_sip" | "buddy_anim_coffee_sip" => {
                self.trigger_named_buddy_anim("coffee_sip", now_ms);
                if self.is_helper_modal_open() {
                    self.push_helper_line(HelperLogKind::Ok, "[OK] buddy.animate -> coffee_sip");
                }
                "click:anim:coffee_sip".to_owned()
            }
            "buddy_brain_val_pill" => {
                let next = self.cycle_buddy_brain(now_ms);
                format!("click:buddy_brain->{next}")
            }
            "buddy_picker_hearts" => {
                let care = if self.left_rail.habitat().ambient().sleeping {
                    "wake"
                } else {
                    "pet"
                };
                let (next_hearts, already_full) = self.left_rail.habitat_interact_hearts();
                self.trigger_buddy_care(care);
                if already_full {
                    format!("click:buddy_picker_hearts->sparkle:{next_hearts}")
                } else {
                    format!("click:buddy_picker_hearts->fill:{next_hearts}")
                }
            }
            "buddy_care_pet" => {
                let _ = self.left_rail.habitat_interact_hearts();
                self.trigger_buddy_care("pet");
                "click:buddy_care:pet".to_owned()
            }
            "buddy_picker_close" => {
                self.clear_buddy_picker_overlay();
                "click:buddy_picker_close".to_owned()
            }
            "buddy_tab_buddy" => {
                self.buddy_picker_tab = BuddyPickerTab::Buddy;
                self.buddy_picker_idx = self.current_buddy_picker_active_index();
                "click:buddy_tab:buddy".to_owned()
            }
            "buddy_tab_hat" => {
                self.buddy_picker_tab = BuddyPickerTab::Hat;
                self.buddy_picker_idx = self.current_buddy_picker_active_index();
                "click:buddy_tab:hat".to_owned()
            }
            "buddy_tab_accessory" => {
                self.buddy_picker_tab = BuddyPickerTab::Accessory;
                self.buddy_picker_idx = self.current_buddy_picker_active_index();
                "click:buddy_tab:accessory".to_owned()
            }
            "ticket_modal_close" => {
                self.right_panel.close_ticket();
                "click:ticket_modal_close".to_owned()
            }
            "ticket_modal_copy_url" => {
                if let Some(idx) = self.right_panel.open_ticket_idx {
                    if let Some(t) = self.right_panel.tickets.get(idx) {
                        if let Some(ref url) = t.url {
                            self.lock_outbox().clipboard_copy = Some(url.clone());
                            if !self.live_workspace {
                                self.monitor_wire.record_wire_frame(
                                    now_ms,
                                    "owo-mux",
                                    "owod",
                                    "ticket.copy_url",
                                    12,
                                    url.len(),
                                    json!({ "repo": t.repo, "id": t.id, "url": url }),
                                );
                            }
                        }
                    }
                }
                "click:ticket_modal_copy_url".to_owned()
            }
            "ticket_modal_open_github" => {
                if !self.live_workspace {
                    if let Some(idx) = self.right_panel.open_ticket_idx {
                        if let Some(t) = self.right_panel.tickets.get(idx) {
                            self.monitor_wire.record_wire_frame(
                                now_ms,
                                "owo-mux",
                                "owod",
                                "ticket.open_url",
                                18,
                                64,
                                json!({ "repo": t.repo, "id": t.id }),
                            );
                        }
                    }
                }
                self.right_panel.close_ticket();
                "click:ticket_modal_open_github".to_owned()
            }
            "keycap_k" => self.apply_key_tap("k", &["cmd".into()], count >= 2, now_ms),
            "keycap_n" => self.apply_key_tap("n", &["cmd".into()], count >= 2, now_ms),
            "keycap_m" | "telemetry_bar" => {
                self.apply_key_tap("m", &["cmd".into()], count >= 2, now_ms)
            }
            "keycap_u" => self.apply_key_tap("u", &["cmd".into()], false, now_ms),
            "keycap_nav" => {
                self.flash_keycap_tap(
                    KeybarKeyId::CmdNav,
                    if count >= 2 { 2 } else { 1 },
                    ARROW_DOUBLE_TAP_WINDOW_MS,
                    now_ms,
                );
                self.request_cycle(1);
                "click:keycap_nav->cycle".to_owned()
            }
            "keycap_b" => self.apply_key_tap("b", &["cmd".into()], false, now_ms),
            "keycap_r" => {
                if self.shift_held {
                    self.apply_key_tap("r", &["cmd".into(), "shift".into()], false, now_ms)
                } else {
                    self.apply_key_tap("r", &["cmd".into()], false, now_ms)
                }
            }
            "keycap_slash" => self.apply_key_tap("/", &["cmd".into()], false, now_ms),
            "terminal_reconnect" => {
                if !self.active_accepts_pty_input() {
                    return "click:terminal_reconnect:ignored_non_pty".to_owned();
                }
                let sid = self.terminal().session_id().to_owned();
                let _ = self.apply_session_link_state(&sid, SessionLinkState::Reconnecting);
                self.lock_outbox()
                    .pty_actions
                    .push(PtyShellAction::ReconnectActive { session_id: sid });
                "click:terminal_reconnect".to_owned()
            }
            crate::external_view::EXTERNAL_VIEWPORT_HIT_ID => {
                if let Some(pid) = self.active_external_pid() {
                    self.lock_outbox().external_activate_pid = Some(pid);
                }
                "click:external_viewport".to_owned()
            }
            "session_picker" => {
                if self.is_session_picker_open() {
                    self.focused_id = Some("session_picker_name_input".to_owned());
                }
                "click:session_picker".to_owned()
            }
            "session_picker_name_input" => {
                if self.is_session_picker_open() {
                    let (_, text_rect) = self.session_picker_name_geometry(viewport);
                    let (vrow, vcol, max_cols) = text_editor_point_to_visual(
                        &self.session_picker_name_editor,
                        text_rect,
                        16.0,
                        10.0 * 0.62,
                        1,
                        pt,
                    );
                    apply_shared_editor_click(
                        &mut self.session_picker_name_editor,
                        count,
                        vrow,
                        vcol,
                        max_cols,
                        self.shift_held,
                    );
                    self.session_picker_name_selecting = false;
                    self.focused_id = Some("session_picker_name_input".to_owned());
                }
                "click:session_picker_name_input".to_owned()
            }
            "helper_input" => {
                if self.is_helper_modal_open() {
                    self.helper_focused_chip = None;
                    let (_, _, text_rect, _) = self.helper_input_geometry(viewport);
                    let (vrow, vcol, max_cols) = text_editor_point_to_visual(
                        &self.helper_editor,
                        text_rect,
                        16.0,
                        11.0 * 0.62,
                        4,
                        pt,
                    );
                    apply_shared_editor_click(
                        &mut self.helper_editor,
                        count,
                        vrow,
                        vcol,
                        max_cols,
                        self.shift_held,
                    );
                    self.helper_selecting = false;
                    self.focused_id = Some("helper_input".to_owned());
                }
                "click:helper_input".to_owned()
            }
            "ctx_agent_input" | "ctx_agent_terminal" => {
                if self.right_panel.is_open && self.right_panel.ctx_agent.is_some() {
                    self.set_focused_panel(None);
                    let _ = self.left_rail.cancel_inline_edit();
                    self.right_panel.ctx_agent_focused = true;
                    self.focused_id = Some("ctx_agent_terminal".to_owned());
                    self.ctx_agent_selecting = false;
                    self.sync_contextual_pool_activity();
                }
                "click:ctx_agent_terminal".to_owned()
            }
            "ctx_agent_pop_out" => {
                self.promote_visible_contextual_session();
                "click:ctx_agent_pop_out".to_owned()
            }
            "ctx_agent_reset" => {
                self.reset_visible_contextual_session();
                "click:ctx_agent_reset".to_owned()
            }
            "terminal_viewport" | "terminal_pane" => self.handle_terminal_viewport_click(
                target_id,
                count,
                pt,
                (logical_width, logical_height),
            ),
            "term_search_bar" => "click:term_search_bar".to_owned(),
            "term_search_prev" => {
                let _ = self.terminal_mut().surface_mut().search_prev();
                "click:term_search_prev".to_owned()
            }
            "term_search_next" => {
                let _ = self.terminal_mut().surface_mut().search_next();
                "click:term_search_next".to_owned()
            }
            "term_search_close" => {
                self.terminal_mut().surface_mut().close_search();
                "click:term_search_close".to_owned()
            }
            "right_tab_tickets" => {
                self.right_panel.set_tab(RightPanelTab::Tickets);
                "click:right_tab_tickets".to_owned()
            }
            "right_tab_speak" => {
                self.right_panel.set_tab(RightPanelTab::Speak);
                "click:right_tab_speak".to_owned()
            }
            "right_tab_files" => {
                self.right_panel.set_tab(RightPanelTab::Files);
                "click:right_tab_files".to_owned()
            }
            "right_tickets_empty_cta" | "right_files_empty_cta" => {
                self.queue_refresh_request(RefreshRequest::LiveRefresh);
                format!("click:{target_id}")
            }
            "right_tickets_empty_audit" | "right_files_empty_audit" => {
                self.lock_outbox()
                    .monitor_actions
                    .push(MonitorAction::AuditPermissions);
                format!("click:{target_id}")
            }
            "right_tickets_empty_health" | "right_files_empty_health" => {
                if self.monitor_wire.mode() != MonitorOverlay::Monitor {
                    self.monitor_wire.close();
                    self.monitor_wire.on_cmd_m(false);
                }
                self.clear_keycap_flash();
                format!("click:{target_id}")
            }
            "monitor_close" => {
                self.monitor_wire.close();
                self.clear_keycap_flash();
                "click:monitor_close".to_owned()
            }
            "monitor_update_now" => {
                self.lock_outbox()
                    .monitor_actions
                    .push(MonitorAction::UpdateNow);
                "click:monitor_update_now".to_owned()
            }
            "monitor_perm_audit"
            | "monitor_perm_audit_banner"
            | "monitor_perm_audit_guide"
            | "settings_perm_audit"
            | "settings_perm_audit_banner"
            | "settings_perm_audit_guide" => {
                self.lock_outbox()
                    .monitor_actions
                    .push(MonitorAction::AuditPermissions);
                format!("click:{target_id}")
            }
            "monitor_perm_refresh"
            | "monitor_perm_refresh_guide"
            | "settings_perm_refresh"
            | "settings_perm_refresh_guide" => {
                self.lock_outbox()
                    .monitor_actions
                    .push(MonitorAction::RefreshPermissions);
                format!("click:{target_id}")
            }
            "monitor_perm_open_url" | "settings_perm_open_url" => {
                self.lock_outbox()
                    .monitor_actions
                    .push(MonitorAction::OpenGuideSettingsUrl);
                format!("click:{target_id}")
            }
            "monitor_perm_guide_close" | "settings_perm_guide_close" => {
                self.monitor_wire.snapshot_mut().active_permission_guide = None;
                self.sync_system_health_surfaces();
                format!("click:{target_id}")
            }
            "settings_open_monitor" => {
                self.settings.close();
                if self.monitor_wire.mode() != MonitorOverlay::Monitor {
                    self.monitor_wire.close();
                    self.monitor_wire.on_cmd_m(false);
                }
                self.clear_keycap_flash();
                "click:settings_open_monitor".to_owned()
            }
            "wire_toggle_pause" => {
                self.monitor_wire.toggle_wire_paused();
                "click:wire_toggle_pause".to_owned()
            }
            "wire_replay_prev" => {
                self.monitor_wire.scrub_prev();
                "click:wire_replay_prev".to_owned()
            }
            "wire_replay_next" => {
                self.monitor_wire.scrub_next();
                "click:wire_replay_next".to_owned()
            }
            "wire_replay_live" => {
                self.monitor_wire.resume_live();
                "click:wire_replay_live".to_owned()
            }
            "wire_replay_track" => {
                self.scrub_wire_track_at(rects, pt.0);
                format!(
                    "click:wire_replay_track->seq:{:?}",
                    self.monitor_wire.replay_seq()
                )
            }
            "wire_constellation_hub" => {
                self.monitor_wire.clear_constellation_filter();
                "click:wire_constellation_hub->clear".to_owned()
            }
            "settings_close" => {
                self.settings.close();
                self.clear_keycap_flash();
                "click:settings_close".to_owned()
            }
            "settings_undo" | "settings_rollback" => {
                let undone_entry = self.settings.undo_last();
                let undone = undone_entry.is_some();
                if let Some(entry) = undone_entry {
                    self.sync_shell_from_settings();
                    self.lock_outbox()
                        .config_undo_actions
                        .push(ConfigUndoAction::UndoLast { key: entry.key });
                }
                format!("click:{target_id}->undone:{undone}")
            }
            "cmd_palette_close" => {
                self.active_overlay = ActiveOverlay::None;
                self.command_palette_query.clear();
                self.command_palette_selected_idx = 0;
                self.command_palette_scroll = 0;
                self.clear_keycap_flash();
                "click:cmd_palette_close".to_owned()
            }
            "helper_modal_close" => {
                self.active_overlay = ActiveOverlay::None;
                self.clear_keycap_flash();
                "click:helper_modal_close".to_owned()
            }
            "session_picker_close" => {
                self.active_overlay = ActiveOverlay::None;
                self.session_picker_name_editor.clear();
                self.session_picker_name_selecting = false;
                self.session_picker_preset_creator = None;
                self.clear_keycap_flash();
                "click:session_picker_close".to_owned()
            }
            "session_picker_new_preset" => {
                if self.session_picker_preset_creator.is_some() {
                    self.session_picker_preset_creator = None;
                    self.focused_id = Some("session_picker_name_input".to_owned());
                    "click:session_picker_preset_cancel".to_owned()
                } else {
                    self.open_session_preset_creator();
                    "click:session_picker_new_preset".to_owned()
                }
            }
            "session_picker_preset_name" => {
                if let Some(c) = self.session_picker_preset_creator.as_mut() {
                    c.focused = PresetDraftField::Name;
                }
                self.focused_id = Some("session_picker_preset_name".to_owned());
                "click:session_picker_preset_name".to_owned()
            }
            "session_picker_preset_cmd" => {
                if let Some(c) = self.session_picker_preset_creator.as_mut() {
                    c.focused = PresetDraftField::Command;
                }
                self.focused_id = Some("session_picker_preset_cmd".to_owned());
                "click:session_picker_preset_cmd".to_owned()
            }
            "session_picker_preset_ws_mode" => {
                if let Some(c) = self.session_picker_preset_creator.as_mut() {
                    c.cycle_ws_mode();
                    return format!("click:session_picker_preset_ws_mode:{}", c.ws_mode_label());
                }
                "click:session_picker_preset_ws_mode:none".to_owned()
            }
            "session_picker_preset_ws_path" => {
                if let Some(c) = self.session_picker_preset_creator.as_mut() {
                    c.focused = PresetDraftField::WorkspacePath;
                }
                self.focused_id = Some("session_picker_preset_ws_path".to_owned());
                "click:session_picker_preset_ws_path".to_owned()
            }
            "session_picker_preset_ws_prefix" => {
                if let Some(c) = self.session_picker_preset_creator.as_mut() {
                    c.focused = PresetDraftField::WorkspacePrefix;
                }
                self.focused_id = Some("session_picker_preset_ws_prefix".to_owned());
                "click:session_picker_preset_ws_prefix".to_owned()
            }
            "session_picker_preset_setup" => {
                if let Some(c) = self.session_picker_preset_creator.as_mut() {
                    c.focused = PresetDraftField::Setup;
                }
                self.focused_id = Some("session_picker_preset_setup".to_owned());
                "click:session_picker_preset_setup".to_owned()
            }
            "session_picker_preset_default_toggle" => {
                if let Some(c) = self.session_picker_preset_creator.as_mut() {
                    c.set_as_default = !c.set_as_default;
                    return format!(
                        "click:session_picker_preset_default_toggle:{}",
                        c.set_as_default
                    );
                }
                "click:session_picker_preset_default_toggle:none".to_owned()
            }
            "session_picker_preset_cancel" => {
                self.session_picker_preset_creator = None;
                self.focused_id = Some("session_picker_name_input".to_owned());
                "click:session_picker_preset_cancel".to_owned()
            }
            "session_picker_preset_save" => self.commit_session_preset_creator(now_ms),
            "session_picker_new_folder" => {
                self.active_overlay = ActiveOverlay::None;
                self.session_picker_name_editor.clear();
                self.session_picker_name_selecting = false;
                self.session_picker_preset_creator = None;
                self.apply_key_tap("n", &["cmd".into(), "shift".into()], false, now_ms)
            }
            "session_picker_new" => {
                self.active_overlay = ActiveOverlay::None;
                self.session_picker_name_editor.clear();
                self.session_picker_name_selecting = false;
                let id = self.spawn_quick_session(now_ms);
                format!("click:session_picker_new:{id}")
            }
            other
                if other.starts_with("term_link_")
                    && !self.cmd_held()
                    && (count >= 2
                        || (self.shift_held
                            && self.terminal().surface().selection().is_some())) =>
            {
                self.handle_terminal_viewport_click(
                    other,
                    count,
                    pt,
                    (logical_width, logical_height),
                )
            }
            other if other.starts_with("helper_approval_opt_") => {
                if let Some(idx) = other
                    .strip_prefix("helper_approval_opt_")
                    .and_then(|s| s.parse::<usize>().ok())
                {
                    if let Some(opt) = self
                        .helper_pending_approval
                        .as_ref()
                        .and_then(|c| c.options.get(idx))
                        .cloned()
                    {
                        self.helper_approval_selected_idx = idx;
                        self.queue_helper_approval_decision(
                            HelperApprovalDecision::Value,
                            Some(opt),
                        );
                        return format!("click:helper_approval_opt->{idx}");
                    }
                }
                format!("click:{other}")
            }
            other => self.apply_prefixed_click(other, count, now_ms),
        }
    }

    fn handle_terminal_viewport_click(
        &mut self,
        target_id: &str,
        count: u8,
        pt: (f64, f64),
        viewport: (u32, u32),
    ) -> String {
        self.set_focused_panel(None);
        let _ = self.left_rail.cancel_inline_edit();
        self.focused_id = Some("terminal_viewport".to_owned());
        if self.output_select_press {
            return format!("click:{target_id}:select_output");
        }
        if !self.any_overlay_open()
            && !self.is_terminal_search_open()
            && self.left_rail.inline_edit().is_none()
            && self.cmd_held()
            && self.shift_held
        {
            let pane = self.terminal_pane_rect(viewport);
            if let Some((vis_row, _col)) = Self::session_grid_point(self.terminal(), pane, pt) {
                let session = self.active_session_opt();
                let _ = self.request_selection(SessionIntent::SelectOutput {
                    row: Some(usize::from(vis_row)),
                    session,
                });
            }
            return format!("click:{target_id}:select_output");
        }
        let pty_mouse_active = self.terminal().is_attached()
            && !self.shift_held
            && self
                .terminal()
                .with_vt(|vt| vt.modes())
                .intersects(crate::terminal_vt::TermModes::MOUSE_MODE);
        if !self.any_overlay_open() && !self.cmd_held() && !pty_mouse_active {
            self.sync_terminal_surface_rect(viewport);
            let mods = self.current_terminal_modifiers();
            let was_selecting = self.terminal().surface().is_selecting();
            if count >= 2 {
                self.link_press = None;
                let _ = self.terminal_mut().surface_mut().handle_click_count(
                    pt,
                    u32::from(count),
                    mods,
                );
                if !was_selecting {
                    self.terminal_mut().surface_mut().handle_pointer_up();
                }
                return format!("click:{target_id}:x{count}");
            }
            if self.shift_held && self.terminal().surface().selection().is_some() {
                let _ = self
                    .terminal_mut()
                    .surface_mut()
                    .handle_click_count(pt, 1, mods);
                if !was_selecting {
                    self.terminal_mut().surface_mut().handle_pointer_up();
                }
                return format!("click:{target_id}:shift_extend");
            }
        }
        self.terminal_mut().surface_mut().clear_selection();
        format!("click:{target_id}")
    }

    fn apply_prefixed_click(&mut self, other: &str, count: u8, now_ms: u64) -> String {
        for prefix in [
            "monitor_restart_",
            "monitor_perm_restart_",
            "settings_perm_restart_",
        ] {
            if let Some(service_id) = other.strip_prefix(prefix) {
                if !service_id.is_empty() && service_id != "owod" {
                    let online = self
                        .monitor_wire
                        .snapshot()
                        .daemons
                        .iter()
                        .find(|d| d.service_id == service_id)
                        .is_some_and(|d| d.online);
                    self.lock_outbox()
                        .monitor_actions
                        .push(MonitorAction::RestartService {
                            service_id: service_id.to_owned(),
                            online,
                        });
                    return format!("click:monitor_restart:{service_id}");
                }
            }
        }
        for (prefix, mode, tag) in [
            ("monitor_perm_req_", "auto", "monitor_perm_req"),
            ("monitor_perm_open_", "open_settings", "monitor_perm_open"),
        ] {
            if let Some(rest) = other.strip_prefix(prefix) {
                if let Some((svc, perm)) = rest.split_once(':') {
                    if !svc.is_empty() && !perm.is_empty() {
                        self.lock_outbox()
                            .monitor_actions
                            .push(MonitorAction::RequestPermission {
                                service_id: svc.to_owned(),
                                permission: perm.to_owned(),
                                mode: mode.to_owned(),
                            });
                        return format!("click:{tag}:{svc}:{perm}");
                    }
                }
            }
        }
        for (prefix, auto_open, tag) in [
            ("monitor_perm_guide_only_", false, "monitor_perm_guide_only"),
            ("monitor_perm_guide_", true, "monitor_perm_guide"),
            ("settings_perm_guide_", true, "settings_perm_guide"),
        ] {
            if let Some(rest) = other.strip_prefix(prefix) {
                if let Some((bundle_id, perm)) = rest.split_once(':') {
                    if !bundle_id.is_empty() && !perm.is_empty() {
                        self.lock_outbox().monitor_actions.push(
                            MonitorAction::OpenPermissionGuide {
                                bundle_id: bundle_id.to_owned(),
                                permission: perm.to_owned(),
                                open_settings: auto_open && perm != "code_signing",
                            },
                        );
                        return format!("click:{tag}:{bundle_id}:{perm}");
                    }
                }
            }
        }
        for (prefix, tag) in [
            ("monitor_perm_unlock_banner_", "monitor_perm_unlock_banner"),
            (
                "settings_perm_unlock_banner_",
                "settings_perm_unlock_banner",
            ),
            ("monitor_perm_unlock_", "monitor_perm_unlock"),
            ("settings_perm_unlock_", "settings_perm_unlock"),
        ] {
            if let Some(rest) = other.strip_prefix(prefix) {
                if let Some((bundle_id, perm)) = rest.split_once(':') {
                    if !bundle_id.is_empty() && !perm.is_empty() {
                        let folder_label = crate::monitor_wire::tcc_folder_display_name(perm)
                            .unwrap_or("Folder")
                            .to_owned();
                        self.lock_outbox()
                            .monitor_actions
                            .push(MonitorAction::UnlockFolderScope {
                                bundle_id: bundle_id.to_owned(),
                                permission: perm.to_owned(),
                                folder_label,
                            });
                        return format!("click:{tag}:{bundle_id}:{perm}");
                    }
                }
            }
        }
        // Unified Settings Wave 2D direct widgets (`settings_val_*`, `settings_toggle_*`,
        // `settings_auth_prov_*`, `settings_rev_*`, `settings_cat_*`). `settings_rev_*` rolls
        // back local Settings entries and persists the resulting diff via `config.set` so local
        // UI revisions never drift against global `owod` `config_rev`.
        if other.starts_with("settings_") && self.settings.apply_click(other, now_ms) {
            self.sync_shell_from_settings();
            return format!("click:settings:{other}");
        }

        if let Some(sid) = other.strip_prefix("session_avatar_") {
            if self.habitat_active() && self.left_rail.sessions().iter().any(|s| s.id == sid) {
                if self.left_rail.active_session_id() != sid {
                    let _ = self.request_selection(SessionIntent::Select(sid.to_owned()));
                    return format!("click:session_avatar:{sid}->select");
                }
                self.open_buddy_picker(
                    BuddyPickerTarget::Session(sid.to_owned()),
                    BuddyPickerTab::Buddy,
                );
                return format!("click:session_avatar:{sid}->buddy_picker");
            }
        }
        if let Some(sid) = other.strip_prefix("session_reconnect_") {
            let folders = self.left_rail.folders().to_vec();
            let mut sessions = self.left_rail.sessions().to_vec();
            if let Some(s) = sessions
                .iter_mut()
                .find(|s| s.id == sid && !s.kind.is_non_pty())
            {
                s.disconnected = false;
                s.link_state = SessionLinkState::Reconnecting;
                s.status = SessionStatus::Running;
                let active = self.left_rail.active_session_id().to_owned();
                self.left_rail
                    .replace_sessions(folders, sessions, Some(&active));
                self.apply_session_link_state(sid, SessionLinkState::Reconnecting);
                self.lock_outbox()
                    .pty_actions
                    .push(PtyShellAction::ReconnectActive {
                        session_id: sid.to_owned(),
                    });
                if self.left_rail.active_session_id() != sid {
                    let _ = self.request_selection(SessionIntent::Select(sid.to_owned()));
                }
                return format!("click:session_reconnect:{sid}");
            }
        }
        if let Some(bid) = other.strip_prefix("buddy_opt_") {
            self.apply_buddy_picker_selection(Some(bid), None, None);
            self.buddy_picker_idx = self.current_buddy_picker_active_index();
            return format!("click:buddy_opt:{bid}");
        }
        if let Some(hid) = other.strip_prefix("buddy_hat_") {
            let hat = BuddyHat::from_id(hid);
            self.apply_buddy_picker_selection(None, Some(hat), None);
            self.buddy_picker_idx = self.current_buddy_picker_active_index();
            return format!("click:buddy_hat:{hid}");
        }
        if let Some(aid) = other.strip_prefix("buddy_acc_") {
            let acc = BuddyAccessory::from_id(aid);
            self.apply_buddy_picker_selection(None, None, Some(acc));
            self.buddy_picker_idx = self.current_buddy_picker_active_index();
            return format!("click:buddy_acc:{aid}");
        }
        if let Some(icon_slug) = other.strip_prefix("session_picker_preset_icon_") {
            if is_valid_preset_icon(icon_slug) {
                if let Some(c) = self.session_picker_preset_creator.as_mut() {
                    c.icon = Some(icon_slug.to_owned());
                    c.error = None;
                    return format!("click:session_picker_preset_icon:{icon_slug}");
                }
            }
        }
        if let Some(id) = other.strip_prefix("session_picker_edit_") {
            return self.edit_session_preset(id);
        }
        if other == "session_picker_default_shell"
            && self.set_default_session_preset(Some("shell"), now_ms)
        {
            return "click:session_picker_default_shell".to_owned();
        }
        if let Some(preset_id) = other.strip_prefix("session_picker_custom_default_") {
            if self.set_default_session_preset(Some(preset_id), now_ms) {
                return format!("click:session_picker_custom_default:{preset_id}");
            }
        }
        if let Some(preset_id) = other.strip_prefix("session_picker_custom_del_") {
            if self.delete_custom_session_preset(preset_id, now_ms) {
                return format!("click:session_picker_custom_del:{preset_id}");
            }
        }
        if let Some(preset_id) = other.strip_prefix("session_picker_custom_") {
            return self.open_core_v2_session(&format!("custom-{preset_id}"), now_ms);
        }
        if let Some(agent_id) = other.strip_prefix("session_picker_default_agent_") {
            return if self.set_default_session_preset(Some(agent_id), now_ms) {
                format!("click:session_picker_default_agent:{agent_id}")
            } else {
                "click:session_picker_default_agent:noop".to_owned()
            };
        }
        if let Some(agent_id) = other.strip_prefix("session_picker_agent_") {
            return self.open_core_v2_session(&format!("agent-{agent_id}"), now_ms);
        }
        if let Some(tpl_id) = other.strip_prefix("session_picker_core_") {
            return self.open_core_v2_session(tpl_id, now_ms);
        }
        if let Some(slug) = other.strip_prefix("right_ticket_") {
            if self.right_panel.open_ticket_by_id(slug) {
                let opened_idx = self.right_panel.open_ticket_idx;
                self.close_all_overlays();
                self.right_panel.open_ticket_idx = opened_idx;
                let ticket_title = self
                    .right_panel
                    .open_ticket_idx
                    .and_then(|i| self.right_panel.tickets.get(i))
                    .map(|t| t.title.clone())
                    .unwrap_or_else(|| slug.to_owned());
                self.queue_mux_buddy_event("mux.ticket_updated", &ticket_title, None, None, now_ms);
                return format!("click:right_ticket:{slug}");
            }
        }
        if other == "right_speak_dictate_btn" {
            self.lock_outbox()
                .speak_actions
                .push(SpeakShellAction::DictationToggle);
            return "click:speak_dictate_toggle".to_owned();
        }
        if other == "right_speak_meeting_btn" {
            if self.right_panel.speak_meeting_active {
                self.right_panel.speak_meeting_active = false;
                self.lock_outbox()
                    .speak_actions
                    .push(SpeakShellAction::MeetingStop);
                return "click:speak_meeting_stop".to_owned();
            }
            self.right_panel.speak_meeting_active = true;
            self.lock_outbox()
                .speak_actions
                .push(SpeakShellAction::MeetingStart);
            return "click:speak_meeting_start".to_owned();
        }
        if let Some(idx_str) = other.strip_prefix("right_artifact_") {
            if let Ok(idx) = idx_str.parse::<usize>() {
                self.right_panel.select_artifact(idx);
                self.enqueue_pending_artifact_pull();
                return format!("click:right_artifact:{idx}");
            }
        }
        if let Some(folder) = other.strip_prefix("folder_delete_") {
            if let Some(outcome) = self.left_rail.delete_folder_safe(folder) {
                self.lock_outbox()
                    .pty_actions
                    .push(PtyShellAction::DeleteFolder {
                        folder_id: outcome.deleted_folder_id.clone(),
                    });
                if !self.live_workspace {
                    self.monitor_wire.record_wire_frame(
                        now_ms,
                        "owo-mux",
                        "owod",
                        "service.call",
                        44,
                        88,
                        json!({
                            "service_id": "ptyd",
                            "action": "folder_delete",
                            "folder": outcome.deleted_folder,
                            "delete_mode": "safe_ungroup",
                            "moved_to": outcome.fallback_folder,
                            "moved_count": outcome.moved_session_ids.len(),
                        }),
                    );
                }
                return format!("click:folder_del:{folder}->safe_ungroup");
            }
        }
        if let Some(folder) = other.strip_prefix("folder_hdr_") {
            if count >= 2 {
                let _ = self.left_rail.start_rename_folder(folder);
                return format!("dblclick:folder_hdr:{folder}->rename");
            }
            let _ = self.left_rail.toggle_folder_collapsed(folder);
            return format!("click:folder_hdr:{folder}->toggle");
        }
        if let Some(sid) = other
            .strip_prefix("session_tile_")
            .or_else(|| other.strip_prefix("session_picker_item_"))
        {
            if other.starts_with("session_tile_")
                && self.left_rail.cmd_held
                && self.left_rail.toggle_multi_select(sid)
            {
                return format!("cmd_click:session_tile:{sid}");
            }
            self.left_rail.clear_multi_select();
            self.broadcast_input.clear();
            if self.left_rail.sessions().iter().any(|s| s.id == sid)
                && self.request_selection(SessionIntent::Select(sid.to_owned()))
            {
                if self.is_session_picker_open() {
                    self.active_overlay = ActiveOverlay::None;
                }
                self.session_picker_name_editor.clear();
                self.session_picker_name_selecting = false;
                if other.starts_with("session_tile_")
                    && count >= 2
                    && self.active_accepts_pty_input()
                {
                    let _ = self.left_rail.start_rename_session(sid);
                    return format!("dblclick:session_tile:{sid}->rename");
                }
                if let Some(pid) = self.active_external_pid() {
                    self.lock_outbox().external_activate_pid = Some(pid);
                }
                return format!("click:session_tile:{sid}");
            }
        }
        if let Some(prov_id) = other.strip_prefix("auth_tab_") {
            if self.top_bar.select_auth_provider(prov_id) {
                return format!("click:auth_provider:{prov_id}");
            }
        }
        if let Some(rest) = other.strip_prefix("auth_profile_") {
            let matching_prov = self.top_bar.auth_providers.iter().find_map(|p| {
                let prefix = format!("{}_", p.id);
                rest.strip_prefix(&prefix)
                    .map(|prof| (p.id.clone(), prof.to_owned()))
            });
            if let Some((prov_id, prof)) = matching_prov {
                let res = self.trigger_auth_profile_switch(&prov_id, &prof);
                return format!("click:auth_profile:{prov_id}:{prof}->{res}");
            }
        }
        if let Some(svc_id) = other.strip_prefix("wire_constellation_tile_") {
            let active = self.monitor_wire.toggle_constellation_filter(svc_id);
            return format!("click:wire_constellation_tile:{svc_id}->filter:{active}");
        }
        if let Some(seq_str) = other.strip_prefix("wire_row_") {
            if let Ok(seq) = seq_str.parse::<u64>() {
                self.monitor_wire.select_frame(seq);
                return format!("click:wire_row:{seq}");
            }
        }
        if other == "palette_scheme_customize" {
            self.top_bar.palette_popover_open = false;
            self.settings.open_custom_color_builder();
            return "click:palette_scheme_customize".to_owned();
        }
        if let Some(scheme_id) = other.strip_prefix("palette_scheme_") {
            let _ = self.select_color_scheme_recorded(scheme_id, now_ms);
            self.top_bar.palette_popover_open = false;
            return format!("click:palette_scheme:{scheme_id}");
        }
        if let Some(opt_id) = other.strip_prefix("palette_opt_") {
            let _ = self.select_biome_recorded(opt_id, now_ms);
            self.top_bar.palette_popover_open = false;
            return format!("click:palette_opt:{opt_id}");
        }
        if let Some(key) = other.strip_prefix("settings_row_") {
            if let Some(entry) = self.settings.entries().iter().find(|e| e.key == key) {
                if let Some(cur) = entry.current_value.as_bool() {
                    let _ = self.settings.set_value(key, json!(!cur), now_ms);
                    self.sync_shell_from_settings();
                    return format!("click:settings_toggle:{key}");
                }
                if key == "display.biome" {
                    let _ = self.settings.cycle_biome(now_ms);
                    self.sync_shell_from_settings();
                    return format!("click:settings_cycle:{key}");
                }
            }
        }
        if other.starts_with("term_link_") {
            self.set_focused_panel(None);
            let _ = self.left_rail.cancel_inline_edit();
            self.focused_id = Some("terminal_viewport".to_owned());
            if self.output_select_press {
                return format!("click:{other}:select_output");
            }
            if !self.any_overlay_open()
                && !self.is_terminal_search_open()
                && self.left_rail.inline_edit().is_none()
                && self.cmd_held()
                && self.shift_held
            {
                if let Some(row) = other
                    .strip_prefix("term_link_")
                    .and_then(|id| id.split_once('_'))
                    .and_then(|(row, _)| row.parse::<usize>().ok())
                {
                    let session = self.active_session_opt();
                    let _ = self.request_selection(SessionIntent::SelectOutput {
                        row: Some(row),
                        session,
                    });
                }
                return format!("click:{other}:select_output");
            }
            // Links require Cmd+Click (not plain left-click), matching Ghostty/iTerm2.
            if self.link_press.is_none() && self.cmd_held() && !self.shift_held {
                if let Some(link) = other
                    .strip_prefix("term_link_")
                    .and_then(|id| id.split_once('_'))
                    .and_then(|(row, col)| self.link_at(row.parse().ok()?, col.parse().ok()?))
                {
                    let action = format!("click:term_link:{}", link.text);
                    self.lock_outbox().hyperlink_open = Some(link);
                    return action;
                }
            }
            return format!("click:{other}");
        }
        if let Some(action_id) = other.strip_prefix("cmd_palette_item_") {
            return self.execute_command_palette_action(action_id, now_ms);
        }
        if other == "right_speak_dictate_btn" {
            self.lock_outbox()
                .speak_actions
                .push(SpeakShellAction::DictationToggle);
            return "click:speak_dictate_toggle".to_owned();
        }
        if other == "right_speak_meeting_btn" {
            if self.right_panel.speak_meeting_active {
                self.right_panel.speak_meeting_active = false;
                self.lock_outbox()
                    .speak_actions
                    .push(SpeakShellAction::MeetingStop);
                return "click:speak_meeting_stop".to_owned();
            }
            self.right_panel.speak_meeting_active = true;
            self.lock_outbox()
                .speak_actions
                .push(SpeakShellAction::MeetingStart);
            return "click:speak_meeting_start".to_owned();
        }
        if let Some(idx_str) = other
            .strip_prefix("speak_insert_")
            .or_else(|| other.strip_prefix("right_speak_insert_"))
        {
            if let Ok(idx) = idx_str.parse::<usize>() {
                if self.insert_speak_transcript_into_terminal(idx).is_some() {
                    return format!("click:speak_insert:{idx}");
                }
            }
        }
        format!("click:{other}")
    }
}

const fn event_needs_hit_rects(event: &InjectEvent) -> bool {
    matches!(
        event,
        InjectEvent::PointerClick { .. }
            | InjectEvent::PointerHold { .. }
            | InjectEvent::PointerDown { .. }
            | InjectEvent::PointerMove { .. }
            | InjectEvent::PointerUp { .. }
            | InjectEvent::Scroll { .. }
            | InjectEvent::DropFiles { .. }
    )
}

fn is_non_bouncing_container(id: &str) -> bool {
    matches!(
        id,
        "modal_scrim"
            | "ticket_modal_scrim"
            | "top_bar"
            | "left_rail"
            | "right_panel"
            | "keybar"
            | "terminal_viewport"
            | "terminal_pane"
            | "command_palette"
            | "helper_modal"
            | "session_picker"
            | "buddy_picker"
            | "monitor_modal"
            | "wire_modal"
            | "settings_view"
            | "ticket_detail_modal"
            | "auth_popover"
            | "palette_popover"
            | "broadcast_overlay"
    )
}

fn is_hover_highlight_excluded(id: &str) -> bool {
    is_non_bouncing_container(id)
        || matches!(
            id,
            "habitat_stage" | "habitat_buddy" | "helper_hallway_stage"
        )
        || id.starts_with("session_tile_")
        || id.starts_with("session_close_")
        || id.starts_with("folder_hdr_")
        || id.starts_with("folder_delete_")
        || id.starts_with("keycap_")
}

fn blend_surface_lift(base: ColorRgba, is_light: bool) -> ColorRgba {
    let (target_r, target_g, target_b, factor) = if is_light {
        (0.0, 0.0, 0.0, 0.04)
    } else {
        (255.0, 255.0, 255.0, 0.06)
    };
    let r = (f64::from(base.r) + (target_r - f64::from(base.r)) * factor).round() as u8;
    let g = (f64::from(base.g) + (target_g - f64::from(base.g)) * factor).round() as u8;
    let b = (f64::from(base.b) + (target_b - f64::from(base.b)) * factor).round() as u8;
    ColorRgba::rgba(r, g, b, base.a.max(180))
}

fn apply_universal_hover_highlight(
    scene: &mut RenderScene,
    hovered_id: &str,
    theme: &ResolvedTheme,
) {
    if is_hover_highlight_excluded(hovered_id) {
        return;
    }
    let is_light = is_light_theme(theme);
    if let Some(quad) = scene.quads.iter_mut().rev().find(|q| q.id == hovered_id) {
        quad.color = blend_surface_lift(quad.color, is_light);
        quad.border_color = Some(theme.tokens.accent);
        if quad.border_width < 1.5 {
            quad.border_width = 1.5;
        }
    }
}

fn bounce_dy_for_rect(rect: Rect, z_layer: u8, bounce: &ClickBounce, now_ms: u64) -> f64 {
    if z_layer == Z_BACKDROP || z_layer == Z_MODAL_SCRIM {
        return 0.0;
    }
    // Keep depress scoped to the active stacking band (panel vs popover vs modal).
    let in_band = if bounce.origin_z_min >= Z_MODAL {
        z_layer >= Z_MODAL
    } else if bounce.origin_z_min >= Z_POPOVER {
        (Z_POPOVER..Z_MODAL_SCRIM).contains(&z_layer)
    } else {
        (Z_PANEL..Z_POPOVER).contains(&z_layer)
    };
    if !in_band {
        return 0.0;
    }
    let Some(dt) = now_ms.checked_sub(bounce.started_ms) else {
        return 0.0;
    };
    let dur = bounce.duration_ms.max(1);
    if dt >= dur {
        return 0.0;
    }
    let o = bounce.origin_rect;
    let inside_origin = rect.x >= o.x - 1.5
        && rect.right() <= o.right() + 1.5
        && rect.y >= o.y - 1.5
        && rect.bottom() <= o.bottom() + 1.5;
    if !inside_origin {
        return 0.0;
    }
    let u = (dt as f64) / (dur as f64);
    let curve = (u * std::f64::consts::PI).sin() * (1.0 - u * 0.25);
    ((2.0 * curve * 100.0).round() / 100.0).max(0.0)
}

fn apply_click_bounce_postpass(scene: &mut RenderScene, bounces: &[ClickBounce], now_ms: u64) {
    let total_dy = |id: &str, rect: Rect, z_layer: u8| -> f64 {
        if is_non_bouncing_container(id) {
            return 0.0;
        }
        let mut dy = 0.0;
        for b in bounces {
            dy += bounce_dy_for_rect(rect, z_layer, b, now_ms);
        }
        dy.clamp(0.0, 2.5)
    };

    for quad in &mut scene.quads {
        if matches!(quad.kind.as_str(), "backdrop" | "scrim") {
            continue;
        }
        let dy = total_dy(
            &quad.id,
            Rect::new(quad.x, quad.y, quad.width, quad.height),
            quad.z_layer,
        );
        if dy != 0.0 {
            quad.y += dy;
        }
    }
    for text in &mut scene.texts {
        let dy = total_dy(
            &text.id,
            Rect::new(text.x, text.y, text.width, text.height),
            text.z_layer,
        );
        if dy != 0.0 {
            text.y += dy;
        }
    }
    for sprite in &mut scene.sprites {
        let dy = total_dy(
            &sprite.id,
            Rect::new(sprite.x, sprite.y, sprite.width, sprite.height),
            sprite.z_layer,
        );
        if dy != 0.0 {
            sprite.y += dy;
        }
    }
    for glow in &mut scene.glows {
        let dy = total_dy(
            &glow.id,
            Rect::new(
                glow.x - glow.radius * 0.5,
                glow.y - glow.radius * 0.5,
                glow.radius,
                glow.radius,
            ),
            glow.z_layer,
        );
        if dy != 0.0 {
            glow.y += dy;
        }
    }
}

fn is_popover_target(target_id: &str) -> bool {
    matches!(
        target_id,
        "top_bar_auth"
            | "auth_popover"
            | "auth_handoff_confirm"
            | "auth_handoff_cancel"
            | "auth_action_relogin"
            | "auth_action_expire"
            | "auth_action_configure"
            | "top_bar_palette_picker"
            | "palette_popover"
            | "left_rail_context_menu"
    ) || target_id.starts_with("auth_tab_")
        || target_id.starts_with("auth_profile_")
        || target_id.starts_with("palette_opt_")
        || target_id.starts_with("palette_scheme_")
        || target_id.starts_with("ctx_menu_")
}

fn pill_bg(theme: &ResolvedTheme) -> ColorRgba {
    if is_light_theme(theme) {
        theme.tokens.panel_2
    } else {
        ColorRgba::rgba(0, 0, 0, 96)
    }
}

fn append_inset_focus_ring(
    scene: &mut RenderScene,
    id: &str,
    rect: Rect,
    color: ColorRgba,
    z_layer: u8,
) {
    let t = 2.0;
    if rect.width <= t * 2.0 || rect.height <= t * 2.0 {
        return;
    }
    scene.push_quad(
        SceneQuad::new(
            format!("{id}_top"),
            "decoration",
            rect.x,
            rect.y,
            rect.width,
            t,
            color,
        )
        .with_z_layer(z_layer),
    );
    scene.push_quad(
        SceneQuad::new(
            format!("{id}_bot"),
            "decoration",
            rect.x,
            rect.bottom() - t,
            rect.width,
            t,
            color,
        )
        .with_z_layer(z_layer),
    );
    scene.push_quad(
        SceneQuad::new(
            format!("{id}_left"),
            "decoration",
            rect.x,
            rect.y + t,
            t,
            rect.height - t * 2.0,
            color,
        )
        .with_z_layer(z_layer),
    );
    scene.push_quad(
        SceneQuad::new(
            format!("{id}_right"),
            "decoration",
            rect.right() - t,
            rect.y + t,
            t,
            rect.height - t * 2.0,
            color,
        )
        .with_z_layer(z_layer),
    );
}

fn truncate_ellipsis(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str("...");
    out
}

fn make_rect(id: &str, kind: &str, x: f64, y: f64, width: f64, height: f64) -> LayoutRect {
    LayoutRect {
        id: id.to_owned(),
        x,
        y,
        width,
        height,
        kind: Some(kind.to_owned()),
        extra: serde_json::Map::new(),
    }
}

/// Normalizes exported `canonical_rects` so Boring and Fun modes remain 100% bit-for-bit identical (§3.4).
fn normalize_canonical_rects(hit_rects: Vec<LayoutRect>) -> Vec<LayoutRect> {
    hit_rects
        .into_iter()
        .filter(|r| {
            r.id != "habitat_bubble"
                && r.id != "habitat_buddy"
                && r.id != "habitat_hearts"
                && r.id != "habitat_prop_left"
                && r.id != "habitat_prop_right"
                && !r.id.starts_with("session_avatar_")
                && r.id != "modal_scrim"
        })
        .map(|mut r| {
            if r.id == "habitat_stage" {
                r.kind = Some("status_strip".to_owned());
            }
            r
        })
        .collect()
}

/// Hit-tests topmost non-decoration layout rect so labels/swatches never swallow parent clicks.
fn hit_test_interactive(layout_rects: &[LayoutRect], x: f64, y: f64) -> Option<&LayoutRect> {
    layout_rects.iter().rev().find(|rect| {
        rect.kind.as_deref() != Some("decoration")
            && rect.kind.as_deref() != Some("double_tap_pip")
            && x >= rect.x
            && x < rect.x + rect.width
            && y >= rect.y
            && y < rect.y + rect.height
    })
}

fn canonical_arrow_dir(key: &str) -> &'static str {
    match key {
        "arrowleft" | "left" => "left",
        "arrowright" | "right" => "right",
        "arrowup" | "up" => "up",
        _ => "down",
    }
}

fn normalize_mods(modifiers: &[String]) -> Vec<String> {
    let mut norm: Vec<String> = modifiers
        .iter()
        .map(|m| match m.to_ascii_lowercase().as_str() {
            "super" | "meta" | "cmd" => "cmd".to_owned(),
            "option" | "opt" | "alt" => "alt".to_owned(),
            other => other.to_owned(),
        })
        .collect();
    norm.sort();
    norm.dedup();
    norm
}

/// Flattens a single-line modal input string and retains the rightmost `max_cols` characters
/// so long typed text never overflows off the right edge of its input box.
fn tail_fit_single_line(text: &str, max_cols: usize) -> String {
    let flat = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
    let limit = max_cols.max(1);
    let char_count = flat.chars().count();
    if char_count <= limit {
        return flat;
    }
    flat.chars().skip(char_count - limit).collect()
}

fn pointer_button_to_terminal(button: Option<&str>) -> TerminalMouseButton {
    match button {
        Some("middle") => TerminalMouseButton::Middle,
        Some("right") => TerminalMouseButton::Right,
        _ => TerminalMouseButton::Left,
    }
}

fn insert_dropped_into_editor(editor: &mut TextEditor, formatted: &FormattedDrop) {
    let needs_leading_space = formatted.is_path_like && !editor.has_selection() && {
        let cursor = editor.cursor();
        editor
            .text()
            .get(..cursor)
            .and_then(|prefix_str| prefix_str.chars().next_back())
            .is_some_and(|ch| !ch.is_whitespace())
    };
    if needs_leading_space {
        editor.insert_str(&format!(" {}", formatted.text));
    } else {
        editor.insert_str(&formatted.text);
    }
}

fn apply_shared_editor_click(
    editor: &mut TextEditor,
    count: u8,
    vrow: usize,
    vcol: usize,
    max_cols: usize,
    shift_held: bool,
) {
    if count >= 3 {
        let byte_off = editor.layout(max_cols).visual_to_byte(vrow, vcol);
        editor.select_line_at(byte_off, max_cols);
    } else if count == 2 {
        let byte_off = editor.layout(max_cols).visual_to_byte(vrow, vcol);
        editor.select_word_at(byte_off);
    } else {
        editor.click_at(vrow, vcol, max_cols, shift_held);
    }
}

fn apply_shared_editor_cmd_arrow(
    editor: &mut TextEditor,
    dir: &str,
    has_shift: bool,
    max_cols: usize,
    target: &str,
) -> Option<String> {
    match dir {
        "left" => {
            editor.move_line_start(max_cols, has_shift);
            Some(format!("chord:cmd+left->{target}_line_start"))
        }
        "right" => {
            editor.move_line_end(max_cols, has_shift);
            Some(format!("chord:cmd+right->{target}_line_end"))
        }
        "up" => {
            editor.move_doc_start(has_shift);
            Some(format!("chord:cmd+up->{target}_doc_start"))
        }
        "down" => {
            editor.move_doc_end(has_shift);
            Some(format!("chord:cmd+down->{target}_doc_end"))
        }
        _ => None,
    }
}

fn sanitize_single_line_text(text: &str) -> String {
    text.chars()
        .filter(|&ch| ch != '\r' && ch != '\n')
        .collect()
}

fn apply_single_line_editor_arrow(
    editor: &mut TextEditor,
    dir: &str,
    has_shift: bool,
    has_alt: bool,
    target: &str,
) -> String {
    match dir {
        "left" => {
            if has_alt {
                editor.move_word_left(has_shift);
                format!("key_tap:alt+left->{target}")
            } else {
                editor.move_left(has_shift);
                format!("key_tap:left->{target}")
            }
        }
        "right" => {
            if has_alt {
                editor.move_word_right(has_shift);
                format!("key_tap:alt+right->{target}")
            } else {
                editor.move_right(has_shift);
                format!("key_tap:right->{target}")
            }
        }
        "up" => {
            editor.move_doc_start(has_shift);
            format!("key_tap:up->{target}")
        }
        _ => {
            editor.move_doc_end(has_shift);
            format!("key_tap:down->{target}")
        }
    }
}

fn apply_shared_editor_plain_arrow(
    editor: &mut TextEditor,
    dir: &str,
    has_shift: bool,
    has_alt: bool,
    max_cols: usize,
    target: &str,
) -> String {
    match dir {
        "left" => {
            if has_alt {
                editor.move_word_left(has_shift);
                format!("key_tap:alt+left->{target}")
            } else {
                editor.move_left(has_shift);
                format!("key_tap:left->{target}")
            }
        }
        "right" => {
            if has_alt {
                editor.move_word_right(has_shift);
                format!("key_tap:alt+right->{target}")
            } else {
                editor.move_right(has_shift);
                format!("key_tap:right->{target}")
            }
        }
        "up" => {
            let _ = editor.move_up(max_cols, has_shift);
            format!("key_tap:up->{target}")
        }
        _ => {
            let _ = editor.move_down(max_cols, has_shift);
            format!("key_tap:down->{target}")
        }
    }
}

/// Formats live `buddy.brain` + optional model readiness into `(UPPER, lower)` badges.
#[must_use]
pub fn format_buddy_brain_status(
    brain: &str,
    model_loaded: Option<bool>,
    inference_device: Option<&str>,
    fallback_reason: Option<&str>,
) -> (String, String) {
    match brain {
        "local_llm" => {
            if fallback_reason.is_some_and(|r| !r.trim().is_empty()) || model_loaded == Some(false)
            {
                (
                    "LOCAL_LLM · FALLBACK".to_owned(),
                    "local_llm · fallback".to_owned(),
                )
            } else {
                let dev = inference_device
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("metal");
                (
                    format!("LOCAL_LLM · {}", dev.to_ascii_uppercase()),
                    format!("local_llm · {}", dev.to_ascii_lowercase()),
                )
            }
        }
        "off" => ("OFF".to_owned(), "off".to_owned()),
        _ => ("CODE · 0 MB".to_owned(), "code · 0 MB".to_owned()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HelperIntent {
    Clear,
    Help,
    Status,
    Brain(Option<String>),
    Tickets,
    Artifacts,
    Speak,
    Settings,
    Refresh,
    NewSession(Option<String>),
    LaunchComponent(String),
    OrganizeSessions,
    ClearAllSessions,
    Biome(Option<String>),
    Buddy(Option<String>),
    Animate(&'static str),
    Care(&'static str),
    SlashShorthand(String),
    AgentPrompt(String),
    Unknown(String),
}

fn parse_helper_intent(raw: &str) -> HelperIntent {
    let cmd = raw.trim();
    if cmd.is_empty() {
        return HelperIntent::Unknown(String::new());
    }
    if let Some(after_slash) = cmd.strip_prefix('/') {
        let mut split = after_slash.splitn(2, char::is_whitespace);
        let head = split.next().unwrap_or("").trim().to_ascii_lowercase();
        let rest = split.next().unwrap_or("").trim();
        let opt_arg = || (!rest.is_empty()).then(|| rest.to_ascii_lowercase());
        return match head.as_str() {
            "clear" => HelperIntent::Clear,
            "help" => HelperIntent::Help,
            "status" => HelperIntent::Status,
            "brain" => HelperIntent::Brain(opt_arg()),
            "tickets" | "ticket" => HelperIntent::Tickets,
            "artifacts" | "artifact" | "files" | "file" => HelperIntent::Artifacts,
            "speak" | "voice" | "dictation" => HelperIntent::Speak,
            "settings" | "setting" | "prefs" | "config" => HelperIntent::Settings,
            "refresh" | "reload" => HelperIntent::Refresh,
            "new" | "session" => {
                HelperIntent::NewSession((!rest.is_empty()).then(|| rest.to_owned()))
            }
            "launch" | "start" if !rest.is_empty() => {
                HelperIntent::LaunchComponent(rest.to_owned())
            }
            "organize" | "organize-sessions" => HelperIntent::OrganizeSessions,
            "clear-sessions" | "close-all" => HelperIntent::ClearAllSessions,
            "biome" | "palette" | "theme" | "scheme" => HelperIntent::Biome(opt_arg()),
            "buddy" => HelperIntent::Buddy(opt_arg()),
            "celebrate" => HelperIntent::Animate("celebrate"),
            "coffee_sip" | "coffee" | "sip" => HelperIntent::Animate("coffee_sip"),
            "pet" => HelperIntent::Care("pet"),
            "feed" => HelperIntent::Care("feed"),
            "play" => HelperIntent::Care("play"),
            "nap" | "sleep" => HelperIntent::Care("nap"),
            "wake" => HelperIntent::Care("wake"),
            "ask" if !rest.is_empty() => HelperIntent::AgentPrompt(rest.to_owned()),
            slug if !slug.is_empty() && rest.is_empty() => {
                HelperIntent::SlashShorthand(slug.to_owned())
            }
            _ => HelperIntent::Unknown(cmd.to_owned()),
        };
    }

    let cleaned = cmd.trim_end_matches(['?', '!', '.']);
    let words: Vec<String> = cleaned
        .split(|c: char| c.is_whitespace() || matches!(c, ':' | '=' | ','))
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let word_refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let joined = word_refs.join(" ");

    match joined.as_str() {
        "celebrate" | "party" | "confetti" => return HelperIntent::Animate("celebrate"),
        "coffee_sip" | "coffee" | "sip coffee" | "drink coffee" => {
            return HelperIntent::Animate("coffee_sip");
        }
        "pet" | "pet buddy" => return HelperIntent::Care("pet"),
        "feed" | "feed buddy" => return HelperIntent::Care("feed"),
        "play" | "play with buddy" => return HelperIntent::Care("play"),
        "nap" | "sleep" => return HelperIntent::Care("nap"),
        "wake" | "wake up" => return HelperIntent::Care("wake"),
        "help" | "commands" | "list commands" | "show commands" | "what can you do" => {
            return HelperIntent::Help;
        }
        "clear" | "clear log" | "clear chat" | "clear history" | "clear helper" => {
            return HelperIntent::Clear;
        }
        "status" | "show status" | "check status" | "system status" | "daemon status"
        | "health" => return HelperIntent::Status,
        "refresh" | "reload" | "live refresh" | "refresh workspace" | "sync workspace" => {
            return HelperIntent::Refresh;
        }
        "tickets" | "show tickets" | "open tickets" | "view tickets" | "list tickets"
        | "my tickets" => return HelperIntent::Tickets,
        "artifacts" | "files" | "show artifacts" | "open artifacts" | "view artifacts"
        | "show files" | "open files" => return HelperIntent::Artifacts,
        "speak" | "show speak" | "open speak" | "open voice" | "transcripts"
        | "show transcripts" => return HelperIntent::Speak,
        "settings" | "open settings" | "show settings" | "preferences" | "open preferences"
        | "config" => return HelperIntent::Settings,
        _ => {}
    }

    // Avoid hijacking conversational questions ("what is a biome?") as state mutations.
    if matches!(
        word_refs.first().copied(),
        Some("what" | "why" | "how" | "where" | "when" | "who")
    ) {
        return HelperIntent::Unknown(cmd.to_owned());
    }

    if let Some(session_intent) = parse_new_session_nl(cleaned, &word_refs) {
        return session_intent;
    }

    if let Some(launch_intent) = parse_launch_component_nl(&word_refs) {
        return launch_intent;
    }

    if is_clear_all_sessions_nl(&word_refs) {
        return HelperIntent::ClearAllSessions;
    }

    if is_organize_sessions_nl(&word_refs) {
        return HelperIntent::OrganizeSessions;
    }

    // Never hijack tile/preset prompts (e.g. `icon buddy`, `theme`, `mode`) as mode/biome/buddy shortcuts.
    if word_refs
        .iter()
        .any(|w| matches!(*w, "tile" | "tiles" | "preset" | "presets"))
    {
        return HelperIntent::Unknown(cmd.to_owned());
    }

    let has_switch_verb = word_refs.iter().any(|w| {
        matches!(
            *w,
            "switch"
                | "change"
                | "set"
                | "use"
                | "apply"
                | "select"
                | "pick"
                | "turn"
                | "go"
                | "make"
                | "enable"
                | "activate"
                | "try"
                | "show"
                | "list"
                | "next"
                | "prev"
                | "previous"
        )
    });

    if word_refs.contains(&"biome")
        && (has_switch_verb || matches!(word_refs.first().copied(), Some("biome")))
    {
        let target = extract_nl_target(&word_refs, "biome");
        return HelperIntent::Biome(target);
    }

    if (word_refs.contains(&"palette")
        || word_refs.contains(&"theme")
        || word_refs.contains(&"scheme"))
        && (has_switch_verb
            || matches!(
                word_refs.first().copied(),
                Some("palette" | "theme" | "scheme")
            ))
    {
        let noun = if word_refs.contains(&"palette") {
            "palette"
        } else if word_refs.contains(&"scheme") {
            "scheme"
        } else {
            "theme"
        };
        let target = extract_nl_target(&word_refs, noun);
        return HelperIntent::Biome(target);
    }

    if word_refs.contains(&"buddy") {
        if word_refs
            .iter()
            .any(|w| matches!(*w, "picker" | "customize" | "customizer" | "pick"))
        {
            return HelperIntent::Buddy(Some("picker".to_owned()));
        }
        let target = extract_nl_target(&word_refs, "buddy");
        return HelperIntent::Buddy(target);
    }

    HelperIntent::Unknown(cmd.to_owned())
}

fn parse_new_session_nl(original: &str, words: &[&str]) -> Option<HelperIntent> {
    let first = *words.first()?;
    if !matches!(first, "new" | "create" | "open" | "start" | "spawn") {
        return None;
    }
    let session_pos = words.iter().position(|w| *w == "session")?;
    let prefix_ok = words[1..session_pos]
        .iter()
        .all(|w| matches!(*w, "a" | "an" | "new" | "shell" | "agent"));
    if !prefix_ok {
        return None;
    }
    let orig_tokens: Vec<&str> = original.split_whitespace().collect();
    let mut name_start = session_pos.saturating_add(1);
    if words
        .get(name_start)
        .is_some_and(|w| matches!(*w, "named" | "called"))
    {
        name_start = name_start.saturating_add(1);
    }
    let name = orig_tokens
        .get(name_start..)
        .map(|slice| slice.join(" "))
        .filter(|s| !s.is_empty());
    Some(HelperIntent::NewSession(name))
}

fn parse_launch_component_nl(words: &[&str]) -> Option<HelperIntent> {
    let first = *words.first()?;
    if !matches!(first, "launch" | "start" | "open") {
        return None;
    }
    let rest = &words[1..];
    if rest.is_empty() {
        return None;
    }
    // Never hijack tile/preset edits, session creation, or compound prompts as direct component launch.
    if rest.iter().any(|w| {
        matches!(
            *w,
            "tile"
                | "tiles"
                | "preset"
                | "presets"
                | "session"
                | "sessions"
                | "terminal"
                | "tab"
                | "settings"
                | "preferences"
                | "tickets"
                | "artifacts"
                | "files"
                | "buddy"
                | "biome"
                | "palette"
                | "theme"
                | "mode"
                | "and"
                | "with"
        )
    }) {
        return None;
    }
    let mut target_tokens: Vec<&str> = rest
        .iter()
        .copied()
        .skip_while(|w| matches!(*w, "the" | "app" | "component" | "service" | "plugin"))
        .collect();
    while target_tokens
        .last()
        .is_some_and(|w| matches!(*w, "app" | "component" | "service" | "plugin" | "please"))
    {
        target_tokens.pop();
    }
    if target_tokens.is_empty() || target_tokens.len() > 3 {
        return None;
    }
    // For "open ...", require an explicit "owo-*" or "owo <name>" target so "open speak" keeps
    // opening the Speak Right Panel tab while "open owo-speak" / "open the owo-speak app" launches OwO Speak.
    if first == "open"
        && !(target_tokens[0].starts_with("owo-")
            || (target_tokens[0] == "owo" && target_tokens.len() >= 2))
    {
        return None;
    }
    Some(HelperIntent::LaunchComponent(target_tokens.join(" ")))
}

fn is_clear_all_sessions_nl(words: &[&str]) -> bool {
    let mentions_sessions = words.iter().any(|w| matches!(*w, "sessions" | "session"));
    let mentions_all = words.contains(&"all");
    let has_clear_verb = words.iter().any(|w| {
        matches!(
            *w,
            "clear" | "delete" | "close" | "wipe" | "remove" | "kill"
        )
    });
    mentions_sessions && mentions_all && has_clear_verb
}

fn is_organize_sessions_nl(words: &[&str]) -> bool {
    let mentions_sessions = words.iter().any(|w| matches!(*w, "sessions" | "session"));
    if !mentions_sessions {
        return false;
    }
    // Route any request asking to figure out/inspect what sessions are working on or to
    // name/rename/label/title them to the scrollback-capable helper agent instead of the CWD heuristic.
    let requires_scrollback_or_naming = words.iter().any(|word| {
        word.split(['\'', '/', '-', '.', '?', '!']).any(|sub| {
            matches!(
                sub,
                "rename"
                    | "renaming"
                    | "name"
                    | "names"
                    | "named"
                    | "naming"
                    | "label"
                    | "labels"
                    | "labeled"
                    | "labelled"
                    | "relabel"
                    | "title"
                    | "titles"
                    | "titled"
                    | "retitle"
                    | "work"
                    | "working"
                    | "doing"
                    | "running"
                    | "activity"
                    | "task"
                    | "tasks"
                    | "topic"
                    | "topics"
                    | "scrollback"
                    | "output"
                    | "content"
                    | "contents"
                    | "context"
                    | "history"
                    | "logs"
                    | "describe"
                    | "summary"
                    | "figure"
                    | "inspect"
                    | "check"
                    | "read"
                    | "look"
                    | "understand"
                    | "infer"
                    | "summarize"
                    | "summarise"
                    | "detect"
                    | "what"
            )
        })
    });
    if requires_scrollback_or_naming {
        return false;
    }
    words.iter().any(|w| {
        matches!(
            *w,
            "organize" | "organise" | "group" | "categorize" | "categorise" | "sort" | "tidy"
        )
    })
}

fn current_env_username() -> Option<String> {
    std::env::var("USER")
        .ok()
        .or_else(|| std::env::var("LOGNAME").ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn strip_darwin_private_prefix(path: &Path) -> &Path {
    path.strip_prefix("/private").map_or(path, |_| {
        path.to_str()
            .and_then(|s| s.strip_prefix("/private"))
            .filter(|s| s.starts_with('/'))
            .map_or(path, Path::new)
    })
}

fn paths_match_home(a: &Path, b: &Path) -> bool {
    let a = strip_darwin_private_prefix(a);
    let b = strip_darwin_private_prefix(b);
    if a == b {
        return true;
    }
    match (a.to_str(), b.to_str()) {
        (Some(sa), Some(sb)) => sa
            .trim_end_matches('/')
            .eq_ignore_ascii_case(sb.trim_end_matches('/')),
        _ => false,
    }
}

fn is_home_dir_path(path: &Path, home_dir: Option<&Path>) -> bool {
    if !path.is_absolute() {
        return false;
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    if let Some(home) = home_dir {
        if paths_match_home(path, home) {
            return true;
        }
    }
    let mut normals = path.components().filter_map(|c| match c {
        std::path::Component::Normal(s) => s.to_str(),
        _ => None,
    });
    let Some(first) = normals.next() else {
        return false;
    };
    let Some(_second) = normals.next() else {
        return false;
    };
    normals.next().is_none()
        && (first.eq_ignore_ascii_case("users") || first.eq_ignore_ascii_case("home"))
}

fn is_home_dir_str(raw: &str, home_dir: Option<&Path>) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "~" {
        return true;
    }
    if trimmed == "/" {
        return false;
    }
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        return false;
    }
    if stripped.starts_with('/') {
        return is_home_dir_path(Path::new(stripped), home_dir);
    }
    false
}

fn matches_home_username(candidate: &str, home_dir: Option<&Path>, user_env: Option<&str>) -> bool {
    let cand = candidate.trim();
    if cand.is_empty() {
        return false;
    }
    if let Some(base) = home_dir
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if cand.eq_ignore_ascii_case(base) {
            return true;
        }
    }
    if let Some(user) = user_env.map(str::trim).filter(|s| !s.is_empty()) {
        if cand.eq_ignore_ascii_case(user) {
            return true;
        }
    }
    false
}

fn is_home_username_noise(label: &str, home_dir: Option<&Path>, user_env: Option<&str>) -> bool {
    let trimmed = label.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed == "~" || trimmed == "/" {
        return true;
    }
    if is_home_dir_str(trimmed, home_dir) {
        return true;
    }
    if matches_home_username(trimmed, home_dir, user_env) {
        return true;
    }
    if let Some((lhs, rhs)) = trimmed.split_once('@') {
        if matches_home_username(lhs, home_dir, user_env) {
            let after_colon = rhs.split_once(':').map(|(_, rest)| rest.trim());
            match after_colon {
                None | Some("") | Some("~") | Some("/") => return true,
                Some(path_part) if is_home_dir_str(path_part, home_dir) => return true,
                _ => {}
            }
        }
    }
    false
}

/// Detects auto-generated home-directory session titles such as `<user>`, `<user> #2`,
/// `<user> (agy)`, `<user> (agy) #3`, or `agy · <user>`.
fn is_home_username_title_noise(
    title: &str,
    home_dir: Option<&Path>,
    user_env: Option<&str>,
) -> bool {
    let trimmed = title.trim();
    if is_home_username_noise(trimmed, home_dir, user_env) {
        return true;
    }
    // Strip trailing ` #<digits>` disambiguator.
    let without_num = trimmed
        .rsplit_once(" #")
        .filter(|(_, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        .map_or(trimmed, |(head, _)| head.trim());
    if is_home_username_noise(without_num, home_dir, user_env) {
        return true;
    }
    // Strip trailing ` (<agent>)` suffix (e.g. `<user> (agy)`).
    if let Some((head, tail)) = without_num.rsplit_once(" (") {
        if tail.ends_with(')') && is_home_username_noise(head.trim(), home_dir, user_env) {
            return true;
        }
    }
    // Strip leading `<agent> · ` prefix (e.g. `agy · <user>`).
    if let Some((_, rhs)) = without_num.split_once(" · ") {
        if is_home_username_noise(rhs.trim(), home_dir, user_env) {
            return true;
        }
    }
    false
}

fn session_workspace_label_for_cwd(cwd: &Path, home_dir: Option<&Path>) -> String {
    if is_home_dir_path(cwd, home_dir) {
        "~".to_owned()
    } else {
        workspace_name_from_cwd(cwd)
    }
}

fn fallback_session_label_for_cwd(
    cwd: Option<&Path>,
    agent_slug: &str,
    home_dir: Option<&Path>,
    user_env: Option<&str>,
) -> String {
    let agent_clean = agent_slug.trim();
    let is_agent = !agent_clean.is_empty()
        && !agent_clean.eq_ignore_ascii_case("shell")
        && !agent_clean.eq_ignore_ascii_case("local");
    let dir_label = cwd.and_then(|p| {
        if is_home_dir_path(p, home_dir) {
            return None;
        }
        let ws = workspace_name_from_cwd(p);
        if ws == "shell" || ws == "/" || is_home_username_noise(&ws, home_dir, user_env) {
            None
        } else {
            Some(ws)
        }
    });
    match (is_agent, dir_label) {
        (true, Some(ws)) => format!("{agent_clean} · {ws}"),
        (true, None) => agent_clean.to_owned(),
        (false, Some(ws)) => ws,
        (false, None) => "shell".to_owned(),
    }
}

/// Filters noisy OSC 0/2 / OSC 7501 / OSC 133 dynamic titles (bare `$HOME`, `$USER`,
/// `<user>@<host>: ~`), keeping meaningful task/command/repo labels.
/// Strips `<user>@<host>: <path>` BEFORE final 64-char truncation so long absolute paths
/// preserve their leaf directory name instead of being clipped mid-path.
fn filter_dynamic_activity_title(
    raw: &str,
    home_dir: Option<&Path>,
    user_env: Option<&str>,
) -> Option<String> {
    let cleaned = sanitize_terminal_title(raw, 512)?;
    if is_home_username_noise(&cleaned, home_dir, user_env) {
        return None;
    }
    // Strip standard `<user>@<host>: <target>` shell prompt prefixes to inspect the real target.
    let extracted = if let Some((lhs, rhs)) = cleaned.split_once(':') {
        let lhs_trim = lhs.trim();
        let rhs_trim = rhs.trim();
        if let Some((u, host)) = lhs_trim.split_once('@') {
            if !host.is_empty()
                && !host.contains(' ')
                && matches_home_username(u, home_dir, user_env)
            {
                if rhs_trim.is_empty() || is_home_username_noise(rhs_trim, home_dir, user_env) {
                    return None;
                }
                if rhs_trim.starts_with("~/") || rhs_trim.starts_with('/') {
                    let base = rhs_trim
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .unwrap_or(rhs_trim)
                        .trim();
                    if !base.is_empty() && !is_home_username_noise(base, home_dir, user_env) {
                        base
                    } else {
                        return None;
                    }
                } else {
                    rhs_trim
                }
            } else {
                cleaned.as_str()
            }
        } else {
            cleaned.as_str()
        }
    } else {
        cleaned.as_str()
    };
    let capped: String = extracted.chars().take(64).collect();
    let final_trimmed = capped.trim();
    (!final_trimmed.is_empty()).then(|| final_trimmed.to_owned())
}

fn derive_session_group_label_with_env(
    cwd: Option<&str>,
    workspace: &str,
    agent_type: &str,
    title: &str,
    home_dir: Option<&Path>,
    user_env: Option<&str>,
) -> String {
    for raw in [cwd.unwrap_or(""), workspace] {
        let trimmed = raw.trim().trim_end_matches(['/', '\\']);
        if trimmed.is_empty()
            || is_home_dir_str(trimmed, home_dir)
            || is_home_username_noise(trimmed, home_dir, user_env)
        {
            continue;
        }
        if let Some(seg) = trimmed.split(['/', '\\']).rev().find(|s| {
            !s.is_empty()
                && !s.eq_ignore_ascii_case("home")
                && !s.eq_ignore_ascii_case("users")
                && !s.eq_ignore_ascii_case("tmp")
                && !matches!(*s, "~" | "." | "..")
                && !matches_home_username(s, home_dir, user_env)
        }) {
            return seg.to_owned();
        }
    }
    let agent = agent_type.trim();
    if !agent.is_empty()
        && !agent.eq_ignore_ascii_case("shell")
        && !agent.eq_ignore_ascii_case("local")
    {
        return agent.to_owned();
    }
    let clean_title = title.trim();
    if !clean_title.is_empty()
        && !is_generic_session_title_with_env(clean_title, home_dir, user_env)
    {
        return clean_title.to_owned();
    }
    "General".to_owned()
}

fn strip_numeric_disambiguator(title: &str) -> &str {
    let trimmed = title.trim();
    trimmed
        .rsplit_once(" #")
        .filter(|(_, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        .map_or(trimmed, |(head, _)| head.trim())
}

fn is_generic_session_title_with_env(
    title: &str,
    home_dir: Option<&Path>,
    user_env: Option<&str>,
) -> bool {
    let lower = title.trim().to_ascii_lowercase();
    if lower.is_empty() || is_home_username_title_noise(title, home_dir, user_env) {
        return true;
    }
    const GENERIC_PREFIXES: &[&str] = &[
        "session",
        "shell",
        "terminal",
        "term",
        "untitled",
        "new session",
        "zsh",
        "bash",
        "tab",
        "window",
    ];
    GENERIC_PREFIXES.iter().any(|prefix| {
        lower == *prefix
            || lower.strip_prefix(prefix).is_some_and(|rest| {
                let r = rest.trim_start_matches([' ', '-', '_', '#']);
                !r.is_empty() && r.chars().all(|c| c.is_ascii_digit())
            })
    })
}

fn extract_nl_target(words: &[&str], noun: &str) -> Option<String> {
    let target: Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| {
            *w != noun
                && !matches!(
                    *w,
                    "change"
                        | "switch"
                        | "set"
                        | "use"
                        | "go"
                        | "move"
                        | "load"
                        | "select"
                        | "make"
                        | "turn"
                        | "open"
                        | "show"
                        | "next"
                        | "cycle"
                        | "the"
                        | "my"
                        | "helper"
                        | "pet"
                        | "to"
                        | "into"
                        | "a"
                        | "an"
                        | "please"
                )
        })
        .collect();
    (!target.is_empty()).then(|| target.join(" "))
}

fn biome_alias_candidates(slug: &str) -> &'static [&'static str] {
    match slug {
        "space" | "cosmos" | "cosmic" | "stars" | "orbit" | "galaxy" | "nebula" | "astronaut"
        | "pcb" | "scifi" | "sci-fi" => &["space"],
        "temple" | "ancient" | "ruins" | "brazier" | "stone" | "torch" => {
            &["ancient-temple", "temple"]
        }
        "forest" | "enchanted" | "woods" | "trees" | "shroom" | "mushroom" | "grove" | "moss"
        | "nature" => &["enchanted-forest", "forest"],
        "ocean" | "sea" | "water" | "underwater" | "aqua" | "kelp" | "deep" | "reef"
        | "aquarium" => &["deep-ocean", "ocean"],
        "cyber" | "arcade" | "neon" | "cyberpunk" | "crt" | "synth" | "synthwave" | "retro" => {
            &["cyber-arcade", "cyber", "arcade"]
        }
        "studio" | "cozy" | "pegboard" | "warm" | "cabin" | "lofi" | "lo-fi" | "amber" => {
            &["cozy-studio", "studio", "cozy"]
        }
        "sakura" | "shrine" | "cherry" | "blossom" | "pink" | "lantern" | "zen" | "japan" => {
            &["sakura-shrine", "sakura", "shrine"]
        }
        "christmas" | "xmas" | "snow" | "pine" | "holiday" | "winter" | "festive" | "santa" => {
            &["christmas", "xmas"]
        }
        "halloween" | "spooky" | "spoky" | "scary" | "pumpkin" | "ghost" | "witch" | "haunted"
        | "goth" | "bats" => &["halloween", "spooky"],
        "july" | "fourth" | "4th" | "july4" | "fireworks" | "patriot" | "patriotic" => {
            &["fourth-of-july", "july"]
        }
        "desert" | "dunes" | "sand" | "oasis" => &["desert", "dunes"],
        "tundra" | "arctic" | "ice" | "glacier" | "frost" => &["tundra", "arctic", "ice"],
        "volcano" | "lava" | "magma" | "ember" | "caldera" => &["volcano", "lava"],
        "meadow" | "plains" | "grass" | "field" | "pasture" => &["meadow", "plains"],
        "library" | "books" | "study" | "archive" => &["library", "study"],
        _ => &[],
    }
}

fn fuzzy_biome_alias_match(word: &str) -> Option<&'static str> {
    const BIOME_FUZZY_TABLE: &[(&str, &[&str])] = &[
        (
            "halloween",
            &[
                "halloween",
                "spooky",
                "scary",
                "pumpkin",
                "ghost",
                "witch",
                "haunted",
            ],
        ),
        (
            "deep-ocean",
            &["ocean", "underwater", "aquarium", "water", "reef"],
        ),
        (
            "sakura-shrine",
            &["sakura", "cherry", "blossom", "shrine", "lantern"],
        ),
        (
            "cyber-arcade",
            &["cyber", "arcade", "cyberpunk", "synthwave", "retro"],
        ),
        (
            "christmas",
            &["christmas", "holiday", "winter", "festive", "santa"],
        ),
        (
            "enchanted-forest",
            &[
                "enchanted",
                "forest",
                "woods",
                "trees",
                "mushroom",
                "nature",
            ],
        ),
        (
            "fourth-of-july",
            &["fourth", "fireworks", "patriot", "patriotic"],
        ),
        ("cozy-studio", &["studio", "cabin", "pegboard", "amber"]),
        (
            "ancient-temple",
            &["ancient", "temple", "ruins", "brazier", "stone", "torch"],
        ),
        (
            "space",
            &[
                "space", "cosmos", "cosmic", "stars", "orbit", "galaxy", "nebula",
            ],
        ),
    ];

    for (biome_id, synonyms) in BIOME_FUZZY_TABLE {
        if synonyms.iter().any(|cand| is_fuzzy_word_match(word, cand)) {
            return Some(biome_id);
        }
    }
    None
}

fn is_fuzzy_word_match(word: &str, candidate: &str) -> bool {
    const STOP_WORDS: &[&str] = &[
        "switch", "change", "select", "please", "make", "this", "that", "with", "from", "into",
        "open", "show", "mode", "buddy", "theme", "biome", "start", "turn",
    ];
    if word == candidate {
        return true;
    }
    if STOP_WORDS.contains(&word) {
        return false;
    }
    let w_len = word.chars().count();
    let c_len = candidate.chars().count();
    let max_dist = if w_len >= 7 && c_len >= 7 {
        2
    } else if w_len >= 5 && c_len >= 5 {
        1
    } else {
        0
    };
    max_dist > 0 && levenshtein(word, candidate) <= max_dist
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    if a_chars.is_empty() {
        return b_chars.len();
    }
    if b_chars.is_empty() {
        return a_chars.len();
    }
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0usize; b_chars.len() + 1];
    for (i, &ac) in a_chars.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_chars.iter().enumerate() {
            let cost = usize::from(ac != bc);
            let del = prev[j + 1] + 1;
            let ins = curr[j] + 1;
            let sub = prev[j] + cost;
            curr[j + 1] = del.min(ins).min(sub);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

fn wrap_helper_log_lines(raw: &str, max_cols: usize) -> Vec<String> {
    wrap_helper_lines_bounded(raw, max_cols, None)
}

fn is_known_biome_shorthand(slug: &str) -> bool {
    !biome_alias_candidates(slug).is_empty()
}

fn wrap_helper_reply_lines(raw: &str, max_cols: usize, max_lines: usize) -> Vec<String> {
    wrap_helper_lines_bounded(raw, max_cols, Some(max_lines.max(1)))
}

fn wrap_helper_lines_bounded(raw: &str, max_cols: usize, max_lines: Option<usize>) -> Vec<String> {
    let limit = max_cols.max(16);
    let mut out: Vec<String> = Vec::new();
    let mut truncated = false;

    'outer: for raw_line in raw.replace("\r\n", "\n").lines() {
        let trimmed_end = raw_line.trim_end();
        if trimmed_end.trim().is_empty() {
            continue;
        }
        let mut current = String::new();
        let mut cur_len = 0usize;
        for word in trimmed_end.split_whitespace() {
            let word_len = word.chars().count();
            if cur_len > 0 && cur_len.saturating_add(1).saturating_add(word_len) > limit {
                if max_lines.is_some_and(|cap| out.len() >= cap) {
                    truncated = true;
                    break 'outer;
                }
                out.push(std::mem::take(&mut current));
                cur_len = 0;
            }
            if word_len > limit {
                if cur_len > 0 {
                    if max_lines.is_some_and(|cap| out.len() >= cap) {
                        truncated = true;
                        break 'outer;
                    }
                    out.push(std::mem::take(&mut current));
                    cur_len = 0;
                }
                let mut chunk = String::new();
                let mut chunk_len = 0usize;
                for ch in word.chars() {
                    if chunk_len >= limit {
                        if max_lines.is_some_and(|cap| out.len() >= cap) {
                            truncated = true;
                            break 'outer;
                        }
                        out.push(std::mem::take(&mut chunk));
                        chunk_len = 0;
                    }
                    chunk.push(ch);
                    chunk_len += 1;
                }
                if !chunk.is_empty() {
                    current = chunk;
                    cur_len = chunk_len;
                }
            } else {
                if cur_len > 0 {
                    current.push(' ');
                    cur_len += 1;
                }
                current.push_str(word);
                cur_len += word_len;
            }
        }
        if !current.is_empty() {
            if max_lines.is_some_and(|cap| out.len() >= cap) {
                truncated = true;
                break;
            }
            out.push(current);
        }
    }

    if truncated {
        if let Some(last) = out.last_mut() {
            *last = truncate_ellipsis(last, limit.saturating_sub(12));
            last.push_str(" [truncated]");
        }
    }
    out
}

fn palette_alias_candidates(slug: &str) -> &'static [&'static str] {
    match slug {
        "slate" | "dark" | "default" => &["slate-dark"],
        "graphite" | "mono" | "neutral" | "gray" | "grey" => &["graphite"],
        "paper" | "light" | "white" => &["paper-light"],
        "nord" | "arctic" => &["nord-clean"],
        _ => &[],
    }
}

fn resolve_live_workspace_cwd(
    cwd: Option<PathBuf>,
    process_cwd: Option<PathBuf>,
    home: Option<PathBuf>,
) -> PathBuf {
    let explicit = cwd.filter(|p| !p.as_os_str().is_empty());
    let current = process_cwd.filter(|p| !p.as_os_str().is_empty());
    explicit
        .or_else(|| {
            current
                .as_ref()
                .filter(|p| p.as_path() != Path::new("/"))
                .cloned()
        })
        .or(home)
        .or(current)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn strip_dot_local(host: &str) -> &str {
    if host.len() >= 6 && host[host.len() - 6..].eq_ignore_ascii_case(".local") {
        &host[..host.len() - 6]
    } else {
        host
    }
}

fn is_local_osc7_host(host: &str, local_host: &str) -> bool {
    let trimmed = host.trim();
    let norm_host = strip_dot_local(trimmed);
    let norm_local = strip_dot_local(local_host.trim());
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("local")
        || trimmed.eq_ignore_ascii_case("localhost")
        || norm_host.eq_ignore_ascii_case(norm_local)
}

fn validate_local_osc7_cwd(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.len() > 4096 || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let path = Path::new(raw);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_dir())
        .map(|_| path.to_path_buf())
}

fn format_print_context_status(pv: &crate::print_view::PrintViewState) -> String {
    let primary = pv
        .stage
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(pv.state.trim());
    let mut parts: Vec<String> = Vec::new();
    let label = if primary.is_empty() {
        "Offline".to_owned()
    } else {
        primary.to_owned()
    };
    if let Some(pct) = pv.progress_pct {
        parts.push(format!("{label} {pct}%"));
    } else {
        parts.push(label);
    }
    if let Some(job) = pv
        .active_job
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(job.to_owned());
    }
    if let (Some(cur), Some(tot)) = (pv.layer_current, pv.layer_total) {
        if tot > 0 {
            parts.push(format!("L{cur}/{tot}"));
        }
    }
    if let Some(rem) = pv.remaining_mins {
        if rem > 0 {
            parts.push(format!("{rem}m"));
        }
    }
    if let Some(err) = pv
        .print_error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("err {err}"));
    }
    if let Some(alert) = pv.hms_alerts.first() {
        parts.push(format!("HMS {}", alert.code));
    }
    parts.join(" · ")
}

fn format_buddy_brain_tag(brain_used: &str, latency_ms: u64) -> String {
    if brain_used == "local_llm" {
        format!(" [buddy · {latency_ms}ms]")
    } else if !brain_used.is_empty() {
        format!(" [buddy:{brain_used} · {latency_ms}ms]")
    } else {
        String::new()
    }
}

fn format_print_context_temps(pv: &crate::print_view::PrintViewState) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(noz) = pv.nozzle_c.filter(|v| v.is_finite()) {
        if let Some(tgt) = pv.nozzle_target_c.filter(|v| v.is_finite()) {
            parts.push(format!("Nozzle {noz:.0}/{tgt:.0}C"));
        } else {
            parts.push(format!("Nozzle {noz:.0}C"));
        }
    }
    if let Some(bed) = pv.bed_c.filter(|v| v.is_finite()) {
        if let Some(tgt) = pv.bed_target_c.filter(|v| v.is_finite()) {
            parts.push(format!("Bed {bed:.0}/{tgt:.0}C"));
        } else {
            parts.push(format!("Bed {bed:.0}C"));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

#[cfg(test)]
mod helper_intent_tests {
    use super::*;

    #[test]
    fn parses_slash_and_nl_intents_deterministically() {
        assert_eq!(
            parse_helper_intent("change biome to space"),
            HelperIntent::Biome(Some("space".into()))
        );
        assert_eq!(
            parse_helper_intent("Switch to ocean biome!"),
            HelperIntent::Biome(Some("ocean".into()))
        );
        assert_eq!(
            parse_helper_intent("/space"),
            HelperIntent::SlashShorthand("space".into())
        );
        assert_eq!(
            parse_helper_intent("/biome ancient temple"),
            HelperIntent::Biome(Some("ancient temple".into()))
        );
        assert_eq!(
            parse_helper_intent("switch theme to paper-light"),
            HelperIntent::Biome(Some("paper-light".into()))
        );
        assert_eq!(parse_helper_intent("show tickets"), HelperIntent::Tickets);
        assert_eq!(
            parse_helper_intent("open artifacts"),
            HelperIntent::Artifacts
        );
        assert_eq!(parse_helper_intent("open settings"), HelperIntent::Settings);
        assert_eq!(
            parse_helper_intent("change buddy to neko"),
            HelperIntent::Buddy(Some("neko".into()))
        );
        assert_eq!(
            parse_helper_intent("open buddy picker"),
            HelperIntent::Buddy(Some("picker".into()))
        );
        assert_eq!(
            parse_helper_intent("new session Build Check"),
            HelperIntent::NewSession(Some("Build Check".into()))
        );
        assert_eq!(
            parse_helper_intent("/new release-v2"),
            HelperIntent::NewSession(Some("release-v2".into()))
        );
        assert_eq!(parse_helper_intent("refresh"), HelperIntent::Refresh);
        assert_eq!(parse_helper_intent("status"), HelperIntent::Status);
        assert_eq!(parse_helper_intent("help"), HelperIntent::Help);
        assert_eq!(
            parse_helper_intent("biome: space"),
            HelperIntent::Biome(Some("space".into()))
        );
        assert_eq!(
            parse_helper_intent("/ask summarize open tickets"),
            HelperIntent::AgentPrompt("summarize open tickets".into())
        );
        assert_eq!(
            parse_helper_intent("/brain buddy"),
            HelperIntent::Brain(Some("buddy".into()))
        );
        assert_eq!(parse_helper_intent("/brain"), HelperIntent::Brain(None));
        assert_eq!(
            parse_helper_intent("turn biome to spoky"),
            HelperIntent::Biome(Some("spoky".into()))
        );
        assert_eq!(
            parse_helper_intent("what is a biome?"),
            HelperIntent::Unknown("what is a biome?".into())
        );
        assert_eq!(
            parse_helper_intent("nonsense query"),
            HelperIntent::Unknown("nonsense query".into())
        );
        assert_eq!(
            parse_helper_intent(
                "rename and organize all of my sessions by what they're working on"
            ),
            HelperIntent::Unknown(
                "rename and organize all of my sessions by what they're working on".into()
            )
        );
        assert_eq!(
            parse_helper_intent("figure out what each session is doing and name it"),
            HelperIntent::Unknown("figure out what each session is doing and name it".into())
        );
        assert_eq!(
            parse_helper_intent("organize all sessions"),
            HelperIntent::OrganizeSessions
        );
        assert_eq!(
            parse_helper_intent("group sessions by workspace"),
            HelperIntent::OrganizeSessions
        );
        assert_eq!(
            parse_helper_intent("clear all sessions"),
            HelperIntent::ClearAllSessions
        );
        assert_eq!(
            parse_helper_intent("delete all sessions"),
            HelperIntent::ClearAllSessions
        );
        assert_eq!(
            parse_helper_intent("close all sessions"),
            HelperIntent::ClearAllSessions
        );
        assert_eq!(
            parse_helper_intent("wipe all sessions"),
            HelperIntent::ClearAllSessions
        );
        assert_eq!(parse_helper_intent("speak"), HelperIntent::Speak);
        assert_eq!(parse_helper_intent("open speak"), HelperIntent::Speak);
        assert_eq!(
            parse_helper_intent("launch owo-speak"),
            HelperIntent::LaunchComponent("owo-speak".into())
        );
        assert_eq!(
            parse_helper_intent("start owo-speak"),
            HelperIntent::LaunchComponent("owo-speak".into())
        );
        assert_eq!(
            parse_helper_intent("open owo-speak"),
            HelperIntent::LaunchComponent("owo-speak".into())
        );
        assert_eq!(
            parse_helper_intent("open the owo-speak app"),
            HelperIntent::LaunchComponent("owo-speak".into())
        );
        assert_eq!(
            parse_helper_intent("/launch speak"),
            HelperIntent::LaunchComponent("speak".into())
        );
        assert_eq!(
            parse_helper_intent("start a new session"),
            HelperIntent::NewSession(None)
        );
        assert!(matches!(
            parse_helper_intent("create tile Deploy with script ./deploy.sh icon gear"),
            HelperIntent::Unknown(_)
        ));
        assert!(matches!(
            parse_helper_intent("create tile Agent with script ./agent.sh icon buddy"),
            HelperIntent::Unknown(_)
        ));
        assert!(matches!(
            parse_helper_intent("edit tile Deploy icon=buddy"),
            HelperIntent::Unknown(_)
        ));
    }

    #[test]
    fn ticket_449_helper_context_and_summary_include_components_and_tiles() {
        let mut shell = BoringShell::with_v16_demo_workspace();
        shell.set_live_plugin_slots(vec![LivePluginSlot {
            service_id: "speak".into(),
            display_name: "OwO Speak".into(),
            description: "Dictation".into(),
            launch_action: None,
            running: false,
            icon_key: None,
            surface_kind: None,
            start_without_launch_action: false,
        }]);
        let tile = CustomSessionPreset {
            id: "deploy".into(),
            name: "Deploy".into(),
            agent_kind: "shell".into(),
            icon: Some("gear".into()),
            workspace_mode: SessionWorkspaceMode::Current,
            setup_commands: Vec::new(),
            command: "./deploy.sh".into(),
            args: Vec::new(),
            auth_providers: Vec::new(),
        };
        assert!(shell.upsert_custom_session_preset(tile, true, 100).is_ok());

        let summary = shell.build_helper_workspace_summary();
        assert!(summary.contains("components=[speak(stopped)]"), "{summary}");
        assert!(summary.contains("tiles=[deploy:Deploy[gear]]"), "{summary}");
        assert!(summary.contains("default_tile=deploy"), "{summary}");

        shell.select_helper_brain_from_ui(HelperBrainSelection::Buddy);
        shell.queue_helper_agent_request("create a tile");
        let actions = shell.take_buddy_actions();
        let ask = actions.into_iter().find_map(|a| match a {
            BuddyShellAction::Ask {
                workspace_context, ..
            } => Some(workspace_context),
            _ => None,
        });
        assert!(ask.is_some(), "expected BuddyShellAction::Ask");
        if let Some(ask) = ask {
            assert_eq!(ask["components"][0]["service_id"], json!("speak"));
            assert_eq!(ask["components"][0]["display_name"], json!("OwO Speak"));
            assert_eq!(ask["tiles"][0]["id"], json!("deploy"));
            assert_eq!(ask["tiles"][0]["icon"], json!("gear"));
            assert_eq!(ask["tiles"][0]["default"], json!(true));
            assert_eq!(ask["default_tile"], json!("deploy"));
        }
    }

    #[test]
    fn ticket_438_helper_organize_sessions_creates_folders_renames_moves_and_prunes_empty() {
        let mut shell = BoringShell::with_v16_demo_workspace();
        let _ = shell.take_pty_actions();

        // Add a stale empty folder and generic-titled sessions across workspaces.
        let stale_folder_id = shell.left_rail.create_folder(Some("StaleEmpty"));
        shell.left_rail.cancel_inline_rename();
        let s1 = shell.left_rail.sessions()[0].id.clone();
        let s2 = shell.left_rail.sessions()[1].id.clone();
        let _ = shell
            .left_rail
            .update_session_fallback_identity(&s1, None, Some("shell 1"));
        let _ = shell
            .left_rail
            .update_session_fallback_identity(&s2, None, Some("shell 2"));
        shell.apply_session_cwd(&s1, "/workspace/alpha-api");
        shell.apply_session_cwd(&s2, "/workspace/alpha-api");

        shell.run_helper_command("/organize", 1_000);

        let actions = shell.take_pty_actions();
        assert!(
            actions.iter().any(|a| matches!(
                a,
                PtyShellAction::CreateFolder { name, .. } if name == "alpha-api"
            )),
            "expected CreateFolder for alpha-api, got {actions:?}"
        );
        assert!(
            actions.iter().any(|a| matches!(
                a,
                PtyShellAction::RenameSession { session_id, title }
                    if session_id == &s1 && title.starts_with("alpha-api")
            )),
            "expected RenameSession for s1, got {actions:?}"
        );
        assert!(
            actions.iter().any(|a| matches!(
                a,
                PtyShellAction::MoveSession { session_id, folder_id: Some(_) }
                    if session_id == &s1
            )),
            "expected MoveSession for s1, got {actions:?}"
        );
        assert!(
            actions.iter().any(|a| matches!(
                a,
                PtyShellAction::DeleteFolder { folder_id } if folder_id == &stale_folder_id
            )),
            "expected DeleteFolder for stale empty folder, got {actions:?}"
        );
        assert!(
            !shell
                .left_rail
                .folders()
                .iter()
                .any(|f| f.id == stale_folder_id),
            "stale empty folder should be removed from left rail"
        );
    }

    #[test]
    fn ticket_438_helper_clear_and_delete_all_sessions_closes_every_session() {
        for prompt in ["clear all sessions", "delete all sessions"] {
            let mut shell = BoringShell::with_v16_demo_workspace();
            let _ = shell.take_pty_actions();
            let expected_ids: Vec<String> = shell
                .left_rail
                .sessions()
                .iter()
                .map(|s| s.id.clone())
                .collect();
            assert!(!expected_ids.is_empty());

            shell.run_helper_command(prompt, 2_000);

            assert!(
                shell.left_rail.sessions().is_empty(),
                "expected all sessions cleared for `{prompt}`"
            );
            let closed_ids: Vec<String> = shell
                .take_pty_actions()
                .into_iter()
                .filter_map(|a| match a {
                    PtyShellAction::CloseSession { session_id } => Some(session_id),
                    _ => None,
                })
                .collect();
            assert_eq!(closed_ids, expected_ids, "for prompt `{prompt}`");
        }
    }

    #[test]
    fn wraps_and_bounds_helper_agent_replies() {
        let wrapped = wrap_helper_reply_lines(
            "first line\n\nsecond line with several words that should wrap cleanly onto another line",
            30,
            10,
        );
        assert!(wrapped.len() >= 3);
        assert_eq!(wrapped[0], "first line");
        assert!(wrapped.iter().all(|l| l.chars().count() <= 30));

        let long_token = "a".repeat(65);
        let split = wrap_helper_reply_lines(&long_token, 20, 10);
        assert_eq!(split.len(), 4);
        assert!(split.iter().all(|l| l.chars().count() <= 20));

        let many_lines = (0..12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let capped = wrap_helper_reply_lines(&many_lines, 40, 3);
        assert_eq!(capped.len(), 3);
        assert!(capped[2].ends_with("[truncated]"));
    }

    #[test]
    fn ticket_148_habitat_buddy_click_opens_picker_without_cycling_species() {
        let mut shell = BoringShell::with_v16_demo_workspace();
        let _ = crate::pack_loader::load_biome_pack_dir(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../spec/packs/biomes/ancient-temple"),
            shell.palette_registry_mut(),
        );
        assert!(shell.select_biome("ancient-temple"));
        let before_id = shell.left_rail.habitat().helper_buddy_id().to_owned();
        let expected_idx = shell
            .buddy_catalog()
            .all_entries()
            .iter()
            .position(|e| e.id == before_id)
            .unwrap_or(0);
        let _ = shell.apply_pointer_click("habitat_buddy", 1, (80.0, 80.0), &[], (1440, 900), 100);
        assert_eq!(
            shell.buddy_picker_target(),
            Some(&BuddyPickerTarget::Helper)
        );
        assert_eq!(shell.left_rail.habitat().helper_buddy_id(), before_id);
        assert_eq!(shell.buddy_picker_idx, expected_idx);
    }

    #[test]
    fn ticket_148_buddy_hat_none_is_respected_in_christmas_and_deep_ocean() {
        let mut hab = crate::left_rail::HabitatState::default();
        assert_eq!(hab.hat, BuddyHat::Auto);
        assert_eq!(hab.effective_hat("christmas"), BuddyHat::Santa);
        assert_eq!(hab.effective_hat("deep-ocean"), BuddyHat::Scuba);
        hab.hat = BuddyHat::None;
        assert_eq!(hab.effective_hat("christmas"), BuddyHat::None);
        assert_eq!(hab.effective_hat("deep-ocean"), BuddyHat::None);

        // PersistedMuxWorkspace preserves explicit BuddyHat::None across reload.
        let mut shell = BoringShell::with_v16_demo_workspace();
        shell.left_rail.habitat_mut().hat = BuddyHat::None;
        let ws = shell.persisted_workspace_state();
        assert_eq!(ws.habitat_hat.as_deref(), Some("none"));
        let mut restored = BoringShell::with_v16_demo_workspace();
        assert_eq!(restored.left_rail.habitat().hat, BuddyHat::Auto);
        restored.apply_persisted_workspace(ws);
        assert_eq!(restored.left_rail.habitat().hat, BuddyHat::None);
    }

    #[test]
    fn ticket_148_habitat_prop_clicks_walk_set_quip_and_queue_prop_event() {
        let mut shell = BoringShell::with_v16_demo_workspace();
        let _ = crate::pack_loader::load_biome_pack_dir(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../spec/packs/biomes/ancient-temple"),
            shell.palette_registry_mut(),
        );
        assert!(shell.select_biome("ancient-temple"));
        let mut sessions = shell.left_rail.sessions().to_vec();
        for s in &mut sessions {
            s.status = SessionStatus::Running;
            s.link_state = SessionLinkState::Connected;
            s.disconnected = false;
        }
        shell.left_rail.replace_sessions(
            shell.left_rail.folders().to_vec(),
            sessions,
            Some("mux-dev"),
        );
        shell.left_rail.tick_habitat(0, false, false);
        shell.left_rail.set_habitat_biome("ancient-temple");

        let _ = shell.apply_pointer_click(
            "habitat_prop_left",
            1,
            (30.0, 80.0),
            &[],
            (1440, 900),
            1_000,
        );
        assert_eq!(
            shell.left_rail.habitat().left_prop.quip.as_deref(),
            Some("warming by the torch")
        );
        assert!(shell.left_rail.habitat().bubble().text.is_none());
        assert!(
            (shell.left_rail.habitat().target_x - crate::left_rail::HABITAT_STAGE_MIN_X).abs()
                < f64::EPSILON
        );
        assert!(shell.left_rail.habitat().left_prop.active);

        // Second rapid click within 450ms emits double_tap.
        let _ = shell.apply_pointer_click(
            "habitat_prop_left",
            1,
            (30.0, 80.0),
            &[],
            (1440, 900),
            1_200,
        );
        // Right prop click walks right and queues right prop_id.
        let _ = shell.apply_pointer_click(
            "habitat_prop_right",
            1,
            (250.0, 80.0),
            &[],
            (1440, 900),
            2_000,
        );
        assert_eq!(
            shell.left_rail.habitat().right_prop.quip.as_deref(),
            Some("reading rune totem")
        );
        assert!(shell.left_rail.habitat().bubble().text.is_none());
        assert!(
            (shell.left_rail.habitat().target_x - crate::left_rail::HABITAT_STAGE_MAX_X).abs()
                < f64::EPSILON
        );
        assert!(shell.left_rail.habitat().right_prop.active);

        let actions = shell.take_buddy_actions();
        assert_eq!(
            actions,
            vec![
                BuddyShellAction::PropEvent {
                    prop_id: "temple-brazier".to_owned(),
                    event: "tap".to_owned(),
                },
                BuddyShellAction::PropEvent {
                    prop_id: "temple-brazier".to_owned(),
                    event: "double_tap".to_owned(),
                },
                BuddyShellAction::PropEvent {
                    prop_id: "mossy-rune-totem".to_owned(),
                    event: "tap".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn ticket_148_buddy_roaming_setting_controls_tick_animations() {
        let mut shell = BoringShell::with_v16_demo_workspace();
        let _ = crate::pack_loader::load_biome_pack_dir(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../spec/packs/biomes/ancient-temple"),
            shell.palette_registry_mut(),
        );
        assert!(shell.select_biome("ancient-temple"));
        let mut sessions = shell.left_rail.sessions().to_vec();
        for s in &mut sessions {
            s.status = SessionStatus::Running;
            s.link_state = SessionLinkState::Connected;
            s.disconnected = false;
        }
        shell.left_rail.replace_sessions(
            shell.left_rail.folders().to_vec(),
            sessions,
            Some("mux-dev"),
        );
        let _ = shell.settings.set_value("buddy.roaming", json!(false), 100);
        assert!(!shell.buddy_roaming());
        let start_x = shell.left_rail.habitat().x;
        let past_wander = shell
            .left_rail
            .habitat()
            .next_wander_ms
            .saturating_add(5_000);
        let _ = shell.tick_animations(past_wander);
        assert!((shell.left_rail.habitat().x - start_x).abs() < f64::EPSILON);
        assert!((shell.left_rail.habitat().target_x - start_x).abs() < f64::EPSILON);
    }

    #[test]
    fn ticket_415_habitat_motion_stays_in_8hz_ambient_pacing() {
        use crate::frame_pacing::{
            compute_frame_demand, ActivityDemand, FramePacer, FunAmbientState, PresentDriver,
            PresentWakeContext, FUN_AMBIENT_ACTIVE_HZ,
        };

        let mut shell = BoringShell::with_v16_demo_workspace();
        let _ = crate::pack_loader::load_biome_pack_dir(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../spec/packs/biomes/ancient-temple"),
            shell.palette_registry_mut(),
        );
        assert!(shell.select_biome("ancient-temple"));
        let mut sessions = shell.left_rail.sessions().to_vec();
        for s in &mut sessions {
            s.status = SessionStatus::Running;
            s.link_state = SessionLinkState::Connected;
            s.disconnected = false;
        }
        shell.left_rail.replace_sessions(
            shell.left_rail.folders().to_vec(),
            sessions,
            Some("mux-dev"),
        );

        // Trigger both autonomous walking and an overflowing speech bubble.
        shell.left_rail.habitat_mut().target_x = shell.left_rail.habitat().x + 60.0;
        shell.left_rail.habitat_mut().bubble.text =
            Some("Deploying production microservices across all three regions now!".to_owned());
        assert!(shell.left_rail.habitat().is_moving());

        let fast_motion = shell.tick_animations(5_000);
        assert!(
            !fast_motion,
            "habitat walking/bubble motion must not escalate Fun mode to 120 Hz fast_motion"
        );

        let demand = compute_frame_demand(
            true,
            120,
            false,
            fast_motion,
            FunAmbientState::Active,
            false,
            false,
        );
        assert_eq!(
            demand,
            ActivityDemand::AmbientAnimation {
                desired_hz: FUN_AMBIENT_ACTIVE_HZ,
            }
        );

        let pacer = FramePacer::new(120, false);
        let driver = pacer.select_present_driver(
            1_000_000_000,
            demand,
            PresentWakeContext {
                pty_fd_wakeup_armed: true,
                ..PresentWakeContext::default()
            },
        );
        assert!(
            matches!(driver, PresentDriver::OneShotTimer(_)),
            "idle Fun habitat motion must use OneShotTimer (8 Hz), not CVDisplayLink: {driver:?}"
        );
    }

    #[test]
    fn ticket_242_new_session_spawns_queue_create_without_preceding_reconnect() {
        let mut live_shell = BoringShell::with_v16_live_workspace(
            Some(PathBuf::from("/tmp")),
            Some("test-host".to_owned()),
        );
        live_shell.live_pty_enabled = true;
        let _ = live_shell.take_pty_actions();

        let local_id =
            live_shell.spawn_live_local_session(PathBuf::from("/tmp"), "claude", Some("my-claude"));
        let local_actions = live_shell.take_pty_actions();
        assert!(
            !local_actions
                .iter()
                .any(|a| matches!(a, PtyShellAction::ReconnectActive { .. })),
            "spawn_live_local_session must not emit ReconnectActive before CreateSession: {local_actions:?}"
        );
        assert_eq!(local_actions.len(), 1);
        assert!(matches!(
            &local_actions[0],
            PtyShellAction::CreateSession {
                session_id,
                title,
                agent,
                program,
                ..
            } if session_id == &local_id
                && title == "my-claude"
                && agent.as_deref() == Some("claude")
                && program.as_deref() == Some("claude")
        ));

        let quick_live_id = live_shell.spawn_quick_session(10_000);
        let quick_live_actions = live_shell.take_pty_actions();
        assert!(
            !quick_live_actions
                .iter()
                .any(|a| matches!(a, PtyShellAction::ReconnectActive { .. })),
            "live spawn_quick_session must not emit ReconnectActive: {quick_live_actions:?}"
        );
        assert_eq!(quick_live_actions.len(), 1);
        assert!(matches!(
            &quick_live_actions[0],
            PtyShellAction::CreateSession { session_id, .. } if session_id == &quick_live_id
        ));

        let remote_slot = LiveRemoteHostSlot {
            host_id: "prod-box".to_owned(),
            transport: "ssh".to_owned(),
            target: Some("ops@prod-box".to_owned()),
            link_state: Some("connected".to_owned()),
        };
        let remote_id = live_shell.spawn_live_remote_session(&remote_slot, "shell", Some("ops"));
        let remote_actions = live_shell.take_pty_actions();
        assert!(
            !remote_actions
                .iter()
                .any(|a| matches!(a, PtyShellAction::ReconnectActive { .. })),
            "spawn_live_remote_session must not emit ReconnectActive: {remote_actions:?}"
        );
        assert_eq!(remote_actions.len(), 1);
        assert!(matches!(
            &remote_actions[0],
            PtyShellAction::CreateSession {
                session_id,
                host_id,
                ..
            } if session_id == &remote_id && host_id.as_deref() == Some("prod-box")
        ));

        // Demo workspace quick spawn and template spawn must also skip ReconnectActive.
        let mut demo_shell = BoringShell::with_v16_demo_workspace();
        demo_shell.live_pty_enabled = true;
        let _ = demo_shell.take_pty_actions();

        let quick_demo_id = demo_shell.spawn_quick_session(20_000);
        let quick_demo_actions = demo_shell.take_pty_actions();
        assert!(
            !quick_demo_actions
                .iter()
                .any(|a| matches!(a, PtyShellAction::ReconnectActive { .. })),
            "demo spawn_quick_session must not emit ReconnectActive: {quick_demo_actions:?}"
        );
        assert_eq!(quick_demo_actions.len(), 1);
        assert!(matches!(
            &quick_demo_actions[0],
            PtyShellAction::CreateSession { session_id, .. } if session_id == &quick_demo_id
        ));

        demo_shell
            .session_picker_name_editor
            .set_text("custom-copy");
        let _ = demo_shell.open_core_v2_session("mux-dev", 21_000);
        let picker_actions = demo_shell.take_pty_actions();
        assert!(
            !picker_actions
                .iter()
                .any(|a| matches!(a, PtyShellAction::ReconnectActive { .. })),
            "open_core_v2_session creating a new session must not emit ReconnectActive: {picker_actions:?}"
        );
        assert_eq!(picker_actions.len(), 1);
        assert!(matches!(
            &picker_actions[0],
            PtyShellAction::CreateSession { title, .. } if title == "custom-copy"
        ));

        // Switching to an existing detached session must still emit ReconnectActive.
        assert!(demo_shell.left_rail.select_session("mux-dev"));
        demo_shell.sync_terminal_session();
        let switch_actions = demo_shell.take_pty_actions();
        assert!(
            switch_actions.iter().any(|a| matches!(
                a,
                PtyShellAction::ReconnectActive { session_id } if session_id == "mux-dev"
            )),
            "switching to an existing detached session must still queue ReconnectActive: {switch_actions:?}"
        );
    }

    #[test]
    fn resolve_live_workspace_cwd_defaults_app_root_to_home() {
        let home = Some(PathBuf::from("/tmp/fake-home"));
        assert_eq!(
            resolve_live_workspace_cwd(None, Some(PathBuf::from("/")), home.clone()),
            PathBuf::from("/tmp/fake-home")
        );
        assert_eq!(
            resolve_live_workspace_cwd(None, Some(PathBuf::from("/tmp/repo")), home.clone()),
            PathBuf::from("/tmp/repo")
        );
        assert_eq!(
            resolve_live_workspace_cwd(
                Some(PathBuf::from("/")),
                Some(PathBuf::from("/tmp/repo")),
                home.clone()
            ),
            PathBuf::from("/")
        );
        assert_eq!(
            resolve_live_workspace_cwd(None, Some(PathBuf::from("/")), None),
            PathBuf::from("/")
        );
    }

    #[test]
    fn osc7_cwd_sync_updates_session_cwds_and_queues_coalesced_ptyd_action(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("owo-mux-osc7-{}", std::process::id()));
        let dir_a = root.join("repo-a");
        let dir_b = root.join("repo-b");
        std::fs::create_dir_all(&dir_a)?;
        std::fs::create_dir_all(&dir_b)?;

        let mut shell =
            BoringShell::with_v16_live_workspace(Some(dir_a.clone()), Some("my-mac".into()));
        let active_id = shell.left_rail().active_session_id().to_owned();
        let _ = shell.take_pty_actions();

        // apply_session_cwd must insert even when session_id was absent.
        shell.apply_session_cwd("new-session", &dir_a.to_string_lossy());
        assert_eq!(shell.session_cwd("new-session"), Some(dir_a.as_path()));

        // Foreign OSC 7 host is ignored.
        let foreign = format!("\x1b]7;file://prod-box.example{}\x07", dir_b.display());
        shell.terminal_mut().feed_bytes(foreign.as_bytes());
        assert!(!shell.sync_terminal_cwds());
        assert_eq!(shell.active_session_cwd(), dir_a.as_path());
        assert!(shell.take_pty_actions().is_empty());

        // Local host with mixed-case `.Local` suffix updates SessionLedger and queues SetSessionCwd,
        // and consecutive CWD changes coalesce into a single pending SetSessionCwd action.
        let dir_c = root.join("repo-c");
        std::fs::create_dir_all(&dir_c)?;
        let osc7_b = format!("\x1b]7;file://my-mac.Local{}\x07", dir_b.display());
        let osc7_c = format!("\x1b]7;file://my-mac.local{}\x07", dir_c.display());
        shell.terminal_mut().feed_bytes(osc7_b.as_bytes());
        assert!(shell.sync_terminal_cwds());
        shell.terminal_mut().feed_bytes(osc7_c.as_bytes());
        assert!(shell.sync_terminal_cwds());
        assert_eq!(shell.active_session_cwd(), dir_c.as_path());
        let actions = shell.take_pty_actions();
        assert_eq!(
            actions,
            vec![PtyShellAction::SetSessionCwd {
                session_id: active_id.clone(),
                cwd: dir_c.to_string_lossy().into_owned(),
            }]
        );

        // Traversal (`..`) and non-existent paths are rejected without mutating SessionLedger.
        let bad_traversal = format!("\x1b]7;file://localhost{}/../repo-a\x07", dir_b.display());
        shell.terminal_mut().feed_bytes(bad_traversal.as_bytes());
        assert!(!shell.sync_terminal_cwds());
        assert_eq!(shell.active_session_cwd(), dir_c.as_path());
        assert!(shell.take_pty_actions().is_empty());

        // Repeating the same directory is a no-op.
        shell.terminal_mut().feed_bytes(osc7_c.as_bytes());
        assert!(!shell.sync_terminal_cwds());
        assert!(shell.take_pty_actions().is_empty());

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn cmd_click_toggles_multi_select_and_plain_click_or_escape_clears(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = BoringShell::with_v16_demo_workspace();
        let clock = owo_ctl::UptimeClock;
        let sessions: Vec<String> = shell
            .left_rail()
            .sessions()
            .iter()
            .map(|s| s.id.clone())
            .collect();
        assert!(sessions.len() >= 3);
        let s0 = sessions[0].clone();
        let s1 = sessions[1].clone();
        let s2 = sessions[2].clone();
        assert_eq!(shell.left_rail().active_session_id(), s0);
        assert!(shell.left_rail().selected_session_ids().is_empty());

        // Cmd+Click second session seeds with active session (s0) + s1.
        let batch = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some(format!("session_tile_{s1}")),
                meta: true,
            }],
            extra: serde_json::Map::new(),
        };
        shell.inject_batch(&batch, &clock)?;
        assert_eq!(
            shell.left_rail().selected_session_ids(),
            &[s0.clone(), s1.clone()]
        );

        // Cmd+Click third session adds s2; Cmd+Click s2 again removes it.
        let toggle_s2 = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some(format!("session_tile_{s2}")),
                meta: true,
            }],
            extra: serde_json::Map::new(),
        };
        shell.inject_batch(&toggle_s2, &clock)?;
        assert_eq!(
            shell.left_rail().selected_session_ids(),
            &[s0.clone(), s1.clone(), s2.clone()]
        );
        shell.inject_batch(&toggle_s2, &clock)?;
        assert_eq!(
            shell.left_rail().selected_session_ids(),
            &[s0.clone(), s1.clone()]
        );

        // Escape clears multi-selection.
        let esc = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "Escape".into(),
                modifiers: Vec::new(),
                count: 1,
            }],
            extra: serde_json::Map::new(),
        };
        shell.inject_batch(&esc, &clock)?;
        assert!(shell.left_rail().selected_session_ids().is_empty());

        // Re-select 2 sessions, then plain click clears multi-selection.
        shell.inject_batch(&batch, &clock)?;
        assert_eq!(shell.left_rail().selected_session_ids().len(), 2);
        let plain_click = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some(format!("session_tile_{s2}")),
                meta: false,
            }],
            extra: serde_json::Map::new(),
        };
        shell.inject_batch(&plain_click, &clock)?;
        assert!(shell.left_rail().selected_session_ids().is_empty());
        Ok(())
    }

    #[test]
    fn broadcast_overlay_renders_and_sends_input_to_all_selected_sessions(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = BoringShell::with_v16_demo_workspace();
        let clock = owo_ctl::UptimeClock;
        let s0 = shell.left_rail().sessions()[0].id.clone();
        let s1 = shell.left_rail().sessions()[1].id.clone();

        // Not visible in single-select.
        let (scene_single, _) =
            shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 2_000)?;
        assert!(!scene_single
            .quads
            .iter()
            .any(|q| q.id == "broadcast_overlay"));

        // Cmd+Click s1 -> 2 sessions selected -> broadcast overlay appears.
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some(format!("session_tile_{s1}")),
                    meta: true,
                }],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        let (scene_multi, rects_multi) =
            shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 2_000)?;
        assert!(scene_multi
            .quads
            .iter()
            .any(|q| q.id == "broadcast_overlay"));
        assert!(scene_multi
            .texts
            .iter()
            .any(|t| t.id == "broadcast_header" && t.text == "2 sessions selected"));
        assert!(rects_multi.iter().any(|r| r.id == "broadcast_send_btn"));
        assert!(rects_multi
            .iter()
            .any(|r| r.id == "broadcast_close_all_btn"));
        assert!(rects_multi.iter().any(|r| r.id == "broadcast_clear_btn"));

        // Type "echo hix", Backspace -> "echo hi", Enter -> broadcasts "echo hi\n" to s0 and s1.
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![
                    InjectEvent::Text {
                        text: "echo hix".into(),
                    },
                    InjectEvent::KeyTap {
                        key: "Backspace".into(),
                        modifiers: Vec::new(),
                        count: 1,
                    },
                    InjectEvent::KeyTap {
                        key: "Enter".into(),
                        modifiers: Vec::new(),
                        count: 1,
                    },
                ],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        assert!(shell.broadcast_input().is_empty());
        let actions = shell.take_pty_actions();
        assert_eq!(
            actions,
            vec![
                PtyShellAction::SendInput {
                    session_id: s0.clone(),
                    data: "echo hi\n".into(),
                },
                PtyShellAction::SendInput {
                    session_id: s1.clone(),
                    data: "echo hi\n".into(),
                },
            ]
        );

        // Clicking Send button also broadcasts and clears input.
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![
                    InjectEvent::Text { text: "pwd".into() },
                    InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some("broadcast_send_btn".into()),
                        meta: false,
                    },
                ],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        assert!(shell.broadcast_input().is_empty());
        let send_actions = shell.take_pty_actions();
        assert_eq!(
            send_actions,
            vec![
                PtyShellAction::SendInput {
                    session_id: s0,
                    data: "pwd\n".into(),
                },
                PtyShellAction::SendInput {
                    session_id: s1,
                    data: "pwd\n".into(),
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn broadcast_close_all_queues_session_close_and_clears_selection(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = BoringShell::with_v16_demo_workspace();
        let clock = owo_ctl::UptimeClock;
        let s0 = shell.left_rail().sessions()[0].id.clone();
        let s1 = shell.left_rail().sessions()[1].id.clone();

        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![
                    InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some(format!("session_tile_{s1}")),
                        meta: true,
                    },
                    InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some("broadcast_close_all_btn".into()),
                        meta: false,
                    },
                ],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        assert!(shell.left_rail().selected_session_ids().is_empty());
        let closed: Vec<String> = shell
            .take_pty_actions()
            .into_iter()
            .filter_map(|a| match a {
                PtyShellAction::CloseSession { session_id } => Some(session_id),
                _ => None,
            })
            .collect();
        assert_eq!(closed, vec![s0, s1]);
        Ok(())
    }

    #[test]
    fn multi_select_broadcast_overlay_preserves_layout_invariance(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = BoringShell::with_v16_demo_workspace();
        let _ = crate::pack_loader::load_biome_pack_dir(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../spec/packs/biomes/ancient-temple"),
            shell.palette_registry_mut(),
        );
        let clock = owo_ctl::UptimeClock;
        let s1 = shell.left_rail().sessions()[1].id.clone();
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some(format!("session_tile_{s1}")),
                    meta: true,
                }],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        assert!(shell.left_rail().is_multi_select_active());

        assert!(shell.select_biome("slate-dark"));
        let (_, boring_rects) =
            shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 4_000)?;
        assert!(shell.select_biome("ancient-temple"));
        let (_, fun_rects) =
            shell.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 2.0, 4_000)?;

        for id in [
            "top_bar",
            "left_rail",
            "terminal_pane",
            "right_panel",
            "broadcast_overlay",
            "broadcast_input",
            "broadcast_send_btn",
            "broadcast_close_all_btn",
            "broadcast_clear_btn",
        ] {
            let b = boring_rects.iter().find(|r| r.id == id);
            let f = fun_rects.iter().find(|r| r.id == id);
            assert_eq!(b, f, "layout rect mismatch for {id}");
        }
        Ok(())
    }

    #[test]
    fn cmd_down_and_up_double_tap_jump_attention_sessions_and_wrap(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = BoringShell::with_v16_demo_workspace();
        let ids: Vec<String> = shell
            .left_rail()
            .sessions()
            .iter()
            .map(|s| s.id.clone())
            .collect();
        assert!(ids.len() >= 5);
        for id in &ids {
            shell.left_rail_mut().set_session_live_status(
                id,
                SessionStatus::Idle,
                crate::left_rail::SessionLinkState::Connected,
                false,
            );
        }
        shell.left_rail_mut().set_session_live_status(
            &ids[2],
            SessionStatus::NeedsAttention,
            crate::left_rail::SessionLinkState::Connected,
            false,
        );
        shell.left_rail_mut().set_session_live_status(
            &ids[4],
            SessionStatus::Error,
            crate::left_rail::SessionLinkState::Connected,
            false,
        );
        assert!(shell.select_session(&ids[0]));
        let clock = owo_ctl::UptimeClock;
        let cmd_tap = |key: &str| InjectEvent::KeyTap {
            key: key.to_owned(),
            modifiers: vec!["cmd".to_owned()],
            count: 1,
        };

        // Cmd+Down x2 jumps from ids[0] -> ids[2] (NeedsAttention).
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![
                    cmd_tap("ArrowDown"),
                    InjectEvent::AdvanceMs { ms: 80 },
                    cmd_tap("ArrowDown"),
                ],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        assert_eq!(shell.left_rail().active_session_id(), ids[2]);

        // Cmd+Down x2 again jumps ids[2] -> ids[4] (Error).
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![
                    InjectEvent::AdvanceMs { ms: 400 },
                    cmd_tap("ArrowDown"),
                    InjectEvent::AdvanceMs { ms: 80 },
                    cmd_tap("ArrowDown"),
                ],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        assert_eq!(shell.left_rail().active_session_id(), ids[4]);

        // Cmd+Down x2 wraps around from ids[4] -> ids[2].
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![
                    InjectEvent::AdvanceMs { ms: 400 },
                    cmd_tap("ArrowDown"),
                    InjectEvent::AdvanceMs { ms: 80 },
                    cmd_tap("ArrowDown"),
                ],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        assert_eq!(shell.left_rail().active_session_id(), ids[2]);

        // Cmd+Up x2 wraps backwards from ids[2] -> ids[4].
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![
                    InjectEvent::AdvanceMs { ms: 400 },
                    cmd_tap("ArrowUp"),
                    InjectEvent::AdvanceMs { ms: 80 },
                    cmd_tap("ArrowUp"),
                ],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        assert_eq!(shell.left_rail().active_session_id(), ids[4]);

        // Cmd+Up x2 jumps backwards from ids[4] -> ids[2].
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![
                    InjectEvent::AdvanceMs { ms: 400 },
                    cmd_tap("ArrowUp"),
                    InjectEvent::AdvanceMs { ms: 80 },
                    cmd_tap("ArrowUp"),
                ],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        assert_eq!(shell.left_rail().active_session_id(), ids[2]);
        Ok(())
    }

    #[test]
    fn cmd_down_double_tap_is_noop_without_attention_and_preserves_single_tap(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = BoringShell::with_v16_demo_workspace();
        let ids: Vec<String> = shell
            .left_rail()
            .sessions()
            .iter()
            .map(|s| s.id.clone())
            .collect();
        assert!(ids.len() >= 3);
        for id in &ids {
            shell.left_rail_mut().set_session_live_status(
                id,
                SessionStatus::Running,
                crate::left_rail::SessionLinkState::Connected,
                false,
            );
        }
        assert!(shell.select_session(&ids[0]));
        assert_eq!(shell.left_rail_mut().jump_attention_session(true), None);
        assert_eq!(shell.left_rail_mut().jump_attention_session(false), None);

        let clock = owo_ctl::UptimeClock;
        let cmd_down = || InjectEvent::KeyTap {
            key: "ArrowDown".to_owned(),
            modifiers: vec!["cmd".to_owned()],
            count: 1,
        };

        // Double-tap with no attention sessions reverts tap-1 and stays on ids[0].
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![cmd_down(), InjectEvent::AdvanceMs { ms: 80 }, cmd_down()],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        assert_eq!(shell.left_rail().active_session_id(), ids[0]);

        // Single-tap Cmd+Down after the double-tap window still cycles normally to ids[1].
        shell.inject_batch(
            &InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::AdvanceMs { ms: 400 }, cmd_down()],
                extra: serde_json::Map::new(),
            },
            &clock,
        )?;
        assert_eq!(shell.left_rail().active_session_id(), ids[1]);
        Ok(())
    }

    #[test]
    fn ticket_455_hydrate_live_pty_sessions_preserves_print_tiles_focus_and_skips_reconnect(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = BoringShell::with_v16_live_workspace(None, Some("mbp".to_owned()));
        shell.live_pty_enabled = true;
        shell.left_rail_mut().upsert_surface_tile(
            crate::surface_registry::print_tile_from_rail_args(
                "print:x1c-lab",
                "X1C Lab",
                "printing",
            ),
        );
        shell.left_rail_mut().upsert_surface_tile(
            crate::surface_registry::print_tile_from_rail_args("print:a1-mini", "A1 Mini", "idle"),
        );
        assert!(shell.select_session("print:x1c-lab"));
        assert_eq!(shell.left_rail().active_session_id(), "print:x1c-lab");

        // Switching to a SessionKind::Print tile with live_pty_enabled=true must NOT queue ReconnectActive.
        let actions = shell.take_pty_actions();
        assert!(
            !actions.iter().any(|a| matches!(
                a,
                PtyShellAction::ReconnectActive { session_id } if session_id == "print:x1c-lab"
            )),
            "focusing a print tile must never queue ReconnectActive: {actions:?}"
        );

        let live_meta = |id: &str| crate::live_data::LivePtySessionMeta {
            session_id: id.to_owned(),
            title: id.to_owned(),
            folder_id: None,
            host: "mbp".to_owned(),
            workspace: "work".to_owned(),
            cwd: None,
            command: Some("/bin/zsh".to_owned()),
            agent_profile: None,
            child_pid: None,
            live: true,
            disconnected: false,
            link_state: crate::left_rail::SessionLinkState::Connected,
            title_pinned: false,
        };

        // 1. Non-empty ptyd.session_list hydration preserves all print tiles and retains print focus.
        shell.hydrate_live_pty_sessions(&[live_meta("local-1"), live_meta("local-2")]);
        let ids: Vec<&str> = shell
            .left_rail()
            .sessions()
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["local-1", "local-2", "print:x1c-lab", "print:a1-mini"]
        );
        assert_eq!(shell.left_rail().active_session_id(), "print:x1c-lab");
        assert!(shell.active_is_print_surface());
        let post_hydrate_actions = shell.take_pty_actions();
        assert!(
            !post_hydrate_actions
                .iter()
                .any(|a| matches!(a, PtyShellAction::ReconnectActive { .. })),
            "hydrating while print tile is focused must not queue ReconnectActive: {post_hydrate_actions:?}"
        );

        // 2. Empty ptyd.session_list hydration still preserves all print tiles and retains print focus.
        shell.hydrate_live_pty_sessions(&[]);
        let ids_after_empty: Vec<&str> = shell
            .left_rail()
            .sessions()
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(ids_after_empty, vec!["print:x1c-lab", "print:a1-mini"]);
        assert_eq!(shell.left_rail().active_session_id(), "print:x1c-lab");

        // 3. Cmd+R while a print tile is focused must NOT queue ReconnectActive.
        let _ = shell.apply_key_tap("r", &["cmd".to_owned()], false, 100);
        let cmd_r_actions = shell.take_pty_actions();
        assert!(
            !cmd_r_actions
                .iter()
                .any(|a| matches!(a, PtyShellAction::ReconnectActive { .. })),
            "Cmd+R on an active print tile must not queue ReconnectActive: {cmd_r_actions:?}"
        );

        // 4. Clicking session_reconnect_ on an offline print tile must leave it Disconnected and queue zero ReconnectActive.
        shell.left_rail_mut().upsert_surface_tile(
            crate::surface_registry::print_tile_from_rail_args(
                "print:offline-lab",
                "Offline Lab",
                "offline",
            ),
        );
        let _ = shell.apply_prefixed_click("session_reconnect_print:offline-lab", 1, 120);
        let offline_tile = shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == "print:offline-lab")
            .ok_or("offline print tile present")?;
        assert!(offline_tile.is_disconnected());
        assert_eq!(
            offline_tile.link_state,
            crate::left_rail::SessionLinkState::Disconnected
        );
        assert!(
            !shell
                .take_pty_actions()
                .iter()
                .any(|a| matches!(a, PtyShellAction::ReconnectActive { .. })),
            "session_reconnect_ on offline print tile must not queue ReconnectActive"
        );

        // 5. Persisted workspace restore: if the user already focused a print tile (initialized),
        //    a stale workspace snapshot pointing to local-1 must NOT steal print focus; on a fresh
        //    uninitialized boot with passive print presence, persisted local-1 restores while keeping print tiles.
        let mut ws = shell.persisted_workspace_state();
        ws.active_session_id = Some("local-1".to_owned());
        shell.apply_persisted_workspace(ws.clone());
        shell.hydrate_live_pty_sessions(&[live_meta("local-1")]);
        assert_eq!(shell.left_rail().active_session_id(), "print:x1c-lab");

        let mut fresh_shell = BoringShell::with_v16_live_workspace(None, Some("mbp".to_owned()));
        fresh_shell.left_rail_mut().upsert_surface_tile(
            crate::surface_registry::print_tile_from_rail_args(
                "print:x1c-lab",
                "X1C Lab",
                "printing",
            ),
        );
        fresh_shell.hydrate_live_pty_sessions(&[]);
        assert!(
            !fresh_shell.session_selection_initialized,
            "empty ptyd list with only print tiles must not prematurely initialize selection"
        );
        fresh_shell.apply_persisted_workspace(ws);
        fresh_shell.hydrate_live_pty_sessions(&[live_meta("local-1")]);
        assert_eq!(fresh_shell.left_rail().active_session_id(), "local-1");
        assert!(fresh_shell
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == "print:x1c-lab" && s.kind == crate::left_rail::SessionKind::Print));

        // 6. When a PTY session is focused, print tiles remain preserved while PTY stays focused.
        assert!(shell.select_session("print:a1-mini"));
        shell.hydrate_live_pty_sessions(&[live_meta("local-1")]);
        assert_eq!(shell.left_rail().active_session_id(), "print:a1-mini");
        assert!(shell.select_session("local-1"));
        shell.hydrate_live_pty_sessions(&[live_meta("local-1")]);
        assert_eq!(shell.left_rail().active_session_id(), "local-1");
        assert!(shell
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == "print:x1c-lab" && s.kind == crate::left_rail::SessionKind::Print));
        Ok(())
    }

    #[test]
    fn ticket_457_multi_printer_views_helper_context_and_cmd_p_picker() -> Result<(), &'static str>
    {
        let mut shell = BoringShell::with_v16_live_workspace(None, Some("mbp".to_owned()));
        let clock = crate::clock::ManualClock::new(5_000);

        // Seed two independent printers with distinct telemetry and camera frames.
        let x1c = crate::print_view::PrintViewState {
            device_id: "x1c-lab".to_owned(),
            device_name: "Bambu X1C".to_owned(),
            state: "printing".to_owned(),
            stage: Some("Printing".to_owned()),
            progress_pct: Some(67),
            nozzle_c: Some(220.0),
            bed_c: Some(60.0),
            active_job: Some("benchy.3mf".to_owned()),
            camera_frame: Some(crate::print_view::PrintCameraFrame {
                width: 8,
                height: 4,
                timestamp_ms: 10,
                rgba: std::sync::Arc::new(vec![0xAA; 8 * 4 * 4]),
            }),
            ..crate::print_view::PrintViewState::default()
        };
        let a1 = crate::print_view::PrintViewState {
            device_id: "a1-mini".to_owned(),
            device_name: "A1 Mini".to_owned(),
            state: "idle".to_owned(),
            stage: Some("Ready".to_owned()),
            progress_pct: Some(0),
            nozzle_c: Some(26.0),
            bed_c: Some(24.0),
            camera_frame: None,
            ..crate::print_view::PrintViewState::default()
        };
        shell
            .surfaces_mut()
            .print_views_mut()
            .insert("x1c-lab".to_owned(), x1c);
        shell
            .surfaces_mut()
            .print_views_mut()
            .insert("a1-mini".to_owned(), a1);
        shell.left_rail_mut().upsert_surface_tile(
            crate::surface_registry::print_tile_from_rail_args(
                "print:x1c-lab",
                "Bambu X1C",
                "printing",
            ),
        );
        shell.left_rail_mut().upsert_surface_tile(
            crate::surface_registry::print_tile_from_rail_args("print:a1-mini", "A1 Mini", "idle"),
        );

        // 1. Center-pane renders active printer independently and remains strictly read-only.
        assert!(shell.select_session("print:x1c-lab"));
        assert_eq!(
            shell.active_print_view().map(|v| v.device_id.as_str()),
            Some("x1c-lab")
        );
        let (x1c_scene, x1c_hits) = shell
            .build_scene(1200, 800, 1.0, 5_100)
            .map_err(|_| "build_scene x1c")?;
        assert!(x1c_scene
            .sprites
            .iter()
            .any(|s| s.id == "print_camera_frame"));
        assert!(x1c_scene
            .texts
            .iter()
            .any(|t| t.id == "print_telemetry_stage" && t.text == "PRINTING 67%"));
        assert!(x1c_hits
            .iter()
            .filter(|h| h.id.starts_with("print_"))
            .all(|h| h.kind.as_deref() != Some("button")));

        assert!(shell.select_session("print:a1-mini"));
        let (a1_scene, _) = shell
            .build_scene(1200, 800, 1.0, 5_200)
            .map_err(|_| "build_scene a1")?;
        assert!(!a1_scene
            .sprites
            .iter()
            .any(|s| s.id == "print_camera_frame"));
        assert!(a1_scene
            .texts
            .iter()
            .any(|t| t.id == "print_camera_offline"));
        assert!(a1_scene
            .texts
            .iter()
            .any(|t| t.id == "print_telemetry_stage" && t.text == "READY 0%"));

        // 2. Helper summary + Buddy workspace_context put the active printer first even when it sorts later.
        assert!(shell.select_session("print:x1c-lab"));
        let summary = shell.build_helper_workspace_summary();
        let x1c_pos = summary
            .find("print_device=Bambu X1C (printing)")
            .ok_or("active X1C missing from helper summary")?;
        let a1_pos = summary
            .find("print_device=A1 Mini (idle)")
            .ok_or("sibling A1 Mini missing from helper summary")?;
        assert!(
            x1c_pos < a1_pos,
            "active printer should appear before siblings in summary: {summary}"
        );

        shell.select_helper_brain_from_ui(HelperBrainSelection::Buddy);
        shell.queue_helper_agent_request("printer status");
        let ask = shell
            .take_buddy_actions()
            .into_iter()
            .find_map(|a| match a {
                BuddyShellAction::Ask {
                    workspace_context, ..
                } => Some(workspace_context),
                _ => None,
            })
            .ok_or("expected BuddyShellAction::Ask")?;
        assert_eq!(ask["print"]["device_id"], json!("x1c-lab"));
        let prints_arr = ask["prints"]
            .as_array()
            .ok_or("workspace_context.prints array")?;
        assert_eq!(prints_arr.len(), 2);
        assert_eq!(prints_arr[0]["device_id"], json!("x1c-lab"));
        assert_eq!(prints_arr[1]["device_id"], json!("a1-mini"));

        // Switch back to a1-mini so Cmd+P Tab+Tab+Enter visibly moves focus to print:x1c-lab.
        assert!(shell.select_session("print:a1-mini"));

        // 3. Cmd+P Session Picker keyboard navigation + Enter focuses print:x1c-lab without PTY actions.
        let _ = shell.take_pty_actions();
        let open = shell
            .inject_batch(
                &InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![InjectEvent::KeyTap {
                        key: "p".into(),
                        modifiers: vec!["cmd".into()],
                        count: 1,
                    }],
                    extra: serde_json::Map::new(),
                },
                &clock,
            )
            .map_err(|_| "open picker")?;
        assert!(open.session_picker_open);
        // Slots in order: [0] live-local-cwd, [1] live-print-a1-mini, [2] live-print-x1c-lab.
        let nav_and_enter = shell
            .inject_batch(
                &InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![
                        InjectEvent::KeyTap {
                            key: "Tab".into(),
                            modifiers: Vec::new(),
                            count: 1,
                        },
                        InjectEvent::KeyTap {
                            key: "Tab".into(),
                            modifiers: Vec::new(),
                            count: 1,
                        },
                        InjectEvent::KeyTap {
                            key: "Enter".into(),
                            modifiers: Vec::new(),
                            count: 1,
                        },
                    ],
                    extra: serde_json::Map::new(),
                },
                &clock,
            )
            .map_err(|_| "picker nav enter")?;
        assert!(!nav_and_enter.session_picker_open);
        assert_eq!(shell.left_rail().active_session_id(), "print:x1c-lab");
        assert!(
            shell.take_pty_actions().is_empty(),
            "focusing a print tile from Cmd+P must queue zero PTY actions"
        );

        // 4. Registered running `print` plugin keeps focus on already-focused printer instead of switching away;
        //    dismissed print tile recovers from `SurfaceRegistry` print views; offline `print` triggers `service.start`
        //    while stopped non-print plugins preserve `launch_action` for owod cold-start.
        shell.set_live_plugin_slots(vec![
            LivePluginSlot {
                service_id: "print".into(),
                display_name: "OwO Print".into(),
                description: "3D printer monitor".into(),
                launch_action: None,
                running: true,
                icon_key: Some("print".into()),
                surface_kind: Some("print".into()),
                start_without_launch_action: true,
            },
            LivePluginSlot {
                service_id: "synth".into(),
                display_name: "OwO Synth".into(),
                description: "Audio studio".into(),
                launch_action: Some("open".into()),
                running: false,
                icon_key: None,
                surface_kind: None,
                start_without_launch_action: false,
            },
        ]);
        let res = shell.open_core_v2_session("live-plugin-print", 5_300);
        assert_eq!(res, "session_picker:focus:print:x1c-lab");
        assert_eq!(shell.left_rail().active_session_id(), "print:x1c-lab");
        assert!(shell.take_pty_actions().is_empty());

        // Dismiss left-rail tile for a1-mini while SurfaceRegistry still holds the print view -> Cmd+P recovers & focuses it.
        assert!(shell.left_rail_mut().delete_session("print:a1-mini"));
        let recover_res = shell.open_core_v2_session("live-print-a1-mini", 5_320);
        assert_eq!(recover_res, "session_picker:focus:print:a1-mini");
        assert_eq!(shell.left_rail().active_session_id(), "print:a1-mini");

        // Stopped non-print plugin preserves `launch_action` so owod cold-start starts + opens it.
        let synth_res = shell.open_core_v2_session("live-plugin-synth", 5_350);
        assert_eq!(synth_res, "session_picker:plugin:synth");
        let synth_actions = shell.take_pty_actions();
        assert_eq!(synth_actions.len(), 1);
        assert!(matches!(
            &synth_actions[0],
            PtyShellAction::LaunchPlugin {
                service_id,
                action: Some(act),
            } if service_id == "synth" && act == "open"
        ));

        shell.clear_print_devices();
        assert!(!shell.active_is_print_surface());
        let _ = shell.take_pty_actions();
        shell.set_live_plugin_slots(vec![LivePluginSlot {
            service_id: "print".into(),
            display_name: "OwO Print".into(),
            description: "3D printer monitor".into(),
            launch_action: Some("ignored-while-stopped".into()),
            running: false,
            icon_key: Some("print".into()),
            surface_kind: Some("print".into()),
            start_without_launch_action: true,
        }]);
        let start_res = shell.open_core_v2_session("live-plugin-print", 5_400);
        assert_eq!(start_res, "session_picker:plugin:print");
        let launch_actions = shell.take_pty_actions();
        assert_eq!(launch_actions.len(), 1);
        assert!(matches!(
            &launch_actions[0],
            PtyShellAction::LaunchPlugin {
                service_id,
                action: None,
            } if service_id == "print"
        ));
        Ok(())
    }

    #[test]
    fn ticket_458_active_print_device_id_tracks_print_tile_focus() {
        let mut shell = BoringShell::new();
        let initial_sid = shell.left_rail().active_session_id().to_owned();
        assert_eq!(shell.active_print_device_id(), None);
        let x1c = crate::print_view::PrintViewState {
            device_id: "x1c-lab".into(),
            device_name: "Bambu X1C".into(),
            state: "printing".into(),
            ..crate::print_view::PrintViewState::default()
        };
        shell
            .surfaces_mut()
            .print_views_mut()
            .insert("x1c-lab".into(), x1c);
        shell.left_rail_mut().upsert_surface_tile(
            crate::surface_registry::print_tile_from_rail_args(
                "print:x1c-lab",
                "Bambu X1C",
                "printing",
            ),
        );
        assert!(shell.select_session("print:x1c-lab"));
        assert_eq!(shell.active_print_device_id(), Some("x1c-lab"));
        assert!(shell.select_session(&initial_sid));
        assert_eq!(shell.active_print_device_id(), None);
    }

    #[test]
    fn ticket_450_home_username_filtering_and_dynamic_title_noise_rejection() {
        // Construct POSIX/Darwin home paths dynamically to stay strictly ADR-0002 compliant.
        let fake_home = PathBuf::from("/").join("Users").join("testalice");
        let fake_home_str = fake_home.display().to_string();
        let fake_repo = fake_home.join("workspace").join("owo-core");
        let fake_repo_str = fake_repo.display().to_string();
        let user = Some("testalice");

        // Relative paths, traversal, and bare root "/" must not match as home dirs.
        assert!(!is_home_dir_path(
            Path::new("users/testalice"),
            Some(&fake_home)
        ));
        assert!(!is_home_dir_path(&fake_home.join(".."), Some(&fake_home)));
        assert!(!is_home_dir_str("/", Some(&fake_home)));

        // $HOME and 2-component home roots never leak into group labels or fallback session names.
        assert_eq!(
            derive_session_group_label_with_env(
                Some(&fake_home_str),
                "testalice",
                "agy",
                "testalice (agy) #2",
                Some(&fake_home),
                user,
            ),
            "agy"
        );
        assert_eq!(
            derive_session_group_label_with_env(
                Some(&fake_home_str),
                "testalice",
                "shell",
                "testalice",
                Some(&fake_home),
                user,
            ),
            "General"
        );
        assert_eq!(
            derive_session_group_label_with_env(
                Some(&fake_repo_str),
                "owo-core",
                "agy",
                "shell",
                Some(&fake_home),
                user,
            ),
            "owo-core"
        );

        assert_eq!(
            fallback_session_label_for_cwd(Some(&fake_home), "shell", Some(&fake_home), user),
            "shell"
        );
        assert_eq!(
            fallback_session_label_for_cwd(Some(&fake_home), "agy", Some(&fake_home), user),
            "agy"
        );
        assert_eq!(
            fallback_session_label_for_cwd(Some(&fake_repo), "agy", Some(&fake_home), user),
            "agy · owo-core"
        );

        // Generic title detector recognizes home-username patterns.
        for noise in [
            "testalice",
            "testalice #2",
            "testalice (agy)",
            "testalice (agy) #3",
            "agy · testalice",
            "~",
        ] {
            assert!(
                is_generic_session_title_with_env(noise, Some(&fake_home), user),
                "expected '{noise}' to be treated as generic home-username noise"
            );
        }
        assert!(!is_generic_session_title_with_env(
            "Fix OSC titles",
            Some(&fake_home),
            user,
        ));

        // Dynamic OSC title filter drops bare $HOME / $USER / user@host:~ noise, extracts repo
        // from long (>64-char) user@host:<path> prefixes, and preserves real task titles.
        let host_home_prompt = format!("testalice@macbook: {fake_home_str}");
        for noisy_osc in [
            "testalice",
            fake_home_str.as_str(),
            "~",
            "testalice@macbook: ~",
            "testalice@macbook:~",
            host_home_prompt.as_str(),
        ] {
            assert_eq!(
                filter_dynamic_activity_title(noisy_osc, Some(&fake_home), user),
                None,
                "noisy OSC title '{noisy_osc}' must be filtered"
            );
        }
        let long_prompt = format!(
            "testalice@very-long-workstation-hostname: {fake_home_str}/Documents/workspace/owo-v2"
        );
        assert!(long_prompt.len() > 64);
        assert_eq!(
            filter_dynamic_activity_title(&long_prompt, Some(&fake_home), user),
            Some("owo-v2".to_owned())
        );
        assert_eq!(
            filter_dynamic_activity_title(
                "testalice@macbook: ~/workspace/owo-core",
                Some(&fake_home),
                user
            ),
            Some("owo-core".to_owned())
        );
        assert_eq!(
            filter_dynamic_activity_title("✳ Fix auth middleware", Some(&fake_home), user),
            Some("✳ Fix auth middleware".to_owned())
        );
    }

    #[test]
    fn ticket_450_osc_title_sync_manual_rename_pinning_and_helper_scrollback_routing(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("owo-mux-450-shell-{}", std::process::id()));
        let repo_a = root.join("alpha-service");
        let repo_b = root.join("beta-cli");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&repo_a)?;
        std::fs::create_dir_all(&repo_b)?;

        let mut shell =
            BoringShell::with_v16_live_workspace(Some(repo_a.clone()), Some("dev-mac".into()));
        let s1 = shell.left_rail().active_session_id().to_owned();
        let s2 = shell.spawn_live_local_session(repo_b.clone(), "claude", None);
        assert!(shell.select_session(&s1));
        let _ = shell.take_pty_actions();

        // 1. Live OSC 2 title & OSC 7501 status update active session display title via poll.
        let (mut pty_tx, mux_rx) = std::os::unix::net::UnixStream::pair()?;
        shell.attach_active_pty_stream(mux_rx)?;
        std::io::Write::write_all(&mut pty_tx, b"\x1b]2;Debug payment webhook\x07")?;
        let _ = shell.poll_active_terminal()?;
        assert_eq!(
            shell.left_rail().effective_title_for_id(&s1),
            Some("Debug payment webhook")
        );
        assert_eq!(shell.terminal().session_name(), "Debug payment webhook");

        // 2. Manual inline rename pins the session; subsequent passive OSC 2 cannot clobber it.
        assert!(shell.left_rail_mut().start_rename_session(&s1));
        shell.left_rail_mut().set_edit_draft("Payments On-Call");
        let _ = shell.handle_menu_enter(false, false, 1_000);
        assert!(shell.left_rail().is_session_title_pinned(&s1));
        assert_eq!(
            shell.left_rail().effective_title_for_id(&s1),
            Some("Payments On-Call")
        );
        let rename_actions = shell.take_pty_actions();
        assert!(rename_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::RenameSession { session_id, title }
                if session_id == &s1 && title == "Payments On-Call"
        )));

        std::io::Write::write_all(&mut pty_tx, b"\x1b]2;Should Not Clobber\x07")?;
        let _ = shell.poll_active_terminal()?;
        assert_eq!(
            shell.left_rail().effective_title_for_id(&s1),
            Some("Payments On-Call"),
            "passive OSC 2 must never clobber a manually pinned session name"
        );

        // Persisted workspace state preserves `title_pinned: true`.
        let persisted = shell.persisted_workspace_state();
        let p_s1 = persisted
            .sessions
            .iter()
            .find(|s| s.session_id == s1)
            .ok_or("missing persisted s1")?;
        assert!(p_s1.title_pinned);

        // 3. Natural-language "figure out what each session is doing and name it" &
        //    "rename and organize all of my sessions by what they're working on" route to the
        //    scrollback-capable helper agent with session IDs and CWDs in workspace_summary.
        for prompt in [
            "figure out what each session is doing and name it",
            "rename and organize all of my sessions by what they're working on",
            "inspect my sessions and rename them",
            "rename all sessions",
            "organize my sessions and give them better names",
            "organize my sessions with descriptive titles",
            "group my sessions and add labels",
            "organize my sessions by what's running",
            "group my sessions by project/topic",
        ] {
            let _ = shell.take_pty_actions();
            let _ = shell.take_helper_agent_requests();
            shell.run_helper_command(prompt, 2_000);
            assert!(
                shell.take_pty_actions().is_empty(),
                "prompt '{prompt}' must NOT trigger CWD-only local organize heuristic"
            );
            let reqs = shell.take_helper_agent_requests();
            assert_eq!(
                reqs.len(),
                1,
                "prompt '{prompt}' must route to scrollback-capable helper agent"
            );
            let summary = &reqs[0].workspace_summary;
            assert!(
                summary.contains(&format!("{s1}*=Payments On-Call"))
                    && summary.contains(&repo_a.display().to_string())
                    && summary.contains("[pinned]"),
                "workspace_summary missing s1 id/title/cwd/pinned: {summary}"
            );
            assert!(
                summary.contains(&format!("{s2}="))
                    && summary.contains(&repo_b.display().to_string()),
                "workspace_summary missing s2 id/cwd: {summary}"
            );
        }

        // Buddy brain context also carries structured `session_details` with IDs and CWDs.
        shell.select_helper_brain_from_ui(HelperBrainSelection::Buddy);
        let _ = shell.take_buddy_actions();
        shell.run_helper_command("figure out what each session is doing and name it", 3_000);
        let buddy_ask = shell
            .take_buddy_actions()
            .into_iter()
            .find_map(|a| match a {
                BuddyShellAction::Ask {
                    workspace_context, ..
                } => Some(workspace_context),
                _ => None,
            })
            .ok_or("expected BuddyShellAction::Ask")?;
        let details = buddy_ask["session_details"]
            .as_array()
            .ok_or("missing session_details array")?;
        assert!(details.iter().any(|d| {
            d["session_id"] == json!(s1)
                && d["title"] == json!("Payments On-Call")
                && d["title_pinned"] == json!(true)
                && d["cwd"] == json!(repo_a.display().to_string())
        }));

        // 4. PersistedMuxWorkspace restore preserves `title_pinned: true` on a fresh shell so
        //    subsequent passive OSC 2 cannot clobber the restored pinned name.
        let mut restored_shell =
            BoringShell::with_v16_live_workspace(Some(repo_a.clone()), Some("dev-mac".into()));
        restored_shell.apply_persisted_workspace(persisted);
        restored_shell.hydrate_live_pty_sessions(&[crate::live_data::LivePtySessionMeta {
            session_id: s1.clone(),
            title: "Payments On-Call".into(),
            folder_id: None,
            host: "dev-mac".into(),
            workspace: "alpha-service".into(),
            cwd: Some(repo_a.clone()),
            live: true,
            disconnected: false,
            link_state: SessionLinkState::Connected,
            child_pid: None,
            command: None,
            agent_profile: Some("shell".into()),
            title_pinned: false,
        }]);
        assert!(restored_shell.left_rail().is_session_title_pinned(&s1));
        assert!(!restored_shell
            .left_rail_mut()
            .set_session_dynamic_title(&s1, Some("Clobber Attempt")));
        assert_eq!(
            restored_shell.left_rail().effective_title_for_id(&s1),
            Some("Payments On-Call")
        );

        // 5. Noisy OSC 2 ("<user>@host: ~") falls through per layer to OSC 133 active_command.
        let (mut pty_tx2, mux_rx2) = std::os::unix::net::UnixStream::pair()?;
        shell.attach_pty_stream_for_session_with_decoder(&s2, mux_rx2, ReplayFrameDecoder::Live)?;
        let noisy_osc2 = format!(
            "\x1b]2;{}@dev-mac: ~\x07\x1b]133;C;cmdline_url=cargo%20build\x07",
            shell.env_username.as_deref().unwrap_or("testuser")
        );
        std::io::Write::write_all(&mut pty_tx2, noisy_osc2.as_bytes())?;
        let _ = shell.poll_active_terminal()?;
        assert_eq!(
            shell.left_rail().effective_title_for_id(&s2),
            Some("cargo build"),
            "noisy OSC 2 must fall back to OSC 133 active_command on background session"
        );

        // 6. `/organize` preserves pinned sessions, never freezes transient dynamic_title, and
        //    never emits no-op RenameSession for unchanged sessions.
        let _ = shell.take_pty_actions();
        shell.run_helper_command("/organize", 4_000);
        let org_actions = shell.take_pty_actions();
        assert!(
            !org_actions.iter().any(|a| matches!(
                a,
                PtyShellAction::RenameSession { session_id, .. }
                    if session_id == &s1 || session_id == &s2
            )),
            "/organize must not rename pinned s1 or freeze transient OSC s2: {org_actions:?}"
        );
        assert!(
            !shell.left_rail().is_session_title_pinned(&s2),
            "/organize must not pin unpinned session s2"
        );

        // 7. OSC 7 CWD transition refreshes unpinned agent fallback (even with `#N` disambiguator:
        //    "claude · beta-cli #3" -> "claude · alpha-service") while leaving pinned s1 untouched.
        let s3 = shell.spawn_live_local_session(repo_b.clone(), "claude", None);
        assert!(
            shell
                .left_rail()
                .effective_title_for_id(&s3)
                .is_some_and(|t| t.starts_with("claude · beta-cli")),
            "expected claude · beta-cli fallback"
        );
        assert!(shell.apply_osc7_cwd_change(&s3, &repo_a.to_string_lossy(), "localhost"));
        assert_eq!(
            shell.left_rail().effective_title_for_id(&s3),
            Some("claude · alpha-service")
        );
        assert!(shell.apply_osc7_cwd_change(&s1, &repo_b.to_string_lossy(), "localhost"));
        assert_eq!(
            shell.left_rail().effective_title_for_id(&s1),
            Some("Payments On-Call")
        );

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn ticket_531_delete_session_cleans_synced_pty_dims_and_session_ledger(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = BoringShell::with_v16_live_workspace(
            Some(std::path::PathBuf::from("/tmp/owo-531-delete-root")),
            Some("dev-mac".into()),
        );
        let s1 = shell.left_rail().active_session_id().to_owned();
        let s2 = shell.spawn_live_local_session(
            std::path::PathBuf::from("/tmp/owo-531-delete-s2"),
            "claude",
            Some("To Close"),
        );

        shell.synced_pty_dims.insert(s1.clone(), (120, 40));
        shell.synced_pty_dims.insert(s2.clone(), (100, 32));
        let _ = shell
            .session_ledger_mut()
            .record_osc7_cwd(&s2, "/tmp/owo-531-delete-s2");
        assert!(shell.set_session_explicit_telemetry(
            &s2,
            SessionTelemetry {
                source: owo_ctl::agent_profile::TelemetrySource::Explicit,
                agent: Some("claude".into()),
                ctx_pct: Some(55),
                ..SessionTelemetry::default()
            },
        ));
        assert!(shell.set_session_vt_telemetry(
            &s2,
            SessionVtTelemetry {
                progress: Some(42),
                ..SessionVtTelemetry::default()
            },
        ));

        assert!(shell.delete_session_and_sync(&s2));
        assert!(
            !shell.synced_pty_dims.contains_key(&s2),
            "delete_session_and_sync must clean up synced_pty_dims for closed session"
        );
        assert!(shell.synced_pty_dims.contains_key(&s1));
        assert!(shell.session_ledger().cwd_slot(&s2).is_none());
        assert!(shell.session_ledger().telemetry_slot(&s2).is_none());
        assert!(shell.session_telemetry(&s2).is_none());
        assert!(shell.session_vt_telemetry(&s2).is_none());
        assert!(shell.session_cwd(&s2).is_none());
        assert!(shell.session_ledger().is_tracked(&s1));
        Ok(())
    }

    #[test]
    fn ticket_531_hydrate_live_pty_sessions_prunes_dead_telemetry_and_preserves_print_and_pinned(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = BoringShell::with_v16_live_workspace(
            Some(std::path::PathBuf::from("/tmp/owo-531-hydrate-root")),
            Some("dev-mac".into()),
        );
        let live_id = "s-live";
        let dead_id = "s-dead";
        let print_id = "print:x1c-531";

        shell.left_rail_mut().upsert_surface_tile(
            crate::surface_registry::print_tile_from_rail_args(print_id, "X1C 531", "printing"),
        );
        let _ = shell.session_ledger_mut().mark_tracked(print_id);
        assert!(shell.set_session_vt_telemetry(
            print_id,
            SessionVtTelemetry {
                progress: Some(66),
                ..SessionVtTelemetry::default()
            },
        ));

        for sid in [live_id, dead_id] {
            let _ = shell.session_ledger_mut().mark_tracked(sid);
            assert!(shell.set_session_explicit_telemetry(
                sid,
                SessionTelemetry {
                    source: owo_ctl::agent_profile::TelemetrySource::Explicit,
                    agent: Some("pi".into()),
                    ctx_pct: Some(71),
                    ..SessionTelemetry::default()
                },
            ));
            assert!(shell.set_session_vt_telemetry(
                sid,
                SessionVtTelemetry {
                    progress: Some(80),
                    ..SessionVtTelemetry::default()
                },
            ));
            shell.synced_pty_dims.insert(sid.to_owned(), (90, 30));
        }

        shell.hydrate_live_pty_sessions(&[crate::live_data::LivePtySessionMeta {
            session_id: live_id.to_owned(),
            title: "Pinned Live".to_owned(),
            folder_id: None,
            host: "dev-mac".to_owned(),
            workspace: "owo-core".to_owned(),
            cwd: Some(std::path::PathBuf::from("/tmp/owo-531-live")),
            live: true,
            disconnected: false,
            link_state: SessionLinkState::Connected,
            child_pid: None,
            command: None,
            agent_profile: Some("pi".to_owned()),
            title_pinned: true,
        }]);

        // Dead session telemetry, VT metadata, CWD, and synced_pty_dims are pruned.
        assert!(!shell.has_explicit_session_telemetry(dead_id));
        assert!(shell.session_vt_telemetry(dead_id).is_none());
        assert!(shell.session_cwd(dead_id).is_none());
        assert!(!shell.synced_pty_dims.contains_key(dead_id));

        // Live session explicit telemetry, title_pinned (folded onto SessionItem), and dims survive.
        assert!(shell.has_explicit_session_telemetry(live_id));
        assert_eq!(shell.session_ledger().effective_ctx_pct(live_id), Some(71));
        assert_eq!(shell.synced_pty_dims.get(live_id), Some(&(90, 30)));
        let live_item = shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == live_id)
            .ok_or("missing live session")?;
        assert!(live_item.title_pinned);
        assert!(shell.left_rail().is_session_title_pinned(live_id));

        // Print session survives both LeftRailState and SessionLedger retention.
        assert!(shell
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == print_id));
        assert!(shell.session_ledger().is_tracked(print_id));
        assert_eq!(
            shell
                .session_vt_telemetry(print_id)
                .and_then(|v| v.progress),
            Some(66)
        );

        // PersistedMuxWorkspace serde schema stays backward-compatible.
        let persisted = shell.persisted_workspace_state();
        let encoded = serde_json::to_string(&persisted)?;
        let decoded: PersistedMuxWorkspace = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, persisted);
        assert!(decoded
            .sessions
            .iter()
            .any(|s| s.session_id == live_id && s.title_pinned));
        Ok(())
    }

    #[test]
    fn ticket_531_fallback_ctx_setters_cannot_desync_left_rail_while_explicit_owns_session(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = BoringShell::with_v16_live_workspace(
            Some(std::path::PathBuf::from("/tmp/owo-531-explicit-guard")),
            Some("dev-mac".into()),
        );
        let sid = shell.left_rail().active_session_id().to_owned();

        // Explicit Some(61): set_session_ctx_pct, clear_session_ctx_pct, and set_session_agent_profile
        // must never desync left_rail.ctx_pct or terminal telemetry from SessionLedger.
        assert!(shell.set_session_explicit_telemetry(
            &sid,
            SessionTelemetry {
                source: owo_ctl::agent_profile::TelemetrySource::Explicit,
                agent: Some("claude".into()),
                ctx_pct: Some(61),
                ..SessionTelemetry::default()
            },
        ));
        assert!(!shell.set_session_ctx_pct(&sid, 12));
        assert!(!shell.clear_session_ctx_pct(&sid));
        let _ = shell.set_session_agent_profile(&sid, "codex");
        assert_eq!(shell.session_ledger().effective_ctx_pct(&sid), Some(61));
        assert_eq!(
            shell.left_rail().active_session().and_then(|s| s.ctx_pct),
            Some(61)
        );
        assert_eq!(shell.telemetry().ctx_pct, Some(61));

        // Explicit ctx_pct: null: fallback set_session_ctx_pct must never resurrect ctx_pct.
        assert!(shell
            .set_session_explicit_telemetry_with_null(
                &sid,
                SessionTelemetry {
                    source: owo_ctl::agent_profile::TelemetrySource::Explicit,
                    agent: Some("claude".into()),
                    ctx_pct: None,
                    ..SessionTelemetry::default()
                },
                true,
            )
            .is_ok());
        assert!(!shell.set_session_ctx_pct(&sid, 88));
        assert_eq!(shell.session_ledger().effective_ctx_pct(&sid), None);
        assert_eq!(
            shell.left_rail().active_session().and_then(|s| s.ctx_pct),
            None
        );
        assert_eq!(shell.telemetry().ctx_pct, None);
        Ok(())
    }

    #[test]
    fn print_context_status_surfaces_print_error_and_hms_alerts() -> Result<(), &'static str> {
        let payload = serde_json::json!({
            "device_id": "h2c-lab",
            "device_name": "Bambu H2C",
            "state": "paused",
            "print_error": "05008051",
            "hms_alerts": [{
                "code": "0300-0100-0001-0007",
                "severity": "serious",
                "message": "HMS"
            }]
        });
        let obj = payload.as_object().ok_or("payload must be a JSON object")?;
        let view = crate::print_view::PrintViewState::from_state_payload(obj)
            .ok_or("valid print state")?;
        let status = format_print_context_status(&view);
        assert!(status.contains("err 05008051"), "{status}");
        assert!(status.contains("HMS 0300-0100-0001-0007"), "{status}");
        let mut agent = ContextualAgentState::for_print("h2c-lab", "Bambu H2C");
        agent.context_status_line = status;
        assert!(agent.context_status_line.contains("err 05008051"));
        assert!(agent.context_status_line.contains("HMS 0300-0100-0001-0007"));
        Ok(())
    }
}
