//! Live and headless runtime wiring connecting [`SlotCanvas`], [`MuxSkin`], [`MuxAudioEngine`],
//! [`FramePacer`], [`BoringShell`], [`HeadlessMuxHost`], live `owo-ptyd` PTYs, and `owod`
//! `log.subscribe` over `owod.sock` (`OwO-Workshop/owo-core-v2#12`, `#65`, `CHARTER.md` §§5, 9, 10).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::agent_profile::{
    canonical_profile_id, normalize_agent_slug, parse_screen_quota_for_profile, profile_by_id,
    OscProgramStatusKind, OscProgramStatusState, ProviderQuotaReading, SessionTelemetry,
    TelemetrySource, TokenUsage, MAX_TELEMETRY_MESSAGE_BYTES, MAX_TELEMETRY_SHORT_FIELD_BYTES,
};
use owo_ctl::agent_registry::{AgentManifest, AgentRegistry};
pub use owo_ctl::agent_profile::{
    detect_busy_state_for_profile, parse_ctx_pct_for_profile, strip_ansi_text,
    AgentActivitySignal,
};
use owo_ctl::{
    is_security_error, parse_hub_draining_reconnect_ms, recv_stream_fd, wait_ready, write_frame,
    AbilityManifest, ArtifactRef, AudioCmd, BackoffConfig, CaptureRequest, CaptureResult,
    ClientIdentity, Clock, CommandSpec, ConfigSetEntry, ConfigSetParams, CtlClient, CtlError,
    DaemonSession, Envelope, ErrorCode, EventEmitParams, EventSubscribeParams, HelloParams,
    InjectBatchParams, LayoutRect, PeerAuthPolicy, PeerRole, PollInterest, ProductDaemonRunner,
    ReconnectMachine, RegisterParams, RiskTier, RunnerExit, SessionExit, ShmRegion,
    StateWatchParams, StreamCloseParams, StreamFdKind, StreamOpenParams, StreamTransport,
    SurfaceSpec, SyncCursor, SyncStep, TccGateBlockReason, TccGateDecision, TccProtectedFolder,
    TccScopeGate, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, METHOD_STREAM_CLOSE,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owo_ctl::is_permission_denied_io_error;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::atlas_cache::AtlasSpriteSheet;
use crate::audio_queue::{AudioOutputBackend, MuxAudioEngine};
use crate::caffeine::{Caffeine, Mode, Power, KEY as CAFFEINE};
use crate::screensaver::{ScreensaverState, ScreensaverStopReason, ScreensaverTrigger};
use crate::frame_pacing::FramePacer;
use crate::headless::{
    HeadlessMuxHost, LEFT_RAIL_WIDTH, SHELL_GAP_Y, SHELL_PAD_X, SHELL_PAD_Y, STATUS_STRIP_HEIGHT,
    TOP_BAR_HEIGHT,
};
use crate::left_rail::{SessionLinkState, SessionStatus};
use crate::live_data::{
    artifact_entry_from_ref, build_dr_blocked_unlock_guide, build_fallback_folder_unlock_guide,
    build_perm_guide_error_state, current_unix_ms, extract_artifact_refs,
    extract_installed_commits, format_tcc_paused_status, is_placeholder_cwd,
    map_auth_list_to_providers, map_ptyd_folders, map_ptyd_sessions,
    map_service_health_to_daemons_with_sampler, map_speak_dictations, merge_artifacts,
    merge_auth_providers, merge_permission_health_rows, parse_auth_permissions_local,
    parse_perm_guide_response, parse_permissions_state_entry, parse_ptyd_link_state,
    probe_mux_tcc_permissions, probe_process_cwd, reconcile_daemon_versions,
    reconcile_mux_tcc_revocations, resolve_workspace_root, sample_cpu_cores, sample_memory,
    sample_volumes, sync_tcc_gate_from_permissions, validate_system_settings_url,
    verify_unlock_dr_audit, workspace_name_from_cwd, ComponentHealthMeta, DaemonProcessSampler,
    IssuesRefresh, LiveDataPoller, LiveDataUpdate, MetricsProbe, SessionPollTarget,
    DEFAULT_ARTIFACTS_DIR, DEFAULT_MAX_ARTIFACTS,
};
use crate::monitor_wire::{
    canonical_bundle_id_for_service, sanitize_telemetry_display, service_id_for_bundle,
    MonitorAction, MuxTccProbeEntry, PermissionGuideState, PermissionHealthRow,
};
use crate::mux_skin::{MuxSkin, MuxSkinSpec};
use crate::palette::{PaletteRegistry, DEFAULT_BORING_PALETTE, DEFAULT_FUN_BIOME};
pub use crate::pty_pool::PollTerminalResult;
use crate::pty_pool::PtyWorkerPool;
use crate::raster::TerminalCellMetrics;
use crate::render_target::{
    MuxRenderTarget, MuxSlotBridge, RenderError, RenderScene, SlotDescriptor,
    DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH,
};
use crate::right_panel::{ArtifactEntry, TicketEntry};
use crate::session_presets::{parse_presets_json, CustomSessionPreset};
use crate::shell::{
    explicit_status_to_session_status, load_buddy_sprite_sheet, sanitize_mux_event_summary,
    AuthShellAction, BoringShell, BuddyAskPayload, BuddyShellAction, ConfigUndoAction,
    HelperAgentRequest, HelperAgentResponse, HelperBrainSelection, HelperPendingApproval,
    LivePluginSlot,
    LiveRemoteHostSlot, MuxBuddyEvent, MuxSlotId, PersistedMuxWorkspace, PtyShellAction,
    RefreshRequest, SessionVtTelemetry, ShellInjectOutcome, SpeakShellAction, WindowSurfaceSeam,
    BUDDY_SHEET_COLS, BUDDY_SHEET_ROWS, MUX_OUTPUT_REACTION_COOLDOWN_MS,
};
use crate::slot_canvas::{
    AmbientSlotDescriptor, CanvasQuadSpec, ShmSlotFrame, SlotCanvas, SlotCanvasError,
    SlotTransportMode, SpriteDrawCall,
};
use crate::terminal_pane::{
    terminal_pixel_dims_with_metrics, ProgramStatusKind, ProgramStatusState, ReplayFrameDecoder,
    TerminalError, Vt100Screen,
};
use crate::top_bar::{AuthProviderStatus, AuthProviderSummary, PendingHandoff};
use crate::{DisplayMode, MonitorOverlay};

/// Canonical `owod` service identifier for `OwO Mux`.
pub const MUX_SERVICE_ID: &str = "mux";

/// Sustained quiet PTY duration before a neutral live session transitions from `Running`
/// (`working`) to `Idle` (`OwO-Workshop/owo-core-v2#192`).
pub const PTY_IDLE_TIMEOUT_MS: u64 = 12_000;

/// Quiet settle duration after an idle prompt is observed before transitioning `Running -> Idle`,
/// preventing flicker from echoed prompts mid-output.
pub const PTY_IDLE_PROMPT_SETTLE_MS: u64 = 1_500;

/// Window during which a fresh Layer A screen `ctx_pct` takes precedence over Layer B local files.
const LAYER_A_CTX_FRESH_MS: u64 = 15_000;

/// Minimum interval (`ms`) between per-session screen telemetry / reaction scans during active
/// PTY bursts; bells, OSC agent signals, and session switches bypass this throttle immediately.
const TELEMETRY_SCAN_INTERVAL_MS: u64 = 250;

/// End-to-end deadline budget (`ms`) for UI-initiated `mux.session_select` / session intent RPCs.
const SESSION_SELECT_BUDGET_MS: u64 = 2_000;

/// Maximum readable frames drained from `owod.sock` per `wait_ready` poll wakeup before yielding
/// back to outbound action flushes and shutdown checks.
const MAX_FRAMES_PER_POLL: usize = 64;

/// Classifies visible terminal lines for clear build/test pass or error signals to trigger
/// live `mux.output_ok` / `mux.output_error` buddy reactions.
#[must_use]
pub fn classify_pty_output_reaction(lines: &[&str]) -> Option<(&'static str, String)> {
    let cleaned: Vec<String> = lines
        .iter()
        .filter_map(|l| {
            let stripped = strip_ansi_text(l);
            stripped
                .lines()
                .rev()
                .find(|s| !s.trim().is_empty())
                .map(str::to_owned)
        })
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    let start = cleaned.len().saturating_sub(16);
    let recent = &cleaned[start..];

    // Errors take precedence over success phrases if both appear on screen.
    for line in recent.iter().rev() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        let is_err = trimmed.contains("error[E")
            || trimmed.contains("FAILED")
            || lower.contains("panicked at")
            || lower.contains("panic:")
            || lower.contains("command not found")
            || lower.contains("exit status")
            || lower.contains("build failed")
            || lower.contains("compilation failed")
            || lower.starts_with("fatal:");
        if is_err {
            return Some(("mux.output_error", sanitize_mux_event_summary(trimmed, 120)));
        }
    }

    for line in recent.iter().rev() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        let is_ok = lower.contains("test result: ok")
            || trimmed.starts_with("Finished ")
            || lower.contains("all ci checks passed")
            || lower.contains("build succeeded")
            || lower.contains("passed; 0 failed");
        if is_ok {
            return Some(("mux.output_ok", sanitize_mux_event_summary(trimmed, 120)));
        }
    }

    None
}

/// Maximum trailing non-empty visible rows scanned by Layer A for live `ctx_pct` status footers.
const LAYER_A_FOOTER_LINES: usize = 6;

struct ScreenTelemetrySnapshot {
    signal: AgentActivitySignal,
    ctx_pct: Option<u8>,
    quota: Option<ProviderQuotaReading>,
    output_reaction: Option<(&'static str, String)>,
}

fn inspect_screen_telemetry(
    profile_id: &str,
    screen: &Vt100Screen,
    now_unix_ms: u64,
    include_reaction: bool,
) -> ScreenTelemetrySnapshot {
    let visible = screen.visible_lines();
    let line_refs: Vec<&str> = visible.iter().map(String::as_str).collect();
    let signal = screen
        .osc_agent_signal()
        .unwrap_or_else(|| detect_busy_state_for_profile(profile_id, &line_refs));
    let canonical = canonical_profile_id(profile_id);
    let supports_ctx = profile_by_id(canonical).is_some_and(|p| p.capabilities().supports_ctx);
    let ctx_pct = if supports_ctx {
        let non_empty: Vec<&str> = visible
            .iter()
            .map(String::as_str)
            .filter(|l| !strip_ansi_text(l).trim().is_empty())
            .collect();
        let start = non_empty.len().saturating_sub(LAYER_A_FOOTER_LINES);
        let footer = non_empty[start..].join("\n");
        parse_ctx_pct_for_profile(canonical, &footer)
    } else {
        None
    };
    let joined_visible = visible.join("\n");
    let quota = parse_screen_quota_for_profile(canonical, &joined_visible, now_unix_ms);
    let output_reaction = if include_reaction {
        classify_pty_output_reaction(&line_refs)
    } else {
        None
    };
    ScreenTelemetrySnapshot {
        signal,
        ctx_pct,
        quota,
        output_reaction,
    }
}

/// Default bounded wall-clock timeout for one Master OwO Helper local agent CLI turn.
pub const DEFAULT_HELPER_AGENT_TIMEOUT: Duration = Duration::from_secs(90);

pub use owo_ctl::helper::{
    build_helper_agent_argv, find_executable_in_path, format_helper_agent_prompt, HelperAgentKind,
};

/// Configured `helper.agent` setting from `owod` global config (`auto | buddy | agy | claude | codex | pi | off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HelperAgentPreference {
    #[default]
    Auto,
    Force(HelperAgentKind),
    Off,
}

impl HelperAgentPreference {
    /// Parses a `helper.agent` string case-insensitively, defaulting unknown values to `Auto`.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        if let Some(kind) = HelperAgentKind::parse_preference(raw) {
            return Self::Force(kind);
        }
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "disabled" => Self::Off,
            _ => Self::Auto,
        }
    }

    #[must_use]
    pub const fn to_brain_selection(self) -> HelperBrainSelection {
        match self {
            Self::Auto => HelperBrainSelection::Auto,
            Self::Force(HelperAgentKind::Buddy) => HelperBrainSelection::Buddy,
            Self::Force(HelperAgentKind::Agy) => HelperBrainSelection::Agy,
            Self::Force(HelperAgentKind::Claude) => HelperBrainSelection::Claude,
            Self::Force(HelperAgentKind::Codex) => HelperBrainSelection::Codex,
            Self::Force(HelperAgentKind::Pi) => HelperBrainSelection::Pi,
            Self::Off => HelperBrainSelection::Off,
        }
    }

    #[must_use]
    pub const fn from_brain_selection(sel: HelperBrainSelection) -> Self {
        match sel {
            HelperBrainSelection::Auto => Self::Auto,
            HelperBrainSelection::Buddy => Self::Force(HelperAgentKind::Buddy),
            HelperBrainSelection::Agy => Self::Force(HelperAgentKind::Agy),
            HelperBrainSelection::Claude => Self::Force(HelperAgentKind::Claude),
            HelperBrainSelection::Codex => Self::Force(HelperAgentKind::Codex),
            HelperBrainSelection::Pi => Self::Force(HelperAgentKind::Pi),
            HelperBrainSelection::Off => Self::Off,
        }
    }
}

/// Resolves the highest-priority installed local agent CLI (`HelperAgentKind::CLI_AUTO_ORDER`)
/// for `preference` using `path_var`.
#[must_use]
pub fn detect_helper_agent_in_path(
    preference: HelperAgentPreference,
    path_var: Option<&OsStr>,
) -> Option<(HelperAgentKind, PathBuf)> {
    match preference {
        HelperAgentPreference::Off | HelperAgentPreference::Force(HelperAgentKind::Buddy) => None,
        HelperAgentPreference::Force(kind) => {
            find_executable_in_path(kind.program(), path_var).map(|p| (kind, p))
        }
        HelperAgentPreference::Auto => HelperAgentKind::CLI_AUTO_ORDER
            .into_iter()
            .find_map(|kind| find_executable_in_path(kind.program(), path_var).map(|p| (kind, p))),
    }
}

/// Injectable execution seam for Master OwO Helper's local agent backend (`OwO-Workshop/owo-core-v2#189`).
pub trait HelperAgentRunner: Send + Sync + 'static {
    fn bind_control(&self, _socket: &Path) {}
    fn clear_through(&self, _id: u64) {}

    /// Resolves which local agent backend is currently available under `preference`.
    fn resolve_agent(&self, preference: HelperAgentPreference) -> Option<HelperAgentKind>;

    /// Executes a single Helper request synchronously (always invoked off the UI thread).
    fn run(
        &self,
        req: &HelperAgentRequest,
        preference: HelperAgentPreference,
        timeout: Duration,
    ) -> Result<(HelperAgentKind, String), String>;
}

#[path = "helper_client.rs"]
mod helper_client;
use helper_client::ControlHelper;

struct HelperAgentJob {
    request: HelperAgentRequest,
    preference: HelperAgentPreference,
    timeout: Duration,
    runner: Arc<dyn HelperAgentRunner>,
}

struct HelperAgentWorker {
    tx: mpsc::Sender<HelperAgentJob>,
    rx: mpsc::Receiver<HelperAgentResponse>,
}

impl HelperAgentWorker {
    fn spawn() -> Self {
        let (job_tx, job_rx) = mpsc::channel::<HelperAgentJob>();
        let (res_tx, res_rx) = mpsc::channel::<HelperAgentResponse>();
        let _ = thread::Builder::new()
            .name("owo-mux-helper-agent".to_owned())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let outcome = job.runner.run(&job.request, job.preference, job.timeout);
                    let response = match outcome {
                        Ok((kind, text)) => HelperAgentResponse {
                            request_id: job.request.request_id,
                            agent_label: Some(kind.program().to_owned()),
                            reply: Ok(text),
                        },
                        Err(err) => HelperAgentResponse {
                            request_id: job.request.request_id,
                            agent_label: None,
                            reply: Err(err),
                        },
                    };
                    if res_tx.send(response).is_err() {
                        break;
                    }
                }
            });
        Self {
            tx: job_tx,
            rx: res_rx,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SessionPtyActivity {
    last_output_ms: u64,
    last_bell_count: u64,
    last_screen_generation: u64,
    last_telemetry_scan_ms: Option<u64>,
    telemetry_scan_dirty: bool,
    ever_attached: bool,
    needs_attention: bool,
    pty_error: bool,
    activity_signal: AgentActivitySignal,
    explicit_vt_status: Option<OscProgramStatusState>,
    layer_a_ctx_ms: Option<u64>,
    last_emitted_status: Option<SessionStatus>,
    last_output_reaction_ms: Option<u64>,
    last_output_reaction_hash: Option<u64>,
}

const fn map_vt_program_status_state(state: ProgramStatusState) -> OscProgramStatusState {
    match state {
        ProgramStatusState::Idle => OscProgramStatusState::Idle,
        ProgramStatusState::Working => OscProgramStatusState::Working,
        ProgramStatusState::Done => OscProgramStatusState::Done,
        ProgramStatusState::Blocked => OscProgramStatusState::Blocked,
        ProgramStatusState::Error => OscProgramStatusState::Error,
        ProgramStatusState::Clear => OscProgramStatusState::Clear,
    }
}

const fn map_vt_program_status_kind(kind: ProgramStatusKind) -> OscProgramStatusKind {
    match kind {
        ProgramStatusKind::None => OscProgramStatusKind::None,
        ProgramStatusKind::Permission => OscProgramStatusKind::Permission,
        ProgramStatusKind::Question => OscProgramStatusKind::Question,
        ProgramStatusKind::Auth => OscProgramStatusKind::Auth,
    }
}

const MAX_EXPLICIT_TELEMETRY_SESSIONS: usize = 128;

fn is_valid_telemetry_session_id(sid: &str) -> bool {
    !sid.is_empty()
        && sid.len() <= MAX_TELEMETRY_SHORT_FIELD_BYTES
        && !sid.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '\u{061C}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                )
        })
}

struct VtScreenFields<'a> {
    explicit_status: Option<OscProgramStatusState>,
    attention_kind: Option<OscProgramStatusKind>,
    raw_msg: Option<&'a str>,
    progress: Option<u8>,
    resume_id: Option<&'a str>,
}

fn vt_screen_status_and_fields(screen: &Vt100Screen) -> VtScreenFields<'_> {
    let ps = screen.last_program_status();
    let explicit_status = ps
        .map(|p| map_vt_program_status_state(p.state))
        .filter(|s| *s != OscProgramStatusState::Clear);
    let attention_kind = ps
        .filter(|p| p.state == ProgramStatusState::Blocked)
        .map(|p| map_vt_program_status_kind(p.kind))
        .filter(|k| *k != OscProgramStatusKind::None);
    let raw_msg = ps.map(|p| p.message.trim()).filter(|m| !m.is_empty());
    let suppress_stale_progress = ps.is_some_and(|p| {
        matches!(
            p.state,
            ProgramStatusState::Idle | ProgramStatusState::Done
        )
    });
    let progress = if suppress_stale_progress {
        None
    } else {
        ps.and_then(|p| p.progress)
            .or_else(|| screen.last_progress().and_then(|r| r.progress))
    };
    let resume_id = screen
        .last_session_resume()
        .filter(|r| !r.clear)
        .and_then(|r| r.resume.as_deref().or(r.session_id.as_deref()));
    VtScreenFields {
        explicit_status,
        attention_kind,
        raw_msg,
        progress,
        resume_id,
    }
}

fn vt_telemetry_matches_screen(
    cached: Option<&SessionVtTelemetry>,
    screen: &Vt100Screen,
) -> bool {
    let f = vt_screen_status_and_fields(screen);
    match cached {
        None => {
            f.attention_kind.is_none()
                && f.raw_msg.is_none()
                && f.progress.is_none()
                && f.resume_id.is_none()
        }
        Some(c) => {
            if c.attention_kind != f.attention_kind
                || c.progress != f.progress
                || c.resume_id.as_deref() != f.resume_id
            {
                return false;
            }
            match (c.attention_message.as_deref(), f.raw_msg) {
                (None, None) => true,
                (Some(cached_msg), Some(raw)) => {
                    if cached_msg == raw {
                        true
                    } else {
                        let clean = sanitize_telemetry_display(raw, MAX_TELEMETRY_MESSAGE_BYTES);
                        !clean.is_empty() && cached_msg == clean
                    }
                }
                (None, Some(raw)) => {
                    sanitize_telemetry_display(raw, MAX_TELEMETRY_MESSAGE_BYTES).is_empty()
                }
                (Some(_), None) => false,
            }
        }
    }
}

fn vt_telemetry_from_screen(screen: &Vt100Screen) -> (Option<OscProgramStatusState>, SessionVtTelemetry) {
    let f = vt_screen_status_and_fields(screen);
    let attention_message = f
        .raw_msg
        .map(|m| sanitize_telemetry_display(m, MAX_TELEMETRY_MESSAGE_BYTES))
        .filter(|m| !m.is_empty());
    (
        f.explicit_status,
        SessionVtTelemetry {
            attention_kind: f.attention_kind,
            attention_message,
            progress: f.progress,
            resume_id: f.resume_id.map(str::to_owned),
        },
    )
}

fn output_reaction_hash(topic: &str, summary: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in topic.bytes().chain(std::iter::once(0xff)).chain(summary.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

const DEFAULT_SHM_REQUEST_BYTES: u32 = 64 * 1024;
const PRINT_CAMERA_SHM_REQUEST_BYTES: u32 = 16 * 1024 * 1024;
const HABITAT_X: f64 = SHELL_PAD_X + 10.0;
const HABITAT_Y: f64 = SHELL_PAD_Y + TOP_BAR_HEIGHT + SHELL_GAP_Y + 10.0;
const HABITAT_W: f64 = LEFT_RAIL_WIDTH - 20.0;
const HABITAT_H: f64 = STATUS_STRIP_HEIGHT;

/// Clean exit reason returned by [`run_owod_mux_loop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxExitReason {
    HubDraining,
    ShutdownSignal,
    HubDisconnected,
}

/// Lifecycle state of `owo-mux`'s connection to `owod.sock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubConnectionState {
    Disconnected,
    Reconnecting,
    Connected,
    SecurityHalted,
}

impl HubConnectionState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Reconnecting => "reconnecting",
            Self::Connected => "connected",
            Self::SecurityHalted => "security_halted",
        }
    }
}

const PENDING_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const INITIAL_REPLAY_MAX_BYTES: usize = 4 * 1024 * 1024;
const RECONNECTING_TO_OWO_MSG: &str = "Reconnecting to OwO…";

fn parse_helper_pending_approval(val: &Value) -> Option<HelperPendingApproval> {
    serde_json::from_value::<HelperPendingApproval>(val.clone())
        .ok()
        .filter(|a| owo_ctl::is_valid_approval_id(&a.approval_id))
}

/// Snapshot of display settings persisted in `owod` global `config_kv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedDisplayState {
    pub mode: String,
    pub palette: String,
    pub biome: String,
    pub audio: bool,
    pub reduce_motion: bool,
    pub mux_buddy_gear: bool,
    pub mux_left_option_as_alt: bool,
    pub mux_right_option_as_alt: bool,
    pub mux_font_family: String,
    pub mux_font_size_tenths: u32,
    pub buddy_roaming: bool,
    pub buddy_enabled: bool,
    pub buddy_brain: String,
    pub helper_agent: String,
}

/// Snapshot of ptyd presets and the Mux default selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedSessionPresetsState {
    pub default_session_preset: String,
    pub session_presets: Vec<CustomSessionPreset>,
}

const CONFIG_WRITE_DEBOUNCE: Duration = Duration::from_millis(120);
const CONFIG_WRITE_MAX_WAIT: Duration = Duration::from_millis(400);
const CONFIG_WRITE_RETRY_BACKOFF: Duration = Duration::from_secs(1);

static CONFIG_WRITER_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct ArcClock<C: Clock>(Arc<C>);

impl<C: Clock> Clock for ArcClock<C> {
    fn now_ms(&self) -> u64 {
        self.0.now_ms()
    }

    fn sleep(&self, duration: Duration) {
        self.0.sleep(duration);
    }
}

#[derive(Debug, Deserialize)]
struct ShmMinigameObstacleView {
    x: i16,
    y: i16,
    width: u16,
    height: u16,
}

#[derive(Debug, Deserialize)]
struct ShmMinigameFrameView {
    #[serde(default)]
    tick: u64,
    #[serde(default)]
    score: u64,
    #[serde(default)]
    player_x: i16,
    #[serde(default)]
    player_y: i16,
    #[serde(default)]
    jumping: bool,
    #[serde(default)]
    obstacles: Vec<ShmMinigameObstacleView>,
}

struct HabitatBridgeState {
    canvas: SlotCanvas,
    pack_rev: u64,
    owo_home: Option<PathBuf>,
    active_buddy_id: String,
    active_biome: String,
    active_pose: String,
    raw_shm: Option<ShmRegion>,
    raw_shm_scratch: Vec<u8>,
    last_raw_shm_seq: u64,
    corrupt_shm_frames: u64,
    ambient_frame_seq: u64,
    atlas_purged: bool,
}

impl HabitatBridgeState {
    fn new(owo_home: Option<PathBuf>) -> Self {
        let bounds = LayoutRect {
            id: MuxSlotId::HabitatStrip.as_str().to_owned(),
            x: HABITAT_X,
            y: HABITAT_Y,
            width: HABITAT_W,
            height: HABITAT_H,
            kind: Some("slot".into()),
            extra: Map::new(),
        };
        let mut canvas = SlotCanvas::new(MuxSlotId::HabitatStrip.as_str(), bounds);
        let active_buddy_id = "owo_bot".to_owned();
        if owo_home.is_some() {
            let _ = load_habitat_atlas(&mut canvas, owo_home.as_deref(), &active_buddy_id, 1);
        }
        Self {
            canvas,
            pack_rev: 1,
            owo_home,
            active_buddy_id,
            active_biome: DEFAULT_FUN_BIOME.to_owned(),
            active_pose: "cozy".to_owned(),
            raw_shm: None,
            raw_shm_scratch: Vec::new(),
            last_raw_shm_seq: 0,
            corrupt_shm_frames: 0,
            ambient_frame_seq: 0,
            atlas_purged: false,
        }
    }

    fn reload_atlas(&mut self) -> Result<AtlasSpriteSheet, SlotCanvasError> {
        self.atlas_purged = false;
        load_habitat_atlas(
            &mut self.canvas,
            self.owo_home.as_deref(),
            &self.active_buddy_id,
            self.pack_rev,
        )
    }

    fn seed_ambient_descriptor(&mut self, minigame_active: bool) -> Result<(), SlotCanvasError> {
        self.ambient_frame_seq = self.ambient_frame_seq.saturating_add(1);
        let marker_color = match (minigame_active, self.active_pose.as_str()) {
            (true, _) => [255, 106, 92, 255],
            (false, "excited" | "happy" | "jump") => [94, 234, 212, 255],
            (false, "alert" | "startled") => [251, 191, 36, 255],
            _ => [125, 211, 252, 255],
        };
        let buddy_x = ((HABITAT_W - 40.0) * 0.5).floor();
        let buddy_y = HABITAT_H - 14.0 - 40.0;
        let desc = AmbientSlotDescriptor {
            pack_rev: self.pack_rev,
            frame_seq: self.ambient_frame_seq,
            sprites: vec![SpriteDrawCall {
                id: "buddy_ambient_sprite".into(),
                atlas_key: "buddy_habitat".into(),
                frame_index: (self.ambient_frame_seq % u64::from(BUDDY_SHEET_COLS)) as u32,
                x: buddy_x,
                y: buddy_y,
                width: 40.0,
                height: 40.0,
                fallback_color: marker_color,
            }],
            quads: vec![CanvasQuadSpec {
                id: "habitat_biome_bar".into(),
                kind: "habitat_ambient".into(),
                x: 8.0,
                y: HABITAT_H - 4.0,
                width: (HABITAT_W - 16.0).max(16.0),
                height: 2.0,
                color: marker_color,
            }],
        };
        self.canvas.apply_ambient(desc)
    }

    fn poll_attached_shm(&mut self) -> Result<(), SlotCanvasError> {
        let Some(ref region) = self.raw_shm else {
            return Ok(());
        };
        let current_seq = region.seq();
        if current_seq == 0 || (current_seq & 1) != 0 || current_seq == self.last_raw_shm_seq {
            return Ok(());
        }
        let Ok((seq, _flags)) = region.read_slot(&mut self.raw_shm_scratch, 64) else {
            return Ok(());
        };
        if seq == 0 || seq == self.last_raw_shm_seq || self.raw_shm_scratch.is_empty() {
            return Ok(());
        }
        if let Ok(frame) = ShmSlotFrame::decode_shm_bytes(&self.raw_shm_scratch) {
            self.last_raw_shm_seq = seq;
            return self.canvas.apply_ambient(AmbientSlotDescriptor {
                pack_rev: frame.pack_rev,
                frame_seq: frame.frame_seq.max(seq),
                sprites: frame.sprites,
                quads: frame.quads,
            });
        }
        if let Ok(mg) = serde_json::from_slice::<ShmMinigameFrameView>(&self.raw_shm_scratch) {
            self.last_raw_shm_seq = seq;
            let ground_y = HABITAT_H - 14.0;
            let norm_y = f64::from(mg.player_y.clamp(40, 328) - 40) / 288.0;
            let sprite_y = (10.0 + norm_y * (ground_y - 34.0)).clamp(4.0, ground_y - 22.0);
            let sprite_x = ((f64::from(mg.player_x.clamp(0, 560)) / 600.0) * (HABITAT_W - 40.0))
                .clamp(8.0, HABITAT_W - 36.0);
            let crab_color = if mg.jumping {
                [255, 214, 10, 255]
            } else {
                [255, 106, 92, 255]
            };

            let mut quads = vec![
                CanvasQuadSpec {
                    id: "shm_mg_ground".into(),
                    kind: "shm_quad".into(),
                    x: 8.0,
                    y: ground_y,
                    width: HABITAT_W - 16.0,
                    height: 6.0,
                    color: [46, 60, 82, 255],
                },
                CanvasQuadSpec {
                    id: "shm_mg_player".into(),
                    kind: "shm_quad".into(),
                    x: sprite_x,
                    y: sprite_y,
                    width: 24.0,
                    height: 24.0,
                    color: crab_color,
                },
            ];
            for (idx, obs) in mg.obstacles.iter().take(4).enumerate() {
                let ox = ((f64::from(obs.x.clamp(0, 599)) / 600.0) * (HABITAT_W - 24.0))
                    .clamp(8.0, HABITAT_W - 18.0);
                let ow = (f64::from(obs.width.clamp(8, 120)) * 0.45).clamp(6.0, 28.0);
                let oh = f64::from(obs.height.clamp(8, 120)) * 0.25;
                let oy = ((f64::from(obs.y.clamp(0, 360)) / 360.0) * ground_y)
                    .clamp(8.0, (ground_y - oh).max(8.0));
                quads.push(CanvasQuadSpec {
                    id: format!("shm_mg_obs_{idx}"),
                    kind: "shm_quad".into(),
                    x: ox,
                    y: oy,
                    width: ow,
                    height: oh.max(6.0),
                    color: [94, 234, 212, 255],
                });
            }
            if mg.jumping || mg.score > 0 || mg.tick > 0 {
                let bar_w =
                    (24.0 + f64::from((mg.score.min(100) * 2) as u16)).min(HABITAT_W - 24.0);
                quads.push(CanvasQuadSpec {
                    id: "shm_mg_jump_badge".into(),
                    kind: "shm_quad".into(),
                    x: 12.0,
                    y: 4.0,
                    width: bar_w,
                    height: 6.0,
                    color: [94, 234, 212, 255],
                });
            }
            return self.canvas.apply_ambient(AmbientSlotDescriptor {
                pack_rev: self.pack_rev,
                frame_seq: seq.max(mg.tick).max(1),
                sprites: Vec::new(),
                quads,
            });
        }
        // Corrupt or unrecognized shm payload: advance `last_raw_shm_seq`, preserve LKG, count fault.
        self.last_raw_shm_seq = seq;
        self.corrupt_shm_frames = self.corrupt_shm_frames.saturating_add(1);
        Ok(())
    }
}

/// Loads a real `512x256` RGBA8 PNG-32 buddy sheet (`8x4` `64x64` frames) into `canvas`'s
/// [`crate::atlas_cache::AtlasCache`] under `"buddy_habitat"`.
fn load_habitat_atlas(
    canvas: &mut SlotCanvas,
    owo_home: Option<&Path>,
    buddy_id: &str,
    pack_rev: u64,
) -> Result<AtlasSpriteSheet, SlotCanvasError> {
    let decoded = load_buddy_sprite_sheet(owo_home, buddy_id, pack_rev)
        .map_err(|e| SlotCanvasError::InvalidJson(e.to_string()))?;
    // Advance `AtlasCache::active_pack_rev` before inserting so rev 1+ sheets never hit `StalePackRev`.
    let _ = canvas.sync_pack_rev(pack_rev, None);
    let habitat_sheet = AtlasSpriteSheet::new_grid(
        "buddy_habitat",
        pack_rev,
        decoded.width(),
        decoded.height(),
        BUDDY_SHEET_COLS,
        BUDDY_SHEET_ROWS,
        decoded.rgba().to_vec(),
    )
    .map_err(|e| SlotCanvasError::InvalidJson(e.to_string()))?;
    canvas
        .atlas_mut()
        .insert(habitat_sheet)
        .map_err(|e| SlotCanvasError::InvalidJson(e.to_string()))?;
    Ok(decoded)
}

/// Thread-safe shared handle wiring [`SlotCanvas`] (`MuxSlotBridge`) into [`BoringShell`].
#[derive(Clone)]
pub struct WiredHabitatSlotBridge {
    inner: Arc<Mutex<HabitatBridgeState>>,
}

impl WiredHabitatSlotBridge {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HabitatBridgeState::new(None))),
        }
    }

    pub fn set_owo_home(&self, root: PathBuf) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.owo_home = Some(root);
            if guard.reload_atlas().is_err() {
                guard.canvas.atlas_mut().clear();
            }
        }
    }

    pub fn attach_shm_fd(&self, fd: &OwnedFd) -> Result<(), SlotCanvasError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SlotCanvasError::ShmDecode("slot bridge lock poisoned".into()))?;
        let raw = ShmRegion::map_from_fd(fd, false)?;
        guard.raw_shm = Some(raw);
        guard.last_raw_shm_seq = 0;
        Ok(())
    }

    pub fn detach_shm(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.canvas.detach_shm();
            guard.raw_shm = None;
            guard.last_raw_shm_seq = 0;
        }
    }

    #[must_use]
    pub fn is_shm_attached(&self) -> bool {
        self.inner.lock().ok().is_some_and(|g| g.raw_shm.is_some())
    }

    #[must_use]
    pub fn corrupt_shm_frames(&self) -> u64 {
        self.inner.lock().map_or(0, |g| g.corrupt_shm_frames)
    }

    #[must_use]
    pub fn pack_rev(&self) -> u64 {
        self.inner.lock().map_or(1, |g| g.pack_rev)
    }

    #[must_use]
    pub fn active_buddy_id(&self) -> String {
        self.inner
            .lock()
            .map_or_else(|_| "owo_bot".to_owned(), |g| g.active_buddy_id.clone())
    }

    #[must_use]
    pub fn transport_mode(&self) -> SlotTransportMode {
        self.inner.lock().map_or(SlotTransportMode::Idle, |g| {
            if g.raw_shm.is_some() {
                SlotTransportMode::ShmStream { target_hz: 30 }
            } else {
                g.canvas.transport_mode()
            }
        })
    }

    pub fn apply_ambient_json(&self, raw: &[u8]) -> Result<(), SlotCanvasError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SlotCanvasError::InvalidJson("slot bridge lock poisoned".into()))?;
        guard.canvas.apply_ambient_json(raw)
    }

    pub fn update_from_ambient_payload(
        &self,
        payload: &Map<String, Value>,
    ) -> Result<Option<u64>, SlotCanvasError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SlotCanvasError::InvalidJson("slot bridge lock poisoned".into()))?;
        let mut updated_rev = None;
        let mut buddy_changed = false;
        if let Some(bid) = payload
            .get("active_buddy_id")
            .or_else(|| payload.get("buddy_id"))
            .or_else(|| payload.get("active_buddy"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if guard.active_buddy_id != bid {
                guard.active_buddy_id = bid.to_owned();
                buddy_changed = true;
            }
        }
        if let Some(rev) = payload.get("pack_rev").and_then(Value::as_u64) {
            if rev > guard.pack_rev {
                guard.pack_rev = rev;
                let _ = guard.canvas.sync_pack_rev(rev, None);
                buddy_changed = true;
                updated_rev = Some(rev);
            }
        }
        if buddy_changed {
            let _ = guard.reload_atlas();
        }
        if let Some(biome) = payload.get("display_biome").and_then(Value::as_str) {
            guard.active_biome = biome.to_owned();
        }
        if let Some(pose) = payload.get("pose").and_then(Value::as_str) {
            guard.active_pose = pose.to_owned();
        }
        let minigame_active = payload
            .get("minigame_active")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if guard.raw_shm.is_none() {
            guard.seed_ambient_descriptor(minigame_active)?;
        }
        Ok(updated_rev)
    }

    pub fn seed_fun_ambient_if_idle(&self) -> Result<(), SlotCanvasError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SlotCanvasError::InvalidJson("slot bridge lock poisoned".into()))?;
        if guard.raw_shm.is_none() {
            guard.seed_ambient_descriptor(false)?;
        }
        Ok(())
    }

    /// Evicts cached `SlotCanvas` atlas sheets under memory pressure; Fun mode reloads lazily on
    /// the next [`MuxSlotBridge::sync_frame`] call so sprites recover cleanly without blank tiles.
    #[must_use]
    pub fn purge_atlas(&self) -> usize {
        let Ok(mut guard) = self.inner.lock() else {
            return 0;
        };
        let freed = guard.canvas.atlas_mut().used_bytes();
        guard.canvas.atlas_mut().clear();
        guard.atlas_purged = true;
        freed
    }

    /// Current byte residency of the habitat `SlotCanvas` atlas cache.
    #[must_use]
    pub fn atlas_used_bytes(&self) -> usize {
        self.inner
            .lock()
            .map_or(0, |mut g| g.canvas.atlas_mut().used_bytes())
    }
}

impl Default for WiredHabitatSlotBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl MuxSlotBridge for WiredHabitatSlotBridge {
    fn slot_id(&self) -> &str {
        MuxSlotId::HabitatStrip.as_str()
    }

    fn sync_frame(
        &mut self,
        now_ms: u64,
        display_mode: DisplayMode,
    ) -> Result<Option<SlotDescriptor>, RenderError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| RenderError::CommandExecution("slot bridge lock poisoned".into()))?;
        if display_mode == DisplayMode::Boring {
            return guard.canvas.sync_frame(now_ms, DisplayMode::Boring);
        }
        if guard.atlas_purged {
            let _ = guard.reload_atlas();
        }
        guard
            .poll_attached_shm()
            .map_err(|e| RenderError::CommandExecution(e.to_string()))?;
        guard.canvas.sync_frame(now_ms, display_mode)
    }

    fn on_pack_rev(&mut self, pack_rev: u64) {
        if let Ok(mut guard) = self.inner.lock() {
            if pack_rev > guard.pack_rev {
                guard.pack_rev = pack_rev;
            }
            guard.canvas.on_pack_rev(pack_rev);
            let _ = guard.reload_atlas();
        }
    }
}

/// The platform host supplies this adapter only for an interactive window.
pub type LinkOpener = Arc<dyn Fn(&str) -> io::Result<()> + Send + Sync>;
pub type LinkRequest = Box<dyn FnOnce() -> Result<Map<String, Value>, CtlError> + Send>;

#[derive(Debug, Clone, Default)]
struct CachedSessionTickets {
    cwd: PathBuf,
    tickets: Vec<TicketEntry>,
    empty_reason: Option<String>,
    updated_unix_ms: Option<u64>,
    scope_label: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct CachedSessionArtifacts {
    owner_files: Vec<ArtifactEntry>,
    workspace_files: Vec<ArtifactEntry>,
    live_state_artifacts: BTreeMap<String, Vec<(ArtifactRef, u64)>>,
    live_event_artifacts: Vec<(ArtifactRef, u64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncedSkinKey {
    mode: DisplayMode,
    palette_id: String,
    buddy_installed: bool,
    buddy_enabled: bool,
    reduce_motion: bool,
}

/// Complete display-layer coordinator shared identically by windowed (`--window`) and
/// headless (`--headless`, `--headless-capture`) `owo-mux` modes.
pub struct MuxRuntime<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> {
    clock: Arc<C>,
    shell: BoringShell,
    bridge: WiredHabitatSlotBridge,
    skin: MuxSkin,
    custom_skin_override: bool,
    last_synced_skin_key: Option<SyncedSkinKey>,
    #[cfg(test)]
    skin_sync_count: u64,
    /// Last `display.mode` requested through `owod` config, before the `buddy_installed` gate.
    config_display_mode: DisplayMode,
    audio: MuxAudioEngine<B>,
    pacer: FramePacer,
    host: HeadlessMuxHost<T, ArcClock<C>>,
    owo_home: Option<PathBuf>,
    last_loaded_pack_rev: Option<u64>,
    last_loaded_pack_index_blake3: Option<String>,
    #[cfg(test)]
    runtime_pack_reload_count: u64,
    loaded_buddy_sheet: Option<(String, u64, bool)>,
    live_pty_session_id: Option<String>,
    selection_revision: u64,
    last_selection_action: Option<&'static str>,
    pty_id_by_session: HashMap<String, String>,
    /// Session IDs confirmed detached (`live: false`) in `ptyd.db` after a `ptyd` restart:
    /// preserved for `artifact_list` / scrollback without spamming `stream.open`.
    detached_pty_ids: std::collections::HashSet<String>,
    session_activity: HashMap<String, SessionPtyActivity>,
    last_status_active_session_id: String,
    pty_idle_timeout_ms: u64,
    pty_prompt_settle_ms: u64,
    pending_session_status_dirty: bool,
    pending_terminal_dirty: bool,
    pending_background_terminal_bytes: usize,
    pending_replay_bytes: HashMap<String, Vec<u8>>,
    pending_box_wake: bool,
    hub_connection_state: HubConnectionState,
    hub_status_message: Option<String>,
    last_shm_error: Option<String>,
    print_shm_receiver: crate::print_view::PrintShmReceiver,
    print_shm_stream_id: Option<u32>,
    print_shm_device_id: Option<String>,
    print_shm_backoff: ReconnectMachine,
    print_shm_retry_after: Option<Instant>,
    last_print_shm_error: Option<String>,
    corrupt_print_shm_frames: u64,
    pending_print_shm_closes: Vec<(u32, &'static str)>,
    minigame_active: bool,
    skin_fallback_notice: Option<String>,
    prev_cpu_ticks: Option<Vec<[u32; 4]>>,
    daemon_sampler: DaemonProcessSampler,
    caffeine: Caffeine,
    screensaver: ScreensaverState,
    screensaver_rpc_count: u64,
    live_poller: Option<LiveDataPoller>,
    artifacts_dir: String,
    cli_auth_providers: Vec<AuthProviderSummary>,
    authd_providers: Vec<AuthProviderSummary>,
    authd_online: bool,
    active_right_panel_session_id: String,
    active_right_panel_cwd: PathBuf,
    session_tickets_cache: HashMap<String, CachedSessionTickets>,
    session_artifacts_cache: HashMap<String, CachedSessionArtifacts>,
    artifact_opens: std::collections::VecDeque<(String, PathBuf)>,
    links: Option<(PathBuf, LinkOpener)>,
    pending_refresh_request: Option<RefreshRequest>,
    pending_owod_refresh: bool,
    workspace_refresh: Option<(String, String)>,
    discovered_component_plugins: BTreeMap<String, LivePluginSlot>,
    discovered_service_plugins: BTreeMap<String, LivePluginSlot>,
    print_state_key_devices: BTreeMap<String, String>,
    component_health_meta: BTreeMap<String, ComponentHealthMeta>,
    permissions_by_service: BTreeMap<String, Vec<PermissionHealthRow>>,
    auth_permissions_local: Vec<PermissionHealthRow>,
    tcc_gate: TccScopeGate,
    local_tcc_paused_scopes: BTreeMap<TccProtectedFolder, TccGateBlockReason>,
    permission_url_opener: Option<LinkOpener>,
    mux_tcc_probe_override: Option<Vec<MuxTccProbeEntry>>,
    ptyd_remote_hosts: BTreeMap<String, LiveRemoteHostSlot>,
    config_remote_hosts: BTreeMap<String, LiveRemoteHostSlot>,
    ptyd_session_link_states: HashMap<String, SessionLinkState>,
    ptyd_box_link_states: HashMap<String, SessionLinkState>,
    ptyd_session_hosts: HashMap<String, String>,
    ptyd_session_targets: Vec<SessionPollTarget>,
    last_ptyd_usage_session: Option<String>,
    process_cwd_probe: Arc<dyn Fn(u32) -> Option<PathBuf> + Send + Sync>,
    live_probed_cwds: HashMap<String, PathBuf>,
    osc7_cwds: std::collections::HashSet<String>,
    ptyd_reported_cwds: HashMap<String, PathBuf>,
    explicit_ptyd_cwd_baselines: HashMap<String, PathBuf>,
    pending_probed_set_cwds: HashMap<String, String>,
    pulled_artifact_paths: HashMap<String, PathBuf>,
    pending_ptyd_refresh: bool,
    helper_agent_runner: Arc<dyn HelperAgentRunner>,
    helper_agent_pref: HelperAgentPreference,
    helper_agent_timeout: Duration,
    helper_agent_worker: Option<HelperAgentWorker>,
    last_tickets_updated_label: Option<String>,
    host_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Set once the live host calls [`Self::poll_active_terminal`] directly (e.g. AppKit main
    /// thread + `kqueue` `PtyFdWakeup`), letting `run_owod_mux_loop` skip redundant 25ms bridge
    /// PTY polls while headless/test `host_wake` observers without a PTY poll loop still drain.
    host_polls_pty: bool,
    pty_attachment_epoch: u64,
}

impl<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> MuxRuntime<T, C, B> {
    fn refresh_caffeine(&mut self) -> bool {
        self.caffeine.set_display_policy(
            self.screensaver.display_assertion_desired(),
            self.screensaver.config.power_mode,
        );
        let changed = self.caffeine.refresh();
        self.shell.top_bar_mut().display_awake_active = self.caffeine.display_active();
        let roam_changed = self
            .shell
            .sync_screensaver_phase_at(self.screensaver.phase(), self.clock.now_ms());
        self.shell
            .settings_mut()
            .show_caffeine(self.caffeine.mode, self.caffeine.description());
        self.shell
            .settings_mut()
            .show_screensaver_power_description(self.caffeine.display_description());
        changed || roam_changed
    }

    /// Read-only Screensaver state seam for `#404` Buddy roaming, biome poof FX, and tests.
    #[must_use]
    pub fn screensaver(&self) -> &ScreensaverState {
        &self.screensaver
    }

    /// Total `mux.screensaver_{start,stop,status}` control-plane calls handled by this owner.
    #[must_use]
    pub const fn screensaver_rpc_count(&self) -> u64 {
        self.screensaver_rpc_count
    }

    /// Returns `true` iff macOS `PreventUserIdleDisplaySleep` is currently held by this process.
    #[must_use]
    pub fn display_awake_active(&self) -> bool {
        self.caffeine.display_active()
    }

    /// Serializes read-only Screensaver & display-awake assertion telemetry.
    #[must_use]
    pub fn screensaver_status(&self) -> Value {
        self.screensaver.status_json(
            self.clock.now_ms(),
            self.caffeine.display_active(),
            self.caffeine.display_error(),
            self.caffeine.has_window(),
        )
    }

    /// Starts Screensaver and reconciles `PreventUserIdleDisplaySleep` immediately.
    pub fn start_screensaver(&mut self, trigger: ScreensaverTrigger) -> Value {
        let now_ms = self.clock.now_ms();
        let cfg = self.shell.settings().screensaver_config();
        self.screensaver.set_config(cfg);
        let phase_changed = self.screensaver.start(now_ms, trigger);
        let refreshed = self.refresh_caffeine();
        if phase_changed || refreshed {
            self.notify_host_wake();
        }
        self.screensaver_status()
    }

    /// Stops Screensaver, resets the idle timer, and releases `PreventUserIdleDisplaySleep`.
    pub fn stop_screensaver(&mut self, reason: ScreensaverStopReason) -> Value {
        let now_ms = self.clock.now_ms();
        let phase_changed = self.screensaver.stop(now_ms, reason);
        let refreshed = self.refresh_caffeine();
        if phase_changed || refreshed {
            self.notify_host_wake();
        }
        self.screensaver_status()
    }

    /// Immediately releases `PreventUserIdleDisplaySleep` on macOS `com.apple.screenIsLocked`.
    pub fn on_screen_locked(&mut self) {
        let now_ms = self.clock.now_ms();
        let phase_changed = self.screensaver.on_screen_locked(now_ms);
        let power_changed = self.refresh_caffeine();
        if phase_changed || power_changed {
            self.notify_host_wake();
        }
    }

    /// Clears `com.apple.screenIsLocked` and starts a fresh idle window.
    pub fn on_screen_unlocked(&mut self) {
        let now_ms = self.clock.now_ms();
        if self.screensaver.on_screen_unlocked(now_ms) {
            let _ = self.refresh_caffeine();
            self.notify_host_wake();
        }
    }

    /// Immediately releases `PreventUserIdleDisplaySleep` on macOS display/system sleep.
    pub fn on_display_slept(&mut self) {
        let now_ms = self.clock.now_ms();
        let phase_changed = self.screensaver.on_display_slept(now_ms);
        let power_changed = self.refresh_caffeine();
        if phase_changed || power_changed {
            self.notify_host_wake();
        }
    }

    /// Clears display/system sleep latch without clearing an active `com.apple.screenIsLocked` latch.
    pub fn on_display_woke(&mut self) {
        let now_ms = self.clock.now_ms();
        if self.screensaver.on_display_woke(now_ms) {
            let _ = self.refresh_caffeine();
            self.notify_host_wake();
        }
    }

    fn tick_screensaver_inner(&mut self) -> (bool, bool) {
        let now_ms = self.clock.now_ms();
        let prev_phase = self.screensaver.phase();
        let prev_awake = self.caffeine.display_active();
        let cfg = self.shell.settings().screensaver_config();
        let cfg_changed = cfg != self.screensaver.config;
        let phase_changed = if cfg_changed {
            self.screensaver.apply_config(cfg, now_ms)
        } else {
            self.screensaver.tick(now_ms)
        };
        let _ = self
            .shell
            .sync_screensaver_phase_at(self.screensaver.phase(), now_ms);
        let policy_changed = self.caffeine.display_policy_differs(
            self.screensaver.display_assertion_desired(),
            self.screensaver.config.power_mode,
        );
        let refreshed = if cfg_changed || phase_changed || policy_changed {
            let _ = self.refresh_caffeine();
            true
        } else {
            false
        };
        let visible_changed =
            self.screensaver.phase() != prev_phase || self.caffeine.display_active() != prev_awake;
        (visible_changed, refreshed)
    }

    /// Advances idle-timeout / `max_awake_minutes` evaluation and reconciles display power assertion.
    /// Returns `true` iff visible Screensaver phase or display-awake indicator state changed.
    pub fn tick_screensaver(&mut self) -> bool {
        self.tick_screensaver_inner().0
    }

    /// Attach only to an interactive AppKit window. The service loop hydrates
    /// the saved policy before first use. The worker covers offline launches.
    pub fn install_caffeine(&mut self, power: Box<dyn Power>) -> std::sync::mpsc::Receiver<Value> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.shell.settings_mut().caffeine_request = Some(tx.clone());
        self.shell.screensaver_control_tx = Some(tx);
        self.caffeine.power = Some(power);
        rx
    }

    /// Keep RPC and power changes independent of frame ticks, focus, and active sessions.
    pub fn run_caffeine(
        runtime: Arc<Mutex<Self>>,
        socket: Option<PathBuf>,
        rx: std::sync::mpsc::Receiver<Value>,
        shutdown: Arc<AtomicBool>,
    ) {
        use std::sync::mpsc::RecvTimeoutError;
        while !shutdown.load(Ordering::Acquire) {
            let mut is_screensaver_rpc = false;
            let result = match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(payload) => {
                    let (action, arguments, client_name) =
                        if let Some(action) = payload.get("action").and_then(Value::as_str) {
                            is_screensaver_rpc = true;
                            (action.to_owned(), json!({}), "mux-screensaver-ui")
                        } else {
                            ("caffeine".to_owned(), json!({"mode": payload}), "mux-caffeine-ui")
                        };
                    let params = Map::from_iter([
                        ("service_id".into(), json!("mux")),
                        ("action".into(), json!(action)),
                        ("arguments".into(), arguments),
                    ]);
                    socket
                        .as_deref()
                        .ok_or_else(|| CtlError::InvalidParams("Missing Control socket".into()))
                        .and_then(|path| connect_config_client(path, client_name))
                        .and_then(|mut client| client.call("service.call", params))
                        .map(|_| ())
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => Ok(()),
            };
            let Ok(mut guard) = runtime.lock() else {
                eprintln!("Caffeine runtime unavailable");
                break;
            };
            if let Err(err) = result {
                if is_screensaver_rpc {
                    eprintln!("Screensaver control RPC failed: {err}");
                    guard
                        .shell
                        .settings_mut()
                        .show_screensaver_power_description(
                            "Cannot save. Check OwO Control and retry.".to_owned(),
                        );
                } else {
                    eprintln!("Caffeine change failed: {err}");
                    let mode = guard.caffeine.mode;
                    guard.shell.settings_mut().show_caffeine(
                        mode,
                        "Cannot save. Check OwO Control and retry.".to_owned(),
                    );
                }
                guard.notify_host_wake();
            } else {
                let (ss_changed, already_refreshed) = guard.tick_screensaver_inner();
                let power_changed = if !already_refreshed && guard.caffeine.needs_poll() {
                    guard.refresh_caffeine()
                } else {
                    false
                };
                if ss_changed || power_changed {
                    guard.notify_host_wake();
                }
            }
        }
        // AppKit can retain the runtime after the window loop exits.
        if let Ok(mut guard) = runtime.lock() {
            guard.caffeine = Caffeine::default();
            guard.shell.top_bar_mut().display_awake_active = false;
        }
    }

    /// Constructs a 100% Boring runtime with [`WiredHabitatSlotBridge`] (`SlotCanvas` +
    /// `AtlasCache`) registered into [`BoringShell`] and [`MuxAudioEngine`] disposed.
    pub fn new(
        clock: C,
        target: T,
        audio_backend: B,
        buddy_installed: bool,
    ) -> Result<Self, RenderError> {
        Self::from_shell(
            clock,
            target,
            audio_backend,
            BoringShell::new(),
            buddy_installed,
        )
    }

    /// Constructs a runtime pre-seeded with the full Variant `#16` showcase workspace
    /// (`OWO` 5 sessions + `REMOTE` `prod-api` DISCONNECTED, demo terminal & 6-gauge telemetry).
    pub fn new_demo(
        clock: C,
        target: T,
        audio_backend: B,
        buddy_installed: bool,
    ) -> Result<Self, RenderError> {
        Self::from_shell(
            clock,
            target,
            audio_backend,
            BoringShell::with_v16_demo_workspace(),
            buddy_installed,
        )
    }

    /// Constructs a 100% live dogfooding runtime (`OwO-Workshop/owo-core-v2#95`, Pillar 6)
    /// rooted in `cwd` (defaulting to current working directory) with zero placeholder data.
    pub fn new_live(
        clock: C,
        target: T,
        audio_backend: B,
        buddy_installed: bool,
        cwd: Option<PathBuf>,
    ) -> Result<Self, RenderError> {
        Self::from_shell(
            clock,
            target,
            audio_backend,
            BoringShell::with_v16_live_workspace(cwd, None),
            buddy_installed,
        )
    }

    fn from_shell(
        clock: C,
        target: T,
        audio_backend: B,
        mut shell: BoringShell,
        buddy_installed: bool,
    ) -> Result<Self, RenderError> {
        let shared_clock = Arc::new(clock);
        let clock_init_ms = shared_clock.now_ms();
        let bridge = WiredHabitatSlotBridge::new();
        shell.set_buddy_installed(buddy_installed);
        shell.register_slot_bridge(MuxSlotId::HabitatStrip, Box::new(bridge.clone()));

        let mut host = HeadlessMuxHost::new(target, ArcClock(Arc::clone(&shared_clock)));
        host.set_display(DEFAULT_BORING_PALETTE, DisplayMode::Boring, buddy_installed);

        let mut audio = MuxAudioEngine::new(audio_backend);
        audio.register_default_buddy_cues();

        let initial_active_sid = shell.left_rail().active_session_id().to_owned();
        let initial_active_cwd = shell.active_session_cwd().to_path_buf();
        let mut runtime = Self {
            clock: shared_clock,
            shell,
            bridge,
            skin: MuxSkin::boring_default(),
            custom_skin_override: false,
            last_synced_skin_key: None,
            #[cfg(test)]
            skin_sync_count: 0,
            config_display_mode: DisplayMode::Boring,
            audio,
            pacer: FramePacer::new_promotion(),
            host,
            owo_home: None,
            last_loaded_pack_rev: None,
            last_loaded_pack_index_blake3: None,
            #[cfg(test)]
            runtime_pack_reload_count: 0,
            loaded_buddy_sheet: None,
            live_pty_session_id: None,
            selection_revision: 0,
            last_selection_action: None,
            pty_id_by_session: HashMap::new(),
            detached_pty_ids: std::collections::HashSet::new(),
            session_activity: HashMap::new(),
            last_status_active_session_id: initial_active_sid.clone(),
            pty_idle_timeout_ms: PTY_IDLE_TIMEOUT_MS,
            pty_prompt_settle_ms: PTY_IDLE_PROMPT_SETTLE_MS,
            pending_session_status_dirty: false,
            pending_terminal_dirty: false,
            pending_background_terminal_bytes: 0,
            pending_replay_bytes: HashMap::new(),
            pending_box_wake: false,
            hub_connection_state: HubConnectionState::Disconnected,
            hub_status_message: None,
            last_shm_error: None,
            print_shm_receiver: crate::print_view::PrintShmReceiver::new(),
            print_shm_stream_id: None,
            print_shm_device_id: None,
            print_shm_backoff: ReconnectMachine::new(
                BackoffConfig {
                    initial_ms: 500,
                    max_ms: 10_000,
                    jitter_pct: 25,
                },
                u64::from(std::process::id()) ^ 0x5052_494E,
            ),
            print_shm_retry_after: None,
            last_print_shm_error: None,
            corrupt_print_shm_frames: 0,
            pending_print_shm_closes: Vec::new(),
            minigame_active: false,
            skin_fallback_notice: None,
            prev_cpu_ticks: None,
            daemon_sampler: DaemonProcessSampler::default(),
            caffeine: Caffeine::default(),
            screensaver: ScreensaverState::new(clock_init_ms),
            screensaver_rpc_count: 0,
            live_poller: None,
            artifacts_dir: DEFAULT_ARTIFACTS_DIR.to_owned(),
            cli_auth_providers: Vec::new(),
            authd_providers: Vec::new(),
            authd_online: false,
            active_right_panel_session_id: initial_active_sid,
            active_right_panel_cwd: initial_active_cwd,
            session_tickets_cache: HashMap::new(),
            session_artifacts_cache: HashMap::new(),
            artifact_opens: Default::default(),
            links: None,
            pending_refresh_request: None,
            pending_owod_refresh: false,
            workspace_refresh: None,
            discovered_component_plugins: BTreeMap::new(),
            discovered_service_plugins: BTreeMap::new(),
            print_state_key_devices: BTreeMap::new(),
            component_health_meta: BTreeMap::new(),
            permissions_by_service: BTreeMap::new(),
            auth_permissions_local: Vec::new(),
            tcc_gate: TccScopeGate::new(),
            local_tcc_paused_scopes: BTreeMap::new(),
            permission_url_opener: None,
            mux_tcc_probe_override: None,
            ptyd_remote_hosts: BTreeMap::new(),
            config_remote_hosts: BTreeMap::new(),
            ptyd_session_link_states: HashMap::new(),
            ptyd_box_link_states: HashMap::new(),
            ptyd_session_hosts: HashMap::new(),
            ptyd_session_targets: Vec::new(),
            last_ptyd_usage_session: None,
            process_cwd_probe: Arc::new(probe_process_cwd),
            live_probed_cwds: HashMap::new(),
            osc7_cwds: std::collections::HashSet::new(),
            ptyd_reported_cwds: HashMap::new(),
            explicit_ptyd_cwd_baselines: HashMap::new(),
            pending_probed_set_cwds: HashMap::new(),
            pulled_artifact_paths: HashMap::new(),
            pending_ptyd_refresh: false,
            helper_agent_runner: Arc::new(ControlHelper::default()),
            helper_agent_pref: HelperAgentPreference::Auto,
            helper_agent_timeout: DEFAULT_HELPER_AGENT_TIMEOUT,
            helper_agent_worker: None,
            last_tickets_updated_label: None,
            host_wake: None,
            host_polls_pty: false,
            pty_attachment_epoch: 0,
        };
        runtime.sync_helper_agent_badge();
        Ok(runtime)
    }

    #[must_use]
    pub fn with_owo_home(mut self, root: PathBuf) -> Self {
        self.bridge.set_owo_home(root.clone());
        self.host = self.host.with_owo_home(root.clone());
        self.shell
            .set_agent_registry(AgentRegistry::load_from_owo_home(&root));
        self.owo_home = Some(root);
        self.last_loaded_pack_rev = None;
        self.last_loaded_pack_index_blake3 = None;
        self.loaded_buddy_sheet = None;
        self.reload_runtime_packs();
        self
    }

    /// Reloads `$OWO_HOME/agents/*.json` into [`BoringShell`] as an offline/fallback registry source.
    pub fn reload_agent_registry_from_owo_home(&mut self) {
        if let Some(ref home) = self.owo_home {
            self.shell
                .set_agent_registry(AgentRegistry::load_from_owo_home(home));
            self.notify_host_wake();
        }
    }

    /// Scans `$OWO_HOME/global/palettes/` and (when `buddy_installed`) `$OWO_HOME/packs/` +
    /// `$OWO_HOME/buddy/` for runtime palettes, biomes, buddies, and audio packs via `owo-packs`.
    pub fn reload_runtime_packs(&mut self) -> Option<crate::pack_loader::RuntimePackLoadReport> {
        let home = self.owo_home.clone()?;
        #[cfg(test)]
        {
            self.runtime_pack_reload_count = self.runtime_pack_reload_count.saturating_add(1);
        }
        let report = self.shell.load_runtime_packs_from(&home);
        if self.shell.buddy_installed() {
            let _ = self.audio.load_audio_packs_from(&home);
            self.last_loaded_pack_rev = Some(self.shell.pack_rev());
        }
        self.last_synced_skin_key = None;
        self.sync_skin_from_shell();
        Some(report)
    }

    /// Overrides the local-process CWD probe seam (defaults to `proc_pidinfo`; injectable for tests).
    pub fn set_process_cwd_probe(
        &mut self,
        probe: Arc<dyn Fn(u32) -> Option<PathBuf> + Send + Sync>,
    ) {
        self.process_cwd_probe = probe;
    }

    #[must_use]
    pub const fn display_mode(&self) -> DisplayMode {
        self.shell.effective_display_mode()
    }

    #[must_use]
    pub const fn buddy_installed(&self) -> bool {
        self.shell.buddy_installed()
    }

    #[must_use]
    pub const fn buddy_enabled(&self) -> bool {
        self.shell.buddy_enabled()
    }

    #[must_use]
    pub const fn audio_engine(&self) -> &MuxAudioEngine<B> {
        &self.audio
    }

    pub fn audio_engine_mut(&mut self) -> &mut MuxAudioEngine<B> {
        &mut self.audio
    }

    #[must_use]
    pub fn is_audio_disposed(&self) -> bool {
        !self.audio.is_queue_alive() && self.audio.is_effectively_muted()
    }

    #[must_use]
    pub const fn display_audio_enabled(&self) -> bool {
        self.audio.display_audio_enabled()
    }

    pub fn set_display_audio_enabled(&mut self, enabled: bool) {
        self.audio.set_display_audio_enabled(enabled);
        self.shell.settings_mut().set_display_audio(enabled);
    }

    /// Captures all writable generic Settings values for `owod` `config.set` persistence.
    #[must_use]
    pub fn persisted_settings_state(&self) -> BTreeMap<String, Value> {
        self.shell.settings().snapshot_writable_values()
    }

    /// Captures the current display settings for `owod` global `config.set` persistence.
    #[must_use]
    pub fn persisted_display_state(&self) -> PersistedDisplayState {
        PersistedDisplayState {
            mode: if self.shell.buddy_installed() {
                self.display_mode()
            } else {
                self.config_display_mode
            }
            .as_str()
            .to_owned(),
            palette: self.shell.boring_palette_id().to_owned(),
            biome: self.shell.fun_biome_id().to_owned(),
            audio: self.audio.display_audio_enabled(),
            reduce_motion: self.shell.reduce_motion(),
            mux_buddy_gear: self.shell.mux_buddy_gear(),
            mux_left_option_as_alt: self.shell.left_option_as_alt(),
            mux_right_option_as_alt: self.shell.right_option_as_alt(),
            mux_font_family: self.shell.terminal_font_family(),
            mux_font_size_tenths: (self.shell.terminal_font_size() * 10.0).round() as u32,
            buddy_roaming: self.shell.buddy_roaming(),
            buddy_enabled: self.shell.buddy_enabled(),
            buddy_brain: self.shell.buddy_brain().to_owned(),
            helper_agent: self.shell.helper_brain_selection().as_str().to_owned(),
        }
    }

    /// Captures the current workspace layout for `owod` `"mux.workspace"` persistence.
    #[must_use]
    pub fn persisted_workspace_state(&self) -> PersistedMuxWorkspace {
        self.shell.persisted_workspace_state()
    }

    /// Captures the default selection and the editable PTY catalog for Control.
    #[must_use]
    pub fn persisted_session_presets_state(&self) -> PersistedSessionPresetsState {
        PersistedSessionPresetsState {
            default_session_preset: self.shell.effective_default_session_preset().to_owned(),
            session_presets: self.shell.custom_session_presets().to_vec(),
        }
    }

    /// Removes PTY tracking state for a closed session so stale IDs are never reused.
    pub fn remove_closed_pty_mapping(&mut self, ui_session_id: &str, pty_session_id: &str) {
        self.pty_id_by_session.remove(ui_session_id);
        self.pty_id_by_session.remove(pty_session_id);
        self.session_activity.remove(ui_session_id);
        self.session_activity.remove(pty_session_id);
        self.pending_replay_bytes.remove(ui_session_id);
        self.pending_replay_bytes.remove(pty_session_id);
        if self.last_ptyd_usage_session.as_deref() == Some(ui_session_id)
            || self.last_ptyd_usage_session.as_deref() == Some(pty_session_id)
        {
            self.last_ptyd_usage_session = None;
        }
        if self.live_pty_session_id.as_deref() == Some(pty_session_id)
            || self.live_pty_session_id.as_deref() == Some(ui_session_id)
        {
            let active_ui = self.shell.left_rail().active_session_id().to_owned();
            self.live_pty_session_id = self.pty_id_by_session.get(&active_ui).cloned();
        }
    }

    #[must_use]
    pub const fn bridge(&self) -> &WiredHabitatSlotBridge {
        &self.bridge
    }

    #[must_use]
    pub fn is_shm_attached(&self) -> bool {
        self.bridge.is_shm_attached()
    }

    #[must_use]
    pub const fn minigame_active(&self) -> bool {
        self.minigame_active
    }

    #[must_use]
    pub const fn pacer(&self) -> &FramePacer {
        &self.pacer
    }

    pub const fn pacer_mut(&mut self) -> &mut FramePacer {
        &mut self.pacer
    }

    #[must_use]
    pub const fn shell(&self) -> &BoringShell {
        &self.shell
    }

    pub fn shell_mut(&mut self) -> &mut BoringShell {
        &mut self.shell
    }

    /// Current runtime clock timestamp in milliseconds (same epoch used by input injection).
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    #[must_use]
    pub fn live_pty_session_id(&self) -> Option<&str> {
        let active_ui = self.shell.left_rail().active_session_id();
        if active_ui.is_empty() && self.shell.left_rail().sessions().is_empty() {
            return None;
        }
        self.pty_id_by_session
            .get(active_ui)
            .map(String::as_str)
            .or(self.live_pty_session_id.as_deref())
    }

    #[must_use]
    pub const fn pty_idle_timeout_ms(&self) -> u64 {
        self.pty_idle_timeout_ms
    }

    pub fn set_pty_idle_timeout_ms(&mut self, timeout_ms: u64) {
        self.pty_idle_timeout_ms = timeout_ms;
    }

    #[must_use]
    pub const fn pty_prompt_settle_ms(&self) -> u64 {
        self.pty_prompt_settle_ms
    }

    pub fn set_pty_prompt_settle_ms(&mut self, settle_ms: u64) {
        self.pty_prompt_settle_ms = settle_ms;
    }

    #[must_use]
    pub fn pty_id_for_session(&self, ui_session_id: &str) -> Option<&str> {
        self.pty_id_by_session
            .get(ui_session_id)
            .map(String::as_str)
    }

    pub fn attach_live_pty(
        &mut self,
        session_id: String,
        stream: UnixStream,
    ) -> Result<(), RenderError> {
        let active_ui = self.shell.left_rail().active_session_id().to_owned();
        self.attach_live_pty_for_session(&active_ui, session_id, stream)
    }

    pub fn attach_live_pty_for_session(
        &mut self,
        ui_session_id: &str,
        pty_session_id: String,
        mut stream: UnixStream,
    ) -> Result<(), RenderError> {
        let initial_replay = drain_initial_replay_bytes(&mut stream, Duration::ZERO);
        let _ = self.attach_live_pty_for_session_with_replay(
            ui_session_id,
            pty_session_id,
            stream,
            initial_replay,
        )?;
        Ok(())
    }

    /// Attaches a live `pty-framed.<session_id>` `socketpair` stream using `#345`'s 16-byte `OWOR`
    /// v1 replay-boundary header so the exact historical snapshot feeds through `FeedMode::Replay`
    /// (even across split reads) and live bytes immediately resume `FeedMode::Live`.
    pub(crate) fn attach_live_pty_for_session_framed(
        &mut self,
        ui_session_id: &str,
        pty_session_id: String,
        stream: UnixStream,
        initial_bytes: Vec<u8>,
    ) -> Result<bool, RenderError> {
        self.attach_live_pty_for_session_inner(
            ui_session_id,
            pty_session_id,
            stream,
            initial_bytes,
            true,
        )
    }

    /// Attaches a live PTY `socketpair` stream and feeds any pre-drained initial scrollback bytes
    /// silently through `feed_replay_bytes` (`#334`) so historical queries/OSC-52 never fire into
    /// the live PTY or overwrite the clipboard. Returns `Ok(false)` when dropped as stale.
    pub(crate) fn attach_live_pty_for_session_with_replay(
        &mut self,
        ui_session_id: &str,
        pty_session_id: String,
        stream: UnixStream,
        replay_bytes: Vec<u8>,
    ) -> Result<bool, RenderError> {
        self.attach_live_pty_for_session_inner(
            ui_session_id,
            pty_session_id,
            stream,
            replay_bytes,
            false,
        )
    }

    fn attach_live_pty_for_session_inner(
        &mut self,
        ui_session_id: &str,
        pty_session_id: String,
        stream: UnixStream,
        initial_bytes: Vec<u8>,
        framed: bool,
    ) -> Result<bool, RenderError> {
        let key = if ui_session_id.is_empty() {
            pty_session_id.clone()
        } else {
            ui_session_id.to_owned()
        };
        // Drop stale in-flight `stream.open` attachments if the session was closed while opening.
        if self.shell.is_live_workspace()
            && !self.shell.left_rail().sessions().iter().any(|s| s.id == key)
        {
            drop(stream);
            return Ok(false);
        }
        let decoder = if framed {
            ReplayFrameDecoder::new_framed()
        } else {
            ReplayFrameDecoder::Live
        };
        let is_pooled = self.shell.pty_worker_pool().is_some();
        let atomic_initial = if framed || is_pooled {
            initial_bytes.as_slice()
        } else {
            &[]
        };
        let initial_is_raw_replay = !framed && is_pooled;
        self.shell
            .attach_pty_stream_for_session_inner(
                &key,
                stream,
                decoder,
                atomic_initial,
                initial_is_raw_replay,
            )
            .map_err(|err| RenderError::CommandExecution(err.to_string()))?;
        if !initial_bytes.is_empty() {
            if framed || is_pooled {
                self.pending_replay_bytes.remove(&key);
            } else if self.shell.terminal().session_id() == key || key.is_empty() {
                self.shell.terminal_mut().feed_replay_bytes(&initial_bytes);
                self.pending_replay_bytes.remove(&key);
            } else {
                self.pending_replay_bytes.insert(key.clone(), initial_bytes);
            }
            self.pending_terminal_dirty = true;
            self.pending_session_status_dirty = true;
            let _ = self.shell.sync_terminal_titles();
        } else if framed {
            self.pending_replay_bytes.remove(&key);
        }
        self.pty_id_by_session
            .insert(key.clone(), pty_session_id.clone());
        self.live_pty_session_id = Some(pty_session_id);
        self.finalize_pty_attach_activity(key);
        Ok(true)
    }

    fn finalize_pty_attach_activity(&mut self, key: String) {
        let now_ms = self.clock.now_ms();
        let agent_type = self
            .shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == key)
            .map(|s| s.agent_type.clone())
            .unwrap_or_default();
        let (bell_count, screen_gen, activity_signal, parsed_ctx, screen_quota) =
            self.shell.terminal_for_session(&key).map_or(
                (0, 0, AgentActivitySignal::Neutral, None, None),
                |t| {
                    let snap =
                        inspect_screen_telemetry(&agent_type, t.screen(), current_unix_ms(), false);
                    (
                        t.screen().bell_count(),
                        t.screen().generation(),
                        snap.signal,
                        snap.ctx_pct,
                        snap.quota,
                    )
                },
            );
        if let Some(pct) = parsed_ctx {
            if !self.shell.has_explicit_session_telemetry(&key) {
                let _ = self.shell.set_session_ctx_pct(&key, pct);
            }
        }
        if let Some(q) = screen_quota {
            let _ = self.shell.set_provider_quota(q, false);
        }
        let (explicit_vt_status, vt_meta) = self
            .shell
            .terminal_for_session(&key)
            .map_or((None, SessionVtTelemetry::default()), |t| {
                vt_telemetry_from_screen(t.screen())
            });
        let _ = self.shell.set_session_vt_telemetry(&key, vt_meta);
        self.session_activity.insert(
            key,
            SessionPtyActivity {
                last_output_ms: now_ms,
                last_bell_count: bell_count,
                last_screen_generation: screen_gen,
                last_telemetry_scan_ms: None,
                telemetry_scan_dirty: false,
                ever_attached: true,
                needs_attention: false,
                pty_error: false,
                activity_signal,
                explicit_vt_status,
                layer_a_ctx_ms: parsed_ctx.map(|_| now_ms),
                last_emitted_status: None,
                last_output_reaction_ms: None,
                last_output_reaction_hash: None,
            },
        );
        let _ = self.sync_live_session_statuses(0);
        self.apply_ptyd_link_states();
        self.pty_attachment_epoch = self.pty_attachment_epoch.wrapping_add(1);
        self.pending_terminal_dirty = true;
        self.pending_session_status_dirty = true;
        self.notify_host_wake();
    }

    /// Recomputes live per-session PTY statuses (`Running`/`Idle`/`NeedsAttention`/`Error`)
    /// and live parsed `ctx_pct` telemetry from visible terminal lines, activity timestamps,
    /// anti-flicker hysteresis, unfocused BEL (`0x07`), focus changes, and link/disconnect state.
    /// Returns `true` if any session's rendered status, link state, or `ctx_pct` changed.
    fn sync_live_session_statuses(&mut self, polled_bytes: usize) -> bool {
        self.sync_live_session_statuses_split(polled_bytes, 0)
    }

    fn sync_live_session_statuses_split(
        &mut self,
        active_polled_bytes: usize,
        bg_polled_bytes: usize,
    ) -> bool {
        let polled_bytes = active_polled_bytes.saturating_add(bg_polled_bytes);
        let now_ms = self.clock.now_ms();
        let active_id = self.shell.left_rail().active_session_id().to_owned();
        let session_switched = self.last_status_active_session_id != active_id;
        if session_switched {
            self.last_status_active_session_id = active_id.clone();
        }
        let sessions: Vec<(String, bool, String)> = self
            .shell
            .left_rail()
            .sessions()
            .iter()
            .map(|s| (s.id.clone(), s.is_disconnected(), s.agent_type.clone()))
            .collect();

        self.session_activity
            .retain(|sid, _| sessions.iter().any(|(id, _, _)| id == sid));

        let mut any_output_attributed = false;
        let mut attached_tracked: Vec<String> = Vec::new();
        let mut ctx_updates: Vec<(String, u8)> = Vec::new();
        let mut vt_meta_updates: Vec<(String, SessionVtTelemetry)> = Vec::new();
        let mut quota_updates: Vec<ProviderQuotaReading> = Vec::new();
        let mut output_reactions: Vec<(String, &'static str, String)> = Vec::new();
        let wall_unix_ms = current_unix_ms();

        for (sid, item_disconnected, agent_type) in &sessions {
            let term = self.shell.terminal_for_session(sid);
            let has_explicit_tele = self.shell.has_explicit_session_telemetry(sid);
            if !self.session_activity.contains_key(sid) {
                let should_track = term.is_some_and(|t| {
                    t.is_attached() || t.link_state() == SessionLinkState::Disconnected
                });
                if should_track {
                    let (
                        bell_count,
                        screen_gen,
                        attached,
                        disconnected,
                        signal,
                        explicit_vt_status,
                        vt_meta,
                        parsed_ctx,
                        parsed_q,
                    ) = term.map_or(
                        (
                            0,
                            0,
                            false,
                            *item_disconnected,
                            AgentActivitySignal::Neutral,
                            None,
                            SessionVtTelemetry::default(),
                            None,
                            None,
                        ),
                        |t| {
                            let snap = inspect_screen_telemetry(
                                agent_type,
                                t.screen(),
                                wall_unix_ms,
                                false,
                            );
                            let (ev_st, ev_meta) = vt_telemetry_from_screen(t.screen());
                            (
                                t.screen().bell_count(),
                                t.screen().generation(),
                                t.is_attached(),
                                t.link_state() == SessionLinkState::Disconnected,
                                snap.signal,
                                ev_st,
                                ev_meta,
                                snap.ctx_pct,
                                snap.quota,
                            )
                        },
                    );
                    if !has_explicit_tele {
                        if let Some(pct) = parsed_ctx {
                            ctx_updates.push((sid.clone(), pct));
                        }
                    }
                    vt_meta_updates.push((sid.clone(), vt_meta));
                    if let Some(q) = parsed_q {
                        quota_updates.push(q);
                    }
                    self.session_activity.insert(
                        sid.clone(),
                        SessionPtyActivity {
                            last_output_ms: now_ms,
                            last_bell_count: bell_count,
                            last_screen_generation: screen_gen,
                            last_telemetry_scan_ms: None,
                            telemetry_scan_dirty: false,
                            ever_attached: attached,
                            needs_attention: false,
                            pty_error: disconnected,
                            activity_signal: signal,
                            explicit_vt_status,
                            layer_a_ctx_ms: parsed_ctx.map(|_| now_ms),
                            last_emitted_status: None,
                            last_output_reaction_ms: None,
                            last_output_reaction_hash: None,
                        },
                    );
                }
            }

            let Some(act) = self.session_activity.get_mut(sid) else {
                continue;
            };

            let (is_attached, disconnected_now) = match term {
                Some(t) => {
                    let attached = t.is_attached();
                    let disc = t.link_state() == SessionLinkState::Disconnected
                        || (act.ever_attached && !attached);
                    (attached, disc)
                }
                None => (false, act.ever_attached || *item_disconnected),
            };

            if is_attached {
                act.ever_attached = true;
                act.pty_error = false;
                attached_tracked.push(sid.clone());
            } else if disconnected_now {
                act.pty_error = true;
                act.needs_attention = false;
            }

            if let Some(t) = term {
                let mut bell_changed = false;
                let bell_count = t.screen().bell_count();
                if bell_count > act.last_bell_count {
                    act.last_bell_count = bell_count;
                    act.last_output_ms = now_ms;
                    any_output_attributed = true;
                    bell_changed = true;
                    act.telemetry_scan_dirty = true;
                    if sid != &active_id && !act.pty_error {
                        act.needs_attention = true;
                    }
                }
                let next_vt_status = vt_screen_status_and_fields(t.screen()).explicit_status;
                let vt_status_changed = next_vt_status != act.explicit_vt_status;
                if vt_status_changed {
                    act.explicit_vt_status = next_vt_status;
                    // Refresh `act.activity_signal` immediately even on `polled_bytes == 0` ticks
                    // (e.g. `OSC 7501;state=clear` observed during state-delta or timer sync).
                    act.telemetry_scan_dirty = true;
                }
                if !vt_telemetry_matches_screen(self.shell.session_vt_telemetry(sid), t.screen()) {
                    let (_, next_vt_meta) = vt_telemetry_from_screen(t.screen());
                    vt_meta_updates.push((sid.clone(), next_vt_meta));
                }

                let mut osc_changed = vt_status_changed;
                if polled_bytes > 0 {
                    let next_gen = t.screen().generation();
                    osc_changed |= t
                        .screen()
                        .osc_agent_signal()
                        .is_some_and(|s| s != act.activity_signal);
                    if next_gen != act.last_screen_generation || osc_changed {
                        act.last_screen_generation = next_gen;
                        act.last_output_ms = now_ms;
                        any_output_attributed = true;
                        act.telemetry_scan_dirty = true;
                    }
                }
                let switched_to_this = session_switched && sid == &active_id;
                if switched_to_this {
                    act.last_screen_generation = t.screen().generation();
                    if !act.telemetry_scan_dirty {
                        act.last_telemetry_scan_ms = None;
                    }
                }
                let immediate = bell_changed || osc_changed || switched_to_this;
                let interval_elapsed = act
                    .last_telemetry_scan_ms
                    .is_none_or(|prev| now_ms.saturating_sub(prev) >= TELEMETRY_SCAN_INTERVAL_MS);
                if act.telemetry_scan_dirty && (immediate || interval_elapsed) {
                    let snap =
                        inspect_screen_telemetry(agent_type, t.screen(), wall_unix_ms, true);
                    act.telemetry_scan_dirty = false;
                    act.last_telemetry_scan_ms = Some(now_ms);
                    act.activity_signal = snap.signal;
                    if !has_explicit_tele {
                        if let Some(pct) = snap.ctx_pct {
                            act.layer_a_ctx_ms = Some(now_ms);
                            ctx_updates.push((sid.clone(), pct));
                        }
                    }
                    if let Some(q) = snap.quota {
                        quota_updates.push(q);
                    }
                    if let Some((topic, summary)) = snap.output_reaction {
                        let cooldown_ok = act.last_output_reaction_ms.is_none_or(|prev| {
                            now_ms.saturating_sub(prev) >= MUX_OUTPUT_REACTION_COOLDOWN_MS
                        });
                        let sig_hash = output_reaction_hash(topic, &summary);
                        let same_sig = act.last_output_reaction_hash == Some(sig_hash);
                        if cooldown_ok && !same_sig {
                            act.last_output_reaction_ms = Some(now_ms);
                            act.last_output_reaction_hash = Some(sig_hash);
                            output_reactions.push((sid.clone(), topic, summary));
                        }
                    }
                }
            }
        }

        // Control-only output (e.g., SGR/cursor no-op) or live updates while scrolled up still
        // count as live PTY activity and refresh active telemetry when scrolled above bottom.
        // Gate fallback attribution strictly on `active_polled_bytes > 0` so hidden-tab
        // control-only bytes never falsely flip an idle active tab to `Running` (#463).
        if active_polled_bytes > 0 && !any_output_attributed {
            let target_sid = if self
                .session_activity
                .get(&active_id)
                .is_some_and(|a| !a.pty_error && attached_tracked.iter().any(|id| id == &active_id))
            {
                Some(active_id.clone())
            } else if attached_tracked.len() == 1 {
                Some(attached_tracked[0].clone())
            } else {
                None
            };
            if let Some(target) = target_sid {
                let can_scan_now = self.session_activity.get(&target).is_some_and(|a| {
                    !a.pty_error
                        && a.last_telemetry_scan_ms
                            .is_none_or(|prev| now_ms.saturating_sub(prev) >= TELEMETRY_SCAN_INTERVAL_MS)
                });
                let target_term = self
                    .shell
                    .terminal_for_session(&target)
                    .filter(|t| t.screen().scroll_offset() > 0);
                let is_scrolled = target_term.is_some();
                let scrolled_update = target_term.filter(|_| can_scan_now).map(|t| {
                    let agent = sessions
                        .iter()
                        .find(|(id, _, _)| id == &target)
                        .map_or("", |(_, _, a)| a.as_str());
                    inspect_screen_telemetry(agent, t.screen(), wall_unix_ms, false)
                });
                    let target_has_explicit = self.shell.has_explicit_session_telemetry(&target);
                    if let Some(act) = self.session_activity.get_mut(&target) {
                        if !act.pty_error {
                            act.last_output_ms = now_ms;
                            if let Some(snap) = scrolled_update {
                                act.last_telemetry_scan_ms = Some(now_ms);
                                act.telemetry_scan_dirty = false;
                                act.activity_signal = snap.signal;
                                if !target_has_explicit {
                                    if let Some(pct) = snap.ctx_pct {
                                        act.layer_a_ctx_ms = Some(now_ms);
                                        ctx_updates.push((target, pct));
                                    }
                                }
                                if let Some(q) = snap.quota {
                                    quota_updates.push(q);
                                }
                            } else if is_scrolled {
                                act.telemetry_scan_dirty = true;
                            }
                        }
                    }
            }
        }

        let mut updates: Vec<(String, SessionStatus, SessionLinkState, bool)> =
            Vec::with_capacity(self.session_activity.len());
        let idle_timeout_ms = self.pty_idle_timeout_ms;
        let prompt_settle_ms = self.pty_prompt_settle_ms;
        let existing_link_states: HashMap<String, SessionLinkState> = self
            .shell
            .left_rail()
            .sessions()
            .iter()
            .map(|s| (s.id.clone(), s.link_state))
            .collect();
        let existing_hosts: HashMap<String, String> = self
            .shell
            .left_rail()
            .sessions()
            .iter()
            .map(|s| (s.id.clone(), s.host.clone()))
            .collect();
        for (sid, act) in &mut self.session_activity {
            if sid == &active_id {
                act.needs_attention = false;
            }
            let quiet_ms = now_ms.saturating_sub(act.last_output_ms);
            let explicit_status = act
                .explicit_vt_status
                .or_else(|| self.shell.session_telemetry(sid).and_then(|t| t.status))
                .and_then(explicit_status_to_session_status);
            let base_status = if act.pty_error {
                SessionStatus::Error
            } else if let Some(st) = explicit_status {
                st
            } else if act.needs_attention
                || act.activity_signal == AgentActivitySignal::NeedsAttention
            {
                SessionStatus::NeedsAttention
            } else if act.activity_signal == AgentActivitySignal::Busy {
                SessionStatus::Running
            } else if act.activity_signal == AgentActivitySignal::IdlePrompt {
                if quiet_ms >= prompt_settle_ms {
                    SessionStatus::Idle
                } else {
                    SessionStatus::Running
                }
            } else if quiet_ms < idle_timeout_ms {
                SessionStatus::Running
            } else {
                SessionStatus::Idle
            };
            let ptyd_link = self
                .ptyd_session_link_states
                .get(sid)
                .copied()
                .or_else(|| {
                    self.ptyd_session_hosts
                        .get(sid)
                        .and_then(|h| self.ptyd_box_link_states.get(h))
                        .copied()
                })
                .or_else(|| {
                    existing_hosts
                        .get(sid)
                        .and_then(|h| self.ptyd_box_link_states.get(h))
                        .copied()
                });
            let (status, link_state, disconnected) = if let Some(ls) = ptyd_link {
                let disc = ls == SessionLinkState::Disconnected;
                let st = if disc {
                    SessionStatus::Error
                } else {
                    base_status
                };
                (st, ls, disc)
            } else if act.pty_error {
                (SessionStatus::Error, SessionLinkState::Disconnected, true)
            } else if existing_link_states.get(sid) == Some(&SessionLinkState::Reconnecting) {
                (base_status, SessionLinkState::Reconnecting, false)
            } else {
                (base_status, SessionLinkState::Connected, false)
            };
            if act.last_emitted_status == Some(SessionStatus::Running)
                && status == SessionStatus::Idle
                && !disconnected
            {
                let cooldown_ok = act.last_output_reaction_ms.is_none_or(|prev| {
                    now_ms.saturating_sub(prev) >= MUX_OUTPUT_REACTION_COOLDOWN_MS
                });
                if cooldown_ok {
                    act.last_output_reaction_ms = Some(now_ms);
                    output_reactions.push((
                        sid.clone(),
                        "mux.output_ok",
                        "command finished".to_owned(),
                    ));
                }
            }
            act.last_emitted_status = Some(status);
            updates.push((sid.clone(), status, link_state, disconnected));
        }

        let mut changed = false;
        for (sid, vt_meta) in vt_meta_updates {
            if self.shell.set_session_vt_telemetry(&sid, vt_meta) {
                changed = true;
            }
        }
        for (sid, pct) in ctx_updates {
            if self.shell.set_session_ctx_pct(&sid, pct) {
                changed = true;
            }
        }
        for q in quota_updates {
            if self.shell.set_provider_quota(q, false) {
                changed = true;
            }
        }
        let rail = self.shell.left_rail_mut();
        for (sid, status, link_state, disconnected) in updates {
            if rail.set_session_live_status(&sid, status, link_state, disconnected) {
                changed = true;
            }
        }
        for (sid, topic, summary) in output_reactions {
            self.shell
                .queue_mux_buddy_event(topic, &summary, Some(&sid), None, now_ms);
            changed = true;
        }
        if changed {
            self.pending_session_status_dirty = true;
        }
        changed
    }

    /// Drains active and hidden-tab terminal state, separating `active_bytes`, `bg_bytes`, and
    /// `status_changed` so background output never wakes 120 Hz `CVDisplayLink` (`#463`).
    pub fn poll_terminal_result(&mut self) -> Result<PollTerminalResult, RenderError> {
        self.host_polls_pty = true;
        let _ = self.sync_active_session_scope();
        let prev_cwd = self.shell.active_session_cwd().to_path_buf();
        let prev_title_rev = self.shell.left_rail().title_revision();
        let bg = std::mem::take(&mut self.pending_background_terminal_bytes);
        let was_attached =
            self.shell.terminal().is_attached() || self.shell.terminal().is_pooled();
        let prev_active_gen = self.shell.terminal().screen().generation();
        match self.shell.poll_terminal_result() {
            Ok(res) => {
                let attach_changed = self.shell.terminal().is_attached() != was_attached;
                if attach_changed {
                    self.pty_attachment_epoch = self.pty_attachment_epoch.wrapping_add(1);
                    self.pending_terminal_dirty = true;
                    self.pending_session_status_dirty = true;
                }
                let cwd_changed = self.shell.active_session_cwd() != prev_cwd;
                if cwd_changed {
                    let active_sid = self.shell.left_rail().active_session_id().to_owned();
                    self.mark_osc7_session(&active_sid);
                    let _ = self.sync_active_session_scope();
                    self.pending_session_status_dirty = true;
                }
                let title_changed = self.shell.left_rail().title_revision() != prev_title_rev;
                if title_changed {
                    self.pending_session_status_dirty = true;
                }
                let statuses_changed =
                    self.sync_live_session_statuses_split(res.active_bytes, res.bg_bytes);
                if res.active_bytes > 0
                    || self.shell.terminal().screen().generation() != prev_active_gen
                {
                    let now_ms = self.clock.now_ms();
                    self.shell.record_pty_output_activity(now_ms);
                }
                Ok(PollTerminalResult {
                    active_bytes: res.active_bytes.saturating_add(bg),
                    bg_bytes: res.bg_bytes,
                    status_changed: res.status_changed
                        || attach_changed
                        || cwd_changed
                        || title_changed
                        || statuses_changed,
                })
            }
            Err(err) => {
                let active_id = self.shell.left_rail().active_session_id().to_owned();
                if self.shell.active_session_cwd() != prev_cwd {
                    self.mark_osc7_session(&active_id);
                }
                if let Some(act) = self.session_activity.get_mut(&active_id) {
                    act.pty_error = true;
                    act.needs_attention = false;
                }
                if self.shell.terminal().is_attached() != was_attached {
                    self.pty_attachment_epoch = self.pty_attachment_epoch.wrapping_add(1);
                    self.pending_terminal_dirty = true;
                } else if bg > 0 {
                    self.pending_terminal_dirty = true;
                }
                self.pending_session_status_dirty = true;
                let _ = self.sync_live_session_statuses(0);
                Err(RenderError::CommandExecution(err.to_string()))
            }
        }
    }

    pub fn poll_active_terminal(&mut self) -> Result<usize, RenderError> {
        self.poll_terminal_result().map(PollTerminalResult::total_bytes)
    }

    /// Syncs hidden pooled tabs during `run_owod_mux_loop`'s 500ms parked status check so
    /// OSC 0/2/7/133/7501/7577 updates propagate onto `left_rail` while the active tab is idle
    /// without waking the host on plain hidden-tab byte output (`#463`).
    pub(crate) fn sync_parked_background_sessions(&mut self) -> bool {
        let prev_title_rev = self.shell.left_rail().title_revision();
        let (bg_bytes, bg_meta_changed) = self.shell.sync_background_pooled_sessions();
        let statuses_changed = self.sync_live_session_statuses_split(0, bg_bytes);
        let title_changed = self.shell.left_rail().title_revision() != prev_title_rev;
        let changed = bg_meta_changed || statuses_changed || title_changed;
        if changed {
            self.pending_session_status_dirty = true;
        }
        changed
    }

    /// Polls the active PTY from the background `owod` loop without stealing `ui.dirty` or
    /// `bytes_read > 0` burst activity from the AppKit render thread.
    pub(crate) fn poll_active_terminal_from_bridge(&mut self) -> Result<usize, RenderError> {
        let _ = self.sync_active_session_scope();
        let prev_cwd = self.shell.active_session_cwd().to_path_buf();
        let prev_title_rev = self.shell.left_rail().title_revision();
        let was_attached =
            self.shell.terminal().is_attached() || self.shell.terminal().is_pooled();
        let prev_generation = self.shell.terminal().screen().generation();
        match self.shell.poll_terminal_result() {
            Ok(res) => {
                let attach_changed = self.shell.terminal().is_attached() != was_attached;
                if attach_changed {
                    self.pty_attachment_epoch = self.pty_attachment_epoch.wrapping_add(1);
                }
                let cwd_changed = self.shell.active_session_cwd() != prev_cwd;
                if cwd_changed {
                    let active_sid = self.shell.left_rail().active_session_id().to_owned();
                    self.mark_osc7_session(&active_sid);
                    let _ = self.sync_active_session_scope();
                }
                let title_changed = self.shell.left_rail().title_revision() != prev_title_rev;
                let statuses_changed =
                    self.sync_live_session_statuses_split(res.active_bytes, res.bg_bytes);
                let active_changed = res.active_bytes > 0
                    || attach_changed
                    || self.shell.terminal().screen().generation() != prev_generation;
                let meta_changed =
                    res.status_changed || cwd_changed || title_changed || statuses_changed;
                if res.active_bytes > 0 {
                    self.pending_background_terminal_bytes = self
                        .pending_background_terminal_bytes
                        .saturating_add(res.active_bytes);
                }
                if active_changed {
                    self.pending_terminal_dirty = true;
                }
                if active_changed || meta_changed {
                    self.pending_session_status_dirty = true;
                    if !self.pacer.is_occluded() {
                        self.notify_host_wake();
                    }
                }
                Ok(res.total_bytes())
            }
            Err(err) => {
                if self.shell.active_session_cwd() != prev_cwd {
                    let active_sid = self.shell.left_rail().active_session_id().to_owned();
                    self.mark_osc7_session(&active_sid);
                }
                let active_id = self.shell.left_rail().active_session_id().to_owned();
                if let Some(act) = self.session_activity.get_mut(&active_id) {
                    act.pty_error = true;
                    act.needs_attention = false;
                }
                if self.shell.terminal().is_attached() != was_attached {
                    self.pty_attachment_epoch = self.pty_attachment_epoch.wrapping_add(1);
                }
                self.pending_terminal_dirty = true;
                self.pending_session_status_dirty = true;
                if !self.pacer.is_occluded() {
                    self.notify_host_wake();
                }
                let _ = self.sync_live_session_statuses(0);
                Err(RenderError::CommandExecution(err.to_string()))
            }
        }
    }

    #[must_use]
    pub const fn hub_connection_state(&self) -> HubConnectionState {
        self.hub_connection_state
    }

    #[must_use]
    pub fn hub_status_message(&self) -> Option<&str> {
        self.hub_status_message.as_deref()
    }

    #[must_use]
    pub fn is_session_control_connected(&self) -> bool {
        matches!(
            self.shell.session_control,
            crate::shell::SessionControl::Connected(_)
        )
    }

    /// Requests a session switch through `SessionControl`, returning a clear user-visible error
    /// immediately (never hanging) when `owod` is disconnected or reconnecting.
    pub fn request_session_switch(&mut self, session_id: &str) -> Result<(), String> {
        match &self.shell.session_control {
            crate::shell::SessionControl::Fixture => {
                if self.shell.select_session(session_id) {
                    let _ = self.sync_active_session_scope();
                    let _ = self.sync_live_session_statuses(0);
                    Ok(())
                } else {
                    Err("Unknown Mux session".to_owned())
                }
            }
            crate::shell::SessionControl::Connected(sender) => sender
                .try_send((
                    Instant::now(),
                    crate::shell::SessionIntent::Select(session_id.to_owned()),
                ))
                .map_err(|_| {
                    "OwO Control is busy or reconnecting; session switch could not be dispatched."
                        .to_owned()
                }),
            crate::shell::SessionControl::Offline | crate::shell::SessionControl::AutoRepeat => {
                Err(self
                    .hub_status_message
                    .clone()
                    .unwrap_or_else(|| RECONNECTING_TO_OWO_MSG.to_owned()))
            }
        }
    }

    /// Marks the `owod` hub connection healthy and clears any reconnecting banner/notice.
    pub fn set_hub_connected(&mut self) {
        self.hub_connection_state = HubConnectionState::Connected;
        self.hub_status_message = None;
        let status_changed = self.shell.set_terminal_hub_connected(true)
            | self.shell.set_terminal_ptyd_error(None);
        if self.shell.is_live_workspace() {
            let mut tele = *self.shell.telemetry();
            if tele.link_offline {
                tele.link_offline = false;
                self.shell.set_telemetry(tele);
            }
            let active_id = self.shell.left_rail().active_session_id().to_owned();
            if !active_id.is_empty()
                && self.shell.terminal().link_state() == SessionLinkState::Reconnecting
                && self.ptyd_session_link_states.get(&active_id).copied()
                    != Some(SessionLinkState::Reconnecting)
            {
                let _ = self
                    .shell
                    .apply_session_link_state(&active_id, SessionLinkState::Connected);
            }
            self.apply_ptyd_link_states();
        }
        self.pending_session_status_dirty = true;
        if status_changed {
            self.notify_host_wake();
        }
    }

    /// Transitions `SessionControl` to disconnected (`Offline`) and surfaces a visible
    /// `"Reconnecting to OwO…"` status in UI and `mux.status` state.
    pub fn set_hub_reconnecting(&mut self, message: impl Into<String>) {
        self.shell.require_selection_control();
        self.hub_connection_state = HubConnectionState::Reconnecting;
        self.hub_status_message = Some(message.into());
        let status_changed = self.shell.set_terminal_hub_connected(false)
            | self.shell.set_terminal_ptyd_available(false);
        for row in &mut self.shell.monitor_wire_mut().snapshot_mut().daemons {
            if row.name == "owod" {
                row.online = false;
                row.cpu_pct = 0.0;
                row.mem_mb = 0;
            }
        }
        if self.shell.is_live_workspace() {
            let mut tele = *self.shell.telemetry();
            tele.link_offline = true;
            self.shell.set_telemetry(tele);
            let active_id = self.shell.left_rail().active_session_id().to_owned();
            if !active_id.is_empty() {
                let _ = self
                    .shell
                    .apply_session_link_state(&active_id, SessionLinkState::Reconnecting);
            }
        }
        self.pending_session_status_dirty = true;
        if status_changed {
            self.notify_host_wake();
        }
    }

    /// Marks the `owod` hub connection permanently halted on a host-security violation.
    pub fn set_hub_security_halted(&mut self, message: impl Into<String>) {
        self.shell.require_selection_control();
        self.hub_connection_state = HubConnectionState::SecurityHalted;
        self.hub_status_message = Some(message.into());
        let status_changed = self.shell.set_terminal_hub_connected(false)
            | self.shell.set_terminal_ptyd_available(false);
        self.pending_session_status_dirty = true;
        if status_changed {
            self.notify_host_wake();
        }
    }

    /// Updates whether the `ptyd` service is currently advertised/online on `owod`.
    pub fn set_ptyd_available(&mut self, available: bool) {
        if self.shell.set_terminal_ptyd_available(available) {
            self.pending_session_status_dirty = true;
            self.notify_host_wake();
        }
    }

    #[must_use]
    pub fn last_ptyd_error(&self) -> Option<&str> {
        self.shell
            .terminal_bootstrap_status()
            .last_ptyd_error
            .as_deref()
    }

    /// Records or clears the latest `owo-ptyd` bootstrap/attach error for empty-terminal status.
    pub fn set_last_ptyd_error(&mut self, err: Option<String>) {
        if self.shell.set_terminal_ptyd_error(err) {
            self.pending_session_status_dirty = true;
            self.notify_host_wake();
        }
    }

    #[must_use]
    pub fn last_shm_error(&self) -> Option<&str> {
        self.last_shm_error.as_deref()
    }

    pub fn set_last_shm_error(&mut self, err: Option<String>) {
        if self.last_shm_error != err {
            self.last_shm_error = err;
            self.pending_session_status_dirty = true;
        }
    }

    /// Queues a `ptyd.box_wake` RPC to fire on the next hub loop tick (e.g. after macOS sleep/wake).
    pub fn request_box_wake(&mut self) {
        self.pending_box_wake = true;
        self.pending_session_status_dirty = true;
    }

    /// Drains any pending macOS wake -> `ptyd.box_wake` trigger only when `ready` (`ptyd_seen`),
    /// preserving the request across reconnects until `owo-ptyd` is available.
    pub fn take_box_wake_requested_if(&mut self, ready: bool) -> bool {
        if !ready {
            return false;
        }
        std::mem::take(&mut self.pending_box_wake)
    }

    pub fn write_active_terminal(&mut self, bytes: &[u8]) -> Result<usize, RenderError> {
        match self.shell.send_terminal_input(bytes) {
            Ok(written) => Ok(written),
            Err(err) => {
                if matches!(err, TerminalError::Io(_)) {
                    let active_id = self.shell.left_rail().active_session_id().to_owned();
                    if let Some(act) = self.session_activity.get_mut(&active_id) {
                        act.pty_error = true;
                        act.needs_attention = false;
                    }
                    let _ = self.sync_live_session_statuses(0);
                }
                Err(RenderError::CommandExecution(err.to_string()))
            }
        }
    }

    pub fn resize_active_terminal(&mut self, cols: u16, rows: u16) -> Result<(), RenderError> {
        let _ = self
            .shell
            .resize_active_terminal(cols, rows)
            .map_err(|err| RenderError::CommandExecution(err.to_string()))?;
        Ok(())
    }

    /// Feeds a live `owod` `log.record` notification (including `metric.*` spans) into the Wire Inspector.
    pub fn ingest_log_record(&mut self, record: &Map<String, Value>) {
        let now_ms = self.clock.now_ms();
        self.shell
            .monitor_wire_mut()
            .ingest_log_record_at(record, now_ms);
    }

    pub fn attach_shm_fd(&mut self, fd: &OwnedFd) -> Result<(), RenderError> {
        self.bridge
            .attach_shm_fd(fd)
            .map_err(|e| RenderError::CommandExecution(e.to_string()))?;
        if self.shell.is_live_workspace() {
            self.shell.monitor_wire_mut().set_live_shm_attached(true);
        }
        Ok(())
    }

    pub fn detach_shm(&mut self) {
        self.bridge.detach_shm();
        self.last_synced_skin_key = None;
        if self.shell.is_live_workspace() {
            self.shell.monitor_wire_mut().set_live_shm_attached(false);
        }
    }

    #[must_use]
    pub fn is_print_shm_attached(&self) -> bool {
        self.print_shm_receiver.is_attached()
    }

    const fn print_shm_stream_id(&self) -> Option<u32> {
        self.print_shm_stream_id
    }

    fn print_shm_device_id(&self) -> Option<&str> {
        self.print_shm_device_id.as_deref()
    }

    const fn print_shm_retry_after(&self) -> Option<Instant> {
        self.print_shm_retry_after
    }

    fn reset_print_shm_backoff(&mut self) {
        self.print_shm_backoff.on_handshake_complete();
        self.print_shm_retry_after = None;
    }

    fn set_last_print_shm_error(&mut self, err: Option<String>) {
        if self.last_print_shm_error != err {
            self.last_print_shm_error = err;
            self.pending_session_status_dirty = true;
        }
    }

    fn record_print_shm_failure(&mut self, err: String) {
        let delay = self.print_shm_backoff.on_failure();
        self.print_shm_retry_after = Some(Instant::now() + delay);
        self.last_print_shm_error = Some(err);
        self.pending_session_status_dirty = true;
    }

    pub fn attach_print_shm_fd(
        &mut self,
        fd: &OwnedFd,
        stream_id: u32,
        device_id: impl Into<String>,
    ) -> Result<Option<u32>, RenderError> {
        self.print_shm_receiver
            .attach_shm_fd(fd)
            .map_err(|e| RenderError::CommandExecution(e.to_string()))?;
        let device_id = device_id.into();
        if let Some(prev_dev) = self.print_shm_device_id.as_deref() {
            if prev_dev != device_id {
                if let Some(prev_view) = self.shell.print_views.get_mut(prev_dev) {
                    prev_view.camera_frame = None;
                }
            }
        }
        let replaced = self
            .print_shm_stream_id
            .replace(stream_id)
            .filter(|&old| old != stream_id);
        self.print_shm_device_id = Some(device_id);
        self.pending_session_status_dirty = true;
        let _ = self.poll_print_shm();
        Ok(replaced)
    }

    pub fn detach_print_shm(&mut self) -> Option<u32> {
        self.print_shm_receiver.detach();
        if let Some(dev_id) = self.print_shm_device_id.take() {
            if let Some(view) = self.shell.print_views.get_mut(&dev_id) {
                if view.camera_frame.take().is_some() {
                    self.pending_session_status_dirty = true;
                }
            }
        }
        self.print_shm_stream_id.take()
    }

    fn take_pending_print_shm_closes(&mut self) -> Vec<(u32, &'static str)> {
        std::mem::take(&mut self.pending_print_shm_closes)
    }

    /// Polls the attached `print_camera` `ShmRegion` seqlock and updates
    /// `print_views[device_id].camera_frame`. Backoff resets only on a valid decoded `OWOR`
    /// frame so persistent malformed streams escalate backoff; malformed payloads fail closed
    /// by detaching, clearing `camera_frame` back to `CAMERA_OFFLINE_PLACEHOLDER`, and queuing
    /// `stream.close`.
    pub fn poll_print_shm(&mut self) -> bool {
        if !self.print_shm_receiver.is_attached() {
            return false;
        }
        match self.print_shm_receiver.poll_frame_status() {
            crate::print_view::PrintShmPoll::Unchanged => false,
            crate::print_view::PrintShmPoll::Frame(frame) => {
                self.reset_print_shm_backoff();
                self.set_last_print_shm_error(None);
                let Some(dev_id) = self.print_shm_device_id.as_deref() else {
                    return false;
                };
                if let Some(view) = self.shell.print_views.get_mut(dev_id) {
                    view.camera_frame = Some(frame);
                    self.pending_session_status_dirty = true;
                    true
                } else {
                    false
                }
            }
            crate::print_view::PrintShmPoll::Malformed => {
                self.corrupt_print_shm_frames = self.corrupt_print_shm_frames.saturating_add(1);
                if let Some(sid) = self.detach_print_shm() {
                    self.pending_print_shm_closes
                        .push((sid, "malformed_owor_frame"));
                }
                self.record_print_shm_failure(
                    "malformed OWOR camera frame; detaching print SHM with backoff".to_owned(),
                );
                true
            }
        }
    }

    pub fn notify_pack_rev(&mut self, pack_rev: u64) {
        if self.last_loaded_pack_rev == Some(pack_rev) {
            return;
        }
        self.shell.notify_pack_rev(pack_rev);
        if let Some(ref home) = self.owo_home {
            self.bridge.set_owo_home(home.clone());
        }
        let _ = self.reload_runtime_packs();
        if self.owo_home.is_some() && self.shell.buddy_installed() {
            self.last_loaded_pack_rev = Some(pack_rev);
        }
        self.refresh_buddy_sheet_if_fun();
    }

    pub fn set_buddy_installed(&mut self, installed: bool) {
        let was_installed = self.shell.buddy_installed();
        self.shell.set_buddy_installed(installed);
        if !installed {
            self.skin = MuxSkin::boring_default();
            self.custom_skin_override = false;
            self.last_synced_skin_key = None;
            self.last_loaded_pack_rev = None;
            self.last_loaded_pack_index_blake3 = None;
            self.loaded_buddy_sheet = None;
            self.audio.set_display_mode(DisplayMode::Boring);
            self.bridge.detach_shm();
        } else if !was_installed {
            self.last_loaded_pack_rev = None;
            self.last_loaded_pack_index_blake3 = None;
            let _ = self.reload_runtime_packs();
            if self.config_display_mode == DisplayMode::Fun {
                let now = self.clock.now_ms();
                self.apply_requested_display_mode(DisplayMode::Fun, now);
            }
        }
    }

    /// Applies a `display.mode` request from `owod` config. The shell renders fail-closed Boring
    /// until `owo-buddyd` connects; `config_display_mode` keeps the request so Mux neither
    /// persists Boring over it nor forgets it when the buddy arrives.
    fn apply_requested_display_mode(&mut self, requested: DisplayMode, now: u64) {
        self.config_display_mode = requested;
        let effective = self.shell.set_display_mode_recorded(requested, now);
        self.audio.set_display_mode(effective);
        self.custom_skin_override = false;
        self.last_synced_skin_key = None;
        if effective == DisplayMode::Boring {
            self.skin = MuxSkin::boring_default();
            self.skin_fallback_notice = None;
            self.refresh_buddy_sheet_if_fun();
        } else {
            let palette_id = self.shell.palette_id().to_owned();
            self.skin = MuxSkin::from_registry(
                self.shell.palette_registry(),
                effective,
                &palette_id,
                &palette_id,
                self.shell.buddy_installed(),
            );
            if self.shell.buddy_enabled() {
                let _ = self.bridge.seed_fun_ambient_if_idle();
            }
            self.refresh_buddy_sheet_if_fun();
        }
    }

    pub fn set_buddy_enabled(&mut self, enabled: bool) {
        self.shell.set_buddy_enabled(enabled);
        if !enabled {
            self.bridge.detach_shm();
            if self.shell.is_live_workspace() {
                self.shell.monitor_wire_mut().set_live_shm_attached(false);
            }
            self.loaded_buddy_sheet = None;
        } else if self.shell.effective_display_mode() == DisplayMode::Fun {
            let _ = self.bridge.seed_fun_ambient_if_idle();
            self.refresh_buddy_sheet_if_fun();
        }
    }

    fn refresh_buddy_sheet_if_fun(&mut self) {
        if self.shell.effective_display_mode() == DisplayMode::Fun && self.shell.buddy_enabled() {
            let buddy_id = self.bridge.active_buddy_id();
            let rev = self.bridge.pack_rev();
            if let Some((ref cached_id, cached_rev, loaded_ok)) = self.loaded_buddy_sheet {
                if cached_id == &buddy_id
                    && cached_rev == rev
                    && (!loaded_ok || self.shell.buddy_sheet().is_some())
                {
                    return;
                }
            }
            let loaded = if self.owo_home.is_some() {
                load_buddy_sprite_sheet(self.owo_home.as_deref(), &buddy_id, rev).ok()
            } else {
                self.shell.buddy_catalog().sheet_for_id(&buddy_id)
            };
            match loaded {
                Some(sheet) => {
                    self.shell.set_buddy_sheet(Some(sheet));
                    self.loaded_buddy_sheet = Some((buddy_id, rev, true));
                }
                None => {
                    self.shell.set_buddy_sheet(None);
                    self.loaded_buddy_sheet = Some((buddy_id, rev, false));
                }
            }
        } else if self.loaded_buddy_sheet.is_some() || self.shell.buddy_sheet().is_some() {
            self.loaded_buddy_sheet = None;
            self.shell.set_buddy_sheet(None);
        }
    }

    fn sync_skin_from_shell(&mut self) {
        let settings_audio = self.shell.settings().display_audio();
        if self.audio.display_audio_enabled() != settings_audio {
            self.audio.set_display_audio_enabled(settings_audio);
        }
        let mode = self.shell.effective_display_mode();
        let palette_id = self.shell.palette_id();
        let buddy_installed = self.shell.buddy_installed();
        let buddy_enabled = self.shell.buddy_enabled();
        let reduce_motion = self.shell.reduce_motion();
        if let Some(ref last) = self.last_synced_skin_key {
            if last.mode == mode
                && last.palette_id == palette_id
                && last.buddy_installed == buddy_installed
                && last.buddy_enabled == buddy_enabled
                && last.reduce_motion == reduce_motion
            {
                return;
            }
        }
        let pid = palette_id.to_owned();
        let next_key = SyncedSkinKey {
            mode,
            palette_id: pid.clone(),
            buddy_installed,
            buddy_enabled,
            reduce_motion,
        };
        #[cfg(test)]
        {
            self.skin_sync_count = self.skin_sync_count.saturating_add(1);
        }
        self.audio.set_display_mode(mode);
        self.pacer.set_reduce_motion(reduce_motion);
        if self.custom_skin_override {
            self.last_synced_skin_key = Some(next_key);
            return;
        }
        if mode == DisplayMode::Boring {
            self.skin = MuxSkin::from_registry(
                self.shell.palette_registry(),
                DisplayMode::Boring,
                &pid,
                DEFAULT_FUN_BIOME,
                buddy_installed,
            );
            self.refresh_buddy_sheet_if_fun();
        } else {
            self.skin = MuxSkin::from_registry(
                self.shell.palette_registry(),
                DisplayMode::Fun,
                DEFAULT_BORING_PALETTE,
                &pid,
                buddy_installed,
            );
            if buddy_enabled {
                let _ = self.bridge.seed_fun_ambient_if_idle();
            }
            self.refresh_buddy_sheet_if_fun();
        }
        self.host
            .set_display(self.skin.active_id(), mode, buddy_installed);
        self.last_synced_skin_key = Some(next_key);
    }

    /// Starts the non-blocking background [`LiveDataPoller`] thread for live host metrics and
    /// local agent telemetry. Owner services supply artifacts, auth, and tickets via `owod`.
    pub fn start_live_poller(&mut self) {
        if self.live_poller.is_none() {
            let cwd = self.shell.active_session_cwd().to_path_buf();
            let active_sid = self.shell.left_rail().active_session_id().to_owned();
            let poller = LiveDataPoller::spawn_with_owo_home(cwd.clone(), self.owo_home.clone());
            poller.set_artifacts_dir(self.artifacts_dir.clone());
            poller.set_tcc_dr_stable(self.tcc_gate.dr_stable());
            if !self.auth_permissions_local.is_empty() {
                poller.sync_tcc_from_permissions(&self.auth_permissions_local);
            }
            poller.set_single_owner_online(self.authd_online, false);
            poller.set_active_workspace(active_sid, cwd);
            if !self.ptyd_session_targets.is_empty() {
                poller.set_session_targets(self.ptyd_session_targets.clone());
            }
            self.live_poller = Some(poller);
        }
    }

    /// Starts (or replaces) the background [`LiveDataPoller`] with an explicit metrics probe (tests).
    pub fn start_live_poller_with_metrics_probe(&mut self, sample_metrics: MetricsProbe) {
        self.live_poller = Some(LiveDataPoller::spawn_with_metrics_probe(sample_metrics));
    }

    /// Bind terminal activation to the window's own Control hub. Headless by default.
    pub fn set_link_opener(&mut self, socket: PathBuf, opener: LinkOpener) {
        self.links = Some((socket, opener));
    }

    /// Run the returned one-shot client off the AppKit thread and outside the runtime lock.
    pub fn take_link_request(&mut self) -> Option<LinkRequest> {
        let link = self.shell.take_link_activation()?;
        let socket = self.links.as_ref()?.0.clone();
        Some(Box::new(move || {
            let mut client = connect_config_client(&socket, "mux-link")?;
            let params = json!({"service_id":"mux","action":"open_link","arguments":{
                "row":link.row,"column":link.col,"session":link.session,"expected":link.text
            },"timeout_ms":500});
            let Value::Object(params) = params else {
                return Err(CtlError::InvalidParams("invalid link request".into()));
            };
            client.call("service.call", params)
        }))
    }

    /// Drain the next session-bound open intent for dispatch through Control.
    pub fn take_pending_artifact_open(&mut self) -> Option<PathBuf> {
        self.artifact_opens.pop_front().map(|(_, path)| path)
    }

    fn handle_artifact_open_request(&mut self, path: PathBuf) {
        self.artifact_opens
            .push_back((self.shell.left_rail().active_session_id().to_owned(), path));
    }

    /// A late reply can only update the selected file in the requesting session.
    pub fn apply_artifact_preview(&mut self, session: &str, path: &Path, preview: String) {
        if session != self.shell.left_rail().active_session_id() {
            return;
        }
        let panel = self.shell.right_panel_mut();
        if let Some(art) = panel
            .preview_artifact_idx
            .and_then(|idx| panel.artifacts.get_mut(idx))
        {
            if art.path.as_deref() == Some(path) {
                art.preview = preview;
            }
        }
    }

    fn derive_session_scope_label(&self, session_id: &str, cwd: &Path) -> Option<String> {
        let session_name = self
            .shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == session_id)
            .map(|s| s.name.trim())
            .filter(|s| !s.is_empty());
        if let Some(name) = session_name {
            return Some(name.to_owned());
        }
        if cwd != Path::new(".") {
            return Some(workspace_name_from_cwd(&resolve_workspace_root(cwd)));
        }
        None
    }

    fn scope_label_for_tickets(
        &self,
        session_id: &str,
        cwd: &Path,
        tickets: &[TicketEntry],
    ) -> Option<String> {
        if let Some(repo) = tickets
            .iter()
            .map(|t| t.repo.trim())
            .find(|r| !r.is_empty())
        {
            let short = repo.rsplit('/').next().unwrap_or(repo).trim();
            if !short.is_empty() {
                return Some(short.to_owned());
            }
        }
        self.derive_session_scope_label(session_id, cwd)
    }

    fn apply_tickets_cache_to_right_panel(
        &mut self,
        cached: &CachedSessionTickets,
        reset_modal: bool,
    ) {
        let is_live = self.shell.is_live_workspace();
        let rp = self.shell.right_panel_mut();
        rp.tickets = cached.tickets.clone();
        rp.tickets_updated_unix_ms = cached.updated_unix_ms;
        rp.tickets_empty_reason = cached.empty_reason.clone();
        if is_live {
            rp.active_workspace_label = cached.scope_label.clone();
        }
        if reset_modal {
            rp.open_ticket_idx = None;
        } else if let Some(idx) = rp.open_ticket_idx {
            if idx >= rp.tickets.len() {
                rp.open_ticket_idx = None;
            }
        }
        self.last_tickets_updated_label = Some(rp.tickets_updated_label());
    }

    fn is_local_connected_session(&self, session_id: &str) -> bool {
        !self.ptyd_session_hosts.contains_key(session_id)
            && !self.detached_pty_ids.contains(session_id)
            && self.ptyd_session_link_states.get(session_id)
                != Some(&SessionLinkState::Disconnected)
    }

    fn mark_osc7_session(&mut self, session_id: &str) {
        if session_id.trim().is_empty() {
            return;
        }
        self.osc7_cwds.insert(session_id.to_owned());
        self.live_probed_cwds.remove(session_id);
        self.explicit_ptyd_cwd_baselines.remove(session_id);
        self.pending_probed_set_cwds.remove(session_id);
    }

    fn clear_session_cwd_tracking(&mut self, session_id: &str) {
        self.osc7_cwds.remove(session_id);
        self.live_probed_cwds.remove(session_id);
        self.explicit_ptyd_cwd_baselines.remove(session_id);
        self.pending_probed_set_cwds.remove(session_id);
    }

    /// Drains shell-queued PTY actions merged with coalesced live-CWD `SetSessionCwd` actions
    /// (recording authoritative shell OSC 7 ownership and giving it precedence over probed CWDs).
    pub(crate) fn drain_pty_actions(&mut self) -> Vec<PtyShellAction> {
        let mut actions = self.shell.take_pty_actions();
        for action in &actions {
            if let PtyShellAction::SetSessionCwd { session_id, .. } = action {
                self.mark_osc7_session(session_id);
            }
        }
        for (session_id, cwd) in self.pending_probed_set_cwds.drain() {
            actions.push(PtyShellAction::SetSessionCwd { session_id, cwd });
        }
        actions
    }

    fn can_apply_live_cwd(&self, session_id: &str, current_cwd: Option<&Path>) -> bool {
        if self.osc7_cwds.contains(session_id) {
            return false;
        }
        if current_cwd.is_some_and(is_workspace_uri)
            || self
                .ptyd_reported_cwds
                .get(session_id)
                .is_some_and(|p| is_workspace_uri(p))
        {
            return false;
        }
        if current_cwd.is_none_or(is_placeholder_cwd) {
            return true;
        }
        if let Some(prev_probed) = self.live_probed_cwds.get(session_id) {
            return current_cwd.is_some_and(|cur| paths_same_dir(cur, prev_probed));
        }
        if let Some(ptyd_cwd) = self.ptyd_reported_cwds.get(session_id) {
            return current_cwd.is_some_and(|cur| paths_same_dir(cur, ptyd_cwd));
        }
        false
    }

    fn probe_local_session_cwd(
        &mut self,
        session_id: &str,
        child_pid: Option<u32>,
    ) -> Option<PathBuf> {
        if !self.is_local_connected_session(session_id) || self.osc7_cwds.contains(session_id) {
            return None;
        }
        if let Some(pid) = child_pid {
            match (self.process_cwd_probe)(pid) {
                Some(path) if path.is_absolute() && !is_placeholder_cwd(&path) => {
                    if let Some(baseline) = self.explicit_ptyd_cwd_baselines.get(session_id) {
                        if paths_same_dir(baseline, &path) {
                            return None;
                        }
                        self.explicit_ptyd_cwd_baselines.remove(session_id);
                    }
                    self.live_probed_cwds
                        .insert(session_id.to_owned(), path.clone());
                    return Some(path);
                }
                Some(_) => {
                    // Process genuinely moved to `/`; clear any stale fallback cache.
                    self.live_probed_cwds.remove(session_id);
                    self.explicit_ptyd_cwd_baselines.remove(session_id);
                    return Some(PathBuf::from("/"));
                }
                None => {}
            }
        }
        self.live_probed_cwds.get(session_id).cloned()
    }

    fn sync_active_session_scope(&mut self) -> bool {
        let active_sid = self.shell.left_rail().active_session_id().to_owned();
        if let Some(replay) = self.pending_replay_bytes.remove(&active_sid) {
            self.shell.terminal_mut().feed_replay_bytes(&replay);
            let _ = self.shell.sync_terminal_titles();
            if let Some(act) = self.session_activity.get_mut(&active_sid) {
                act.telemetry_scan_dirty = true;
            }
            self.pending_terminal_dirty = true;
            self.pending_session_status_dirty = true;
        }
        let mut active_cwd = self.shell.active_session_cwd().to_path_buf();
        let session_changed = self.active_right_panel_session_id != active_sid;
        if session_changed {
            if self.is_local_connected_session(&active_sid)
                && self.can_apply_live_cwd(&active_sid, Some(&active_cwd))
            {
                let child_pid = self
                    .ptyd_session_targets
                    .iter()
                    .find(|t| t.session_id == active_sid)
                    .and_then(|t| t.child_pid);
                if let Some(probed) = self.probe_local_session_cwd(&active_sid, child_pid) {
                    if is_placeholder_cwd(&probed) {
                        if !is_placeholder_cwd(&active_cwd) {
                            self.shell.apply_session_cwd(&active_sid, "/");
                            self.pending_probed_set_cwds
                                .insert(active_sid.clone(), "/".to_owned());
                            active_cwd = PathBuf::from("/");
                        }
                    } else if is_placeholder_cwd(&active_cwd)
                        || !paths_same_dir(&active_cwd, &probed)
                    {
                        let probed_str = probed.to_string_lossy().into_owned();
                        self.shell.apply_session_cwd(&active_sid, &probed_str);
                        self.pending_probed_set_cwds
                            .insert(active_sid.clone(), probed_str);
                        active_cwd = probed;
                    } else {
                        self.live_probed_cwds
                            .insert(active_sid.clone(), active_cwd.clone());
                    }
                }
            }
        } else if is_placeholder_cwd(&active_cwd)
            && self.is_local_connected_session(&active_sid)
            && !self.osc7_cwds.contains(&active_sid)
        {
            if let Some(probed) = self.live_probed_cwds.get(&active_sid).cloned() {
                let probed_str = probed.to_string_lossy().into_owned();
                self.shell.apply_session_cwd(&active_sid, &probed_str);
                active_cwd = probed;
            }
        }
        let same_session_cwd_changed =
            !session_changed && self.active_right_panel_cwd != active_cwd;
        let stale_cache_cwd = self
            .session_tickets_cache
            .get(&active_sid)
            .is_some_and(|cached| cached.cwd != active_cwd);
        if stale_cache_cwd {
            self.session_tickets_cache.remove(&active_sid);
        }
        if !session_changed && !same_session_cwd_changed && !stale_cache_cwd {
            if self.shell.is_live_workspace()
                && self.shell.right_panel().active_workspace_label.is_none()
            {
                let label = self.derive_session_scope_label(&active_sid, &active_cwd);
                self.shell.right_panel_mut().active_workspace_label = label;
            }
            return false;
        }

        self.active_right_panel_session_id = active_sid.clone();
        self.active_right_panel_cwd = active_cwd.clone();
        if let Some(ref poller) = self.live_poller {
            poller.set_active_workspace(active_sid.clone(), active_cwd.clone());
        }
        let live_ids: std::collections::HashSet<&str> = self
            .shell
            .left_rail()
            .sessions()
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        if !live_ids.is_empty() {
            self.session_tickets_cache
                .retain(|sid, _| live_ids.contains(sid.as_str()));
            self.session_artifacts_cache
                .retain(|sid, _| live_ids.contains(sid.as_str()));
        }

        if !self.shell.is_live_workspace() {
            return false;
        }

        if let Some(cached) = self.session_tickets_cache.get(&active_sid).cloned() {
            self.apply_tickets_cache_to_right_panel(&cached, true);
        } else {
            let scope_label = self.derive_session_scope_label(&active_sid, &active_cwd);
            let empty_msg = if self.live_poller.is_some() {
                "Refreshing issues…".to_owned()
            } else {
                "No open issues".to_owned()
            };
            let rp = self.shell.right_panel_mut();
            rp.tickets.clear();
            rp.tickets_updated_unix_ms = None;
            rp.tickets_empty_reason = Some(empty_msg);
            rp.active_workspace_label = scope_label;
            rp.open_ticket_idx = None;
            self.last_tickets_updated_label = Some(rp.tickets_updated_label());
        }

        self.sync_live_artifacts_for_active_session(true);
        true
    }

    fn sync_live_artifacts(&mut self) {
        self.sync_live_artifacts_for_active_session(false);
    }

    fn sync_live_artifacts_for_active_session(&mut self, reset_preview: bool) {
        let active_sid = self.shell.left_rail().active_session_id().to_owned();
        let merged = if let Some(cached) = self.session_artifacts_cache.get(&active_sid) {
            let now_ms = current_unix_ms();
            let mut live_refs: Vec<(u64, ArtifactRef)> = cached
                .live_event_artifacts
                .iter()
                .map(|(art, ts)| (*ts, art.clone()))
                .chain(
                    cached
                        .live_state_artifacts
                        .values()
                        .flat_map(|items| items.iter().map(|(art, ts)| (*ts, art.clone()))),
                )
                .collect();
            live_refs.sort_by_key(|a| std::cmp::Reverse(a.0));
            let live_entries: Vec<ArtifactEntry> = live_refs
                .iter()
                .filter_map(|(ts, art)| {
                    let mut entry = artifact_entry_from_ref(art, Some(*ts), now_ms)?;
                    if let Some(pulled) = self.pulled_artifact_paths.get(&art.artifact_id) {
                        entry.path = Some(pulled.clone());
                        entry.remote_ref = None;
                    }
                    Some(entry)
                })
                .collect();
            let mut dir_files =
                Vec::with_capacity(cached.owner_files.len() + cached.workspace_files.len());
            dir_files.extend(cached.owner_files.iter().cloned());
            dir_files.extend(cached.workspace_files.iter().cloned());
            merge_artifacts(&dir_files, &live_entries, DEFAULT_MAX_ARTIFACTS)
        } else {
            Vec::new()
        };

        let rp = self.shell.right_panel_mut();
        let prev_path = if reset_preview {
            rp.preview_artifact_idx = None;
            rp.artifact_list_error = None;
            None
        } else {
            rp.preview_artifact_idx
                .and_then(|i| rp.artifacts.get(i))
                .and_then(|a| a.path.clone())
        };
        let previous_preview = rp
            .preview_artifact_idx
            .and_then(|idx| rp.artifacts.get(idx))
            .map(|art| art.preview.clone());
        rp.artifacts = merged;
        if let Some(prev) = prev_path {
            if let Some(new_idx) = rp
                .artifacts
                .iter()
                .position(|a| a.path.as_ref() == Some(&prev))
            {
                if let Some(preview) = previous_preview {
                    rp.artifacts[new_idx].preview = preview;
                }
                rp.refresh_selected_artifact_preview(new_idx);
            } else {
                rp.preview_artifact_idx = None;
            }
        }
    }

    /// Immediately wakes [`LiveDataPoller`] (non-blocking) and requests an immediate `owod`
    /// `service.health` / `auth.list` / `ptyd.session_list` sync on the next bridge tick.
    pub fn trigger_live_refresh(&mut self) {
        if let Some(ref poller) = self.live_poller {
            poller.trigger_refresh();
        }
        self.pending_owod_refresh = true;
    }

    /// Drains the `owod` immediate-sync flag set by [`Self::trigger_live_refresh`] / `Cmd+R`.
    pub fn take_owod_refresh_requested(&mut self) -> bool {
        std::mem::take(&mut self.pending_owod_refresh)
    }

    /// Drains any pending user refresh / binary hot-reload request observed during `inject`.
    pub fn take_pending_refresh_request(&mut self) -> Option<RefreshRequest> {
        self.pending_refresh_request.take()
    }

    fn handle_shell_refresh_request(&mut self, req: RefreshRequest) {
        self.pending_refresh_request = match (self.pending_refresh_request, req) {
            (Some(RefreshRequest::ForceBinaryReload), _)
            | (_, RefreshRequest::ForceBinaryReload) => Some(RefreshRequest::ForceBinaryReload),
            (_, RefreshRequest::LiveRefresh) => Some(RefreshRequest::LiveRefresh),
        };
        if req == RefreshRequest::LiveRefresh {
            // Only an explicit user action may start the external probe.
            self.workspace_refresh = Some((
                self.shell.left_rail().active_session_id().to_owned(),
                self.shell
                    .active_session_cwd()
                    .to_string_lossy()
                    .into_owned(),
            ));
            self.trigger_live_refresh();
        }
    }

    /// Injects a custom [`HelperAgentRunner`] (for deterministic tests without calling real LLMs).
    pub fn set_helper_agent_runner(&mut self, runner: Arc<dyn HelperAgentRunner>) {
        self.helper_agent_runner = runner;
        self.helper_agent_worker = None;
        self.sync_helper_agent_badge();
    }

    /// Overrides the bounded wall-clock timeout used by the background Helper agent worker.
    pub fn set_helper_agent_timeout(&mut self, timeout: Duration) {
        self.helper_agent_timeout = timeout.max(Duration::from_secs(1));
    }

    /// Returns the currently active `helper.agent` backend selection policy.
    #[must_use]
    pub const fn helper_agent_preference(&self) -> HelperAgentPreference {
        self.helper_agent_pref
    }

    fn sync_helper_brain_selection_from_shell(&mut self) {
        if let Some(sel) = self.shell.take_helper_brain_selection_change() {
            self.helper_agent_pref = HelperAgentPreference::from_brain_selection(sel);
            self.sync_helper_agent_badge();
        }
    }

    fn sync_helper_agent_badge(&mut self) {
        let badge = if self.shell.is_helper_brain_buddy_active() {
            Some(HelperAgentKind::Buddy.badge_label())
        } else if self.shell.is_live_workspace() {
            self.helper_agent_runner
                .resolve_agent(self.helper_agent_pref)
                .map(HelperAgentKind::badge_label)
        } else {
            None
        };
        self.shell.set_helper_agent_badge(badge);
    }

    fn dispatch_pending_helper_requests(&mut self) {
        self.sync_helper_brain_selection_from_shell();
        self.helper_agent_runner
            .clear_through(self.shell.cleared_helper_id());
        let pending = self.shell.take_helper_agent_requests();
        if pending.is_empty() {
            return;
        }
        let pref = self.helper_agent_pref;
        let timeout = self.helper_agent_timeout;
        for request in pending {
            let job = HelperAgentJob {
                request: request.clone(),
                preference: pref,
                timeout,
                runner: Arc::clone(&self.helper_agent_runner),
            };
            let worker = self
                .helper_agent_worker
                .get_or_insert_with(HelperAgentWorker::spawn);
            if worker.tx.send(job).is_err() {
                // Respawn once if a previous worker thread exited cleanly; otherwise fail closed.
                let fresh = HelperAgentWorker::spawn();
                let retry_job = HelperAgentJob {
                    request: request.clone(),
                    preference: pref,
                    timeout,
                    runner: Arc::clone(&self.helper_agent_runner),
                };
                if fresh.tx.send(retry_job).is_err() {
                    let _ = self.shell.apply_helper_agent_response(HelperAgentResponse {
                        request_id: request.request_id,
                        agent_label: None,
                        reply: Err("Helper agent background worker unavailable".to_owned()),
                    });
                } else {
                    self.helper_agent_worker = Some(fresh);
                }
            }
        }
    }

    /// Non-blocking drain of queued Helper agent requests and completed background replies.
    /// Returns `true` when any Helper transcript or state change requires immediate repaint.
    pub fn poll_helper_agent(&mut self) -> bool {
        self.dispatch_pending_helper_requests();
        let mut responses = Vec::new();
        if let Some(ref worker) = self.helper_agent_worker {
            while let Ok(resp) = worker.rx.try_recv() {
                responses.push(resp);
            }
        }
        let mut changed = false;
        for resp in responses {
            let succeeded = resp.reply.is_ok();
            if self.shell.apply_helper_agent_response(resp) {
                changed = true;
                if succeeded {
                    self.pending_owod_refresh = true;
                }
            }
        }
        changed
    }

    fn apply_session_tickets_update(
        &mut self,
        target_sid: String,
        cwd: &Path,
        refresh: IssuesRefresh,
        updated_unix_ms: u64,
    ) {
        let prev_tickets = self
            .session_tickets_cache
            .get(&target_sid)
            .map(|c| c.tickets.clone());
        let scope_label = self.scope_label_for_tickets(&target_sid, cwd, &refresh.tickets);
        let cached = CachedSessionTickets {
            cwd: cwd.to_path_buf(),
            tickets: refresh.tickets,
            empty_reason: (!refresh.empty_message.is_empty()).then_some(refresh.empty_message),
            updated_unix_ms: Some(updated_unix_ms),
            scope_label,
        };
        let is_active = target_sid == self.shell.left_rail().active_session_id();
        self.session_tickets_cache
            .insert(target_sid, cached.clone());
        if is_active {
            self.apply_tickets_cache_to_right_panel(&cached, false);
            if let Some(prev) = prev_tickets {
                let newly_done = cached.tickets.iter().find(|next| {
                    matches!(next.status.as_str(), "done" | "closed")
                        && prev
                            .iter()
                            .find(|p| p.id == next.id)
                            .is_some_and(|p| !matches!(p.status.as_str(), "done" | "closed"))
                });
                let now_ms = self.clock.now_ms();
                if let Some(done_ticket) = newly_done {
                    self.shell
                        .notify_ticket_update(true, &done_ticket.title, now_ms);
                } else if prev != cached.tickets {
                    let title = cached
                        .tickets
                        .first()
                        .map_or("tickets updated", |t| t.title.as_str());
                    self.shell.notify_ticket_update(false, title, now_ms);
                }
            }
        }
    }

    /// Applies a single [`LiveDataUpdate`] immediately onto shell state (also used by tests).
    pub fn apply_live_data_update(&mut self, update: LiveDataUpdate) {
        match update {
            LiveDataUpdate::SystemMetrics {
                cpu,
                memory,
                volumes,
            } => self.apply_system_metrics(cpu, memory, volumes),
            LiveDataUpdate::WorkspaceFiles { files, .. } => {
                let active_sid = self.shell.left_rail().active_session_id().to_owned();
                self.session_artifacts_cache
                    .entry(active_sid)
                    .or_default()
                    .workspace_files = files;
                self.sync_live_artifacts();
            }
            LiveDataUpdate::SessionArtifacts {
                session_id, files, ..
            } => {
                let is_active = session_id == self.shell.left_rail().active_session_id();
                self.session_artifacts_cache
                    .entry(session_id)
                    .or_default()
                    .workspace_files = files;
                if is_active {
                    self.sync_live_artifacts();
                }
            }
            LiveDataUpdate::GithubIssues {
                cwd,
                refresh,
                updated_unix_ms,
            } => {
                let active_sid = self.shell.left_rail().active_session_id().to_owned();
                self.apply_session_tickets_update(active_sid, &cwd, refresh, updated_unix_ms);
            }
            LiveDataUpdate::SessionGithubIssues {
                session_id,
                cwd,
                refresh,
                updated_unix_ms,
            } => {
                self.apply_session_tickets_update(session_id, &cwd, refresh, updated_unix_ms);
            }
            LiveDataUpdate::CliAuthProviders(providers) => {
                self.apply_cli_auth_providers(providers);
            }
            LiveDataUpdate::SessionAgentTelemetry {
                session_id,
                agent_profile,
                ctx_pct,
                model: _,
                quota,
                live_cwd,
            } => {
                if let Some(probed) =
                    live_cwd.filter(|p| p.is_absolute() && !is_placeholder_cwd(p))
                {
                    if self.is_local_connected_session(&session_id) {
                        let baseline_matches = self
                            .explicit_ptyd_cwd_baselines
                            .get(&session_id)
                            .is_some_and(|b| paths_same_dir(b, &probed));
                        if !baseline_matches {
                            self.explicit_ptyd_cwd_baselines.remove(&session_id);
                            let current_cwd =
                                self.shell.session_cwd(&session_id).map(Path::to_path_buf);
                            if self.can_apply_live_cwd(&session_id, current_cwd.as_deref()) {
                                if let Some(cur) = current_cwd
                                    .as_ref()
                                    .filter(|c| !is_placeholder_cwd(c) && paths_same_dir(c, &probed))
                                {
                                    self.live_probed_cwds
                                        .insert(session_id.clone(), cur.clone());
                                } else {
                                    self.live_probed_cwds
                                        .insert(session_id.clone(), probed.clone());
                                    let probed_str = probed.to_string_lossy().into_owned();
                                    self.shell.apply_session_cwd(&session_id, &probed_str);
                                    self.pending_probed_set_cwds
                                        .insert(session_id.clone(), probed_str);
                                    if session_id == self.shell.left_rail().active_session_id() {
                                        let _ = self.sync_active_session_scope();
                                    }
                                }
                            } else {
                                // Explicit OSC 7 / external CWD owns this session; relinquish fallback.
                                self.live_probed_cwds.remove(&session_id);
                                self.pending_probed_set_cwds.remove(&session_id);
                            }
                        }
                    }
                }
                if self.shell.has_explicit_session_telemetry(&session_id) {
                    // Explicit telemetry (`ptyd.telemetry` / `ptyd.usage`) owns this session:
                    // never clear `ctx_pct` or downgrade `agent_type` (`pi` -> `generic_shell`).
                    return;
                }
                let prev_slug = self
                    .shell
                    .left_rail()
                    .sessions()
                    .iter()
                    .find(|s| s.id == session_id)
                    .map(|s| normalize_agent_slug(&s.agent_type));
                let next_slug = normalize_agent_slug(&agent_profile);
                // Do not let Layer B's built-in process poller downgrade a custom registered agent
                // (e.g. `pi`) back to `"shell"`.
                let would_downgrade_custom = next_slug == "shell"
                    && prev_slug.as_deref().is_some_and(|prev| {
                        prev != "shell"
                            && prev != "print"
                            && canonical_profile_id(prev) == "generic_shell"
                    });
                let effective_slug = if would_downgrade_custom {
                    prev_slug.as_deref().unwrap_or("shell").to_owned()
                } else {
                    let _ = self
                        .shell
                        .set_session_agent_profile(&session_id, &agent_profile);
                    next_slug.clone()
                };
                let next_canonical = canonical_profile_id(&effective_slug);
                let profile_changed = prev_slug
                    .as_deref()
                    .is_some_and(|prev| prev != effective_slug);
                if effective_slug == "shell" || profile_changed {
                    if let Some(act) = self.session_activity.get_mut(&session_id) {
                        act.layer_a_ctx_ms = None;
                    }
                }
                let layer_a_fresh = self.is_layer_a_ctx_fresh(&session_id);
                let supports_ctx =
                    profile_by_id(next_canonical).is_some_and(|p| p.capabilities().supports_ctx);
                if let Some(pct) = ctx_pct {
                    if !layer_a_fresh && supports_ctx {
                        let _ = self.shell.set_session_ctx_pct(&session_id, pct);
                    }
                } else if !layer_a_fresh {
                    // Before clearing on Layer B `None`, re-check the live bottom footer so idle
                    // Layer-A-only profiles (OpenCode/Aider/Kimi/Grok) or shared-CWD sessions with
                    // a visible footer reading do not blank out after 15s of quiet output.
                    let live_footer_ctx = if supports_ctx && !profile_changed {
                        self.shell.terminal_for_session(&session_id).and_then(|t| {
                            inspect_screen_telemetry(
                                next_canonical,
                                t.screen(),
                                current_unix_ms(),
                                false,
                            )
                            .ctx_pct
                        })
                    } else {
                        None
                    };
                    if let Some(pct) = live_footer_ctx {
                        let now_ms = self.clock.now_ms();
                        if let Some(act) = self.session_activity.get_mut(&session_id) {
                            act.layer_a_ctx_ms = Some(now_ms);
                        }
                        let _ = self.shell.set_session_ctx_pct(&session_id, pct);
                    } else {
                        let _ = self.shell.clear_session_ctx_pct(&session_id);
                        if let Some(act) = self.session_activity.get_mut(&session_id) {
                            act.layer_a_ctx_ms = None;
                        }
                    }
                }
                if let Some(q) = quota {
                    let _ = self.shell.set_provider_quota(q, false);
                }
            }
            LiveDataUpdate::ProviderQuota(quota) => {
                let _ = self.shell.set_provider_quota(quota, false);
            }
            LiveDataUpdate::TccScopePaused {
                session_id,
                cwd,
                folder,
                reason,
            } => {
                self.record_tcc_scope_paused(&session_id, &cwd, folder, reason);
            }
        }
    }

    /// Overrides the `$HOME` path used by this runtime's [`TccScopeGate`] (tests).
    pub fn set_tcc_home_override(&mut self, home: Option<PathBuf>) {
        self.tcc_gate.set_home_override(home.clone());
        if let Some(ref poller) = self.live_poller {
            poller.set_tcc_home_override(home);
        }
    }

    /// Returns a read-only view of this runtime's macOS TCC scope circuit breaker.
    #[must_use]
    pub fn tcc_gate(&self) -> &TccScopeGate {
        &self.tcc_gate
    }

    /// Updates single-owner consolidation flags on the background [`LiveDataPoller`].
    pub(crate) fn set_single_owner_online(&self, auth_online: bool, ptyd_online: bool) {
        if let Some(ref poller) = self.live_poller {
            poller.set_single_owner_online(auth_online, ptyd_online);
        }
    }

    /// Checks and records TCC gating for `path` without performing any filesystem syscalls.
    pub(crate) fn gate_workspace_path(&mut self, path: &Path) -> TccGateDecision {
        self.tcc_gate.gate_path(path)
    }

    /// Parses and records a `tcc_paused: true` reply from `auth.workspace_*` or `ptyd.artifact_list`.
    fn record_tcc_paused_reply(
        &mut self,
        session_id: &str,
        cwd: &Path,
        payload: &Map<String, Value>,
    ) -> (TccProtectedFolder, TccGateBlockReason) {
        let folder = payload
            .get("tcc_folder")
            .and_then(Value::as_str)
            .and_then(TccProtectedFolder::from_permission_slug)
            .unwrap_or_else(|| self.tcc_gate.classify_path(cwd));
        let reason = TccGateBlockReason::parse(payload.get("tcc_reason").and_then(Value::as_str));
        self.record_tcc_scope_paused(session_id, cwd, folder, reason);
        (folder, reason)
    }

    /// Surfaces a paused/latched TCC folder scope into the Right Panel empty reason and `⌘M`
    /// System Health / Settings permissions list so `#451`'s UI can offer one-click Unlock.
    pub fn record_tcc_scope_paused(
        &mut self,
        session_id: &str,
        cwd: &Path,
        folder: TccProtectedFolder,
        reason: TccGateBlockReason,
    ) {
        if !folder.is_protected() {
            return;
        }
        if reason == TccGateBlockReason::EpermLatched {
            self.tcc_gate.latch_eperm(folder);
        } else {
            let _ = self.tcc_gate.gate_path(cwd);
        }
        let changed = self.local_tcc_paused_scopes.insert(folder, reason) != Some(reason);
        let msg = format_tcc_paused_status(folder, reason);
        if session_id == self.shell.left_rail().active_session_id()
            && self.shell.active_session_cwd() == cwd
        {
            let rp = self.shell.right_panel_mut();
            if rp.tickets.is_empty() {
                rp.tickets_empty_reason = Some(msg.clone());
            }
            if rp.artifacts.is_empty() {
                rp.artifact_list_error = Some(msg);
            }
        }
        if changed {
            self.refresh_monitor_health_and_surfaces();
        }
    }

    /// Explicitly resets/unlocks a latched TCC folder scope (only when `dr_stable == true`),
    /// propagating the reset to [`LiveDataPoller`] and refreshing `⌘M` Health surfaces.
    pub fn unlock_tcc_scope(&mut self, folder: TccProtectedFolder) -> bool {
        let unlocked = self.tcc_gate.unlock_scope(folder);
        if unlocked {
            self.local_tcc_paused_scopes.remove(&folder);
            if let Some(ref poller) = self.live_poller {
                let _ = poller.unlock_tcc_scope(folder);
            }
            self.refresh_monitor_health_and_surfaces();
        }
        unlocked
    }

    /// Non-blocking drain of background [`LiveDataPoller`] updates into shell state.
    /// Returns `true` if any metric, file list, issue list, Helper reply, or live session status changed.
    pub fn poll_live_data(&mut self) -> bool {
        let helper_changed = self.poll_helper_agent();
        let scope_changed = self.sync_active_session_scope();
        let print_shm_changed = self.poll_print_shm();
        let mut status_changed = self.sync_live_session_statuses(0)
            | std::mem::take(&mut self.pending_session_status_dirty)
            | std::mem::take(&mut self.pending_terminal_dirty)
            | helper_changed
            | scope_changed
            | print_shm_changed;
        let tickets_visible = self.shell.right_panel().open_ticket_idx.is_some()
            || (self.shell.right_panel().is_open
                && self.shell.right_panel().active_tab == crate::right_panel::RightPanelTab::Tickets);
        if tickets_visible && self.shell.right_panel().tickets_updated_unix_ms.is_some() {
            let label = self.shell.right_panel().tickets_updated_label();
            if self.last_tickets_updated_label.as_deref() != Some(label.as_str()) {
                self.last_tickets_updated_label = Some(label);
                status_changed = true;
            }
        }
        let updates = if let Some(ref poller) = self.live_poller {
            poller.drain_updates()
        } else {
            return status_changed;
        };
        if updates.is_empty() {
            return status_changed;
        }
        for update in updates {
            self.apply_live_data_update(update);
        }
        true
    }

    fn apply_system_metrics(
        &mut self,
        cpu: Option<crate::live_data::CpuSample>,
        memory: Option<crate::live_data::MemorySample>,
        volumes: Option<crate::live_data::VolumesSample>,
    ) {
        let mut tele = *self.shell.telemetry();
        let mut changed = false;

        if let Some(cpu_sample) = cpu {
            tele.cpu_pct = cpu_sample.overall_pct;
            self.shell.monitor_wire_mut().snapshot_mut().cpu_cores = cpu_sample.per_core;
            changed = true;
        }
        if let Some(ram) = memory {
            tele.ram_pct = ram.used_pct;
            let snap = self.shell.monitor_wire_mut().snapshot_mut();
            snap.ram_active_gb = ram.active_gb;
            snap.ram_wired_gb = ram.wired_gb;
            snap.ram_cached_gb = ram.cached_gb;
            snap.ram_total_gb = ram.total_gb;
            changed = true;
        }
        if let Some(vol) = volumes {
            tele.ssd_pct = vol.ssd_used_pct;
            let snap = self.shell.monitor_wire_mut().snapshot_mut();
            snap.ssd_used_pct = vol.ssd_used_pct;
            snap.sys_ssd_used_gb = vol.sys_ssd_used_gb;
            snap.sys_ssd_total_gb = vol.sys_ssd_total_gb;
            snap.ext_ssd_label = vol.ext_ssd_name;
            snap.ext_ssd_used_gb = vol.ext_ssd_used_gb;
            snap.ext_ssd_total_tb = vol.ext_ssd_total_tb;
            changed = true;
        }
        if changed {
            self.shell.set_telemetry(tele);
        }
    }

    /// Installs an injectable macOS System Settings URL opener (tests intercept deep links
    /// without spawning `/usr/bin/open`; production defaults to `/usr/bin/open`).
    pub fn set_permission_url_opener(&mut self, opener: LinkOpener) {
        self.permission_url_opener = Some(opener);
    }

    /// Overrides the non-prompting Mux TCC self-report probe for deterministic tests.
    pub fn set_mux_tcc_probe_override(&mut self, entries: Vec<MuxTccProbeEntry>) {
        self.mux_tcc_probe_override = Some(entries);
    }

    /// Returns the Mux TCC entries to self-report via `auth.perm_report`, including revocations
    /// when a previously granted optional preflight permission is no longer granted.
    #[must_use]
    pub fn mux_tcc_report_entries(&self) -> Vec<MuxTccProbeEntry> {
        if let Some(ref entries) = self.mux_tcc_probe_override {
            return entries.clone();
        }
        reconcile_mux_tcc_revocations(probe_mux_tcc_permissions(), &self.auth_permissions_local)
    }

    /// Clones the configured injectable System Settings URL opener (if any) so callers can invoke
    /// [`open_validated_settings_url_with`] after releasing `runtime.lock()`.
    #[must_use]
    pub fn permission_url_opener(&self) -> Option<LinkOpener> {
        self.permission_url_opener.clone()
    }

    /// Validates `raw_url` strictly (`x-apple.systempreferences:com.apple.*` only), enforces
    /// `OWO_APP_LAUNCH=forbid`, and opens it via the configured [`LinkOpener`] or `/usr/bin/open`.
    pub fn open_validated_settings_url(&self, raw_url: &str) -> Result<String, String> {
        open_validated_settings_url_with(self.permission_url_opener.as_ref(), raw_url)
    }

    /// Applies an `auth:permissions.local` / `auth.perm_list` / `auth.perm_audit` payload into
    /// the unified permissions projection and refreshes `⌘M` + Settings surfaces.
    pub fn apply_auth_permissions_payload(&mut self, payload: &Map<String, Value>) {
        self.auth_permissions_local = parse_auth_permissions_local(payload);
        self.refresh_monitor_health_and_surfaces();
    }

    /// Stores a [`PermissionGuideState`] (e.g. from `auth.perm_guide` or a DR-blocked unlock)
    /// and mirrors it to `⌘M` System Health and Settings -> Auth & Permissions.
    pub fn set_active_permission_guide(&mut self, guide: Option<PermissionGuideState>) {
        self.shell
            .monitor_wire_mut()
            .snapshot_mut()
            .active_permission_guide = guide;
        self.shell.sync_system_health_surfaces();
    }

    fn reconcile_active_permission_guide(&mut self, merged: &[PermissionHealthRow]) {
        let Some(mut guide) = self
            .shell
            .monitor_wire()
            .snapshot()
            .active_permission_guide
            .clone()
        else {
            return;
        };
        let target_canon =
            canonical_bundle_id_for_service(&service_id_for_bundle(&guide.bundle_id));
        let matching_row = merged.iter().find(|r| {
            r.id == guide.permission
                && (r.bundle_id == guide.bundle_id
                    || canonical_bundle_id_for_service(&service_id_for_bundle(&r.bundle_id))
                        == target_canon)
        });
        if let Some(row) = matching_row {
            guide.current_status = row.status.clone();
            if row.dr_stable.is_some() {
                guide.dr_stable = row.dr_stable;
            }
        }
        // Reconcile DR-blocked unlock guides once `Re-Audit DR` confirms stable signatures for
        // the target bundle and zero unstable bare daemons remain.
        if guide.dr_blocked {
            let target_dr_stable = merged.iter().any(|r| {
                r.dr_stable == Some(true)
                    && (r.bundle_id == guide.bundle_id
                        || canonical_bundle_id_for_service(&service_id_for_bundle(&r.bundle_id))
                            == target_canon)
            });
            let any_unstable = merged.iter().any(|r| {
                r.has_unstable_dr()
                    && (r.is_bare_daemon
                        || r.bundle_id == guide.bundle_id
                        || canonical_bundle_id_for_service(&service_id_for_bundle(&r.bundle_id))
                            == target_canon)
            });
            if target_dr_stable && !any_unstable {
                if let Some(ref folder) = guide.unlock_folder {
                    guide = build_fallback_folder_unlock_guide(
                        &guide.bundle_id,
                        &guide.permission,
                        folder,
                        Some(
                            "Code signing DR verified — open System Settings to enable folder access."
                                .to_owned(),
                        ),
                    );
                } else {
                    guide.dr_blocked = false;
                    guide.dr_stable = Some(true);
                    guide.status_note = Some("Code signing DR verified.".to_owned());
                }
            }
        }
        if let Some(row) = matching_row {
            if row.status == "granted" && !row.is_latched_folder() && !row.has_unstable_dr() {
                guide.dr_blocked = false;
                if let Some(ref folder) = guide.unlock_folder {
                    guide.status_note = Some(format!(
                        "{folder} access granted — pause latch cleared, workspace scans resumed."
                    ));
                } else {
                    guide.status_note = Some("Permission granted and verified live.".to_owned());
                }
            }
        }
        self.shell
            .monitor_wire_mut()
            .snapshot_mut()
            .active_permission_guide = Some(guide);
    }

    fn refresh_monitor_health_and_surfaces(&mut self) {
        let service_rows: Vec<PermissionHealthRow> = self
            .permissions_by_service
            .values()
            .flat_map(|rows| rows.iter().cloned())
            .collect();
        let mut perms = merge_permission_health_rows(&self.auth_permissions_local, &service_rows);
        sync_tcc_gate_from_permissions(&mut self.tcc_gate, &perms);
        if let Some(ref poller) = self.live_poller {
            poller.sync_tcc_from_permissions(&perms);
        }
        self.local_tcc_paused_scopes
            .retain(|&folder, _| !self.tcc_gate.check_folder(folder).is_allowed());
        for (&folder, &reason) in &self.local_tcc_paused_scopes {
            let Some(slug) = folder.permission_slug() else {
                continue;
            };
            if let Some(existing) = perms
                .iter_mut()
                .find(|r| r.bundle_id == "dev.owo.mux" && r.id == slug)
            {
                if existing.status != "granted"
                    || matches!(
                        reason,
                        TccGateBlockReason::DrUnstable | TccGateBlockReason::EpermLatched
                    )
                {
                    existing.latched = true;
                    if existing.status == "unknown" || existing.status == "granted" {
                        existing.status = "paused".to_owned();
                    }
                }
            } else {
                let label = folder
                    .display_name()
                    .map_or_else(|| slug.to_owned(), |n| format!("{n} Folder"));
                perms.push(PermissionHealthRow {
                    service_id: "mux".to_owned(),
                    bundle_id: "dev.owo.mux".to_owned(),
                    app_name: "OwO Mux".to_owned(),
                    id: slug.to_owned(),
                    label,
                    required: true,
                    status: "paused".to_owned(),
                    requires_restart: false,
                    dr_stable: Some(self.tcc_gate.dr_stable()),
                    dr_fingerprint: None,
                    settings_url: Some(
                        "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders"
                            .to_owned(),
                    ),
                    is_bare_daemon: false,
                    latched: true,
                    from_service_permissions: false,
                    from_auth_registry: false,
                });
            }
        }
        self.reconcile_active_permission_guide(&perms);
        {
            let snap = self.shell.monitor_wire_mut().snapshot_mut();
            let commits = snap.installed_commits.clone();
            reconcile_daemon_versions(&mut snap.daemons, &self.component_health_meta, &commits);
            snap.permissions = perms;
        }
        self.shell.sync_system_health_surfaces();
    }

    /// Applies a live `owod` `service.health` snapshot to the System Monitor daemon fleet,
    /// Speak online status, and Auth online status. Returns `(auth_online, speak_online, ptyd_online)`.
    pub fn apply_service_health(
        &mut self,
        health_map: &Map<String, Value>,
        owod_online: bool,
    ) -> (bool, bool, bool) {
        let (daemons, speak_online) = map_service_health_to_daemons_with_sampler(
            health_map,
            owod_online,
            Some(&mut self.daemon_sampler),
            Instant::now(),
        );
        let auth_online = daemons.iter().any(|d| d.name == "owo-authd" && d.online);
        let ptyd_online = daemons.iter().any(|d| d.name == "owo-ptyd" && d.online);
        let is_live = self.shell.is_live_workspace();
        self.shell.monitor_wire_mut().snapshot_mut().daemons = daemons;
        self.refresh_monitor_health_and_surfaces();
        let rp = self.shell.right_panel_mut();
        rp.speak_online = speak_online;
        if !speak_online {
            rp.speak_status = crate::right_panel::SpeakStatus::Idle;
            if is_live {
                rp.dictations.clear();
            }
        }
        self.authd_online = auth_online;
        self.shell.top_bar_mut().auth_online = auth_online;
        if !auth_online && is_live {
            self.authd_providers.clear();
            self.sync_live_auth_providers();
        }
        self.set_ptyd_available(ptyd_online);
        (auth_online, speak_online, ptyd_online)
    }

    fn apply_workspace_status(
        &mut self,
        sid: String,
        cwd: &str,
        result: Option<&Map<String, Value>>,
    ) {
        if self.shell.left_rail().active_session_id() != sid
            || self.shell.active_session_cwd() != Path::new(cwd)
        {
            return;
        }
        let Some(data) = result else {
            self.shell.right_panel_mut().tickets_empty_reason =
                Some("OwO Auth unavailable. Retry with ⌘R.".to_owned());
            return;
        };
        self.apply_cli_auth_providers(map_auth_list_to_providers(data, current_unix_ms()));
        if let Some(items) = data.get("quotas").and_then(Value::as_array) {
            for value in items {
                match serde_json::from_value::<ProviderQuotaReading>(value.clone()) {
                    Ok(reading) => {
                        let _ = self.shell.set_provider_quota(reading, false);
                    }
                    Err(err) => eprintln!("Invalid owner quota: {err}"),
                }
            }
        }
        if data.get("tcc_paused") == Some(&Value::Bool(true)) {
            let _ = self.record_tcc_paused_reply(&sid, Path::new(cwd), data);
            return;
        }
        let failed = data.get("failed") == Some(&Value::Bool(true));
        let Some(updated) = data.get("updated_unix_ms").and_then(Value::as_u64) else {
            let message = if data.get("refreshing") == Some(&Value::Bool(true)) {
                "Refreshing issues…"
            } else if failed {
                "Refresh failed. Check gh and retry with ⌘R."
            } else {
                "Press ⌘R to refresh issues."
            };
            self.shell.right_panel_mut().tickets_empty_reason = Some(message.to_owned());
            return;
        };
        if let Some(rows) = data.get("tickets") {
            match crate::live_data::parse_gh_issues_json(&rows.to_string(), None) {
                Ok(tickets) => {
                    let empty_message = if failed {
                        "Refresh failed. Showing cached issues."
                    } else if data.get("stale") == Some(&Value::Bool(true)) {
                        "Cached issues. Refresh with ⌘R."
                    } else if tickets.is_empty() {
                        "No open issues"
                    } else {
                        ""
                    };
                    self.apply_session_tickets_update(
                        sid,
                        Path::new(cwd),
                        IssuesRefresh {
                            tickets,
                            empty_message: empty_message.to_owned(),
                        },
                        updated,
                    );
                }
                Err(err) => eprintln!("Invalid ticket snapshot: {err}"),
            }
        }
    }

    /// Applies owner-projected auth providers (`agy`, `gh`, `tailscale`) merged with
    /// any live `owo-authd` profiles into the Top Bar & Fleet Auth popover.
    pub fn apply_cli_auth_providers(&mut self, providers: Vec<AuthProviderSummary>) {
        self.cli_auth_providers = providers;
        self.sync_live_auth_providers();
    }

    /// Applies a live `owo-authd` `auth.list` payload into the Top Bar & Fleet Auth popover.
    pub fn apply_auth_list(&mut self, auth_map: &Map<String, Value>) {
        self.authd_online = true;
        self.authd_providers = map_auth_list_to_providers(auth_map, current_unix_ms());
        if let Some(arr) = auth_map.get("enabled_providers").and_then(Value::as_array) {
            self.shell
                .settings_mut()
                .sync_available_auth_providers(arr.iter().filter_map(Value::as_str));
        }
        self.sync_live_auth_providers();

        let active_session = self.shell.left_rail().active_session_id().to_owned();
        let server_handoff = auth_map
            .get("pending_handoffs")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find_map(|item| {
                    let obj = item.as_object()?;
                    if obj.get("status").and_then(Value::as_str) == Some("pending_confirm") {
                        parse_pending_handoff_from_authd(obj, &active_session)
                    } else {
                        None
                    }
                })
            });
        if let Some(handoff) = server_handoff {
            self.shell
                .top_bar_mut()
                .apply_auth_handoff_from_authd(handoff);
        } else if self
            .shell
            .top_bar()
            .pending_handoff
            .as_ref()
            .is_some_and(|h| h.handoff_id.is_some())
        {
            self.shell.top_bar_mut().cancel_pending_handoff();
        }
    }

    /// Applies a live `owo-authd` `auth.switch` RPC response into `TopBarState` without
    /// fabricating local confirmation state.
    pub fn apply_auth_switch_result(&mut self, result: &Map<String, Value>) {
        self.authd_online = true;
        let status = result
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if status == "awaiting_confirmation" {
            if let Some(handoff_obj) = result.get("handoff").and_then(Value::as_object) {
                let active_session = self.shell.left_rail().active_session_id().to_owned();
                if let Some(handoff) =
                    parse_pending_handoff_from_authd(handoff_obj, &active_session)
                {
                    self.shell
                        .top_bar_mut()
                        .apply_auth_handoff_from_authd(handoff);
                }
            }
            return;
        }
        if result.get("applied").and_then(Value::as_bool) == Some(true) {
            self.shell.top_bar_mut().cancel_pending_handoff();
            if let (Some(prov), Some(target)) = (
                result.get("provider").and_then(Value::as_str),
                result.get("target_profile").and_then(Value::as_str),
            ) {
                if let Some(slot) = self
                    .shell
                    .top_bar_mut()
                    .auth_providers
                    .iter_mut()
                    .find(|p| p.id.eq_ignore_ascii_case(prov) || (prov == "gh" && p.id == "github"))
                {
                    slot.profile = target.to_owned();
                    slot.status = AuthProviderStatus::Fresh;
                }
            }
        }
    }

    /// Applies a live `owo-authd` `auth.switch_confirm` RPC response into `TopBarState`.
    pub fn apply_auth_switch_confirm_result(&mut self, result: &Map<String, Value>) {
        self.authd_online = true;
        self.shell.top_bar_mut().cancel_pending_handoff();
        if result.get("applied").and_then(Value::as_bool) == Some(true) {
            if let (Some(prov), Some(target)) = (
                result.get("provider").and_then(Value::as_str),
                result.get("target_profile").and_then(Value::as_str),
            ) {
                if let Some(slot) = self
                    .shell
                    .top_bar_mut()
                    .auth_providers
                    .iter_mut()
                    .find(|p| p.id.eq_ignore_ascii_case(prov) || (prov == "gh" && p.id == "github"))
                {
                    slot.profile = target.to_owned();
                    slot.status = AuthProviderStatus::Fresh;
                }
            }
        }
    }

    fn sync_live_auth_providers(&mut self) {
        let merged = merge_auth_providers(&self.cli_auth_providers, &self.authd_providers);
        if !merged.is_empty() {
            self.shell
                .settings_mut()
                .sync_available_auth_providers(merged.iter().map(|p| p.id.as_str()));
        }
        self.shell
            .top_bar_mut()
            .apply_live_auth_providers(merged, self.authd_online);
    }

    /// Applies a live `owo-speak` `speak.dictation_list` payload into the Right Panel Speak tab.
    pub fn apply_speak_dictations(&mut self, speak_map: &Map<String, Value>) {
        let dictations = map_speak_dictations(speak_map, current_unix_ms());
        let rp = self.shell.right_panel_mut();
        rp.speak_online = true;
        rp.dictations = dictations;
    }

    /// Applies authoritative `owo-ptyd` `folder_list` entries into the left rail, preserving only
    /// UI `collapsed` state.
    pub fn apply_live_ptyd_folders(&mut self, folder_map: &Map<String, Value>) {
        let folders = map_ptyd_folders(folder_map);
        self.shell.apply_live_ptyd_folders(&folders);
    }

    /// Hydrates existing live `owo-ptyd` sessions from `session_list` for seamless `owo-mux`
    /// hot-reload and live refresh (including 0-session close-all). Returns `true` if >= 1 live
    /// session was found.
    pub fn apply_live_ptyd_sessions(&mut self, ptyd_map: &Map<String, Value>) -> bool {
        self.apply_live_ptyd_sessions_inner(ptyd_map, true)
    }

    fn apply_live_ptyd_sessions_inner(
        &mut self,
        ptyd_map: &Map<String, Value>,
        clear_if_empty: bool,
    ) -> bool {
        let Some(items) = ptyd_map.get("sessions").and_then(Value::as_array) else {
            eprintln!("Ignoring incomplete PTY session list");
            return false;
        };
        {
            let all_ids = items.iter().filter_map(|item| {
                let obj = item.as_object()?;
                let rec = obj.get("session").and_then(Value::as_object).unwrap_or(obj);
                rec.get("session_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            });
            self.shell
                .left_rail_mut()
                .bump_next_session_seq_past(all_ids);
        }
        let mut sessions = map_ptyd_sessions(ptyd_map, self.shell.local_hostname());
        if sessions.is_empty() {
            if !clear_if_empty {
                self.shell.clear_pending_workspace_restore();
                return false;
            }
            // If `ptyd` restarted and preserved the active session as a detached (`live: false`)
            // DB record (rather than deleting it via `session_close` or starting with an empty DB),
            // retain the active session mapping for `artifact_list` while marking it detached so
            // Mux does not loop `stream.open` against a dead PTY.
            let active_ui = self.shell.left_rail().active_session_id().to_owned();
            let active_preserved_detached = !active_ui.is_empty()
                && self.pty_id_by_session.contains_key(&active_ui)
                && items.iter().any(|item| {
                    let Some(obj) = item.as_object() else {
                        return false;
                    };
                    let rec = obj.get("session").and_then(Value::as_object).unwrap_or(obj);
                    rec.get("session_id").and_then(Value::as_str) == Some(active_ui.as_str())
                        && !obj.get("live").and_then(Value::as_bool).unwrap_or(false)
                });
            if active_preserved_detached {
                self.detached_pty_ids.insert(active_ui);
                return false;
            }
        }
        let live_ids: std::collections::HashSet<&str> =
            sessions.iter().map(|s| s.session_id.as_str()).collect();
        self.detached_pty_ids
            .retain(|id| !live_ids.contains(id.as_str()));
        self.pty_id_by_session
            .retain(|k, _| live_ids.contains(k.as_str()));
        self.session_activity
            .retain(|k, _| live_ids.contains(k.as_str()));
        self.ptyd_session_link_states
            .retain(|k, _| live_ids.contains(k.as_str()));
        self.ptyd_session_hosts
            .retain(|k, _| live_ids.contains(k.as_str()));
        self.live_probed_cwds
            .retain(|k, _| live_ids.contains(k.as_str()));
        self.osc7_cwds
            .retain(|k| live_ids.contains(k.as_str()));
        self.ptyd_reported_cwds
            .retain(|k, _| live_ids.contains(k.as_str()));
        self.explicit_ptyd_cwd_baselines
            .retain(|k, _| live_ids.contains(k.as_str()));
        self.pending_probed_set_cwds
            .retain(|k, _| live_ids.contains(k.as_str()));
        let prev_pids: HashMap<String, Option<u32>> = self
            .ptyd_session_targets
            .iter()
            .map(|t| (t.session_id.clone(), t.child_pid))
            .collect();
        for s in &sessions {
            if !s.live || prev_pids.get(&s.session_id).is_some_and(|p| *p != s.child_pid) {
                self.clear_session_cwd_tracking(&s.session_id);
            }
        }
        if let Some(ref cur_live) = self.live_pty_session_id {
            if !live_ids.contains(cur_live.as_str()) {
                self.live_pty_session_id = sessions.first().map(|s| s.session_id.clone());
            }
        }

        let now_ms = self.clock.now_ms();
        let local_host = self.shell.local_hostname().to_owned();
        for s in &sessions {
            self.pty_id_by_session
                .insert(s.session_id.clone(), s.session_id.clone());
            self.ptyd_session_link_states
                .insert(s.session_id.clone(), s.link_state);
            if !s.host.is_empty() && !s.host.eq_ignore_ascii_case("local") && s.host != local_host {
                self.ptyd_session_hosts
                    .insert(s.session_id.clone(), s.host.clone());
            } else {
                self.ptyd_session_hosts.remove(&s.session_id);
            }
            let entry =
                self.session_activity
                    .entry(s.session_id.clone())
                    .or_insert(SessionPtyActivity {
                        last_output_ms: now_ms,
                        last_bell_count: 0,
                        last_screen_generation: 0,
                        last_telemetry_scan_ms: None,
                        telemetry_scan_dirty: false,
                        ever_attached: false,
                        needs_attention: false,
                        pty_error: false,
                        activity_signal: AgentActivitySignal::Neutral,
                        explicit_vt_status: None,
                        layer_a_ctx_ms: None,
                        last_emitted_status: None,
                        last_output_reaction_ms: None,
                        last_output_reaction_hash: None,
                    });
            if s.disconnected || !s.live {
                entry.pty_error = true;
                entry.needs_attention = false;
            } else if !entry.ever_attached {
                entry.pty_error = false;
            }
        }
        // Build LiveDataPoller targets BEFORE mutating `s.cwd`, and omit `child_pid` on
        // remote/offline sessions so background probing never inspects unrelated local PIDs.
        let poll_targets: Vec<SessionPollTarget> = sessions
            .iter()
            .map(|s| {
                let local_live =
                    s.live && !s.disconnected && self.is_local_connected_session(&s.session_id);
                SessionPollTarget {
                    session_id: s.session_id.clone(),
                    child_pid: local_live.then_some(s.child_pid).flatten(),
                    cwd: s.cwd.clone(),
                    command: s.command.clone(),
                    agent_profile: s.agent_profile.clone(),
                    explicit_telemetry_active: self
                        .shell
                        .has_explicit_session_telemetry(&s.session_id),
                }
            })
            .collect();
        self.ptyd_session_targets = poll_targets.clone();
        if let Some(ref poller) = self.live_poller {
            poller.set_session_targets(poll_targets);
        }
        for s in &mut sessions {
            let prev_ptyd_cwd = self.ptyd_reported_cwds.get(&s.session_id).cloned();
            let raw_ptyd_cwd = s.cwd.clone();
            if let Some(ref cwd) = raw_ptyd_cwd {
                self.ptyd_reported_cwds
                    .insert(s.session_id.clone(), cwd.clone());
            } else {
                self.ptyd_reported_cwds.remove(&s.session_id);
            }
            if !s.live
                || s.disconnected
                || !self.is_local_connected_session(&s.session_id)
                || self.osc7_cwds.contains(&s.session_id)
                || raw_ptyd_cwd.as_deref().is_some_and(is_workspace_uri)
            {
                continue;
            }
            let probed_raw = s.child_pid.and_then(|pid| (self.process_cwd_probe)(pid));
            match probed_raw {
                Some(path) if path.is_absolute() && !is_placeholder_cwd(&path) => {
                    if self
                        .explicit_ptyd_cwd_baselines
                        .get(&s.session_id)
                        .is_some_and(|b| paths_same_dir(b, &path))
                    {
                        continue;
                    }
                    if let Some(raw) = raw_ptyd_cwd.as_ref().filter(|r| !is_placeholder_cwd(r)) {
                        if paths_same_dir(raw, &path) {
                            self.explicit_ptyd_cwd_baselines.remove(&s.session_id);
                            self.live_probed_cwds
                                .insert(s.session_id.clone(), raw.clone());
                            continue;
                        }
                        // Trust ptyd's authoritative non-placeholder CWD on cold start, independent
                        // ptyd CWD change (CLI/MCP `session_set_cwd`, ptyd OSC 7, `tcgetpgrp`), or
                        // when ptyd matches a descendant agent's probed CWD; baseline `child_pid`
                        // so only a future real `cd` overrides it.
                        let ptyd_authoritative = prev_ptyd_cwd
                            .as_deref()
                            .is_none_or(|prev| !paths_same_dir(prev, raw))
                            || self
                                .live_probed_cwds
                                .get(&s.session_id)
                                .is_some_and(|p| paths_same_dir(p, raw));
                        if ptyd_authoritative {
                            self.explicit_ptyd_cwd_baselines
                                .insert(s.session_id.clone(), path);
                            self.live_probed_cwds.remove(&s.session_id);
                            continue;
                        }
                    }
                    self.explicit_ptyd_cwd_baselines.remove(&s.session_id);
                    let old_ws = raw_ptyd_cwd.as_deref().map(workspace_name_from_cwd);
                    if s.workspace.is_empty()
                        || s.workspace == "shell"
                        || s.workspace == "/"
                        || old_ws.as_deref() == Some(s.workspace.as_str())
                    {
                        s.workspace = workspace_name_from_cwd(&path);
                    }
                    let probed_str = path.to_string_lossy().into_owned();
                    self.live_probed_cwds
                        .insert(s.session_id.clone(), path.clone());
                    s.cwd = Some(path);
                    self.pending_probed_set_cwds
                        .insert(s.session_id.clone(), probed_str);
                }
                Some(_) => {
                    // Process genuinely moved to `/`; clear stale fallback cache.
                    self.live_probed_cwds.remove(&s.session_id);
                    self.explicit_ptyd_cwd_baselines.remove(&s.session_id);
                }
                None => {
                    if raw_ptyd_cwd.as_deref().is_none_or(is_placeholder_cwd) {
                        if let Some(cached) = self.live_probed_cwds.get(&s.session_id).cloned() {
                            if s.workspace.is_empty()
                                || s.workspace == "shell"
                                || s.workspace == "/"
                            {
                                s.workspace = workspace_name_from_cwd(&cached);
                            }
                            s.cwd = Some(cached);
                        }
                    }
                }
            }
        }
        let ptyd_pinned: HashSet<String> = items
            .iter()
            .filter_map(|item| {
                let obj = item.as_object()?;
                if !obj.get("live").and_then(Value::as_bool).unwrap_or(false)
                    || !obj.get("title_pinned").and_then(Value::as_bool).unwrap_or(false)
                {
                    return None;
                }
                let rec = obj.get("session").and_then(Value::as_object).unwrap_or(obj);
                rec.get("session_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .collect();
        self.shell.set_pending_ptyd_pinned_ids(ptyd_pinned);
        self.shell.hydrate_live_pty_sessions(&sessions);
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if !obj.get("live").and_then(Value::as_bool).unwrap_or(false) {
                continue;
            }
            let rec = obj.get("session").and_then(Value::as_object).unwrap_or(obj);
            let Some(sid) = rec
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let title = rec.get("title").and_then(Value::as_str);
            let dynamic_title = obj.get("dynamic_title").and_then(Value::as_str);
            let active_command = obj.get("active_command").and_then(Value::as_str);
            let title_pinned = obj
                .get("title_pinned")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if self.shell.apply_ptyd_session_title_metadata(
                sid,
                title,
                dynamic_title,
                active_command,
                title_pinned,
            ) {
                self.pending_session_status_dirty = true;
            }
        }
        self.apply_ptyd_link_states();
        let _ = self.sync_active_session_scope();
        let _ = self.sync_live_session_statuses(0);
        !sessions.is_empty()
    }

    /// Safely samples local host CPU, RAM, and SSD telemetry into the `#v16Telemetry` strip and
    /// System Monitor gauges (fail-closed on any OS error; never panics).
    pub fn sample_local_telemetry(&mut self) {
        let cpu = sample_cpu_cores(&mut self.prev_cpu_ticks);
        let memory = sample_memory();
        let volumes = sample_volumes();
        self.apply_system_metrics(cpu, memory, volumes);
    }

    /// Ingests an `owod` `config.schema` response (`{ "fields": [...] }`) into `SettingsViewState`,
    /// preserving built-in Mux controls and existing valid values.
    pub fn apply_config_schema(&mut self, schema_map: &Map<String, Value>) -> usize {
        self.shell
            .settings_mut()
            .ingest_config_schema(&Value::Object(schema_map.clone()))
            .unwrap_or(0)
    }

    /// Ingests an `owod` `service.component.list` response into `SettingsViewState` (via inline
    /// `settings_meta` or bounded safe reads of `manifest_path` `owo-component.json` files) and
    /// populates discovered plugin launch slots in the live Session Picker.
    pub fn apply_component_list(&mut self, list_map: &Map<String, Value>) -> usize {
        let Some(items) = list_map.get("components").and_then(Value::as_array) else {
            return 0;
        };
        self.discovered_component_plugins.clear();
        self.component_health_meta.clear();
        let mut settings_added = 0usize;
        let mut saw_buddy_component = false;
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let service_id = obj
                .get("service_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if service_id.is_empty() {
                continue;
            }
            if service_id == "buddy" {
                saw_buddy_component = true;
            }
            let manifest_from_disk = if obj.get("settings_meta").is_none() {
                obj.get("manifest_path")
                    .and_then(Value::as_str)
                    .and_then(read_bounded_component_manifest)
            } else {
                None
            };
            if obj.get("settings_meta").is_some() {
                if let Ok(n) = self.shell.settings_mut().ingest_component_manifest(item) {
                    settings_added = settings_added.saturating_add(n);
                }
            } else if let Some(ref disk_manifest) = manifest_from_disk {
                if disk_manifest.get("settings_meta").is_some() {
                    if let Ok(n) = self
                        .shell
                        .settings_mut()
                        .ingest_component_manifest(disk_manifest)
                    {
                        settings_added = settings_added.saturating_add(n);
                    }
                }
            }

            let comp_display_name = obj
                .get("display_name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    manifest_from_disk
                        .as_ref()
                        .and_then(|m| m.get("name"))
                        .and_then(Value::as_str)
                })
                .unwrap_or(service_id)
                .to_owned();
            let comp_version = obj
                .get("version")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    manifest_from_disk
                        .as_ref()
                        .and_then(|m| m.get("version"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .map(ToOwned::to_owned);
            let comp_state = obj
                .get("state")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            self.component_health_meta.insert(
                service_id.to_owned(),
                ComponentHealthMeta {
                    service_id: service_id.to_owned(),
                    display_name: comp_display_name.clone(),
                    version: comp_version,
                    state: comp_state,
                },
            );

            if !is_core_infra_service(service_id) {
                let display_name = comp_display_name;
                let description = obj
                    .get("description")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        manifest_from_disk
                            .as_ref()
                            .and_then(|m| m.get("description"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("")
                    .to_owned();
                let launch_action = obj
                    .get("launch_action")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned);
                let running = obj
                    .get("state")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("running"));
                self.discovered_component_plugins.insert(
                    service_id.to_owned(),
                    LivePluginSlot {
                        service_id: service_id.to_owned(),
                        display_name,
                        description,
                        launch_action,
                        running,
                    },
                );
            }
        }
        if saw_buddy_component && !self.shell.buddy_installed() {
            self.set_buddy_installed(true);
        }
        self.sync_live_plugin_slots();
        self.refresh_monitor_health_and_surfaces();
        settings_added
    }

    /// Applies an `owod` `service.discover` response (`{ "products": [...] }`), populating
    /// launchable plugin/studio slots for non-core services that expose surfaces or commands.
    pub fn apply_service_discover(&mut self, discover_map: &Map<String, Value>) -> usize {
        let Some(products) = discover_map.get("products").and_then(Value::as_array) else {
            return 0;
        };
        self.discovered_service_plugins.clear();
        for prod in products {
            let Some(obj) = prod.as_object() else {
                continue;
            };
            let service_id = obj
                .get("service_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if service_id.is_empty() || is_core_infra_service(service_id) {
                continue;
            }
            let abilities = obj.get("abilities").and_then(Value::as_object);
            let surfaces = abilities
                .and_then(|a| a.get("surfaces"))
                .and_then(Value::as_array);
            let commands = abilities
                .and_then(|a| a.get("commands"))
                .and_then(Value::as_array);
            let has_surfaces = surfaces.is_some_and(|s| !s.is_empty());
            let has_commands = commands.is_some_and(|c| !c.is_empty());
            if !has_surfaces && !has_commands {
                continue;
            }
            let first_surface = surfaces.and_then(|s| s.first()).and_then(Value::as_object);
            let display_name = first_surface
                .and_then(|s| s.get("title"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(service_id)
                .to_owned();
            let description = first_surface
                .and_then(|s| s.get("description"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let launch_action = commands.and_then(|cmds| {
                cmds.iter()
                    .filter_map(|c| c.get("name").and_then(Value::as_str))
                    .find_map(|name| {
                        let suffix = name.strip_prefix(&format!("{service_id}.")).unwrap_or(name);
                        matches!(suffix, "open" | "launch" | "studio").then(|| suffix.to_owned())
                    })
            });
            let running = obj.get("online").and_then(Value::as_bool).unwrap_or(true);
            self.discovered_service_plugins.insert(
                service_id.to_owned(),
                LivePluginSlot {
                    service_id: service_id.to_owned(),
                    display_name,
                    description,
                    launch_action,
                    running,
                },
            );
        }
        let count = self.discovered_service_plugins.len();
        self.sync_live_plugin_slots();
        count
    }

    /// Applies an `owo-ptyd` `box_status` response (`{ "boxes": [...] }`) to populate live
    /// SSH / AWS SSM remote host slots in the Session Picker (zero hardcoded fake hosts).
    pub fn apply_ptyd_boxes(&mut self, boxes_map: &Map<String, Value>) -> usize {
        let Some(boxes) = boxes_map.get("boxes").and_then(Value::as_array) else {
            return 0;
        };
        self.ptyd_remote_hosts.clear();
        for item in boxes {
            if let Some(obj) = item.as_object() {
                if let Some(hid) = obj
                    .get("host_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let ls = parse_ptyd_link_state(obj.get("link_state").and_then(Value::as_str));
                    self.ptyd_box_link_states.insert(hid.to_owned(), ls);
                }
            }
            if let Some(slot) = parse_remote_host_slot(item) {
                self.ptyd_remote_hosts.insert(slot.host_id.clone(), slot);
            }
        }
        let count = self.ptyd_remote_hosts.len();
        self.sync_live_remote_hosts();
        self.apply_ptyd_link_states();
        count
    }

    /// Returns the remote `host_id` backing `session_id` when it targets a non-local box.
    #[must_use]
    pub fn remote_host_id_for_session(&self, session_id: &str) -> Option<String> {
        if let Some(hid) = self.ptyd_session_hosts.get(session_id) {
            if !hid.is_empty() && !hid.eq_ignore_ascii_case("local") {
                return Some(hid.clone());
            }
        }
        let local_host = self.shell.local_hostname();
        let sess = self
            .shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == session_id)?;
        let host = sess.host.trim();
        if host.is_empty() || host.eq_ignore_ascii_case("local") || host == local_host {
            return None;
        }
        if self.ptyd_remote_hosts.contains_key(host)
            || self.config_remote_hosts.contains_key(host)
            || self.ptyd_box_link_states.contains_key(host)
            || self.shell.is_live_workspace()
        {
            return Some(host.to_owned());
        }
        None
    }

    /// Applies an `owo-ptyd` `overview` `StateTable` projection (`sessions[]` + `boxes[]`)
    /// onto `left_rail` session tiles and the active terminal pane without optimistic override.
    pub fn apply_ptyd_overview(&mut self, obj: &Map<String, Value>) {
        if let Some(boxes) = obj.get("boxes").and_then(Value::as_array) {
            for item in boxes {
                if let Some(bobj) = item.as_object() {
                    if let Some(hid) = bobj
                        .get("host_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let ls =
                            parse_ptyd_link_state(bobj.get("link_state").and_then(Value::as_str));
                        self.ptyd_box_link_states.insert(hid.to_owned(), ls);
                    }
                }
                if let Some(slot) = parse_remote_host_slot(item) {
                    self.ptyd_remote_hosts.insert(slot.host_id.clone(), slot);
                }
            }
            self.sync_live_remote_hosts();
        }
        if let Some(sessions) = obj.get("sessions").and_then(Value::as_array) {
            for item in sessions {
                let Some(sobj) = item.as_object() else {
                    continue;
                };
                let Some(sid) = sobj
                    .get("id")
                    .or_else(|| sobj.get("session_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let host_id = sobj
                    .get("host_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(hid) = host_id {
                    if !hid.eq_ignore_ascii_case("local") {
                        self.ptyd_session_hosts
                            .insert(sid.to_owned(), hid.to_owned());
                    }
                }
                let link_state = match sobj.get("link_state").and_then(Value::as_str) {
                    Some(raw) => parse_ptyd_link_state(Some(raw)),
                    None => host_id
                        .and_then(|hid| self.ptyd_box_link_states.get(hid).copied())
                        .unwrap_or(SessionLinkState::Connected),
                };
                self.ptyd_session_link_states
                    .insert(sid.to_owned(), link_state);
                if let Some(act) = self.session_activity.get_mut(sid) {
                    act.pty_error = link_state == SessionLinkState::Disconnected;
                }
                let is_remote = host_id.is_some_and(|h| !h.eq_ignore_ascii_case("local"))
                    || self.ptyd_session_hosts.contains_key(sid);
                let is_explicit = sobj
                    .get("telemetry_source")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("explicit"));
                let has_explicit_tele = self.shell.has_explicit_session_telemetry(sid);
                let existing_slug = self
                    .shell
                    .left_rail()
                    .sessions()
                    .iter()
                    .find(|s| s.id == sid)
                    .map(|s| normalize_agent_slug(&s.agent_type));
                if let Some(profile) = sobj
                    .get("agent")
                    .or_else(|| sobj.get("agent_profile"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let incoming_slug = normalize_agent_slug(profile);
                    // Do not let `owo-ptyd` (which lacks descendant `ps` unwrapping for
                    // wrapped node/bun/python agents) downgrade a Mux-detected or explicit agent profile.
                    let would_downgrade = incoming_slug == "shell"
                        && (has_explicit_tele
                            || existing_slug.as_deref().is_some_and(|prev| prev != "shell"));
                    if !would_downgrade {
                        if has_explicit_tele {
                            let _ = self
                                .shell
                                .left_rail_mut()
                                .set_session_agent_profile(sid, profile);
                        } else {
                            let _ = self.shell.set_session_agent_profile(sid, profile);
                        }
                        if incoming_slug == "shell"
                            || existing_slug
                                .as_deref()
                                .is_some_and(|prev| prev != incoming_slug)
                        {
                            if let Some(act) = self.session_activity.get_mut(sid) {
                                act.layer_a_ctx_ms = None;
                            }
                        }
                    }
                }
                let pinned_title = sobj.get("title").and_then(Value::as_str);
                let dynamic_title = sobj.get("dynamic_title").and_then(Value::as_str);
                let title_pinned = sobj
                    .get("title_pinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if self.shell.apply_ptyd_session_title_metadata(
                    sid,
                    pinned_title,
                    dynamic_title,
                    None,
                    title_pinned,
                ) {
                    self.pending_session_status_dirty = true;
                }
                // Explicit telemetry (`telemetry_source == "explicit"`) applies for both local and
                // remote sessions regardless of `GenericShellProfile`. Legacy non-explicit overview
                // `ctx_pct` remains remote-only when Layer A is stale.
                if is_explicit {
                    if let Some(ctx) = sobj
                        .get("ctx_pct")
                        .and_then(Value::as_u64)
                        .filter(|&v| v <= 100)
                        .and_then(|v| u8::try_from(v).ok())
                    {
                        if !has_explicit_tele {
                            let _ = self.shell.set_session_ctx_pct(sid, ctx);
                        }
                    }
                } else if is_remote && !has_explicit_tele {
                    if let Some(ctx) = sobj
                        .get("ctx_pct")
                        .and_then(Value::as_u64)
                        .and_then(|v| u8::try_from(v.min(100)).ok())
                    {
                        let current_supports_ctx = self
                            .session_canonical_profile(sid)
                            .and_then(profile_by_id)
                            .is_some_and(|p| p.capabilities().supports_ctx);
                        if !self.is_layer_a_ctx_fresh(sid) && current_supports_ctx {
                            let _ = self.shell.set_session_ctx_pct(sid, ctx);
                        }
                    }
                }
            }
        }
        self.apply_ptyd_link_states();
    }

    fn sync_poller_explicit_flags(&mut self) {
        let mut changed = false;
        for target in &mut self.ptyd_session_targets {
            let active = self.shell.has_explicit_session_telemetry(&target.session_id);
            if target.explicit_telemetry_active != active {
                target.explicit_telemetry_active = active;
                changed = true;
            }
        }
        if changed {
            if let Some(ref poller) = self.live_poller {
                poller.set_session_targets(self.ptyd_session_targets.clone());
            }
        }
    }

    fn apply_explicit_status_to_rail(&mut self, sid: &str, status: SessionStatus) {
        let current = self
            .shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == sid)
            .map(|s| (s.link_state, s.is_disconnected()));
        if let Some((ls, disc)) = current {
            if !disc
                && self
                    .shell
                    .left_rail_mut()
                    .set_session_live_status(sid, status, ls, false)
            {
                self.pending_session_status_dirty = true;
            }
        }
    }

    fn reset_untracked_session_status_on_clear(&mut self, sid: &str) {
        if !self.session_activity.contains_key(sid) {
            self.apply_explicit_status_to_rail(sid, SessionStatus::Idle);
        }
    }

    fn can_store_explicit_telemetry_for(&self, sid: &str) -> bool {
        self.shell.has_explicit_session_telemetry(sid)
            || self.shell.explicit_telemetry_session_ids().len() < MAX_EXPLICIT_TELEMETRY_SESSIONS
            || self
                .shell
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == sid)
    }

    /// Applies an `owo-ptyd` `telemetry` (`ptyd.telemetry`) `StateTable` snapshot for both local
    /// and remote sessions regardless of `GenericShellProfile`, failing closed on invalid entries
    /// and reconciling explicit clears cleanly.
    pub fn apply_ptyd_telemetry(&mut self, removed: bool, payload: Option<&Map<String, Value>>) {
        if removed {
            let prev_ids = self.shell.explicit_telemetry_session_ids();
            if self.shell.clear_all_explicit_session_telemetry() {
                self.pending_session_status_dirty = true;
            }
            for sid in prev_ids {
                self.reset_untracked_session_status_on_clear(&sid);
            }
            self.last_ptyd_usage_session = None;
            self.sync_poller_explicit_flags();
            let _ = self.sync_live_session_statuses(0);
            return;
        }
        let Some(obj) = payload else {
            return;
        };
        let truncated = match obj.get("truncated") {
            None => false,
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => return,
            },
        };
        let Some(sessions_map) = obj.get("sessions").and_then(Value::as_object) else {
            return;
        };
        let session_count = obj.get("session_count").and_then(Value::as_u64);
        let mut seen: HashSet<String> = HashSet::new();
        for (sid, val) in sessions_map {
            let sid_trimmed = sid.trim();
            if !is_valid_telemetry_session_id(sid_trimmed) {
                continue;
            }
            // Mark valid session IDs as present before entry validation so a malformed update
            // fails closed without wiping prior valid telemetry for that session.
            seen.insert(sid_trimmed.to_owned());
            if !self.can_store_explicit_telemetry_for(sid_trimmed) {
                continue;
            }
            let Ok(mut tele) = serde_json::from_value::<SessionTelemetry>(val.clone()) else {
                continue;
            };
            tele.source = TelemetrySource::Explicit;
            let Ok(valid) = tele.validate_and_normalize() else {
                continue;
            };
            let status_opt = valid.status.and_then(explicit_status_to_session_status);
            if self
                .shell
                .set_session_explicit_telemetry(sid_trimmed, valid)
            {
                self.pending_session_status_dirty = true;
            }
            if let Some(st) = status_opt {
                self.apply_explicit_status_to_rail(sid_trimmed, st);
            } else {
                self.reset_untracked_session_status_on_clear(sid_trimmed);
            }
        }
        if !truncated || session_count == Some(0) {
            for existing_sid in self.shell.explicit_telemetry_session_ids() {
                if !seen.contains(&existing_sid) {
                    if self.shell.clear_session_explicit_telemetry(&existing_sid) {
                        self.pending_session_status_dirty = true;
                    }
                    self.reset_untracked_session_status_on_clear(&existing_sid);
                    if self.last_ptyd_usage_session.as_deref() == Some(existing_sid.as_str()) {
                        self.last_ptyd_usage_session = None;
                    }
                }
            }
        }
        self.sync_poller_explicit_flags();
        let _ = self.sync_live_session_statuses(0);
    }

    /// Applies an `owo-ptyd` `usage` (`ptyd.usage`) `StateTable` summary for both local and remote
    /// sessions regardless of `GenericShellProfile`, failing closed on malformed fields and
    /// handling `clear: true` and `ctx_pct: null` cleanly.
    pub fn apply_ptyd_usage(&mut self, removed: bool, payload: Option<&Map<String, Value>>) {
        if removed {
            if let Some(sid) = self.last_ptyd_usage_session.take() {
                if self.shell.clear_session_explicit_telemetry(&sid) {
                    self.pending_session_status_dirty = true;
                }
                self.reset_untracked_session_status_on_clear(&sid);
                self.sync_poller_explicit_flags();
                let _ = self.sync_live_session_statuses(0);
            }
            return;
        }
        let Some(obj) = payload else {
            return;
        };
        let is_clear = match obj.get("clear") {
            None => false,
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => return,
            },
        };
        let explicit_sid = match obj.get("session_id") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                Some(s) if is_valid_telemetry_session_id(s) => Some(s),
                _ => return,
            },
        };
        if is_clear {
            if let Some(sid) = explicit_sid {
                if self.shell.clear_session_explicit_telemetry(sid) {
                    self.pending_session_status_dirty = true;
                }
                self.reset_untracked_session_status_on_clear(sid);
                if self.last_ptyd_usage_session.as_deref() == Some(sid) {
                    self.last_ptyd_usage_session = None;
                }
            } else {
                // `ptyd.usage` emits `{ clear: true, session_id: null }` only when ALL explicit
                // telemetry has cleared — clear every tracked explicit session cleanly.
                let prev_ids = self.shell.explicit_telemetry_session_ids();
                self.last_ptyd_usage_session = None;
                if self.shell.clear_all_explicit_session_telemetry() {
                    self.pending_session_status_dirty = true;
                }
                for sid in prev_ids {
                    self.reset_untracked_session_status_on_clear(&sid);
                }
            }
            self.sync_poller_explicit_flags();
            let _ = self.sync_live_session_statuses(0);
            return;
        }

        let sid = explicit_sid
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.shell.left_rail().active_session_id().to_owned());
        if !is_valid_telemetry_session_id(&sid) || !self.can_store_explicit_telemetry_for(&sid) {
            return;
        }
        let incoming_ts = match obj.get("updated_unix_ms") {
            None => 0,
            Some(v) => match v.as_u64() {
                Some(ts) => ts,
                None => return,
            },
        };
        if let Some(existing) = self.shell.session_telemetry(&sid) {
            if existing.updated_unix_ms > 0
                && incoming_ts > 0
                && existing.updated_unix_ms >= incoming_ts
            {
                self.last_ptyd_usage_session = Some(sid);
                return;
            }
        }

        let parse_opt_str = |key: &str| -> Result<Option<String>, ()> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => match v.as_str() {
                    Some(s) => {
                        let t = s.trim();
                        Ok((!t.is_empty()).then(|| t.to_owned()))
                    }
                    None => Err(()),
                },
            }
        };
        let parse_opt_pct = |key: &str| -> Result<Option<u8>, ()> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => v
                    .as_u64()
                    .filter(|&n| n <= 100)
                    .and_then(|n| u8::try_from(n).ok())
                    .map(Some)
                    .ok_or(()),
            }
        };

        let Ok(agent) = parse_opt_str("agent") else {
            return;
        };
        let Ok(provider) = parse_opt_str("provider") else {
            return;
        };
        let Ok(model) = parse_opt_str("model") else {
            return;
        };
        let Ok(ctx_pct) = parse_opt_pct("ctx_pct") else {
            return;
        };
        let Ok(five_h) = parse_opt_pct("window_5h_pct") else {
            return;
        };
        let Ok(seven_d) = parse_opt_pct("window_7d_pct") else {
            return;
        };
        let cost_usd = match obj.get("cost_usd") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_f64() {
                Some(c) => Some(c),
                None => return,
            },
        };
        let tokens = match obj.get("tokens") {
            None | Some(Value::Null) => None,
            Some(v) => match serde_json::from_value::<TokenUsage>(v.clone()) {
                Ok(tok) => Some(tok),
                Err(_) => return,
            },
        };
        let status = match obj.get("status") {
            None | Some(Value::Null) => None,
            Some(v) => match serde_json::from_value::<OscProgramStatusState>(v.clone()) {
                Ok(st) => Some(st),
                Err(_) => return,
            },
        };

        // Preserve only non-usage fields from any prior `ptyd.telemetry` record; usage fields
        // (`ctx_pct`, `tokens`, `cost_usd`, `status`, `window_*_pct`) follow the fresh projection
        // so omitted fields clear cleanly and `ctx_pct: null` is never resurrected by stale tokens.
        let prev = self.shell.session_telemetry(&sid);
        let quota = if five_h.is_some() || seven_d.is_some() {
            let prov = provider
                .clone()
                .or_else(|| agent.clone())
                .unwrap_or_else(|| "explicit".to_owned());
            let prev_q = prev.and_then(|p| p.quota.as_ref());
            Some(ProviderQuotaReading {
                provider: prov,
                five_h_pct: five_h,
                seven_d_pct: seven_d,
                pace_delta_pct: prev_q.and_then(|q| q.pace_delta_pct),
                five_h_resets_at_unix_ms: prev_q.and_then(|q| q.five_h_resets_at_unix_ms),
                seven_d_resets_at_unix_ms: prev_q.and_then(|q| q.seven_d_resets_at_unix_ms),
                five_h_reset_label: prev_q.and_then(|q| q.five_h_reset_label.clone()),
                seven_d_reset_label: prev_q.and_then(|q| q.seven_d_reset_label.clone()),
                updated_unix_ms: incoming_ts,
            })
        } else {
            None
        };

        let tele = SessionTelemetry {
            source: TelemetrySource::Explicit,
            agent,
            provider,
            model,
            ctx_pct,
            tokens,
            cost_usd,
            status,
            attention_kind: prev.and_then(|p| p.attention_kind),
            attention_message: prev.and_then(|p| p.attention_message.clone()),
            progress: prev.and_then(|p| p.progress),
            resume_id: prev.and_then(|p| p.resume_id.clone()),
            quota,
            updated_unix_ms: incoming_ts,
        };
        let Ok(mut valid) = tele.validate_and_normalize() else {
            return;
        };
        if obj.get("ctx_pct").is_some_and(Value::is_null) {
            valid.ctx_pct = None;
        }
        let status_opt = valid.status.and_then(explicit_status_to_session_status);
        if self.shell.set_session_explicit_telemetry(&sid, valid) {
            self.pending_session_status_dirty = true;
        }
        if let Some(st) = status_opt {
            self.apply_explicit_status_to_rail(&sid, st);
        } else {
            self.reset_untracked_session_status_on_clear(&sid);
        }
        self.last_ptyd_usage_session = Some(sid);
        self.sync_poller_explicit_flags();
        let _ = self.sync_live_session_statuses(0);
    }

    fn apply_ptyd_link_states(&mut self) {
        let targets: Vec<(String, SessionLinkState)> = self
            .shell
            .left_rail()
            .sessions()
            .iter()
            .filter_map(|s| {
                let ls = self
                    .ptyd_session_link_states
                    .get(&s.id)
                    .copied()
                    .or_else(|| {
                        self.ptyd_session_hosts
                            .get(&s.id)
                            .and_then(|h| self.ptyd_box_link_states.get(h))
                            .copied()
                    })
                    .or_else(|| self.ptyd_box_link_states.get(&s.host).copied())?;
                Some((s.id.clone(), ls))
            })
            .collect();
        for (sid, ls) in targets {
            let _ = self.shell.apply_session_link_state(&sid, ls);
        }
    }

    /// Applies an `owo-ptyd` `reconnect` RPC response (`BoxLinkSnapshot`) onto `left_rail` and
    /// `terminal`, returning the resulting [`SessionLinkState`].
    pub fn apply_ptyd_reconnect_result(
        &mut self,
        ui_session_id: &str,
        host_id: &str,
        result: &Map<String, Value>,
    ) -> SessionLinkState {
        let ls = parse_ptyd_link_state(result.get("link_state").and_then(Value::as_str));
        if !host_id.is_empty() {
            self.ptyd_box_link_states.insert(host_id.to_owned(), ls);
        }
        if !ui_session_id.is_empty() {
            self.ptyd_session_link_states
                .insert(ui_session_id.to_owned(), ls);
            if let Some(act) = self.session_activity.get_mut(ui_session_id) {
                act.pty_error = ls == SessionLinkState::Disconnected;
            }
        }
        self.apply_ptyd_link_states();
        ls
    }

    /// Records a failed `ptyd.reconnect` RPC by marking the box and session `Disconnected`.
    pub fn apply_ptyd_reconnect_error(&mut self, ui_session_id: &str, host_id: &str) {
        if !host_id.is_empty() {
            self.ptyd_box_link_states
                .insert(host_id.to_owned(), SessionLinkState::Disconnected);
        }
        if !ui_session_id.is_empty() {
            self.ptyd_session_link_states
                .insert(ui_session_id.to_owned(), SessionLinkState::Disconnected);
            if let Some(act) = self.session_activity.get_mut(ui_session_id) {
                act.pty_error = true;
            }
        }
        self.apply_ptyd_link_states();
    }

    /// Applies a completed `ptyd.file_push` response by pasting the uploaded remote path cleanly
    /// into the active session's attached PTY.
    pub fn apply_ptyd_file_push_result(
        &mut self,
        ui_session_id: &str,
        result: &Map<String, Value>,
    ) -> bool {
        let Some(remote_path) = result
            .get("remote_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
        else {
            return false;
        };
        if !ui_session_id.is_empty() && self.shell.left_rail().active_session_id() != ui_session_id
        {
            return false;
        }
        self.shell.insert_remote_pushed_path(remote_path);
        true
    }

    /// Applies a completed `ptyd.artifact_pull` response, caching the local path and loading its
    /// inline preview or opening it externally when appropriate.
    pub fn apply_ptyd_artifact_pull_result(
        &mut self,
        artifact_id: &str,
        result: &Map<String, Value>,
    ) -> bool {
        let Some(local_str) = result
            .get("local_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
        else {
            return false;
        };
        let local_path = PathBuf::from(local_str);
        self.pulled_artifact_paths
            .insert(artifact_id.to_owned(), local_path.clone());
        let updated = self
            .shell
            .right_panel_mut()
            .apply_pulled_artifact(artifact_id, local_path);
        if let Some(open_path) = self.shell.right_panel_mut().take_pending_artifact_open() {
            self.handle_artifact_open_request(open_path);
        }
        updated
    }

    /// Records a failed `ptyd.artifact_pull` RPC on the matching Right Panel artifact preview.
    pub fn apply_ptyd_artifact_pull_error(&mut self, artifact_id: &str, reason: &str) {
        let _ = self
            .shell
            .right_panel_mut()
            .apply_artifact_pull_error(artifact_id, reason);
    }

    /// Drains the `ptyd` session/box refresh flag set by `ptyd.link.changed` / `ptyd.session.changed`.
    pub fn take_ptyd_refresh_requested(&mut self) -> bool {
        std::mem::take(&mut self.pending_ptyd_refresh)
    }

    fn sync_live_plugin_slots(&mut self) {
        let mut merged = self.discovered_component_plugins.clone();
        for (sid, svc) in &self.discovered_service_plugins {
            if let Some(existing) = merged.get_mut(sid) {
                existing.running = existing.running || svc.running;
                if existing.launch_action.is_none() {
                    existing.launch_action = svc.launch_action.clone();
                }
                if existing.description.is_empty() && !svc.description.is_empty() {
                    existing.description = svc.description.clone();
                }
            } else {
                merged.insert(sid.clone(), svc.clone());
            }
        }
        self.shell
            .set_live_plugin_slots(merged.into_values().collect());
    }

    fn sync_live_remote_hosts(&mut self) {
        let mut merged = self.config_remote_hosts.clone();
        for (hid, live) in &self.ptyd_remote_hosts {
            merged.insert(hid.clone(), live.clone());
        }
        self.shell
            .set_live_remote_hosts(merged.into_values().collect());
    }

    /// Applies `config_kv` keys (`display.mode`, `display.palette`, `display.biome`,
    /// `display.audio`, `display.reduce_motion`/`accessibility.reduce_motion`, `mux.skin`,
    /// `mux.workspace`, `mux.buddy_gear`, `buddy.roaming`, `buddy.enabled`, `buddy.brain`)
    /// and hydrates all ingested/unknown keys into `SettingsViewState`.
    pub fn apply_config_map(
        &mut self,
        cfg: &Map<String, Value>,
    ) -> Result<DisplayMode, RenderError> {
        self.apply_config_map_with_rev(cfg, None)
    }

    fn apply_config_map_with_rev(
        &mut self,
        cfg: &Map<String, Value>,
        config_rev: Option<u64>,
    ) -> Result<DisplayMode, RenderError> {
        let now = self.clock.now_ms();
        if let Some(value) = cfg.get(CAFFEINE) {
            match serde_json::from_value(value.clone()) {
                Ok(mode) => self.caffeine.mode = mode,
                Err(err) => eprintln!("Mux ignored invalid Caffeine preference: {err}"),
            }
        }
        if let Some(enabled) = cfg.get("buddy.enabled").and_then(Value::as_bool) {
            self.set_buddy_enabled(enabled);
            let _ = self
                .shell
                .settings_mut()
                .set_value("buddy.enabled", Value::Bool(enabled), now);
        }

        if let Some(mode_str) = cfg.get("display.mode").and_then(Value::as_str) {
            let requested = match mode_str {
                "boring" => DisplayMode::Boring,
                "fun" => DisplayMode::Fun,
                other => {
                    return Err(RenderError::Ctl(CtlError::InvalidParams(format!(
                        "invalid display.mode '{other}' (expected boring | fun)"
                    ))));
                }
            };
            self.apply_requested_display_mode(requested, now);
        }

        if let Some(palette) = cfg.get("display.palette").and_then(Value::as_str) {
            self.custom_skin_override = false;
            self.last_synced_skin_key = None;
            if self.shell.select_boring_palette(palette) {
                let _ = self.shell.settings_mut().set_value(
                    "display.palette",
                    Value::String(palette.to_owned()),
                    now,
                );
            }
        }

        if let Some(biome) = cfg.get("display.biome").and_then(Value::as_str) {
            self.custom_skin_override = false;
            self.last_synced_skin_key = None;
            let matched_fun_biome = self.shell.select_fun_biome(biome);
            if matched_fun_biome {
                let _ = self.shell.settings_mut().set_value(
                    "display.biome",
                    Value::String(biome.to_owned()),
                    now,
                );
                if self.shell.effective_display_mode() == DisplayMode::Fun {
                    self.skin = MuxSkin::from_registry(
                        self.shell.palette_registry(),
                        DisplayMode::Fun,
                        DEFAULT_BORING_PALETTE,
                        biome,
                        self.shell.buddy_installed(),
                    );
                    if self.shell.buddy_enabled() {
                        let _ = self.bridge.seed_fun_ambient_if_idle();
                    }
                }
            } else if self.shell.effective_display_mode() == DisplayMode::Boring
                && cfg.get("display.palette").is_none()
            {
                let _ = self.shell.select_boring_palette(biome);
            }
        }

        if let Some(audio_on) = cfg.get("display.audio").and_then(Value::as_bool) {
            self.set_display_audio_enabled(audio_on);
        }

        if let Some(reduce) = cfg
            .get("display.reduce_motion")
            .or_else(|| cfg.get("accessibility.reduce_motion"))
            .and_then(Value::as_bool)
        {
            self.pacer.set_reduce_motion(reduce);
            self.shell.set_reduce_motion(reduce, now);
        }

        if let Some(gear) = cfg.get("mux.buddy_gear").and_then(Value::as_bool) {
            let _ = self
                .shell
                .settings_mut()
                .set_value("mux.buddy_gear", Value::Bool(gear), now);
        }

        if let Some(roaming) = cfg.get("buddy.roaming").and_then(Value::as_bool) {
            let _ = self
                .shell
                .settings_mut()
                .set_value("buddy.roaming", Value::Bool(roaming), now);
        }

        if let Some(brain) = cfg.get("buddy.brain").and_then(Value::as_str) {
            let _ = self.shell.set_buddy_brain(brain, now);
        }

        if let Some(presets_val) = cfg.get("mux.session_presets") {
            let parsed = parse_presets_json(presets_val);
            self.shell.set_custom_session_presets(parsed, now);
        }

        if let Some(default_preset) = cfg.get("mux.default_session_preset").and_then(Value::as_str)
        {
            let _ = self
                .shell
                .set_default_session_preset(Some(default_preset), now);
        }

        if let Some(artifacts_dir) = cfg.get("mux.artifacts_dir").and_then(Value::as_str) {
            let trimmed = artifacts_dir.trim();
            let next = if trimmed.is_empty() {
                DEFAULT_ARTIFACTS_DIR.to_owned()
            } else {
                trimmed.to_owned()
            };
            if self.artifacts_dir != next {
                self.artifacts_dir = next.clone();
                if let Some(ref poller) = self.live_poller {
                    poller.set_artifacts_dir(next);
                }
            }
        }

        if let Some(ws_val) = cfg.get("mux.workspace") {
            if let Ok(ws) = serde_json::from_value::<PersistedMuxWorkspace>(ws_val.clone()) {
                self.shell.apply_persisted_workspace(ws);
            }
        }

        if let Some(skin_raw) = cfg.get("mux.skin").and_then(Value::as_str) {
            let parsed = MuxSkinSpec::from_json(skin_raw, &PaletteRegistry::new());
            let outcome = self.skin.apply_spec(parsed, self.shell.buddy_installed());
            self.skin_fallback_notice = outcome.fallback_notice;
            self.shell.set_display_mode(outcome.effective_mode);
            self.audio.set_display_mode(outcome.effective_mode);
            self.custom_skin_override = !outcome.fell_back_to_boring;
            self.last_synced_skin_key = None;
        }

        if let Some(hosts_arr) = cfg
            .get("ptyd.hosts")
            .or_else(|| cfg.get("mux.hosts"))
            .or_else(|| cfg.get("remote.hosts"))
            .and_then(Value::as_array)
        {
            self.config_remote_hosts.clear();
            for item in hosts_arr {
                if let Some(slot) = parse_remote_host_slot(item) {
                    self.config_remote_hosts.insert(slot.host_id.clone(), slot);
                }
            }
            self.sync_live_remote_hosts();
        }

        if let Some(agent_raw) = cfg.get("helper.agent").and_then(Value::as_str) {
            self.helper_agent_pref = HelperAgentPreference::parse(agent_raw);
            self.shell
                .set_helper_brain_selection(self.helper_agent_pref.to_brain_selection());
        }

        let _ = self
            .shell
            .settings_mut()
            .sync_from_config_map(cfg, config_rev);
        let _ = self.shell.sync_terminal_typography_from_settings();
        let ss_cfg = self.shell.settings().screensaver_config();
        self.screensaver.apply_config(ss_cfg, now);

        self.sync_helper_agent_badge();
        self.sync_skin_from_shell();
        self.host.set_display(
            self.skin.active_id(),
            self.shell.effective_display_mode(),
            self.shell.buddy_installed(),
        );
        self.refresh_caffeine();
        self.notify_host_wake();
        Ok(self.shell.effective_display_mode())
    }

    /// Processes a `StateTable` update (`buddy.ambient`, `buddy.pack_index`, `buddy.minigame`,
    /// `speak.*`, `stats.*`, `slot.ambient.*`).
    pub fn apply_state_delta(
        &mut self,
        service_id: Option<&str>,
        key: &str,
        removed: bool,
        payload: Option<&Map<String, Value>>,
    ) {
        if matches!(service_id, None | Some("buddy")) && removed && key == "buddy.pack_index" {
            self.last_loaded_pack_rev = None;
            self.last_loaded_pack_index_blake3 = None;
        }
        if matches!(service_id, None | Some("buddy")) && !removed {
            if !self.shell.buddy_installed() {
                if let Some(rev) = payload
                    .and_then(|p| p.get("pack_rev"))
                    .and_then(Value::as_u64)
                {
                    self.shell.notify_pack_rev(rev);
                }
                self.set_buddy_installed(true);
            }
            if key == "buddy.ambient" {
                if let Some(obj) = payload {
                    let now_ms = self.clock.now_ms();
                    if let Some(enabled) = obj.get("buddy_enabled").and_then(Value::as_bool) {
                        self.set_buddy_enabled(enabled);
                    }
                    if let Ok(Some(new_rev)) = self.bridge.update_from_ambient_payload(obj) {
                        self.notify_pack_rev(new_rev);
                    }
                    self.refresh_buddy_sheet_if_fun();
                    if let Some(active) = obj.get("minigame_active").and_then(Value::as_bool) {
                        self.minigame_active = active;
                    }
                    self.shell.apply_buddy_ambient(obj, now_ms);
                    self.sync_helper_agent_badge();
                }
            } else if key == "buddy.pack_index" {
                if let Some(rev) = payload
                    .and_then(|p| p.get("pack_rev"))
                    .and_then(Value::as_u64)
                {
                    let incoming_blake3 = payload
                        .and_then(|p| p.get("index_blake3"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    if let Some(hash) = incoming_blake3 {
                        if self
                            .last_loaded_pack_index_blake3
                            .as_deref()
                            .is_some_and(|prev| prev != hash)
                        {
                            self.last_loaded_pack_rev = None;
                        }
                    }
                    self.notify_pack_rev(rev);
                    if self.owo_home.is_some() && self.shell.buddy_installed() {
                        if let Some(hash) = incoming_blake3 {
                            self.last_loaded_pack_index_blake3 = Some(hash.to_owned());
                        }
                    }
                }
            } else if key == "buddy.minigame" {
                if let Some(active) = payload
                    .and_then(|p| p.get("active"))
                    .and_then(Value::as_bool)
                {
                    self.minigame_active = active;
                }
            }
        }
        if is_speak_status_state_key(service_id, key) {
            let status = parse_speak_status(if removed { None } else { payload });
            self.audio
                .set_speak_listening(status == crate::right_panel::SpeakStatus::Listening);
            self.shell.right_panel_mut().speak_status = status;
        }
        if is_print_state_key(service_id, key) {
            let mut active_changed = false;
            if removed {
                let mapped = self.print_state_key_devices.remove(key);
                let payload_dev =
                    payload.and_then(|p| crate::print_view::extract_print_device_id("", Some(p)));
                if let Some(ref m) = mapped {
                    if !self.print_state_key_devices.values().any(|v| v == m) {
                        active_changed |= self.shell.remove_print_device(m);
                    }
                }
                if let Some(ref pd) = payload_dev {
                    if mapped.as_deref() != Some(pd.as_str()) {
                        self.print_state_key_devices.retain(|_, v| v != pd);
                        active_changed |= self.shell.remove_print_device(pd);
                    }
                } else if mapped.is_none() {
                    if let Some(key_dev) = crate::print_view::extract_print_device_id(key, None) {
                        if !self.print_state_key_devices.values().any(|v| v == &key_dev) {
                            active_changed |= self.shell.remove_print_device(&key_dev);
                        }
                    } else if key.trim() == "print" {
                        self.print_state_key_devices.clear();
                        active_changed |= self.shell.clear_print_devices();
                    }
                }
            } else if let Some(obj) = payload {
                let within_budget = serde_json::to_vec(obj)
                    .map(|b| b.len() <= crate::print_view::PRINT_STATE_MAX_BYTES)
                    .unwrap_or(false);
                if within_budget {
                    let device_id = crate::print_view::extract_print_device_id(key, Some(obj))
                        .unwrap_or_else(|| "default".to_owned());
                    let can_insert = self.shell.print_views.contains_key(&device_id)
                        || self.shell.print_views.len() < crate::print_view::MAX_PRINT_VIEWS;
                    if can_insert {
                        let view = self
                            .shell
                            .print_views
                            .entry(device_id.clone())
                            .or_insert_with(|| crate::print_view::PrintViewState {
                                device_id: device_id.clone(),
                                ..crate::print_view::PrintViewState::default()
                            });
                        view.apply_payload(obj);
                        view.device_id = device_id.clone();
                        let sid = view.session_id();
                        let name = view.device_name.clone();
                        let state = view.state.clone();
                        if let Some(prev_id) =
                            self.print_state_key_devices.insert(key.to_owned(), device_id)
                        {
                            if !self.print_state_key_devices.values().any(|v| v == &prev_id) {
                                active_changed |= self.shell.remove_print_device(&prev_id);
                            }
                        }
                        self.shell
                            .left_rail_mut()
                            .upsert_print_session(&sid, &name, &state);
                    }
                }
            }
            if active_changed {
                let _ = self.sync_active_session_scope();
            }
        }
        if service_id == Some("ptyd") && key == "helper.approvals" {
            if removed {
                self.shell.set_helper_pending_approval(None);
            } else {
                let first = payload
                    .and_then(|obj| obj.get("approvals"))
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.iter().find_map(parse_helper_pending_approval));
                self.shell.set_helper_pending_approval(first);
            }
        }
        if service_id == Some("updater") && key == "status" {
            if removed {
                self.shell.monitor_wire_mut().snapshot_mut().updater_running = false;
            } else if let Some(obj) = payload {
                let commits = extract_installed_commits(obj);
                let running = obj.get("running").and_then(Value::as_bool).unwrap_or(false);
                let cutting_edge = obj
                    .get("cutting-edge")
                    .or_else(|| obj.get("cutting_edge"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                {
                    let snap = self.shell.monitor_wire_mut().snapshot_mut();
                    snap.installed_commits = commits;
                    snap.updater_running = running;
                    snap.updater_cutting_edge = cutting_edge;
                }
                self.refresh_monitor_health_and_surfaces();
            }
        }
        if let Some(svc) = service_id.filter(|s| !s.is_empty()) {
            if svc == "auth" && key == "permissions.local" {
                if removed {
                    self.auth_permissions_local.clear();
                } else if let Some(obj) = payload {
                    self.auth_permissions_local = parse_auth_permissions_local(obj);
                }
                self.refresh_monitor_health_and_surfaces();
            } else if key == "permissions" || key.ends_with(":permissions") {
                if removed {
                    self.permissions_by_service.remove(svc);
                } else if let Some(obj) = payload {
                    let rows = parse_permissions_state_entry(svc, obj);
                    self.permissions_by_service.insert(svc.to_owned(), rows);
                }
                self.refresh_monitor_health_and_surfaces();
            }
        }
        if service_id == Some("auth") && key == "quota" && !removed {
            if let Some(obj) = payload {
                self.apply_auth_quota_payload(obj);
            }
        }
        if (key.starts_with("stats.") || service_id == Some("stats")) && !removed {
            if let Some(obj) = payload {
                self.apply_stats_payload(obj);
            }
        }
        if key.starts_with("slot.ambient.") && !removed {
            if let Some(obj) = payload {
                if let Ok(bytes) = serde_json::to_vec(obj) {
                    let _ = self.bridge.apply_ambient_json(&bytes);
                }
            }
        }
        if service_id == Some("ptyd") && key == "overview" && !removed {
            if let Some(obj) = payload {
                self.apply_ptyd_overview(obj);
            }
        }
        if service_id == Some("ptyd") && matches!(key, "telemetry" | "ptyd.telemetry") {
            self.apply_ptyd_telemetry(removed, payload);
        }
        if service_id == Some("ptyd") && matches!(key, "usage" | "ptyd.usage") {
            self.apply_ptyd_usage(removed, payload);
        }
        if key == "artifacts" || key.starts_with("artifact.") || key.starts_with("artifacts.") {
            let state_key = format!("{}:{key}", service_id.unwrap_or(""));
            let active_sid = self.shell.left_rail().active_session_id().to_owned();
            let explicit_sid = payload
                .and_then(|obj| obj.get("session_id").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            if removed {
                if let Some(ref target_sid) = explicit_sid {
                    if let Some(entry) = self.session_artifacts_cache.get_mut(target_sid) {
                        entry.live_state_artifacts.remove(&state_key);
                    }
                } else {
                    for entry in self.session_artifacts_cache.values_mut() {
                        entry.live_state_artifacts.remove(&state_key);
                    }
                }
                if explicit_sid.as_deref().is_none_or(|s| s == active_sid) {
                    self.sync_live_artifacts();
                }
            } else if let Some(obj) = payload {
                let target_sid = explicit_sid.unwrap_or_else(|| active_sid.clone());
                let refs = extract_artifact_refs(obj);
                if refs.is_empty() {
                    if let Some(entry) = self.session_artifacts_cache.get_mut(&target_sid) {
                        entry.live_state_artifacts.remove(&state_key);
                    }
                } else {
                    let ts = current_unix_ms();
                    self.session_artifacts_cache
                        .entry(target_sid.clone())
                        .or_default()
                        .live_state_artifacts
                        .insert(state_key, refs.into_iter().map(|r| (r, ts)).collect());
                }
                if target_sid == active_sid {
                    self.sync_live_artifacts();
                }
            }
        }
    }

    fn reconcile_print_snapshot_keys(&mut self, seen_print_keys: &HashSet<String>) {
        let stale_keys: Vec<String> = self
            .print_state_key_devices
            .keys()
            .filter(|k| !seen_print_keys.contains(k.as_str()))
            .cloned()
            .collect();
        for key in stale_keys {
            self.apply_state_delta(Some("print"), &key, true, None);
        }
    }

    fn apply_auth_quota_payload(&mut self, obj: &Map<String, Value>) {
        if let Some(providers) = obj.get("providers").and_then(Value::as_object) {
            for (prov_key, val) in providers {
                if let Ok(mut reading) = serde_json::from_value::<ProviderQuotaReading>(val.clone())
                {
                    if reading.provider.trim().is_empty() {
                        reading.provider = prov_key.clone();
                    }
                    let _ = self.shell.set_provider_quota(reading, true);
                }
            }
            return;
        }
        if let Ok(reading) =
            serde_json::from_value::<ProviderQuotaReading>(Value::Object(obj.clone()))
        {
            let _ = self.shell.set_provider_quota(reading, true);
        }
    }

    fn session_canonical_profile(&self, sid: &str) -> Option<&'static str> {
        self.shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == sid)
            .map(|s| canonical_profile_id(&s.agent_type))
    }

    fn is_layer_a_ctx_fresh(&self, sid: &str) -> bool {
        let now_ms = self.clock.now_ms();
        self.session_activity
            .get(sid)
            .and_then(|a| a.layer_a_ctx_ms)
            .is_some_and(|ts| now_ms.saturating_sub(ts) <= LAYER_A_CTX_FRESH_MS)
    }

    fn apply_stats_payload(&mut self, obj: &Map<String, Value>) {
        let mut tele = *self.shell.telemetry();
        if let Some(v) = extract_pct_u8(obj, &["cpu_pct", "cpu"]) {
            tele.cpu_pct = v;
        }
        if let Some(v) = extract_pct_u8(obj, &["ram_pct", "ram"]) {
            tele.ram_pct = v;
        }
        if let Some(v) = extract_pct_u8(obj, &["ssd_pct", "ssd", "disk_pct"]) {
            tele.ssd_pct = v;
        }
        let scoped_ctx = obj
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|sid| {
                extract_pct_u8(obj, &["ctx_pct", "context_pct", "ctx"])
                    .map(|v| (sid.to_owned(), v))
            });
        let five_h = extract_pct_u8(obj, &["window_5h_pct", "usage_5h_pct", "5h_pct", "5h"]);
        let seven_d = extract_pct_u8(obj, &["window_7d_pct", "usage_7d_pct", "7d_pct", "7d"]);
        if let Some(v) = five_h {
            tele.five_h_pct = Some(v);
            let snap = self.shell.monitor_wire_mut().snapshot_mut();
            snap.pace_5h_pct = Some(v);
            snap.has_agent_telemetry = true;
        }
        if let Some(v) = seven_d {
            tele.seven_d_pct = Some(v);
            let snap = self.shell.monitor_wire_mut().snapshot_mut();
            snap.pace_7d_pct = Some(v);
            snap.has_agent_telemetry = true;
        }
        self.shell.set_telemetry(tele);

        if let Some((sid, v)) = scoped_ctx {
            let supports_ctx = self
                .session_canonical_profile(&sid)
                .and_then(profile_by_id)
                .is_some_and(|p| p.capabilities().supports_ctx);
            if supports_ctx
                && !self.shell.has_explicit_session_telemetry(&sid)
                && !self.is_layer_a_ctx_fresh(&sid)
            {
                let _ = self.shell.set_session_ctx_pct(&sid, v);
            }
        }

        if five_h.is_some() || seven_d.is_some() {
            let explicit_provider = obj
                .get("provider")
                .and_then(Value::as_str)
                .map(normalize_agent_slug)
                .filter(|p| p != "shell" && p != "print");
            let active_provider = self
                .shell
                .left_rail()
                .active_session()
                .map(|s| normalize_agent_slug(&s.agent_type))
                .filter(|p| p != "shell" && p != "print");
            if let Some(prov) = explicit_provider.or(active_provider) {
                let pace_delta_pct = obj
                    .get("pace_delta_pct")
                    .and_then(Value::as_i64)
                    .and_then(|v| i16::try_from(v.clamp(-100, 100)).ok());
                let _ = self.shell.set_provider_quota(
                    ProviderQuotaReading {
                        provider: prov,
                        five_h_pct: five_h,
                        seven_d_pct: seven_d,
                        pace_delta_pct,
                        five_h_resets_at_unix_ms: None,
                        seven_d_resets_at_unix_ms: None,
                        five_h_reset_label: None,
                        seven_d_reset_label: None,
                        updated_unix_ms: current_unix_ms(),
                    },
                    false,
                );
            }
        }
    }

    /// Processes a control-plane `event.emit` notification.
    pub fn apply_event(&mut self, topic: &str, payload: &Map<String, Value>) -> bool {
        if topic == "config.changed" {
            return true;
        }
        if topic == "buddy.pack.updated" {
            if let Some(rev) = payload.get("pack_rev").and_then(Value::as_u64) {
                self.notify_pack_rev(rev);
            }
        } else if topic == "buddy.audio.cmd" {
            if let Ok(cmd) = serde_json::from_value::<AudioCmd>(Value::Object(payload.clone())) {
                let _ = self.audio.apply_cmd(&cmd);
            }
        } else if is_speak_status_topic(topic) {
            let status = parse_speak_status(Some(payload));
            self.audio
                .set_speak_listening(status == crate::right_panel::SpeakStatus::Listening);
            self.shell.right_panel_mut().speak_status = status;
        } else if topic == "ptyd.helper.approval_required" {
            if self.shell.helper_pending_approval().is_none() {
                if let Some(card) = parse_helper_pending_approval(&Value::Object(payload.clone())) {
                    self.shell.set_helper_pending_approval(Some(card));
                    self.notify_host_wake();
                }
            }
        } else if topic == "ptyd.link.changed"
            || topic == "ptyd.session.changed"
            || topic == "ptyd.folder.changed"
        {
            self.pending_ptyd_refresh = true;
            if let Some(hid) = payload
                .get("host_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Some(raw_ls) = payload.get("link_state").and_then(Value::as_str) {
                    let ls = parse_ptyd_link_state(Some(raw_ls));
                    self.ptyd_box_link_states.insert(hid.to_owned(), ls);
                    self.apply_ptyd_link_states();
                }
            }
        }
        if topic.starts_with("artifact.")
            || topic.starts_with("artifacts.")
            || topic.ends_with(".job.progress")
            || payload.contains_key("artifact")
            || payload.contains_key("result_ref")
        {
            let refs = extract_artifact_refs(payload);
            if !refs.is_empty() {
                let active_sid = self.shell.left_rail().active_session_id().to_owned();
                let target_sid = payload
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| active_sid.clone(), ToOwned::to_owned);
                let ts = current_unix_ms();
                let cache = self
                    .session_artifacts_cache
                    .entry(target_sid.clone())
                    .or_default();
                for art in refs {
                    cache.live_event_artifacts.retain(|(existing, _)| {
                        existing.artifact_id != art.artifact_id && existing.path != art.path
                    });
                    cache.live_event_artifacts.insert(0, (art, ts));
                }
                cache.live_event_artifacts.truncate(DEFAULT_MAX_ARTIFACTS);
                if target_sid == active_sid {
                    self.sync_live_artifacts();
                }
            }
        }
        false
    }

    /// Builds the unified Variant `#16` scene + canonical §3.4 invariant [`LayoutRect`]s.
    pub fn build_scene(
        &mut self,
        logical_width: u32,
        logical_height: u32,
        scale: f64,
    ) -> Result<(RenderScene, Vec<LayoutRect>), RenderError> {
        let _metric = owo_ctl::metrics::span("mux", "mux.build_scene");
        let _ = self.poll_print_shm();
        if self.shell.terminal().is_pooled() {
            self.shell.terminal_mut().screen_mut().sync_from_slot();
        }
        let _ = self.sync_active_session_scope();
        let _ = self.sync_live_session_statuses(0);
        self.pending_session_status_dirty = false;
        self.sync_skin_from_shell();
        let now_ms = self.clock.now_ms();
        let (mut scene, canonical_rects) =
            self.shell
                .build_scene(logical_width, logical_height, scale, now_ms)?;
        if self.custom_skin_override {
            self.skin.apply_to_scene(&mut scene);
        }
        Ok((scene, canonical_rects))
    }

    /// Serves `mux.capture` cleanly via the configured [`MuxRenderTarget`] + [`WiredHabitatSlotBridge`].
    pub fn capture(&mut self, req: &CaptureRequest) -> Result<CaptureResult, RenderError> {
        let _metric = owo_ctl::metrics::span("mux", "mux.capture");
        req.validate()?;
        if let Some(ref surf) = req.surface {
            if surf != MUX_SERVICE_ID {
                return Err(RenderError::Ctl(CtlError::InvalidParams(format!(
                    "owo-mux only serves surface 'mux', got '{surf}'"
                ))));
            }
        }
        let logical_w = req.width.unwrap_or(DEFAULT_CAPTURE_WIDTH);
        let logical_h = req.height.unwrap_or(DEFAULT_CAPTURE_HEIGHT);
        let scale = req.scale.unwrap_or(2.0);
        let (scene, canonical_rects) = self.build_scene(logical_w, logical_h, scale)?;
        self.host.capture_scene(req, &scene, &canonical_rects)
    }

    /// Serves strictly in-process `mux.inject` events against canonical `1440x900` Variant `#16` geometry.
    pub fn inject(&mut self, batch: &InjectBatchParams) -> Result<ShellInjectOutcome, RenderError> {
        let clock = Arc::clone(&self.clock);
        let outcome = self.shell.inject_batch(batch, clock.as_ref())?;
        let _ = self.sync_active_session_scope();
        let _ = self.sync_live_session_statuses(0);
        self.sync_skin_from_shell();
        if let Some(path) = self.shell.right_panel_mut().take_pending_artifact_open() {
            self.handle_artifact_open_request(path);
        }
        if let Some(req) = self.shell.take_refresh_request() {
            self.handle_shell_refresh_request(req);
        }
        self.dispatch_pending_helper_requests();
        Ok(outcome)
    }

    /// Registers a coalesced host wake callback invoked whenever background `owod`, PTY attach,
    /// or `caffeine` updates mutate runtime state while the window may be parked (`#350`).
    pub fn set_host_wake_callback(&mut self, callback: Arc<dyn Fn() + Send + Sync>) {
        self.host_wake = Some(callback);
    }

    /// Installs a sharded P-core [`PtyWorkerPool`] on the underlying shell (`#463`).
    pub fn set_pty_worker_pool(&mut self, pool: Arc<PtyWorkerPool>) {
        self.shell.set_pty_worker_pool(pool);
    }

    /// Invokes the registered host wake callback, if any.
    pub fn notify_host_wake(&self) {
        if let Some(ref cb) = self.host_wake {
            cb();
        }
    }

    /// Monotonic counter incremented on every PTY stream attach or detach so `kqueue` watchers
    /// detect recycled POSIX FD integers (`#350`).
    #[must_use]
    pub const fn pty_attachment_epoch(&self) -> u64 {
        self.pty_attachment_epoch
    }

    /// Returns raw Unix FDs for all currently attached PTY `socketpair` streams (`#350`).
    #[must_use]
    pub fn attached_pty_fds(&self) -> Vec<i32> {
        self.shell.attached_pty_fds()
    }

    /// Exact logical cursor rectangle inside the active terminal viewport for IME candidate placement.
    #[must_use]
    pub fn cursor_viewport_rect(&self) -> Option<crate::render_target::Rect> {
        self.shell.cursor_viewport_rect()
    }

    /// Sets or clears inline IME composition preedit text rendered at the live terminal cursor cell.
    pub fn set_ime_preedit(&mut self, preedit: Option<String>) {
        self.shell.set_ime_preedit(preedit);
    }

    /// Returns whether `mux.left_option_as_alt` is enabled.
    #[must_use]
    pub fn left_option_as_alt(&self) -> bool {
        self.shell.left_option_as_alt()
    }

    /// Returns whether `mux.right_option_as_alt` is enabled.
    #[must_use]
    pub fn right_option_as_alt(&self) -> bool {
        self.shell.right_option_as_alt()
    }

    /// Returns the normalized active `mux.font_family` (default `"0xProto"`).
    #[must_use]
    pub fn terminal_font_family(&self) -> String {
        self.shell.terminal_font_family()
    }

    /// Returns the clamped active `mux.font_size` in logical points (`8.0..=36.0`).
    #[must_use]
    pub fn terminal_font_size(&self) -> f64 {
        self.shell.terminal_font_size()
    }

    /// Preserve native key repeat inside terminals and editors. A held shortcut
    /// must not authorize a second session switch, while Kitty `:2` repeat events
    /// propagate through `SessionControl::AutoRepeat`.
    pub fn inject_window_input(
        &mut self,
        batch: &InjectBatchParams,
        width: u32,
        height: u32,
        auto_repeat: bool,
    ) -> Result<ShellInjectOutcome, RenderError> {
        if !auto_repeat {
            return self.inject_in_viewport(batch, width, height);
        }
        let original = std::mem::replace(
            &mut self.shell.session_control,
            crate::shell::SessionControl::AutoRepeat,
        );
        let result = self.inject_in_viewport(batch, width, height);
        self.shell.session_control = original;
        result
    }

    /// Routes native macOS hover-scroll events over the live window even when unfocused,
    /// without altering `window_active` focus state (`#350`).
    pub fn inject_window_scroll(
        &mut self,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        width: u32,
        height: u32,
    ) -> Result<ShellInjectOutcome, RenderError> {
        let batch = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![owo_ctl::InjectEvent::Scroll { x, y, dx, dy }],
            extra: Map::new(),
        };
        self.shell.set_allow_inactive_scroll(true);
        let result = self.inject_in_viewport(&batch, width, height);
        self.shell.set_allow_inactive_scroll(false);
        result
    }

    /// Serves interactive events against an explicit live window `(width, height)` viewport.
    pub fn inject_in_viewport(
        &mut self,
        batch: &InjectBatchParams,
        logical_width: u32,
        logical_height: u32,
    ) -> Result<ShellInjectOutcome, RenderError> {
        let now_before = self.clock.now_ms();
        let clock = Arc::clone(&self.clock);
        let outcome = self.shell.inject_batch_in_viewport(
            batch,
            clock.as_ref(),
            logical_width,
            logical_height,
        )?;
        // Let explicit ⌘K screensaver_stop / screensaver_status route through owod without
        // pre-stopping locally as HumanInput.
        let routed_screensaver_cmd = outcome.dispatched.iter().any(|d| {
            d.action == "cmd_palette:screensaver_stop"
                || d.action == "cmd_palette:screensaver_status"
        });
        let mut sim_now = now_before;
        let mut screensaver_changed = false;
        for ev in &batch.events {
            let changed = match ev {
                owo_ctl::InjectEvent::AdvanceMs { ms } => {
                    sim_now = sim_now.saturating_add(*ms);
                    self.screensaver.tick(sim_now)
                }
                owo_ctl::InjectEvent::KeyUp { .. } => false,
                owo_ctl::InjectEvent::PointerUp { x, y, .. } => {
                    self.screensaver.update_pointer_anchor(*x, *y);
                    false
                }
                owo_ctl::InjectEvent::KeyDown { .. }
                | owo_ctl::InjectEvent::KeyTap { .. }
                | owo_ctl::InjectEvent::KeyHold { .. }
                | owo_ctl::InjectEvent::Text { .. }
                | owo_ctl::InjectEvent::HardwareKey { .. } => {
                    if routed_screensaver_cmd {
                        false
                    } else {
                        self.screensaver.record_human_non_pointer_input(sim_now)
                    }
                }
                owo_ctl::InjectEvent::PointerClick { x, y, .. }
                | owo_ctl::InjectEvent::PointerDown { x, y, .. }
                | owo_ctl::InjectEvent::PointerHold { x, y, .. }
                | owo_ctl::InjectEvent::Scroll { x, y, .. }
                | owo_ctl::InjectEvent::DropFiles { x, y, .. } => {
                    if routed_screensaver_cmd {
                        self.screensaver.update_pointer_anchor(*x, *y);
                        false
                    } else {
                        self.screensaver.record_pointer_action(*x, *y, sim_now)
                    }
                }
                owo_ctl::InjectEvent::PointerMove { x, y } => {
                    self.screensaver.record_pointer_move(*x, *y, sim_now)
                }
                _ => false,
            };
            if changed {
                let _ = self
                    .shell
                    .sync_screensaver_phase_at(self.screensaver.phase(), sim_now);
            }
            if matches!(ev, owo_ctl::InjectEvent::AdvanceMs { .. }) {
                let _ = self.shell.tick_screensaver_roam(sim_now);
            }
            screensaver_changed |= changed;
        }
        if screensaver_changed {
            let _ = self.refresh_caffeine();
        }
        let _ = self.tick_screensaver();
        let _ = self.sync_active_session_scope();
        let _ = self.sync_live_session_statuses(0);
        self.sync_skin_from_shell();
        if let Some(path) = self.shell.right_panel_mut().take_pending_artifact_open() {
            self.handle_artifact_open_request(path);
        }
        if let Some(req) = self.shell.take_refresh_request() {
            self.handle_shell_refresh_request(req);
        }
        self.dispatch_pending_helper_requests();
        Ok(outcome)
    }

    /// Presents one frame to a live [`WindowSurfaceSeam`] host sharing the identical [`MuxSlotBridge`].
    pub fn render_window_frame(
        &mut self,
        window: &mut impl WindowSurfaceSeam,
    ) -> Result<Vec<LayoutRect>, RenderError> {
        let (w, h) = window.logical_size();
        let scale = window.backing_scale();
        let (scene, rects) = self.build_scene(w, h, scale)?;
        window.present_scene(&scene)?;
        Ok(rects)
    }

    /// Cycles the active left-rail session by `delta` (`+1` next, `-1` previous) and refreshes
    /// right-panel scope, live session statuses, and skin state.
    pub fn cycle_session(&mut self, delta: isize) -> Option<String> {
        let active_id = self.shell.cycle_session(delta)?;
        let _ = self.sync_active_session_scope();
        let _ = self.sync_live_session_statuses(0);
        self.sync_skin_from_shell();
        Some(active_id)
    }

    /// Serializes read-only telemetry returned by `mux.status`.
    #[must_use]
    pub fn status(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("caffeine".into(), self.caffeine.status());
        out.insert("screensaver".into(), self.screensaver_status());
        out.insert(
            "left_option_as_alt".into(),
            Value::Bool(self.left_option_as_alt()),
        );
        out.insert(
            "right_option_as_alt".into(),
            Value::Bool(self.right_option_as_alt()),
        );
        let metrics = self.shell.terminal_cell_metrics();
        out.insert(
            "font_family".into(),
            Value::String(self.terminal_font_family()),
        );
        out.insert("font_size".into(), json!(self.terminal_font_size()));
        out.insert("cell_width".into(), json!(metrics.cell_width));
        out.insert("line_height".into(), json!(metrics.line_height));
        out.insert(
            "service_id".into(),
            Value::String(MUX_SERVICE_ID.to_owned()),
        );
        out.insert(
            "display_mode".into(),
            Value::String(self.display_mode().as_str().to_owned()),
        );
        out.insert(
            "skin".into(),
            Value::String(self.skin.active_id().to_owned()),
        );
        out.insert(
            "buddy_installed".into(),
            Value::Bool(self.buddy_installed()),
        );
        out.insert(
            "buddy_enabled".into(),
            Value::Bool(self.buddy_enabled()),
        );
        out.insert("pack_rev".into(), Value::from(self.bridge.pack_rev()));
        out.insert("shm_attached".into(), Value::Bool(self.is_shm_attached()));
        out.insert("last_shm_error".into(), json!(self.last_shm_error));
        out.insert(
            "print_shm_attached".into(),
            Value::Bool(self.is_print_shm_attached()),
        );
        out.insert(
            "print_shm_device_id".into(),
            json!(self.print_shm_device_id),
        );
        out.insert(
            "last_print_shm_error".into(),
            json!(self.last_print_shm_error),
        );
        out.insert(
            "corrupt_print_shm_frames".into(),
            Value::from(self.corrupt_print_shm_frames),
        );
        out.insert(
            "hub_connected".into(),
            Value::Bool(self.hub_connection_state == HubConnectionState::Connected),
        );
        out.insert(
            "hub_state".into(),
            Value::String(self.hub_connection_state.as_str().to_owned()),
        );
        if let Some(ref msg) = self.hub_status_message {
            out.insert("reconnecting_message".into(), Value::String(msg.clone()));
        }
        out.insert(
            "corrupt_shm_frames".into(),
            Value::from(self.bridge.corrupt_shm_frames()),
        );
        out.insert("minigame_active".into(), Value::Bool(self.minigame_active));
        out.insert(
            "audio_alive".into(),
            Value::Bool(self.audio.is_queue_alive()),
        );
        out.insert(
            "audio_muted".into(),
            Value::Bool(self.audio.is_effectively_muted()),
        );
        out.insert(
            "pty_attached".into(),
            Value::Bool(self.shell.terminal().is_attached()),
        );
        out.insert(
            "terminal_scroll_offset".into(),
            json!(self.shell.terminal().screen().scroll_offset()),
        );
        out.insert(
            "selected_session_ids".into(),
            json!(self.shell.left_rail().selected_session_ids()),
        );
        // A late background stream attachment must never become the status of the active pane.
        let active = self.shell.left_rail().active_session_id();
        out.insert(
            "active_session_id".into(),
            json!((!active.is_empty()).then_some(active)),
        );
        out.insert("selection_revision".into(), json!(self.selection_revision));
        out.insert(
            "last_selection_action".into(),
            json!(self.last_selection_action),
        );
        if let Some(sid) = self.pty_id_for_session(active) {
            out.insert("pty_session_id".into(), Value::String(sid.to_owned()));
        }
        out.insert("layout_invariant".into(), Value::Bool(true));
        if let Some(ref notice) = self.skin_fallback_notice {
            out.insert("skin_fallback_notice".into(), Value::String(notice.clone()));
        }
        out
    }
}

fn extract_pct_u8(map: &Map<String, Value>, keys: &[&str]) -> Option<u8> {
    for key in keys {
        if let Some(val) = map.get(*key) {
            if let Some(n) = val.as_f64().filter(|n| n.is_finite()) {
                return Some(n.round().clamp(0.0, 100.0) as u8);
            }
            if let Some(n) = val.as_u64() {
                return Some(n.min(100) as u8);
            }
        }
    }
    None
}

fn is_speak_status_topic(topic: &str) -> bool {
    matches!(topic, "speak.status" | "speak.state")
}

fn is_speak_status_state_key(service_id: Option<&str>, key: &str) -> bool {
    match service_id {
        Some("speak") => matches!(key, "speak.status" | "speak.state" | "status"),
        None => matches!(key, "speak.status" | "speak.state"),
        _ => false,
    }
}

fn parse_speak_status(payload: Option<&Map<String, Value>>) -> crate::right_panel::SpeakStatus {
    let Some(p) = payload else {
        return crate::right_panel::SpeakStatus::Idle;
    };
    if p.get("listening").and_then(Value::as_bool) == Some(true) {
        return crate::right_panel::SpeakStatus::Listening;
    }
    if p.get("transcribing").and_then(Value::as_bool) == Some(true) {
        return crate::right_panel::SpeakStatus::Transcribing;
    }
    match p
        .get("state")
        .or_else(|| p.get("status"))
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("listening") => crate::right_panel::SpeakStatus::Listening,
        Some("transcribing" | "processing") => crate::right_panel::SpeakStatus::Transcribing,
        _ => crate::right_panel::SpeakStatus::Idle,
    }
}

fn default_user_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| s.starts_with('/') && Path::new(s).is_file())
        .unwrap_or_else(|| "/bin/zsh".to_owned())
}

const MAX_COMPONENT_MANIFEST_BYTES: u64 = 256 * 1024;

fn read_bounded_component_manifest(path: &str) -> Option<Value> {
    let p = Path::new(path);
    let meta = std::fs::symlink_metadata(p).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_COMPONENT_MANIFEST_BYTES {
        return None;
    }
    let bytes = std::fs::read(p).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn is_print_state_key(service_id: Option<&str>, key: &str) -> bool {
    let trimmed = key.trim();
    matches!(service_id, None | Some("print"))
        && (trimmed == "print" || trimmed.starts_with("print."))
}

fn is_core_infra_service(service_id: &str) -> bool {
    matches!(
        service_id,
        "owod" | "mux" | "ptyd" | "auth" | "buddy" | "stats"
    )
}

fn parse_remote_host_slot(val: &Value) -> Option<LiveRemoteHostSlot> {
    let obj = val.as_object()?;
    let host_id = obj
        .get("host_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"))?;
    let transport = obj
        .get("transport")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "ssh" || s == "ssm")?;
    let target = obj
        .get("ssh_target")
        .or_else(|| obj.get("target"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let link_state = obj
        .get("link_state")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(LiveRemoteHostSlot {
        host_id: host_id.to_owned(),
        transport,
        target,
        link_state,
    })
}

/// Builds the canonical `AbilityManifest` advertised by `owo-mux` (`service_id = "mux"`).
#[must_use]
pub fn build_mux_ability_manifest() -> AbilityManifest {
    let mut empty_obj = Map::new();
    empty_obj.insert("type".into(), Value::String("object".into()));
    let cmd = |action: &str, desc: &str, risk: RiskTier, idempotent: bool| CommandSpec {
        name: format!("{MUX_SERVICE_ID}.{action}"),
        description: desc.to_owned(),
        input_schema: empty_obj.clone(),
        output_schema: empty_obj.clone(),
        risk_tier: risk,
        requires_approval: false,
        async_job: false,
        idempotent,
        deprecated: false,
        since_version: Some("2.0.0".to_owned()),
        reversibility: None,
        extra: Map::new(),
    };

    let terminal_text = |paste: bool| {
        let mut spec = if paste {
            cmd(
                "paste",
                "Paste supplied text into the active terminal viewport. No system clipboard access.",
                RiskTier::Write,
                false,
            )
        } else {
            cmd(
                "selection",
                "Read selected terminal text. No system clipboard access.",
                RiskTier::ReadOnly,
                true,
            )
        };
        let mut properties = json!({"session":{"type":"string","minLength":1}});
        let mut required = vec!["session"];
        if paste {
            properties["text"] = json!({"type":"string"});
            required.push("text");
        }
        spec.input_schema.insert("required".into(), json!(required));
        spec.input_schema.insert("properties".into(), properties);
        spec.input_schema
            .insert("additionalProperties".into(), json!(false));
        spec
    };

    let mut caffeine = cmd(
        "caffeine",
        "Set Caffeine while Mux runs. Read effective state via mux.status.",
        RiskTier::Write,
        true,
    );
    caffeine.input_schema.insert(
        "properties".into(),
        json!({"mode":{"type":"string","enum":["Always","AC only","Battery only","Off"]}}),
    );
    caffeine
        .input_schema
        .insert("required".into(), json!(["mode"]));
    caffeine
        .input_schema
        .insert("additionalProperties".into(), json!(false));

    let empty_schema_cmd = |name: &str, desc: &str, risk: RiskTier| {
        let mut spec = cmd(name, desc, risk, true);
        spec.input_schema.insert("properties".into(), json!({}));
        spec.input_schema
            .insert("additionalProperties".into(), json!(false));
        spec
    };
    let screensaver_start = empty_schema_cmd(
        "screensaver_start",
        "Start Screensaver and hold PreventUserIdleDisplaySleep per mux.screensaver.power_mode.",
        RiskTier::Write,
    );
    let screensaver_stop = empty_schema_cmd(
        "screensaver_stop",
        "Stop Screensaver and release PreventUserIdleDisplaySleep immediately.",
        RiskTier::Write,
    );
    let screensaver_status = empty_schema_cmd(
        "screensaver_status",
        "Return read-only Screensaver phase, timers, config, and PreventUserIdleDisplaySleep state.",
        RiskTier::ReadOnly,
    );
    AbilityManifest {
        commands: vec![
            caffeine,
            screensaver_start,
            screensaver_stop,
            screensaver_status,
            terminal_text(false),
            terminal_text(true),
            cmd(
                "status",
                "Return current display_mode, active skin, pack_rev, shm state, and audio gating.",
                RiskTier::ReadOnly,
                true,
            ),
            cmd(
                "capture",
                "Capture an atomic 0600 PNG of the OwO Mux surface with layout_rects.",
                RiskTier::ReadOnly,
                true,
            ),
            cmd(
                "inject",
                "Inject strictly in-process keyboard/pointer events into the Variant #16 shell.",
                RiskTier::Write,
                false,
            ),
            {
                let mut spec = cmd(
                    "open_link",
                    "Open a terminal link by zero-based viewport row and column. Optional session ID and expected text guard against stale clicks.",
                    RiskTier::Write,
                    false,
                );
                spec.input_schema.insert("required".into(), json!(["row", "column"]));
                spec.input_schema.insert("properties".into(), json!({
                    "row":{"type":"integer","minimum":0},
                    "column":{"type":"integer","minimum":0},
                    "expected":{"type":"string"},
                    "session":{"type":"string"}
                }));
                spec
            },
            {
                let mut spec = cmd(
                    "session_select",
                    "Select a Mux session by stable ID.",
                    RiskTier::Write,
                    true,
                );
                spec.input_schema.insert(
                    "properties".into(),
                    json!({"session_id":{"type":"string","minLength":1}}),
                );
                spec.input_schema
                    .insert("required".into(), json!(["session_id"]));
                spec.input_schema
                    .insert("additionalProperties".into(), json!(false));
                spec
            },
            cmd(
                "session_next",
                "Cycle OwO Mux to the next active left-rail session.",
                RiskTier::Write,
                false,
            ),
            cmd(
                "session_prev",
                "Cycle OwO Mux to the previous active left-rail session.",
                RiskTier::Write,
                false,
            ),
            {
                let mut spec = cmd(
                    "prompt_jump",
                    "Jump viewport to the previous or next OSC 133 semantic prompt.",
                    RiskTier::Write,
                    false,
                );
                spec.input_schema.insert(
                    "properties".into(),
                    json!({
                        "direction": {"type": "string", "enum": ["prev", "next"]},
                        "session": {"type": "string", "minLength": 1}
                    }),
                );
                spec.input_schema
                    .insert("required".into(), json!(["direction"]));
                spec.input_schema
                    .insert("additionalProperties".into(), json!(false));
                spec
            },
            {
                let mut spec = cmd(
                    "select_output",
                    "Select OSC 133 command output for a viewport row or latest command. No clipboard access.",
                    RiskTier::Write,
                    true,
                );
                spec.input_schema.insert(
                    "properties".into(),
                    json!({
                        "row": {"type": "integer", "minimum": 0},
                        "session": {"type": "string", "minLength": 1}
                    }),
                );
                spec.input_schema
                    .insert("additionalProperties".into(), json!(false));
                spec
            },
        ],
        events: Vec::new(),
        surfaces: vec![SurfaceSpec {
            surface: MUX_SERVICE_ID.to_owned(),
            path: None,
            title: "OwO Mux".to_owned(),
            description: "120Hz Apple Silicon Variant #16 cockpit with MuxSlotBridge.".to_owned(),
            route_params: Vec::new(),
            supports_capture: true,
            supports_inject: true,
            extra: Map::new(),
        }],
        macro_layers: Vec::new(),
        extra: Map::new(),
    }
}

enum PendingMuxReq {
    ConfigGet { reset_omitted: bool },
    ConfigSchema,
    ComponentList,
    ServiceDiscover,
    LogSubscribe,
    LogUnsubscribe,
    ServiceHealth,
    AuthList,
    Workspace {
        sid: String,
        cwd: String,
        is_refresh: bool,
    },
    AuthSwitch,
    AuthSwitchConfirm,
    AuthLogin,
    AuthLogout,
    AuthProbe,
    BuddyAction,
    BuddyAsk {
        request_id: u64,
    },
    HelperApprove {
        approval_id: String,
        decision: String,
    },
    SpeakDictationList,
    PtySessionList {
        requested_active: String,
    },
    PtyFolderList,
    PtyBoxStatus,
    PtyBoxWake,
    StreamOpenBuddyShm,
    StreamOpenPrintShm {
        device_id: String,
    },
    PtySessionCreate {
        ui_session_id: String,
        is_auto_bootstrap: bool,
        retry_args: Option<Box<Map<String, Value>>>,
    },
    PtyStreamOpen {
        ui_session_id: String,
        pty_session_id: String,
        framed: bool,
    },
    PtySessionResize,
    PtySessionRename,
    PtySessionMove,
    PtySessionSetCwd {
        session: String,
        cwd: String,
    },
    PtySessionClose,
    PtySessionSend,
    PtyFolderCreate,
    PtyFolderRename,
    PtyFolderDelete,
    PtyReconnect {
        ui_session_id: String,
        pty_session_id: Option<String>,
        host_id: String,
    },
    PtyFilePush {
        ui_session_id: String,
    },
    ArtifactList {
        session: String,
        pty: String,
        cwd: String,
    },
    ArtifactOpen {
        session: String,
        path: PathBuf,
    },
    PtyArtifactPull {
        artifact_id: String,
    },
    PtyPresetSync {
        is_edit: bool,
    },
    PtyAgentSync,
    PluginLaunch {
        service_id: String,
    },
    ServiceStart {
        service_id: String,
    },
    ServiceStopForRestart {
        service_id: String,
    },
    UpdaterCheck,
    SpeakAction {
        action: &'static str,
    },
    RequestPermission {
        service_id: String,
        permission: String,
    },
    AuthPermList,
    AuthPermReport,
    AuthPermAudit,
    AuthPermAuditForUnlock {
        bundle_id: String,
        permission: String,
        folder_label: String,
    },
    AuthPermGuide {
        bundle_id: String,
        permission: String,
        open_settings: bool,
        unlock_folder: Option<String>,
    },
    StateWatchResync,
}

struct InFlightMuxReq {
    kind: PendingMuxReq,
    method: String,
    dst: String,
    sent_at: Instant,
    req_bytes: usize,
}

#[derive(Default)]
struct BridgePendingFlags {
    log_sub_pending: bool,
    log_sub_retry_after: Option<Instant>,
    shm_pending: bool,
    shm_retry_after: Option<Instant>,
    print_shm_pending: bool,
    pty_bootstrap_pending: bool,
    pty_retry_after: Option<Instant>,
    pty_list_pending: bool,
    pty_folder_list_pending: bool,
    box_status_pending: bool,
    health_pending: bool,
    auth_pending: bool,
    workspace_pending: bool,
    artifact_list_pending: bool,
    artifact_list_retry_after: Option<Instant>,
    in_flight_set_cwds: HashMap<String, String>,
    speak_pending: bool,
    preset_sync_pending: bool,
    preset_edit_in_flight: bool,
    agent_sync_pending: bool,
    agent_sync_retry_after: Option<Instant>,
    buddy_start_in_flight: bool,
}

struct ExpiredPendingSweep {
    buddy_asks: Vec<u64>,
    helper_approvals: Vec<String>,
    shm_timeout_err: Option<String>,
    print_shm_timeout: Option<(String, String)>,
    preset_sync: Option<bool>,
}

fn sweep_expired_pending_reqs(
    pending: &mut HashMap<u64, InFlightMuxReq>,
    flags: &mut BridgePendingFlags,
    shm_backoff: &mut ReconnectMachine,
    now: Instant,
    timeout: Duration,
) -> ExpiredPendingSweep {
    let expired_ids: Vec<u64> = pending
        .iter()
        .filter_map(|(&id, req)| {
            (now.saturating_duration_since(req.sent_at) >= timeout).then_some(id)
        })
        .collect();
    let mut expired_buddy_asks = Vec::new();
    let mut expired_helper_approvals = Vec::new();
    let mut shm_timeout_err = None;
    let mut print_shm_timeout = None;
    let mut expired_preset_sync = None;
    for id in expired_ids {
        let Some(req) = pending.remove(&id) else {
            continue;
        };
        let elapsed_ms = now.saturating_duration_since(req.sent_at).as_millis();
        eprintln!(
            "owo-mux RPC '{}' (id={id}, dst={}) timed out after {elapsed_ms}ms",
            req.method, req.dst
        );
        match req.kind {
            PendingMuxReq::LogSubscribe | PendingMuxReq::LogUnsubscribe => {
                flags.log_sub_pending = false;
                flags.log_sub_retry_after = Some(now + Duration::from_secs(2));
            }
            PendingMuxReq::StreamOpenBuddyShm => {
                flags.shm_pending = false;
                let delay = shm_backoff.on_failure();
                flags.shm_retry_after = Some(now + delay);
                shm_timeout_err = Some(format!(
                    "stream.open for buddy SHM timed out after {elapsed_ms}ms"
                ));
            }
            PendingMuxReq::StreamOpenPrintShm { device_id } => {
                flags.print_shm_pending = false;
                print_shm_timeout = Some((
                    device_id,
                    format!("stream.open for print SHM timed out after {elapsed_ms}ms"),
                ));
            }
            PendingMuxReq::ServiceHealth => flags.health_pending = false,
            PendingMuxReq::Workspace { .. } => flags.workspace_pending = false,
            PendingMuxReq::ArtifactList { .. } => {
                flags.artifact_list_pending = false;
                flags.artifact_list_retry_after = Some(now + Duration::from_secs(2));
            }
            PendingMuxReq::PtySessionSetCwd { session, cwd } => {
                if flags
                    .in_flight_set_cwds
                    .get(&session)
                    .is_some_and(|v| v == &cwd)
                {
                    flags.in_flight_set_cwds.remove(&session);
                }
            }
            PendingMuxReq::AuthList => flags.auth_pending = false,
            PendingMuxReq::SpeakDictationList => flags.speak_pending = false,
            PendingMuxReq::PtyFolderList => flags.pty_folder_list_pending = false,
            PendingMuxReq::PtySessionList { .. } => {
                flags.pty_list_pending = false;
                flags.pty_bootstrap_pending = false;
                flags.pty_retry_after = Some(now + Duration::from_secs(2));
            }
            PendingMuxReq::PtyBoxStatus => flags.box_status_pending = false,
            PendingMuxReq::PtySessionCreate { .. }
            | PendingMuxReq::PtyStreamOpen { .. }
            | PendingMuxReq::PtyReconnect { .. } => {
                flags.pty_bootstrap_pending = false;
                flags.pty_retry_after = Some(now + Duration::from_secs(2));
            }
            PendingMuxReq::BuddyAsk { request_id } => {
                expired_buddy_asks.push(request_id);
            }
            PendingMuxReq::HelperApprove { approval_id, .. } => {
                expired_helper_approvals.push(approval_id);
            }
            PendingMuxReq::PtyPresetSync { is_edit } => {
                flags.preset_sync_pending = false;
                flags.preset_edit_in_flight = false;
                expired_preset_sync = Some(is_edit);
            }
            PendingMuxReq::PtyAgentSync => {
                flags.agent_sync_pending = false;
                flags.agent_sync_retry_after = Some(now + Duration::from_secs(5));
            }
            PendingMuxReq::ServiceStart { ref service_id } if service_id == "buddy" => {
                flags.buddy_start_in_flight = false;
            }
            _ => {}
        }
    }
    ExpiredPendingSweep {
        buddy_asks: expired_buddy_asks,
        helper_approvals: expired_helper_approvals,
        shm_timeout_err,
        print_shm_timeout,
        preset_sync: expired_preset_sync,
    }
}

fn send_stream_close<W: io::Write>(
    stream: &mut W,
    max_frame_bytes: usize,
    stream_id: u32,
    reason: &str,
) {
    let params = StreamCloseParams {
        stream_id,
        reason: Some(reason.to_owned()),
        origin_host: None,
        hop_count: None,
    };
    match params.to_json_map() {
        Ok(map) => {
            let env = Envelope::Notify {
                method: METHOD_STREAM_CLOSE.to_owned(),
                params: map,
                seq: None,
                ts_ms: None,
            };
            if let Err(err) = write_frame(stream, &env, max_frame_bytes) {
                eprintln!("owo-mux stream.close(stream_id={stream_id}, reason={reason}) write failed: {err}");
            }
        }
        Err(err) => {
            eprintln!("owo-mux stream.close(stream_id={stream_id}, reason={reason}) serialize failed: {err}");
        }
    }
}

fn on_buddy_state_delta(
    removed: bool,
    buddy_seen: &mut bool,
    buddy_online: &mut bool,
    shm_backoff: &mut ReconnectMachine,
    shm_retry_after: &mut Option<Instant>,
) {
    if removed {
        *buddy_online = false;
    } else {
        *buddy_seen = true;
        if !*buddy_online {
            *buddy_online = true;
            shm_backoff.on_handshake_complete();
            *shm_retry_after = None;
        }
    }
}

/// Drains a delayed `SCM_RIGHTS` FD from a `stream.open` `ResOk` that arrived after the request
/// was already evicted by [`sweep_expired_pending_reqs`], preventing frame desynchronization and
/// releasing the `owod` stream quota slot via `stream.close`.
fn drain_late_stream_open_reply(
    stream: &mut UnixStream,
    max_frame_bytes: usize,
    result: &Map<String, Value>,
) {
    let fd_kind = match result.get("transport").and_then(Value::as_str) {
        Some("shm") => StreamFdKind::Shm,
        Some("fd") => StreamFdKind::Socket,
        _ => return,
    };
    let Some(sid) = result
        .get("stream_id")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
    else {
        return;
    };
    let mut tag = [0u8; 4];
    match recv_stream_fd(stream.as_raw_fd(), &mut tag, fd_kind) {
        Ok((_, fd)) => drop(fd),
        Err(err) => {
            eprintln!("owo-mux late stream.open(stream_id={sid}) recv_stream_fd failed: {err}");
        }
    }
    send_stream_close(stream, max_frame_bytes, sid, "late_timeout");
}

/// Drains immediately available initial scrollback replay bytes from a newly attached PTY
/// `socketpair` without blocking the runtime lock, bounded by `INITIAL_REPLAY_MAX_BYTES`.
fn drain_initial_replay_bytes(stream: &mut UnixStream, wait_first: Duration) -> Vec<u8> {
    if stream.set_nonblocking(true).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if !wait_first.is_zero() {
        match wait_ready(stream.as_raw_fd(), PollInterest::Readable, wait_first) {
            Ok(r) if r.readable => {}
            _ => return out,
        }
    }
    let mut buf = [0u8; 8_192];
    while out.len() < INITIAL_REPLAY_MAX_BYTES {
        let remaining = INITIAL_REPLAY_MAX_BYTES.saturating_sub(out.len());
        let to_read = buf.len().min(remaining);
        match stream.read(&mut buf[..to_read]) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if !wait_first.is_zero() && !out.is_empty() {
                    // Catch the next socket chunk of a multi-chunk replay burst without stalling.
                    match wait_ready(
                        stream.as_raw_fd(),
                        PollInterest::Readable,
                        Duration::from_millis(2),
                    ) {
                        Ok(r) if r.readable => continue,
                        _ => break,
                    }
                }
                break;
            }
            Err(_) => break,
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireLogSubAction {
    None,
    Subscribe,
    Unsubscribe,
}

#[must_use]
const fn next_wire_log_sub_action(
    wire_inspector_open: bool,
    subscribed: bool,
    in_flight: bool,
) -> WireLogSubAction {
    if in_flight {
        return WireLogSubAction::None;
    }
    match (wire_inspector_open, subscribed) {
        (true, false) => WireLogSubAction::Subscribe,
        (false, true) => WireLogSubAction::Unsubscribe,
        _ => WireLogSubAction::None,
    }
}

fn is_reconnectable_io_error(err: &CtlError) -> bool {
    matches!(
        err,
        CtlError::Io { source, .. }
            if matches!(
                source.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::NotConnected
            )
    )
}

fn should_retry_session_intent(
    attempt: u8,
    is_idempotent_select: bool,
    err: &CtlError,
) -> bool {
    attempt == 0 && is_idempotent_select && is_reconnectable_io_error(err)
}

fn coalesce_next_session_intent(
    queue: &mut VecDeque<(Instant, crate::shell::SessionIntent)>,
) -> Option<(Instant, crate::shell::SessionIntent)> {
    use crate::shell::SessionIntent;
    let (mut created, mut intent) = queue.pop_front()?;
    if matches!(intent, SessionIntent::Select(_)) {
        while matches!(queue.front(), Some((_, SessionIntent::Select(_)))) {
            if let Some((next_created, next_intent)) = queue.pop_front() {
                created = next_created;
                intent = next_intent;
            }
        }
    }
    Some((created, intent))
}

fn start_session_client(
    socket: PathBuf,
    connected: std::sync::Weak<()>,
) -> io::Result<mpsc::SyncSender<(Instant, crate::shell::SessionIntent)>> {
    use crate::shell::SessionIntent;
    let (tx, rx) = mpsc::sync_channel::<(Instant, SessionIntent)>(32);
    let socket_timeout = Duration::from_millis(SESSION_SELECT_BUDGET_MS);
    thread::Builder::new()
        .name("mux-session-selection".into())
        .spawn(move || {
            let mut client: Option<CtlClient<UnixStream>> =
                connect_config_client_with_timeout(&socket, "mux-session-selection", socket_timeout)
                    .ok();
            let mut queue: VecDeque<(Instant, SessionIntent)> = VecDeque::new();
            loop {
                if queue.is_empty() {
                    match rx.recv() {
                        Ok(item) => queue.push_back(item),
                        Err(_) => break,
                    }
                }
                while let Ok(item) = rx.try_recv() {
                    queue.push_back(item);
                }
                if connected.strong_count() == 0 {
                    break;
                }
                let Some((created, intent)) = coalesce_next_session_intent(&mut queue) else {
                    continue;
                };
                let is_idempotent_select = matches!(intent, SessionIntent::Select(_));
                let (action, args) = match intent {
                    SessionIntent::Next => ("session_next", json!({})),
                    SessionIntent::Previous => ("session_prev", json!({})),
                    SessionIntent::Select(id) => ("session_select", json!({"session_id":id})),
                    SessionIntent::PromptJump { direction, session } => {
                        let mut map =
                            Map::from_iter([("direction".into(), json!(direction.as_str()))]);
                        if let Some(sid) = session {
                            map.insert("session".into(), Value::String(sid));
                        }
                        ("prompt_jump", Value::Object(map))
                    }
                    SessionIntent::SelectOutput { row, session } => {
                        let mut map = Map::new();
                        if let Some(r) = row {
                            map.insert("row".into(), json!(r));
                        }
                        if let Some(sid) = session {
                            map.insert("session".into(), Value::String(sid));
                        }
                        ("select_output", Value::Object(map))
                    }
                };
                // Keep click/key order, coalesce superseded Select clicks, discard expired
                // gestures, and never retry timeouts or relative switches after timeout.
                let mut result = Err(CtlError::Timeout(format!("Mux {action} expired")));
                for attempt in 0..2u8 {
                    let budget = Duration::from_millis(SESSION_SELECT_BUDGET_MS)
                        .saturating_sub(created.elapsed());
                    if budget.as_millis() < 100 || connected.strong_count() == 0 {
                        result = Err(CtlError::Timeout(format!("Mux {action} expired")));
                        break;
                    }
                    let active_client = match client.take() {
                        Some(c) => Ok(c),
                        None => connect_config_client_with_timeout(
                            &socket,
                            "mux-session-selection",
                            socket_timeout,
                        ),
                    };
                    let mut c = match active_client {
                        Ok(c) => c,
                        Err(err) => {
                            result = Err(err);
                            break;
                        }
                    };
                    let params = Map::from_iter([
                        ("service_id".into(), json!("mux")),
                        ("action".into(), json!(action)),
                        ("arguments".into(), args.clone()),
                        ("timeout_ms".into(), json!(budget.as_millis())),
                    ]);
                    match c.call("service.call", params) {
                        Ok(reply) => {
                            client = Some(c);
                            result = Ok(reply);
                            break;
                        }
                        Err(err @ CtlError::Remote(_)) => {
                            // Full wire frame was cleanly decoded; connection stays synchronized.
                            client = Some(c);
                            result = Err(err);
                            break;
                        }
                        Err(err) => {
                            // Drop dead or potentially desynchronized socket before any retry.
                            drop(c);
                            let can_retry =
                                should_retry_session_intent(attempt, is_idempotent_select, &err);
                            result = Err(err);
                            if !can_retry {
                                break;
                            }
                        }
                    }
                }
                if let Err(err) = result {
                    eprintln!("Mux {action} failed: {err}");
                }
            }
        })?;
    Ok(tx)
}

fn connect_config_client(
    socket_path: &Path,
    origin_client_id: &str,
) -> Result<CtlClient<UnixStream>, CtlError> {
    connect_config_client_with_timeout(socket_path, origin_client_id, Duration::from_millis(500))
}

fn connect_config_client_with_timeout(
    socket_path: &Path,
    origin_client_id: &str,
    timeout: Duration,
) -> Result<CtlClient<UnixStream>, CtlError> {
    let mut client = CtlClient::connect_with_policy(
        socket_path,
        timeout,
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
            instance_id: origin_client_id.to_owned(),
        },
        capabilities: vec!["config.set".to_owned(), "service.call".to_owned()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;
    Ok(client)
}

fn build_config_set_params(
    origin_client_id: &str,
    entries: Vec<ConfigSetEntry>,
) -> Result<Map<String, Value>, CtlError> {
    let params = ConfigSetParams {
        entries,
        client_id: Some(origin_client_id.to_owned()),
        ..ConfigSetParams::default()
    };
    match serde_json::to_value(&params) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(CtlError::InvalidParams(
            "serialize config.set params failed".into(),
        )),
    }
}

/// Persists global `owod` configuration entries via a `PeerRole::Client` `CtlClient` session.
///
/// `run_owod_mux_loop` connects as `PeerRole::Product`, which `owod` rejects with `Forbidden`
/// for global `display.*` writes; using `PeerRole::Client` persists settings cleanly in `owo.db`
/// with `origin_client_id` echo suppression.
pub fn write_owod_global_config(
    socket_path: &Path,
    origin_client_id: &str,
    entries: Vec<ConfigSetEntry>,
) -> Result<Map<String, Value>, CtlError> {
    if entries.is_empty() {
        return Ok(Map::new());
    }
    let mut client = connect_config_client(socket_path, origin_client_id)?;
    let params = build_config_set_params(origin_client_id, entries)?;
    client.call("config.set", params)
}

fn diff_persisted_entries(
    prev_display: Option<&PersistedDisplayState>,
    cur_display: &PersistedDisplayState,
    prev_workspace: Option<&PersistedMuxWorkspace>,
    cur_workspace: Option<&PersistedMuxWorkspace>,
) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    if let Some(prev) = prev_display {
        if cur_display.mode != prev.mode {
            out.push((
                "display.mode".to_owned(),
                Value::String(cur_display.mode.clone()),
            ));
        }
        if cur_display.palette != prev.palette {
            out.push((
                "display.palette".to_owned(),
                Value::String(cur_display.palette.clone()),
            ));
        }
        if cur_display.biome != prev.biome {
            out.push((
                "display.biome".to_owned(),
                Value::String(cur_display.biome.clone()),
            ));
        }
        if cur_display.audio != prev.audio {
            out.push(("display.audio".to_owned(), Value::Bool(cur_display.audio)));
        }
        if cur_display.reduce_motion != prev.reduce_motion {
            out.push((
                "display.reduce_motion".to_owned(),
                Value::Bool(cur_display.reduce_motion),
            ));
        }
        if cur_display.mux_buddy_gear != prev.mux_buddy_gear {
            out.push((
                "mux.buddy_gear".to_owned(),
                Value::Bool(cur_display.mux_buddy_gear),
            ));
        }
        if cur_display.mux_left_option_as_alt != prev.mux_left_option_as_alt {
            out.push((
                "mux.left_option_as_alt".to_owned(),
                Value::Bool(cur_display.mux_left_option_as_alt),
            ));
        }
        if cur_display.mux_right_option_as_alt != prev.mux_right_option_as_alt {
            out.push((
                "mux.right_option_as_alt".to_owned(),
                Value::Bool(cur_display.mux_right_option_as_alt),
            ));
        }
        if cur_display.mux_font_family != prev.mux_font_family {
            out.push((
                "mux.font_family".to_owned(),
                Value::String(cur_display.mux_font_family.clone()),
            ));
        }
        if cur_display.mux_font_size_tenths != prev.mux_font_size_tenths {
            let tenths = cur_display.mux_font_size_tenths;
            let val = if tenths.is_multiple_of(10) {
                json!(tenths / 10)
            } else {
                json!(f64::from(tenths) / 10.0)
            };
            out.push(("mux.font_size".to_owned(), val));
        }
        if cur_display.buddy_roaming != prev.buddy_roaming {
            out.push((
                "buddy.roaming".to_owned(),
                Value::Bool(cur_display.buddy_roaming),
            ));
        }
        if cur_display.buddy_enabled != prev.buddy_enabled {
            out.push((
                "buddy.enabled".to_owned(),
                Value::Bool(cur_display.buddy_enabled),
            ));
        }
        if cur_display.buddy_brain != prev.buddy_brain {
            out.push((
                "buddy.brain".to_owned(),
                Value::String(cur_display.buddy_brain.clone()),
            ));
        }
        if cur_display.helper_agent != prev.helper_agent {
            out.push((
                "helper.agent".to_owned(),
                Value::String(cur_display.helper_agent.clone()),
            ));
        }
    }
    if let (Some(prev_ws), Some(cur_ws)) = (prev_workspace, cur_workspace) {
        if cur_ws != prev_ws {
            if let Ok(val) = serde_json::to_value(cur_ws) {
                out.push(("mux.workspace".to_owned(), val));
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, Default)]
struct DisplayStartupOverrides {
    mode: bool,
    palette: bool,
    biome: bool,
}

impl DisplayStartupOverrides {
    fn from_pre_startup(display: &PersistedDisplayState) -> Self {
        Self {
            mode: display.mode == DisplayMode::Fun.as_str(),
            palette: display.palette != DEFAULT_BORING_PALETTE,
            biome: display.biome != DEFAULT_FUN_BIOME,
        }
    }

    fn filter_startup_cfg(self, cfg_map: &Map<String, Value>) -> Map<String, Value> {
        let mut filtered = cfg_map.clone();
        if self.mode {
            filtered.remove("display.mode");
        }
        if self.palette {
            filtered.remove("display.palette");
        }
        if self.biome {
            filtered.remove("display.biome");
        }
        filtered
    }
}

struct ConfigSyncState {
    origin_client_id: String,
    last_display: Option<PersistedDisplayState>,
    last_workspace: Option<PersistedMuxWorkspace>,
    last_presets: Option<PersistedSessionPresetsState>,
    last_settings: Option<BTreeMap<String, Value>>,
    preset_edits: Vec<Value>,
    pending_entries: BTreeMap<String, Value>,
    in_flight_superseded: HashSet<String>,
    first_dirty_at: Option<Instant>,
    last_dirty_at: Option<Instant>,
    retry_after: Option<Instant>,
    writer: Option<CtlClient<UnixStream>>,
}

impl ConfigSyncState {
    fn new() -> Self {
        let pid = std::process::id().max(1);
        let seq = CONFIG_WRITER_SEQ.fetch_add(1, Ordering::Relaxed);
        Self {
            origin_client_id: format!("owo-mux-cfg-{pid}-{seq}"),
            last_display: None,
            last_workspace: None,
            last_presets: None,
            last_settings: None,
            preset_edits: Vec::new(),
            pending_entries: BTreeMap::new(),
            in_flight_superseded: HashSet::new(),
            first_dirty_at: None,
            last_dirty_at: None,
            retry_after: None,
            writer: None,
        }
    }

    fn arm_display_baseline(&mut self, display: PersistedDisplayState) {
        self.last_display = Some(display);
    }

    fn arm_display_baseline_and_seed(
        &mut self,
        display: PersistedDisplayState,
        startup_cfg: Option<&Map<String, Value>>,
        overrides: DisplayStartupOverrides,
        now: Instant,
    ) {
        if let Some(cfg_map) = startup_cfg {
            let seeds = [
                ("display.mode", display.mode.as_str(), overrides.mode),
                (
                    "display.palette",
                    display.palette.as_str(),
                    overrides.palette,
                ),
                ("display.biome", display.biome.as_str(), overrides.biome),
            ];
            for (key, value, overridden) in seeds {
                let stored = cfg_map.get(key).and_then(Value::as_str);
                if stored.is_none() || (overridden && stored != Some(value)) {
                    self.pending_entries
                        .insert(key.to_owned(), Value::String(value.to_owned()));
                }
            }
            if !self.pending_entries.is_empty() {
                self.first_dirty_at.get_or_insert(now);
                self.last_dirty_at = Some(now);
            }
        }
        self.arm_display_baseline(display);
    }

    fn arm_workspace_baseline(&mut self, ws: PersistedMuxWorkspace) {
        self.last_workspace = Some(ws);
    }

    fn arm_presets_baseline(&mut self, presets: PersistedSessionPresetsState) {
        self.last_presets = Some(presets);
    }

    fn arm_settings_baseline(&mut self, settings: BTreeMap<String, Value>) {
        self.last_settings = Some(settings);
    }

    fn observe_settings(&mut self, settings: BTreeMap<String, Value>, now: Instant) {
        let Some(prev) = self.last_settings.as_ref() else {
            self.last_settings = Some(settings);
            return;
        };
        let mut changed = false;
        for (key, val) in &settings {
            // Only emit keys that already existed in the baseline and changed locally to a non-null
            // value (new schema keys arriving from `config.schema` / `service.component.list` adopt
            // their default without writing back to `owod` until the user edits them, and `Null` ->
            // valid secret/nullable edits still emit on the first edit).
            if let Some(prev_val) = prev.get(key) {
                if prev_val != val && !val.is_null() {
                    self.pending_entries.insert(key.clone(), val.clone());
                    changed = true;
                }
            }
        }
        self.last_settings = Some(settings);
        if changed {
            self.first_dirty_at.get_or_insert(now);
            self.last_dirty_at = Some(now);
        }
    }

    fn on_remote_presets_applied(&mut self, presets: PersistedSessionPresetsState) {
        self.last_presets = Some(presets);
    }

    fn observe_presets(&mut self, presets: PersistedSessionPresetsState, now: Instant) {
        let Some(prev) = self.last_presets.as_ref() else {
            self.last_presets = Some(presets);
            return;
        };
        let mut changed = false;
        if presets.default_session_preset != prev.default_session_preset {
            self.pending_entries.insert(
                "mux.default_session_preset".to_owned(),
                Value::String(presets.default_session_preset.clone()),
            );
            changed = true;
        }
        // Send only edits made here. A stale viewer must not replace entries
        // created independently via CLI or MCP.
        for old in &prev.session_presets {
            if !presets.session_presets.iter().any(|p| p.id == old.id) {
                self.preset_edits.push(json!({"op":"remove","id":old.id}));
            }
        }
        for new in &presets.session_presets {
            if !prev.session_presets.contains(new) {
                self.preset_edits.push(json!({"op":"upsert","preset":new}));
            }
        }
        self.last_presets = Some(presets);
        if changed {
            self.first_dirty_at.get_or_insert(now);
            self.last_dirty_at = Some(now);
        }
    }

    // Serialize catalog edits on the existing control writer, outside the UI
    // lock. A launch in the same batch must follow the owner's acknowledgement.
    fn sync_presets(
        &mut self,
        socket_path: &Path,
        refresh: bool,
    ) -> Result<Option<Vec<CustomSessionPreset>>, CtlError> {
        if refresh && self.preset_edits.is_empty() {
            self.preset_edits.push(json!({"op":"list"}));
        }
        let mut latest = None;
        for arguments in std::mem::take(&mut self.preset_edits) {
            let mut params = Map::new();
            params.insert("service_id".into(), json!("ptyd"));
            params.insert("action".into(), json!("preset"));
            params.insert("arguments".into(), arguments);
            let mut client = match self.writer.take() {
                Some(client) => client,
                None => connect_config_client(socket_path, &self.origin_client_id)?,
            };
            let mut reply = client.call("service.call", params)?;
            self.writer = Some(client);
            let entries = reply.remove("presets").ok_or_else(|| {
                CtlError::InvalidFrame("missing ptyd preset catalog".into())
            })?;
            latest = Some(serde_json::from_value(entries)
                .map_err(|e| CtlError::InvalidFrame(e.to_string()))?);
        }
        Ok(latest)
    }

    fn should_suppress_echo(&self, payload: Option<&Map<String, Value>>) -> bool {
        payload
            .and_then(|p| p.get("origin_client_id"))
            .and_then(Value::as_str)
            == Some(self.origin_client_id.as_str())
    }

    fn on_remote_config_applied(
        &mut self,
        cfg_map: &Map<String, Value>,
        display: PersistedDisplayState,
        ws: PersistedMuxWorkspace,
    ) {
        self.last_display = Some(display);
        if self.last_workspace.is_some() {
            self.last_workspace = Some(ws);
        }
        if let Some(ref mut settings) = self.last_settings {
            for (key, val) in cfg_map {
                if settings.contains_key(key) {
                    settings.insert(key.clone(), val.clone());
                }
            }
        }
        for key in cfg_map.keys() {
            self.pending_entries.remove(key);
            self.in_flight_superseded.insert(key.clone());
        }
        if self.pending_entries.is_empty() {
            self.first_dirty_at = None;
            self.last_dirty_at = None;
        }
    }

    fn observe(
        &mut self,
        display: PersistedDisplayState,
        workspace: Option<PersistedMuxWorkspace>,
        now: Instant,
    ) {
        if self.last_display.is_none() {
            self.last_display = Some(display);
            if let Some(ws) = workspace {
                self.last_workspace = Some(ws);
            }
            return;
        }
        let changes = diff_persisted_entries(
            self.last_display.as_ref(),
            &display,
            self.last_workspace.as_ref(),
            workspace.as_ref(),
        );
        self.last_display = Some(display);
        if let Some(ws) = workspace {
            self.last_workspace = Some(ws);
        }
        if !changes.is_empty() {
            for (k, v) in changes {
                self.pending_entries.insert(k, v);
            }
            self.first_dirty_at.get_or_insert(now);
            self.last_dirty_at = Some(now);
        }
    }

    fn flush_now(&mut self, socket_path: &Path, now: Instant) {
        if self.pending_entries.is_empty() {
            return;
        }
        let batch: Vec<(String, Value)> = self
            .pending_entries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        match send_config_batch(&mut self.writer, socket_path, &self.origin_client_id, &batch) {
            Ok(()) => {
                self.pending_entries.clear();
                self.first_dirty_at = None;
                self.last_dirty_at = None;
                self.retry_after = None;
            }
            Err(err) => {
                self.retry_after = Some(now + CONFIG_WRITE_RETRY_BACKOFF);
                eprintln!("owo-mux config.set persist warning: {err}");
            }
        }
    }

    fn take_due_entries(
        &mut self,
        now: Instant,
        hold_default_preset: bool,
    ) -> Option<Vec<(String, Value)>> {
        self.take_entries_inner(now, hold_default_preset, false)
    }

    fn take_entries_now(
        &mut self,
        now: Instant,
        hold_default_preset: bool,
    ) -> Option<Vec<(String, Value)>> {
        self.take_entries_inner(now, hold_default_preset, true)
    }

    fn take_entries_inner(
        &mut self,
        now: Instant,
        hold_default_preset: bool,
        force: bool,
    ) -> Option<Vec<(String, Value)>> {
        if self.pending_entries.is_empty() {
            return None;
        }
        if !force && self.retry_after.is_some_and(|t| now < t) {
            return None;
        }
        if !force {
            let debounce_ready = self
                .last_dirty_at
                .is_some_and(|t| now.saturating_duration_since(t) >= CONFIG_WRITE_DEBOUNCE);
            let max_wait_ready = self
                .first_dirty_at
                .is_some_and(|t| now.saturating_duration_since(t) >= CONFIG_WRITE_MAX_WAIT);
            if !debounce_ready && !max_wait_ready {
                return None;
            }
        }
        let held_default = hold_default_preset
            .then(|| self.pending_entries.remove("mux.default_session_preset"))
            .flatten();
        if self.pending_entries.is_empty() {
            if let Some(val) = held_default {
                self.pending_entries
                    .insert("mux.default_session_preset".to_owned(), val);
            }
            return None;
        }
        let batch: Vec<(String, Value)> = std::mem::take(&mut self.pending_entries)
            .into_iter()
            .collect();
        self.in_flight_superseded.clear();
        if let Some(val) = held_default {
            self.pending_entries
                .insert("mux.default_session_preset".to_owned(), val);
        } else {
            self.first_dirty_at = None;
            self.last_dirty_at = None;
        }
        Some(batch)
    }

    fn on_async_flush_result(
        &mut self,
        result: Result<(), (Vec<(String, Value)>, String)>,
        now: Instant,
    ) {
        let superseded = std::mem::take(&mut self.in_flight_superseded);
        match result {
            Ok(()) => {
                self.retry_after = None;
            }
            Err((failed_entries, err_msg)) => {
                for (key, value) in failed_entries {
                    if !superseded.contains(&key) {
                        self.pending_entries.entry(key).or_insert(value);
                    }
                }
                if !self.pending_entries.is_empty() {
                    self.first_dirty_at.get_or_insert(now);
                    self.last_dirty_at.get_or_insert(now);
                }
                self.retry_after = Some(now + CONFIG_WRITE_RETRY_BACKOFF);
                eprintln!("owo-mux config.set persist warning: {err_msg}");
            }
        }
    }
}

fn send_config_rpc(
    writer: &mut Option<CtlClient<UnixStream>>,
    socket_path: &Path,
    origin_client_id: &str,
    method: &str,
    params: Map<String, Value>,
) -> Result<(), String> {
    let mut outcome: Result<(), CtlError> =
        Err(CtlError::InvalidParams(format!("{method} not attempted")));
    for attempt in 0..2u8 {
        let reused = writer.is_some();
        let active = match writer.take() {
            Some(c) => Ok(c),
            None => connect_config_client(socket_path, origin_client_id),
        };
        let mut client = match active {
            Ok(c) => c,
            Err(err) => {
                outcome = Err(err);
                break;
            }
        };
        match client.call(method, params.clone()) {
            Ok(_) => {
                *writer = Some(client);
                outcome = Ok(());
                break;
            }
            Err(err @ CtlError::Remote(_)) => {
                *writer = Some(client);
                outcome = Err(err);
                break;
            }
            Err(err) => {
                drop(client);
                let can_retry = attempt == 0 && reused && is_reconnectable_io_error(&err);
                outcome = Err(err);
                if !can_retry {
                    break;
                }
            }
        }
    }
    outcome.map_err(|err| err.to_string())
}

fn send_config_batch(
    writer: &mut Option<CtlClient<UnixStream>>,
    socket_path: &Path,
    origin_client_id: &str,
    batch: &[(String, Value)],
) -> Result<(), String> {
    let entries: Vec<ConfigSetEntry> = batch
        .iter()
        .map(|(key, value)| ConfigSetEntry {
            key: key.clone(),
            value: value.clone(),
            extra: Map::new(),
        })
        .collect();
    let params = match build_config_set_params(origin_client_id, entries) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("owo-mux config.set serialize warning: {err}");
            return Ok(());
        }
    };
    send_config_rpc(writer, socket_path, origin_client_id, "config.set", params)
}

enum ConfigWriteJob {
    SetBatch(Vec<(String, Value)>),
    UndoLast,
}

enum ConfigWriteOutcome {
    SetBatch(Result<(), (Vec<(String, Value)>, String)>),
    Undo(Result<(), String>),
}

/// Dedicated background `PeerRole::Client` worker that executes debounced `config.set` and
/// `config.undo` RPCs off `run_owod_mux_loop` so slow DB writes or reconnects never stall
/// incoming hub frames.
struct ConfigWriterWorker {
    tx: Option<mpsc::Sender<ConfigWriteJob>>,
    rx: mpsc::Receiver<ConfigWriteOutcome>,
    handle: Option<thread::JoinHandle<()>>,
    in_flight: bool,
}

impl ConfigWriterWorker {
    fn spawn(socket_path: PathBuf, origin_client_id: String) -> io::Result<Self> {
        let (job_tx, job_rx) = mpsc::channel::<ConfigWriteJob>();
        let (res_tx, res_rx) = mpsc::channel::<ConfigWriteOutcome>();
        let handle = thread::Builder::new()
            .name("owo-mux-config-writer".into())
            .spawn(move || {
                let mut writer: Option<CtlClient<UnixStream>> = None;
                while let Ok(job) = job_rx.recv() {
                    let msg = match job {
                        ConfigWriteJob::SetBatch(batch) => match send_config_batch(
                            &mut writer,
                            &socket_path,
                            &origin_client_id,
                            &batch,
                        ) {
                            Ok(()) => ConfigWriteOutcome::SetBatch(Ok(())),
                            Err(err) => ConfigWriteOutcome::SetBatch(Err((batch, err))),
                        },
                        ConfigWriteJob::UndoLast => ConfigWriteOutcome::Undo(send_config_rpc(
                            &mut writer,
                            &socket_path,
                            &origin_client_id,
                            "config.undo",
                            Map::new(),
                        )),
                    };
                    if res_tx.send(msg).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            tx: Some(job_tx),
            rx: res_rx,
            handle: Some(handle),
            in_flight: false,
        })
    }

    fn poll_completions(&mut self, config_sync: &mut ConfigSyncState, now: Instant) -> bool {
        let mut needs_config_refresh = false;
        while let Ok(outcome) = self.rx.try_recv() {
            self.in_flight = false;
            match outcome {
                ConfigWriteOutcome::SetBatch(res) => {
                    config_sync.on_async_flush_result(res, now);
                }
                ConfigWriteOutcome::Undo(res) => {
                    if let Err(err) = res {
                        eprintln!("owo-mux config.undo warning: {err}");
                    }
                    needs_config_refresh = true;
                }
            }
        }
        needs_config_refresh
    }

    fn send_undo(
        &mut self,
        action: &ConfigUndoAction,
        config_sync: &mut ConfigSyncState,
    ) -> bool {
        let ConfigUndoAction::UndoLast { key } = action;
        // If the undone edit was still sitting in the local debounce queue (never written to
        // `owod`), cancel it locally so we never undo an unrelated prior global revision.
        if config_sync.pending_entries.remove(key).is_some() {
            if config_sync.pending_entries.is_empty() {
                config_sync.first_dirty_at = None;
                config_sync.last_dirty_at = None;
            }
            return true;
        }
        if self.in_flight {
            return false;
        }
        let Some(ref tx) = self.tx else {
            return false;
        };
        config_sync.pending_entries.clear();
        config_sync.first_dirty_at = None;
        config_sync.last_dirty_at = None;
        if tx.send(ConfigWriteJob::UndoLast).is_ok() {
            self.in_flight = true;
            true
        } else {
            false
        }
    }

    fn flush_if_due(
        &mut self,
        config_sync: &mut ConfigSyncState,
        now: Instant,
        hold_default_preset: bool,
    ) {
        self.flush_inner(config_sync, now, hold_default_preset, false);
    }

    fn flush_now_async(
        &mut self,
        config_sync: &mut ConfigSyncState,
        now: Instant,
        hold_default_preset: bool,
    ) {
        self.flush_inner(config_sync, now, hold_default_preset, true);
    }

    fn flush_inner(
        &mut self,
        config_sync: &mut ConfigSyncState,
        now: Instant,
        hold_default_preset: bool,
        force: bool,
    ) {
        if self.in_flight || self.tx.is_none() {
            return;
        }
        let batch = if force {
            config_sync.take_entries_now(now, hold_default_preset)
        } else {
            config_sync.take_due_entries(now, hold_default_preset)
        };
        let Some(batch) = batch else {
            return;
        };
        if let Some(ref tx) = self.tx {
            match tx.send(ConfigWriteJob::SetBatch(batch)) {
                Ok(()) => {
                    self.in_flight = true;
                }
                Err(mpsc::SendError(ConfigWriteJob::SetBatch(unsent))) => {
                    config_sync.on_async_flush_result(
                        Err((unsent, "config writer channel closed".to_owned())),
                        now,
                    );
                }
                Err(_) => {}
            }
        }
    }

    fn finish_and_join(&mut self, config_sync: &mut ConfigSyncState, now: Instant) {
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            if handle.join().is_err() {
                eprintln!("owo-mux config writer thread panicked during shutdown");
            }
        }
        let _ = self.poll_completions(config_sync, now);
    }
}

impl Drop for ConfigWriterWorker {
    fn drop(&mut self) {
        self.tx = None;
    }
}

fn send_req<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    method: &str,
    params: Map<String, Value>,
    kind: PendingMuxReq,
) -> Result<(), CtlError> {
    let id = *next_req_id;
    *next_req_id = next_req_id.saturating_add(2);
    let dst = if method == "service.call" {
        params
            .get("service_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("owod")
            .to_owned()
    } else {
        "owod".to_owned()
    };
    let env = Envelope::Req {
        id,
        method: method.to_owned(),
        params,
    };
    let req_bytes = serde_json::to_vec(&env).map_or(0, |buf| buf.len());
    write_frame(stream, &env, max_frame_bytes)?;
    pending.insert(
        id,
        InFlightMuxReq {
            kind,
            method: method.to_owned(),
            dst,
            sent_at: Instant::now(),
            req_bytes,
        },
    );
    Ok(())
}

fn send_config_get<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
) -> Result<(), CtlError> {
    send_config_get_with_reset(stream, next_req_id, pending, max_frame_bytes, false)
}

fn send_config_get_with_reset<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    reset_omitted: bool,
) -> Result<(), CtlError> {
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "config.get",
        Map::new(),
        PendingMuxReq::ConfigGet { reset_omitted },
    )
}

fn send_service_start<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    service_id: &str,
) -> Result<(), CtlError> {
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String(service_id.to_owned()));
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.start",
        params,
        PendingMuxReq::ServiceStart {
            service_id: service_id.to_owned(),
        },
    )
}

fn service_entry_is_online(
    map: &Map<String, Value>,
    list_key: &str,
    target_service_id: &str,
    default_online: bool,
) -> bool {
    map.get(list_key)
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                let Some(obj) = entry.as_object() else {
                    return false;
                };
                let sid = obj
                    .get("service_id")
                    .or_else(|| obj.get("id"))
                    .and_then(Value::as_str);
                let online = obj
                    .get("online")
                    .and_then(Value::as_bool)
                    .unwrap_or(default_online);
                sid == Some(target_service_id) && online
            })
        })
}

struct ShmStreamSpec<'a> {
    service_id: &'a str,
    purpose: &'a str,
    max_bytes: u32,
    extra: Map<String, Value>,
    kind: PendingMuxReq,
}

fn request_shm_stream<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    spec: ShmStreamSpec<'_>,
    pending_flag: &mut bool,
) -> Result<(), CtlError> {
    let open = StreamOpenParams {
        service_id: spec.service_id.to_owned(),
        purpose: spec.purpose.to_owned(),
        transports: vec![StreamTransport::Shm],
        fd_kind: Some(StreamFdKind::Shm),
        max_bytes: Some(u64::from(spec.max_bytes)),
        host_id: None,
        extra: spec.extra,
    };
    let map = match serde_json::to_value(&open) {
        Ok(Value::Object(m)) => m,
        _ => {
            return Err(CtlError::InvalidParams(
                "serialize stream.open params failed".into(),
            ));
        }
    };
    *pending_flag = true;
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "stream.open",
        map,
        spec.kind,
    )
}

/// Validates a `stream.open` `ResOk` for an SHM stream, drains its `SCM_RIGHTS` FD (and drains
/// any unexpected `transport == "fd"` descriptor so socket framing never desyncs), and checks
/// the 4-byte BE `stream_id` tag (`stream_id >= 1`, `fd_kind` absent or `"shm"`).
fn recv_shm_stream_open_fd(
    stream_fd: std::os::fd::RawFd,
    result: &Map<String, Value>,
) -> Result<(u32, OwnedFd), (Option<u32>, String)> {
    let transport = result.get("transport").and_then(Value::as_str);
    let stream_id = result
        .get("stream_id")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let close_sid = stream_id.filter(|&id| id > 0);
    if transport != Some("shm") {
        if transport == Some("fd") && stream_id.is_some() {
            let mut drain_tag = [0u8; 4];
            let _ = recv_stream_fd(stream_fd, &mut drain_tag, StreamFdKind::Socket);
        }
        return Err((
            close_sid,
            format!("unexpected transport {transport:?} (expected \"shm\")"),
        ));
    }
    let Some(raw_sid) = stream_id else {
        return Err((
            None,
            "missing or invalid stream_id in stream.open response".to_owned(),
        ));
    };
    let mut tag = [0u8; 4];
    let (n, fd) = match recv_stream_fd(stream_fd, &mut tag, StreamFdKind::Shm) {
        Ok(pair) => pair,
        Err(err) => {
            return Err((
                close_sid,
                format!("recv_stream_fd(stream_id={raw_sid}) failed: {err}"),
            ));
        }
    };
    if raw_sid == 0 {
        return Err((
            None,
            "stream.open response stream_id must be >= 1".to_owned(),
        ));
    }
    if let Some(kind) = result.get("fd_kind").and_then(Value::as_str) {
        if kind != "shm" {
            return Err((
                Some(raw_sid),
                format!("unexpected fd_kind {kind:?} (expected \"shm\")"),
            ));
        }
    }
    let got_tag = u32::from_be_bytes(tag);
    if n != 4 || got_tag != raw_sid {
        return Err((
            Some(raw_sid),
            format!("SCM_RIGHTS tag mismatch for stream_id={raw_sid}: read {n} bytes (tag={got_tag})"),
        ));
    }
    Ok((raw_sid, fd))
}

struct PtyCreateSpec<'a> {
    preset_id: Option<&'a str>,
    ui_session_id: &'a str,
    session_id: Option<&'a str>,
    is_auto_bootstrap: bool,
    title: &'a str,
    folder_id: Option<&'a str>,
    cols: u16,
    rows: u16,
    cwd: Option<&'a str>,
    host_id: Option<&'a str>,
    transport: Option<&'a str>,
    ssh_target: Option<&'a str>,
    agent: Option<&'a str>,
    program: Option<&'a str>,
    args: &'a [String],
}

fn send_pty_session_create_args<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    args: Map<String, Value>,
    kind: PendingMuxReq,
) -> Result<(), CtlError> {
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_create".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        kind,
    )
}

fn request_pty_session_create<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    spec: PtyCreateSpec<'_>,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("title".into(), Value::String(spec.title.to_owned()));
    if let Some(fid) = spec.folder_id.filter(|s| !s.is_empty()) {
        args.insert("folder_id".into(), Value::String(fid.to_owned()));
    }
    let is_remote = matches!(spec.transport, Some("ssh" | "ssm"));
    if let Some(host_id) = spec.host_id.filter(|s| !s.is_empty()) {
        args.insert("host_id".into(), Value::String(host_id.to_owned()));
    }
    if let Some(transport) = spec.transport.filter(|s| !s.is_empty()) {
        args.insert("transport".into(), Value::String(transport.to_owned()));
    }
    if let Some(target) = spec.ssh_target.filter(|s| !s.is_empty()) {
        args.insert("ssh_target".into(), Value::String(target.to_owned()));
    }
    if let Some(agent) = spec.agent.filter(|s| !s.is_empty() && *s != "shell") {
        args.insert("provider".into(), Value::String(agent.to_owned()));
    }
    if let Some(id) = spec.preset_id {
        args.insert("preset_id".into(), Value::String(id.to_owned()));
    } else if !is_remote {
        let program = spec
            .program
            .filter(|s| !s.is_empty())
            .map_or_else(default_user_shell, str::to_owned);
        args.insert("program".into(), Value::String(program));
        if !spec.args.is_empty() {
            args.insert(
                "args".into(),
                Value::Array(spec.args.iter().map(|a| Value::String(a.clone())).collect()),
            );
        }
    }
    if let Some(dir) = spec.cwd.filter(|s| !s.is_empty()) {
        args.insert("cwd".into(), Value::String(dir.to_owned()));
    }
    args.insert("cols".into(), Value::from(spec.cols.max(20)));
    args.insert("rows".into(), Value::from(spec.rows.max(6)));
    args.insert("spawn_pty".into(), Value::Bool(true));

    let explicit_sid = spec.session_id.filter(|s| !s.is_empty());
    let retry_args = (explicit_sid.is_some() && spec.preset_id.is_none())
        .then(|| Box::new(args.clone()));
    if let Some(sid) = explicit_sid {
        args.insert("session_id".into(), Value::String(sid.to_owned()));
    }

    send_pty_session_create_args(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        args,
        PendingMuxReq::PtySessionCreate {
            ui_session_id: spec.ui_session_id.to_owned(),
            is_auto_bootstrap: spec.is_auto_bootstrap,
            retry_args,
        },
    )
}

/// Validates `raw_url` strictly (`x-apple.systempreferences:com.apple.*` only), honors
/// `OWO_APP_LAUNCH=forbid` for hermetic CI, and opens it via `opener` or `/usr/bin/open --`.
/// Must be called without holding `runtime.lock()`.
pub fn open_validated_settings_url_with(
    opener: Option<&LinkOpener>,
    raw_url: &str,
) -> Result<String, String> {
    let valid = validate_system_settings_url(raw_url).map_err(str::to_owned)?;
    if let Some(cb) = opener {
        cb(valid).map_err(|err| format!("System Settings opener failed: {err}"))?;
        return Ok(valid.to_owned());
    }
    if std::env::var("OWO_APP_LAUNCH").ok().as_deref() == Some("forbid") {
        return Err("System Settings launch blocked by OWO_APP_LAUNCH=forbid".to_owned());
    }
    let status = std::process::Command::new("/usr/bin/open")
        .arg("--")
        .arg(valid)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|err| format!("failed to launch /usr/bin/open: {err}"))?;
    if !status.success() {
        return Err(format!("/usr/bin/open exited with status {status}"));
    }
    Ok(valid.to_owned())
}

fn send_auth_perm_call<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    action: &str,
    arguments: Value,
    kind: PendingMuxReq,
) -> Result<(), CtlError> {
    let timeout_ms: u64 = if action == "perm_audit" {
        15_000
    } else {
        10_000
    };
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("auth".into()));
    params.insert("action".into(), Value::String(action.to_owned()));
    params.insert("arguments".into(), arguments);
    params.insert("timeout_ms".into(), Value::from(timeout_ms));
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        kind,
    )
}

fn send_mux_perm_report<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    entries: Vec<MuxTccProbeEntry>,
) -> Result<(), CtlError> {
    let perms_json: Vec<Value> = entries
        .into_iter()
        .map(|e| json!({ "permission": e.permission, "status": e.status }))
        .collect();
    send_auth_perm_call(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "perm_report",
        json!({
            "host_id": "local",
            "bundle_id": "dev.owo.mux",
            "permissions": perms_json,
        }),
        PendingMuxReq::AuthPermReport,
    )
}

fn request_plugin_launch<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    service_id: &str,
    action: Option<&str>,
) -> Result<(), CtlError> {
    if let Some(act) = action.filter(|s| !s.trim().is_empty()) {
        request_service_call_empty(
            stream,
            next_req_id,
            pending,
            max_frame_bytes,
            service_id,
            act,
            PendingMuxReq::PluginLaunch {
                service_id: service_id.to_owned(),
            },
        )
    } else {
        let mut params = Map::new();
        params.insert("service_id".into(), Value::String(service_id.to_owned()));
        send_req(
            stream,
            next_req_id,
            pending,
            max_frame_bytes,
            "service.start",
            params,
            PendingMuxReq::PluginLaunch {
                service_id: service_id.to_owned(),
            },
        )
    }
}

fn request_service_call_empty<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    service_id: &str,
    action: &str,
    kind: PendingMuxReq,
) -> Result<(), CtlError> {
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String(service_id.to_owned()));
    params.insert("action".into(), Value::String(action.to_owned()));
    params.insert("arguments".into(), Value::Object(Map::new()));
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        kind,
    )
}

/// Encodes a queued [`AuthShellAction`] into the `(action, arguments)` payload for an `owod`
/// `service.call` targeting `service_id = "auth"`.
#[must_use]
pub fn encode_auth_shell_action(action: &AuthShellAction) -> (&'static str, Map<String, Value>) {
    let mut args = Map::new();
    match action {
        AuthShellAction::Switch {
            provider,
            profile,
            active_sessions,
        } => {
            args.insert("provider".into(), Value::String(provider.clone()));
            args.insert("profile".into(), Value::String(profile.clone()));
            args.insert("require_immediate".into(), Value::Bool(false));
            if !active_sessions.is_empty() {
                args.insert(
                    "active_sessions".into(),
                    Value::Array(
                        active_sessions
                            .iter()
                            .map(|s| Value::String(s.clone()))
                            .collect(),
                    ),
                );
            }
            ("switch", args)
        }
        AuthShellAction::SwitchConfirm {
            handoff_id,
            approve,
        } => {
            args.insert("handoff_id".into(), Value::String(handoff_id.clone()));
            args.insert("approve".into(), Value::Bool(*approve));
            ("switch_confirm", args)
        }
        AuthShellAction::Login { provider, profile } => {
            args.insert("provider".into(), Value::String(provider.clone()));
            args.insert("profile".into(), Value::String(profile.clone()));
            ("login", args)
        }
        AuthShellAction::Logout { provider, profile } => {
            args.insert("provider".into(), Value::String(provider.clone()));
            if let Some(prof) = profile {
                args.insert("profile".into(), Value::String(prof.clone()));
            }
            ("logout", args)
        }
        AuthShellAction::Probe { provider, profile } => {
            if let Some(prov) = provider {
                args.insert("provider".into(), Value::String(prov.clone()));
            }
            if let Some(prof) = profile {
                args.insert("profile".into(), Value::String(prof.clone()));
            }
            ("probe", args)
        }
    }
}

fn request_auth_shell_action<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    action: &AuthShellAction,
) -> Result<(), CtlError> {
    let (action_name, args) = encode_auth_shell_action(action);
    let kind = match action {
        AuthShellAction::Switch { .. } => PendingMuxReq::AuthSwitch,
        AuthShellAction::SwitchConfirm { .. } => PendingMuxReq::AuthSwitchConfirm,
        AuthShellAction::Login { .. } => PendingMuxReq::AuthLogin,
        AuthShellAction::Logout { .. } => PendingMuxReq::AuthLogout,
        AuthShellAction::Probe { .. } => PendingMuxReq::AuthProbe,
    };
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("auth".to_owned()));
    params.insert("action".into(), Value::String(action_name.to_owned()));
    params.insert("arguments".into(), Value::Object(args));
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        kind,
    )
}

/// Encodes a queued [`BuddyShellAction`] into the `(action, arguments)` payload for an `owod`
/// `service.call` targeting `service_id = "buddy"`.
#[must_use]
pub fn encode_buddy_shell_action(action: &BuddyShellAction) -> (&'static str, Map<String, Value>) {
    let mut args = Map::new();
    match action {
        BuddyShellAction::PropEvent { prop_id, event } => {
            args.insert("prop_id".into(), Value::String(prop_id.clone()));
            args.insert("event".into(), Value::String(event.clone()));
            ("prop_event", args)
        }
        BuddyShellAction::Select { buddy_id } => {
            args.insert("buddy_id".into(), Value::String(buddy_id.clone()));
            ("select", args)
        }
        BuddyShellAction::Equip {
            buddy_id,
            slot,
            gear_id,
        } => {
            args.insert("buddy_id".into(), Value::String(buddy_id.clone()));
            args.insert("slot".into(), Value::String(slot.clone()));
            args.insert(
                "gear_id".into(),
                gear_id.as_ref().map_or(Value::Null, |g| Value::String(g.clone())),
            );
            ("equip", args)
        }
        BuddyShellAction::Care { action } => {
            args.insert("action".into(), Value::String(action.clone()));
            ("care", args)
        }
        BuddyShellAction::Animate { animation } => {
            args.insert("animation".into(), Value::String(animation.clone()));
            ("animate", args)
        }
        BuddyShellAction::Ask {
            prompt,
            workspace_context,
            ..
        } => {
            args.insert("prompt".into(), Value::String(prompt.clone()));
            args.insert("workspace_context".into(), workspace_context.clone());
            ("ask", args)
        }
    }
}

/// Encodes a queued [`MuxBuddyEvent`] into `owod` `events.emit` parameters (`source_service = "mux"`).
#[must_use]
pub fn encode_mux_buddy_event(event: &MuxBuddyEvent) -> EventEmitParams {
    let mut payload = Map::new();
    if !event.summary.is_empty() {
        payload.insert("summary".into(), Value::String(event.summary.clone()));
    }
    if let Some(ref biome) = event.biome {
        payload.insert("biome".into(), Value::String(biome.clone()));
    }
    if let Some(ref sid) = event.session_id {
        payload.insert("session_id".into(), Value::String(sid.clone()));
    }
    EventEmitParams {
        topic: event.topic.clone(),
        source_service: MUX_SERVICE_ID.to_owned(),
        payload,
        hub_epoch: None,
        seq: None,
        origin_host: None,
        hop_count: None,
    }
}

fn emit_mux_buddy_event<W: io::Write>(
    stream: &mut W,
    max_frame_bytes: usize,
    event: &MuxBuddyEvent,
) -> Result<(), CtlError> {
    let emit = encode_mux_buddy_event(event);
    let params = match serde_json::to_value(&emit) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return Err(CtlError::InvalidFrame("events.emit params must be object".into())),
        Err(err) => return Err(CtlError::InvalidFrame(format!("serialize events.emit: {err}"))),
    };
    write_frame(
        stream,
        &Envelope::Notify {
            method: "events.emit".to_owned(),
            seq: None,
            ts_ms: None,
            params,
        },
        max_frame_bytes,
    )
}

fn request_buddy_shell_action<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    action: &BuddyShellAction,
) -> Result<(), CtlError> {
    let (action_name, args) = encode_buddy_shell_action(action);
    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("buddy".to_owned()));
    params.insert("action".into(), Value::String(action_name.to_owned()));
    params.insert("arguments".into(), Value::Object(args));
    let kind = match action {
        BuddyShellAction::Ask { request_id, .. } => PendingMuxReq::BuddyAsk {
            request_id: *request_id,
        },
        _ => PendingMuxReq::BuddyAction,
    };
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        kind,
    )
}

fn parse_pending_handoff_from_authd(
    obj: &Map<String, Value>,
    active_session: &str,
) -> Option<PendingHandoff> {
    let handoff_id = obj.get("handoff_id").and_then(Value::as_str)?.to_owned();
    let provider_id = obj.get("provider").and_then(Value::as_str)?.to_owned();
    let target_profile = obj.get("to_profile").and_then(Value::as_str)?.to_owned();
    let from_profile = obj
        .get("from_profile")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .to_owned();
    let handoff_markdown = obj
        .get("handoff_markdown")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let session_id = if active_session.trim().is_empty() {
        handoff_id.clone()
    } else {
        active_session.to_owned()
    };
    Some(PendingHandoff {
        handoff_id: Some(handoff_id.clone()),
        provider_id: provider_id.clone(),
        from_profile,
        target_profile: target_profile.clone(),
        session_id: session_id.clone(),
        handoff_path: format!("<scratch>/handoff-{handoff_id}.md"),
        secret_ref: format!("keychain://dev.owo.authd.local.{provider_id}/{target_profile}"),
        handoff_markdown,
    })
}

fn request_pty_stream_open<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    ui_session_id: &str,
    pty_session_id: &str,
) -> Result<(), CtlError> {
    request_pty_stream_open_with_framing(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        ui_session_id,
        pty_session_id,
        true,
    )
}

fn request_pty_stream_open_with_framing<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    ui_session_id: &str,
    pty_session_id: &str,
    framed: bool,
) -> Result<(), CtlError> {
    let purpose = if framed {
        format!("pty-framed.{pty_session_id}")
    } else {
        format!("pty.{pty_session_id}")
    };
    let open = StreamOpenParams {
        service_id: "ptyd".to_owned(),
        purpose,
        transports: vec![StreamTransport::Fd],
        fd_kind: Some(StreamFdKind::Socket),
        max_bytes: None,
        host_id: None,
        extra: Map::new(),
    };
    let map = match serde_json::to_value(&open) {
        Ok(Value::Object(m)) => m,
        _ => {
            return Err(CtlError::InvalidParams(
                "serialize pty stream.open params failed".into(),
            ));
        }
    };
    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "stream.open",
        map,
        PendingMuxReq::PtyStreamOpen {
            ui_session_id: ui_session_id.to_owned(),
            pty_session_id: pty_session_id.to_owned(),
            framed,
        },
    )
}

fn request_pty_session_resize<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    session_id: &str,
    dims: (u16, u16),
    metrics: TerminalCellMetrics,
) -> Result<(), CtlError> {
    let clamped_cols = dims.0.max(20);
    let clamped_rows = dims.1.max(6);
    let (xpixel, ypixel) = terminal_pixel_dims_with_metrics(clamped_cols, clamped_rows, metrics);
    let mut args = Map::new();
    args.insert("session_id".into(), Value::String(session_id.to_owned()));
    args.insert("cols".into(), Value::from(clamped_cols));
    args.insert("rows".into(), Value::from(clamped_rows));
    args.insert("xpixel".into(), Value::from(xpixel));
    args.insert("ypixel".into(), Value::from(ypixel));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_resize".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionResize,
    )
}

fn request_pty_session_close<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    session_id: &str,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("session_id".into(), Value::String(session_id.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_close".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionClose,
    )
}

fn request_pty_session_send<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    session_id: &str,
    data: &str,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("session_id".into(), Value::String(session_id.to_owned()));
    args.insert("data".into(), Value::String(data.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_send".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionSend,
    )
}

fn request_pty_session_rename<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    session_id: &str,
    title: &str,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("session_id".into(), Value::String(session_id.to_owned()));
    args.insert("title".into(), Value::String(title.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_rename".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionRename,
    )
}

fn request_pty_session_set_cwd<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    ui_session_id: &str,
    pty_session_id: &str,
    cwd: &str,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("session_id".into(), Value::String(pty_session_id.to_owned()));
    args.insert("cwd".into(), Value::String(cwd.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert(
        "action".into(),
        Value::String("session_set_cwd".to_owned()),
    );
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionSetCwd {
            session: ui_session_id.to_owned(),
            cwd: cwd.to_owned(),
        },
    )
}

const WORKSPACE_AUTO_PRIME_COOLDOWN: Duration = Duration::from_secs(60);

fn fail_closed_mux_gate_decision(cwd: &Path) -> TccGateDecision {
    let folder = TccProtectedFolder::classify(cwd);
    if folder.is_protected() {
        TccGateDecision::Paused {
            folder,
            reason: TccGateBlockReason::DrUnstable,
        }
    } else {
        TccGateDecision::Allowed
    }
}

fn canonical_workspace_key(cwd: &Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

fn should_auto_prime_workspace(
    result: &Map<String, Value>,
    cwd: &Path,
    primed: &HashMap<PathBuf, Instant>,
    now: Instant,
) -> bool {
    if result.get("refreshing") == Some(&Value::Bool(true))
        || result.get("failed") == Some(&Value::Bool(true))
        || result.get("stale") != Some(&Value::Bool(true))
    {
        return false;
    }
    if crate::live_data::resolve_git_repo_root(cwd).is_none() {
        return false;
    }
    let key = canonical_workspace_key(cwd);
    primed
        .get(&key)
        .is_none_or(|last| now.saturating_duration_since(*last) >= WORKSPACE_AUTO_PRIME_COOLDOWN)
}

fn request_pty_session_move<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    session_id: &str,
    folder_id: Option<&str>,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("session_id".into(), Value::String(session_id.to_owned()));
    args.insert(
        "folder_id".into(),
        folder_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or(Value::Null, |fid| Value::String(fid.to_owned())),
    );

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("session_move".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtySessionMove,
    )
}

fn request_pty_folder_create<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    folder_id: &str,
    name: &str,
    sort_order: i64,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("folder_id".into(), Value::String(folder_id.to_owned()));
    args.insert("name".into(), Value::String(name.to_owned()));
    args.insert("sort_order".into(), Value::from(sort_order));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("folder_create".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyFolderCreate,
    )
}

fn request_pty_folder_rename<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    folder_id: &str,
    name: &str,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("folder_id".into(), Value::String(folder_id.to_owned()));
    args.insert("name".into(), Value::String(name.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("folder_rename".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyFolderRename,
    )
}

fn request_pty_folder_delete<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    folder_id: &str,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("folder_id".into(), Value::String(folder_id.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("folder_delete".to_owned()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyFolderDelete,
    )
}

fn request_pty_reconnect<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    ui_session_id: &str,
    pty_session_id: Option<String>,
    host_id: &str,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("host_id".into(), Value::String(host_id.to_owned()));

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("reconnect".into()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyReconnect {
            ui_session_id: ui_session_id.to_owned(),
            pty_session_id,
            host_id: host_id.to_owned(),
        },
    )
}

struct PtyFilePushSpec<'a> {
    ui_session_id: &'a str,
    host_id: &'a str,
    ssh_target: Option<&'a str>,
    local_path: &'a str,
}

fn request_pty_file_push<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    spec: PtyFilePushSpec<'_>,
) -> Result<(), CtlError> {
    let mut args = Map::new();
    args.insert("host_id".into(), Value::String(spec.host_id.to_owned()));
    args.insert(
        "local_path".into(),
        Value::String(spec.local_path.to_owned()),
    );
    if let Some(target) = spec.ssh_target {
        args.insert("ssh_target".into(), Value::String(target.to_owned()));
    }

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("file_push".into()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyFilePush {
            ui_session_id: spec.ui_session_id.to_owned(),
        },
    )
}

fn request_pty_artifact_pull<W: io::Write>(
    stream: &mut W,
    next_req_id: &mut u64,
    pending: &mut HashMap<u64, InFlightMuxReq>,
    max_frame_bytes: usize,
    artifact: &ArtifactRef,
    ssh_target: Option<&str>,
) -> Result<(), CtlError> {
    let art_val = serde_json::to_value(artifact)
        .map_err(|err| CtlError::InvalidParams(format!("serialize artifact_pull failed: {err}")))?;
    let mut args = Map::new();
    args.insert("artifact".into(), art_val);
    if let Some(target) = ssh_target {
        args.insert("ssh_target".into(), Value::String(target.to_owned()));
    }

    let mut params = Map::new();
    params.insert("service_id".into(), Value::String("ptyd".to_owned()));
    params.insert("action".into(), Value::String("artifact_pull".into()));
    params.insert("arguments".into(), Value::Object(args));

    send_req(
        stream,
        next_req_id,
        pending,
        max_frame_bytes,
        "service.call",
        params,
        PendingMuxReq::PtyArtifactPull {
            artifact_id: artifact.artifact_id.clone(),
        },
    )
}

struct ConnectedMuxHub {
    session: DaemonSession<UnixStream>,
    max_frame_bytes: usize,
    pid: u32,
}

enum ConnectedMuxExit {
    HubDraining { reconnect_after_ms: u64 },
    ShutdownSignal,
    HubDisconnected,
}

struct SessionControlGuard<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> {
    runtime: Arc<Mutex<MuxRuntime<T, C, B>>>,
    _selection_lifetime: Arc<()>,
    clean_shutdown: bool,
}

impl<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> Drop for SessionControlGuard<T, C, B> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.runtime.lock() {
            let detached_print = guard.detach_print_shm().is_some();
            guard.pending_print_shm_closes.clear();
            guard.reset_print_shm_backoff();
            if detached_print {
                guard.notify_host_wake();
            }
            if self.clean_shutdown {
                guard.shell.require_selection_control();
                guard.hub_connection_state = HubConnectionState::Disconnected;
                guard.hub_status_message = None;
                let _ = guard.shell.set_terminal_hub_connected(false);
                let _ = guard.shell.set_terminal_ptyd_available(false);
            } else {
                guard.detach_shm();
                guard.set_hub_reconnecting(RECONNECTING_TO_OWO_MSG);
            }
        }
    }
}

fn connect_mux_hub(socket_path: &Path, cursor: SyncCursor) -> Result<ConnectedMuxHub, CtlError> {
    let pid = std::process::id().max(1);
    let hello_params = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Product,
        client: ClientIdentity {
            service_id: Some(MUX_SERVICE_ID.to_owned()),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid,
            instance_id: format!("owo-mux-{pid}"),
        },
        capabilities: vec!["commands".into(), "state".into(), "events".into()],
        features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
        required_features: Vec::new(),
    };
    let session = DaemonSession::connect(
        socket_path,
        Duration::from_secs(5),
        &PeerAuthPolicy::default(),
        &hello_params,
        cursor,
    )?;
    let max_frame_bytes = (session.hello.max_frame_bytes as usize).min(MAX_FRAME_BYTES);
    Ok(ConnectedMuxHub {
        session,
        max_frame_bytes,
        pid,
    })
}

/// Runs the outbound-only `owo-mux` service loop with automatic `owo_ctl::ProductDaemonRunner`
/// reconnection (`EVFILT_VNODE` socket-dir wake, jittered exponential backoff, `hub.draining`
/// honor, persistent `SyncCursor`, and fail-closed `SecurityHalted` on host-security violations).
///
/// Works cleanly when `owod` is offline at startup and recovers session switching, PTY streams,
/// and Buddy SHM with no app restart when `owod` returns.
pub fn run_owod_mux_reconnecting_loop<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
    socket_path: &Path,
    runtime: Arc<Mutex<MuxRuntime<T, C, B>>>,
    shutdown: Arc<AtomicBool>,
) -> RunnerExit {
    if let Ok(mut guard) = runtime.lock() {
        guard.shell.require_selection_control();
        guard.helper_agent_runner.bind_control(socket_path);
        if !socket_path.exists() {
            guard.set_hub_reconnecting(RECONNECTING_TO_OWO_MSG);
        }
    }
    let sync_cursor = std::cell::RefCell::new(SyncCursor::new());
    let seed = u64::from(std::process::id().max(1)) ^ 0x4D55_5852_4543_4F4E;
    let mut runner = ProductDaemonRunner::new_uptime(BackoffConfig::default(), seed)
        .with_socket_path(socket_path.to_path_buf());
    let exit = runner.run(
        shutdown.as_ref(),
        || {
            let prior = sync_cursor.borrow().clone();
            match connect_mux_hub(socket_path, prior) {
                Ok(hub) => Ok(hub),
                Err(err) => {
                    if !is_security_error(&err) {
                        if let Ok(mut guard) = runtime.lock() {
                            guard.set_hub_reconnecting(RECONNECTING_TO_OWO_MSG);
                        }
                    }
                    Err(err)
                }
            }
        },
        |hub| {
            let mut cursor_slot = sync_cursor.borrow_mut();
            match run_owod_mux_connected_session(
                socket_path,
                hub,
                Arc::clone(&runtime),
                Arc::clone(&shutdown),
                &mut cursor_slot,
            ) {
                Ok(ConnectedMuxExit::ShutdownSignal) => SessionExit::Shutdown,
                Ok(ConnectedMuxExit::HubDraining { reconnect_after_ms }) => {
                    SessionExit::Draining { reconnect_after_ms }
                }
                Ok(ConnectedMuxExit::HubDisconnected) => SessionExit::Disconnected,
                Err(RenderError::Ctl(err)) => {
                    if err.is_peer_closed() {
                        SessionExit::Disconnected
                    } else {
                        eprintln!("owo-mux hub session error: {err}");
                        SessionExit::Error(err)
                    }
                }
                Err(err) => {
                    eprintln!("owo-mux hub session error: {err}");
                    SessionExit::Disconnected
                }
            }
        },
    );
    if exit == RunnerExit::SecurityHalted {
        if let Ok(mut guard) = runtime.lock() {
            let msg = runner
                .last_error()
                .map_or_else(
                    || "OwO Control halted on security error".to_owned(),
                    |e| format!("OwO Control security error: {e}"),
                );
            guard.set_hub_security_halted(msg);
        }
    }
    exit
}

/// Runs a single connected session of the outbound-only `owo-mux` service loop on `owod.sock`
/// (`service_id = "mux"`), handling `state.delta`, `event.emit`, `log.record` (`log.subscribe`),
/// `stream.open` buddy SHM and `owo-ptyd` `socketpair` PTY handoffs, and `mux.capture`/`mux.inject`.
pub fn run_owod_mux_loop<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
    socket_path: &Path,
    runtime: Arc<Mutex<MuxRuntime<T, C, B>>>,
    shutdown: Arc<AtomicBool>,
) -> Result<MuxExitReason, RenderError> {
    {
        let mut guard = runtime
            .lock()
            .map_err(|_| RenderError::CommandExecution("Mux runtime unavailable".into()))?;
        guard.shell.require_selection_control();
        guard.helper_agent_runner.bind_control(socket_path);
    }
    let mut cursor = SyncCursor::new();
    let hub = connect_mux_hub(socket_path, cursor.clone())?;
    match run_owod_mux_connected_session(socket_path, hub, runtime, shutdown, &mut cursor)? {
        ConnectedMuxExit::HubDraining { .. } => Ok(MuxExitReason::HubDraining),
        ConnectedMuxExit::ShutdownSignal => Ok(MuxExitReason::ShutdownSignal),
        ConnectedMuxExit::HubDisconnected => Ok(MuxExitReason::HubDisconnected),
    }
}

fn run_owod_mux_connected_session<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
    socket_path: &Path,
    hub: ConnectedMuxHub,
    runtime: Arc<Mutex<MuxRuntime<T, C, B>>>,
    shutdown: Arc<AtomicBool>,
    sync_cursor_out: &mut SyncCursor,
) -> Result<ConnectedMuxExit, RenderError> {
    let ConnectedMuxHub {
        mut session,
        max_frame_bytes,
        pid,
    } = hub;

    let cfg_res = session.call_buffering("config.get", Map::new())?;
    let startup_cfg = match cfg_res.get("config") {
        Some(Value::Object(cfg_map)) => Some(cfg_map.clone()),
        _ => None,
    };
    let startup_cfg_rev = cfg_res.get("config_rev").and_then(Value::as_u64);
    let startup_schema = session.call_buffering("config.schema", Map::new()).ok();
    let startup_components = session
        .call_buffering("service.component.list", Map::new())
        .ok();
    let startup_discover = session.call_buffering("service.discover", Map::new()).ok();

    let hello_epoch = session.hello.hub_epoch;
    let since_seq = session.cursor.since_seq_for_epoch(hello_epoch);
    let ev_sub = EventSubscribeParams {
        topics: vec![
            "config.changed".to_owned(),
            "buddy.audio.cmd".to_owned(),
            "buddy.pack.updated".to_owned(),
            "speak.*".to_owned(),
            "ptyd.*".to_owned(),
            "artifact.*".to_owned(),
            "artifacts.*".to_owned(),
        ],
        hub_epoch: hello_epoch,
        since_seq,
        extra: Map::new(),
    };
    let ev_map = match serde_json::to_value(&ev_sub) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let _ = session.call_buffering("events.subscribe", ev_map)?;

    let watch_map = match serde_json::to_value(&StateWatchParams {
        service_id: None,
        key: None,
        host_id: None,
        hub_epoch: hello_epoch,
        since_seq,
    }) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let watch_res = session.call_buffering("state.watch", watch_map)?;
    // Full snapshot watch satisfied any pending resync cursor flag.
    session.cursor.clear_resync();
    let mut buddy_seen = false;
    let mut ptyd_seen = false;
    let mut print_online = startup_discover
        .as_ref()
        .is_some_and(|d| service_entry_is_online(d, "products", "print", true));
    if let Some(entries) = watch_res.get("snapshot").and_then(Value::as_array) {
        let mut guard = runtime
            .lock()
            .map_err(|_| RenderError::CommandExecution("mux runtime lock poisoned".into()))?;
        guard.permissions_by_service.clear();
        guard.auth_permissions_local.clear();
        let mut seen_print_keys = HashSet::new();
        let mut seen_helper_approvals = false;
        guard.shell_mut().clear_helper_approval_submitting();
        for entry in entries {
            if let Some(obj) = entry.as_object() {
                let svc_id = obj.get("service_id").and_then(Value::as_str);
                let key = obj.get("key").and_then(Value::as_str).unwrap_or_default();
                let payload = obj.get("payload").and_then(Value::as_object);
                if svc_id == Some("buddy") {
                    buddy_seen = true;
                }
                if svc_id == Some("ptyd") {
                    ptyd_seen = true;
                    guard.set_ptyd_available(true);
                    if key == "helper.approvals" {
                        seen_helper_approvals = true;
                    }
                }
                if svc_id == Some("print") {
                    print_online = true;
                }
                if is_print_state_key(svc_id, key) {
                    seen_print_keys.insert(key.to_owned());
                }
                guard.apply_state_delta(svc_id, key, false, payload);
            }
        }
        if !seen_helper_approvals {
            guard.shell_mut().set_helper_pending_approval(None);
        }
        guard.reconcile_print_snapshot_keys(&seen_print_keys);
    }

    let mut config_sync = ConfigSyncState::new();
    let mut config_writer =
        ConfigWriterWorker::spawn(socket_path.to_owned(), config_sync.origin_client_id.clone())
            .map_err(|e| RenderError::CommandExecution(format!("config writer spawn failed: {e}")))?;
    {
        let mut guard = runtime
            .lock()
            .map_err(|_| RenderError::CommandExecution("mux runtime lock poisoned".into()))?;
        if let Some(ref schema_map) = startup_schema {
            let _ = guard.apply_config_schema(schema_map);
        }
        if let Some(ref comp_map) = startup_components {
            let _ = guard.apply_component_list(comp_map);
        }
        if let Some(ref disc_map) = startup_discover {
            let _ = guard.apply_service_discover(disc_map);
        }
        let startup_overrides =
            DisplayStartupOverrides::from_pre_startup(&guard.persisted_display_state());
        if let Some(ref cfg_map) = startup_cfg {
            let effective_cfg = startup_overrides.filter_startup_cfg(cfg_map);
            let _ = guard.apply_config_map_with_rev(&effective_cfg, startup_cfg_rev)?;
        }
        config_sync.arm_display_baseline_and_seed(
            guard.persisted_display_state(),
            startup_cfg.as_ref(),
            startup_overrides,
            Instant::now(),
        );
        if !guard.shell().is_live_workspace() || !ptyd_seen {
            config_sync.arm_workspace_baseline(guard.persisted_workspace_state());
        }
        config_sync.arm_presets_baseline(guard.persisted_session_presets_state());
        config_sync.arm_settings_baseline(guard.persisted_settings_state());
    }

    let reg = RegisterParams {
        service_id: MUX_SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid,
        host_id: None,
        capabilities: vec!["commands".into(), "state".into(), "events".into()],
        abilities: build_mux_ability_manifest(),
        extra: Map::new(),
    };
    let reg_map = match serde_json::to_value(&reg) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let _ = session.call_buffering("service.register", reg_map)?;
    *sync_cursor_out = session.cursor.clone();
    sync_cursor_out.clear_resync();
    let mut buffered_envelopes: VecDeque<Envelope> =
        std::mem::take(&mut session.buffered_frames).into();
    let mut stream = session.client.into_inner();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|err| CtlError::io("set_read_timeout", err))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|err| CtlError::io("set_write_timeout", err))?;
    let mut next_req_id = 101u64;

    // Client and service connections must be distinct. Do not block AppKit or
    // wait on our own service while holding the Mux lock.
    let selection_lifetime = Arc::new(());
    let sender = start_session_client(socket_path.to_owned(), Arc::downgrade(&selection_lifetime))?;
    {
        let mut guard = runtime
            .lock()
            .map_err(|_| RenderError::CommandExecution("Mux runtime unavailable".into()))?;
        guard.shell.session_control = crate::shell::SessionControl::Connected(sender);
        guard.set_hub_connected();
    }
    let mut session_control_guard = SessionControlGuard {
        runtime: Arc::clone(&runtime),
        _selection_lifetime: selection_lifetime,
        clean_shutdown: false,
    };

    let mut pending: HashMap<u64, InFlightMuxReq> = HashMap::new();
    let mut flags = BridgePendingFlags::default();
    let mut log_subscribed = false;
    let mut shm_stream_id: Option<u32> = None;
    let mut shm_backoff = ReconnectMachine::new(
        BackoffConfig {
            initial_ms: 500,
            max_ms: 10_000,
            jitter_pct: 25,
        },
        u64::from(pid) ^ 0xB0DD_5400,
    );
    let mut pty_backoff = ReconnectMachine::new(
        BackoffConfig {
            initial_ms: 500,
            max_ms: 10_000,
            jitter_pct: 25,
        },
        u64::from(pid) ^ 0x5054_5942,
    );
    let mut pty_attached_since: Option<Instant> = None;
    let mut buddy_start_backoff = ReconnectMachine::new(
        BackoffConfig {
            initial_ms: 1_000,
            max_ms: 30_000,
            jitter_pct: 25,
        },
        u64::from(pid) ^ 0xB0DD_57A0,
    );
    let mut buddy_online = buddy_seen;
    let mut mux_perms_bootstrapped = false;
    let mut prev_display_mode = runtime
        .lock()
        .ok()
        .map_or(DisplayMode::Boring, |g| g.display_mode());
    let mut buddy_start_retry_after: Option<Instant> = None;
    let mut pending_undo_queue: VecDeque<ConfigUndoAction> = VecDeque::new();
    let mut pty_stream_ids: HashMap<String, u32> = HashMap::new();
    let mut bootstrapped_initial_pty = false;
    let mut pty_list_checked = false;
    let mut pty_refresh_queued = false;
    let mut preset_sync = PresetSyncState::default();
    let mut agents_loaded = false;
    let mut last_parked_status_sync = Instant::now();
    let mut listed_session: Option<(String, String, String)> = None;
    let mut box_status_checked = false;
    let mut last_health_at: Option<Instant> = None;
    let mut auth_online = false;
    let mut ptyd_online = ptyd_seen;
    let mut workspace_last = None;
    let mut workspace_target: Option<(String, String)> = None;
    let mut workspace_delay = crate::live_data::GITHUB_ISSUES_INTERVAL;
    let mut workspace_auto_prime: Option<(String, String)> = None;
    let mut workspace_auto_primed: HashMap<PathBuf, Instant> = HashMap::new();
    let mut workspace_tcc_paused_key: Option<(
        String,
        String,
        TccProtectedFolder,
        TccGateBlockReason,
    )> = None;
    let mut last_auth_at: Option<Instant> = None;
    let mut speak_online = false;
    let mut last_speak_at: Option<Instant> = None;
    let mut last_want_print_device: Option<String> = None;

    while !shutdown.load(Ordering::Acquire) {
        let (
            mode,
            shm_attached,
            buddy_installed,
            buddy_enabled,
            pty_attached,
            active_pty_detached,
            active_is_print,
            (
                active_print_device,
                mut print_shm_attached,
                attached_print_device,
                mut print_shm_retry_ready,
                pending_print_closes,
            ),
            is_live_ws,
            active_ui_id,
            active_cwd,
            live_pty_id,
            pty_map_snapshot,
            stale_pty_streams,
            (show_files, artifact_opens),
            cols,
            rows,
            (
                actions,
                auth_actions,
                buddy_actions,
                monitor_actions,
                speak_actions,
                helper_approval_actions,
                config_undo_actions,
                mux_buddy_events,
            ),
            (
                force_owod_refresh,
                ptyd_refresh_requested,
                workspace_refresh,
                box_wake_requested,
            ),
            wire_inspector_open,
            display_snapshot,
            workspace_snapshot,
            presets_snapshot,
            settings_snapshot,
        ) = {
            let mut guard = runtime
                .lock()
                .map_err(|_| RenderError::CommandExecution("mux runtime lock poisoned".into()))?;
            let host_owns_visible_pty =
                guard.host_wake.is_some() && guard.host_polls_pty && !guard.pacer.is_occluded();
            if host_owns_visible_pty {
                if last_parked_status_sync.elapsed() >= Duration::from_millis(500) {
                    last_parked_status_sync = Instant::now();
                    if guard.sync_parked_background_sessions() {
                        guard.notify_host_wake();
                    }
                }
            } else if let Err(err) = guard.poll_active_terminal_from_bridge() {
                eprintln!("owo-mux active terminal poll error: {err}");
            }
            if !guard.pacer.is_occluded() && guard.poll_print_shm() {
                guard.notify_host_wake();
            }
            let mode = guard.display_mode();
            let shm_attached = guard.is_shm_attached();
            let buddy_installed = buddy_seen || guard.buddy_installed();
            let buddy_enabled = guard.buddy_enabled();
            let pty_attached = guard.shell().terminal().is_attached();
            let active_is_print = guard.shell().is_active_session_print();
            let active_print_device = guard.shell().active_print_device_id().map(ToOwned::to_owned);
            let print_shm_attached = guard.is_print_shm_attached();
            let attached_print_device = guard.print_shm_device_id().map(ToOwned::to_owned);
            let print_shm_retry_ready = guard
                .print_shm_retry_after()
                .is_none_or(|t| Instant::now() >= t);
            let pending_print_closes = guard.take_pending_print_shm_closes();
            let is_live_ws = guard.shell().is_live_workspace();
            let active_ui_id = guard.shell().left_rail().active_session_id().to_owned();
            let active_cwd = guard
                .shell()
                .active_session_cwd()
                .to_string_lossy()
                .into_owned();
            let live_pty_id = guard
                .pty_id_for_session(&active_ui_id)
                .map(ToOwned::to_owned);
            let active_pty_detached = live_pty_id
                .as_deref()
                .is_some_and(|sid| guard.detached_pty_ids.contains(sid));
            let pty_map_snapshot = guard.pty_id_by_session.clone();
            let stale_pty_streams: Vec<(String, u32)> = pty_stream_ids
                .iter()
                .filter_map(|(ui_id, &sid)| {
                    let exists = guard
                        .shell()
                        .left_rail()
                        .sessions()
                        .iter()
                        .any(|s| s.id == *ui_id);
                    let detached = guard
                        .shell()
                        .terminal_for_session(ui_id)
                        .is_none_or(|t| !t.is_attached());
                    (!exists || detached).then(|| (ui_id.clone(), sid))
                })
                .collect();
            let cols = guard.shell().terminal().screen().cols();
            let rows = guard.shell().terminal().screen().rows();
            let actions = guard.drain_pty_actions();
            let auth_actions = guard.shell_mut().take_auth_actions();
            let buddy_actions = guard.shell_mut().take_buddy_actions();
            let monitor_actions = guard.shell_mut().take_monitor_actions();
            let speak_actions = guard.shell_mut().take_speak_actions();
            let helper_approval_actions = guard.shell_mut().take_helper_approval_actions();
            let config_undo_actions = guard.shell_mut().take_config_undo_actions();
            let mux_buddy_events = guard.shell_mut().take_mux_buddy_events();
            let force_owod_refresh = guard.take_owod_refresh_requested();
            let ptyd_refresh_requested = guard.take_ptyd_refresh_requested();
            let box_wake_requested = guard.take_box_wake_requested_if(ptyd_seen);
            let wire_inspector_open =
                guard.shell().monitor_wire().mode() == MonitorOverlay::WireInspector;
            let display_snapshot = guard.persisted_display_state();
            let workspace_ready = !is_live_ws || !ptyd_seen || pty_list_checked;
            let workspace_snapshot = workspace_ready.then(|| guard.persisted_workspace_state());
            let presets_snapshot = guard.persisted_session_presets_state();
            let settings_snapshot = guard.persisted_settings_state();
            (
                mode,
                shm_attached,
                buddy_installed,
                buddy_enabled,
                pty_attached,
                active_pty_detached,
                active_is_print,
                (
                    active_print_device,
                    print_shm_attached,
                    attached_print_device,
                    print_shm_retry_ready,
                    pending_print_closes,
                ),
                is_live_ws,
                active_ui_id,
                active_cwd,
                live_pty_id,
                pty_map_snapshot,
                stale_pty_streams,
                (
                    guard.shell().right_panel().is_open
                        && guard.shell().right_panel().active_tab
                            == crate::right_panel::RightPanelTab::Files,
                    std::mem::take(&mut guard.artifact_opens),
                ),
                cols,
                rows,
                (
                    actions,
                    auth_actions,
                    buddy_actions,
                    monitor_actions,
                    speak_actions,
                    helper_approval_actions,
                    config_undo_actions,
                    mux_buddy_events,
                ),
                (
                    force_owod_refresh,
                    ptyd_refresh_requested,
                    guard.workspace_refresh.take(),
                    box_wake_requested,
                ),
                wire_inspector_open,
                display_snapshot,
                workspace_snapshot,
                presets_snapshot,
                settings_snapshot,
            )
        };

        // Release owod StreamBroker quota slots for any PTY streams that closed or detached.
        for (ui_id, sid) in stale_pty_streams {
            if pty_stream_ids.remove(&ui_id) == Some(sid) {
                send_stream_close(&mut stream, max_frame_bytes, sid, "pty_detached");
            }
        }

        for (sid, reason) in pending_print_closes {
            send_stream_close(&mut stream, max_frame_bytes, sid, reason);
        }

        // Sweep stalled in-flight RPCs so no `*_pending` bool wedges forever.
        let mut preset_edit_failed = false;
        let sweep = sweep_expired_pending_reqs(
            &mut pending,
            &mut flags,
            &mut shm_backoff,
            Instant::now(),
            PENDING_RPC_TIMEOUT,
        );
        if let Some(is_edit) = sweep.preset_sync {
            if is_edit {
                preset_edit_failed = true;
            }
            preset_sync.rollback_failed(
                &runtime,
                &mut config_sync,
                &mut pty_refresh_queued,
                &mut bootstrapped_initial_pty,
                is_edit,
                "Preset sync timed out.",
            );
        }
        if !sweep.buddy_asks.is_empty()
            || !sweep.helper_approvals.is_empty()
            || sweep.shm_timeout_err.is_some()
            || sweep.print_shm_timeout.is_some()
        {
            if let Ok(mut guard) = runtime.lock() {
                let now_ms = guard.clock.now_ms();
                for request_id in sweep.buddy_asks {
                    let _ = guard.shell_mut().apply_buddy_ask_response(
                        request_id,
                        Err("Buddy request timed out.".to_owned()),
                        now_ms,
                    );
                }
                for approval_id in sweep.helper_approvals {
                    guard.shell_mut().apply_helper_approval_result(
                        &approval_id,
                        Err("approval request timed out"),
                    );
                }
                if let Some(err_msg) = sweep.shm_timeout_err {
                    guard.set_last_shm_error(Some(err_msg));
                }
                if let Some((device_id, err_msg)) = sweep.print_shm_timeout {
                    if guard.shell().active_print_device_id() == Some(device_id.as_str()) {
                        guard.record_print_shm_failure(err_msg);
                    }
                }
            }
        }

        if box_wake_requested && ptyd_seen {
            if let Err(err) = request_service_call_empty(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "ptyd",
                "box_wake",
                PendingMuxReq::PtyBoxWake,
            ) {
                eprintln!("owo-mux pty box_wake dispatch failed: {err}");
            }
        }

        // Fetch on presentation, session/CWD changes, reconnect retry, and explicit refresh. No per-frame directory walk.
        let target = live_pty_id
            .as_ref()
            .filter(|_| show_files)
            .map(|id| (active_ui_id.clone(), id.clone(), active_cwd.clone()));
        let active_cwd_sync_pending = flags.in_flight_set_cwds.contains_key(&active_ui_id)
            || actions.iter().any(|action| {
                matches!(
                    action,
                    PtyShellAction::SetSessionCwd { session_id, .. } if *session_id == active_ui_id
                )
            });
        if target.is_none() {
            listed_session = None;
            flags.artifact_list_retry_after = None;
        } else if let Some((session, id, cwd)) = &target {
            let explicit = force_owod_refresh || ptyd_refresh_requested;
            if explicit && flags.artifact_list_pending {
                listed_session = None;
            }
            let now_art = Instant::now();
            let retry_ready = explicit
                || flags
                    .artifact_list_retry_after
                    .is_none_or(|at| now_art >= at);
            if !active_cwd_sync_pending
                && !flags.artifact_list_pending
                && retry_ready
                && (listed_session.as_ref() != target.as_ref() || explicit)
            {
                let params = Map::from_iter([
                    ("service_id".into(), json!("ptyd")),
                    ("action".into(), json!("artifact_list")),
                    ("arguments".into(), json!({"session_id": id})),
                ]);
                send_req(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    "service.call",
                    params,
                    PendingMuxReq::ArtifactList {
                        session: session.clone(),
                        pty: id.clone(),
                        cwd: cwd.clone(),
                    },
                )?;
                flags.artifact_list_pending = true;
                flags.artifact_list_retry_after = None;
            }
        }
        for (session, path) in artifact_opens {
            let params = Map::from_iter([
                ("service_id".into(), json!("ptyd")),
                ("action".into(), json!("artifact_open")),
                ("arguments".into(), json!({"path":path})),
            ]);
            send_req(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "service.call",
                params,
                PendingMuxReq::ArtifactOpen { session, path },
            )?;
        }
        for approval_act in helper_approval_actions {
            let mut arguments = Map::new();
            arguments.insert("op".into(), json!("approve"));
            arguments.insert("id".into(), json!(approval_act.turn_id));
            arguments.insert("approval_id".into(), json!(approval_act.approval_id));
            arguments.insert("decision".into(), json!(approval_act.decision.as_str()));
            if let Some(val) = approval_act.value {
                arguments.insert("value".into(), json!(val));
            }
            let params = Map::from_iter([
                ("service_id".into(), json!("ptyd")),
                ("action".into(), json!("helper")),
                ("arguments".into(), Value::Object(arguments)),
            ]);
            send_req(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "service.call",
                params,
                PendingMuxReq::HelperApprove {
                    approval_id: approval_act.approval_id,
                    decision: approval_act.decision.as_str().to_owned(),
                },
            )?;
        }
        let now_cfg = Instant::now();
        if config_writer.poll_completions(&mut config_sync, now_cfg) {
            if let Err(err) = send_config_get_with_reset(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                true,
            ) {
                eprintln!("owo-mux post-undo config.get failed: {err}");
            }
        }
        pending_undo_queue.extend(config_undo_actions);
        let mut undo_consumed = false;
        while let Some(undo_act) = pending_undo_queue.front() {
            if config_writer.send_undo(undo_act, &mut config_sync) {
                let _ = pending_undo_queue.pop_front();
                undo_consumed = true;
            } else {
                break;
            }
        }
        if undo_consumed {
            // Re-arm baselines to the undone UI state so `observe*` does not re-queue a stale
            // `config.set` on top of the cancelled debounce or in-flight `config.undo`.
            config_sync.arm_display_baseline(display_snapshot);
            if let Some(ws) = workspace_snapshot {
                config_sync.arm_workspace_baseline(ws);
            }
            config_sync.arm_presets_baseline(presets_snapshot);
            config_sync.arm_settings_baseline(settings_snapshot);
        } else {
            config_sync.observe(display_snapshot, workspace_snapshot, now_cfg);
            config_sync.observe_presets(presets_snapshot, now_cfg);
            config_sync.observe_settings(settings_snapshot, now_cfg);
        }
        let refresh_presets =
            ptyd_seen && (!preset_sync.loaded || force_owod_refresh || ptyd_refresh_requested);
        for edit_args in std::mem::take(&mut config_sync.preset_edits) {
            preset_sync.queue.push_back((edit_args, true));
        }
        if refresh_presets && !flags.preset_sync_pending && preset_sync.queue.is_empty() {
            preset_sync.queue.push_back((json!({"op": "list"}), false));
        }
        if !flags.preset_sync_pending {
            if let Some((arguments, is_edit)) = preset_sync.queue.pop_front() {
                let mut params = Map::new();
                params.insert("service_id".into(), json!("ptyd"));
                params.insert("action".into(), json!("preset"));
                params.insert("arguments".into(), arguments);
                match send_req(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    "service.call",
                    params,
                    PendingMuxReq::PtyPresetSync { is_edit },
                ) {
                    Ok(()) => {
                        flags.preset_sync_pending = true;
                        flags.preset_edit_in_flight = is_edit;
                    }
                    Err(err) => {
                        if is_edit {
                            preset_edit_failed = true;
                        }
                        preset_sync.rollback_failed(
                            &runtime,
                            &mut config_sync,
                            &mut pty_refresh_queued,
                            &mut bootstrapped_initial_pty,
                            is_edit,
                            &err.to_string(),
                        );
                        eprintln!("owo-mux preset sync dispatch failed: {err}");
                    }
                }
            }
        }
        let agent_sync_ready = flags
            .agent_sync_retry_after
            .is_none_or(|deadline| now_cfg >= deadline);
        let refresh_agents =
            ptyd_seen && (!agents_loaded || force_owod_refresh || ptyd_refresh_requested);
        if refresh_agents && !flags.agent_sync_pending && agent_sync_ready {
            let mut params = Map::new();
            params.insert("service_id".into(), json!("ptyd"));
            params.insert("action".into(), json!("agent"));
            params.insert("arguments".into(), json!({"op": "list"}));
            match send_req(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "service.call",
                params,
                PendingMuxReq::PtyAgentSync,
            ) {
                Ok(()) => {
                    flags.agent_sync_pending = true;
                    flags.agent_sync_retry_after = None;
                }
                Err(err) => {
                    flags.agent_sync_retry_after = Some(now_cfg + Duration::from_secs(5));
                    if let Ok(mut guard) = runtime.lock() {
                        guard.reload_agent_registry_from_owo_home();
                    }
                    eprintln!("owo-mux agent sync dispatch failed: {err}");
                }
            }
        }
        let preset_edit_pending = flags.preset_edit_in_flight || preset_sync.has_queued_edits();

        // Fun-mode Catch-22 fix (#385): when transitioning `boring -> fun` (or already in Fun
        // with `buddy` installed & enabled but offline), flush `display.mode = "fun"` asynchronously
        // on `ConfigWriterWorker` (preserving `#399` non-blocking hub loop), wait for it to land,
        // then explicitly cold-start `buddy` via `service.start` with exponential backoff.
        let entered_fun = prev_display_mode != DisplayMode::Fun && mode == DisplayMode::Fun;
        prev_display_mode = mode;
        let wants_buddy_start =
            mode == DisplayMode::Fun && buddy_installed && buddy_enabled && !buddy_online;
        if wants_buddy_start && config_sync.pending_entries.contains_key("display.mode") {
            config_writer.flush_now_async(&mut config_sync, now_cfg, preset_edit_pending);
        } else {
            config_writer.flush_if_due(&mut config_sync, now_cfg, preset_edit_pending);
        }
        if wants_buddy_start {
            if entered_fun {
                buddy_start_backoff.on_handshake_complete();
                buddy_start_retry_after = None;
            }
            let display_mode_committed =
                !config_writer.in_flight && !config_sync.pending_entries.contains_key("display.mode");
            let start_due = !flags.buddy_start_in_flight
                && display_mode_committed
                && buddy_start_retry_after.is_none_or(|t| now_cfg >= t);
            if start_due {
                match send_service_start(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    "buddy",
                ) {
                    Ok(()) => {
                        flags.buddy_start_in_flight = true;
                        let delay = buddy_start_backoff.on_failure();
                        buddy_start_retry_after = Some(now_cfg + delay);
                    }
                    Err(err) => {
                        let delay = buddy_start_backoff.on_failure();
                        buddy_start_retry_after = Some(now_cfg + delay);
                        eprintln!("owo-mux service.start(buddy) dispatch failed: {err}");
                    }
                }
            }
        } else if mode == DisplayMode::Boring || !buddy_enabled || buddy_online {
            buddy_start_backoff.on_handshake_complete();
            buddy_start_retry_after = None;
            flags.buddy_start_in_flight = false;
        }

        // Dispatch `Cmd+M` System Health & Permissions actions (`updater.check`, `service.stop`/
        // `service.start`, `<svc>.request_permission`).
        for mon_action in monitor_actions {
            match mon_action {
                MonitorAction::UpdateNow => {
                    if let Err(err) = request_service_call_empty(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        "updater",
                        "check",
                        PendingMuxReq::UpdaterCheck,
                    ) {
                        eprintln!("owo-mux updater.check dispatch failed: {err}");
                    }
                }
                MonitorAction::RestartService { service_id, online } => {
                    if online {
                        let mut svc_params = Map::new();
                        svc_params.insert("service_id".into(), Value::String(service_id.clone()));
                        if let Err(err) = send_req(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            "service.stop",
                            svc_params,
                            PendingMuxReq::ServiceStopForRestart {
                                service_id: service_id.clone(),
                            },
                        ) {
                            eprintln!("owo-mux service.stop({service_id}) failed: {err}");
                        }
                    } else if let Err(err) = send_service_start(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &service_id,
                    ) {
                        eprintln!("owo-mux service.start({service_id}) failed: {err}");
                    }
                }
                MonitorAction::RequestPermission {
                    service_id,
                    permission,
                    mode,
                } => {
                    let mut params = Map::new();
                    params.insert("service_id".into(), Value::String(service_id.clone()));
                    params.insert("action".into(), Value::String("request_permission".into()));
                    params.insert(
                        "arguments".into(),
                        json!({ "permission": permission, "mode": mode }),
                    );
                    params.insert("timeout_ms".into(), Value::from(15_000_u64));
                    if let Err(err) = send_req(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        "service.call",
                        params,
                        PendingMuxReq::RequestPermission {
                            service_id: service_id.clone(),
                            permission: permission.clone(),
                        },
                    ) {
                        eprintln!("owo-mux {service_id}.request_permission dispatch failed: {err}");
                    }
                    if mode == "open_settings" && auth_online {
                        let bundle_id = canonical_bundle_id_for_service(&service_id);
                        if let Err(err) = send_auth_perm_call(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            "perm_guide",
                            json!({
                                "host_id": "local",
                                "bundle_id": bundle_id,
                                "permission": permission,
                            }),
                            PendingMuxReq::AuthPermGuide {
                                bundle_id,
                                permission,
                                open_settings: false,
                                unlock_folder: None,
                            },
                        ) {
                            eprintln!("owo-mux auth.perm_guide dispatch failed: {err}");
                        }
                    }
                }
                MonitorAction::RefreshPermissions => {
                    // On explicit user Re-check after an unlock walkthrough with verified DR,
                    // unlock the folder latch and perform one user-initiated folder read check
                    // so `auth.perm_report` synchronizes `owo-authd` and `owo-ptyd` via `owod`.
                    let mut folder_recheck_entry: Option<MuxTccProbeEntry> = None;
                    if let Ok(mut guard) = runtime.lock() {
                        let unlock_target = guard
                            .shell
                            .monitor_wire()
                            .snapshot()
                            .active_permission_guide
                            .as_ref()
                            .filter(|g| !g.dr_blocked)
                            .and_then(|g| {
                                g.unlock_folder
                                    .as_deref()
                                    .and_then(TccProtectedFolder::from_permission_slug)
                                    .or_else(|| {
                                        TccProtectedFolder::from_permission_slug(&g.permission)
                                    })
                            });
                        if let Some(folder) = unlock_target {
                            if guard.unlock_tcc_scope(folder) {
                                workspace_last = None;
                                workspace_tcc_paused_key = None;
                                listed_session = None;
                                if let Some(slug) = folder.permission_slug() {
                                    let probe_path = Path::new(&active_cwd);
                                    if guard.tcc_gate.classify_path(probe_path) == folder {
                                        match std::fs::read_dir(probe_path) {
                                            Ok(_) => {
                                                guard.tcc_gate.observe_success(probe_path);
                                                folder_recheck_entry = Some(MuxTccProbeEntry {
                                                    permission: slug.to_owned(),
                                                    status: "granted".to_owned(),
                                                });
                                            }
                                            Err(err) if is_permission_denied_io_error(&err) => {
                                                guard.tcc_gate.latch_eperm(folder);
                                                guard.record_tcc_scope_paused(
                                                    &active_ui_id,
                                                    probe_path,
                                                    folder,
                                                    TccGateBlockReason::EpermLatched,
                                                );
                                                folder_recheck_entry = Some(MuxTccProbeEntry {
                                                    permission: slug.to_owned(),
                                                    status: "denied".to_owned(),
                                                });
                                            }
                                            Err(_) => {}
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let mut report_entries = runtime
                        .lock()
                        .ok()
                        .map(|g| g.mux_tcc_report_entries())
                        .unwrap_or_default();
                    if let Some(entry) = folder_recheck_entry {
                        report_entries.retain(|e| e.permission != entry.permission);
                        report_entries.push(entry);
                    }
                    if !report_entries.is_empty() {
                        if let Err(err) = send_mux_perm_report(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            report_entries,
                        ) {
                            eprintln!("owo-mux auth.perm_report dispatch failed: {err}");
                        }
                    } else if let Err(err) = send_auth_perm_call(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        "perm_list",
                        json!({ "host_id": "local" }),
                        PendingMuxReq::AuthPermList,
                    ) {
                        eprintln!("owo-mux auth.perm_list dispatch failed: {err}");
                    }
                }
                MonitorAction::AuditPermissions => {
                    if let Err(err) = send_auth_perm_call(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        "perm_audit",
                        json!({ "host_id": "local" }),
                        PendingMuxReq::AuthPermAudit,
                    ) {
                        eprintln!("owo-mux auth.perm_audit dispatch failed: {err}");
                    }
                }
                MonitorAction::OpenPermissionGuide {
                    bundle_id,
                    permission,
                    open_settings,
                } => {
                    if let Err(err) = send_auth_perm_call(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        "perm_guide",
                        json!({
                            "host_id": "local",
                            "bundle_id": bundle_id,
                            "permission": permission,
                        }),
                        PendingMuxReq::AuthPermGuide {
                            bundle_id,
                            permission,
                            open_settings,
                            unlock_folder: None,
                        },
                    ) {
                        eprintln!("owo-mux auth.perm_guide dispatch failed: {err}");
                    }
                }
                MonitorAction::UnlockFolderScope {
                    bundle_id,
                    permission,
                    folder_label,
                } => {
                    // Fail-closed DR check first: if already known unstable, block immediately
                    // without calling System Settings or clearing the latch; otherwise run
                    // `auth.perm_audit` before running `auth.perm_guide`.
                    let known_offenders: Vec<String> = runtime
                        .lock()
                        .ok()
                        .map(|g| {
                            g.shell
                                .monitor_wire()
                                .snapshot()
                                .permissions
                                .iter()
                                .filter(|r| {
                                    r.has_unstable_dr()
                                        && (r.bundle_id == bundle_id || r.is_bare_daemon)
                                })
                                .map(|r| r.app_name.clone())
                                .collect::<std::collections::BTreeSet<_>>()
                                .into_iter()
                                .collect()
                        })
                        .unwrap_or_default();
                    if !known_offenders.is_empty() {
                        if let Ok(mut guard) = runtime.lock() {
                            let blocked = build_dr_blocked_unlock_guide(
                                &bundle_id,
                                &permission,
                                &folder_label,
                                &known_offenders,
                            );
                            guard.set_active_permission_guide(Some(blocked));
                            guard.notify_host_wake();
                        }
                    } else if let Err(err) = send_auth_perm_call(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        "perm_audit",
                        json!({ "host_id": "local" }),
                        PendingMuxReq::AuthPermAuditForUnlock {
                            bundle_id: bundle_id.clone(),
                            permission: permission.clone(),
                            folder_label: folder_label.clone(),
                        },
                    ) {
                        eprintln!("owo-mux auth.perm_audit (unlock) dispatch failed: {err}");
                        if let Ok(mut guard) = runtime.lock() {
                            let blocked = build_dr_blocked_unlock_guide(
                                &bundle_id,
                                &permission,
                                &folder_label,
                                &[format!("DR audit dispatch failed: {err}")],
                            );
                            guard.set_active_permission_guide(Some(blocked));
                            guard.notify_host_wake();
                        }
                    }
                }
                MonitorAction::OpenGuideSettingsUrl => {
                    let pending_open = runtime.lock().ok().and_then(|guard| {
                        let guide = guard
                            .shell
                            .monitor_wire()
                            .snapshot()
                            .active_permission_guide
                            .clone()?;
                        if guide.dr_blocked {
                            return None;
                        }
                        Some((guide, guard.permission_url_opener()))
                    });
                    if let Some((mut guide, opener)) = pending_open {
                        let open_res =
                            open_validated_settings_url_with(opener.as_ref(), &guide.settings_url);
                        guide.status_note = Some(match open_res {
                            Ok(_) => format!("Opened System Settings -> {}", guide.settings_pane),
                            Err(err) => err,
                        });
                        if let Ok(mut guard) = runtime.lock() {
                            guard.set_active_permission_guide(Some(guide));
                            guard.notify_host_wake();
                        }
                    }
                }
            }
        }

        // Dispatch Right Panel Speak tab actions (`speak.dictation_toggle`, `speak.meeting_start`,
        // `speak.meeting_stop`) over `owod` `service.call`.
        for speak_action in speak_actions {
            let action_name = match speak_action {
                SpeakShellAction::DictationToggle => "dictation_toggle",
                SpeakShellAction::MeetingStart => "meeting_start",
                SpeakShellAction::MeetingStop => "meeting_stop",
            };
            if let Err(err) = request_service_call_empty(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "speak",
                action_name,
                PendingMuxReq::SpeakAction {
                    action: action_name,
                },
            ) {
                eprintln!("owo-mux speak.{action_name} dispatch failed: {err}");
            }
        }

        // Lazy `log.subscribe` / `log.unsubscribe` gated strictly on Wire Inspector visibility.
        if !wire_inspector_open {
            flags.log_sub_retry_after = None;
        }
        let log_sub_retry_ready = flags.log_sub_retry_after.is_none_or(|t| now_cfg >= t);
        let log_sub_req = match next_wire_log_sub_action(
            wire_inspector_open,
            log_subscribed,
            flags.log_sub_pending,
        ) {
            WireLogSubAction::Subscribe if log_sub_retry_ready => {
                Some(("log.subscribe", PendingMuxReq::LogSubscribe))
            }
            WireLogSubAction::Unsubscribe => {
                Some(("log.unsubscribe", PendingMuxReq::LogUnsubscribe))
            }
            _ => None,
        };
        if let Some((method, kind)) = log_sub_req {
            match send_req(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                method,
                Map::new(),
                kind,
            ) {
                Ok(()) => flags.log_sub_pending = true,
                Err(err) => eprintln!("owo-mux {method} dispatch failed: {err}"),
            }
        }

        if force_owod_refresh {
            last_health_at = None;
            last_auth_at = None;
            last_speak_at = None;
            flags.pty_retry_after = None;
            flags.shm_retry_after = None;
            shm_backoff.on_handshake_complete();
            if let Ok(mut guard) = runtime.lock() {
                guard.reset_print_shm_backoff();
            }
            print_shm_retry_ready = true;
            for (method, kind) in [
                ("config.schema", PendingMuxReq::ConfigSchema),
                ("service.component.list", PendingMuxReq::ComponentList),
                ("service.discover", PendingMuxReq::ServiceDiscover),
            ] {
                if let Err(err) = send_req(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    method,
                    Map::new(),
                    kind,
                ) {
                    eprintln!("owo-mux refresh {method} failed: {err}");
                }
            }
            if let Err(err) =
                send_config_get(&mut stream, &mut next_req_id, &mut pending, max_frame_bytes)
            {
                eprintln!("owo-mux refresh config.get failed: {err}");
            }
            if is_live_ws && ptyd_seen && !flags.pty_folder_list_pending {
                match request_service_call_empty(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    "ptyd",
                    "folder_list",
                    PendingMuxReq::PtyFolderList,
                ) {
                    Ok(()) => flags.pty_folder_list_pending = true,
                    Err(err) => eprintln!("owo-mux refresh ptyd.folder_list failed: {err}"),
                }
            }
            if is_live_ws && ptyd_seen && !flags.pty_list_pending {
                match request_service_call_empty(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    "ptyd",
                    "session_list",
                    PendingMuxReq::PtySessionList {
                        requested_active: active_ui_id.clone(),
                    },
                ) {
                    Ok(()) => flags.pty_list_pending = true,
                    Err(err) => eprintln!("owo-mux refresh ptyd.session_list failed: {err}"),
                }
            }
            if is_live_ws && ptyd_seen && !flags.box_status_pending {
                match request_service_call_empty(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    "ptyd",
                    "box_status",
                    PendingMuxReq::PtyBoxStatus,
                ) {
                    Ok(()) => flags.box_status_pending = true,
                    Err(err) => eprintln!("owo-mux refresh ptyd.box_status failed: {err}"),
                }
            }
        }
        if ptyd_refresh_requested {
            flags.pty_retry_after = None;
            pty_refresh_queued = true;
        }
        let pty_retry_ready = flags.pty_retry_after.is_none_or(|t| Instant::now() >= t);
        if pty_attached {
            if pty_attached_since.is_some_and(|t| t.elapsed() >= Duration::from_millis(1_500)) {
                pty_backoff.on_handshake_complete();
                pty_attached_since = None;
            }
        } else {
            pty_attached_since = None;
        }
        if pty_refresh_queued
            && ptyd_seen
            && pty_retry_ready
            && !flags.pty_list_pending
            && !flags.pty_folder_list_pending
        {
            pty_refresh_queued = false;
            match request_service_call_empty(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "ptyd",
                "folder_list",
                PendingMuxReq::PtyFolderList,
            ) {
                Ok(()) => flags.pty_folder_list_pending = true,
                Err(err) => eprintln!("owo-mux ptyd.folder_list failed: {err}"),
            }
            match request_service_call_empty(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "ptyd",
                "session_list",
                PendingMuxReq::PtySessionList {
                    requested_active: active_ui_id.clone(),
                },
            ) {
                Ok(()) => flags.pty_list_pending = true,
                Err(err) => eprintln!("owo-mux ptyd.session_list failed: {err}"),
            }
            if !flags.box_status_pending {
                match request_service_call_empty(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    "ptyd",
                    "box_status",
                    PendingMuxReq::PtyBoxStatus,
                ) {
                    Ok(()) => flags.box_status_pending = true,
                    Err(err) => eprintln!("owo-mux ptyd.box_status failed: {err}"),
                }
            }
        }
        if is_live_ws && ptyd_seen && !box_status_checked && !flags.box_status_pending {
            match request_service_call_empty(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "ptyd",
                "box_status",
                PendingMuxReq::PtyBoxStatus,
            ) {
                Ok(()) => flags.box_status_pending = true,
                Err(err) => eprintln!("owo-mux initial ptyd.box_status failed: {err}"),
            }
        }

        // 0. Live daemon health (`service.health`), Fleet Auth (`auth.list`), and Speak (`speak.dictation_list`).
        let now_inst = Instant::now();
        if !flags.health_pending
            && last_health_at
                .is_none_or(|t| now_inst.saturating_duration_since(t) >= Duration::from_secs(2))
        {
            match send_req(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "service.health",
                Map::new(),
                PendingMuxReq::ServiceHealth,
            ) {
                Ok(()) => {
                    flags.health_pending = true;
                    last_health_at = Some(now_inst);
                }
                Err(err) => eprintln!("owo-mux service.health dispatch failed: {err}"),
            }
        }
        let effective_ws_cwd = workspace_refresh
            .as_ref()
            .map(|(_, cwd)| cwd.as_str())
            .unwrap_or(active_cwd.as_str());
        let ws_tcc_decision = if is_live_ws {
            runtime
                .lock()
                .ok()
                .map(|mut g| g.gate_workspace_path(Path::new(effective_ws_cwd)))
                .unwrap_or_else(|| fail_closed_mux_gate_decision(Path::new(effective_ws_cwd)))
        } else {
            TccGateDecision::Allowed
        };
        if let TccGateDecision::Paused { folder, reason } = ws_tcc_decision {
            let key = (
                active_ui_id.clone(),
                effective_ws_cwd.to_owned(),
                folder,
                reason,
            );
            if workspace_tcc_paused_key.as_ref() != Some(&key) {
                workspace_tcc_paused_key = Some(key);
                if let Ok(mut guard) = runtime.lock() {
                    guard.record_tcc_scope_paused(
                        &active_ui_id,
                        Path::new(effective_ws_cwd),
                        folder,
                        reason,
                    );
                    guard.notify_host_wake();
                }
            }
        } else {
            workspace_tcc_paused_key = None;
            let auto_prime = if auth_online && !flags.workspace_pending {
                workspace_auto_prime
                    .take()
                    .filter(|(sid, cwd)| sid == &active_ui_id && cwd == &active_cwd)
            } else {
                None
            };
            let refresh_req = workspace_refresh.or(auto_prime);
            let changed = workspace_target
                .as_ref()
                .is_none_or(|(sid, cwd)| sid != &active_ui_id || cwd != &active_cwd);
            if is_live_ws
                && (refresh_req.is_some()
                    || (auth_online
                        && !flags.workspace_pending
                        && (changed
                            || workspace_last.is_none_or(|t| {
                                now_inst.saturating_duration_since(t) >= workspace_delay
                            }))))
            {
                let is_refresh = refresh_req.is_some();
                let action = if is_refresh {
                    "workspace_refresh"
                } else {
                    "workspace_status"
                };
                let (sid, cwd) =
                    refresh_req.unwrap_or_else(|| (active_ui_id.clone(), active_cwd.clone()));
                let canonical_key = canonical_workspace_key(Path::new(&cwd));
                if is_refresh {
                    if workspace_auto_primed.len() >= 64 {
                        workspace_auto_primed.retain(|_, t| {
                            now_inst.saturating_duration_since(*t) < WORKSPACE_AUTO_PRIME_COOLDOWN
                        });
                    }
                    workspace_auto_primed.insert(canonical_key.clone(), now_inst);
                }
                let mut params = Map::new();
                params.insert("service_id".into(), json!("auth"));
                params.insert("action".into(), json!(action));
                params.insert("arguments".into(), json!({"cwd": cwd}));
                workspace_target = Some((sid.clone(), cwd.clone()));
                workspace_last = Some(now_inst);
                match send_req(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    "service.call",
                    params,
                    PendingMuxReq::Workspace {
                        sid,
                        cwd,
                        is_refresh,
                    },
                ) {
                    Ok(()) => flags.workspace_pending = true,
                    Err(err) => {
                        flags.workspace_pending = false;
                        if is_refresh {
                            workspace_auto_primed.remove(&canonical_key);
                        }
                        eprintln!("owo-mux auth.{action} dispatch failed: {err}");
                    }
                }
            }
        }
        if auth_online && !mux_perms_bootstrapped {
            mux_perms_bootstrapped = true;
            let report_entries = runtime
                .lock()
                .ok()
                .map(|g| g.mux_tcc_report_entries())
                .unwrap_or_default();
            if !report_entries.is_empty() {
                if let Err(err) = send_mux_perm_report(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    report_entries,
                ) {
                    eprintln!("owo-mux startup auth.perm_report dispatch failed: {err}");
                }
            } else if let Err(err) = send_auth_perm_call(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "perm_list",
                json!({ "host_id": "local" }),
                PendingMuxReq::AuthPermList,
            ) {
                eprintln!("owo-mux startup auth.perm_list dispatch failed: {err}");
            }
        } else if !auth_online {
            mux_perms_bootstrapped = false;
        }
        if is_live_ws
            && auth_online
            && !flags.auth_pending
            && last_auth_at
                .is_none_or(|t| now_inst.saturating_duration_since(t) >= Duration::from_secs(15))
        {
            match request_service_call_empty(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "auth",
                "list",
                PendingMuxReq::AuthList,
            ) {
                Ok(()) => {
                    flags.auth_pending = true;
                    last_auth_at = Some(now_inst);
                }
                Err(err) => eprintln!("owo-mux auth.list dispatch failed: {err}"),
            }
        }
        if is_live_ws
            && speak_online
            && !flags.speak_pending
            && last_speak_at
                .is_none_or(|t| now_inst.saturating_duration_since(t) >= Duration::from_secs(10))
        {
            match request_service_call_empty(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "speak",
                "dictation_list",
                PendingMuxReq::SpeakDictationList,
            ) {
                Ok(()) => {
                    flags.speak_pending = true;
                    last_speak_at = Some(now_inst);
                }
                Err(err) => eprintln!("owo-mux speak.dictation_list dispatch failed: {err}"),
            }
        }

        // 1. Buddy SHM stream attach strictly gated on Fun mode + buddy_installed + buddy_enabled.
        let want_buddy_shm = buddy_installed && buddy_enabled && mode == DisplayMode::Fun;
        if !want_buddy_shm {
            if let Some(old_sid) = shm_stream_id.take() {
                send_stream_close(&mut stream, max_frame_bytes, old_sid, "buddy_inactive");
            }
            if let Ok(mut guard) = runtime.lock() {
                if shm_attached {
                    guard.detach_shm();
                }
                guard.set_last_shm_error(None);
            }
            shm_backoff.on_handshake_complete();
            flags.shm_retry_after = None;
        } else {
            let retry_ready = flags.shm_retry_after.is_none_or(|t| Instant::now() >= t);
            if !shm_attached && !flags.shm_pending && retry_ready {
                if let Some(old_sid) = shm_stream_id.take() {
                    send_stream_close(&mut stream, max_frame_bytes, old_sid, "shm_reattach");
                }
                request_shm_stream(
                    &mut stream,
                    &mut next_req_id,
                    &mut pending,
                    max_frame_bytes,
                    ShmStreamSpec {
                        service_id: "buddy",
                        purpose: "slot_canvas",
                        max_bytes: DEFAULT_SHM_REQUEST_BYTES,
                        extra: Map::new(),
                        kind: PendingMuxReq::StreamOpenBuddyShm,
                    },
                    &mut flags.shm_pending,
                )?;
            }
        }

        // 1b. Print camera SHM stream attach strictly gated on active `print:<device_id>` tile +
        // `print` service online. Switching away, switching printers (even while detached in
        // backoff), or `print` going offline closes any prior stream and resets backoff.
        let want_print_device = if print_online {
            active_print_device.as_deref()
        } else {
            None
        };
        let target_changed = last_want_print_device.as_deref() != want_print_device;
        if target_changed {
            last_want_print_device = want_print_device.map(ToOwned::to_owned);
        }
        match want_print_device {
            None => {
                if target_changed || print_shm_attached || attached_print_device.is_some() {
                    let close_reason = if active_print_device.is_some() {
                        "print_offline"
                    } else {
                        "print_inactive"
                    };
                    let mut close_sid = None;
                    if let Ok(mut guard) = runtime.lock() {
                        close_sid = guard.detach_print_shm();
                        if close_sid.is_some() || print_shm_attached {
                            guard.notify_host_wake();
                        }
                        guard.reset_print_shm_backoff();
                        guard.set_last_print_shm_error(None);
                    }
                    if let Some(old_sid) = close_sid {
                        send_stream_close(&mut stream, max_frame_bytes, old_sid, close_reason);
                    }
                }
            }
            Some(target_dev) => {
                if target_changed
                    || (attached_print_device.as_deref() != Some(target_dev)
                        && (print_shm_attached || attached_print_device.is_some()))
                {
                    let mut close_sid = None;
                    if let Ok(mut guard) = runtime.lock() {
                        if guard.print_shm_device_id() != Some(target_dev) {
                            close_sid = guard.detach_print_shm();
                            if close_sid.is_some() {
                                guard.notify_host_wake();
                            }
                        }
                        guard.reset_print_shm_backoff();
                        guard.set_last_print_shm_error(None);
                    }
                    if let Some(old_sid) = close_sid {
                        send_stream_close(
                            &mut stream,
                            max_frame_bytes,
                            old_sid,
                            "print_device_switched",
                        );
                    }
                    if attached_print_device.as_deref() != Some(target_dev) {
                        print_shm_attached = false;
                    }
                    print_shm_retry_ready = true;
                }
                if !print_shm_attached && !flags.print_shm_pending && print_shm_retry_ready {
                    let mut extra = Map::new();
                    extra.insert("device_id".into(), Value::String(target_dev.to_owned()));
                    request_shm_stream(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        ShmStreamSpec {
                            service_id: "print",
                            purpose: "print_camera",
                            max_bytes: PRINT_CAMERA_SHM_REQUEST_BYTES,
                            extra,
                            kind: PendingMuxReq::StreamOpenPrintShm {
                                device_id: target_dev.to_owned(),
                            },
                        },
                        &mut flags.print_shm_pending,
                    )?;
                }
            }
        }

        // 2. Live `owo-ptyd` attach: in live mode, query `folder_list` + `session_list` first so
        // `owo-mux` hot-reload preserves open user terminals instead of creating orphan shells,
        // and gate empty-boot auto-`zsh` spawn with `bootstrapped_initial_pty` so external
        // close-all stays cleanly at 0 sessions.
        let has_explicit_create = actions.iter().any(|action| matches!(action, PtyShellAction::CreateSession { .. }));
        if !has_explicit_create
            && ptyd_seen
            && !pty_attached
            && !active_pty_detached
            && !flags.pty_bootstrap_pending
            && pty_retry_ready
        {
            let mut sent_list = false;
            let bootstrap_res = if is_live_ws && !pty_list_checked {
                if !flags.pty_list_pending {
                    sent_list = true;
                    if !flags.pty_folder_list_pending {
                        match request_service_call_empty(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            "ptyd",
                            "folder_list",
                            PendingMuxReq::PtyFolderList,
                        ) {
                            Ok(()) => flags.pty_folder_list_pending = true,
                            Err(err) => {
                                eprintln!("owo-mux bootstrap ptyd.folder_list failed: {err}")
                            }
                        }
                    }
                    Some(request_service_call_empty(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        "ptyd",
                        "session_list",
                        PendingMuxReq::PtySessionList {
                            requested_active: active_ui_id.clone(),
                        },
                    ))
                } else {
                    None
                }
            } else if active_is_print {
                None
            } else if let Some(ref sid) = live_pty_id {
                    Some(request_pty_stream_open(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &active_ui_id,
                        sid,
                    ))
                } else if !is_live_ws || !bootstrapped_initial_pty {
                    Some(request_pty_session_create(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        PtyCreateSpec {
                            preset_id: None,
                            ui_session_id: &active_ui_id,
                            session_id: None,
                            is_auto_bootstrap: true,
                            title: "zsh",
                            folder_id: None,
                            cols,
                            rows,
                            cwd: if is_live_ws {
                                Some(active_cwd.as_str())
                            } else {
                                None
                            },
                            host_id: None,
                            transport: None,
                            ssh_target: None,
                            agent: None,
                            program: None,
                            args: &[],
                        },
                    ))
                } else {
                    None
                };
            if let Some(res) = bootstrap_res {
                match res {
                    Ok(()) => {
                        flags.pty_bootstrap_pending = true;
                        if sent_list {
                            flags.pty_list_pending = true;
                        }
                    }
                    Err(err) => {
                        eprintln!("owo-mux pty bootstrap request failed: {err}");
                        if let Ok(mut guard) = runtime.lock() {
                            guard.set_last_ptyd_error(Some(err.to_string()));
                        }
                        flags.pty_retry_after = Some(Instant::now() + Duration::from_secs(2));
                    }
                }
            }
        }

        // 3b. Forward queued UI Fleet Auth actions (`auth.switch`, `auth.switch_confirm`, `auth.login`, `auth.logout`, `auth.probe`).
        for auth_action in auth_actions {
            if let Err(err) = request_auth_shell_action(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                &auth_action,
            ) {
                eprintln!("owo-mux auth RPC dispatch failed: {err}");
            }
        }

        // 3c. Forward queued habitat prop FSM actions (`buddy` / `prop_event`).
        for buddy_action in buddy_actions {
            if let Err(err) = request_buddy_shell_action(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                &buddy_action,
            ) {
                eprintln!("owo-mux buddy RPC dispatch failed: {err}");
            }
        }

        // 3d. Emit queued workspace/prompt/output buddy reaction events (`events.emit` on `mux.*`).
        for mux_ev in mux_buddy_events {
            if let Err(err) = emit_mux_buddy_event(&mut stream, max_frame_bytes, &mux_ev) {
                eprintln!("owo-mux events.emit dispatch failed: {err}");
            }
        }

        // 3. Forward queued UI PTY actions (`session_*`, `folder_*`, `reconnect`, file/artifact).
        let pending_actions: Vec<PtyShellAction> = if !preset_edit_pending
            && !preset_edit_failed
            && !preset_sync.deferred_creates.is_empty()
        {
            let mut merged = std::mem::take(&mut preset_sync.deferred_creates);
            merged.extend(actions);
            merged
        } else {
            actions
        };
        for action in pending_actions {
            match action {
                PtyShellAction::CreateSession {
                    preset_id,
                    session_id,
                    title,
                    folder_id,
                    cols,
                    rows,
                    cwd,
                    host_id,
                    transport,
                    ssh_target,
                    agent,
                    program,
                    args,
                } => {
                    if preset_edit_failed && preset_id.is_some() {
                        bootstrapped_initial_pty = true;
                        if let Ok(mut guard) = runtime.lock() {
                            guard.shell_mut().left_rail_mut().delete_session(&session_id);
                        }
                        continue;
                    }
                    if preset_edit_pending && preset_id.is_some() {
                        preset_sync.deferred_creates.push(PtyShellAction::CreateSession {
                            preset_id,
                            session_id,
                            title,
                            folder_id,
                            cols,
                            rows,
                            cwd,
                            host_id,
                            transport,
                            ssh_target,
                            agent,
                            program,
                            args,
                        });
                        continue;
                    }
                    match request_pty_session_create(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        PtyCreateSpec {
                            preset_id: preset_id.as_deref(),
                            ui_session_id: &session_id,
                            session_id: Some(&session_id),
                            is_auto_bootstrap: false,
                            title: &title,
                            folder_id: folder_id.as_deref(),
                            cols,
                            rows,
                            cwd: cwd.as_deref(),
                            host_id: host_id.as_deref(),
                            transport: transport.as_deref(),
                            ssh_target: ssh_target.as_deref(),
                            agent: agent.as_deref(),
                            program: program.as_deref(),
                            args: &args,
                        },
                    ) {
                        Ok(()) => {
                            flags.pty_bootstrap_pending = true;
                            bootstrapped_initial_pty = true;
                        }
                        Err(err) => eprintln!("owo-mux pty session_create failed: {err}"),
                    }
                }
                PtyShellAction::RenameSession { session_id, title } => {
                    let target_pty = pty_map_snapshot
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = request_pty_session_rename(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        target_pty,
                        &title,
                    ) {
                        eprintln!("owo-mux pty session_rename failed: {err}");
                    }
                }
                PtyShellAction::MoveSession {
                    session_id,
                    folder_id,
                } => {
                    let target_pty = pty_map_snapshot
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = request_pty_session_move(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        target_pty,
                        folder_id.as_deref(),
                    ) {
                        eprintln!("owo-mux pty session_move failed: {err}");
                    }
                }
                PtyShellAction::SetSessionCwd { session_id, cwd } => {
                    let target_pty = pty_map_snapshot
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    match request_pty_session_set_cwd(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &session_id,
                        target_pty,
                        &cwd,
                    ) {
                        Ok(()) => {
                            flags.in_flight_set_cwds.insert(session_id, cwd);
                        }
                        Err(err) => {
                            eprintln!("owo-mux pty session_set_cwd failed: {err}");
                        }
                    }
                }
                PtyShellAction::CreateFolder {
                    folder_id,
                    name,
                    sort_order,
                } => {
                    if let Err(err) = request_pty_folder_create(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &folder_id,
                        &name,
                        sort_order,
                    ) {
                        eprintln!("owo-mux pty folder_create failed: {err}");
                    }
                }
                PtyShellAction::RenameFolder { folder_id, name } => {
                    if let Err(err) = request_pty_folder_rename(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &folder_id,
                        &name,
                    ) {
                        eprintln!("owo-mux pty folder_rename failed: {err}");
                    }
                }
                PtyShellAction::DeleteFolder { folder_id } => {
                    if let Err(err) = request_pty_folder_delete(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &folder_id,
                    ) {
                        eprintln!("owo-mux pty folder_delete failed: {err}");
                    }
                }
                PtyShellAction::ResizeSession {
                    session_id,
                    cols,
                    rows,
                } => {
                    let target_pty = pty_map_snapshot
                        .get(&session_id)
                        .map(String::as_str)
                        .or(live_pty_id.as_deref());
                    if let Some(sid) = target_pty {
                        let metrics = runtime
                            .lock()
                            .ok()
                            .map(|g| g.shell().terminal_cell_metrics())
                            .unwrap_or_default();
                        if force_owod_refresh {
                            // XNU skips SIGWINCH when TIOCSWINSZ dims are unchanged; 1-col bounce forces full-screen TUI redraw.
                            let bounce_cols = if cols > 1 {
                                cols - 1
                            } else {
                                cols.saturating_add(1)
                            };
                            let _ = request_pty_session_resize(
                                &mut stream,
                                &mut next_req_id,
                                &mut pending,
                                max_frame_bytes,
                                sid,
                                (bounce_cols, rows),
                                metrics,
                            );
                        }
                        if let Err(err) = request_pty_session_resize(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            sid,
                            (cols, rows),
                            metrics,
                        ) {
                            eprintln!("owo-mux pty session_resize failed: {err}");
                        }
                    }
                }
                PtyShellAction::ReconnectActive { session_id } => {
                    if session_id.starts_with(crate::print_view::PRINT_SESSION_ID_PREFIX) {
                        continue;
                    }
                    let (is_print_session, remote_host) =
                        runtime.lock().ok().map_or((false, None), |g| {
                            let is_print = g.shell().left_rail().sessions().iter().any(|s| {
                                s.id == session_id
                                    && s.kind == crate::left_rail::SessionKind::Print
                            });
                            let host = (!is_print)
                                .then(|| g.remote_host_id_for_session(&session_id))
                                .flatten();
                            (is_print, host)
                        });
                    if is_print_session {
                        continue;
                    }
                    let res = if let Some(host_id) = remote_host {
                        request_pty_reconnect(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            &session_id,
                            pty_map_snapshot.get(&session_id).cloned(),
                            &host_id,
                        )
                    } else if let Some(pty_sid) = pty_map_snapshot.get(&session_id) {
                        request_pty_stream_open(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            &session_id,
                            pty_sid,
                        )
                    } else {
                        request_pty_session_create(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            PtyCreateSpec {
                                preset_id: None,
                                ui_session_id: &session_id,
                                session_id: if session_id.is_empty() {
                                    None
                                } else {
                                    Some(session_id.as_str())
                                },
                                is_auto_bootstrap: false,
                                title: "zsh",
                                folder_id: None,
                                cols,
                                rows,
                                cwd: if is_live_ws {
                                    Some(active_cwd.as_str())
                                } else {
                                    None
                                },
                                host_id: None,
                                transport: None,
                                ssh_target: None,
                                agent: None,
                                program: None,
                                args: &[],
                            },
                        )
                    };
                    match res {
                        Ok(()) => flags.pty_bootstrap_pending = true,
                        Err(err) => eprintln!("owo-mux pty reconnect failed: {err}"),
                    }
                }
                PtyShellAction::FilePush {
                    session_id,
                    host_id,
                    ssh_target,
                    local_path,
                } => {
                    if let Err(err) = request_pty_file_push(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        PtyFilePushSpec {
                            ui_session_id: &session_id,
                            host_id: &host_id,
                            ssh_target: ssh_target.as_deref(),
                            local_path: &local_path,
                        },
                    ) {
                        eprintln!("owo-mux pty file_push failed: {err}");
                    }
                }
                PtyShellAction::ArtifactPull {
                    artifact,
                    ssh_target,
                } => {
                    if let Err(err) = request_pty_artifact_pull(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &artifact,
                        ssh_target.as_deref(),
                    ) {
                        eprintln!("owo-mux pty artifact_pull failed: {err}");
                    }
                }
                PtyShellAction::CloseSession { session_id } => {
                    preset_sync.deferred_creates.retain(|deferred| {
                        !matches!(
                            deferred,
                            PtyShellAction::CreateSession {
                                session_id: deferred_sid,
                                ..
                            } if *deferred_sid == session_id
                        )
                    });
                    if let Some(old_sid) = pty_stream_ids.remove(&session_id) {
                        send_stream_close(&mut stream, max_frame_bytes, old_sid, "session_closed");
                    }
                    let target_pty = pty_map_snapshot
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = request_pty_session_close(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        target_pty,
                    ) {
                        eprintln!("owo-mux pty session_close failed: {err}");
                    }
                }
                PtyShellAction::SendInput { session_id, data } => {
                    let target_pty = pty_map_snapshot
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = request_pty_session_send(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        target_pty,
                        &data,
                    ) {
                        eprintln!("owo-mux pty session_send failed: {err}");
                    }
                    if let Ok(mut guard) = runtime.lock() {
                        guard.remove_closed_pty_mapping(&session_id, target_pty);
                    }
                }
                PtyShellAction::LaunchPlugin { service_id, action } => {
                    if let Err(err) = request_plugin_launch(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &service_id,
                        action.as_deref(),
                    ) {
                        eprintln!("owo-mux plugin launch '{service_id}' failed: {err}");
                    }
                }
            }
        }

        if buffered_envelopes.is_empty() {
            match wait_ready(
                stream.as_raw_fd(),
                PollInterest::Readable,
                Duration::from_millis(25),
            ) {
                Ok(ready) if ready.readable => {}
                Ok(ready) if ready.hangup => return Ok(ConnectedMuxExit::HubDisconnected),
                Ok(_) => continue,
                Err(err) => return Err(RenderError::Ctl(err)),
            }
        }

        'drain_frames: for frame_idx in 0..MAX_FRAMES_PER_POLL {
            let env = if let Some(buffered) = buffered_envelopes.pop_front() {
                buffered
            } else {
                if frame_idx > 0 {
                    if shutdown.load(Ordering::Acquire) {
                        break 'drain_frames;
                    }
                    match wait_ready(stream.as_raw_fd(), PollInterest::Readable, Duration::ZERO) {
                        Ok(ready) if ready.readable => {}
                        Ok(ready) if ready.hangup => return Ok(ConnectedMuxExit::HubDisconnected),
                        Ok(_) => break 'drain_frames,
                        Err(err) => return Err(RenderError::Ctl(err)),
                    }
                }
                match owo_ctl::read_frame(&mut stream, max_frame_bytes) {
                    Ok(e) => e,
                    Err(CtlError::Io { ref source, .. })
                        if matches!(
                            source.kind(),
                            io::ErrorKind::UnexpectedEof
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::BrokenPipe
                        ) =>
                    {
                        return Ok(ConnectedMuxExit::HubDisconnected);
                    }
                    Err(err) => return Err(RenderError::Ctl(err)),
                }
            };

        // `log.record` carries `owo-log.db` SQLite rowids rather than `owod`'s `shared_seq`, so
        // exclude `log.*` notifications from `SyncCursor` to avoid poisoning `since_seq` on reconnect.
        let is_log_notify = matches!(&env, Envelope::Notify { method, .. } if method.starts_with("log."));
        let sync_step = if is_log_notify {
            SyncStep::Accepted
        } else {
            sync_cursor_out.observe_envelope(&env)
        };
        if sync_step == SyncStep::Stale {
            continue;
        }
        if sync_step == SyncStep::ResyncRequired {
            sync_cursor_out.clear_resync();
            send_config_get(&mut stream, &mut next_req_id, &mut pending, max_frame_bytes)?;
            send_req(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "service.health",
                Map::new(),
                PendingMuxReq::ServiceHealth,
            )?;
            send_req(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "service.component.list",
                Map::new(),
                PendingMuxReq::ComponentList,
            )?;
            let watch_resync = match serde_json::to_value(&StateWatchParams {
                service_id: None,
                key: None,
                host_id: None,
                hub_epoch: sync_cursor_out.hub_epoch(),
                since_seq: None,
            }) {
                Ok(Value::Object(m)) => m,
                _ => Map::new(),
            };
            send_req(
                &mut stream,
                &mut next_req_id,
                &mut pending,
                max_frame_bytes,
                "state.watch",
                watch_resync,
                PendingMuxReq::StateWatchResync,
            )?;
        }

        match env {
            Envelope::Ping { ts_ms } => {
                write_frame(&mut stream, &Envelope::Pong { ts_ms }, max_frame_bytes)?;
            }
            Envelope::Pong { .. } => {}
            Envelope::Notify { method, params, .. } => {
                if method == "hub.draining" {
                    return Ok(ConnectedMuxExit::HubDraining {
                        reconnect_after_ms: parse_hub_draining_reconnect_ms(&params),
                    });
                } else if method == "log.record" {
                    if let Ok(mut guard) = runtime.lock() {
                        guard.ingest_log_record(&params);
                        let mw = guard.shell().monitor_wire();
                        if mw.mode() == MonitorOverlay::WireInspector && !mw.wire_paused() {
                            guard.notify_host_wake();
                        }
                    }
                } else if method == "stream.close" {
                    let closed_id = params
                        .get("stream_id")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok());
                    let reason = params
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if closed_id.is_none() || closed_id == shm_stream_id {
                        if let Ok(mut guard) = runtime.lock() {
                            guard.detach_shm();
                        }
                        shm_stream_id = None;
                        flags.shm_pending = false;
                    }
                    if let Ok(mut guard) = runtime.lock() {
                        if (closed_id.is_none() || closed_id == guard.print_shm_stream_id())
                            && guard.detach_print_shm().is_some()
                        {
                            guard.record_print_shm_failure(format!(
                                "print camera SHM stream closed ({reason})"
                            ));
                            guard.notify_host_wake();
                        }
                    }
                    if let Some(cid) = closed_id {
                        let closed_sessions: Vec<String> = pty_stream_ids
                            .iter()
                            .filter(|&(_, &sid)| sid == cid)
                            .map(|(ui_id, _)| ui_id.clone())
                            .collect();
                        pty_stream_ids.retain(|_, sid| *sid != cid);
                        if !closed_sessions.is_empty() {
                            if let Ok(mut guard) = runtime.lock() {
                                for ui_id in &closed_sessions {
                                    guard.shell_mut().detach_pty_stream(ui_id);
                                }
                            }
                            let is_attach_failure = reason.contains("attach_failed")
                                || reason.contains("not_found")
                                || reason.contains("closed");
                            let delay = pty_backoff.on_failure();
                            flags.pty_retry_after = Some(Instant::now() + delay);
                            if is_attach_failure {
                                pty_list_checked = false;
                                pty_refresh_queued = true;
                            }
                        }
                    }
                } else if method == "state.delta" {
                    let svc_id = params.get("service_id").and_then(Value::as_str);
                    let key = params
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let removed = params
                        .get("removed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let payload = params.get("payload").and_then(Value::as_object);
                    if svc_id == Some("buddy") {
                        on_buddy_state_delta(
                            removed,
                            &mut buddy_seen,
                            &mut buddy_online,
                            &mut shm_backoff,
                            &mut flags.shm_retry_after,
                        );
                    }
                    if svc_id == Some("ptyd") {
                        if !removed {
                            ptyd_seen = true;
                            ptyd_online = true;
                            flags.artifact_list_retry_after = None;
                        } else if key == "overview" {
                            ptyd_online = false;
                            ptyd_seen = false;
                            pty_list_checked = false;
                            flags.pty_bootstrap_pending = false;
                            pty_stream_ids.clear();
                            pty_backoff.on_handshake_complete();
                        }
                    }
                    if svc_id == Some("auth") && !removed {
                        workspace_auto_primed.clear();
                        workspace_last = None;
                    }
                    let mut print_went_online = false;
                    if svc_id == Some("print") && !removed && !print_online {
                        print_online = true;
                        print_went_online = true;
                    }
                    if let Ok(mut guard) = runtime.lock() {
                        if print_went_online {
                            guard.reset_print_shm_backoff();
                        }
                        if svc_id == Some("ptyd") {
                            if !removed {
                                guard.set_ptyd_available(true);
                            } else if key == "overview" {
                                guard.set_ptyd_available(false);
                                guard.shell_mut().detach_all_pty_streams();
                            }
                        }
                        let ts = guard.clock.now_ms();
                        let wire_bytes = serde_json::to_vec(&params).map_or(0, |buf| buf.len());
                        guard.apply_state_delta(svc_id, key, removed, payload);
                        let mw = guard.shell_mut().monitor_wire_mut();
                        mw.set_constellation_clock_ms(ts);
                        mw.record_wire_frame(
                            ts,
                            svc_id.unwrap_or("owod"),
                            "owo-mux",
                            "state.delta",
                            0,
                            wire_bytes,
                            json!({ "service_id": svc_id, "key": key, "removed": removed }),
                        );
                        guard.notify_host_wake();
                    }
                } else if matches!(
                    method.as_str(),
                    "event.emit" | "events.emit" | "events.event"
                ) {
                    let topic = params
                        .get("topic")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let payload = params.get("payload").and_then(Value::as_object);
                    let needs_cfg =
                        if topic == "config.changed" && config_sync.should_suppress_echo(payload) {
                            false
                        } else if let (Some(p), Ok(mut guard)) = (payload, runtime.lock()) {
                            let ts = guard.clock.now_ms();
                            let event_payload = Value::Object(p.clone());
                            let wire_bytes = serde_json::to_vec(&params).map_or_else(
                                |_| serde_json::to_vec(&event_payload).map_or(0, |buf| buf.len()),
                                |buf| buf.len(),
                            );
                            let mw = guard.shell_mut().monitor_wire_mut();
                            mw.set_constellation_clock_ms(ts);
                            mw.record_wire_frame(
                                ts,
                                "owod",
                                "owo-mux",
                                topic,
                                0,
                                wire_bytes,
                                event_payload,
                            );
                            let mw = guard.shell().monitor_wire();
                            if mw.mode() == MonitorOverlay::WireInspector && !mw.wire_paused() {
                                guard.notify_host_wake();
                            }
                            guard.apply_event(topic, p)
                        } else {
                            topic == "config.changed"
                        };
                    if needs_cfg {
                        send_config_get(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                        )?;
                    }
                } else if method.ends_with(".job.progress") {
                    if let Ok(mut guard) = runtime.lock() {
                        let _ = guard.apply_event(&method, &params);
                    }
                }
            }
            Envelope::Req { id, method, params } => {
                if method == "service.call" {
                    let action = params
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let arguments = params.get("arguments").and_then(Value::as_object);
                    let res = if action == "caffeine" {
                        set_caffeine(socket_path, &runtime, arguments)
                    } else {
                        handle_mux_service_call(
                            &runtime,
                            action,
                            arguments,
                            params.get("deadline_unix_ms").and_then(Value::as_u64),
                        )
                    };
                    match res {
                        Ok(result) => {
                            if let Ok(guard) = runtime.lock() {
                                guard.notify_host_wake();
                            }
                            write_frame(
                                &mut stream,
                                &Envelope::ResOk { id, result },
                                max_frame_bytes,
                            )?;
                        }
                        Err((code, msg)) => {
                            write_frame(
                                &mut stream,
                                &Envelope::ResErr {
                                    id,
                                    error: owo_ctl::ErrorObject::new(code, msg),
                                },
                                max_frame_bytes,
                            )?;
                        }
                    }
                } else {
                    write_frame(
                        &mut stream,
                        &Envelope::ResErr {
                            id,
                            error: owo_ctl::ErrorObject::new(
                                ErrorCode::MethodNotFound,
                                format!("owo-mux does not handle direct method '{method}'"),
                            ),
                        },
                        max_frame_bytes,
                    )?;
                }
            }
            Envelope::ResOk { id, result } => {
                let Some(entry) = pending.remove(&id) else {
                    drain_late_stream_open_reply(&mut stream, max_frame_bytes, &result);
                    continue;
                };
                let latency_us =
                    u32::try_from(entry.sent_at.elapsed().as_micros()).unwrap_or(u32::MAX);
                let payload_val = Value::Object(result.clone());
                let resp_bytes = serde_json::to_vec(&payload_val).map_or(0, |buf| buf.len());
                if let Ok(mut guard) = runtime.lock() {
                    let ts = guard.clock.now_ms();
                    let mw = guard.shell_mut().monitor_wire_mut();
                    mw.set_constellation_clock_ms(ts);
                    mw.record_wire_frame(
                        ts,
                        "owo-mux",
                        &entry.dst,
                        &entry.method,
                        latency_us,
                        entry.req_bytes.saturating_add(resp_bytes),
                        payload_val,
                    );
                    let mw = guard.shell().monitor_wire();
                    if mw.mode() == MonitorOverlay::WireInspector && !mw.wire_paused() {
                        guard.notify_host_wake();
                    }
                }
                match entry.kind {
                    PendingMuxReq::ConfigGet { reset_omitted } => {
                        let rev = result.get("config_rev").and_then(Value::as_u64);
                        if let Some(Value::Object(cfg_map)) = result.get("config") {
                            if let Ok(mut guard) = runtime.lock() {
                                let mut live = cfg_map.clone();
                                live.remove("mux.session_presets");
                                if reset_omitted {
                                    guard
                                        .shell_mut()
                                        .settings_mut()
                                        .reset_omitted_generic_defaults(&live);
                                }
                                let _ = guard.apply_config_map_with_rev(&live, rev);
                                config_sync.on_remote_config_applied(
                                    cfg_map,
                                    guard.persisted_display_state(),
                                    guard.persisted_workspace_state(),
                                );
                                config_sync
                                    .on_remote_presets_applied(guard.persisted_session_presets_state());
                                config_sync.arm_settings_baseline(guard.persisted_settings_state());
                            }
                        }
                    }
                    PendingMuxReq::ConfigSchema => {
                        if let Ok(mut guard) = runtime.lock() {
                            let _ = guard.apply_config_schema(&result);
                        }
                    }
                    PendingMuxReq::ComponentList => {
                        if let Ok(mut guard) = runtime.lock() {
                            let _ = guard.apply_component_list(&result);
                        }
                    }
                    PendingMuxReq::ServiceDiscover => {
                        let print_disc_on =
                            service_entry_is_online(&result, "products", "print", true);
                        if let Ok(mut guard) = runtime.lock() {
                            let _ = guard.apply_service_discover(&result);
                            if print_disc_on && !print_online {
                                print_online = true;
                                guard.reset_print_shm_backoff();
                            }
                        }
                    }
                    PendingMuxReq::PtyBoxStatus => {
                        box_status_checked = true;
                        flags.box_status_pending = false;
                        if let Ok(mut guard) = runtime.lock() {
                            let _ = guard.apply_ptyd_boxes(&result);
                        }
                    }
                    PendingMuxReq::PtyBoxWake => {
                        if let Ok(mut guard) = runtime.lock() {
                            let _ = guard.apply_ptyd_boxes(&result);
                        }
                    }
                    PendingMuxReq::PluginLaunch { .. } => {
                        if let Err(err) = send_req(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            "service.component.list",
                            Map::new(),
                            PendingMuxReq::ComponentList,
                        ) {
                            eprintln!("owo-mux post-launch component.list failed: {err}");
                        }
                    }
                    PendingMuxReq::ServiceStopForRestart { service_id } => {
                        if let Err(err) = send_service_start(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            &service_id,
                        ) {
                            eprintln!("owo-mux restart service.start({service_id}) failed: {err}");
                        }
                    }
                    PendingMuxReq::ServiceStart { service_id } => {
                        if service_id == "buddy" {
                            flags.buddy_start_in_flight = false;
                        }
                        last_health_at = None;
                    }
                    PendingMuxReq::UpdaterCheck | PendingMuxReq::RequestPermission { .. } => {
                        last_health_at = None;
                    }
                    PendingMuxReq::AuthPermList => {
                        if let Ok(mut guard) = runtime.lock() {
                            guard.apply_auth_permissions_payload(&result);
                            guard.notify_host_wake();
                        }
                    }
                    PendingMuxReq::AuthPermReport | PendingMuxReq::AuthPermAudit => {
                        if let Err(err) = send_auth_perm_call(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            "perm_list",
                            json!({ "host_id": "local" }),
                            PendingMuxReq::AuthPermList,
                        ) {
                            eprintln!("owo-mux post-perm auth.perm_list dispatch failed: {err}");
                        }
                    }
                    PendingMuxReq::AuthPermAuditForUnlock {
                        bundle_id,
                        permission,
                        folder_label,
                    } => {
                        match verify_unlock_dr_audit(&result, &bundle_id) {
                            Err(offenders) => {
                                if let Ok(mut guard) = runtime.lock() {
                                    let blocked = build_dr_blocked_unlock_guide(
                                        &bundle_id,
                                        &permission,
                                        &folder_label,
                                        &offenders,
                                    );
                                    guard.set_active_permission_guide(Some(blocked));
                                    guard.notify_host_wake();
                                }
                            }
                            Ok(()) => {
                                if let Ok(mut guard) = runtime.lock() {
                                    guard.apply_auth_permissions_payload(&result);
                                    guard.tcc_gate.set_dr_stable(true);
                                    if let Some(ref poller) = guard.live_poller {
                                        poller.set_tcc_dr_stable(true);
                                    }
                                }
                                let _ = send_auth_perm_call(
                                    &mut stream,
                                    &mut next_req_id,
                                    &mut pending,
                                    max_frame_bytes,
                                    "perm_list",
                                    json!({ "host_id": "local" }),
                                    PendingMuxReq::AuthPermList,
                                );
                                if let Err(err) = send_auth_perm_call(
                                    &mut stream,
                                    &mut next_req_id,
                                    &mut pending,
                                    max_frame_bytes,
                                    "perm_guide",
                                    json!({
                                        "host_id": "local",
                                        "bundle_id": bundle_id,
                                        "permission": permission,
                                    }),
                                    PendingMuxReq::AuthPermGuide {
                                        bundle_id,
                                        permission,
                                        open_settings: true,
                                        unlock_folder: Some(folder_label),
                                    },
                                ) {
                                    eprintln!(
                                        "owo-mux auth.perm_guide (unlock) dispatch failed: {err}"
                                    );
                                }
                            }
                        }
                    }
                    PendingMuxReq::AuthPermGuide {
                        open_settings,
                        unlock_folder,
                        ..
                    } => {
                        if let Some(mut guide) =
                            parse_perm_guide_response(&result, unlock_folder, false, None)
                        {
                            let should_open = open_settings
                                && guide.permission != "code_signing"
                                && guide.dr_stable != Some(false);
                            if should_open {
                                let opener = runtime
                                    .lock()
                                    .ok()
                                    .and_then(|g| g.permission_url_opener());
                                let open_res = open_validated_settings_url_with(
                                    opener.as_ref(),
                                    &guide.settings_url,
                                );
                                guide.status_note = Some(match open_res {
                                    Ok(_) => {
                                        format!("Opened System Settings -> {}", guide.settings_pane)
                                    }
                                    Err(err) => err,
                                });
                            }
                            if let Ok(mut guard) = runtime.lock() {
                                guard.set_active_permission_guide(Some(guide));
                                guard.notify_host_wake();
                            }
                        }
                    }
                    PendingMuxReq::SpeakAction { .. } => {
                        last_speak_at = None;
                    }
                    PendingMuxReq::StateWatchResync => {
                        if let Some(entries) = result.get("snapshot").and_then(Value::as_array) {
                            if let Ok(mut guard) = runtime.lock() {
                                guard.permissions_by_service.clear();
                                guard.auth_permissions_local.clear();
                                let mut seen_print_keys = HashSet::new();
                                let mut seen_helper_approvals = false;
                                guard.shell_mut().clear_helper_approval_submitting();
                                for entry in entries {
                                    if let Some(obj) = entry.as_object() {
                                        let svc_id =
                                            obj.get("service_id").and_then(Value::as_str);
                                        let key = obj
                                            .get("key")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default();
                                        let payload =
                                            obj.get("payload").and_then(Value::as_object);
                                        if svc_id == Some("buddy") {
                                            buddy_seen = true;
                                            buddy_online = true;
                                        }
                                        if svc_id == Some("ptyd") {
                                            ptyd_seen = true;
                                            ptyd_online = true;
                                            guard.set_ptyd_available(true);
                                            if key == "helper.approvals" {
                                                seen_helper_approvals = true;
                                            }
                                        }
                                        if svc_id == Some("print") {
                                            if !print_online {
                                                guard.reset_print_shm_backoff();
                                            }
                                            print_online = true;
                                        }
                                        if is_print_state_key(svc_id, key) {
                                            seen_print_keys.insert(key.to_owned());
                                        }
                                        guard.apply_state_delta(svc_id, key, false, payload);
                                    }
                                }
                                if !seen_helper_approvals {
                                    guard.shell_mut().set_helper_pending_approval(None);
                                }
                                guard.reconcile_print_snapshot_keys(&seen_print_keys);
                                guard.refresh_monitor_health_and_surfaces();
                                guard.notify_host_wake();
                            }
                        }
                    }
                    PendingMuxReq::LogSubscribe => {
                        flags.log_sub_pending = false;
                        log_subscribed = true;
                        flags.log_sub_retry_after = None;
                    }
                    PendingMuxReq::LogUnsubscribe => {
                        flags.log_sub_pending = false;
                        log_subscribed = false;
                        flags.log_sub_retry_after = None;
                    }
                    PendingMuxReq::PtySessionResize
                    | PendingMuxReq::PtySessionRename
                    | PendingMuxReq::PtySessionMove
                    | PendingMuxReq::PtySessionClose
                    | PendingMuxReq::PtySessionSend
                    | PendingMuxReq::PtyFolderCreate
                    | PendingMuxReq::PtyFolderRename
                    | PendingMuxReq::PtyFolderDelete => {}
                    PendingMuxReq::PtyReconnect {
                        ui_session_id,
                        pty_session_id,
                        host_id,
                    } => {
                        flags.pty_bootstrap_pending = false;
                        let link_state = runtime
                            .lock()
                            .ok()
                            .map(|mut guard| {
                                guard.apply_ptyd_reconnect_result(&ui_session_id, &host_id, &result)
                            })
                            .unwrap_or(SessionLinkState::Disconnected);
                        if link_state == SessionLinkState::Connected {
                            let target_pty =
                                pty_session_id.as_deref().unwrap_or(ui_session_id.as_str());
                            match request_pty_stream_open(
                                &mut stream,
                                &mut next_req_id,
                                &mut pending,
                                max_frame_bytes,
                                &ui_session_id,
                                target_pty,
                            ) {
                                Ok(()) => flags.pty_bootstrap_pending = true,
                                Err(err) => {
                                    eprintln!("owo-mux reconnect stream.open failed: {err}");
                                }
                            }
                        }
                    }
                    PendingMuxReq::PtyFilePush { ui_session_id } => {
                        if let Ok(mut guard) = runtime.lock() {
                            let _ = guard.apply_ptyd_file_push_result(&ui_session_id, &result);
                        }
                    }
                    PendingMuxReq::PtySessionSetCwd { session, cwd } => {
                        if flags
                            .in_flight_set_cwds
                            .get(&session)
                            .is_some_and(|v| v == &cwd)
                        {
                            flags.in_flight_set_cwds.remove(&session);
                        }
                        if listed_session
                            .as_ref()
                            .is_some_and(|(listed_sid, _, _)| listed_sid == &session)
                        {
                            listed_session = None;
                        }
                        flags.artifact_list_retry_after = None;
                    }
                    PendingMuxReq::ArtifactList { session, pty, cwd } => {
                        flags.artifact_list_pending = false;
                        if result.get("session_id").and_then(Value::as_str) != Some(pty.as_str()) {
                            flags.artifact_list_retry_after =
                                Some(Instant::now() + Duration::from_secs(2));
                            eprintln!("Discarding artifact list with a mismatched PTY session");
                            continue;
                        }
                        match serde_json::from_value::<Vec<ArtifactEntry>>(
                            result.get("files").cloned().unwrap_or_default(),
                        ) {
                            Ok(files) => {
                                if let Ok(mut guard) = runtime.lock() {
                                    if guard.pty_id_for_session(&session) != Some(pty.as_str())
                                        || session != guard.shell().left_rail().active_session_id()
                                        || guard.shell().active_session_cwd() != Path::new(&cwd)
                                    {
                                        continue;
                                    }
                                    listed_session = Some((session.clone(), pty, cwd.clone()));
                                    let is_tcc_paused =
                                        result.get("tcc_paused") == Some(&Value::Bool(true));
                                    let files_empty = files.is_empty();
                                    guard
                                        .session_artifacts_cache
                                        .entry(session.clone())
                                        .or_default()
                                        .owner_files = files;
                                    if is_tcc_paused {
                                        let (folder, reason) = guard.record_tcc_paused_reply(
                                            &session,
                                            Path::new(&cwd),
                                            &result,
                                        );
                                        if files_empty {
                                            guard.shell_mut().right_panel_mut().artifact_list_error =
                                                Some(format_tcc_paused_status(folder, reason));
                                        }
                                    } else {
                                        guard.shell_mut().right_panel_mut().artifact_list_error =
                                            None;
                                    }
                                    guard.sync_live_artifacts();
                                    guard.notify_host_wake();
                                }
                            }
                            Err(err) => {
                                flags.artifact_list_retry_after =
                                    Some(Instant::now() + Duration::from_secs(2));
                                eprintln!("Malformed artifact list: {err}");
                            }
                        }
                    }
                    PendingMuxReq::ArtifactOpen { session, path } => {
                        if let Ok(mut guard) = runtime.lock() {
                            if let Some(text) = result.get("preview").and_then(Value::as_str) {
                                guard.apply_artifact_preview(&session, &path, text.to_owned());
                            }
                            guard.notify_host_wake();
                        }
                    }
                    PendingMuxReq::HelperApprove {
                        approval_id,
                        decision,
                    } => {
                        if let Ok(mut guard) = runtime.lock() {
                            guard
                                .shell_mut()
                                .apply_helper_approval_result(&approval_id, Ok(&decision));
                            guard.notify_host_wake();
                        }
                    }
                    PendingMuxReq::PtyArtifactPull { artifact_id } => {
                        if let Ok(mut guard) = runtime.lock() {
                            let _ = guard.apply_ptyd_artifact_pull_result(&artifact_id, &result);
                        }
                    }
                    PendingMuxReq::ServiceHealth => {
                        flags.health_pending = false;
                        let mut close_buddy_sid: Option<u32> = None;
                        let mut close_print_sid: Option<u32> = None;
                        if let Ok(mut guard) = runtime.lock() {
                            let (auth_on, speak_on, ptyd_on) =
                                guard.apply_service_health(&result, true);
                            let buddy_now_on = guard
                                .shell()
                                .monitor_wire()
                                .snapshot()
                                .daemons
                                .iter()
                                .any(|d| d.name == "owo-buddyd" && d.online);
                            let print_now_on =
                                service_entry_is_online(&result, "services", "print", false);
                            let prev_auth_online = auth_online;
                            auth_online = auth_on;
                            if auth_on && !prev_auth_online {
                                workspace_auto_primed.clear();
                                workspace_last = None;
                            }
                            speak_online = speak_on;
                            let prev_ptyd_online = ptyd_online;
                            ptyd_online = ptyd_on;
                            guard.set_single_owner_online(auth_online, ptyd_online);
                            if ptyd_on {
                                if !prev_ptyd_online {
                                    flags.artifact_list_retry_after = None;
                                    pty_list_checked = false;
                                    pty_refresh_queued = true;
                                    pty_backoff.on_handshake_complete();
                                    flags.pty_retry_after = None;
                                }
                                ptyd_seen = true;
                            } else if prev_ptyd_online {
                                ptyd_seen = false;
                                pty_list_checked = false;
                                flags.pty_bootstrap_pending = false;
                                pty_stream_ids.clear();
                                guard.shell_mut().detach_all_pty_streams();
                                pty_backoff.on_handshake_complete();
                            }
                            if buddy_now_on && !buddy_online {
                                buddy_seen = true;
                                shm_backoff.on_handshake_complete();
                                flags.shm_retry_after = None;
                            } else if !buddy_now_on && buddy_online {
                                close_buddy_sid = shm_stream_id.take();
                                guard.detach_shm();
                            }
                            buddy_online = buddy_now_on;
                            if print_now_on && !print_online {
                                guard.reset_print_shm_backoff();
                            } else if !print_now_on && print_online {
                                close_print_sid = guard.detach_print_shm();
                                guard.set_last_print_shm_error(None);
                                if close_print_sid.is_some() {
                                    guard.notify_host_wake();
                                }
                            }
                            print_online = print_now_on;
                        }
                        if let Some(old_sid) = close_buddy_sid {
                            send_stream_close(
                                &mut stream,
                                max_frame_bytes,
                                old_sid,
                                "buddy_offline",
                            );
                        }
                        if let Some(old_sid) = close_print_sid {
                            send_stream_close(
                                &mut stream,
                                max_frame_bytes,
                                old_sid,
                                "print_offline",
                            );
                        }
                    }
                    PendingMuxReq::Workspace {
                        sid,
                        cwd,
                        is_refresh,
                    } => {
                        flags.workspace_pending = false;
                        workspace_delay = if result.get("refreshing") == Some(&Value::Bool(true)) {
                            Duration::from_millis(250)
                        } else {
                            crate::live_data::GITHUB_ISSUES_INTERVAL
                        };
                        let tcc_allowed = runtime
                            .lock()
                            .ok()
                            .map(|g| g.tcc_gate().check_path(Path::new(&cwd)).is_allowed())
                            .unwrap_or_else(|| {
                                fail_closed_mux_gate_decision(Path::new(&cwd)).is_allowed()
                            });
                        if !is_refresh
                            && tcc_allowed
                            && result.get("tcc_paused") != Some(&Value::Bool(true))
                            && should_auto_prime_workspace(
                                &result,
                                Path::new(&cwd),
                                &workspace_auto_primed,
                                Instant::now(),
                            )
                        {
                            workspace_auto_prime = Some((sid.clone(), cwd.clone()));
                        }
                        if let Ok(mut guard) = runtime.lock() {
                            guard.apply_workspace_status(sid, &cwd, Some(&result));
                            guard.notify_host_wake();
                        }
                    }
                    PendingMuxReq::AuthList => {
                        flags.auth_pending = false;
                        if let Ok(mut guard) = runtime.lock() {
                            guard.apply_auth_list(&result);
                        }
                    }
                    PendingMuxReq::AuthSwitch => {
                        if let Ok(mut guard) = runtime.lock() {
                            guard.apply_auth_switch_result(&result);
                        }
                        if !flags.auth_pending {
                            match request_service_call_empty(
                                &mut stream,
                                &mut next_req_id,
                                &mut pending,
                                max_frame_bytes,
                                "auth",
                                "list",
                                PendingMuxReq::AuthList,
                            ) {
                                Ok(()) => {
                                    flags.auth_pending = true;
                                    last_auth_at = Some(Instant::now());
                                }
                                Err(err) => eprintln!("owo-mux auth.list after switch failed: {err}"),
                            }
                        }
                    }
                    PendingMuxReq::AuthSwitchConfirm => {
                        if let Ok(mut guard) = runtime.lock() {
                            guard.apply_auth_switch_confirm_result(&result);
                        }
                        if !flags.auth_pending {
                            match request_service_call_empty(
                                &mut stream,
                                &mut next_req_id,
                                &mut pending,
                                max_frame_bytes,
                                "auth",
                                "list",
                                PendingMuxReq::AuthList,
                            ) {
                                Ok(()) => {
                                    flags.auth_pending = true;
                                    last_auth_at = Some(Instant::now());
                                }
                                Err(err) => {
                                    eprintln!("owo-mux auth.list after switch_confirm failed: {err}");
                                }
                            }
                        }
                    }
                    PendingMuxReq::AuthLogin
                    | PendingMuxReq::AuthLogout
                    | PendingMuxReq::AuthProbe => {
                        if !flags.auth_pending {
                            match request_service_call_empty(
                                &mut stream,
                                &mut next_req_id,
                                &mut pending,
                                max_frame_bytes,
                                "auth",
                                "list",
                                PendingMuxReq::AuthList,
                            ) {
                                Ok(()) => {
                                    flags.auth_pending = true;
                                    last_auth_at = Some(Instant::now());
                                }
                                Err(err) => {
                                    eprintln!("owo-mux auth.list after auth action failed: {err}");
                                }
                            }
                        }
                    }
                    PendingMuxReq::BuddyAction => {
                        if let Ok(mut guard) = runtime.lock() {
                            if let Some(snap) = result.get("snapshot") {
                                guard
                                    .shell_mut()
                                    .left_rail_mut()
                                    .apply_ambient_prop_states(std::slice::from_ref(snap));
                            }
                            if let Some(stats) = result.get("stats") {
                                guard
                                    .shell_mut()
                                    .left_rail_mut()
                                    .apply_ambient_stats_value(stats);
                            }
                        }
                    }
                    PendingMuxReq::BuddyAsk { request_id } => {
                        let decoded = serde_json::from_value::<BuddyAskPayload>(Value::Object(
                            result.clone(),
                        ))
                        .map_err(|err| format!("invalid buddy.ask response: {err}"));
                        if let Ok(mut guard) = runtime.lock() {
                            let now_ms = guard.clock.now_ms();
                            let ok = decoded.is_ok();
                            let _ = guard
                                .shell_mut()
                                .apply_buddy_ask_response(request_id, decoded, now_ms);
                            if ok {
                                guard.sync_skin_from_shell();
                            }
                        }
                    }
                    PendingMuxReq::SpeakDictationList => {
                        flags.speak_pending = false;
                        if let Ok(mut guard) = runtime.lock() {
                            guard.apply_speak_dictations(&result);
                        }
                    }
                    PendingMuxReq::PtyFolderList => {
                        flags.pty_folder_list_pending = false;
                        if let Ok(mut guard) = runtime.lock() {
                            guard.apply_live_ptyd_folders(&result);
                        }
                    }
                    PendingMuxReq::PtySessionList { requested_active } => {
                        let first_list = !pty_list_checked;
                        pty_list_checked = true;
                        flags.pty_list_pending = false;
                        flags.pty_bootstrap_pending = false;
                        let clear_if_empty = bootstrapped_initial_pty;
                        let (had_live, attach_active) = if let Ok(mut guard) = runtime.lock() {
                            // A list sent before a switch or launch can lack the
                            // new target. Re-read rather than applying a stale fallback.
                            if guard.shell.left_rail().active_session_id() != requested_active {
                                pty_list_checked = !first_list;
                                pty_refresh_queued = true;
                                continue;
                            }
                            let had_live =
                                guard.apply_live_ptyd_sessions_inner(&result, clear_if_empty);
                            let mut replayed_active = false;
                            let active_id = guard.shell.left_rail().active_session_id().to_owned();
                            for (sid, cwd) in &flags.in_flight_set_cwds {
                                if !guard.pending_probed_set_cwds.contains_key(sid) {
                                    guard.shell_mut().apply_session_cwd(sid, cwd);
                                    if !guard.osc7_cwds.contains(sid) {
                                        guard
                                            .live_probed_cwds
                                            .insert(sid.clone(), PathBuf::from(cwd));
                                    }
                                    if sid == &active_id {
                                        replayed_active = true;
                                    }
                                }
                            }
                            if replayed_active {
                                let _ = guard.sync_active_session_scope();
                            }
                            if had_live || clear_if_empty {
                                guard.set_last_ptyd_error(None);
                            }
                            if first_list {
                                config_sync
                                    .arm_workspace_baseline(guard.persisted_workspace_state());
                            }
                            let can_attach = flags
                                .pty_retry_after
                                .is_none_or(|t| Instant::now() >= t);
                            let attach = if had_live
                                && can_attach
                                && !guard.shell().terminal().is_attached()
                                && !guard.shell().is_active_session_print()
                            {
                                Some(guard.shell().left_rail().active_session_id().to_owned())
                            } else {
                                None
                            };
                            (had_live, attach)
                        } else {
                            (false, None)
                        };
                        if had_live {
                            bootstrapped_initial_pty = true;
                        }
                        if let Some(sid) = attach_active {
                            match request_pty_stream_open(
                                &mut stream,
                                &mut next_req_id,
                                &mut pending,
                                max_frame_bytes,
                                &sid,
                                &sid,
                            ) {
                                Ok(()) => flags.pty_bootstrap_pending = true,
                                Err(err) => {
                                    eprintln!("owo-mux session_list stream.open failed: {err}");
                                    if let Ok(mut guard) = runtime.lock() {
                                        guard.set_last_ptyd_error(Some(err.to_string()));
                                    }
                                    flags.pty_retry_after =
                                        Some(Instant::now() + Duration::from_secs(1));
                                }
                            }
                        }
                    }
                    PendingMuxReq::StreamOpenBuddyShm => {
                        flags.shm_pending = false;
                        let attach_res: Result<u32, (Option<u32>, String)> =
                            match recv_shm_stream_open_fd(stream.as_raw_fd(), &result) {
                                Ok((sid, fd)) => match runtime.lock() {
                                    Ok(mut guard) => guard.attach_shm_fd(&fd).map(|()| sid).map_err(
                                        |err| {
                                            (
                                                Some(sid),
                                                format!(
                                                    "attach_shm_fd(stream_id={sid}) failed: {err}"
                                                ),
                                            )
                                        },
                                    ),
                                    Err(_) => Err((
                                        Some(sid),
                                        format!(
                                            "mux runtime lock poisoned during attach_shm_fd(stream_id={sid})"
                                        ),
                                    )),
                                },
                                Err(e) => Err(e),
                            };
                        match attach_res {
                            Ok(sid) => {
                                if let Some(old_sid) = shm_stream_id.replace(sid) {
                                    if old_sid != sid {
                                        send_stream_close(
                                            &mut stream,
                                            max_frame_bytes,
                                            old_sid,
                                            "shm_replaced",
                                        );
                                    }
                                }
                                shm_backoff.on_handshake_complete();
                                flags.shm_retry_after = None;
                                if let Ok(mut guard) = runtime.lock() {
                                    guard.set_last_shm_error(None);
                                }
                            }
                            Err((close_sid, err_msg)) => {
                                eprintln!("owo-mux buddy shm attach failed: {err_msg}");
                                if let Some(sid) = close_sid {
                                    send_stream_close(
                                        &mut stream,
                                        max_frame_bytes,
                                        sid,
                                        "shm_attach_failed",
                                    );
                                }
                                shm_stream_id = None;
                                let delay = shm_backoff.on_failure();
                                flags.shm_retry_after = Some(Instant::now() + delay);
                                if let Ok(mut guard) = runtime.lock() {
                                    guard.set_last_shm_error(Some(err_msg));
                                }
                            }
                        }
                    }
                    PendingMuxReq::StreamOpenPrintShm { device_id } => {
                        flags.print_shm_pending = false;
                        match recv_shm_stream_open_fd(stream.as_raw_fd(), &result) {
                            Ok((sid, fd)) => {
                                let mut close_after: Option<(u32, &'static str)> = None;
                                let mut attach_err: Option<String> = None;
                                match runtime.lock() {
                                    Ok(mut guard) => {
                                        let still_active = print_online
                                            && guard.shell().active_print_device_id()
                                                == Some(device_id.as_str());
                                        if !still_active {
                                            close_after = Some((
                                                sid,
                                                if print_online {
                                                    "print_tile_changed"
                                                } else {
                                                    "print_offline"
                                                },
                                            ));
                                        } else {
                                            match guard.attach_print_shm_fd(
                                                &fd,
                                                sid,
                                                device_id.clone(),
                                            ) {
                                                Ok(replaced) => {
                                                    guard.notify_host_wake();
                                                    if let Some(old_sid) = replaced {
                                                        close_after =
                                                            Some((old_sid, "print_shm_replaced"));
                                                    }
                                                }
                                                Err(err) => {
                                                    let msg = format!(
                                                        "attach_print_shm_fd(stream_id={sid}) failed: {err}"
                                                    );
                                                    guard.record_print_shm_failure(msg.clone());
                                                    attach_err = Some(msg);
                                                    close_after =
                                                        Some((sid, "print_shm_attach_failed"));
                                                }
                                            }
                                        }
                                    }
                                    Err(_) => {
                                        attach_err = Some(format!(
                                            "mux runtime lock poisoned during attach_print_shm_fd(stream_id={sid})"
                                        ));
                                        close_after = Some((sid, "print_shm_attach_failed"));
                                    }
                                }
                                if attach_err.is_some() {
                                    eprintln!("owo-mux print shm attach failed (stream_id={sid})");
                                }
                                if let Some((csid, reason)) = close_after {
                                    send_stream_close(&mut stream, max_frame_bytes, csid, reason);
                                }
                            }
                            Err((close_sid, err_msg)) => {
                                eprintln!(
                                    "owo-mux print shm attach failed (stream_id={close_sid:?})"
                                );
                                if let Some(sid) = close_sid {
                                    send_stream_close(
                                        &mut stream,
                                        max_frame_bytes,
                                        sid,
                                        "print_shm_attach_failed",
                                    );
                                }
                                if let Ok(mut guard) = runtime.lock() {
                                    if guard.shell().active_print_device_id()
                                        == Some(device_id.as_str())
                                    {
                                        guard.record_print_shm_failure(err_msg);
                                    }
                                }
                            }
                        }
                    }
                    PendingMuxReq::PtySessionCreate {
                        ui_session_id,
                        is_auto_bootstrap,
                        ..
                    } => {
                        let created_id = result
                            .get("session")
                            .and_then(|s| s.get("session_id"))
                            .or_else(|| result.get("session_id"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        if let Some(sid) = created_id {
                            bootstrapped_initial_pty = true;
                            let target_ui_id = if let Ok(mut guard) = runtime.lock() {
                                guard.set_last_ptyd_error(None);
                                let resolved_ui = if guard.shell().is_live_workspace()
                                    && (is_auto_bootstrap
                                        || guard.shell().left_rail().sessions().is_empty())
                                {
                                    let mut entry = result.clone();
                                    entry
                                        .entry("live".to_owned())
                                        .or_insert(Value::Bool(true));
                                    let mut list_map = Map::new();
                                    list_map.insert(
                                        "sessions".to_owned(),
                                        Value::Array(vec![Value::Object(entry)]),
                                    );
                                    let _ = guard.apply_live_ptyd_sessions_inner(&list_map, true);
                                    sid.clone()
                                } else if guard.shell().is_live_workspace()
                                    && !ui_session_id.is_empty()
                                    && sid != ui_session_id
                                    && guard.shell_mut().rekey_session_id(&ui_session_id, &sid)
                                {
                                    guard.pty_id_by_session.remove(&ui_session_id);
                                    guard.pty_id_by_session.insert(sid.clone(), sid.clone());
                                    if guard.active_right_panel_session_id == ui_session_id {
                                        guard.active_right_panel_session_id = sid.clone();
                                    }
                                    pty_refresh_queued = true;
                                    sid.clone()
                                } else if guard.shell().is_live_workspace()
                                    && guard
                                        .shell()
                                        .left_rail()
                                        .sessions()
                                        .iter()
                                        .any(|s| s.id == sid)
                                {
                                    sid.clone()
                                } else {
                                    if guard.shell().is_live_workspace() && sid != ui_session_id {
                                        pty_refresh_queued = true;
                                    }
                                    ui_session_id.clone()
                                };
                                if let Some(cwd) = result
                                    .get("session")
                                    .and_then(|s| s.get("cwd"))
                                    .and_then(Value::as_str)
                                {
                                    guard.shell_mut().apply_session_cwd(&resolved_ui, cwd);
                                }
                                resolved_ui
                            } else {
                                ui_session_id
                            };
                            if let Err(err) = request_pty_stream_open(
                                &mut stream,
                                &mut next_req_id,
                                &mut pending,
                                max_frame_bytes,
                                &target_ui_id,
                                &sid,
                            ) {
                                eprintln!("owo-mux pty stream.open after create failed: {err}");
                                if let Ok(mut guard) = runtime.lock() {
                                    guard.set_last_ptyd_error(Some(err.to_string()));
                                }
                                flags.pty_bootstrap_pending = false;
                                flags.pty_retry_after =
                                    Some(Instant::now() + Duration::from_secs(1));
                            }
                        } else {
                            if let Ok(mut guard) = runtime.lock() {
                                guard.set_last_ptyd_error(Some(
                                    "session_create returned no session_id".to_owned(),
                                ));
                            }
                            flags.pty_bootstrap_pending = false;
                            flags.pty_retry_after = Some(Instant::now() + Duration::from_secs(1));
                        }
                    }
                    PendingMuxReq::PtyStreamOpen {
                        ui_session_id,
                        pty_session_id,
                        framed,
                    } => {
                        flags.pty_bootstrap_pending = false;
                        let transport = result.get("transport").and_then(Value::as_str);
                        let stream_id = result
                            .get("stream_id")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok());
                        let mut attached = false;
                        let mut attached_key: Option<String> = None;
                        let mut attach_err: Option<String> = None;
                        if transport != Some("fd") {
                            let msg = format!("unexpected stream transport {transport:?}");
                            eprintln!("owo-mux pty stream.open failed: {msg}");
                            attach_err = Some(msg);
                        } else if let Some(sid) = stream_id {
                            let mut tag = [0u8; 4];
                            match recv_stream_fd(
                                stream.as_raw_fd(),
                                &mut tag,
                                StreamFdKind::Socket,
                            ) {
                                Ok((n, fd)) => {
                                    let got_tag = u32::from_be_bytes(tag);
                                    if n == 4 && got_tag == sid {
                                        let mut unix_stream = UnixStream::from(fd);
                                        // Drain initial header/scrollback bytes off-lock so replay
                                        // feeds through `FeedMode::Replay` with zero lock stall.
                                        let initial_bytes = drain_initial_replay_bytes(
                                            &mut unix_stream,
                                            Duration::from_millis(20),
                                        );
                                        let key = if ui_session_id.is_empty() {
                                            pty_session_id.clone()
                                        } else {
                                            ui_session_id.clone()
                                        };
                                        match runtime.lock() {
                                            Ok(mut guard) => {
                                                let attach_res = if framed {
                                                    guard.attach_live_pty_for_session_framed(
                                                        &ui_session_id,
                                                        pty_session_id,
                                                        unix_stream,
                                                        initial_bytes,
                                                    )
                                                } else {
                                                    guard.attach_live_pty_for_session_with_replay(
                                                        &ui_session_id,
                                                        pty_session_id,
                                                        unix_stream,
                                                        initial_bytes,
                                                    )
                                                };
                                                match attach_res {
                                                    Ok(true) => {
                                                        attached = true;
                                                        attached_key = Some(key);
                                                        guard.set_last_ptyd_error(None);
                                                    }
                                                    Ok(false) => {
                                                        // Stale session closed while opening.
                                                    }
                                                    Err(err) => {
                                                        eprintln!(
                                                            "owo-mux attach_live_pty_for_session(stream_id={sid}, framed={framed}) failed: {err}"
                                                        );
                                                        attach_err = Some(err.to_string());
                                                    }
                                                }
                                            }
                                            Err(_) => {
                                                eprintln!(
                                                    "owo-mux runtime lock poisoned during pty attach(stream_id={sid})"
                                                );
                                            }
                                        }
                                    } else {
                                        eprintln!(
                                            "owo-mux pty stream.open tag mismatch (stream_id={sid}, n={n}, got={got_tag})"
                                        );
                                        attach_err =
                                            Some("pty stream.open tag mismatch".to_owned());
                                    }
                                }
                                Err(err) => {
                                    eprintln!(
                                        "owo-mux pty recv_stream_fd(stream_id={sid}) failed: {err}"
                                    );
                                    attach_err = Some(format!("recv_stream_fd failed: {err}"));
                                }
                            }
                        } else {
                            eprintln!(
                                "owo-mux pty stream.open failed: missing stream_id"
                            );
                            attach_err = Some("missing stream_id in stream.open".to_owned());
                        }
                        if attached {
                            if let (Some(key), Some(sid)) = (attached_key, stream_id) {
                                if let Some(old_sid) = pty_stream_ids.insert(key, sid) {
                                    if old_sid != sid {
                                        send_stream_close(
                                            &mut stream,
                                            max_frame_bytes,
                                            old_sid,
                                            "pty_stream_replaced",
                                        );
                                    }
                                }
                            }
                            pty_attached_since = Some(Instant::now());
                            flags.pty_retry_after = None;
                        } else {
                            if let Some(err_msg) = attach_err {
                                if let Ok(mut guard) = runtime.lock() {
                                    guard.set_last_ptyd_error(Some(err_msg));
                                }
                            }
                            if let Some(sid) = stream_id {
                                send_stream_close(
                                    &mut stream,
                                    max_frame_bytes,
                                    sid,
                                    "pty_attach_failed",
                                );
                            }
                            let delay = pty_backoff.on_failure();
                            flags.pty_retry_after = Some(Instant::now() + delay);
                            pty_list_checked = false;
                            pty_refresh_queued = true;
                        }
                    }
                    PendingMuxReq::PtyPresetSync { is_edit } => {
                        flags.preset_sync_pending = false;
                        flags.preset_edit_in_flight = false;
                        let parsed_entries: Result<Vec<CustomSessionPreset>, String> = result
                            .get("presets")
                            .ok_or_else(|| "missing ptyd preset catalog".to_owned())
                            .and_then(|v| {
                                serde_json::from_value(v.clone()).map_err(|e| e.to_string())
                            });
                        match parsed_entries {
                            Ok(entries) => {
                                if !preset_sync.has_queued_edits() {
                                    if let Ok(mut guard) = runtime.lock() {
                                        // Do not overwrite a newer UI edit made during the RPC.
                                        let current = guard.persisted_session_presets_state();
                                        if config_sync.last_presets.as_ref() == Some(&current) {
                                            let now = guard.now_ms();
                                            guard
                                                .shell_mut()
                                                .set_custom_session_presets(entries, now);
                                            if !preset_sync.loaded && !is_edit {
                                                if let Some(default) = startup_cfg
                                                    .as_ref()
                                                    .and_then(|cfg| {
                                                        cfg.get("mux.default_session_preset")
                                                    })
                                                    .and_then(Value::as_str)
                                                {
                                                    guard
                                                        .shell_mut()
                                                        .set_default_session_preset(
                                                            Some(default),
                                                            now,
                                                        );
                                                }
                                            }
                                            config_sync.on_remote_presets_applied(
                                                guard.persisted_session_presets_state(),
                                            );
                                        }
                                        guard.notify_host_wake();
                                    }
                                    preset_sync.loaded = true;
                                }
                            }
                            Err(err_msg) => {
                                preset_sync.rollback_failed(
                                    &runtime,
                                    &mut config_sync,
                                    &mut pty_refresh_queued,
                                    &mut bootstrapped_initial_pty,
                                    is_edit,
                                    &err_msg,
                                );
                                eprintln!("owo-mux preset sync: {err_msg}");
                            }
                        }
                    }
                    PendingMuxReq::PtyAgentSync => {
                        flags.agent_sync_pending = false;
                        let parsed_agents: Result<Vec<AgentManifest>, String> = result
                            .get("agents")
                            .and_then(Value::as_array)
                            .ok_or_else(|| "missing ptyd agent catalog".to_owned())
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|item| {
                                        serde_json::from_value::<AgentManifest>(item.clone()).ok()
                                    })
                                    .collect()
                            });
                        match parsed_agents {
                            Ok(manifests) => {
                                let registry = AgentRegistry::from_manifests(manifests);
                                if let Ok(mut guard) = runtime.lock() {
                                    let current = guard.persisted_session_presets_state();
                                    let now = guard.now_ms();
                                    guard.shell_mut().set_agent_registry(registry);
                                    if !agents_loaded
                                        && config_sync.last_presets.as_ref() == Some(&current)
                                        && guard.shell().default_session_preset().is_none()
                                    {
                                        if let Some(default) = startup_cfg
                                            .as_ref()
                                            .and_then(|cfg| cfg.get("mux.default_session_preset"))
                                            .and_then(Value::as_str)
                                        {
                                            if guard
                                                .shell_mut()
                                                .set_default_session_preset(Some(default), now)
                                            {
                                                config_sync.on_remote_presets_applied(
                                                    guard.persisted_session_presets_state(),
                                                );
                                                if let Some(last_settings) =
                                                    config_sync.last_settings.as_mut()
                                                {
                                                    last_settings.insert(
                                                        "mux.default_session_preset".to_owned(),
                                                        Value::String(
                                                            guard
                                                                .shell()
                                                                .effective_default_session_preset()
                                                                .to_owned(),
                                                        ),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    guard.notify_host_wake();
                                }
                                agents_loaded = true;
                            }
                            Err(err_msg) => {
                                agents_loaded = true;
                                if let Ok(mut guard) = runtime.lock() {
                                    guard.reload_agent_registry_from_owo_home();
                                }
                                eprintln!("owo-mux agent sync: {err_msg}");
                            }
                        }
                    }
                }
            }
            Envelope::ResErr { id, error } => {
                let Some(entry) = pending.remove(&id) else {
                    continue;
                };
                let latency_us =
                    u32::try_from(entry.sent_at.elapsed().as_micros()).unwrap_or(u32::MAX);
                let err_payload = json!({ "error": error });
                let err_bytes = serde_json::to_vec(&err_payload).map_or(0, |buf| buf.len());
                if let Ok(mut guard) = runtime.lock() {
                    let ts = guard.clock.now_ms();
                    let mw = guard.shell_mut().monitor_wire_mut();
                    mw.set_constellation_clock_ms(ts);
                    mw.record_wire_frame(
                        ts,
                        "owo-mux",
                        &entry.dst,
                        &entry.method,
                        latency_us,
                        entry.req_bytes.saturating_add(err_bytes),
                        err_payload,
                    );
                    let mw = guard.shell().monitor_wire();
                    if mw.mode() == MonitorOverlay::WireInspector && !mw.wire_paused() {
                        guard.notify_host_wake();
                    }
                }
                match entry.kind {
                    PendingMuxReq::LogSubscribe => {
                        flags.log_sub_pending = false;
                        flags.log_sub_retry_after = Some(Instant::now() + Duration::from_secs(2));
                    }
                    PendingMuxReq::LogUnsubscribe => {
                        flags.log_sub_pending = false;
                        log_subscribed = false;
                        flags.log_sub_retry_after = None;
                    }
                    PendingMuxReq::StreamOpenBuddyShm => {
                        flags.shm_pending = false;
                        let err_msg = format!(
                            "stream.open rejected ({}): {}",
                            error.code, error.message
                        );
                        eprintln!("owo-mux buddy shm attach failed: {err_msg}");
                        let delay = shm_backoff.on_failure();
                        flags.shm_retry_after = Some(Instant::now() + delay);
                        if let Ok(mut guard) = runtime.lock() {
                            guard.set_last_shm_error(Some(err_msg));
                        }
                    }
                    PendingMuxReq::StreamOpenPrintShm { device_id } => {
                        flags.print_shm_pending = false;
                        eprintln!(
                            "owo-mux print shm stream.open rejected (code={})",
                            error.code
                        );
                        let err_msg = format!(
                            "print stream.open rejected ({}): {}",
                            error.code, error.message
                        );
                        if let Ok(mut guard) = runtime.lock() {
                            if guard.shell().active_print_device_id() == Some(device_id.as_str()) {
                                guard.record_print_shm_failure(err_msg);
                            }
                        }
                    }
                    PendingMuxReq::ServiceHealth => {
                        flags.health_pending = false;
                    }
                    PendingMuxReq::Workspace {
                        sid,
                        cwd,
                        is_refresh,
                    } => {
                        flags.workspace_pending = false;
                        if is_refresh && error.code == ErrorCode::Conflict {
                            workspace_auto_primed
                                .remove(&canonical_workspace_key(Path::new(&cwd)));
                            workspace_delay = Duration::from_millis(500);
                        } else {
                            workspace_delay = crate::live_data::GITHUB_ISSUES_INTERVAL;
                            if let Ok(mut guard) = runtime.lock() {
                                guard.apply_workspace_status(sid, &cwd, None);
                                guard.notify_host_wake();
                            }
                        }
                    }
                    PendingMuxReq::AuthList => {
                        flags.auth_pending = false;
                    }
                    PendingMuxReq::AuthSwitch
                    | PendingMuxReq::AuthSwitchConfirm
                    | PendingMuxReq::AuthLogin
                    | PendingMuxReq::AuthLogout
                    | PendingMuxReq::AuthProbe => {
                        if !flags.auth_pending {
                            match request_service_call_empty(
                                &mut stream,
                                &mut next_req_id,
                                &mut pending,
                                max_frame_bytes,
                                "auth",
                                "list",
                                PendingMuxReq::AuthList,
                            ) {
                                Ok(()) => {
                                    flags.auth_pending = true;
                                    last_auth_at = Some(Instant::now());
                                }
                                Err(err) => {
                                    eprintln!("owo-mux auth.list recovery dispatch failed: {err}");
                                }
                            }
                        }
                    }
                    PendingMuxReq::BuddyAction => {}
                    PendingMuxReq::BuddyAsk { request_id } => {
                        if let Ok(mut guard) = runtime.lock() {
                            let now_ms = guard.clock.now_ms();
                            let _ = guard.shell_mut().apply_buddy_ask_response(
                                request_id,
                                Err(error.message),
                                now_ms,
                            );
                        }
                    }
                    PendingMuxReq::SpeakDictationList => {
                        flags.speak_pending = false;
                    }
                    PendingMuxReq::PtyFolderList => {
                        flags.pty_folder_list_pending = false;
                        eprintln!(
                            "owo-mux pty folder_list failed ({}): {}",
                            error.code, error.message
                        );
                    }
                    PendingMuxReq::PtySessionList { .. } => {
                        // Do NOT mark `pty_list_checked = true` on error — retry cleanly so
                        // Mux never spawns an orphan `zsh` over live `ptyd` sessions.
                        flags.pty_list_pending = false;
                        flags.pty_bootstrap_pending = false;
                        flags.pty_retry_after = Some(Instant::now() + Duration::from_secs(2));
                        if let Ok(mut guard) = runtime.lock() {
                            guard.set_last_ptyd_error(Some(format!(
                                "{}: {}",
                                error.code, error.message
                            )));
                        }
                        eprintln!(
                            "owo-mux pty session_list failed ({}): {}",
                            error.code, error.message
                        );
                    }
                    PendingMuxReq::PtyBoxStatus => {
                        box_status_checked = true;
                        flags.box_status_pending = false;
                        eprintln!(
                            "owo-mux pty box_status failed ({}): {}",
                            error.code, error.message
                        );
                    }
                    PendingMuxReq::PtyBoxWake => {
                        eprintln!(
                            "owo-mux pty box_wake failed ({}): {}",
                            error.code, error.message
                        );
                    }
                    PendingMuxReq::PtyStreamOpen {
                        ui_session_id,
                        pty_session_id,
                        framed: true,
                    } => {
                        let msg_low = error.message.to_ascii_lowercase();
                        if error.code == ErrorCode::Unavailable
                            || msg_low.contains("not found")
                            || msg_low.contains("unknown session")
                        {
                            flags.pty_bootstrap_pending = false;
                            let delay = pty_backoff.on_failure();
                            flags.pty_retry_after = Some(Instant::now() + delay);
                            pty_list_checked = false;
                            pty_refresh_queued = true;
                            if let Ok(mut guard) = runtime.lock() {
                                guard.set_last_ptyd_error(Some(format!(
                                    "{}: {}",
                                    error.code, error.message
                                )));
                            }
                        } else {
                            // Legacy `owo-ptyd` fallback: retry once with raw `pty.<session_id>`.
                            eprintln!(
                                "owo-mux pty-framed stream.open rejected ({}): {}; retrying legacy pty.<id>",
                                error.code, error.message
                            );
                            if let Err(err) = request_pty_stream_open_with_framing(
                                &mut stream,
                                &mut next_req_id,
                                &mut pending,
                                max_frame_bytes,
                                &ui_session_id,
                                &pty_session_id,
                                false,
                            ) {
                                flags.pty_bootstrap_pending = false;
                                let delay = pty_backoff.on_failure();
                                flags.pty_retry_after = Some(Instant::now() + delay);
                                if let Ok(mut guard) = runtime.lock() {
                                    guard.set_last_ptyd_error(Some(err.to_string()));
                                }
                                eprintln!("owo-mux legacy pty stream.open retry failed: {err}");
                            }
                        }
                    }
                    PendingMuxReq::PtySessionCreate {
                        ui_session_id,
                        is_auto_bootstrap,
                        retry_args,
                    } => {
                        if error.code == ErrorCode::Conflict {
                            if let Some(retry) = retry_args {
                                eprintln!(
                                    "owo-mux pty session_create CONFLICT ({}); retrying without session_id",
                                    error.message
                                );
                                match send_pty_session_create_args(
                                    &mut stream,
                                    &mut next_req_id,
                                    &mut pending,
                                    max_frame_bytes,
                                    *retry,
                                    PendingMuxReq::PtySessionCreate {
                                        ui_session_id,
                                        is_auto_bootstrap,
                                        retry_args: None,
                                    },
                                ) {
                                    Ok(()) => {
                                        flags.pty_bootstrap_pending = true;
                                        continue;
                                    }
                                    Err(err) => {
                                        eprintln!(
                                            "owo-mux pty session_create CONFLICT retry failed: {err}"
                                        );
                                        if let Ok(mut guard) = runtime.lock() {
                                            guard.set_last_ptyd_error(Some(err.to_string()));
                                        }
                                        flags.pty_bootstrap_pending = false;
                                        flags.pty_retry_after =
                                            Some(Instant::now() + Duration::from_secs(2));
                                        continue;
                                    }
                                }
                            }
                        }
                        flags.pty_bootstrap_pending = false;
                        flags.pty_retry_after = Some(Instant::now() + Duration::from_secs(2));
                        if let Ok(mut guard) = runtime.lock() {
                            guard.set_last_ptyd_error(Some(format!(
                                "{}: {}",
                                error.code, error.message
                            )));
                        }
                        eprintln!(
                            "owo-mux pty '{}' failed ({}): {}",
                            entry.method, error.code, error.message
                        );
                    }
                    PendingMuxReq::PtyStreamOpen { framed: false, .. } => {
                        flags.pty_bootstrap_pending = false;
                        let delay = pty_backoff.on_failure();
                        flags.pty_retry_after = Some(Instant::now() + delay);
                        pty_list_checked = false;
                        pty_refresh_queued = true;
                        if let Ok(mut guard) = runtime.lock() {
                            guard.set_last_ptyd_error(Some(format!(
                                "{}: {}",
                                error.code, error.message
                            )));
                        }
                        eprintln!(
                            "owo-mux pty '{}' failed ({}): {}",
                            entry.method, error.code, error.message
                        );
                    }
                    PendingMuxReq::ServiceStopForRestart { service_id } => {
                        let msg_low = error.message.to_ascii_lowercase();
                        let already_stopped = msg_low.contains("not running")
                            || msg_low.contains("already stopped")
                            || msg_low.contains("offline");
                        if already_stopped {
                            if let Err(err) = send_service_start(
                                &mut stream,
                                &mut next_req_id,
                                &mut pending,
                                max_frame_bytes,
                                &service_id,
                            ) {
                                eprintln!(
                                    "owo-mux restart service.start({service_id}) failed: {err}"
                                );
                            }
                        } else {
                            eprintln!(
                                "owo-mux service.stop({service_id}) rejected ({}): {}",
                                error.code, error.message
                            );
                        }
                    }
                    PendingMuxReq::PluginLaunch { service_id } => {
                        eprintln!(
                            "owo-mux plugin launch({service_id}) rejected ({}): {}",
                            error.code, error.message
                        );
                        if let Ok(mut guard) = runtime.lock() {
                            guard
                                .shell_mut()
                                .push_helper_plugin_launch_error(&service_id, &error.message);
                            guard.notify_host_wake();
                        }
                    }
                    PendingMuxReq::ServiceStart { service_id } => {
                        if service_id == "buddy" {
                            flags.buddy_start_in_flight = false;
                        }
                        eprintln!(
                            "owo-mux service.start({service_id}) rejected ({}): {}",
                            error.code, error.message
                        );
                    }
                    PendingMuxReq::UpdaterCheck => {
                        eprintln!(
                            "owo-mux updater.check rejected ({}): {}",
                            error.code, error.message
                        );
                    }
                    PendingMuxReq::SpeakAction { action } => {
                        eprintln!(
                            "owo-mux speak.{action} rejected ({}): {}",
                            error.code, error.message
                        );
                    }
                    PendingMuxReq::RequestPermission {
                        service_id,
                        permission,
                    } => {
                        eprintln!(
                            "owo-mux {service_id}.request_permission({permission}) rejected ({}): {}",
                            error.code, error.message
                        );
                    }
                    PendingMuxReq::AuthPermReport => {
                        eprintln!(
                            "owo-mux auth.perm_report rejected ({}): {}",
                            error.code, error.message
                        );
                        if let Err(err) = send_auth_perm_call(
                            &mut stream,
                            &mut next_req_id,
                            &mut pending,
                            max_frame_bytes,
                            "perm_list",
                            json!({ "host_id": "local" }),
                            PendingMuxReq::AuthPermList,
                        ) {
                            eprintln!("owo-mux fallback auth.perm_list dispatch failed: {err}");
                        }
                    }
                    PendingMuxReq::AuthPermList | PendingMuxReq::AuthPermAudit => {
                        eprintln!(
                            "owo-mux auth permission RPC '{}' rejected ({}): {}",
                            entry.method, error.code, error.message
                        );
                    }
                    PendingMuxReq::AuthPermAuditForUnlock {
                        bundle_id,
                        permission,
                        folder_label,
                    } => {
                        eprintln!(
                            "owo-mux auth.perm_audit for unlock({bundle_id}, {permission}) rejected ({}): {}",
                            error.code, error.message
                        );
                        if let Ok(mut guard) = runtime.lock() {
                            let blocked = build_dr_blocked_unlock_guide(
                                &bundle_id,
                                &permission,
                                &folder_label,
                                &[format!("DR audit failed ({})", error.code)],
                            );
                            guard.set_active_permission_guide(Some(blocked));
                            guard.notify_host_wake();
                        }
                    }
                    PendingMuxReq::AuthPermGuide {
                        bundle_id,
                        permission,
                        open_settings,
                        unlock_folder,
                    } => {
                        eprintln!(
                            "owo-mux auth.perm_guide({bundle_id}, {permission}) rejected ({}): {}",
                            error.code, error.message
                        );
                        let unknown_folder_slug = unlock_folder.is_some()
                            && error.code == ErrorCode::InvalidParams
                            && error.message.contains("unknown permission");
                        if let (Some(folder_label), true) = (unlock_folder, unknown_folder_slug) {
                            let mut guide = build_fallback_folder_unlock_guide(
                                &bundle_id,
                                &permission,
                                &folder_label,
                                None,
                            );
                            if open_settings {
                                let opener = runtime
                                    .lock()
                                    .ok()
                                    .and_then(|g| g.permission_url_opener());
                                let open_res = open_validated_settings_url_with(
                                    opener.as_ref(),
                                    &guide.settings_url,
                                );
                                guide.status_note = Some(match open_res {
                                    Ok(_) => {
                                        format!("Opened System Settings -> {}", guide.settings_pane)
                                    }
                                    Err(err) => err,
                                });
                            }
                            if let Ok(mut guard) = runtime.lock() {
                                guard.set_active_permission_guide(Some(guide));
                                guard.notify_host_wake();
                            }
                        } else if let Ok(mut guard) = runtime.lock() {
                            let err_guide = build_perm_guide_error_state(
                                &bundle_id,
                                &permission,
                                &format!("{}: {}", error.code, error.message),
                            );
                            guard.set_active_permission_guide(Some(err_guide));
                            guard.notify_host_wake();
                        }
                    }
                    PendingMuxReq::PtyReconnect {
                        ui_session_id,
                        host_id,
                        ..
                    } => {
                        flags.pty_bootstrap_pending = false;
                        if let Ok(mut guard) = runtime.lock() {
                            guard.apply_ptyd_reconnect_error(&ui_session_id, &host_id);
                        }
                    }
                    PendingMuxReq::PtyFilePush { .. } => {
                        eprintln!("owo-mux pty file_push rejected: {}", error.message);
                    }
                    PendingMuxReq::PtySessionSetCwd { session, cwd } => {
                        if flags
                            .in_flight_set_cwds
                            .get(&session)
                            .is_some_and(|v| v == &cwd)
                        {
                            flags.in_flight_set_cwds.remove(&session);
                        }
                        eprintln!(
                            "owo-mux pty session_set_cwd rejected for {session} ({}): {}",
                            error.code, error.message
                        );
                    }
                    PendingMuxReq::ArtifactList { session, pty, .. } => {
                        flags.artifact_list_pending = false;
                        listed_session = None;
                        flags.artifact_list_retry_after =
                            Some(Instant::now() + Duration::from_secs(2));
                        eprintln!("Artifact list unavailable for {session}: {}", error.message);
                        if let Ok(mut guard) = runtime.lock() {
                            if session == guard.shell().left_rail().active_session_id()
                                && guard.pty_id_for_session(&session) == Some(pty.as_str())
                            {
                                guard.shell_mut().right_panel_mut().artifact_list_error =
                                    Some(format!("Files unavailable ({})", error.code));
                                guard.notify_host_wake();
                            }
                        }
                    }
                    PendingMuxReq::ArtifactOpen { session, path } => {
                        if let Ok(mut guard) = runtime.lock() {
                            guard.apply_artifact_preview(
                                &session,
                                &path,
                                format!(
                                    "Cannot open artifact ({}). {}. Check OwO Control.",
                                    error.code, error.message
                                ),
                            );
                            guard.notify_host_wake();
                        }
                    }
                    PendingMuxReq::HelperApprove { approval_id, .. } => {
                        if let Ok(mut guard) = runtime.lock() {
                            let msg = format!("{}: {}", error.code, error.message);
                            guard
                                .shell_mut()
                                .apply_helper_approval_result(&approval_id, Err(&msg));
                            guard.notify_host_wake();
                        }
                    }
                    PendingMuxReq::PtyArtifactPull { artifact_id } => {
                        if let Ok(mut guard) = runtime.lock() {
                            guard.apply_ptyd_artifact_pull_error(&artifact_id, &error.message);
                        }
                    }
                    PendingMuxReq::PtyPresetSync { is_edit } => {
                        flags.preset_sync_pending = false;
                        flags.preset_edit_in_flight = false;
                        let msg = format!("{}: {}", error.code, error.message);
                        preset_sync.rollback_failed(
                            &runtime,
                            &mut config_sync,
                            &mut pty_refresh_queued,
                            &mut bootstrapped_initial_pty,
                            is_edit,
                            &msg,
                        );
                        eprintln!("owo-mux preset sync: {msg}");
                    }
                    PendingMuxReq::PtyAgentSync => {
                        flags.agent_sync_pending = false;
                        let permanent = matches!(
                            error.code,
                            ErrorCode::MethodNotFound | ErrorCode::InvalidParams
                        );
                        if permanent {
                            agents_loaded = true;
                        } else {
                            flags.agent_sync_retry_after =
                                Some(Instant::now() + Duration::from_secs(5));
                        }
                        if let Ok(mut guard) = runtime.lock() {
                            guard.reload_agent_registry_from_owo_home();
                        }
                        eprintln!("owo-mux agent sync error ({})", error.code);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        }
    }

    // Final flush on clean shutdown so last close / display / workspace edits are never lost.
    if let Some(sid) = shm_stream_id.take() {
        send_stream_close(&mut stream, max_frame_bytes, sid, "mux_shutdown");
    }
    let (pending_print_sids, active_print_sid) = runtime
        .lock()
        .ok()
        .map_or((Vec::new(), None), |mut guard| {
            (
                guard.take_pending_print_shm_closes(),
                guard.detach_print_shm(),
            )
        });
    for (sid, _) in &pending_print_sids {
        send_stream_close(&mut stream, max_frame_bytes, *sid, "mux_shutdown");
    }
    if let Some(sid) = active_print_sid {
        if !pending_print_sids.iter().any(|(psid, _)| *psid == sid) {
            send_stream_close(&mut stream, max_frame_bytes, sid, "mux_shutdown");
        }
    }
    for (_, sid) in pty_stream_ids.drain() {
        send_stream_close(&mut stream, max_frame_bytes, sid, "mux_shutdown");
    }
    if let Ok(mut guard) = runtime.lock() {
        let pty_map = guard.pty_id_by_session.clone();
        let final_actions = guard.drain_pty_actions();
        for action in final_actions {
            match action {
                PtyShellAction::CloseSession { session_id } => {
                    let target_pty = pty_map
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = request_pty_session_close(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        target_pty,
                    ) {
                        eprintln!("owo-mux shutdown session_close failed: {err}");
                    }
                    guard.remove_closed_pty_mapping(&session_id, target_pty);
                }
                PtyShellAction::SendInput { session_id, data } => {
                    let target_pty = pty_map
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = request_pty_session_send(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        target_pty,
                        &data,
                    ) {
                        eprintln!("owo-mux shutdown session_send failed: {err}");
                    }
                }
                PtyShellAction::RenameSession { session_id, title } => {
                    let target_pty = pty_map
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = request_pty_session_rename(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        target_pty,
                        &title,
                    ) {
                        eprintln!("owo-mux shutdown session_rename failed: {err}");
                    }
                }
                PtyShellAction::MoveSession {
                    session_id,
                    folder_id,
                } => {
                    let target_pty = pty_map
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = request_pty_session_move(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        target_pty,
                        folder_id.as_deref(),
                    ) {
                        eprintln!("owo-mux shutdown session_move failed: {err}");
                    }
                }
                PtyShellAction::SetSessionCwd { session_id, cwd } => {
                    let target_pty = pty_map
                        .get(&session_id)
                        .map_or(session_id.as_str(), String::as_str);
                    if let Err(err) = request_pty_session_set_cwd(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &session_id,
                        target_pty,
                        &cwd,
                    ) {
                        eprintln!("owo-mux shutdown session_set_cwd failed: {err}");
                    }
                }
                PtyShellAction::CreateFolder {
                    folder_id,
                    name,
                    sort_order,
                } => {
                    if let Err(err) = request_pty_folder_create(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &folder_id,
                        &name,
                        sort_order,
                    ) {
                        eprintln!("owo-mux shutdown folder_create failed: {err}");
                    }
                }
                PtyShellAction::RenameFolder { folder_id, name } => {
                    if let Err(err) = request_pty_folder_rename(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &folder_id,
                        &name,
                    ) {
                        eprintln!("owo-mux shutdown folder_rename failed: {err}");
                    }
                }
                PtyShellAction::DeleteFolder { folder_id } => {
                    if let Err(err) = request_pty_folder_delete(
                        &mut stream,
                        &mut next_req_id,
                        &mut pending,
                        max_frame_bytes,
                        &folder_id,
                    ) {
                        eprintln!("owo-mux shutdown folder_delete failed: {err}");
                    }
                }
                _ => {}
            }
        }
        let is_live_ws = guard.shell().is_live_workspace();
        let workspace_ready = !is_live_ws || !ptyd_seen || pty_list_checked;
        let display_snapshot = guard.persisted_display_state();
        let workspace_snapshot = workspace_ready.then(|| guard.persisted_workspace_state());
        let presets_snapshot = guard.persisted_session_presets_state();
        let settings_snapshot = guard.persisted_settings_state();
        drop(guard);
        let now_end = Instant::now();
        config_writer.finish_and_join(&mut config_sync, now_end);
        for (args, is_edit) in preset_sync.queue.drain(..) {
            if is_edit {
                config_sync.preset_edits.push(args);
            }
        }
        config_sync.observe(display_snapshot, workspace_snapshot, now_end);
        config_sync.observe_presets(presets_snapshot, now_end);
        config_sync.observe_settings(settings_snapshot, now_end);
        if let Err(err) = config_sync.sync_presets(socket_path, false) {
            eprintln!("owo-mux shutdown preset sync failed: {err}");
        }
        config_sync.flush_now(socket_path, now_end);
    }

    session_control_guard.clean_shutdown = true;
    Ok(ConnectedMuxExit::ShutdownSignal)
}

#[derive(Default)]
struct PresetSyncState {
    loaded: bool,
    queue: VecDeque<(Value, bool)>,
    deferred_creates: Vec<PtyShellAction>,
}

impl PresetSyncState {
    fn has_queued_edits(&self) -> bool {
        self.queue.iter().any(|(_, is_edit)| *is_edit)
    }

    fn rollback_failed<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
        &mut self,
        runtime: &Arc<Mutex<MuxRuntime<T, C, B>>>,
        config_sync: &mut ConfigSyncState,
        pty_refresh_queued: &mut bool,
        bootstrapped_initial_pty: &mut bool,
        is_edit: bool,
        err_msg: &str,
    ) {
        if is_edit {
            // Reconcile from the owner on the next tick. Never retry a failed edit
            // automatically or invoke its older definition.
            config_sync
                .pending_entries
                .remove("mux.default_session_preset");
            *pty_refresh_queued = true;
            self.loaded = false;
            self.queue.clear();
            let dropped = std::mem::take(&mut self.deferred_creates);
            if !dropped.is_empty() {
                *bootstrapped_initial_pty = true;
                if let Ok(mut guard) = runtime.lock() {
                    for action in dropped {
                        if let PtyShellAction::CreateSession { session_id, .. } = action {
                            guard.shell_mut().left_rail_mut().delete_session(&session_id);
                        }
                    }
                }
            }
        } else {
            self.loaded = true;
        }
        if let Ok(mut guard) = runtime.lock() {
            guard.shell_mut().report_preset_error(err_msg);
        }
    }
}

fn set_caffeine<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
    socket: &Path,
    runtime: &Arc<Mutex<MuxRuntime<T, C, B>>>,
    args: Option<&Map<String, Value>>,
) -> Result<Map<String, Value>, (ErrorCode, String)> {
    let mode: Mode = args
        .filter(|a| a.len() == 1)
        .and_then(|a| a.get("mode"))
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .ok_or_else(|| {
            (
                ErrorCode::InvalidParams,
                "Choose Always, AC only, Battery only or Off".into(),
            )
        })?;
    let entry = ConfigSetEntry {
        key: CAFFEINE.into(),
        value: json!(mode),
        extra: Map::new(),
    };
    write_owod_global_config(socket, "mux-caffeine", vec![entry]).map_err(|err| {
        (
            ErrorCode::InternalError,
            format!("Cannot save Caffeine. {err}. Check OwO Control and retry."),
        )
    })?;
    let mut guard = runtime
        .lock()
        .map_err(|_| (ErrorCode::InternalError, "Mux unavailable".to_owned()))?;
    guard.caffeine.mode = mode;
    guard.refresh_caffeine();
    Ok(Map::from_iter([(
        "caffeine".into(),
        guard.caffeine.status(),
    )]))
}

fn handle_mux_service_call<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
    runtime: &Arc<Mutex<MuxRuntime<T, C, B>>>,
    action: &str,
    arguments: Option<&Map<String, Value>>,
    deadline_unix_ms: Option<u64>,
) -> Result<Map<String, Value>, (ErrorCode, String)> {
    let _metric = owo_ctl::metrics::span("mux", "mux.service_call").with_field("action", action);
    let mut guard = runtime.lock().map_err(|_| {
        (
            ErrorCode::InternalError,
            "mux runtime lock poisoned".to_owned(),
        )
    })?;
    match action {
        "status" => Ok(guard.status()),
        "screensaver_start" | "screensaver_stop" | "screensaver_status" => {
            if arguments.is_some_and(|a| !a.is_empty()) {
                return Err((
                    ErrorCode::InvalidParams,
                    format!("mux.{action} takes no arguments"),
                ));
            }
            guard.screensaver_rpc_count = guard.screensaver_rpc_count.saturating_add(1);
            let status = match action {
                "screensaver_start" => guard.start_screensaver(ScreensaverTrigger::Manual),
                "screensaver_stop" => guard.stop_screensaver(ScreensaverStopReason::Manual),
                _ => guard.screensaver_status(),
            };
            Ok(Map::from_iter([("screensaver".into(), status)]))
        }
        "selection" | "paste" => {
            let invalid = || {
                (
                    ErrorCode::InvalidParams,
                    "Expected session and, for paste, text".to_owned(),
                )
            };
            let paste = action == "paste";
            let args = arguments
                .filter(|a| a.len() == 1 + usize::from(paste))
                .ok_or_else(invalid)?;
            let session = args
                .get("session")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(invalid)?;
            let shell = guard.shell_mut();
            if !shell.terminal_text_target(session) {
                return Err((
                    ErrorCode::InvalidParams,
                    "terminal focus changed".to_owned(),
                ));
            }
            if paste {
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid)?;
                let result = shell.paste_clipboard(text).map_err(render_err_to_wire)?;
                Ok(Map::from_iter([("action".into(), Value::String(result))]))
            } else {
                Ok(Map::from_iter([(
                    "text".into(),
                    json!(shell.copy_selection()),
                )]))
            }
        }
        "open_link" => {
            let invalid = || {
                (
                    ErrorCode::InvalidParams,
                    "expected a visible terminal link at row and column".to_owned(),
                )
            };
            let args = arguments.ok_or_else(invalid)?;
            let index = |key| {
                args.get(key)
                    .and_then(Value::as_u64)
                    .and_then(|i| u16::try_from(i).ok())
                    .ok_or_else(invalid)
            };
            let link = guard
                .shell
                .link_at(index("row")?, index("column")?)
                .ok_or_else(invalid)?;
            if args.get("session").is_some_and(|v| v != &link.session)
                || args.get("expected").is_some_and(|v| v != &link.text)
            {
                return Err((ErrorCode::Conflict, "terminal link changed".into()));
            }
            let target = guard.shell.resolve_link(&link.text).ok_or_else(|| {
                (
                    ErrorCode::Unavailable,
                    "local target unavailable or unsupported".into(),
                )
            })?;
            let (_, open) = guard.links.as_ref().ok_or_else(|| {
                (
                    ErrorCode::Unavailable,
                    "requires an interactive Mux window".into(),
                )
            })?;
            let open = Arc::clone(open);
            drop(guard);
            open(&target).map_err(|e| {
                let code = if e.kind() == io::ErrorKind::TimedOut {
                    ErrorCode::Timeout
                } else {
                    ErrorCode::Unavailable
                };
                (code, e.to_string())
            })?;
            Ok(Map::from_iter([("opened".into(), Value::Bool(true))]))
        }
        "capture" => {
            let args_val =
                arguments.map_or_else(|| Value::Object(Map::new()), |m| Value::Object(m.clone()));
            let req: CaptureRequest = serde_json::from_value(args_val).map_err(|e| {
                (
                    ErrorCode::InvalidParams,
                    format!("invalid mux.capture params: {e}"),
                )
            })?;
            let cap = guard.capture(&req).map_err(render_err_to_wire)?;
            match serde_json::to_value(&cap) {
                Ok(Value::Object(m)) => Ok(m),
                Ok(_) => Err((
                    ErrorCode::InternalError,
                    "capture result not object".to_owned(),
                )),
                Err(e) => Err((ErrorCode::InternalError, e.to_string())),
            }
        }
        "inject" => {
            let args_val =
                arguments.map_or_else(|| Value::Object(Map::new()), |m| Value::Object(m.clone()));
            let batch: InjectBatchParams = serde_json::from_value(args_val).map_err(|e| {
                (
                    ErrorCode::InvalidParams,
                    format!("invalid mux.inject params: {e}"),
                )
            })?;
            let outcome = guard.inject(&batch).map_err(render_err_to_wire)?;
            let mut out = Map::new();
            out.insert(
                "dispatched_count".into(),
                Value::from(outcome.dispatched.len()),
            );
            out.insert("end_clock_ms".into(), Value::from(outcome.end_clock_ms));
            out.insert("settings_open".into(), Value::Bool(outcome.settings_open));
            out.insert(
                "command_palette_open".into(),
                Value::Bool(outcome.command_palette_open),
            );
            out.insert(
                "helper_modal_open".into(),
                Value::Bool(outcome.helper_modal_open),
            );
            out.insert(
                "session_picker_open".into(),
                Value::Bool(outcome.session_picker_open),
            );
            out.insert(
                "buddy_picker_open".into(),
                Value::Bool(outcome.buddy_picker_open),
            );
            out.insert(
                "ticket_modal_open".into(),
                Value::Bool(outcome.ticket_modal_open),
            );
            Ok(out)
        }
        "prompt_jump" => {
            if deadline_unix_ms.is_some_and(|deadline| current_unix_ms() >= deadline) {
                return Err((ErrorCode::Timeout, "Prompt jump expired".into()));
            }
            let invalid = || {
                (
                    ErrorCode::InvalidParams,
                    "Expected direction ('prev' or 'next') and optional session".to_owned(),
                )
            };
            let args = arguments.ok_or_else(invalid)?;
            if args
                .keys()
                .any(|k| !matches!(k.as_str(), "direction" | "session"))
            {
                return Err(invalid());
            }
            let dir_str = args
                .get("direction")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            let direction = crate::terminal_vt::PromptJumpDirection::parse(dir_str)
                .ok_or_else(invalid)?;
            let shell = guard.shell_mut();
            validate_terminal_action_target(shell, args.get("session"), &invalid)?;
            let res = shell.prompt_jump(direction);
            let mut out = Map::new();
            out.insert("jumped".into(), Value::Bool(res.jumped));
            out.insert("scroll_offset".into(), json!(res.scroll_offset));
            if let Some(row) = res.prompt_row {
                out.insert("prompt_row".into(), json!(row));
            }
            Ok(out)
        }
        "select_output" => {
            if deadline_unix_ms.is_some_and(|deadline| current_unix_ms() >= deadline) {
                return Err((ErrorCode::Timeout, "Output selection expired".into()));
            }
            let invalid = || {
                (
                    ErrorCode::InvalidParams,
                    "Expected optional row (non-negative integer) and optional session".to_owned(),
                )
            };
            let empty = Map::new();
            let args = arguments.unwrap_or(&empty);
            if args
                .keys()
                .any(|k| !matches!(k.as_str(), "row" | "session"))
            {
                return Err(invalid());
            }
            let vis_row = match args.get("row") {
                None => None,
                Some(val) => {
                    let raw = val.as_u64().ok_or_else(invalid)?;
                    let row = usize::try_from(raw).map_err(|_| invalid())?;
                    Some(row)
                }
            };
            let shell = guard.shell_mut();
            validate_terminal_action_target(shell, args.get("session"), &invalid)?;
            if let Some(row) = vis_row {
                if row >= usize::from(shell.terminal().screen().rows()) {
                    return Err((
                        ErrorCode::InvalidParams,
                        "row out of viewport bounds".to_owned(),
                    ));
                }
            }
            let text = shell.select_command_output(vis_row);
            let mut out = Map::new();
            out.insert("selected".into(), Value::Bool(text.is_some()));
            if let Some(text) = text {
                let (capped, truncated) = cap_rpc_text(text, MAX_SELECT_OUTPUT_RPC_JSON_BYTES);
                out.insert("text".into(), Value::String(capped));
                if truncated {
                    out.insert("truncated".into(), Value::Bool(true));
                }
            }
            Ok(out)
        }
        "session_next" | "session_prev" | "session_select" => {
            // Check the broker deadline after obtaining the UI lock. A switch
            // that timed out behind a frame must not run when rendering resumes.
            if deadline_unix_ms.is_some_and(|deadline| current_unix_ms() >= deadline) {
                return Err((ErrorCode::Timeout, "Session switch expired".into()));
            }
            let before = guard.shell.left_rail().active_session_id().to_owned();
            let (operation, active_id) = match action {
                "session_select" => {
                    let id = arguments
                        .filter(|a| a.len() == 1)
                        .and_then(|a| a.get("session_id"))
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .ok_or_else(|| (ErrorCode::InvalidParams, "Expected session_id".into()))?;
                    if !guard.shell.select_session(id) {
                        return Err((ErrorCode::InvalidParams, "Unknown Mux session".into()));
                    }
                    let _ = guard.sync_active_session_scope();
                    let _ = guard.sync_live_session_statuses(0);
                    ("session_select", Some(id.to_owned()))
                }
                "session_prev" => ("session_prev", guard.cycle_session(-1)),
                _ => ("session_next", guard.cycle_session(1)),
            };
            if active_id.as_ref().is_some_and(|sid| sid != &before) {
                guard.selection_revision = guard.selection_revision.saturating_add(1);
                guard.last_selection_action = Some(operation);
            }
            let mut out = Map::new();
            out.insert("ok".into(), Value::Bool(true));
            out.insert(
                "active_session_id".into(),
                active_id.map_or(Value::Null, Value::String),
            );
            Ok(out)
        }
        other => Err((
            ErrorCode::MethodNotFound,
            format!("unknown mux action '{other}'"),
        )),
    }
}

/// Maximum JSON-encoded byte budget for `mux.select_output` RPC `text` replies (`192 KiB`),
/// leaving ample headroom below `MAX_FRAME_BYTES` (`256 KiB`) so oversized output blocks never
/// disconnect `owo-mux` from `owod` while keeping full selection intact locally for `Cmd+C`.
const MAX_SELECT_OUTPUT_RPC_JSON_BYTES: usize = 192 * 1024;

fn validate_terminal_action_target(
    shell: &BoringShell,
    session_val: Option<&Value>,
    invalid: &impl Fn() -> (ErrorCode, String),
) -> Result<(), (ErrorCode, String)> {
    if let Some(val) = session_val {
        let session = val.as_str().filter(|s| !s.is_empty()).ok_or_else(invalid)?;
        if !shell.terminal_text_target(session) {
            return Err((
                ErrorCode::InvalidParams,
                "terminal focus changed".to_owned(),
            ));
        }
    } else if !shell.terminal_viewport_focused() {
        return Err((
            ErrorCode::InvalidParams,
            "terminal viewport not focused".to_owned(),
        ));
    }
    Ok(())
}

fn cap_rpc_text(text: String, max_json_bytes: usize) -> (String, bool) {
    let json_len = |s: &str| serde_json::to_string(s).map_or(usize::MAX, |j| j.len());
    if json_len(&text) <= max_json_bytes {
        return (text, false);
    }
    // Binary-search the longest UTF-8 prefix whose JSON encoding fits within `max_json_bytes`.
    let mut lo = 0usize;
    let mut hi = text.len().min(max_json_bytes);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let mut boundary = mid;
        while boundary > lo && !text.is_char_boundary(boundary) {
            boundary -= 1;
        }
        if boundary == lo {
            boundary = mid;
            while boundary < hi && !text.is_char_boundary(boundary) {
                boundary += 1;
            }
            if !text.is_char_boundary(boundary) {
                break;
            }
        }
        if json_len(&text[..boundary]) <= max_json_bytes {
            lo = boundary;
        } else {
            hi = boundary.saturating_sub(1);
        }
    }
    (text[..lo].to_owned(), true)
}

fn render_err_to_wire(err: RenderError) -> (ErrorCode, String) {
    match err {
        RenderError::Ctl(ctl) => (ctl.error_code(), ctl.to_string()),
        RenderError::PathRejected(msg) => (ErrorCode::InvalidParams, msg),
        RenderError::InvalidDimensions {
            width,
            height,
            scale,
        } => (
            ErrorCode::InvalidParams,
            format!("invalid dimensions {width}x{height}@{scale}"),
        ),
        other => (ErrorCode::InternalError, other.to_string()),
    }
}

fn is_workspace_uri(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|raw| raw.contains(':') && !raw.starts_with('/'))
}

fn paths_same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_queue::MockAudioBackend;
    use crate::clock::ManualClock;
    use crate::raster::DEFAULT_TERMINAL_FONT_FAMILY;
    use crate::render_target::MetalOffscreenTarget;
    use serde_json::json;

    #[test]
    fn workspace_replies_are_scoped_and_stale_cache_keeps_timestamp(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let cwd = std::env::current_dir()?;
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(1_000),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            false,
            Some(cwd.clone()),
        )?;
        let sid = rt.shell().left_rail().active_session_id().to_owned();
        let response = json!({"tickets":[{"number":1,"title":"Cached"}],
            "updated_unix_ms":12, "stale":true});
        let path = cwd.to_str().ok_or("test directory")?;
        rt.apply_workspace_status("other".to_owned(), path, response.as_object());
        rt.apply_workspace_status(sid.clone(), "/other", response.as_object());
        assert!(rt.shell().right_panel().tickets.is_empty());
        rt.apply_workspace_status(sid.clone(), path, response.as_object());
        rt.apply_workspace_status(sid, path, None);
        let panel = rt.shell().right_panel();
        assert_eq!(panel.tickets_updated_unix_ms, Some(12));
        assert_eq!(panel.tickets.len(), 1);
        assert!(panel.tickets_updated_label().contains("Cached"));
        Ok(())
    }

    #[test]
    fn wired_slot_bridge_returns_none_in_boring_and_respects_pack_rev_and_layout_invariance(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let target = MetalOffscreenTarget::new()?;
        let mut rt = MuxRuntime::new(
            ManualClock::new(1_000),
            target,
            MockAudioBackend::new(),
            true,
        )?;

        assert_eq!(rt.display_mode(), DisplayMode::Boring);
        assert!(rt.is_audio_disposed());

        let (boring_scene, boring_rects) =
            rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert!(
            !boring_scene
                .quads
                .iter()
                .any(|q| q.kind == "shm_quad" || q.kind == "habitat_ambient"),
            "Boring boot must render 0 Fun slot quads"
        );
        assert!(
            !boring_scene.sprites.iter().any(|s| {
                (s.tex_w == 64 && s.tex_h == 64)
                    || s.id.contains("buddy")
                    || s.id.starts_with("hab_")
                    || s.z_layer == crate::render_target::Z_BACKDROP
                    || s.z_layer == crate::render_target::Z_CHROME_ORNAMENT
                    || s.z_layer == crate::render_target::Z_MODAL_ORNAMENT
            }),
            "Boring boot must emit 0 buddy, habitat, backdrop, or ornament sprites"
        );
        assert!(
            !boring_scene.quads.iter().any(|q| {
                q.z_layer == crate::render_target::Z_BACKDROP
                    || q.z_layer == crate::render_target::Z_CHROME_ORNAMENT
                    || q.z_layer == crate::render_target::Z_MODAL_ORNAMENT
            }) && boring_scene.glows.is_empty(),
            "Boring boot must emit 0 backdrop/ornament quads and 0 glows"
        );

        let _ = crate::pack_loader::load_biome_pack_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/deep-ocean"),
            rt.shell_mut().palette_registry_mut(),
        )?;
        let _ = rt.apply_config_map(
            json!({ "display.mode": "fun", "display.biome": "deep-ocean", "display.audio": true })
                .as_object()
                .ok_or("obj")?,
        )?;
        assert_eq!(rt.display_mode(), DisplayMode::Fun);

        let (fun_scene, fun_rects) =
            rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert_eq!(boring_rects, fun_rects, "§3.4 layout invariance must hold");
        assert!(
            fun_scene.quads.iter().any(|q| q.kind == "habitat_ambient"),
            "Fun mode must render SlotCanvas ambient descriptor inside HabitatStrip"
        );
        assert!(
            !fun_scene
                .sprites
                .iter()
                .any(|s| s.tex_w == 64 && s.tex_h == 64),
            "default Boring build without runtime packs must emit 0 embedded buddy sprites"
        );

        rt.notify_pack_rev(3);
        let _ = rt.apply_config_map(
            json!({ "display.mode": "boring" })
                .as_object()
                .ok_or("obj")?,
        )?;
        assert!(rt.is_audio_disposed());
        Ok(())
    }

    #[test]
    fn buddy_sprite_sheet_cache_skips_redundant_loads_and_reloads_on_key_change(
    ) -> Result<(), Box<dyn std::error::Error>> {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let unique = format!(
            "owo-mux-102-buddy-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let _guard = TempDirGuard(root.clone());

        let buddy_dir = root
            .join("buddy")
            .join("global")
            .join("buddies")
            .join("owo_bot");
        std::fs::create_dir_all(&buddy_dir)?;
        let spec_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("spec")
            .join("buddies");
        let pincer_png = spec_dir.join("pincer").join("sheet.png");
        let owo_bot_png = spec_dir.join("owo_bot").join("sheet.png");
        let sheet_path = buddy_dir.join("sheet.png");
        let pincer_dir = root
            .join("buddy")
            .join("global")
            .join("buddies")
            .join("pincer");
        std::fs::create_dir_all(&pincer_dir)?;
        std::fs::copy(&pincer_png, pincer_dir.join("sheet.png"))?;
        std::fs::copy(&pincer_png, &sheet_path)?;

        let expected_pincer = load_buddy_sprite_sheet(Some(&root), "pincer", 1)?;
        let (ow, oh, orgba) = crate::atlas_cache::decode_png_rgba(&std::fs::read(&owo_bot_png)?)?;
        let expected_owo_bot =
            crate::atlas_cache::AtlasSpriteSheet::new_grid("owo_bot", 2, ow, oh, 8, 4, orgba)?;
        assert_ne!(
            expected_pincer.extract_frame_rgba(0),
            expected_owo_bot.extract_frame_rgba(0)
        );

        let target = MetalOffscreenTarget::new()?;
        let mut rt = MuxRuntime::new(
            ManualClock::new(1_000),
            target,
            MockAudioBackend::new(),
            true,
        )?
        .with_owo_home(root);

        let _ = rt.apply_config_map(
            json!({ "display.mode": "fun" })
                .as_object()
                .ok_or("fun cfg")?,
        )?;
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        let first = rt.shell().buddy_sheet().ok_or("expected loaded sheet")?;
        assert_eq!(first.pack_rev(), 1);
        assert_eq!(
            first.extract_frame_rgba(0),
            expected_pincer.extract_frame_rgba(0),
            "initial Fun build_scene must load disk override sheet"
        );

        // Overwrite sheet.png on disk without changing (buddy_id, pack_rev): repeated frames
        // must hit the cache and NOT re-read or re-decode from disk.
        std::fs::copy(&owo_bot_png, &sheet_path)?;
        for _ in 0..5 {
            let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        }
        let cached = rt.shell().buddy_sheet().ok_or("expected cached sheet")?;
        assert_eq!(
            cached.extract_frame_rgba(0),
            expected_pincer.extract_frame_rgba(0),
            "repeated build_scene with unchanged (buddy_id, pack_rev) must not reload disk PNG"
        );

        // Changing pack_rev must invalidate the cache and load the updated sheet from disk.
        rt.notify_pack_rev(2);
        let reloaded_rev = rt.shell().buddy_sheet().ok_or("expected reloaded sheet")?;
        assert_eq!(reloaded_rev.pack_rev(), 2);
        assert_eq!(
            reloaded_rev.extract_frame_rgba(0),
            expected_owo_bot.extract_frame_rgba(0),
            "pack_rev change must reload buddy sheet"
        );

        // Changing buddy_id via buddy.ambient state delta must reload for the new buddy.
        let ambient = json!({ "buddy_id": "pincer", "pack_rev": 2 });
        rt.apply_state_delta(Some("buddy"), "buddy.ambient", false, ambient.as_object());
        let reloaded_buddy = rt.shell().buddy_sheet().ok_or("expected pincer sheet")?;
        assert_eq!(reloaded_buddy.key(), "pincer");
        assert_eq!(
            reloaded_buddy.extract_frame_rgba(0),
            expected_pincer.extract_frame_rgba(0)
        );

        // Switching to Boring clears the sheet; switching back to Fun reloads it.
        let _ = rt.apply_config_map(
            json!({ "display.mode": "boring" })
                .as_object()
                .ok_or("boring cfg")?,
        )?;
        assert!(rt.shell().buddy_sheet().is_none());
        let _ = rt.apply_config_map(
            json!({ "display.mode": "fun" })
                .as_object()
                .ok_or("fun cfg 2")?,
        )?;
        assert!(rt.shell().buddy_sheet().is_some());
        Ok(())
    }

    #[test]
    fn config_sync_coalesces_diffs_and_suppresses_self_echo(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut sync = ConfigSyncState::new();
        let base_display = PersistedDisplayState {
            mode: "boring".into(),
            palette: "slate-dark".into(),
            biome: "ancient-temple".into(),
            audio: false,
            reduce_motion: false,
            mux_buddy_gear: true,
            mux_left_option_as_alt: false,
            mux_right_option_as_alt: false,
            mux_font_family: DEFAULT_TERMINAL_FONT_FAMILY.to_owned(),
            mux_font_size_tenths: 130,
            buddy_roaming: true,
            buddy_enabled: true,
            buddy_brain: "code".into(),
            helper_agent: "auto".into(),
        };
        let t0 = Instant::now();
        sync.arm_display_baseline(base_display.clone());

        // Identical state produces zero pending writes.
        sync.observe(base_display.clone(), None, t0);
        assert!(sync.pending_entries.is_empty());

        // Rapid biome edits coalesce to the latest biome value without touching unchanged keys.
        let mut d1 = base_display.clone();
        d1.biome = "space".into();
        sync.observe(d1, None, t0 + Duration::from_millis(10));

        let mut d2 = base_display;
        d2.biome = "sakura-shrine".into();
        d2.reduce_motion = true;
        sync.observe(d2.clone(), None, t0 + Duration::from_millis(20));

        assert_eq!(sync.pending_entries.len(), 2);
        assert_eq!(
            sync.pending_entries.get("display.biome"),
            Some(&json!("sakura-shrine"))
        );
        assert_eq!(
            sync.pending_entries.get("display.reduce_motion"),
            Some(&json!(true))
        );

        // Self-originated config.changed is suppressed; remote origin is accepted.
        let self_payload = json!({ "origin_client_id": sync.origin_client_id });
        assert!(sync.should_suppress_echo(self_payload.as_object()));
        let remote_payload = json!({ "origin_client_id": "owo-cli-other" });
        assert!(!sync.should_suppress_echo(remote_payload.as_object()));

        // Remote config apply drops overwritten keys from pending writes.
        let remote_cfg = json!({ "display.biome": "deep-ocean" });
        let ws = PersistedMuxWorkspace {
            version: 1,
            active_session_id: None,
            right_panel_open: true,
            right_panel_tab: "tickets".into(),
            folders: Vec::new(),
            sessions: Vec::new(),
            habitat_buddy_id: None,
            habitat_hat: None,
            habitat_accessory: None,
        };
        let mut d3 = d2;
        d3.biome = "deep-ocean".into();
        sync.on_remote_config_applied(remote_cfg.as_object().ok_or("obj")?, d3, ws);
        assert!(!sync.pending_entries.contains_key("display.biome"));
        assert_eq!(
            sync.pending_entries.get("display.reduce_motion"),
            Some(&json!(true))
        );
        Ok(())
    }

    #[test]
    fn config_sync_startup_seeding_respects_missing_and_overrides(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let t0 = Instant::now();
        let fun_display = PersistedDisplayState {
            mode: "fun".into(),
            palette: DEFAULT_BORING_PALETTE.into(),
            biome: DEFAULT_FUN_BIOME.into(),
            audio: false,
            reduce_motion: false,
            mux_buddy_gear: true,
            mux_left_option_as_alt: false,
            mux_right_option_as_alt: false,
            mux_font_family: DEFAULT_TERMINAL_FONT_FAMILY.to_owned(),
            mux_font_size_tenths: 130,
            buddy_roaming: true,
            buddy_enabled: true,
            buddy_brain: "code".into(),
            helper_agent: "auto".into(),
        };

        // 1. Empty startup config seeds mode, palette, and biome.
        let mut sync = ConfigSyncState::new();
        let empty = Map::new();
        sync.arm_display_baseline_and_seed(
            fun_display.clone(),
            Some(&empty),
            DisplayStartupOverrides::from_pre_startup(&fun_display),
            t0,
        );
        assert_eq!(sync.pending_entries.get("display.mode"), Some(&json!("fun")));
        assert_eq!(
            sync.pending_entries.get("display.biome"),
            Some(&json!(DEFAULT_FUN_BIOME))
        );
        assert_eq!(
            sync.pending_entries.get("display.palette"),
            Some(&json!(DEFAULT_BORING_PALETTE))
        );
        assert_eq!(sync.first_dirty_at, Some(t0));
        assert_eq!(sync.last_dirty_at, Some(t0));

        // 2. Complete matching startup config queues nothing.
        let mut sync_clean = ConfigSyncState::new();
        let full_cfg = json!({
            "display.mode": "fun",
            "display.biome": DEFAULT_FUN_BIOME,
            "display.palette": DEFAULT_BORING_PALETTE,
        });
        sync_clean.arm_display_baseline_and_seed(
            fun_display.clone(),
            full_cfg.as_object(),
            DisplayStartupOverrides::default(),
            t0,
        );
        assert!(sync_clean.pending_entries.is_empty());

        // 3. Explicit --fun override over stored boring queues only display.mode.
        let mut sync_override = ConfigSyncState::new();
        let stored_boring = json!({
            "display.mode": "boring",
            "display.biome": "sakura-shrine",
            "display.palette": "nord-clean",
        });
        let stored_map = stored_boring.as_object().ok_or("stored_boring obj")?;
        let overrides = DisplayStartupOverrides::from_pre_startup(&fun_display);
        let filtered = overrides.filter_startup_cfg(stored_map);
        assert!(!filtered.contains_key("display.mode"));
        assert_eq!(filtered.get("display.biome"), Some(&json!("sakura-shrine")));
        assert_eq!(filtered.get("display.palette"), Some(&json!("nord-clean")));
        let restored_with_fun = PersistedDisplayState {
            mode: "fun".into(),
            palette: "nord-clean".into(),
            biome: "sakura-shrine".into(),
            audio: false,
            reduce_motion: false,
            mux_buddy_gear: true,
            mux_left_option_as_alt: false,
            mux_right_option_as_alt: false,
            mux_font_family: DEFAULT_TERMINAL_FONT_FAMILY.to_owned(),
            mux_font_size_tenths: 130,
            buddy_roaming: true,
            buddy_enabled: true,
            buddy_brain: "code".into(),
            helper_agent: "auto".into(),
        };
        sync_override.arm_display_baseline_and_seed(
            restored_with_fun,
            Some(stored_map),
            overrides,
            t0,
        );
        assert_eq!(sync_override.pending_entries.len(), 1);
        assert_eq!(
            sync_override.pending_entries.get("display.mode"),
            Some(&json!("fun"))
        );

        // 4. Buddy-less fallback (no explicit override) never clobbers persisted fun mode.
        let mut sync_no_buddy = ConfigSyncState::new();
        let boring_fallback = PersistedDisplayState {
            mode: "boring".into(),
            palette: DEFAULT_BORING_PALETTE.into(),
            biome: DEFAULT_FUN_BIOME.into(),
            audio: false,
            reduce_motion: false,
            mux_buddy_gear: true,
            mux_left_option_as_alt: false,
            mux_right_option_as_alt: false,
            mux_font_family: DEFAULT_TERMINAL_FONT_FAMILY.to_owned(),
            mux_font_size_tenths: 130,
            buddy_roaming: true,
            buddy_enabled: true,
            buddy_brain: "code".into(),
            helper_agent: "auto".into(),
        };
        sync_no_buddy.arm_display_baseline_and_seed(
            boring_fallback,
            full_cfg.as_object(),
            DisplayStartupOverrides::default(),
            t0,
        );
        assert!(sync_no_buddy.pending_entries.is_empty());

        // 5. Partial startup config seeds only missing keys.
        let mut sync_partial = ConfigSyncState::new();
        let partial = json!({ "display.palette": "nord-clean" });
        let partial_display = PersistedDisplayState {
            mode: "boring".into(),
            palette: "nord-clean".into(),
            biome: DEFAULT_FUN_BIOME.into(),
            audio: false,
            reduce_motion: false,
            mux_buddy_gear: true,
            mux_left_option_as_alt: false,
            mux_right_option_as_alt: false,
            mux_font_family: DEFAULT_TERMINAL_FONT_FAMILY.to_owned(),
            mux_font_size_tenths: 130,
            buddy_roaming: true,
            buddy_enabled: true,
            buddy_brain: "code".into(),
            helper_agent: "auto".into(),
        };
        sync_partial.arm_display_baseline_and_seed(
            partial_display,
            partial.as_object(),
            DisplayStartupOverrides::default(),
            t0,
        );
        assert_eq!(sync_partial.pending_entries.len(), 2);
        assert_eq!(
            sync_partial.pending_entries.get("display.mode"),
            Some(&json!("boring"))
        );
        assert_eq!(
            sync_partial.pending_entries.get("display.biome"),
            Some(&json!(DEFAULT_FUN_BIOME))
        );
        assert!(!sync_partial.pending_entries.contains_key("display.palette"));

        // 6. Missing startup config object queues nothing.
        let mut sync_none = ConfigSyncState::new();
        sync_none.arm_display_baseline_and_seed(
            fun_display,
            None,
            DisplayStartupOverrides::default(),
            t0,
        );
        assert!(sync_none.pending_entries.is_empty());
        Ok(())
    }

    #[test]
    fn ticket_189_helper_agent_preference_and_path_priority(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            HelperAgentPreference::parse("auto"),
            HelperAgentPreference::Auto
        );
        assert_eq!(
            HelperAgentPreference::parse("buddy"),
            HelperAgentPreference::Force(HelperAgentKind::Buddy)
        );
        assert_eq!(
            HelperAgentPreference::parse("local_llm"),
            HelperAgentPreference::Force(HelperAgentKind::Buddy)
        );
        assert!(detect_helper_agent_in_path(
            HelperAgentPreference::Force(HelperAgentKind::Buddy),
            None
        )
        .is_none());
        assert_eq!(
            HelperAgentPreference::parse("AGY"),
            HelperAgentPreference::Force(HelperAgentKind::Agy)
        );
        assert_eq!(
            HelperAgentPreference::parse("claude"),
            HelperAgentPreference::Force(HelperAgentKind::Claude)
        );
        assert_eq!(
            HelperAgentPreference::parse("codex"),
            HelperAgentPreference::Force(HelperAgentKind::Codex)
        );
        assert_eq!(
            HelperAgentPreference::parse("off"),
            HelperAgentPreference::Off
        );

        let dir =
            std::env::temp_dir().join(format!("owo_mux_189_path_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;

        let write_bin = |name: &str, exec: bool| -> Result<PathBuf, Box<dyn std::error::Error>> {
            let p = dir.join(name);
            std::fs::write(&p, "#!/bin/sh\necho ok\n")?;
            #[cfg(unix)]
            {
                let mode = if exec { 0o755 } else { 0o644 };
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode))?;
            }
            Ok(p)
        };

        let path_os = dir.as_os_str();
        // Empty dir -> None.
        assert!(detect_helper_agent_in_path(HelperAgentPreference::Auto, Some(path_os)).is_none());

        // Non-executable file named `agy` is ignored; executable `codex` is picked.
        let _ = write_bin("agy", false)?;
        let codex_p = write_bin("codex", true)?;
        assert_eq!(
            detect_helper_agent_in_path(HelperAgentPreference::Auto, Some(path_os)),
            Some((HelperAgentKind::Codex, codex_p))
        );

        // Adding executable `claude` takes priority over `codex`.
        let claude_p = write_bin("claude", true)?;
        assert_eq!(
            detect_helper_agent_in_path(HelperAgentPreference::Auto, Some(path_os)),
            Some((HelperAgentKind::Claude, claude_p.clone()))
        );

        // Making `agy` executable puts it first in `Auto`, while `Force(Claude)` still selects `claude`.
        let agy_p = write_bin("agy", true)?;
        assert_eq!(
            detect_helper_agent_in_path(HelperAgentPreference::Auto, Some(path_os)),
            Some((HelperAgentKind::Agy, agy_p))
        );
        assert_eq!(
            detect_helper_agent_in_path(
                HelperAgentPreference::Force(HelperAgentKind::Claude),
                Some(path_os)
            ),
            Some((HelperAgentKind::Claude, claude_p))
        );
        assert!(detect_helper_agent_in_path(HelperAgentPreference::Off, Some(path_os)).is_none());

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn ticket_192_provider_ctx_pct_and_busy_signal_parsers() {
        // Direct percentage & left/remaining inversion across providers.
        assert_eq!(parse_ctx_pct_for_profile("agy", "42% ctx"), Some(42));
        assert_eq!(parse_ctx_pct_for_profile("agy", "ctx: 42%"), Some(42));
        assert_eq!(parse_ctx_pct_for_profile("agy", "ctx 42%"), Some(42));
        assert_eq!(parse_ctx_pct_for_profile("claude", "context: 42%"), Some(42));
        assert_eq!(parse_ctx_pct_for_profile("codex", "42% context"), Some(42));
        assert_eq!(parse_ctx_pct_for_profile("kimi", "42% of context"), Some(42));
        assert_eq!(
            parse_ctx_pct_for_profile("grok", "context window: 42%"),
            Some(42)
        );
        assert_eq!(parse_ctx_pct_for_profile("agy", "42% ctx left"), Some(58));
        assert_eq!(
            parse_ctx_pct_for_profile("agy", "context: 42% remaining"),
            Some(58)
        );
        assert_eq!(parse_ctx_pct_for_profile("agy", "42% left"), None);
        assert_eq!(parse_ctx_pct_for_profile("agy", "42% remaining"), None);
        assert_eq!(
            parse_ctx_pct_for_profile("claude", "Context left until auto-compact: 18%"),
            Some(82)
        );
        assert_eq!(
            parse_ctx_pct_for_profile("codex", "73% context left"),
            Some(27)
        );

        // Token ratios & ANSI stripping (require explicit ctx/context/token marker).
        assert_eq!(
            parse_ctx_pct_for_profile("agy", "ctx 120k/200k"),
            Some(60)
        );
        assert_eq!(parse_ctx_pct_for_profile("agy", "120k/200k"), None);
        assert_eq!(
            parse_ctx_pct_for_profile("claude", "84.5k / 200k tokens"),
            Some(42)
        );
        assert_eq!(
            parse_ctx_pct_for_profile("codex", "120,000/200,000 tokens"),
            Some(60)
        );
        assert_eq!(
            parse_ctx_pct_for_profile("agy", "45k/1M tokens"),
            Some(5)
        );
        assert_eq!(parse_ctx_pct_for_profile("agy", "120k/0k tokens"), None);
        assert_eq!(
            parse_ctx_pct_for_profile("agy", "\x1b[32mContext:\x1b[0m 42%"),
            Some(42)
        );

        // Pillar 6 truthfulness.
        assert_eq!(parse_ctx_pct_for_profile("shell", "ctx: 42%"), None);
        assert_eq!(parse_ctx_pct_for_profile("shell", "CPU 45% RAM 60%"), None);
        assert_eq!(parse_ctx_pct_for_profile("agy", "battery 42% left"), None);
        assert_eq!(parse_ctx_pct_for_profile("shell", "test result: ok. 10/10"), None);

        // Activity signal detection.
        assert_eq!(
            detect_busy_state_for_profile("agy", &["⠋ Thinking...", "> ", "42% ctx"]),
            AgentActivitySignal::Busy
        );
        assert_eq!(
            detect_busy_state_for_profile("agy", &["Done.", "> ", "42% ctx"]),
            AgentActivitySignal::IdlePrompt
        );
        assert_eq!(
            detect_busy_state_for_profile("shell", &["cargo test", "running 42 tests"]),
            AgentActivitySignal::Neutral
        );
    }

    #[test]
    fn ticket_148_ambient_payload_accepts_active_buddy_id_and_fallbacks(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let bridge = WiredHabitatSlotBridge::new();
        let payload = json!({ "active_buddy_id": "pincer", "pack_rev": 2 });
        let updated = bridge
            .update_from_ambient_payload(payload.as_object().ok_or("payload obj")?)?;
        assert_eq!(updated, Some(2));
        assert_eq!(bridge.active_buddy_id(), "pincer");
        assert_eq!(bridge.pack_rev(), 2);

        let fallback = json!({ "buddy_id": "moth", "pack_rev": 3 });
        let updated2 = bridge
            .update_from_ambient_payload(fallback.as_object().ok_or("fallback obj")?)?;
        assert_eq!(updated2, Some(3));
        assert_eq!(bridge.active_buddy_id(), "moth");
        Ok(())
    }

    #[test]
    fn ticket_148_buddy_prop_event_dispatches_service_call_and_projects_prop_states(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let action = BuddyShellAction::PropEvent {
            prop_id: "temple-brazier".to_owned(),
            event: "double_tap".to_owned(),
        };
        let (action_name, args) = encode_buddy_shell_action(&action);
        assert_eq!(action_name, "prop_event");
        assert_eq!(args.get("prop_id"), Some(&json!("temple-brazier")));
        assert_eq!(args.get("event"), Some(&json!("double_tap")));

        let mut wire = Vec::new();
        let mut next_req_id = 1u64;
        let mut pending = HashMap::new();
        request_buddy_shell_action(&mut wire, &mut next_req_id, &mut pending, 65_536, &action)?;
        let mut cursor = io::Cursor::new(wire);
        let frame = owo_ctl::read_frame(&mut cursor, 65_536)?;
        let (method, params) = match frame {
            owo_ctl::Envelope::Req { method, params, .. } => (method, params),
            other => return Err(format!("expected Req envelope, got {other:?}").into()),
        };
        assert_eq!(method, "service.call");
        assert_eq!(params.get("service_id"), Some(&json!("buddy")));
        assert_eq!(params.get("action"), Some(&json!("prop_event")));
        let wire_args = params
            .get("arguments")
            .and_then(Value::as_object)
            .ok_or("missing arguments")?;
        assert_eq!(wire_args.get("prop_id"), Some(&json!("temple-brazier")));
        assert_eq!(wire_args.get("event"), Some(&json!("double_tap")));

        // apply_config_map syncs mux.buddy_gear and buddy.roaming, and ConfigSyncState diffs them.
        let target = crate::raster::SceneRasterTarget::new()?;
        let mut rt = MuxRuntime::new_demo(
            crate::clock::ManualClock::new(1_000),
            target,
            crate::audio_queue::MockAudioBackend::new(),
            true,
        )?;
        assert!(rt.shell().mux_buddy_gear());
        assert!(rt.shell().buddy_roaming());
        let cfg = json!({
            "display.mode": "fun",
            "mux.buddy_gear": false,
            "buddy.roaming": false
        });
        let _ = rt.apply_config_map(cfg.as_object().ok_or("cfg obj")?)?;
        assert!(!rt.shell().mux_buddy_gear());
        assert!(!rt.shell().buddy_roaming());

        let mut sync = ConfigSyncState::new();
        let t0 = Instant::now();
        let base = rt.persisted_display_state();
        sync.arm_display_baseline(base.clone());
        let mut updated = base;
        updated.mux_buddy_gear = true;
        updated.buddy_roaming = true;
        sync.observe(updated, None, t0 + Duration::from_millis(10));
        assert_eq!(sync.pending_entries.get("mux.buddy_gear"), Some(&json!(true)));
        assert_eq!(sync.pending_entries.get("buddy.roaming"), Some(&json!(true)));

        // apply_state_delta projects buddy.ambient.prop_states into left_rail habitat prop state.
        let ambient = json!({
            "active_buddy_id": "pincer",
            "pack_rev": 2,
            "prop_states": [
                {
                    "prop_id": "temple-brazier",
                    "state": "flaring",
                    "animation": "flare",
                    "quip": "torchlight roars!",
                    "transitions": 1
                }
            ]
        });
        rt.apply_state_delta(Some("buddy"), "buddy.ambient", false, ambient.as_object());
        assert_eq!(rt.bridge().active_buddy_id(), "pincer");
        assert!(rt.shell().left_rail().habitat().left_prop.active);
        assert_eq!(
            rt.shell().left_rail().habitat().left_prop.state,
            "flaring"
        );
        Ok(())
    }

    #[test]
    fn ticket_205_build_helper_agent_argv_places_print_flag_immediately_before_prompt() {
        let prompt = "[OwO Helper Context]\nsummary\n\n[User Request]\nhi";

        let (agy_prog, agy_args) =
            build_helper_agent_argv(HelperAgentKind::Agy, prompt, None, Duration::from_secs(90));
        assert_eq!(agy_prog, "agy");
        assert_eq!(
            agy_args,
            vec![
                "--output-format",
                "text",
                "--effort",
                "low",
                "--print-timeout",
                "90s",
                "--print",
                prompt,
            ]
        );
        assert_eq!(
            agy_args.windows(2).find(|pair| pair[0] == "--print"),
            Some(["--print".to_owned(), prompt.to_owned()].as_slice())
        );

        let (agy_conv_prog, agy_conv_args) = build_helper_agent_argv(
            HelperAgentKind::Agy,
            prompt,
            Some("conv-42"),
            Duration::from_secs(45),
        );
        assert_eq!(agy_conv_prog, "agy");
        assert_eq!(
            agy_conv_args,
            vec![
                "--output-format",
                "text",
                "--effort",
                "low",
                "--print-timeout",
                "45s",
                "--conversation",
                "conv-42",
                "--print",
                prompt,
            ]
        );
        assert_eq!(
            agy_conv_args.windows(2).find(|pair| pair[0] == "--print"),
            Some(["--print".to_owned(), prompt.to_owned()].as_slice())
        );

        let (claude_prog, claude_args) = build_helper_agent_argv(
            HelperAgentKind::Claude,
            prompt,
            None,
            Duration::from_secs(90),
        );
        assert_eq!(claude_prog, "claude");
        assert_eq!(claude_args, vec!["--output-format", "text", "-p", prompt]);
        assert_eq!(
            claude_args.windows(2).find(|pair| pair[0] == "-p"),
            Some(["-p".to_owned(), prompt.to_owned()].as_slice())
        );
    }

    #[test]
    fn ticket_151_independent_buddy_enabled_and_audio_pack_playback()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp_home = std::env::temp_dir().join(format!(
            "owo_mux_ticket_151_{}_{}",
            std::process::id(),
            current_unix_ms()
        ));
        let audio_dst = tmp_home.join("buddy/global/audio/starter-temple");
        std::fs::create_dir_all(&audio_dst)?;
        let starter_audio = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../spec/packs/audio/starter-temple");
        for fname in ["audio.json", "ping.wav", "hum.ogg", "tones.json"] {
            std::fs::copy(starter_audio.join(fname), audio_dst.join(fname))?;
        }

        let target = crate::raster::SceneRasterTarget::new()?;
        let mut rt = MuxRuntime::new_demo(
            crate::clock::ManualClock::new(1_000),
            target,
            crate::audio_queue::MockAudioBackend::new(),
            true,
        )?
        .with_owo_home(tmp_home.clone());

        let _ = crate::pack_loader::load_biome_pack_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/ancient-temple"),
            rt.shell_mut().palette_registry_mut(),
        )?;
        let fun_cfg = json!({
            "display.mode": "fun",
            "display.biome": "ancient-temple",
            "display.audio": true,
            "buddy.enabled": true
        });
        let _ = rt.apply_config_map(fun_cfg.as_object().ok_or("fun_cfg obj")?)?;
        assert_eq!(rt.display_mode(), DisplayMode::Fun);
        assert!(rt.buddy_installed());
        assert!(rt.buddy_enabled());

        // Baseline buddy.* cues + loaded audio pack cues (WAV, Opus, tones.json) all play cleanly.
        let before_clips = rt.audio_engine().backend().enqueued_clips.len();
        for (cue, pack_id) in [
            ("buddy.care.pet", None),
            ("buddy.care.feed", None),
            ("buddy.care.play", None),
            ("buddy.care.nap", None),
            ("buddy.care.wake", None),
            ("buddy.alert", None),
            ("buddy.cheer", None),
            ("buddy.blip", None),
            ("buddy.ping", None),
            ("ping", Some("starter-temple")),
            ("hum", Some("starter-temple")),
            ("temple_chime", Some("starter-temple")),
        ] {
            let cmd = AudioCmd::PlayCue {
                cue_id: cue.to_owned(),
                gain: None,
                pack_id: pack_id.map(str::to_owned),
            };
            let Value::Object(payload) = serde_json::to_value(&cmd)? else {
                return Err("AudioCmd did not serialize to object".into());
            };
            let _ = rt.apply_event("buddy.audio.cmd", &payload);
        }
        assert_eq!(
            rt.audio_engine().backend().enqueued_clips.len(),
            before_clips + 12,
            "expected all 9 baseline buddy.* cues + 3 audio-pack cues to enqueue without CueNotFound"
        );

        // Attach SHM, then toggle buddy.enabled = false while keeping Fun mode + biome intact!
        let shm_dir = tmp_home.join("shm");
        std::fs::create_dir_all(&shm_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shm_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let (_shm_writer, shm_fd) = owo_ctl::ShmRegion::create_unlinked(&shm_dir, 4_096)?;
        rt.attach_shm_fd(&shm_fd)?;
        assert!(rt.bridge().is_shm_attached());

        let pause_cfg = json!({ "buddy.enabled": false });
        let _ = rt.apply_config_map(pause_cfg.as_object().ok_or("pause_cfg obj")?)?;
        assert!(!rt.buddy_enabled());
        assert!(rt.buddy_installed());
        assert_eq!(rt.display_mode(), DisplayMode::Fun);
        assert_eq!(rt.shell().fun_biome_id(), "ancient-temple");
        assert!(!rt.bridge().is_shm_attached());

        // Rendered Fun scene keeps biome stage/backdrop, hides buddy sprite & overlay, shows "owo-buddy: paused".
        let (paused_scene, paused_hits) = rt.shell_mut().build_scene(1440, 900, 1.0, 2_000)?;
        assert_eq!(paused_scene.display_mode, DisplayMode::Fun);
        assert!(paused_scene.quads.iter().any(|q| q.id == "habitat_stage"));
        assert!(!paused_scene.quads.iter().any(|q| q.id == "habitat_buddy_shadow"));
        assert!(!paused_scene.quads.iter().any(|q| q.id == "habitat_bubble"));
        assert!(!paused_scene
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite" || s.id == "buddy_ambient_sprite"));
        assert!(paused_scene
            .texts
            .iter()
            .any(|t| t.text.contains("owo-buddy: paused")));

        // Re-enabling buddy.enabled = true restores buddy actor & bubble in Fun mode with identical layout rects.
        let resume_cfg = json!({ "buddy.enabled": true });
        let _ = rt.apply_config_map(resume_cfg.as_object().ok_or("resume_cfg obj")?)?;
        assert!(rt.buddy_enabled());
        assert!(rt.buddy_installed());
        assert_eq!(rt.display_mode(), DisplayMode::Fun);
        let (resumed_scene, resumed_hits) = rt.shell_mut().build_scene(1440, 900, 1.0, 3_000)?;
        assert!(resumed_scene.quads.iter().any(|q| q.id == "habitat_buddy_shadow"));
        assert!(resumed_scene.quads.iter().any(|q| q.id == "habitat_bubble"));
        assert_eq!(paused_hits, resumed_hits);

        let _ = std::fs::remove_dir_all(&tmp_home);
        Ok(())
    }

    #[test]
    fn ticket_230_mux_ability_manifest_and_session_cycle_rpc(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let manifest = build_mux_ability_manifest();
        for expected in ["mux.session_next", "mux.session_prev"] {
            let spec = manifest
                .commands
                .iter()
                .find(|c| c.name == expected)
                .ok_or_else(|| format!("missing {expected} in AbilityManifest"))?;
            assert_eq!(spec.risk_tier, RiskTier::Write);
            assert!(!spec.idempotent);
        }

        let target = MetalOffscreenTarget::new()?;
        let rt = Arc::new(Mutex::new(MuxRuntime::new(
            ManualClock::new(5_000),
            target,
            MockAudioBackend::new(),
            true,
        )?));

        let session_ids: Vec<String> = {
            let guard = rt.lock().map_err(|_| "rt lock")?;
            guard
                .shell()
                .left_rail()
                .sessions()
                .iter()
                .map(|s| s.id.clone())
                .collect()
        };
        assert!(session_ids.len() >= 3);
        let initial_id = {
            let guard = rt.lock().map_err(|_| "rt lock")?;
            guard.shell().left_rail().active_session_id().to_owned()
        };
        let initial_idx = session_ids
            .iter()
            .position(|id| id == &initial_id)
            .ok_or("initial session missing")?;
        let next_id = &session_ids[(initial_idx + 1) % session_ids.len()];

        let next_res = handle_mux_service_call(&rt, "session_next", None, None)
            .map_err(|(code, msg)| format!("session_next failed: {code:?} {msg}"))?;
        assert_eq!(next_res.get("ok").and_then(Value::as_bool), Some(true));
        assert_eq!(
            next_res.get("active_session_id").and_then(Value::as_str),
            Some(next_id.as_str())
        );
        {
            let mut guard = rt.lock().map_err(|_| "rt lock")?;
            assert_eq!(guard.shell().left_rail().active_session_id(), next_id);
            assert_eq!(guard.shell().terminal().session_id(), next_id);
            assert!(
                guard.shell_mut().take_animation_dirty(),
                "session_next RPC must mark shell dirty so idle UI repaints immediately"
            );
        }

        let prev_res = handle_mux_service_call(&rt, "session_prev", None, None)
            .map_err(|(code, msg)| format!("session_prev failed: {code:?} {msg}"))?;
        assert_eq!(prev_res.get("ok").and_then(Value::as_bool), Some(true));
        assert_eq!(
            prev_res.get("active_session_id").and_then(Value::as_str),
            Some(initial_id.as_str())
        );
        {
            let guard = rt.lock().map_err(|_| "rt lock")?;
            assert_eq!(guard.shell().left_rail().active_session_id(), initial_id);
            assert_eq!(guard.shell().terminal().session_id(), initial_id);
        }

        Ok(())
    }

    #[test]
    fn ticket_242_cmd_n_flushes_with_runtime_clock_at_high_uptime_and_ptyd_bumps_detached_seq(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let high_uptime_ms = 700_000_000u64;
        let clock = ManualClock::new(high_uptime_ms);
        let target = MetalOffscreenTarget::new()?;
        let mut rt = MuxRuntime::new_live(
            clock.clone(),
            target,
            MockAudioBackend::new(),
            false,
            None,
        )?;

        // Hydrate a ptyd session_list with live local-1 + local-3 and detached (live=false) local-4.
        let mut ptyd_map = Map::new();
        ptyd_map.insert(
            "sessions".into(),
            json!([
                { "session": { "session_id": "local-1", "title": "work" }, "live": true },
                { "session": { "session_id": "local-3", "title": "other" }, "live": true },
                { "session": { "session_id": "local-4", "title": "detached" }, "live": false }
            ]),
        );
        assert!(rt.apply_live_ptyd_sessions(&ptyd_map));
        let before_count = rt.shell().left_rail().sessions().len();
        assert_eq!(before_count, 2);

        // Inject Cmd+N at high uptime (700_000_000 ms).
        let batch = owo_ctl::InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![owo_ctl::InjectEvent::KeyTap {
                key: "n".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Map::new(),
        };
        let _ = rt.inject(&batch)?;
        assert!(
            rt.shell().has_pending_chords(),
            "single Cmd+N tap must queue pending_cmd_n_deadline"
        );
        assert_eq!(rt.shell().left_rail().sessions().len(), before_count);

        // Polling with a small app-relative timestamp (like the old started_at.elapsed() bug) must NOT flush.
        assert!(!rt.shell_mut().poll_pending_chords(5_000));
        assert!(rt.shell().has_pending_chords());
        assert_eq!(rt.shell().left_rail().sessions().len(), before_count);

        // Advance the shared runtime clock past DOUBLE_TAP_WINDOW_MS and poll with rt.now_ms().
        let _ = clock.advance_ms(crate::headless::DOUBLE_TAP_WINDOW_MS);
        let now_ms = rt.now_ms();
        assert_eq!(
            now_ms,
            high_uptime_ms + crate::headless::DOUBLE_TAP_WINDOW_MS
        );
        assert!(
            rt.shell_mut().poll_pending_chords(now_ms),
            "poll_pending_chords(rt.now_ms()) must flush Cmd+N once DOUBLE_TAP_WINDOW_MS elapses"
        );
        assert!(!rt.shell().has_pending_chords());
        assert_eq!(rt.shell().left_rail().sessions().len(), before_count + 1);
        assert_eq!(
            rt.shell().left_rail().active_session_id(),
            "local-5",
            "new Cmd+N session must skip detached local-4 and allocate local-5"
        );

        Ok(())
    }

    #[test]
    fn session_preset_mux_refresh_recovers_after_invalid_edit() -> Result<(), Box<dyn std::error::Error>> {
        use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
        use owod::hub::{HubConfig, HubServer, MicrokernelHub};
        let root = std::env::temp_dir().join(format!("p250-{}", std::process::id()));
        let socket = root.join("owod.sock");
        let data = root.join("ptyd");
        let hub = root.join("hub");
        std::fs::create_dir_all(&hub)?;
        std::fs::create_dir_all(&data)?;
        let server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub))?)?;
        let mut client = connect_config_client(&socket, "preset-upgrade")?;
        let preset = json!({"id":"legacy","name":"Legacy","command":"/bin/sh"});
        let mut params = Map::new();
        params.insert("entries".into(), json!([{"key":"mux.session_presets","value":[preset]}]));
        client.call("config.set", params)?;
        let mut daemon = PtydDaemon::start(socket.clone(), PtydService::open(PtydConfig::in_dir(&data))?)?;
        let start = Instant::now();
        while !daemon.is_connected() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(daemon.is_connected(), "{:?}", daemon.last_error());
        let mut sync = ConfigSyncState::new();
        let imported = sync.sync_presets(&socket, true)?.ok_or("missing imported catalog")?;
        assert_eq!(imported[0].id, "legacy");
        let path = data.join("session-presets.json");
        std::fs::write(&path, b"not valid json")?;
        assert!(sync.sync_presets(&socket, true).is_err());
        std::fs::write(&path, b"[]")?;
        assert_eq!(sync.sync_presets(&socket, true)?, Some(Vec::new()));
        sync.preset_edits.push(json!({"op":"upsert","preset":preset}));
        assert_eq!(sync.sync_presets(&socket, false)?, Some(imported));
        daemon.stop();
        drop(server);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn ticket_245_session_presets_owod_config_roundtrip_and_cmd_n_execution(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let parent_dir = std::env::temp_dir().join(format!(
            "owo-245-rt-presets-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        std::fs::create_dir_all(&parent_dir)?;

        let clock = ManualClock::new(1_770_000_000_000);
        let target = MetalOffscreenTarget::new()?;
        let mut rt = MuxRuntime::new_live(
            clock.clone(),
            target,
            MockAudioBackend::new(),
            false,
            Some(parent_dir.clone()),
        )?;

        let preset = CustomSessionPreset {
            id: "agy-matt-pocock".into(),
            name: "Agy + Matt Pocock Skills".into(),
            agent_kind: "agy".into(),
            icon: None,
            workspace_mode: crate::session_presets::SessionWorkspaceMode::NewFolder {
                parent_dir: parent_dir.to_string_lossy().into_owned(),
                prefix: "agy-ws".into(),
            },
            setup_commands: vec!["mkdir -p .skills && echo ok > .skills/matt".into()],
            command: "agy".into(),
            args: vec!["--dangerously-skip-permissions".into()],
            auth_providers: Vec::new(),
        };

        // 1. Hydrate from owod config map (mux.session_presets + mux.default_session_preset).
        let cfg = json!({
            "mux.session_presets": [preset.clone()],
            "mux.default_session_preset": "agy-matt-pocock"
        });
        let _ = rt.apply_config_map(cfg.as_object().ok_or("cfg obj")?)?;
        assert_eq!(rt.shell().custom_session_presets(), std::slice::from_ref(&preset));
        assert_eq!(rt.shell().default_session_preset(), Some("agy-matt-pocock"));
        assert_eq!(
            rt.shell().settings().default_session_preset(),
            "agy-matt-pocock"
        );

        // 2. ConfigSyncState baseline & diff emission for preset updates.
        let mut sync = ConfigSyncState::new();
        let t0 = Instant::now();
        sync.arm_presets_baseline(rt.persisted_session_presets_state());
        sync.observe_presets(rt.persisted_session_presets_state(), t0);
        assert!(sync.pending_entries.is_empty());

        let mut second = preset.clone();
        second.id = "claude-review".into();
        second.name = "Claude Review".into();
        second.agent_kind = "claude".into();
        second.command = "claude".into();
        second.args = Vec::new();
        second.setup_commands = Vec::new();
        second.workspace_mode = crate::session_presets::SessionWorkspaceMode::Current;
        rt.shell_mut()
            .upsert_custom_session_preset(second, false, 1_770_000_000_100)?;
        sync.observe_presets(
            rt.persisted_session_presets_state(),
            t0 + Duration::from_millis(20),
        );
        assert!(!sync.pending_entries.contains_key("mux.session_presets"));
        assert_eq!(sync.preset_edits.len(), 1);
        assert_eq!(sync.preset_edits[0]["op"], "upsert");
        assert_eq!(sync.preset_edits[0]["preset"]["id"], "claude-review");
        assert!(!sync.pending_entries.contains_key("mux.default_session_preset"));

        // 3. Single-tap Cmd+N fires the default custom preset with NewFolder + setup + agy args.
        let _ = rt.shell_mut().take_pty_actions();
        let batch = owo_ctl::InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![owo_ctl::InjectEvent::KeyTap {
                key: "n".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Map::new(),
        };
        let _ = rt.inject(&batch)?;
        let _ = clock.advance_ms(crate::headless::DOUBLE_TAP_WINDOW_MS);
        let now_ms = rt.now_ms();
        assert!(rt.shell_mut().poll_pending_chords(now_ms));

        let actions = rt.shell_mut().take_pty_actions();
        assert!(matches!(actions.as_slice(), [PtyShellAction::CreateSession {
            preset_id: Some(id), title, agent: Some(agent), program: None, args, ..
        }] if id == "agy-matt-pocock" && title == "Agy + Matt Pocock Skills" && agent == "agy" && args.is_empty()));
        assert_eq!(std::fs::read_dir(&parent_dir)?.count(), 0);

        let _ = std::fs::remove_dir_all(&parent_dir);
        Ok(())
    }

    #[test]
    fn fun_request_survives_startup_before_buddy_connects() -> Result<(), Box<dyn std::error::Error>>
    {
        let target = crate::raster::SceneRasterTarget::new()?;
        let mut rt = MuxRuntime::new_demo(
            crate::clock::ManualClock::new(1_000),
            target,
            crate::audio_queue::MockAudioBackend::new(),
            false,
        )?;
        let cfg = json!({ "display.mode": "fun" });
        let _ = rt.apply_config_map(cfg.as_object().ok_or("cfg obj")?)?;

        // Renders Boring until owo-buddyd connects, but never writes Boring back over the request.
        assert_eq!(rt.display_mode(), DisplayMode::Boring);
        assert_eq!(rt.persisted_display_state().mode, "fun");

        let ambient = json!({ "buddy_enabled": true });
        rt.apply_state_delta(Some("buddy"), "buddy.ambient", false, ambient.as_object());
        assert_eq!(rt.display_mode(), DisplayMode::Fun);
        Ok(())
    }

    #[test]
    fn ticket_308_session_control_disconnects_when_hub_loop_ends_and_switch_returns_error(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use owod::hub::{HubConfig, HubServer, MicrokernelHub};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let root = std::env::temp_dir().join(format!("owo-308-unit-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let sock = root.join("owod.sock");
        let mut server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;

        let rt = Arc::new(Mutex::new(MuxRuntime::new_live(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            Some(root.clone()),
        )?));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let s = sock.clone();
            let r = Arc::clone(&rt);
            let st = Arc::clone(&stop);
            thread::spawn(move || run_owod_mux_loop(&s, r, st))
        };

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if rt.lock().is_ok_and(|g| g.is_session_control_connected()) {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        {
            let guard = rt.lock().map_err(|_| "rt lock")?;
            assert!(guard.is_session_control_connected());
            assert_eq!(guard.hub_connection_state(), HubConnectionState::Connected);
        }

        // Kill `owod` so the hub loop ends with `HubDisconnected`.
        server.stop();
        let exit = handle.join().map_err(|_| "hub loop panicked")??;
        assert_eq!(exit, MuxExitReason::HubDisconnected);

        {
            let mut guard = rt.lock().map_err(|_| "rt lock")?;
            assert!(
                !guard.is_session_control_connected(),
                "SessionControl must transition to Offline when hub loop ends"
            );
            assert_eq!(guard.hub_connection_state(), HubConnectionState::Reconnecting);
            assert_eq!(guard.hub_status_message(), Some(RECONNECTING_TO_OWO_MSG));
            let st = guard.status();
            assert_eq!(st.get("hub_connected"), Some(&Value::Bool(false)));
            assert_eq!(st.get("hub_state"), Some(&json!("reconnecting")));
            let err = guard
                .request_session_switch("other-session")
                .err()
                .ok_or("expected user-visible error when switching while disconnected")?;
            assert!(
                err.contains("Reconnecting to OwO"),
                "expected clear reconnecting error, got '{err}'"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn ticket_308_pending_rpc_timeout_sweep_unwedges_flags_and_surfaces_shm_error() {
        let now = Instant::now();
        let stale = now - Duration::from_secs(20);
        let fresh = now - Duration::from_secs(1);
        let mut pending = HashMap::new();
        for (id, kind, method, sent_at) in [
            (1, PendingMuxReq::LogSubscribe, "log.subscribe", stale),
            (3, PendingMuxReq::StreamOpenBuddyShm, "stream.open", stale),
            (5, PendingMuxReq::ServiceHealth, "service.health", stale),
            (
                7,
                PendingMuxReq::PtySessionList {
                    requested_active: "s-1".into(),
                },
                "service.call",
                stale,
            ),
            (9, PendingMuxReq::AuthList, "service.call", stale),
            (11, PendingMuxReq::BuddyAsk { request_id: 42 }, "service.call", stale),
            (13, PendingMuxReq::SpeakDictationList, "service.call", fresh),
        ] {
            pending.insert(
                id,
                InFlightMuxReq {
                    kind,
                    method: method.into(),
                    dst: "owod".into(),
                    sent_at,
                    req_bytes: 16,
                },
            );
        }
        let mut flags = BridgePendingFlags {
            log_sub_pending: true,
            shm_pending: true,
            health_pending: true,
            pty_list_pending: true,
            pty_bootstrap_pending: true,
            auth_pending: true,
            speak_pending: true,
            ..BridgePendingFlags::default()
        };
        let mut shm_backoff = ReconnectMachine::new(BackoffConfig::default(), 7);

        let sweep = sweep_expired_pending_reqs(
            &mut pending,
            &mut flags,
            &mut shm_backoff,
            now,
            PENDING_RPC_TIMEOUT,
        );
        assert_eq!(sweep.preset_sync, None);

        assert!(!flags.log_sub_pending);
        assert!(!flags.shm_pending);
        assert!(!flags.health_pending);
        assert!(!flags.pty_list_pending);
        assert!(!flags.pty_bootstrap_pending);
        assert!(!flags.auth_pending);
        assert!(flags.speak_pending, "fresh RPC must remain pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(sweep.buddy_asks, vec![42]);
        assert!(sweep.shm_timeout_err.is_some());
        assert_eq!(shm_backoff.attempt(), 1);
    }

    #[test]
    fn ticket_308_bridge_poll_preserves_ui_dirty_and_bytes_read_for_appkit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write as _;
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            None,
        )?;
        let (client, mut peer) = UnixStream::pair()?;
        let active_id = rt.shell().left_rail().active_session_id().to_owned();
        rt.attach_live_pty_for_session(&active_id, active_id.clone(), client)?;
        let _ = rt.poll_live_data();

        peer.write_all(b"hello from live pty\r\n")?;
        peer.flush()?;

        let bridge_bytes = rt.poll_active_terminal_from_bridge()?;
        assert!(bridge_bytes > 0);
        // AppKit tick MUST still observe both dirty state and non-zero bytes_read.
        assert!(
            rt.poll_live_data(),
            "poll_active_terminal_from_bridge must preserve pending dirty state for AppKit"
        );
        let appkit_bytes = rt.poll_active_terminal()?;
        assert!(
            appkit_bytes >= bridge_bytes,
            "AppKit poll_active_terminal must receive background-drained byte count instead of 0"
        );
        Ok(())
    }

    #[test]
    fn ticket_308_reattach_silent_replay_suppresses_queries_and_osc52(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write as _;
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            None,
        )?;
        let (client, mut peer) = UnixStream::pair()?;
        peer.set_nonblocking(true)?;
        // Historical scrollback containing DSR, DA1, OSC 11 query, and stale OSC 52 clipboard write.
        peer.write_all(b"REPLAY_VISIBLE_LINE\r\n\x1b[6n\x1b[c\x1b]11;?\x07\x1b]52;c;c3RhbGU=\x07")?;
        peer.flush()?;

        let active_id = rt.shell().left_rail().active_session_id().to_owned();
        rt.attach_live_pty_for_session(&active_id, active_id.clone(), client)?;
        let _ = rt.poll_active_terminal()?;

        let screen_text: String = rt
            .shell()
            .terminal()
            .screen()
            .visible_viewport_rows()
            .iter()
            .map(|row| row.iter().map(|c| c.ch).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen_text.contains("REPLAY_VISIBLE_LINE"),
            "expected replayed scrollback text on screen, got:\n{screen_text}"
        );
        assert_eq!(
            rt.shell_mut().take_pending_clipboard_copy(),
            None,
            "reattach replay must NOT apply stale OSC-52 clipboard writes"
        );
        let mut reply_buf = [0u8; 128];
        let err_or_len = peer.read(&mut reply_buf);
        assert!(
            matches!(err_or_len, Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "reattach replay must emit ZERO DSR/DA1/OSC-11 replies into live PTY, got {err_or_len:?}"
        );
        Ok(())
    }

    #[test]
    fn ticket_318_buddy_state_delta_only_resets_shm_backoff_on_offline_to_online_edge() {
        let mut buddy_seen = true;
        let mut buddy_online = true;
        let mut backoff = ReconnectMachine::new(BackoffConfig::default(), 99);
        let delay = backoff.on_failure();
        let mut retry_after = Some(Instant::now() + delay);
        assert_eq!(backoff.attempt(), 1);

        // Steady-state `buddy` state.delta while already online must preserve exponential backoff.
        on_buddy_state_delta(
            false,
            &mut buddy_seen,
            &mut buddy_online,
            &mut backoff,
            &mut retry_after,
        );
        assert_eq!(backoff.attempt(), 1);
        assert!(retry_after.is_some());

        // Buddy going offline (`removed: true`) clears `buddy_online`, then re-registering resets backoff.
        on_buddy_state_delta(
            true,
            &mut buddy_seen,
            &mut buddy_online,
            &mut backoff,
            &mut retry_after,
        );
        assert!(!buddy_online);
        on_buddy_state_delta(
            false,
            &mut buddy_seen,
            &mut buddy_online,
            &mut backoff,
            &mut retry_after,
        );
        assert!(buddy_online);
        assert_eq!(backoff.attempt(), 0);
        assert!(retry_after.is_none());
    }

    #[test]
    fn ticket_346_background_poll_preserves_dirty_across_build_scene_and_eof_detach(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write as _;
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            None,
        )?;
        let (client, mut peer) = UnixStream::pair()?;
        let active_id = rt.shell().left_rail().active_session_id().to_owned();
        rt.attach_live_pty_for_session(&active_id, active_id.clone(), client)?;
        let _ = rt.poll_live_data();

        // 1. Background poll drains bytes, then an interleaved headless `build_scene()` runs:
        // AppKit's `poll_live_data()` MUST STILL observe dirty state and `poll_active_terminal()`
        // MUST STILL receive the drained byte count.
        peer.write_all(b"background burst\r\n")?;
        peer.flush()?;
        let bridge_bytes = rt.poll_active_terminal_from_bridge()?;
        assert!(bridge_bytes > 0);
        let _ = rt.build_scene(1440, 900, 1.0)?;
        assert!(
            rt.poll_live_data(),
            "interleaved build_scene must NOT clear pending terminal dirty state for AppKit"
        );
        let appkit_bytes = rt.poll_active_terminal()?;
        assert!(
            appkit_bytes >= bridge_bytes,
            "AppKit poll_active_terminal must still observe background bytes"
        );
        let _ = rt.poll_live_data();

        // 2. Peer closes socket (EOF) while background loop polls: returns Ok(0) and detaches,
        // so AppKit's `poll_live_data()` MUST observe dirty state to paint the offline banner.
        drop(peer);
        let eof_bytes = rt.poll_active_terminal_from_bridge()?;
        assert_eq!(eof_bytes, 0);
        assert!(!rt.shell().terminal().is_attached());
        assert!(
            rt.poll_live_data(),
            "background EOF/detach must mark terminal dirty so offline banner repaints immediately"
        );

        // 3. Reattach with replay bytes + interleaved headless `build_scene()`:
        // AppKit's `poll_live_data()` MUST STILL observe dirty state to paint the replayed screen.
        let (client2, mut peer2) = UnixStream::pair()?;
        rt.attach_live_pty_for_session_with_replay(
            &active_id,
            active_id.clone(),
            client2,
            b"replayed-screen\r\n".to_vec(),
        )?;
        let _ = rt.build_scene(1440, 900, 1.0)?;
        assert!(
            rt.poll_live_data(),
            "interleaved build_scene must NOT clear attach/replay pending_terminal_dirty"
        );

        // 4. Error-after-background-drain: background poll drains bytes, then peer closes and
        // queued outbound write triggers BrokenPipe in poll_active_terminal() -> dirty preserved!
        peer2.write_all(b"final-bytes\r\n")?;
        peer2.flush()?;
        let bg2 = rt.poll_active_terminal_from_bridge()?;
        assert!(bg2 > 0);
        let _ = rt.poll_live_data();
        // Queue a DSR reply via feed_bytes and shut down the local write half so drain_readable
        // returns WouldBlock while flush_outbound errors on BrokenPipe.
        rt.shell_mut().terminal_mut().screen_mut().feed_bytes(b"\x1b[6n");
        let client_fd = rt
            .shell()
            .terminal()
            .attached_fd()
            .ok_or("expected attached PTY fd")?;
        // SAFETY: `client_fd` is owned by the live `UnixStream` inside `rt` for the duration of this call.
        let rc = unsafe { libc::shutdown(client_fd, libc::SHUT_WR) };
        assert_eq!(rc, 0, "libc::shutdown(SHUT_WR) failed");
        assert!(rt.poll_active_terminal().is_err());
        assert!(
            rt.poll_live_data(),
            "error in poll_active_terminal after background drain must preserve pending_terminal_dirty"
        );
        Ok(())
    }

    #[test]
    fn should_auto_prime_workspace_gates_git_stale_and_cooldown(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("owo-autoprime-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let git_repo = root.join("git-repo");
        let non_git = root.join("plain-dir");
        std::fs::create_dir_all(git_repo.join(".git"))?;
        std::fs::create_dir_all(&non_git)?;

        let unprimed: Map<String, Value> = serde_json::from_value(json!({
            "refreshing": false,
            "failed": false,
            "stale": true,
            "tickets": null
        }))?;
        let refreshing: Map<String, Value> = serde_json::from_value(json!({
            "refreshing": true,
            "failed": false,
            "stale": true
        }))?;
        let failed: Map<String, Value> = serde_json::from_value(json!({
            "refreshing": false,
            "failed": true,
            "stale": true
        }))?;
        let fresh: Map<String, Value> = serde_json::from_value(json!({
            "refreshing": false,
            "failed": false,
            "stale": false
        }))?;

        let now = Instant::now();
        let mut primed = HashMap::new();
        assert!(should_auto_prime_workspace(&unprimed, &git_repo, &primed, now));
        assert!(!should_auto_prime_workspace(&unprimed, &non_git, &primed, now));
        assert!(!should_auto_prime_workspace(&refreshing, &git_repo, &primed, now));
        assert!(!should_auto_prime_workspace(&failed, &git_repo, &primed, now));
        assert!(!should_auto_prime_workspace(&fresh, &git_repo, &primed, now));

        primed.insert(canonical_workspace_key(&git_repo), now);
        assert!(!should_auto_prime_workspace(&unprimed, &git_repo, &primed, now));
        assert!(should_auto_prime_workspace(
            &unprimed,
            &git_repo,
            &primed,
            now + WORKSPACE_AUTO_PRIME_COOLDOWN
        ));

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn sync_active_session_scope_resets_panel_state_after_unprimed_cwd_change(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("owo-scope-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir_home = root.join("home-dir");
        let dir_proj = root.join("my-project");
        std::fs::create_dir_all(&dir_home)?;
        std::fs::create_dir_all(&dir_proj)?;

        let mut rt = MuxRuntime::new_live(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            Some(dir_home.clone()),
        )?;
        let active_id = rt.shell().left_rail().active_session_id().to_owned();
        let _ = rt.sync_active_session_scope();
        rt.shell_mut().right_panel_mut().tickets_empty_reason =
            Some("Press ⌘R to refresh issues.".to_owned());
        rt.shell_mut().right_panel_mut().preview_artifact_idx = Some(0);

        // Even with zero cached tickets, changing CWD must trigger scope resync and clear stale panel state.
        rt.shell_mut()
            .apply_session_cwd(&active_id, &dir_proj.to_string_lossy());
        assert!(rt.sync_active_session_scope());
        assert_eq!(rt.active_right_panel_cwd, dir_proj);
        assert_eq!(rt.shell().right_panel().preview_artifact_idx, None);
        assert_eq!(
            rt.shell().right_panel().tickets_empty_reason.as_deref(),
            Some("No open issues")
        );
        assert!(!rt.sync_active_session_scope());

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn sync_skin_from_shell_dirty_guard_skips_redundant_rebuilds() -> Result<(), Box<dyn std::error::Error>> {
        let mut rt = MuxRuntime::new_demo(
            ManualClock::new(5_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            true,
        )?;
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        let initial_syncs = rt.skin_sync_count;
        assert_eq!(initial_syncs, 1, "initial build_scene must sync skin once");

        // Repeated frames, pointer moves, and keystrokes with unchanged skin inputs must NOT rebuild skin.
        let noop_batch = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                owo_ctl::InjectEvent::PointerMove { x: 420.0, y: 310.0 },
                owo_ctl::InjectEvent::Text { text: "a".into() },
            ],
            extra: Map::new(),
        };
        for _ in 0..5 {
            let _ = rt.inject(&noop_batch)?;
            let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        }
        assert_eq!(
            rt.skin_sync_count, initial_syncs,
            "unchanged (mode, palette_id, buddy_installed, buddy_enabled, reduce_motion) must early-return"
        );

        // Changing any tracked skin input must rebuild immediately.
        let now = rt.now_ms();
        rt.shell_mut().set_reduce_motion(true, now);
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert_eq!(rt.skin_sync_count, initial_syncs + 1);
        assert!(rt.pacer.reduce_motion());

        let _ = rt.shell_mut().set_display_mode(DisplayMode::Fun);
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert_eq!(rt.skin_sync_count, initial_syncs + 2);
        assert_eq!(rt.display_mode(), DisplayMode::Fun);

        // Unchanged again after mode switch -> early-returns.
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert_eq!(rt.skin_sync_count, initial_syncs + 2);

        rt.shell_mut().set_buddy_enabled(false);
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert_eq!(rt.skin_sync_count, initial_syncs + 3);

        Ok(())
    }

    #[test]
    fn coalesce_next_session_intent_merges_superseded_selects_and_keeps_relative_order() {
        use crate::shell::SessionIntent;
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(5);
        let t2 = t0 + Duration::from_millis(10);
        let t3 = t0 + Duration::from_millis(15);
        let mut q = VecDeque::from([
            (t0, SessionIntent::Select("a".into())),
            (t1, SessionIntent::Select("b".into())),
            (t2, SessionIntent::Select("c".into())),
            (t3, SessionIntent::Next),
            (t3, SessionIntent::Previous),
            (t3, SessionIntent::Select("d".into())),
        ]);

        let first = coalesce_next_session_intent(&mut q);
        assert!(matches!(first, Some((ts, SessionIntent::Select(ref id))) if ts == t2 && id == "c"));
        assert!(matches!(
            coalesce_next_session_intent(&mut q),
            Some((_, SessionIntent::Next))
        ));
        assert!(matches!(
            coalesce_next_session_intent(&mut q),
            Some((_, SessionIntent::Previous))
        ));
        assert!(matches!(
            coalesce_next_session_intent(&mut q),
            Some((_, SessionIntent::Select(ref id))) if id == "d"
        ));
        assert!(coalesce_next_session_intent(&mut q).is_none());
    }

    #[test]
    fn reconnectable_io_error_excludes_timeouts_and_remote_errors() {
        let reset = CtlError::Io {
            context: "read".into(),
            source: io::Error::new(io::ErrorKind::ConnectionReset, "reset"),
        };
        let pipe = CtlError::Io {
            context: "write".into(),
            source: io::Error::new(io::ErrorKind::BrokenPipe, "pipe"),
        };
        let timed_out = CtlError::Io {
            context: "read".into(),
            source: io::Error::new(io::ErrorKind::TimedOut, "timeout"),
        };
        let would_block = CtlError::Io {
            context: "read".into(),
            source: io::Error::new(io::ErrorKind::WouldBlock, "eagain"),
        };
        assert!(is_reconnectable_io_error(&reset));
        assert!(is_reconnectable_io_error(&pipe));
        assert!(!is_reconnectable_io_error(&timed_out));
        assert!(!is_reconnectable_io_error(&would_block));
        assert!(!is_reconnectable_io_error(&CtlError::Timeout("expired".into())));
        assert!(!is_reconnectable_io_error(&CtlError::Remote(
            owo_ctl::ErrorObject::new(ErrorCode::Timeout, "remote timeout")
        )));
        // Idempotent Select retries once on reconnectable I/O error; relative switches NEVER retry.
        assert!(should_retry_session_intent(0, true, &reset));
        assert!(should_retry_session_intent(0, true, &pipe));
        assert!(!should_retry_session_intent(1, true, &reset));
        assert!(!should_retry_session_intent(0, true, &timed_out));
        assert!(!should_retry_session_intent(0, false, &reset));
        assert!(!should_retry_session_intent(0, false, &pipe));
    }

    #[test]
    fn config_sync_holds_default_preset_and_skips_remote_superseded_on_async_err() {
        let mut sync = ConfigSyncState::new();
        let t0 = Instant::now();
        let base_display = PersistedDisplayState {
            mode: "boring".into(),
            palette: DEFAULT_BORING_PALETTE.into(),
            biome: DEFAULT_FUN_BIOME.into(),
            audio: false,
            reduce_motion: false,
            mux_buddy_gear: true,
            mux_left_option_as_alt: false,
            mux_right_option_as_alt: false,
            mux_font_family: "0xProto".into(),
            mux_font_size_tenths: 130,
            buddy_roaming: true,
            buddy_enabled: true,
            buddy_brain: "auto".into(),
            helper_agent: "auto".into(),
        };
        let ws = PersistedMuxWorkspace {
            version: 1,
            active_session_id: None,
            right_panel_open: true,
            right_panel_tab: "tickets".into(),
            folders: Vec::new(),
            sessions: Vec::new(),
            habitat_buddy_id: None,
            habitat_hat: None,
            habitat_accessory: None,
        };
        sync.arm_display_baseline(base_display.clone());
        sync.arm_workspace_baseline(ws.clone());
        sync.arm_presets_baseline(PersistedSessionPresetsState {
            default_session_preset: "shell".into(),
            session_presets: Vec::new(),
        });

        let mut next_display = base_display.clone();
        next_display.audio = true;
        sync.observe(next_display.clone(), Some(ws.clone()), t0);
        sync.observe_presets(
            PersistedSessionPresetsState {
                default_session_preset: "custom-a".into(),
                session_presets: Vec::new(),
            },
            t0,
        );

        let t_due = t0 + CONFIG_WRITE_DEBOUNCE;
        // While preset edit is in flight, mux.default_session_preset stays held back.
        let batch = sync.take_due_entries(t_due, true);
        assert_eq!(batch, Some(vec![("display.audio".to_owned(), json!(true))]));
        assert_eq!(
            sync.pending_entries.get("mux.default_session_preset"),
            Some(&json!("custom-a"))
        );

        // Remote config.changed updates display.audio while our batch is in flight.
        let mut remote_cfg = Map::new();
        remote_cfg.insert("display.audio".into(), json!(false));
        sync.on_remote_config_applied(&remote_cfg, base_display, ws);

        // In-flight write fails: display.audio was superseded by remote config and must NOT resurrect.
        sync.on_async_flush_result(
            Err((
                vec![("display.audio".to_owned(), json!(true))],
                "transient error".into(),
            )),
            t_due,
        );
        assert!(
            !sync.pending_entries.contains_key("display.audio"),
            "remote-superseded key must not resurrect after async write failure"
        );
    }

    #[test]
    fn pending_replay_bytes_on_session_switch_extracts_layer_a_ctx_immediately(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let clock = ManualClock::new(10_000);
        let mut rt = MuxRuntime::new_live(
            clock,
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            None,
        )?;
        let s1 = rt.shell().left_rail().active_session_id().to_owned();
        let s2 = rt
            .shell_mut()
            .left_rail_mut()
            .create_live_shell_session(None, "bg", "mbp", "bg-ws");
        let _ = rt.shell_mut().set_session_agent_profile(&s2, "agy");
        assert!(rt.shell_mut().left_rail_mut().select_session(&s1));

        let (c2, _p2) = UnixStream::pair()?;
        rt.attach_live_pty_for_session_with_replay(
            &s2,
            "pty-2".into(),
            c2,
            b"ctx: 68%\r\n".to_vec(),
        )?;
        // Replay is deferred until switching to s2.
        assert!(rt.pending_replay_bytes.contains_key(&s2));

        let _ = rt.inject(&InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![owo_ctl::InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some(format!("session_tile_{s2}")),
                meta: false,
            }],
            extra: Map::new(),
        })?;
        assert_eq!(
            rt.shell().telemetry().ctx_pct,
            Some(68),
            "switching to session with pending_replay_bytes must extract Layer A ctx_pct immediately"
        );
        Ok(())
    }

    #[test]
    fn duplicate_buddy_pack_index_skips_redundant_pack_reloads_and_reloads_on_rev_bump(
    ) -> Result<(), Box<dyn std::error::Error>> {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let unique = format!(
            "owo-mux-410-pack-dedup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&root)?;
        let _guard = TempDirGuard(root.clone());

        let mut rt = MuxRuntime::new(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
        )?
        .with_owo_home(root);
        let after_home = rt.runtime_pack_reload_count;
        assert_eq!(after_home, 1);

        // First buddy.ambient delta brings buddy online at pack_rev = 1 -> 1 reload.
        let ambient_rev1 = json!({ "active_buddy_id": "owo_bot", "pack_rev": 1 });
        rt.apply_state_delta(
            Some("buddy"),
            "buddy.ambient",
            false,
            ambient_rev1.as_object(),
        );
        let after_connect = rt.runtime_pack_reload_count;
        assert_eq!(after_connect, 2);

        // Repeated buddy.pack_index deltas and notify_pack_rev(1) with unchanged pack_rev = 1
        // MUST be zero-I/O no-ops (zero additional reload_runtime_packs calls).
        let pack_rev1 = json!({ "pack_rev": 1, "index_blake3": "abc" });
        for _ in 0..10 {
            rt.apply_state_delta(
                Some("buddy"),
                "buddy.pack_index",
                false,
                pack_rev1.as_object(),
            );
            rt.notify_pack_rev(1);
        }
        assert_eq!(
            rt.runtime_pack_reload_count, after_connect,
            "unchanged pack_rev must never trigger reload_runtime_packs"
        );

        // Genuine pack_rev bump (1 -> 2) triggers exactly one reload.
        let pack_rev2 = json!({ "pack_rev": 2, "index_blake3": "def" });
        rt.apply_state_delta(
            Some("buddy"),
            "buddy.pack_index",
            false,
            pack_rev2.as_object(),
        );
        assert_eq!(rt.runtime_pack_reload_count, after_connect + 1);
        assert_eq!(rt.shell().pack_rev(), 2);

        // Subsequent duplicate pack_rev = 2 deltas are again zero-I/O no-ops.
        rt.apply_state_delta(
            Some("buddy"),
            "buddy.pack_index",
            false,
            pack_rev2.as_object(),
        );
        assert_eq!(rt.runtime_pack_reload_count, after_connect + 1);

        // Simulated owo-buddyd restart (removed: true -> pack_rev resets to 1 while shell.pack_rev
        // stays monotonic at 2): reloads ONCE on restart and ZERO times on subsequent duplicates.
        rt.apply_state_delta(Some("buddy"), "buddy.pack_index", true, None);
        let restarted_rev1 = json!({ "pack_rev": 1, "index_blake3": "restarted-hash" });
        rt.apply_state_delta(
            Some("buddy"),
            "buddy.pack_index",
            false,
            restarted_rev1.as_object(),
        );
        let after_restart = rt.runtime_pack_reload_count;
        assert_eq!(after_restart, after_connect + 2);
        for _ in 0..5 {
            rt.apply_state_delta(
                Some("buddy"),
                "buddy.pack_index",
                false,
                restarted_rev1.as_object(),
            );
            rt.notify_pack_rev(1);
        }
        assert_eq!(
            rt.runtime_pack_reload_count, after_restart,
            "repeated pack_rev < shell.pack_rev() after daemon restart must not reload"
        );

        // Same pack_rev = 1 with a changed index_blake3 reloads once, then dedups again.
        let changed_hash_rev1 = json!({ "pack_rev": 1, "index_blake3": "newer-hash" });
        rt.apply_state_delta(
            Some("buddy"),
            "buddy.pack_index",
            false,
            changed_hash_rev1.as_object(),
        );
        assert_eq!(rt.runtime_pack_reload_count, after_restart + 1);
        rt.apply_state_delta(
            Some("buddy"),
            "buddy.pack_index",
            false,
            changed_hash_rev1.as_object(),
        );
        assert_eq!(rt.runtime_pack_reload_count, after_restart + 1);

        // pack_rev == 0 when shell.pack_rev() >= 1 reloads at most once, never looping.
        rt.notify_pack_rev(0);
        let after_zero = rt.runtime_pack_reload_count;
        rt.notify_pack_rev(0);
        assert_eq!(rt.runtime_pack_reload_count, after_zero);
        Ok(())
    }

    #[test]
    fn live_cwd_fallback_resolves_placeholder_root_cwd_for_local_sessions_only(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::AtomicUsize;

        let mut rt = MuxRuntime::new_live(
            ManualClock::new(20_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            None,
        )?;
        let repo_a = PathBuf::from("/tmp/owo-410-repo-a");
        let repo_b = PathBuf::from("/tmp/owo-410-repo-b");
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let probed_dir = Arc::new(Mutex::new(Some(repo_a.clone())));
        let probe_calls_bg = Arc::clone(&probe_calls);
        let probed_dir_bg = Arc::clone(&probed_dir);
        rt.set_process_cwd_probe(Arc::new(move |pid| {
            probe_calls_bg.fetch_add(1, Ordering::AcqRel);
            if pid == 4242 {
                probed_dir_bg.lock().ok().and_then(|g| g.clone())
            } else {
                None
            }
        }));

        // 1. Local running session reporting cwd = "/" resolves via process_cwd_probe to repo_a,
        //    updating shell.active_session_cwd(), active_right_panel_cwd, and SessionItem.workspace.
        let ptyd_list = json!({
            "sessions": [
                {
                    "session_id": "sess-local",
                    "title": "local-shell",
                    "host_id": "local",
                    "cwd": "/",
                    "child_pid": 4242,
                    "live": true,
                    "disconnected": false,
                    "link_state": "connected"
                },
                {
                    "session_id": "sess-empty",
                    "title": "empty-cwd-shell",
                    "host_id": "local",
                    "cwd": "",
                    "child_pid": 4242,
                    "live": true,
                    "disconnected": false,
                    "link_state": "connected"
                },
                {
                    "session_id": "sess-remote",
                    "title": "remote-shell",
                    "host_id": "remote-box",
                    "cwd": "/",
                    "child_pid": 4242,
                    "live": true,
                    "disconnected": false,
                    "link_state": "connected"
                }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd_list.as_object().ok_or("obj")?));
        assert_eq!(rt.shell().active_session_cwd(), repo_a.as_path());
        assert_eq!(rt.active_right_panel_cwd, repo_a);
        assert_eq!(
            rt.shell().session_cwd("sess-empty"),
            Some(repo_a.as_path()),
            "empty cwd must also fall back to live process CWD"
        );
        let local_item = rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == "sess-local")
            .ok_or("missing sess-local")?;
        assert_eq!(
            local_item.workspace, "owo-410-repo-a",
            "fallback CWD must update placeholder SessionItem.workspace"
        );

        // Remote session with cwd = "/" must NOT fall back to local PID probing AND its
        // SessionPollTarget must omit child_pid so LiveDataPoller never probes local PIDs.
        assert_eq!(
            rt.shell().session_cwd("sess-remote"),
            Some(Path::new("/")),
            "remote session must never probe local host PIDs"
        );
        let remote_target = rt
            .ptyd_session_targets
            .iter()
            .find(|t| t.session_id == "sess-remote")
            .ok_or("missing remote target")?;
        assert_eq!(
            remote_target.child_pid, None,
            "remote SessionPollTarget must clear child_pid"
        );

        // 2. LiveDataPoller receives raw placeholder CWD for sess-local, so background
        //    probe_sessions_agent_telemetry_with_meta continues tracking `cd` to repo_b!
        let updates = crate::live_data::probe_sessions_agent_telemetry_with_meta(
            &rt.ptyd_session_targets,
            &[],
            None,
            None,
            None,
            0,
            |pid| crate::live_data::ProcessRuntimeMeta {
                cwd: (pid == 4242).then(|| repo_b.clone()),
                start_time: None,
                open_paths: Vec::new(),
            },
        );
        for upd in updates {
            rt.apply_live_data_update(upd);
        }
        assert_eq!(rt.shell().active_session_cwd(), repo_b.as_path());
        assert_eq!(rt.active_right_panel_cwd, repo_b);

        // 3. Explicit non-placeholder CWD (e.g. from OSC 7) is NOT clobbered even after a
        //    matching live_cwd poll followed by a different live_cwd poll.
        let explicit_dir = PathBuf::from("/tmp/owo-410-explicit-osc7");
        rt.shell_mut()
            .apply_session_cwd("sess-local", &explicit_dir.to_string_lossy());
        let _ = rt.sync_active_session_scope();
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: "sess-local".to_owned(),
            agent_profile: "generic_shell".to_owned(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: Some(explicit_dir.clone()),
        });
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: "sess-local".to_owned(),
            agent_profile: "generic_shell".to_owned(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: Some(repo_a.clone()),
        });
        assert_eq!(rt.shell().active_session_cwd(), explicit_dir.as_path());
        assert_eq!(rt.active_right_panel_cwd, explicit_dir);

        // 4. Explicit `cd /` (probe returning Some("/")) clears live_probed_cwds instead of
        //    resurrecting stale repo_b, AND repeated poll_live_data() ticks at "/" perform zero
        //    synchronous main-thread proc_pidinfo syscalls.
        if let Ok(mut g) = probed_dir.lock() {
            *g = Some(PathBuf::from("/"));
        }
        assert!(rt.apply_live_ptyd_sessions(ptyd_list.as_object().ok_or("obj")?));
        assert_eq!(rt.shell().active_session_cwd(), Path::new("/"));
        assert!(!rt.live_probed_cwds.contains_key("sess-local"));
        let probes_before_ticks = probe_calls.load(Ordering::Acquire);
        for _ in 0..10 {
            let _ = rt.poll_live_data();
        }
        assert_eq!(
            probe_calls.load(Ordering::Acquire),
            probes_before_ticks,
            "repeated poll_live_data ticks while CWD stays '/' must not run proc_pidinfo per frame"
        );
        Ok(())
    }

    #[test]
    fn ticket_453_home_seeded_session_cd_populates_active_tickets_and_preserves_osc7_precedence(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let root = std::env::temp_dir().join(format!("owo-453-mux-cwd-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fake_home = root.join("home");
        let repo_a = root.join("repo-alpha");
        let repo_b = root.join("repo-beta");
        let osc7_repo = root.join("repo-osc7");
        std::fs::create_dir_all(&fake_home)?;
        std::fs::create_dir_all(repo_a.join(".git"))?;
        std::fs::create_dir_all(repo_a.join("tickets"))?;
        std::fs::write(
            repo_a.join("tickets/442.md"),
            "# Alpha live ticket\nStatus: open\n",
        )?;
        std::fs::create_dir_all(repo_b.join(".git"))?;
        std::fs::create_dir_all(repo_b.join("tickets"))?;
        std::fs::write(
            repo_b.join("tickets/443.md"),
            "# Beta live ticket\nStatus: open\n",
        )?;
        std::fs::create_dir_all(osc7_repo.join(".git"))?;
        std::fs::create_dir_all(osc7_repo.join("tickets"))?;
        std::fs::write(
            osc7_repo.join("tickets/900.md"),
            "# Explicit OSC7 ticket\nStatus: open\n",
        )?;

        let mut rt = MuxRuntime::new_live(
            ManualClock::new(25_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            Some(fake_home.clone()),
        )?;

        let pid_a_dir = Arc::new(Mutex::new(Some(fake_home.clone())));
        let pid_b_dir = Arc::new(Mutex::new(Some(fake_home.clone())));
        let pid_a_bg = Arc::clone(&pid_a_dir);
        let pid_b_bg = Arc::clone(&pid_b_dir);
        let repo_a_probe = repo_a.clone();
        rt.set_process_cwd_probe(Arc::new(move |pid| match pid {
            5001 => pid_a_bg.lock().ok().and_then(|g| g.clone()),
            5002 => pid_b_bg.lock().ok().and_then(|g| g.clone()),
            5003 => Some(repo_a_probe.clone()),
            _ => None,
        }));

        // 1. Hydrate two local sessions seeded at `$HOME` (non-placeholder!), plus a disconnected
        //    local session and a workspace-URI session (`local:scratch`).
        let ptyd_list = json!({
            "sessions": [
                {
                    "session_id": "sess-a",
                    "title": "shell-a",
                    "host_id": "local",
                    "cwd": fake_home,
                    "child_pid": 5001,
                    "live": true,
                    "disconnected": false,
                    "link_state": "connected"
                },
                {
                    "session_id": "sess-b",
                    "title": "shell-b",
                    "host_id": "local",
                    "cwd": fake_home,
                    "child_pid": 5002,
                    "live": true,
                    "disconnected": false,
                    "link_state": "connected"
                },
                {
                    "session_id": "sess-disc",
                    "title": "disc-shell",
                    "host_id": "local",
                    "cwd": fake_home,
                    "child_pid": 5003,
                    "live": true,
                    "disconnected": true,
                    "link_state": "disconnected"
                },
                {
                    "session_id": "sess-uri",
                    "title": "ws-uri",
                    "host_id": "local",
                    "cwd": "local:scratch",
                    "child_pid": 5003,
                    "live": true,
                    "disconnected": false,
                    "link_state": "connected"
                }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd_list.as_object().ok_or("obj")?));
        assert_eq!(rt.shell().active_session_cwd(), fake_home.as_path());
        assert_eq!(rt.shell().session_cwd("sess-disc"), Some(fake_home.as_path()));
        assert_eq!(
            rt.shell().session_cwd("sess-uri"),
            Some(Path::new("local:scratch")),
            "logical workspace URI must never be overwritten by OS CWD probe"
        );
        assert_eq!(
            rt.ptyd_session_targets
                .iter()
                .find(|t| t.session_id == "sess-disc")
                .and_then(|t| t.child_pid),
            None,
            "disconnected local session must omit child_pid from poll targets"
        );
        // Workspace URI LiveDataUpdate must not overwrite or insert into osc7_cwds.
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: "sess-uri".to_owned(),
            agent_profile: "generic_shell".to_owned(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: Some(repo_a.clone()),
        });
        assert_eq!(rt.shell().session_cwd("sess-uri"), Some(Path::new("local:scratch")));
        assert!(!rt.osc7_cwds.contains("sess-uri"));

        // 2. User runs `cd repo_a` inside sess-a and `cd repo_b` inside sess-b (no OSC 7 hooks).
        //    Background LiveDataPoller probes PID 5001 -> repo_a & PID 5002 -> repo_b, updates
        //    session_cwds, queues SetSessionCwd, and fetch_workspace_tickets populates Right Panel!
        if let Ok(mut g) = pid_a_dir.lock() {
            *g = Some(repo_a.clone());
        }
        if let Ok(mut g) = pid_b_dir.lock() {
            *g = Some(repo_b.clone());
        }
        let updates = crate::live_data::probe_sessions_agent_telemetry_with_meta(
            &rt.ptyd_session_targets,
            &[],
            None,
            None,
            None,
            0,
            |pid| match pid {
                5001 => crate::live_data::ProcessRuntimeMeta {
                    cwd: Some(repo_a.clone()),
                    start_time: None,
                    open_paths: Vec::new(),
                },
                5002 => crate::live_data::ProcessRuntimeMeta {
                    cwd: Some(repo_b.clone()),
                    start_time: None,
                    open_paths: Vec::new(),
                },
                _ => crate::live_data::ProcessRuntimeMeta::default(),
            },
        );
        for upd in updates {
            rt.apply_live_data_update(upd);
        }
        assert_eq!(rt.shell().active_session_cwd(), repo_a.as_path());
        assert_eq!(rt.active_right_panel_cwd, repo_a);
        assert_eq!(rt.shell().session_cwd("sess-b"), Some(repo_b.as_path()));
        let cd_actions = rt.drain_pty_actions();
        assert!(
            cd_actions.iter().any(|a| matches!(
                a,
                PtyShellAction::SetSessionCwd { session_id, cwd }
                    if session_id == "sess-a" && Path::new(cwd) == repo_a.as_path()
            )),
            "cd from $HOME -> repo_a must queue SetSessionCwd, got {cd_actions:?}"
        );
        assert!(
            cd_actions.iter().any(|a| matches!(
                a,
                PtyShellAction::SetSessionCwd { session_id, cwd }
                    if session_id == "sess-b" && Path::new(cwd) == repo_b.as_path()
            )),
            "cd from $HOME -> repo_b must queue SetSessionCwd, got {cd_actions:?}"
        );
        let refresh_a = crate::live_data::fetch_workspace_tickets(rt.shell().active_session_cwd());
        assert_eq!(refresh_a.tickets.len(), 1);
        assert_eq!(refresh_a.tickets[0].id, "#442");
        rt.apply_live_data_update(LiveDataUpdate::SessionGithubIssues {
            session_id: "sess-a".to_owned(),
            cwd: repo_a.clone(),
            refresh: refresh_a,
            updated_unix_ms: 25_100,
        });
        assert_eq!(rt.shell().right_panel().tickets.len(), 1);
        assert_eq!(rt.shell().right_panel().tickets[0].title, "Alpha live ticket");

        // 3. Switching active session from sess-a (repo_a) to sess-b (repo_b) updates Active
        //    Tickets cleanly to repo_b's tickets, and switching back restores repo_a's tickets.
        assert!(rt.shell_mut().select_session("sess-b"));
        assert!(rt.sync_active_session_scope());
        assert_eq!(rt.active_right_panel_cwd, repo_b);
        let refresh_b = crate::live_data::fetch_workspace_tickets(rt.shell().active_session_cwd());
        assert_eq!(refresh_b.tickets.len(), 1);
        assert_eq!(refresh_b.tickets[0].id, "#443");
        rt.apply_live_data_update(LiveDataUpdate::SessionGithubIssues {
            session_id: "sess-b".to_owned(),
            cwd: repo_b.clone(),
            refresh: refresh_b,
            updated_unix_ms: 25_200,
        });
        assert_eq!(rt.shell().right_panel().tickets.len(), 1);
        assert_eq!(rt.shell().right_panel().tickets[0].title, "Beta live ticket");

        // 4. `cd /` -> switch -> `cd repo_a` recovers cleanly without bricking `osc7_cwds`.
        if let Ok(mut g) = pid_a_dir.lock() {
            *g = Some(PathBuf::from("/"));
        }
        assert!(rt.shell_mut().select_session("sess-a"));
        assert!(rt.sync_active_session_scope());
        assert_eq!(rt.shell().active_session_cwd(), Path::new("/"));
        assert!(!rt.osc7_cwds.contains("sess-a"));
        if let Ok(mut g) = pid_a_dir.lock() {
            *g = Some(repo_a.clone());
        }
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: "sess-a".to_owned(),
            agent_profile: "generic_shell".to_owned(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: Some(repo_a.clone()),
        });
        assert_eq!(rt.shell().active_session_cwd(), repo_a.as_path());
        let refresh_a_again =
            crate::live_data::fetch_workspace_tickets(rt.shell().active_session_cwd());
        rt.apply_live_data_update(LiveDataUpdate::SessionGithubIssues {
            session_id: "sess-a".to_owned(),
            cwd: repo_a.clone(),
            refresh: refresh_a_again,
            updated_unix_ms: 25_300,
        });
        assert_eq!(rt.shell().right_panel().tickets[0].title, "Alpha live ticket");

        // 5. Real OSC 7 byte stream through `poll_active_terminal` populates `osc7_cwds`,
        //    takes precedence over `probe_process_cwd`, wins `drain_pty_actions` conflict,
        //    and preserves OSC 7 `cd /` across `sync_active_session_scope`.
        let (mut pty_write, mux_read) = std::os::unix::net::UnixStream::pair()?;
        rt.shell_mut().attach_active_pty_stream(mux_read)?;
        rt.pending_probed_set_cwds
            .insert("sess-a".to_owned(), repo_a.to_string_lossy().into_owned());
        rt.pending_probed_set_cwds
            .insert("sess-b".to_owned(), repo_b.to_string_lossy().into_owned());
        let osc7_bytes = format!("\x1b]7;file://localhost{}\x07", osc7_repo.display());
        std::io::Write::write_all(&mut pty_write, osc7_bytes.as_bytes())?;
        let _ = rt.poll_active_terminal()?;
        assert!(
            rt.osc7_cwds.contains("sess-a"),
            "real terminal OSC 7 must populate osc7_cwds immediately"
        );
        assert_eq!(rt.shell().active_session_cwd(), osc7_repo.as_path());
        assert_eq!(rt.active_right_panel_cwd, osc7_repo);
        let merged_actions = rt.drain_pty_actions();
        let sess_a_cwds: Vec<&str> = merged_actions
            .iter()
            .filter_map(|a| match a {
                PtyShellAction::SetSessionCwd { session_id, cwd } if session_id == "sess-a" => {
                    Some(cwd.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            sess_a_cwds,
            vec![osc7_repo.to_string_lossy().as_ref()],
            "authoritative shell OSC 7 SetSessionCwd must supersede probed SetSessionCwd"
        );
        assert!(merged_actions.iter().any(|a| matches!(
            a,
            PtyShellAction::SetSessionCwd { session_id, cwd }
                if session_id == "sess-b" && Path::new(cwd) == repo_b.as_path()
        )));
        assert!(rt.drain_pty_actions().is_empty());

        // Subsequent live_cwd probe cannot clobber OSC 7 ownership.
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: "sess-a".to_owned(),
            agent_profile: "generic_shell".to_owned(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: Some(repo_a.clone()),
        });
        assert_eq!(rt.shell().active_session_cwd(), osc7_repo.as_path());

        // OSC 7 `cd /` stays at `"/"` and is not reverted to stale probed CWD.
        std::io::Write::write_all(&mut pty_write, b"\x1b]7;file://localhost/\x07")?;
        let _ = rt.poll_active_terminal()?;
        let _ = rt.sync_active_session_scope();
        assert_eq!(rt.shell().active_session_cwd(), Path::new("/"));
        assert!(rt.osc7_cwds.contains("sess-a"));

        // 6. Respawn under the same `session_id` with a new `child_pid` clears `osc7_cwds`
        //    and resumes live CWD tracking.
        let respawn_list = json!({
            "sessions": [
                {
                    "session_id": "sess-a",
                    "title": "shell-a",
                    "host_id": "local",
                    "cwd": fake_home,
                    "child_pid": 6001,
                    "live": true,
                    "disconnected": false,
                    "link_state": "connected"
                }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(respawn_list.as_object().ok_or("obj")?));
        assert!(
            !rt.osc7_cwds.contains("sess-a"),
            "session respawn (new child_pid) must clear stale osc7_cwds"
        );
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: "sess-a".to_owned(),
            agent_profile: "generic_shell".to_owned(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: Some(repo_b.clone()),
        });
        assert_eq!(rt.shell().active_session_cwd(), repo_b.as_path());

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn ticket_453_ptyd_authoritative_cwd_and_agent_pid_prevent_clobber_and_ping_pong(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let root = std::env::temp_dir().join(format!("owo-453-baseline-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir_home = root.join("home");
        let dir_explicit = root.join("explicit-repo");
        let dir_next = root.join("next-repo");
        std::fs::create_dir_all(&dir_home)?;
        std::fs::create_dir_all(&dir_explicit)?;
        std::fs::create_dir_all(&dir_next)?;

        let mut rt = MuxRuntime::new_live(
            ManualClock::new(30_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            Some(dir_home.clone()),
        )?;

        let child_dir = Arc::new(Mutex::new(Some(dir_home.clone())));
        let child_dir_bg = Arc::clone(&child_dir);
        rt.set_process_cwd_probe(Arc::new(move |pid| {
            (pid == 7001)
                .then(|| child_dir_bg.lock().ok().and_then(|g| g.clone()))
                .flatten()
        }));

        // 1. Cold start where `ptyd` already holds `dir_explicit` (e.g. CLI `session_set_cwd`,
        //    ptyd OSC 7, or foreground `tcgetpgrp` child) while `child_pid` sits at `dir_home`:
        //    Mux must preserve `dir_explicit`, record `explicit_ptyd_cwd_baselines`, and emit
        //    zero clobbering `SetSessionCwd` actions.
        let ptyd_explicit = json!({
            "sessions": [
                {
                    "session_id": "sess-1",
                    "title": "shell-1",
                    "host_id": "local",
                    "cwd": dir_explicit,
                    "child_pid": 7001,
                    "live": true,
                    "disconnected": false,
                    "link_state": "connected"
                }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd_explicit.as_object().ok_or("obj")?));
        assert_eq!(rt.shell().active_session_cwd(), dir_explicit.as_path());
        assert_eq!(
            rt.explicit_ptyd_cwd_baselines.get("sess-1"),
            Some(&dir_home),
            "divergent cold-start ptyd CWD must baseline child_pid CWD"
        );
        assert!(
            !rt.drain_pty_actions()
                .iter()
                .any(|a| matches!(a, PtyShellAction::SetSessionCwd { .. })),
            "cold-start hydration must not clobber ptyd CWD back to child_pid CWD"
        );

        // 2. Interleaved `LiveDataUpdate` reporting `child_pid`'s unchanged `dir_home` does not
        //    clobber `dir_explicit`, and interleaved `agent_pid` (`dir_explicit`) + `session_list`
        //    (`child_pid` at `dir_home`) causes zero ping-pong!
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: "sess-1".to_owned(),
            agent_profile: "generic_shell".to_owned(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: Some(dir_home.clone()),
        });
        assert_eq!(rt.shell().active_session_cwd(), dir_explicit.as_path());
        assert!(rt.apply_live_ptyd_sessions(ptyd_explicit.as_object().ok_or("obj")?));
        assert_eq!(rt.shell().active_session_cwd(), dir_explicit.as_path());
        assert!(!rt
            .drain_pty_actions()
            .iter()
            .any(|a| matches!(a, PtyShellAction::SetSessionCwd { .. })));

        // 3. Once the shell genuinely `cd`s to `dir_next` (`!= baseline`), baseline clears and
        //    both `apply_live_data_update` and `SetSessionCwd` advance cleanly to `dir_next`.
        if let Ok(mut g) = child_dir.lock() {
            *g = Some(dir_next.clone());
        }
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: "sess-1".to_owned(),
            agent_profile: "generic_shell".to_owned(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: Some(dir_next.clone()),
        });
        assert_eq!(rt.shell().active_session_cwd(), dir_next.as_path());
        assert!(!rt.explicit_ptyd_cwd_baselines.contains_key("sess-1"));
        assert!(rt.drain_pty_actions().iter().any(|a| matches!(
            a,
            PtyShellAction::SetSessionCwd { session_id, cwd }
                if session_id == "sess-1" && Path::new(cwd) == dir_next.as_path()
        )));

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn ticket_455_active_print_tile_skips_pty_bootstrap_and_survives_live_ptyd_refresh(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
        use owod::hub::{HubConfig, HubServer, MicrokernelHub};

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let root = std::env::temp_dir().join(format!("owo-455-print-{}-{nanos}", std::process::id()));
        let hub_dir = root.join("hub");
        let ptyd_dir = root.join("ptyd");
        std::fs::create_dir_all(&hub_dir)?;
        std::fs::create_dir_all(&ptyd_dir)?;
        let socket = root.join("owod.sock");

        let mut server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;
        let mut ptyd = PtydDaemon::start(
            socket.clone(),
            PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
        )?;
        let start = Instant::now();
        while !ptyd.is_connected() && start.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ptyd.is_connected(), "ptyd failed to connect: {:?}", ptyd.last_error());

        let mut runtime = MuxRuntime::new_live(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            Some(root.clone()),
        )?
        .with_owo_home(root.clone());
        runtime
            .shell_mut()
            .left_rail_mut()
            .upsert_print_session("print:x1c-lab", "X1C Lab", "printing");
        assert!(runtime.shell_mut().select_session("print:x1c-lab"));
        assert!(runtime.shell().is_active_session_print());

        let shared = Arc::new(Mutex::new(runtime));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let sock = socket.clone();
            let rt = Arc::clone(&shared);
            let sig = Arc::clone(&stop);
            thread::spawn(move || run_owod_mux_loop(&sock, rt, sig))
        };

        let test_res = (|| -> Result<(), Box<dyn std::error::Error>> {
            // Wait for mux bridge to connect to owod.
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if shared
                    .lock()
                    .is_ok_and(|g| g.is_session_control_connected())
                {
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            if !shared
                .lock()
                .map_err(|_| "runtime lock")?
                .is_session_control_connected()
            {
                return Err("mux bridge failed to connect to owod".into());
            }

            // Trigger and await a full ptyd refresh cycle so we deterministically prove the
            // bridge processed live ptyd ticks while active_is_print && !bootstrapped_initial_pty.
            {
                let mut guard = shared.lock().map_err(|_| "runtime lock")?;
                guard.pending_ptyd_refresh = true;
            }
            let tick_deadline = Instant::now() + Duration::from_secs(3);
            let mut consumed_refresh = false;
            while Instant::now() < tick_deadline {
                if shared.lock().is_ok_and(|g| !g.pending_ptyd_refresh) {
                    consumed_refresh = true;
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            if !consumed_refresh {
                return Err("bridge never consumed initial pending_ptyd_refresh".into());
            }
            thread::sleep(Duration::from_millis(150));

            let mut ctl = connect_config_client(&socket, "owo-455-probe")?;
            let mut list_params = Map::new();
            list_params.insert("service_id".into(), Value::String("ptyd".into()));
            list_params.insert("action".into(), Value::String("session_list".into()));
            list_params.insert("arguments".into(), Value::Object(Map::new()));
            let list_res = ctl.call("service.call", list_params.clone())?;
            let sessions = list_res
                .get("sessions")
                .and_then(Value::as_array)
                .ok_or("missing sessions array from ptyd.session_list")?;
            if !sessions.is_empty() {
                return Err(format!(
                    "active SessionKind::Print with !bootstrapped_initial_pty must never dispatch ptyd.session_create; got sessions={sessions:?}"
                )
                .into());
            }
            {
                let guard = shared.lock().map_err(|_| "runtime lock")?;
                if guard.shell().left_rail().active_session_id() != "print:x1c-lab"
                    || !guard.shell().is_active_session_print()
                {
                    return Err(format!(
                        "expected print:x1c-lab focus retained, got '{}'",
                        guard.shell().left_rail().active_session_id()
                    )
                    .into());
                }
            }

            // Now create a real PTY session externally and trigger a live ptyd refresh in Mux.
            let mut create_args = Map::new();
            create_args.insert("title".into(), Value::String("ext-shell".into()));
            create_args.insert("cols".into(), json!(80));
            create_args.insert("rows".into(), json!(24));
            let mut create_params = Map::new();
            create_params.insert("service_id".into(), Value::String("ptyd".into()));
            create_params.insert("action".into(), Value::String("session_create".into()));
            create_params.insert("arguments".into(), Value::Object(create_args));
            let created = ctl.call("service.call", create_params)?;
            let ext_id = created
                .get("session")
                .and_then(|s| s.get("session_id"))
                .or_else(|| created.get("session_id"))
                .and_then(Value::as_str)
                .ok_or("missing session_id from external session_create")?
                .to_owned();

            {
                let mut guard = shared.lock().map_err(|_| "runtime lock")?;
                guard.pending_ptyd_refresh = true;
            }

            let refresh_deadline = Instant::now() + Duration::from_secs(3);
            let mut hydrated_ext = false;
            while Instant::now() < refresh_deadline {
                if let Ok(guard) = shared.lock() {
                    if guard
                        .shell()
                        .left_rail()
                        .sessions()
                        .iter()
                        .any(|s| s.id == ext_id)
                    {
                        hydrated_ext = true;
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            if !hydrated_ext {
                return Err(format!("expected live ptyd refresh to hydrate {ext_id}").into());
            }

            // Let one more bridge tick settle, then verify Print tile & focus survived AND no
            // extra PTY was auto-created or errored via stream.open on print:x1c-lab.
            thread::sleep(Duration::from_millis(120));
            let list_after = ctl.call("service.call", list_params)?;
            let sessions_after = list_after
                .get("sessions")
                .and_then(Value::as_array)
                .ok_or("missing sessions array after refresh")?;
            if sessions_after.len() != 1 {
                return Err(format!(
                    "expected only the 1 external PTY session; got {sessions_after:?}"
                )
                .into());
            }
            {
                let guard = shared.lock().map_err(|_| "runtime lock")?;
                let rail_ids: Vec<&str> = guard
                    .shell()
                    .left_rail()
                    .sessions()
                    .iter()
                    .map(|s| s.id.as_str())
                    .collect();
                if !rail_ids.contains(&ext_id.as_str()) || !rail_ids.contains(&"print:x1c-lab") {
                    return Err(format!(
                        "expected both external PTY and print tile in rail; got {rail_ids:?}"
                    )
                    .into());
                }
                if guard.shell().left_rail().active_session_id() != "print:x1c-lab"
                    || !guard.shell().is_active_session_print()
                {
                    return Err(format!(
                        "expected print:x1c-lab focus retained after refresh; got '{}'",
                        guard.shell().left_rail().active_session_id()
                    )
                    .into());
                }
                if let Some(err) = guard.last_ptyd_error() {
                    return Err(format!(
                        "print focus across ptyd refresh emitted spurious ptyd error: {err}"
                    )
                    .into());
                }
            }
            Ok(())
        })();

        stop.store(true, Ordering::Release);
        let _ = worker.join();
        ptyd.stop();
        server.stop();
        let _ = std::fs::remove_dir_all(&root);
        test_res
    }

    #[test]
    fn ticket_457_multi_printer_state_delta_selective_remove_and_cmd_p_picker(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut runtime = MuxRuntime::new_live(
            ManualClock::new(2_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            None,
        )?;
        let clock = ManualClock::new(2_000);

        // 1. Two simultaneous print.<device_id> deltas populate independent tiles & center panes.
        let x1c_payload = json!({
            "device_id": "x1c-lab",
            "device_name": "Bambu X1C",
            "state": "printing",
            "stage": "Printing",
            "progress_pct": 42,
            "nozzle_c": 220.0,
            "bed_c": 60.0,
            "active_job": "benchy.3mf"
        });
        let a1_payload = json!({
            "device_name": "Bambu A1 Mini",
            "state": "idle",
            "stage": "Ready",
            "progress_pct": 0,
            "nozzle_c": 28.0,
            "bed_c": 25.0
        });
        runtime.apply_state_delta(
            Some("print"),
            "print.x1c-lab",
            false,
            x1c_payload.as_object(),
        );
        runtime.apply_state_delta(
            Some("print"),
            "print.a1-mini",
            false,
            a1_payload.as_object(),
        );

        let print_tiles: Vec<&str> = runtime
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .filter(|s| s.kind == crate::left_rail::SessionKind::Print)
            .map(|s| s.id.as_str())
            .collect();
        assert!(
            print_tiles.contains(&"print:x1c-lab") && print_tiles.contains(&"print:a1-mini"),
            "expected both printer tiles in left rail, got {print_tiles:?}"
        );
        assert_eq!(runtime.shell().print_views.len(), 2);

        // Attach a camera frame to x1c-lab and verify a sibling update + telemetry update preserve it.
        if let Some(x1c_view) = runtime.shell_mut().print_views.get_mut("x1c-lab") {
            x1c_view.camera_frame = Some(crate::print_view::PrintCameraFrame {
                width: 4,
                height: 2,
                timestamp_ms: 99,
                rgba: Arc::new(vec![0xFF; 4 * 2 * 4]),
            });
        }
        let oversized = json!({
            "device_id": "huge-printer",
            "device_name": "x".repeat(crate::print_view::PRINT_STATE_MAX_BYTES + 128),
            "state": "printing"
        });
        runtime.apply_state_delta(
            Some("print"),
            "print.huge-printer",
            false,
            oversized.as_object(),
        );
        assert!(
            !runtime.shell().print_views.contains_key("huge-printer"),
            "oversized print state delta must be rejected fail-closed"
        );
        let x1c_update = json!({
            "device_id": "x1c-lab",
            "state": "printing",
            "stage": "Printing",
            "progress_pct": 42
        });
        runtime.apply_state_delta(
            Some("print"),
            "print.x1c-lab",
            false,
            x1c_update.as_object(),
        );
        assert!(
            runtime
                .shell()
                .print_views
                .get("x1c-lab")
                .and_then(|v| v.camera_frame.as_ref())
                .is_some(),
            "subsequent state.delta on x1c-lab must preserve its attached camera frame"
        );
        assert!(
            runtime
                .shell()
                .print_views
                .get("a1-mini")
                .and_then(|v| v.camera_frame.as_ref())
                .is_none(),
            "sibling a1-mini must remain independent of x1c-lab camera frame"
        );

        // 1b. Legacy `print.status` key retargeting, multi-key aliasing, and selective removal.
        let h2c_payload = json!({
            "device_id": "h2c-desk",
            "device_name": "Bambu H2C",
            "state": "heating"
        });
        runtime.apply_state_delta(
            Some("print"),
            "print.status",
            false,
            h2c_payload.as_object(),
        );
        assert!(runtime.shell().print_views.contains_key("h2c-desk"));

        // Retargeting `print.status` from `h2c-desk` to `x1c-lab` removes orphaned `h2c-desk`,
        // and removing `print.status` does NOT delete `x1c-lab` while `print.x1c-lab` still owns it.
        runtime.apply_state_delta(
            Some("print"),
            "print.status",
            false,
            x1c_update.as_object(),
        );
        assert!(
            !runtime.shell().print_views.contains_key("h2c-desk"),
            "retargeting print.status away from h2c-desk must remove the orphaned printer"
        );
        runtime.apply_state_delta(Some("print"), "print.status", true, None);
        assert!(
            runtime.shell().print_views.contains_key("x1c-lab"),
            "removing alias print.status must keep x1c-lab while print.x1c-lab is still live"
        );
        assert!(runtime.shell().print_views.contains_key("a1-mini"));

        // 1c. Snapshot resync reconciles vanished printers while preserving camera_frame on surviving ones.
        let p1s_payload = json!({
            "device_id": "p1s-bench",
            "device_name": "Bambu P1S",
            "state": "idle"
        });
        runtime.apply_state_delta(
            Some("print"),
            "print.p1s-bench",
            false,
            p1s_payload.as_object(),
        );
        assert!(runtime.shell().print_views.contains_key("p1s-bench"));
        let seen_snapshot: HashSet<String> = ["print.x1c-lab", "print.a1-mini"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        runtime.reconcile_print_snapshot_keys(&seen_snapshot);
        assert!(!runtime.shell().print_views.contains_key("p1s-bench"));
        assert!(
            runtime
                .shell()
                .print_views
                .get("x1c-lab")
                .and_then(|v| v.camera_frame.as_ref())
                .is_some(),
            "snapshot reconcile must preserve camera_frame on surviving printers"
        );

        // Focusing print:x1c-lab renders X1C telemetry; focusing print:a1-mini renders A1 Mini telemetry.
        assert!(runtime.shell_mut().select_session("print:x1c-lab"));
        let (x1c_scene, _) = runtime.shell_mut().build_scene(1200, 800, 1.0, 2_100)?;
        let x1c_stage = x1c_scene
            .texts
            .iter()
            .find(|t| t.id == "print_telemetry_stage")
            .map(|t| t.text.as_str())
            .ok_or("missing X1C stage text")?;
        assert_eq!(x1c_stage, "PRINTING 42%");

        assert!(runtime.shell_mut().select_session("print:a1-mini"));
        let (a1_scene, _) = runtime.shell_mut().build_scene(1200, 800, 1.0, 2_200)?;
        let a1_stage = a1_scene
            .texts
            .iter()
            .find(|t| t.id == "print_telemetry_stage")
            .map(|t| t.text.as_str())
            .ok_or("missing A1 stage text")?;
        assert_eq!(a1_stage, "READY 0%");

        // 2. Cmd+P Session Picker renders print:<device_id> cards and focuses print:x1c-lab.
        let open_res = runtime.shell_mut().inject_batch(
            &owo_ctl::InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![owo_ctl::InjectEvent::KeyTap {
                    key: "p".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                }],
                extra: Map::new(),
            },
            &clock,
        )?;
        assert!(open_res.session_picker_open);
        let (_picker_scene, picker_hits) =
            runtime.shell_mut().build_scene(1200, 800, 1.0, 2_300)?;
        assert!(
            picker_hits
                .iter()
                .any(|r| r.id == "session_picker_core_live-print-x1c-lab"),
            "missing X1C card in Cmd+P picker"
        );
        assert!(
            picker_hits
                .iter()
                .any(|r| r.id == "session_picker_core_live-print-a1-mini"),
            "missing A1 Mini card in Cmd+P picker"
        );
        let click_res = runtime.shell_mut().inject_batch(
            &owo_ctl::InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![owo_ctl::InjectEvent::PointerClick {
                    target_id: Some("session_picker_core_live-print-x1c-lab".into()),
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    meta: false,
                }],
                extra: Map::new(),
            },
            &clock,
        )?;
        assert!(!click_res.session_picker_open);
        assert_eq!(
            runtime.shell().left_rail().active_session_id(),
            "print:x1c-lab"
        );

        // 3. Removing one printer removes ONLY its entry and tile, preserving sibling print:a1-mini.
        runtime.apply_state_delta(Some("print"), "print.x1c-lab", true, None);
        let remaining_tiles: Vec<&str> = runtime
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .filter(|s| s.kind == crate::left_rail::SessionKind::Print)
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(remaining_tiles, vec!["print:a1-mini"]);
        assert!(
            !runtime
                .shell_mut()
                .take_pty_actions()
                .iter()
                .any(|a| matches!(a, crate::shell::PtyShellAction::ReconnectActive { .. })),
            "removing focused printer with sibling printer remaining must not queue ReconnectActive"
        );

        // 4. Bare `"print"` removal clears all remaining printers cleanly; registering offline `print`
        //    component lets Cmd+P start `print` (`LaunchPlugin(print, None)` -> `service.start`).
        runtime.apply_state_delta(Some("print"), "print", true, None);
        assert!(runtime.shell().print_views.is_empty());
        assert!(
            !runtime
                .shell()
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.kind == crate::left_rail::SessionKind::Print)
        );
        let comp_list = json!({
            "components": [{
                "service_id": "print",
                "display_name": "OwO Print",
                "description": "3D printer telemetry",
                "state": "stopped"
            }]
        });
        let comp_map = comp_list.as_object().ok_or("comp list object")?;
        runtime.apply_component_list(comp_map);
        let _ = runtime.shell_mut().inject_batch(
            &owo_ctl::InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![
                    owo_ctl::InjectEvent::KeyTap {
                        key: "p".into(),
                        modifiers: vec!["cmd".into()],
                        count: 1,
                    },
                    owo_ctl::InjectEvent::PointerClick {
                        target_id: Some("session_picker_core_live-plugin-print".into()),
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        meta: false,
                    },
                ],
                extra: Map::new(),
            },
            &clock,
        )?;
        let actions = runtime.shell_mut().take_pty_actions();
        assert!(
            actions.iter().any(|a| matches!(
                a,
                crate::shell::PtyShellAction::LaunchPlugin {
                    service_id,
                    action: None,
                } if service_id == "print"
            )),
            "expected LaunchPlugin(print, None) to trigger service.start; got {actions:?}"
        );
        Ok(())
    }

    fn encode_test_owor_frame(width: u32, height: u32, timestamp_ms: u64, fill: [u8; 4]) -> Vec<u8> {
        let pixel_count = (width as usize).saturating_mul(height as usize);
        let mut buf = Vec::with_capacity(
            crate::print_view::OWOR_HEADER_BYTES + pixel_count.saturating_mul(4),
        );
        buf.extend_from_slice(crate::print_view::OWOR_MAGIC);
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&width.to_le_bytes());
        buf.extend_from_slice(&height.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&timestamp_ms.to_le_bytes());
        for _ in 0..pixel_count {
            buf.extend_from_slice(&fill);
        }
        buf
    }

    fn unique_test_dir_458(prefix: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .subsec_nanos();
        Ok(std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id())))
    }

    struct TempDirGuard458(PathBuf);
    impl Drop for TempDirGuard458 {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn wait_until_458(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let dl = Instant::now() + timeout;
        while Instant::now() < dl {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(15));
        }
        pred()
    }

    #[test]
    fn ticket_458_poll_print_shm_malformed_backoff_escalation_metal_and_wire_validation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::fd::{AsFd as _, AsRawFd as _};
        use std::os::unix::fs::PermissionsExt as _;

        let root = unique_test_dir_458("o458u")?;
        std::fs::create_dir_all(&root)?;
        let _root_guard = TempDirGuard458(root.clone());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let (writer, fd) = owo_ctl::ShmRegion::create_unlinked(&root, 1_048_576)?;

        let mut runtime = MuxRuntime::new_live(
            ManualClock::new(3_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            None,
        )?;
        let x1c_payload = json!({
            "device_id": "x1c-lab",
            "device_name": "Bambu X1C",
            "state": "printing",
            "progress_pct": 50
        });
        runtime.apply_state_delta(Some("print"), "print.x1c-lab", false, x1c_payload.as_object());
        assert!(runtime.shell_mut().select_session("print:x1c-lab"));

        // 1. Attach SHM FD and immediately drop OwnedFd; valid OWOR frame renders SceneSprite.
        assert_eq!(runtime.attach_print_shm_fd(&fd, 42, "x1c-lab")?, None);
        drop(fd);
        assert!(runtime.is_print_shm_attached());
        assert_eq!(runtime.print_shm_stream_id(), Some(42));
        assert_eq!(runtime.print_shm_device_id(), Some("x1c-lab"));

        let frame_bytes = encode_test_owor_frame(640, 360, 9_001, [0xDE, 0xAD, 0xBE, 0xFF]);
        writer.write_slot(&frame_bytes, 0)?;
        assert!(runtime.poll_live_data());
        let (scene_live, _) = runtime.build_scene(1200, 800, 1.0)?;
        let sprite = scene_live
            .sprites
            .iter()
            .find(|s| s.id == "print_camera_frame")
            .ok_or("expected print_camera_frame SceneSprite after valid OWOR frame")?;
        assert_eq!(sprite.tex_w, 640);
        assert_eq!(sprite.tex_h, 360);
        assert_eq!(&sprite.rgba_pixels[0..4], &[0xDE, 0xAD, 0xBE, 0xFF]);

        // Render the >512px OWOR SceneSprite through the real macOS Metal renderer (AC #1).
        #[cfg(target_os = "macos")]
        {
            if let Ok(mut metal) = crate::metal_renderer::MetalSceneRenderer::new() {
                let fb = metal.render_frame(&scene_live)?;
                assert_eq!(fb.width, 1200);
                assert_eq!(fb.height, 800);
                assert!(
                    fb.rgba_pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|px| px[0] > 0xC0 && px[1] > 0x90 && px[2] > 0xA0),
                    "expected live 640x360 OWOR camera pixels in Metal render output"
                );
            }
        }

        let status = runtime.status();
        assert_eq!(status.get("print_shm_attached"), Some(&Value::Bool(true)));
        assert_eq!(
            status.get("print_shm_device_id"),
            Some(&Value::String("x1c-lab".into()))
        );
        assert_eq!(status.get("corrupt_print_shm_frames"), Some(&json!(0)));

        // 2. Malformed OWOR fails closed, queues stream.close, reverts to placeholder, and
        //    escalates backoff across consecutive malformed streams (attempt 1 -> 2 -> 0 on valid).
        writer.write_slot(b"NOPE_corrupt_owor", 0)?;
        assert!(runtime.poll_print_shm());
        assert!(!runtime.is_print_shm_attached());
        assert_eq!(runtime.corrupt_print_shm_frames, 1);
        assert_eq!(runtime.print_shm_backoff.attempt(), 1);
        assert!(runtime.print_shm_retry_after().is_some());
        assert!(runtime.last_print_shm_error.is_some());
        assert_eq!(
            runtime.take_pending_print_shm_closes(),
            vec![(42, "malformed_owor_frame")]
        );
        let (scene_offline, _) = runtime.build_scene(1200, 800, 1.0)?;
        assert!(!scene_offline.sprites.iter().any(|s| s.id == "print_camera_frame"));
        assert!(scene_offline
            .texts
            .iter()
            .any(|t| t.text == crate::print_view::CAMERA_OFFLINE_PLACEHOLDER));

        // Second attach that immediately produces another malformed frame MUST escalate attempt -> 2.
        let (writer2, fd2) = owo_ctl::ShmRegion::create_unlinked(&root, 4_096)?;
        writer2.write_slot(b"STILL_BAD_OWOR", 0)?;
        assert_eq!(runtime.attach_print_shm_fd(&fd2, 43, "x1c-lab")?, None);
        drop(fd2);
        assert!(!runtime.is_print_shm_attached());
        assert_eq!(runtime.print_shm_backoff.attempt(), 2);
        assert_eq!(
            runtime.take_pending_print_shm_closes(),
            vec![(43, "malformed_owor_frame")]
        );

        // Next attach with a valid OWOR frame resets backoff back to 0.
        let (writer3, fd3) = owo_ctl::ShmRegion::create_unlinked(&root, 4_096)?;
        writer3.write_slot(&encode_test_owor_frame(4, 2, 9_002, [1, 2, 3, 255]), 0)?;
        assert_eq!(runtime.attach_print_shm_fd(&fd3, 44, "x1c-lab")?, None);
        drop(fd3);
        assert!(runtime.is_print_shm_attached());
        assert_eq!(runtime.print_shm_backoff.attempt(), 0);
        assert_eq!(runtime.last_print_shm_error, None);
        let _ = runtime.detach_print_shm();

        // 3. 35 repeated attach/detach cycles (> 32-stream quota) leak zero FDs.
        for cycle in 1..=35u32 {
            let (_w, cfd) = owo_ctl::ShmRegion::create_unlinked(&root, 4_096)?;
            assert_eq!(runtime.attach_print_shm_fd(&cfd, 100 + cycle, "x1c-lab")?, None);
            drop(cfd);
            assert_eq!(runtime.detach_print_shm(), Some(100 + cycle));
        }

        // 4. Unit-verify `request_shm_stream` wire payload + `recv_shm_stream_open_fd` edge cases.
        let mut wire_buf = Vec::new();
        let mut next_id = 1u64;
        let mut pending = HashMap::new();
        let mut pending_flag = false;
        let mut extra = Map::new();
        extra.insert("device_id".into(), Value::String("x1c-lab".into()));
        request_shm_stream(
            &mut wire_buf,
            &mut next_id,
            &mut pending,
            MAX_FRAME_BYTES,
            ShmStreamSpec {
                service_id: "print",
                purpose: "print_camera",
                max_bytes: PRINT_CAMERA_SHM_REQUEST_BYTES,
                extra,
                kind: PendingMuxReq::StreamOpenPrintShm {
                    device_id: "x1c-lab".into(),
                },
            },
            &mut pending_flag,
        )?;
        assert!(pending_flag);
        let mut cursor = io::Cursor::new(wire_buf);
        let Envelope::Req { method, params, .. } = owo_ctl::read_frame(&mut cursor, MAX_FRAME_BYTES)?
        else {
            return Err("expected Req frame".into());
        };
        assert_eq!(method, "stream.open");
        assert_eq!(params.get("service_id"), Some(&json!("print")));
        assert_eq!(params.get("purpose"), Some(&json!("print_camera")));
        assert_eq!(params.get("transports"), Some(&json!(["shm"])));
        assert_eq!(params.get("fd_kind"), Some(&json!("shm")));
        assert_eq!(params.get("device_id"), Some(&json!("x1c-lab")));

        let (rx_sock, tx_sock) = UnixStream::pair()?;
        // 4a. stream_id == 0 rejected even if SCM_RIGHTS FD arrives (FD drained, close_sid == None).
        let (_w0, fd0) = owo_ctl::ShmRegion::create_unlinked(&root, 4_096)?;
        owo_ctl::send_stream_fd(tx_sock.as_raw_fd(), &0u32.to_be_bytes(), fd0.as_fd())?;
        drop(fd0);
        let res0 = json!({ "stream_id": 0, "transport": "shm", "fd_kind": "shm" });
        let err0 = recv_shm_stream_open_fd(rx_sock.as_raw_fd(), res0.as_object().ok_or("obj")?)
            .err()
            .ok_or("stream_id == 0 must fail")?;
        assert_eq!(err0.0, None);
        // 4b. Bad fd_kind rejected (FD drained, close_sid == Some(8)).
        let (_w8, fd8) = owo_ctl::ShmRegion::create_unlinked(&root, 4_096)?;
        owo_ctl::send_stream_fd(tx_sock.as_raw_fd(), &8u32.to_be_bytes(), fd8.as_fd())?;
        drop(fd8);
        let res8 = json!({ "stream_id": 8, "transport": "shm", "fd_kind": "socket" });
        let err8 = recv_shm_stream_open_fd(rx_sock.as_raw_fd(), res8.as_object().ok_or("obj")?)
            .err()
            .ok_or("bad fd_kind must fail")?;
        assert_eq!(err8.0, Some(8));
        // 4c. Non-conformant transport == "fd" drains socket FD so stream stays synchronized.
        let (pair_a, _pair_b) = UnixStream::pair()?;
        let fd_sock: OwnedFd = pair_a.into();
        owo_ctl::send_stream_fd(tx_sock.as_raw_fd(), &9u32.to_be_bytes(), fd_sock.as_fd())?;
        drop(fd_sock);
        let res9 = json!({ "stream_id": 9, "transport": "fd", "fd_kind": "socket" });
        let err9 = recv_shm_stream_open_fd(rx_sock.as_raw_fd(), res9.as_object().ok_or("obj")?)
            .err()
            .ok_or("transport == fd must fail")?;
        assert_eq!(err9.0, Some(9));

        // 5. Sweep timeout for PendingMuxReq::StreamOpenPrintShm unwedges print_shm_pending.
        let now = Instant::now();
        let mut timeout_pending = HashMap::new();
        timeout_pending.insert(
            77,
            InFlightMuxReq {
                kind: PendingMuxReq::StreamOpenPrintShm {
                    device_id: "x1c-lab".into(),
                },
                method: "stream.open".into(),
                dst: "print".into(),
                sent_at: now - Duration::from_secs(20),
                req_bytes: 64,
            },
        );
        let mut flags = BridgePendingFlags {
            print_shm_pending: true,
            ..BridgePendingFlags::default()
        };
        let mut buddy_backoff = ReconnectMachine::new(BackoffConfig::default(), 11);
        let sweep = sweep_expired_pending_reqs(
            &mut timeout_pending,
            &mut flags,
            &mut buddy_backoff,
            now,
            PENDING_RPC_TIMEOUT,
        );
        assert!(!flags.print_shm_pending);
        assert_eq!(
            sweep.print_shm_timeout.as_ref().map(|(d, _)| d.as_str()),
            Some("x1c-lab")
        );
        Ok(())
    }

    #[test]
    fn ticket_458_live_owod_print_camera_shm_attach_switch_malformed_and_offline(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::PermissionsExt as _;
        use owod::hub::{HubConfig, HubServer, MicrokernelHub};

        let root = unique_test_dir_458("o458l")?;
        let hub_dir = root.join("h");
        std::fs::create_dir_all(&hub_dir)?;
        let _root_guard = TempDirGuard458(root.clone());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        std::fs::set_permissions(&hub_dir, std::fs::Permissions::from_mode(0o700))?;
        let socket = root.join("o.sock");

        let server =
            HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;

        let opened_streams: Arc<Mutex<Vec<(u32, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let closed_streams: Arc<Mutex<Vec<(u32, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let active_writers: Arc<Mutex<HashMap<u32, owo_ctl::ShmRegion>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let print_stop = Arc::new(AtomicBool::new(false));
        let print_ready = Arc::new(AtomicBool::new(false));
        let write_valid_on_open = Arc::new(AtomicBool::new(true));

        let print_thread = {
            let sock = socket.clone();
            let opened = Arc::clone(&opened_streams);
            let closed = Arc::clone(&closed_streams);
            let writers = Arc::clone(&active_writers);
            let stop = Arc::clone(&print_stop);
            let ready = Arc::clone(&print_ready);
            let write_valid = Arc::clone(&write_valid_on_open);
            thread::spawn(move || -> Result<(), String> {
                let hello_params = HelloParams {
                    protocol: PROTOCOL_NAME.to_owned(),
                    protocol_version: PROTOCOL_VERSION,
                    min_protocol_version: MIN_PROTOCOL_VERSION,
                    spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
                    max_frame_bytes: MAX_FRAME_BYTES as u32,
                    role: PeerRole::Product,
                    client: ClientIdentity {
                        service_id: Some("print".to_owned()),
                        version: "2.0.0".to_owned(),
                        pid: std::process::id(),
                        instance_id: "fake-print-458".to_owned(),
                    },
                    capabilities: vec!["commands".into(), "state".into(), "events".into()],
                    features: vec![FEATURE_SCM_RIGHTS.into()],
                    required_features: Vec::new(),
                };
                let mut session = DaemonSession::connect(
                    &sock,
                    Duration::from_secs(3),
                    &PeerAuthPolicy::default(),
                    &hello_params,
                    SyncCursor::new(),
                )
                .map_err(|e| format!("print connect: {e}"))?;

                let reg = RegisterParams {
                    service_id: "print".to_owned(),
                    version: "2.0.0".to_owned(),
                    pid: std::process::id(),
                    host_id: None,
                    capabilities: vec!["commands".into(), "state".into()],
                    abilities: AbilityManifest::default(),
                    extra: Map::new(),
                };
                let reg_map = match serde_json::to_value(&reg) {
                    Ok(Value::Object(m)) => m,
                    _ => return Err("serialize reg".into()),
                };
                let _ = session
                    .call_buffering("service.register", reg_map)
                    .map_err(|e| format!("print register: {e}"))?;

                for (key, dev_id, name, state) in [
                    ("print.x1c-lab", "x1c-lab", "Bambu X1C", "printing"),
                    ("print.a1-mini", "a1-mini", "A1 Mini", "idle"),
                ] {
                    let mut p = Map::new();
                    p.insert("service_id".into(), Value::String("print".into()));
                    p.insert("key".into(), Value::String(key.into()));
                    p.insert(
                        "payload".into(),
                        json!({
                            "device_id": dev_id,
                            "device_name": name,
                            "state": state,
                            "progress_pct": 42
                        }),
                    );
                    let _ = session
                        .call_buffering("state.publish", p)
                        .map_err(|e| format!("print state.publish({key}): {e}"))?;
                }
                ready.store(true, Ordering::Release);

                let mut stream = session.client.into_inner();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .map_err(|e| e.to_string())?;
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .map_err(|e| e.to_string())?;

                let mut open_seq = 0u8;
                while !stop.load(Ordering::Acquire) {
                    match wait_ready(
                        stream.as_raw_fd(),
                        PollInterest::Readable,
                        Duration::from_millis(25),
                    ) {
                        Ok(r) if r.readable || r.hangup => {}
                        _ => continue,
                    }
                    let env = match owo_ctl::read_frame(&mut stream, MAX_FRAME_BYTES) {
                        Ok(e) => e,
                        Err(_) => break,
                    };
                    match env {
                        Envelope::Ping { ts_ms } => {
                            let _ = write_frame(
                                &mut stream,
                                &Envelope::Pong { ts_ms },
                                MAX_FRAME_BYTES,
                            );
                        }
                        Envelope::Notify { method, params, .. } if method == "stream.open" => {
                            let sid = params
                                .get("stream_id")
                                .and_then(Value::as_u64)
                                .and_then(|v| u32::try_from(v).ok())
                                .ok_or("missing stream_id")?;
                            let purpose = params
                                .get("purpose")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let mut tag = [0u8; 4];
                            let (n, fd) =
                                recv_stream_fd(stream.as_raw_fd(), &mut tag, StreamFdKind::Shm)
                                    .map_err(|e| e.to_string())?;
                            if n != 4 || u32::from_be_bytes(tag) != sid {
                                return Err(format!("print peer tag mismatch for sid={sid}"));
                            }
                            let region =
                                owo_ctl::ShmRegion::map_from_fd(&fd, true).map_err(|e| e.to_string())?;
                            drop(fd);
                            open_seq = open_seq.saturating_add(1);
                            if write_valid.load(Ordering::Acquire) {
                                let frame = encode_test_owor_frame(
                                    8,
                                    4,
                                    10_000 + u64::from(open_seq),
                                    [open_seq, 0xAA, 0x55, 0xFF],
                                );
                                region.write_slot(&frame, 0).map_err(|e| e.to_string())?;
                            }
                            if let Ok(mut w) = writers.lock() {
                                w.insert(sid, region);
                            }
                            if let Ok(mut o) = opened.lock() {
                                o.push((sid, purpose));
                            }
                        }
                        Envelope::Notify { method, params, .. } if method == "stream.close" => {
                            let sid = params
                                .get("stream_id")
                                .and_then(Value::as_u64)
                                .and_then(|v| u32::try_from(v).ok())
                                .unwrap_or(0);
                            let reason = params
                                .get("reason")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            if let Ok(mut w) = writers.lock() {
                                w.remove(&sid);
                            }
                            if let Ok(mut c) = closed.lock() {
                                c.push((sid, reason));
                            }
                        }
                        _ => {}
                    }
                }
                Ok(())
            })
        };

        struct LiveHarness458 {
            print_stop: Arc<AtomicBool>,
            mux_stop: Arc<AtomicBool>,
            server: Option<HubServer>,
            worker: Option<thread::JoinHandle<Result<MuxExitReason, RenderError>>>,
            print_thread: Option<thread::JoinHandle<Result<(), String>>>,
        }
        impl Drop for LiveHarness458 {
            fn drop(&mut self) {
                self.print_stop.store(true, Ordering::Release);
                self.mux_stop.store(true, Ordering::Release);
                if let Some(h) = self.worker.take() {
                    let _ = h.join();
                }
                if let Some(h) = self.print_thread.take() {
                    let _ = h.join();
                }
                if let Some(mut s) = self.server.take() {
                    s.stop();
                }
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let mut harness = LiveHarness458 {
            print_stop: Arc::clone(&print_stop),
            mux_stop: Arc::clone(&stop),
            server: Some(server),
            worker: None,
            print_thread: Some(print_thread),
        };

        if !wait_until_458(Duration::from_secs(3), || {
            print_ready.load(Ordering::Acquire)
        }) {
            return Err("fake print peer failed to register".into());
        }

        let runtime = MuxRuntime::new_live(
            ManualClock::new(4_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            None,
        )?;
        let shared = Arc::new(Mutex::new(runtime));
        harness.worker = Some({
            let sock = socket.clone();
            let rt = Arc::clone(&shared);
            let sig = Arc::clone(&stop);
            thread::spawn(move || run_owod_mux_loop(&sock, rt, sig))
        });

        assert!(
            wait_until_458(Duration::from_secs(3), || {
                shared.lock().is_ok_and(|g| {
                    g.is_session_control_connected()
                        && g.shell().print_views.contains_key("x1c-lab")
                        && g.shell().print_views.contains_key("a1-mini")
                })
            }),
            "mux failed to hydrate printers from state.watch snapshot"
        );

        // 1. Not on a print tile -> zero print_camera streams opened.
        thread::sleep(Duration::from_millis(80));
        assert!(opened_streams.lock().map_err(|_| "lock")?.is_empty());

        // 2. Focus print:x1c-lab -> attaches print_camera SHM and renders OWOR SceneSprite.
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared.lock().is_ok_and(|mut g| {
                let _ = g.poll_print_shm();
                g.is_print_shm_attached()
                    && g.print_shm_device_id() == Some("x1c-lab")
                    && g.shell()
                        .print_views
                        .get("x1c-lab")
                        .and_then(|v| v.camera_frame.as_ref())
                        .is_some()
            })
        }));
        let x1c_sid = shared
            .lock()
            .map_err(|_| "lock")?
            .print_shm_stream_id()
            .ok_or("missing x1c_sid")?;
        {
            let mut g = shared.lock().map_err(|_| "lock")?;
            let (scene, _) = g.build_scene(1200, 800, 1.0)?;
            let sprite = scene
                .sprites
                .iter()
                .find(|s| s.id == "print_camera_frame")
                .ok_or("missing print_camera_frame sprite on x1c-lab")?;
            assert_eq!(sprite.tex_w, 8);
            assert_eq!(sprite.tex_h, 4);
            assert_eq!(sprite.rgba_pixels[0], 1);
        }

        // 3. Switch to print:a1-mini -> closes x1c-lab ("print_device_switched"), attaches a1-mini.
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .shell_mut()
            .select_session("print:a1-mini"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            let x1c_closed = closed_streams
                .lock()
                .is_ok_and(|c| c.iter().any(|(s, r)| *s == x1c_sid && r == "print_device_switched"));
            x1c_closed
                && shared.lock().is_ok_and(|mut g| {
                    let _ = g.poll_print_shm();
                    g.is_print_shm_attached()
                        && g.print_shm_device_id() == Some("a1-mini")
                        && g.shell()
                            .print_views
                            .get("a1-mini")
                            .and_then(|v| v.camera_frame.as_ref())
                            .is_some()
                })
        }));
        let a1_sid = shared
            .lock()
            .map_err(|_| "lock")?
            .print_shm_stream_id()
            .ok_or("missing a1_sid")?;
        assert_ne!(a1_sid, x1c_sid);
        {
            let mut g = shared.lock().map_err(|_| "lock")?;
            assert!(g
                .shell()
                .print_views
                .get("x1c-lab")
                .and_then(|v| v.camera_frame.as_ref())
                .is_none());
            let (scene, _) = g.build_scene(1200, 800, 1.0)?;
            let sprite = scene
                .sprites
                .iter()
                .find(|s| s.id == "print_camera_frame")
                .ok_or("missing print_camera_frame sprite on a1-mini")?;
            assert_eq!(sprite.rgba_pixels[0], 2);
        }

        // 4. Write malformed OWOR into a1-mini SHM -> fails closed with stream.close + backoff.
        //    Gate valid-frame writes during assertion window so a jittered retry cannot race.
        write_valid_on_open.store(false, Ordering::Release);
        active_writers
            .lock()
            .map_err(|_| "lock")?
            .get(&a1_sid)
            .ok_or("missing active writer for a1_sid")?
            .write_slot(b"CORRUPT_OWOR_PAYLOAD", 0)?;
        assert!(
            wait_until_458(Duration::from_secs(3), || {
                closed_streams
                    .lock()
                    .is_ok_and(|c| c.iter().any(|(s, r)| *s == a1_sid && r == "malformed_owor_frame"))
                    && shared.lock().is_ok_and(|g| {
                        g.corrupt_print_shm_frames >= 1 && g.print_shm_backoff.attempt() >= 1
                    })
            }),
            "malformed OWOR must emit stream.close(malformed_owor_frame) and advance backoff"
        );
        {
            let mut g = shared.lock().map_err(|_| "lock")?;
            assert!(g
                .shell()
                .print_views
                .get("a1-mini")
                .and_then(|v| v.camera_frame.as_ref())
                .is_none());
            let (scene, _) = g.build_scene(1200, 800, 1.0)?;
            assert!(scene
                .texts
                .iter()
                .any(|t| t.text == crate::print_view::CAMERA_OFFLINE_PLACEHOLDER));
        }

        // 5. Switch to x1c-lab WITHOUT manually resetting backoff -> automatically resets backoff
        //    and reattaches immediately; then switch away to terminal -> stream.close("print_inactive").
        write_valid_on_open.store(true, Ordering::Release);
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(
            wait_until_458(Duration::from_secs(3), || {
                shared.lock().is_ok_and(|g| {
                    g.is_print_shm_attached()
                        && g.print_shm_device_id() == Some("x1c-lab")
                        && g.print_shm_backoff.attempt() == 0
                })
            }),
            "switching to a different printer while detached in backoff must automatically reset backoff and attach"
        );
        let x1c_sid_2 = shared
            .lock()
            .map_err(|_| "lock")?
            .print_shm_stream_id()
            .ok_or("missing x1c_sid_2")?;
        {
            let mut g = shared.lock().map_err(|_| "lock")?;
            let non_print_id = g
                .shell()
                .left_rail()
                .sessions()
                .iter()
                .find(|s| s.kind != crate::left_rail::SessionKind::Print)
                .map(|s| s.id.clone())
                .ok_or("expected initial non-print session in left rail")?;
            assert!(g.shell_mut().select_session(&non_print_id));
        }
        assert!(
            wait_until_458(Duration::from_secs(3), || {
                closed_streams
                    .lock()
                    .is_ok_and(|c| c.iter().any(|(s, r)| *s == x1c_sid_2 && r == "print_inactive"))
                    && shared.lock().is_ok_and(|g| !g.is_print_shm_attached())
            }),
            "switching away from Print tile must send stream.close(print_inactive)"
        );
        assert_eq!(
            opened_streams.lock().map_err(|_| "lock")?.len(),
            closed_streams.lock().map_err(|_| "lock")?.len(),
            "every opened print_camera stream must have a matching stream.close"
        );

        // 6. Focus x1c-lab again, then stop `print` service -> detaches cleanly & reverts to placeholder.
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared.lock().is_ok_and(|g| g.is_print_shm_attached())
        }));

        print_stop.store(true, Ordering::Release);
        assert!(wait_until_458(Duration::from_secs(4), || {
            shared.lock().is_ok_and(|g| !g.is_print_shm_attached())
        }));
        {
            let g = shared.lock().map_err(|_| "lock")?;
            assert!(!g.is_print_shm_attached());
            assert!(g
                .shell()
                .print_views
                .values()
                .all(|v| v.camera_frame.is_none()));
        }

        // Explicitly check peer thread returned Ok(()) before RAII teardown.
        if let Some(pt) = harness.print_thread.take() {
            pt.join().map_err(|_| "print_thread panicked")??;
        }
        Ok(())
    }

    #[test]
    fn ticket_458_print_shm_protocol_edge_cases_tag_mismatch_res_err_inflight_switch_close_and_health(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::fd::{AsFd as _, AsRawFd as _};
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::AtomicU8;

        let root = unique_test_dir_458("o458m")?;
        std::fs::create_dir_all(&root)?;
        let _root_guard = TempDirGuard458(root.clone());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let socket = root.join("m.sock");
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        // Modes for mock `stream.open`: 0=tag mismatch, 1=ResErr, 2=gated in-flight, 3=normal ok
        let open_mode = Arc::new(AtomicU8::new(0));
        let inflight_gate = Arc::new(AtomicBool::new(false));
        let inflight_arrived = Arc::new(AtomicBool::new(false));
        let print_health_on = Arc::new(AtomicBool::new(true));
        let send_server_close: Arc<Mutex<Option<(u32, &'static str)>>> = Arc::new(Mutex::new(None));
        let captured_closes: Arc<Mutex<Vec<(u32, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let mock_stop = Arc::new(AtomicBool::new(false));
        let mux_stop = Arc::new(AtomicBool::new(false));

        let mock_hub = {
            let root_dir = root.clone();
            let mode = Arc::clone(&open_mode);
            let gate = Arc::clone(&inflight_gate);
            let arrived = Arc::clone(&inflight_arrived);
            let health_on = Arc::clone(&print_health_on);
            let srv_close = Arc::clone(&send_server_close);
            let cap_closes = Arc::clone(&captured_closes);
            let stop = Arc::clone(&mock_stop);
            thread::spawn(move || -> Result<(), String> {
                let mut mux_conn: Option<UnixStream> = None;
                let dl = Instant::now() + Duration::from_secs(3);
                while Instant::now() < dl && !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((s, _)) => {
                            s.set_read_timeout(Some(Duration::from_secs(2)))
                                .map_err(|e| e.to_string())?;
                            s.set_write_timeout(Some(Duration::from_secs(2)))
                                .map_err(|e| e.to_string())?;
                            mux_conn = Some(s);
                            break;
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(err) => return Err(err.to_string()),
                    }
                }
                let mut stream = mux_conn.ok_or("mock hub did not receive connection")?;
                let mut next_sid = 77u32;
                let mut live_regions = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    if let Ok(mut g) = srv_close.lock() {
                        if let Some((csid, reason)) = g.take() {
                            let mut p = Map::new();
                            p.insert("stream_id".into(), Value::from(csid));
                            p.insert("reason".into(), Value::String(reason.into()));
                            write_frame(
                                &mut stream,
                                &Envelope::Notify {
                                    method: "stream.close".into(),
                                    params: p,
                                    seq: None,
                                    ts_ms: None,
                                },
                                MAX_FRAME_BYTES,
                            )
                            .map_err(|e| e.to_string())?;
                        }
                    }
                    match wait_ready(
                        stream.as_raw_fd(),
                        PollInterest::Readable,
                        Duration::from_millis(15),
                    ) {
                        Ok(r) if r.readable || r.hangup => {}
                        _ => continue,
                    }
                    let env = match owo_ctl::read_frame(&mut stream, MAX_FRAME_BYTES) {
                        Ok(e) => e,
                        Err(_) => break,
                    };
                    match env {
                        Envelope::Req { id, method, .. } => match method.as_str() {
                            "hello" => {
                                let hello_res = owo_ctl::HelloResult {
                                    protocol: PROTOCOL_NAME.to_owned(),
                                    negotiated_protocol_version: PROTOCOL_VERSION,
                                    server_protocol_version: PROTOCOL_VERSION,
                                    server_min_protocol_version: MIN_PROTOCOL_VERSION,
                                    protocol_compat: None,
                                    daemon_version: "2.0.0".to_owned(),
                                    session_id: "ses_0123456789abcdef0123456789abcdef".to_owned(),
                                    max_frame_bytes: MAX_FRAME_BYTES as u32,
                                    ping_interval_ms: 15_000,
                                    idle_timeout_ms: 60_000,
                                    capabilities: vec!["commands".into(), "state".into(), "events".into()],
                                    snapshot: owo_ctl::HelloSnapshot::default(),
                                    features: vec![FEATURE_SCM_RIGHTS.into()],
                                    client_id: None,
                                    hub_epoch: Some(1),
                                };
                                let map = match serde_json::to_value(&hello_res) {
                                    Ok(Value::Object(m)) => m,
                                    _ => Map::new(),
                                };
                                write_frame(&mut stream, &Envelope::ResOk { id, result: map }, MAX_FRAME_BYTES)
                                    .map_err(|e| e.to_string())?;
                            }
                            "config.get" => {
                                let res = json!({ "config": {}, "config_rev": 1 });
                                write_frame(
                                    &mut stream,
                                    &Envelope::ResOk {
                                        id,
                                        result: res.as_object().cloned().unwrap_or_default(),
                                    },
                                    MAX_FRAME_BYTES,
                                )
                                .map_err(|e| e.to_string())?;
                            }
                            "state.watch" => {
                                let res = json!({
                                    "snapshot": [
                                        {
                                            "service_id": "print",
                                            "key": "print.x1c-lab",
                                            "payload": {
                                                "device_id": "x1c-lab",
                                                "device_name": "Bambu X1C",
                                                "state": "printing"
                                            }
                                        },
                                        {
                                            "service_id": "print",
                                            "key": "print.a1-mini",
                                            "payload": {
                                                "device_id": "a1-mini",
                                                "device_name": "A1 Mini",
                                                "state": "idle"
                                            }
                                        }
                                    ]
                                });
                                write_frame(
                                    &mut stream,
                                    &Envelope::ResOk {
                                        id,
                                        result: res.as_object().cloned().unwrap_or_default(),
                                    },
                                    MAX_FRAME_BYTES,
                                )
                                .map_err(|e| e.to_string())?;
                            }
                            "service.health" => {
                                let res = json!({
                                    "services": [{
                                        "service_id": "print",
                                        "online": health_on.load(Ordering::Acquire)
                                    }]
                                });
                                write_frame(
                                    &mut stream,
                                    &Envelope::ResOk {
                                        id,
                                        result: res.as_object().cloned().unwrap_or_default(),
                                    },
                                    MAX_FRAME_BYTES,
                                )
                                .map_err(|e| e.to_string())?;
                            }
                            "stream.open" => {
                                let m = mode.load(Ordering::Acquire);
                                if m == 1 {
                                    write_frame(
                                        &mut stream,
                                        &Envelope::ResErr {
                                            id,
                                            error: owo_ctl::ErrorObject {
                                                code: ErrorCode::Unavailable,
                                                message: "camera busy".into(),
                                                retryable: true,
                                                approval_id: None,
                                                data: None,
                                                extra: Map::new(),
                                            },
                                        },
                                        MAX_FRAME_BYTES,
                                    )
                                    .map_err(|e| e.to_string())?;
                                    continue;
                                }
                                if m == 2 {
                                    arrived.store(true, Ordering::Release);
                                    let gdl = Instant::now() + Duration::from_secs(3);
                                    while !gate.load(Ordering::Acquire)
                                        && !stop.load(Ordering::Acquire)
                                        && Instant::now() < gdl
                                    {
                                        thread::sleep(Duration::from_millis(5));
                                    }
                                }
                                let sid = next_sid;
                                next_sid = next_sid.saturating_add(1);
                                let (region, shm_fd) =
                                    owo_ctl::ShmRegion::create_unlinked(&root_dir, 4_096)
                                        .map_err(|e| e.to_string())?;
                                region
                                    .write_slot(
                                        &encode_test_owor_frame(4, 2, u64::from(sid), [9, 8, 7, 255]),
                                        0,
                                    )
                                    .map_err(|e| e.to_string())?;
                                live_regions.push(region);
                                let res = json!({
                                    "stream_id": sid,
                                    "transport": "shm",
                                    "fd_kind": "shm",
                                    "shm_bytes": 4_112
                                });
                                write_frame(
                                    &mut stream,
                                    &Envelope::ResOk {
                                        id,
                                        result: res.as_object().cloned().unwrap_or_default(),
                                    },
                                    MAX_FRAME_BYTES,
                                )
                                .map_err(|e| e.to_string())?;
                                let tag = if m == 0 {
                                    99u32.to_be_bytes()
                                } else {
                                    sid.to_be_bytes()
                                };
                                owo_ctl::send_stream_fd(stream.as_raw_fd(), &tag, shm_fd.as_fd())
                                    .map_err(|e| e.to_string())?;
                                drop(shm_fd);
                            }
                            _ => {
                                write_frame(
                                    &mut stream,
                                    &Envelope::ResOk {
                                        id,
                                        result: Map::new(),
                                    },
                                    MAX_FRAME_BYTES,
                                )
                                .map_err(|e| e.to_string())?;
                            }
                        },
                        Envelope::Notify { method, params, .. } if method == "stream.close" => {
                            let sid = params
                                .get("stream_id")
                                .and_then(Value::as_u64)
                                .and_then(|v| u32::try_from(v).ok())
                                .unwrap_or(0);
                            let reason = params
                                .get("reason")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            if let Ok(mut g) = cap_closes.lock() {
                                g.push((sid, reason));
                            }
                        }
                        _ => {}
                    }
                }
                Ok(())
            })
        };

        struct MockHarness458 {
            mock_stop: Arc<AtomicBool>,
            mux_stop: Arc<AtomicBool>,
            worker: Option<thread::JoinHandle<Result<MuxExitReason, RenderError>>>,
            mock_hub: Option<thread::JoinHandle<Result<(), String>>>,
        }
        impl Drop for MockHarness458 {
            fn drop(&mut self) {
                self.mock_stop.store(true, Ordering::Release);
                self.mux_stop.store(true, Ordering::Release);
                if let Some(h) = self.worker.take() {
                    let _ = h.join();
                }
                if let Some(h) = self.mock_hub.take() {
                    let _ = h.join();
                }
            }
        }

        let runtime = MuxRuntime::new_live(
            ManualClock::new(5_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            false,
            None,
        )?;
        let shared = Arc::new(Mutex::new(runtime));
        let mut harness = MockHarness458 {
            mock_stop: Arc::clone(&mock_stop),
            mux_stop: Arc::clone(&mux_stop),
            worker: Some({
                let sock = socket.clone();
                let rt = Arc::clone(&shared);
                let sig = Arc::clone(&mux_stop);
                thread::spawn(move || run_owod_mux_loop(&sock, rt, sig))
            }),
            mock_hub: Some(mock_hub),
        };

        assert!(wait_until_458(Duration::from_secs(3), || {
            shared
                .lock()
                .is_ok_and(|g| g.shell().print_views.contains_key("x1c-lab"))
        }));

        // Case A: SCM_RIGHTS tag mismatch fails closed with stream.close + backoff + zero attach.
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            captured_closes
                .lock()
                .is_ok_and(|c| c.iter().any(|(s, r)| *s == 77 && r == "print_shm_attach_failed"))
                && shared.lock().is_ok_and(|g| {
                    !g.is_print_shm_attached()
                        && g.print_shm_backoff.attempt() >= 1
                        && g.last_print_shm_error
                            .as_deref()
                            .is_some_and(|e| e.contains("tag mismatch"))
                })
        }));

        // Case B: stream.open ResErr on printer switch triggers backoff + surfaces error.
        open_mode.store(1, Ordering::Release);
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .shell_mut()
            .select_session("print:a1-mini"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared.lock().is_ok_and(|g| {
                !g.is_print_shm_attached()
                    && g.print_shm_backoff.attempt() >= 1
                    && g.last_print_shm_error
                        .as_deref()
                        .is_some_and(|e| e.contains("camera busy"))
            })
        }));

        // Case C: In-flight tile switch during stream.open drains FD, sends stream.close("print_tile_changed"),
        //         and incurs zero backoff penalty.
        open_mode.store(2, Ordering::Release);
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            inflight_arrived.load(Ordering::Acquire)
        }));
        let non_print_id = shared
            .lock()
            .map_err(|_| "lock")?
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.kind != crate::left_rail::SessionKind::Print)
            .map(|s| s.id.clone())
            .ok_or("missing non-print session")?;
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .shell_mut()
            .select_session(&non_print_id));
        inflight_gate.store(true, Ordering::Release);
        assert!(wait_until_458(Duration::from_secs(3), || {
            captured_closes
                .lock()
                .is_ok_and(|c| c.iter().any(|(_, r)| r == "print_tile_changed"))
        }));
        {
            let g = shared.lock().map_err(|_| "lock")?;
            assert!(!g.is_print_shm_attached());
            assert_eq!(g.print_shm_backoff.attempt(), 0);
        }

        // Case D: Normal attach, unrelated server stream.close ignored, matching server stream.close
        //         detaches with backoff & reverts viewport to CAMERA_OFFLINE_PLACEHOLDER.
        open_mode.store(3, Ordering::Release);
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared.lock().is_ok_and(|g| {
                g.is_print_shm_attached()
                    && g.shell()
                        .print_views
                        .get("x1c-lab")
                        .and_then(|v| v.camera_frame.as_ref())
                        .is_some()
            })
        }));
        let live_sid = shared
            .lock()
            .map_err(|_| "lock")?
            .print_shm_stream_id()
            .ok_or("missing live_sid")?;
        *send_server_close.lock().map_err(|_| "lock")? = Some((live_sid + 500, "unrelated"));
        thread::sleep(Duration::from_millis(80));
        assert!(shared.lock().map_err(|_| "lock")?.is_print_shm_attached());

        *send_server_close.lock().map_err(|_| "lock")? = Some((live_sid, "producer_reset"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared.lock().is_ok_and(|g| {
                !g.is_print_shm_attached()
                    && g.print_shm_backoff.attempt() >= 1
                    && g.last_print_shm_error
                        .as_deref()
                        .is_some_and(|e| e.contains("producer_reset"))
            })
        }));

        // Case E: Switch to a1-mini -> attaches cleanly -> service.health flips print online=false
        //         while tile stays focused -> stream.close("print_offline") + placeholder ->
        //         online=true -> reattaches automatically.
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .shell_mut()
            .select_session("print:a1-mini"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared
                .lock()
                .is_ok_and(|g| g.is_print_shm_attached() && g.print_shm_device_id() == Some("a1-mini"))
        }));
        let health_sid = shared
            .lock()
            .map_err(|_| "lock")?
            .print_shm_stream_id()
            .ok_or("missing health_sid")?;
        print_health_on.store(false, Ordering::Release);
        assert!(wait_until_458(Duration::from_secs(4), || {
            captured_closes
                .lock()
                .is_ok_and(|c| c.iter().any(|(s, r)| *s == health_sid && r == "print_offline"))
                && shared.lock().is_ok_and(|g| !g.is_print_shm_attached())
        }));
        {
            let mut g = shared.lock().map_err(|_| "lock")?;
            let (scene, _) = g.build_scene(1200, 800, 1.0)?;
            assert!(scene
                .texts
                .iter()
                .any(|t| t.text == crate::print_view::CAMERA_OFFLINE_PLACEHOLDER));
        }

        print_health_on.store(true, Ordering::Release);
        assert!(wait_until_458(Duration::from_secs(4), || {
            shared
                .lock()
                .is_ok_and(|g| g.is_print_shm_attached() && g.print_shm_device_id() == Some("a1-mini"))
        }));

        // Verify mock hub thread exited cleanly on stop.
        mock_stop.store(true, Ordering::Release);
        mux_stop.store(true, Ordering::Release);
        if let Some(mh) = harness.mock_hub.take() {
            mh.join().map_err(|_| "mock_hub panicked")??;
        }
        Ok(())
    }

    #[test]
    fn ticket_450_runtime_bridge_applies_ptyd_dynamic_titles_and_preserves_pinned(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root =
            std::env::temp_dir().join(format!("owo-mux-450-bridge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;

        let mut rt = MuxRuntime::new_live(
            ManualClock::new(1_000),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            false,
            Some(root.clone()),
        )?;
        let ptyd_list = json!({
            "sessions": [
                {
                    "session": {
                        "session_id": "sess-dyn",
                        "title": "shell",
                        "host_id": "local",
                        "cwd": root.display().to_string()
                    },
                    "live": true,
                    "link_state": "connected",
                    "dynamic_title": "Building release pipeline",
                    "active_command": "cargo build --release",
                    "title_pinned": false
                },
                {
                    "session": {
                        "session_id": "sess-pin",
                        "title": "Manual DB Migration",
                        "host_id": "local",
                        "cwd": root.display().to_string()
                    },
                    "live": true,
                    "link_state": "connected",
                    "dynamic_title": "zsh",
                    "title_pinned": true
                }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd_list.as_object().ok_or("obj")?));
        assert_eq!(
            rt.shell().left_rail().effective_title_for_id("sess-dyn"),
            Some("Building release pipeline")
        );
        assert!(!rt.shell().left_rail().is_session_title_pinned("sess-dyn"));
        assert_eq!(
            rt.shell().left_rail().effective_title_for_id("sess-pin"),
            Some("Manual DB Migration")
        );
        assert!(rt.shell().left_rail().is_session_title_pinned("sess-pin"));

        // Subsequent ptyd.overview update changes unpinned dynamic_title and leaves pinned intact.
        rt.pending_session_status_dirty = false;
        let overview = json!({
            "sessions": [
                {
                    "id": "sess-dyn",
                    "title": "shell",
                    "host_id": "local",
                    "live": true,
                    "link_state": "connected",
                    "dynamic_title": "Running integration tests"
                },
                {
                    "id": "sess-pin",
                    "title": "Manual DB Migration",
                    "host_id": "local",
                    "live": true,
                    "link_state": "connected",
                    "dynamic_title": "Passive Override Attempt",
                    "title_pinned": true
                }
            ]
        });
        rt.apply_ptyd_overview(overview.as_object().ok_or("obj")?);
        assert!(rt.pending_session_status_dirty);
        assert_eq!(
            rt.shell().left_rail().effective_title_for_id("sess-dyn"),
            Some("Running integration tests")
        );
        assert_eq!(
            rt.shell().left_rail().effective_title_for_id("sess-pin"),
            Some("Manual DB Migration")
        );

        // External CLI/MCP `ptyd.session_rename` via ptyd.overview updates sess.name immediately
        // instead of snapping back to stale "shell".
        rt.pending_session_status_dirty = false;
        let ext_rename_overview = json!({
            "sessions": [
                {
                    "id": "sess-dyn",
                    "title": "CLI Renamed Session",
                    "host_id": "local",
                    "live": true,
                    "link_state": "connected",
                    "dynamic_title": "Running integration tests",
                    "title_pinned": true
                }
            ]
        });
        rt.apply_ptyd_overview(ext_rename_overview.as_object().ok_or("obj")?);
        assert!(rt.pending_session_status_dirty);
        assert_eq!(
            rt.shell().left_rail().effective_title_for_id("sess-dyn"),
            Some("CLI Renamed Session")
        );
        assert!(rt.shell().left_rail().is_session_title_pinned("sess-dyn"));

        // Background attached session OSC 2 title sets pending_session_status_dirty even when the
        // active session title does not change, and live attached VT title is not downgraded by overview.
        let ptyd_bg_list = json!({
            "sessions": [
                {
                    "session": {
                        "session_id": "sess-active",
                        "title": "shell",
                        "host_id": "local",
                        "cwd": root.display().to_string()
                    },
                    "live": true,
                    "link_state": "connected"
                },
                {
                    "session": {
                        "session_id": "sess-bg",
                        "title": "shell",
                        "host_id": "local",
                        "cwd": root.display().to_string()
                    },
                    "live": true,
                    "link_state": "connected"
                }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd_bg_list.as_object().ok_or("obj")?));
        assert!(rt.shell_mut().select_session("sess-active"));
        let (mut bg_tx, bg_rx) = std::os::unix::net::UnixStream::pair()?;
        rt.shell_mut().attach_pty_stream_for_session_with_decoder(
            "sess-bg",
            bg_rx,
            crate::terminal_pane::ReplayFrameDecoder::Live,
        )?;
        rt.pending_session_status_dirty = false;
        let long_vt_title = "Investigating multi-box stream backpressure regression 450";
        std::io::Write::write_all(&mut bg_tx, format!("\x1b]2;{long_vt_title}\x07").as_bytes())?;
        let _ = rt.poll_active_terminal()?;
        assert!(
            rt.pending_session_status_dirty,
            "background session OSC 2 title change must mark pending_session_status_dirty"
        );
        assert_eq!(
            rt.shell().left_rail().effective_title_for_id("sess-bg"),
            Some(long_vt_title)
        );
        let trunc_overview = json!({
            "sessions": [
                {
                    "id": "sess-bg",
                    "title": "shell",
                    "host_id": "local",
                    "live": true,
                    "link_state": "connected",
                    "dynamic_title": "Investigating multi-box stream backpressure"
                }
            ]
        });
        rt.apply_ptyd_overview(trunc_overview.as_object().ok_or("obj")?);
        assert_eq!(
            rt.shell().left_rail().effective_title_for_id("sess-bg"),
            Some(long_vt_title),
            "truncated ptyd.overview dynamic_title must not downgrade live attached VT title"
        );

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn ticket_482_helper_approve_timeout_sweep_and_state_delta_removal(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut rt = MuxRuntime::new(
            crate::clock::UptimeClock::new(),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
            false,
        )?;
        let payload = json!({
            "approvals": [{
                "turn_id": 5,
                "approval_id": "apr_abcdef0123456789abcdef0123456789",
                "method": "confirm",
                "title": "Check",
                "message": "Proceed?"
            }],
            "count": 1
        });
        rt.apply_state_delta(
            Some("ptyd"),
            "helper.approvals",
            false,
            payload.as_object(),
        );
        assert!(rt.shell().helper_pending_approval().is_some());

        // Simulate expired in-flight PendingMuxReq::HelperApprove -> sweep must return its id.
        let mut pending = HashMap::new();
        let t0 = Instant::now();
        pending.insert(
            99,
            InFlightMuxReq {
                method: "service.call".into(),
                dst: "ptyd.helper".into(),
                req_bytes: 0,
                kind: PendingMuxReq::HelperApprove {
                    approval_id: "apr_abcdef0123456789abcdef0123456789".into(),
                    decision: "allow".into(),
                },
                sent_at: t0,
            },
        );
        let mut flags = BridgePendingFlags::default();
        let mut shm_backoff = ReconnectMachine::new(BackoffConfig::default(), 1);
        let sweep = sweep_expired_pending_reqs(
            &mut pending,
            &mut flags,
            &mut shm_backoff,
            t0 + Duration::from_secs(20),
            Duration::from_secs(15),
        );
        assert_eq!(
            sweep.helper_approvals,
            vec!["apr_abcdef0123456789abcdef0123456789".to_owned()]
        );

        // Applying timeout error unlocks retry without deleting the still-pending card.
        rt.shell_mut().apply_helper_approval_result(
            "apr_abcdef0123456789abcdef0123456789",
            Err("approval request timed out"),
        );
        assert!(rt.shell().helper_pending_approval().is_some());

        // State-delta removal clears the card cleanly.
        rt.apply_state_delta(Some("ptyd"), "helper.approvals", true, None);
        assert!(rt.shell().helper_pending_approval().is_none());
        Ok(())
    }
}
