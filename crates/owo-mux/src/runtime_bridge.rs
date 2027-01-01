//! Live and headless runtime wiring connecting [`crate::display_pack_store::DisplayPackStore`],
//! [`MuxAudioEngine`], [`FramePacer`], [`BoringShell`], [`HeadlessMuxHost`], live `owo-ptyd` PTYs,
//! and `owod` `log.subscribe` over `owod.sock` (`OwO-Workshop/owo-core-v2#12`, `#65`, `#603`,
//! `CHARTER.md` §§5, 9, 10).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::io::{self, Read as _};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use owo_ctl::agent_profile::{
    canonical_profile_id, normalize_agent_slug, parse_screen_quota_for_profile, profile_by_id,
    OscProgramStatusKind, OscProgramStatusState, ProviderQuotaReading, SessionTelemetry,
    TelemetrySource, TokenUsage, MAX_TELEMETRY_MESSAGE_BYTES,
};
pub use owo_ctl::agent_profile::{
    detect_busy_state_for_profile, parse_ctx_pct_for_profile, strip_ansi_text, AgentActivitySignal,
};
use owo_ctl::agent_registry::AgentRegistry;
use owo_ctl::is_permission_denied_io_error;
use owo_ctl::{
    generate_idempotency_key, is_security_error, wait_ready, AbilityManifest, AudioCmd,
    BackoffConfig, CaptureRequest, CaptureResult, ClientIdentity, Clock, CommandSpec,
    ConfigSetEntry, ConfigSetParams, CtlClient, CtlError, DaemonSession, ErrorCode, HelloParams,
    IdempotencyTable, InjectBatchParams, LayoutRect, PeerAuthPolicy, PeerRole, PollInterest,
    ProductDaemonRunner, ReconnectMachine, RiskTier, RunnerExit, SessionExit, SurfaceSpec,
    SyncCursor, TccDrState, TccGateBlockReason, TccGateDecision, TccProtectedFolder, TccScopeGate,
    FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
    PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use serde_json::{json, Map, Value};

use crate::audio_queue::{AudioOutputBackend, MuxAudioEngine};
use crate::caffeine::{Caffeine, Mode, Power, KEY as CAFFEINE};
use crate::clock::LiveClockCatchUp;
use crate::frame_pacing::FramePacer;
use crate::headless::HeadlessMuxHost;
use crate::host_probe::{HostProbePort, LiveMacOsHostProbe};
use crate::left_rail::{SessionLinkState, SessionStatus};
use crate::live_data::{
    build_fallback_folder_unlock_guide, current_unix_ms, extract_artifact_refs,
    extract_installed_commits, is_placeholder_cwd, map_auth_list_to_providers, map_ptyd_folders,
    map_ptyd_sessions, map_speak_dictations, parse_permissions_state_entry, parse_ptyd_link_state,
    reconcile_daemon_versions, validate_system_settings_url, workspace_name_from_cwd,
    ComponentHealthMeta, IssuesRefresh, LiveDataPoller, LiveDataUpdate, SessionPollTarget,
};
use crate::workspace_data_engine::{
    PanelProjectionContext, PanelProjectionRequest, PanelProjectionScope, ProcessCwdProbe,
    RemotePollErrorInput, RemotePollReplyInput, RemotePollStepInput, ResolvedSessionCwd,
    RootTicketsIngestInput, WorkspaceDataEngine, WorkspacePanelProjection, WorkspacePollAction,
    WorkspaceStatusIngestInput, WorkspaceStatusIngestOutcome,
};
pub use crate::workspace_data_engine::TccFolderProbe;
use crate::monitor_wire::{
    canonical_bundle_id_for_service, sanitize_telemetry_display, service_id_for_bundle,
    MuxTccProbeEntry, PermissionGuideState, PermissionHealthRow,
};
use crate::mux_control_session::{
    ConnectedMuxExit, ControlDelta, ControlTurnPollInput, MuxControlSession, TimeoutSweepDelta,
    WireFrameRecord,
};
pub use crate::mux_control_session::{
    encode_auth_shell_action, encode_buddy_shell_action, encode_mux_buddy_event,
};
use crate::mux_controller::{ControlEffect, MuxController, MuxEffects};
use crate::palette::DEFAULT_BIOME;
pub use crate::pty_pool::PollTerminalResult;
use crate::pty_pool::PtyWorkerPool;
use crate::render_target::{
    MuxRenderTarget, RenderError, RenderScene, DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH,
};
use crate::right_panel::ArtifactEntry;
use crate::screensaver::{ScreensaverState, ScreensaverStopReason, ScreensaverTrigger};
use crate::session_ledger::{
    is_valid_session_id, is_workspace_uri, lexical_paths_equal, CwdSlot, CwdUpdate,
    ExplicitUsageOutcome, LayerBOutcome, LayerBProbe, PtydCwdSync, TelemetrySlot,
};
use crate::session_presets::{parse_presets_json, CustomSessionPreset};
use crate::shell::{
    explicit_status_to_session_status, sanitize_mux_event_summary, BoringShell, BuddyAskPayload,
    ConfigUndoAction, HelperAgentRequest, HelperAgentResponse, HelperBrainSelection,
    HelperPendingApproval, LivePluginSlot, LiveRemoteHostSlot, MuxOutbox, PersistedMuxWorkspace,
    PtyShellAction, RefreshRequest, SessionVtTelemetry, ShellInjectOutcome, WindowSurfaceSeam,
    MUX_OUTPUT_REACTION_COOLDOWN_MS,
};
use crate::terminal_workspace::{
    ProgramStatusKind, ProgramStatusState, ReplayFrameDecoder, TerminalError, TerminalSession,
};
use crate::top_bar::{AuthProviderStatus, AuthProviderSummary, PendingHandoff};
use crate::{chrome_style_as_str, ChromeStyle, MonitorOverlay};

/// Canonical `owod` service identifier for `OwO Mux`.
pub const MUX_SERVICE_ID: &str = "mux";

/// Sustained quiet PTY duration before a neutral live session transitions from `Running`
/// (`working`) to `Idle` (`OwO-Workshop/owo-core-v2#192`).
pub const PTY_IDLE_TIMEOUT_MS: u64 = 12_000;

/// Quiet settle duration after an idle prompt is observed before transitioning `Running -> Idle`,
/// preventing flicker from echoed prompts mid-output.
pub const PTY_IDLE_PROMPT_SETTLE_MS: u64 = 1_500;

/// Minimum interval (`ms`) between per-session screen telemetry / reaction scans during active
/// PTY bursts; bells, OSC agent signals, and session switches bypass this throttle immediately.
const TELEMETRY_SCAN_INTERVAL_MS: u64 = 250;

/// End-to-end deadline budget (`ms`) for UI-initiated `mux.session_select` / session intent RPCs.
const SESSION_SELECT_BUDGET_MS: u64 = 2_000;

/// Maximum readable frames drained from `owod.sock` per `wait_ready` poll wakeup before yielding
/// back to outbound action flushes and shutdown checks.
pub(crate) const MAX_FRAMES_PER_POLL: usize = 64;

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
    screen: &TerminalSession,
    now_unix_ms: u64,
    include_reaction: bool,
) -> ScreenTelemetrySnapshot {
    let visible = screen.with_vt(|vt| vt.visible_lines());
    let line_refs: Vec<&str> = visible.iter().map(String::as_str).collect();
    let signal = screen
        .with_vt(|vt| vt.osc_agent_signal())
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
    pty_error: bool,
    activity_signal: AgentActivitySignal,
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

struct VtScreenFields<'a> {
    explicit_status: Option<OscProgramStatusState>,
    attention_kind: Option<OscProgramStatusKind>,
    raw_msg: Option<&'a str>,
    progress: Option<u8>,
    resume_id: Option<&'a str>,
}

fn vt_screen_status_and_fields(screen: &TerminalSession) -> VtScreenFields<'_> {
    let ps = screen.surface().last_program_status();
    let explicit_status = ps
        .map(|p| map_vt_program_status_state(p.state))
        .filter(|s| *s != OscProgramStatusState::Clear);
    let attention_kind = ps
        .filter(|p| p.state == ProgramStatusState::Blocked)
        .map(|p| map_vt_program_status_kind(p.kind))
        .filter(|k| *k != OscProgramStatusKind::None);
    let raw_msg = ps.map(|p| p.message.trim()).filter(|m| !m.is_empty());
    let suppress_stale_progress =
        ps.is_some_and(|p| matches!(p.state, ProgramStatusState::Idle | ProgramStatusState::Done));
    let progress = if suppress_stale_progress {
        None
    } else {
        ps.and_then(|p| p.progress).or_else(|| {
            screen
                .with_vt(|vt| vt.last_progress())
                .and_then(|r| r.progress)
        })
    };
    let resume_id = screen
        .surface()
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
    screen: &TerminalSession,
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

fn vt_telemetry_from_screen(
    screen: &TerminalSession,
) -> (Option<OscProgramStatusState>, SessionVtTelemetry) {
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
    for b in topic
        .bytes()
        .chain(std::iter::once(0xff))
        .chain(summary.bytes())
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub(crate) const DEFAULT_SHM_REQUEST_BYTES: u32 = 64 * 1024;
pub(crate) const PRINT_CAMERA_SHM_REQUEST_BYTES: u32 =
    owo_ctl::PRINT_CAMERA_SHM_REQUEST_BYTES as u32;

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
    pub biome: String,
    pub color_scheme: String,
    pub custom_palette: Option<Value>,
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

/// Shared monotonic clock handle backing [`MuxRuntime`] and [`WorkspaceDataEngine`].
#[derive(Debug, Clone)]
pub struct ArcClock<C: Clock>(Arc<C>);

impl<C: Clock> Clock for ArcClock<C> {
    fn now_ms(&self) -> u64 {
        self.0.now_ms()
    }

    fn sleep(&self, duration: Duration) {
        self.0.sleep(duration);
    }
}

/// The platform host supplies this adapter only for an interactive window.
pub type LinkOpener = Arc<dyn Fn(&str) -> io::Result<()> + Send + Sync>;
pub type LinkRequest = Box<dyn FnOnce() -> Result<Map<String, Value>, CtlError> + Send>;

/// Complete display-layer coordinator shared identically by windowed (`--window`) and
/// headless (`--headless`, `--headless-capture`) `owo-mux` modes.
pub struct MuxRuntime<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> {
    clock: Arc<C>,
    shell: BoringShell,
    effect_outbox: Arc<Mutex<MuxOutbox>>,
    host_effect_executor: Option<Arc<Mutex<dyn crate::mux_controller::HostEffectExecutor + Send>>>,
    audio: MuxAudioEngine<B>,
    pacer: FramePacer,
    host: HeadlessMuxHost<T, ArcClock<C>>,
    owo_home: Option<PathBuf>,
    last_loaded_pack_rev: Option<u64>,
    last_loaded_pack_index_blake3: Option<String>,
    #[cfg(test)]
    runtime_pack_reload_count: u64,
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
    session_status_dirty: bool,
    terminal_dirty: bool,
    background_terminal_bytes: usize,
    replay_bytes: HashMap<String, Vec<u8>>,
    box_wake: bool,
    hub_connection_state: HubConnectionState,
    hub_status_message: Option<String>,
    last_shm_error: Option<String>,
    print_shm_receiver: crate::print_view::PrintShmReceiver,
    print_shm_stream_id: Option<u32>,
    print_shm_device_id: Option<String>,
    print_shm_backoff: ReconnectMachine,
    print_shm_retry_after: Option<u64>,
    last_print_shm_error: Option<String>,
    corrupt_print_shm_frames: u64,
    print_shm_closes: Vec<(u32, &'static str)>,
    minigame_active: bool,
    caffeine: Caffeine,
    screensaver: ScreensaverState,
    screensaver_rpc_count: u64,
    /// `Clock`-driven owner for host metrics, workspace caches, auth providers, and TCC gating.
    workspace: WorkspaceDataEngine<Arc<dyn HostProbePort>, ArcClock<C>>,
    artifact_opens: std::collections::VecDeque<(String, PathBuf)>,
    links: Option<(PathBuf, LinkOpener)>,
    refresh_request: Option<RefreshRequest>,
    owod_refresh: bool,
    workspace_refresh: Option<(String, String)>,
    workspace_refresh_all: bool,
    discovered_component_plugins: BTreeMap<String, LivePluginSlot>,
    discovered_service_plugins: BTreeMap<String, LivePluginSlot>,
    window_stage: Option<crate::external_view::WindowStageTelemetry>,
    permission_url_opener: Option<LinkOpener>,
    ptyd_remote_hosts: BTreeMap<String, LiveRemoteHostSlot>,
    config_remote_hosts: BTreeMap<String, LiveRemoteHostSlot>,
    ptyd_box_link_states: HashMap<String, SessionLinkState>,
    last_ptyd_usage_session: Option<String>,
    ptyd_refresh: bool,
    helper_agent_runner: Arc<dyn HelperAgentRunner>,
    helper_agent_pref: HelperAgentPreference,
    helper_agent_timeout: Duration,
    helper_agent_worker: Option<HelperAgentWorker>,
    pub(crate) host_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Set once the live host calls [`Self::poll_active_terminal`] directly (e.g. AppKit main
    /// thread + `kqueue` `PtyFdWakeup`), letting `run_owod_mux_loop` skip redundant 25ms bridge
    /// PTY polls while headless/test `host_wake` observers without a PTY poll loop still drain.
    host_polls_pty: bool,
    pty_attachment_epoch: u64,
    rpc_timeouts_total: u64,
    in_flight_rpcs: u64,
    last_health_at_ms: Option<u64>,
    rpc_timeout_kinds: Vec<String>,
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

    /// Immediately releases `PreventUserIdleDisplaySleep` on macOS `com.apple.screenIsLocked`
    /// and parks background `LiveDataPoller` sampling.
    pub fn on_screen_locked(&mut self) {
        let now_ms = self.clock.now_ms();
        let phase_changed = self.screensaver.on_screen_locked(now_ms);
        let power_changed = self.refresh_caffeine();
        self.sync_live_poller_pause();
        if phase_changed || power_changed {
            self.notify_host_wake();
        }
    }

    /// Clears `com.apple.screenIsLocked`, resumes `LiveDataPoller` if the window is visible,
    /// and starts a fresh idle window.
    pub fn on_screen_unlocked(&mut self) {
        let now_ms = self.clock.now_ms();
        let unlocked = self.screensaver.on_screen_unlocked(now_ms);
        self.sync_live_poller_pause();
        if unlocked {
            let _ = self.refresh_caffeine();
            self.notify_host_wake();
        }
    }

    /// Immediately releases `PreventUserIdleDisplaySleep` on macOS display/system sleep
    /// and parks background `LiveDataPoller` sampling.
    pub fn on_display_slept(&mut self) {
        let now_ms = self.clock.now_ms();
        let phase_changed = self.screensaver.on_display_slept(now_ms);
        let power_changed = self.refresh_caffeine();
        self.sync_live_poller_pause();
        if phase_changed || power_changed {
            self.notify_host_wake();
        }
    }

    /// Clears display/system sleep latch without clearing an active `com.apple.screenIsLocked`
    /// latch and resumes `LiveDataPoller` when both visible and unlocked.
    pub fn on_display_woke(&mut self) {
        let now_ms = self.clock.now_ms();
        let woke = self.screensaver.on_display_woke(now_ms);
        self.sync_live_poller_pause();
        if woke {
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

    /// Clock-driven caffeine / screensaver cadence used by [`crate::mux_controller::MuxController::handle_tick`].
    pub fn tick_caffeine_from_clock(&mut self) -> bool {
        let (ss_changed, already_refreshed) = self.tick_screensaver_inner();
        let power_changed = if !already_refreshed && self.caffeine.needs_poll() {
            self.refresh_caffeine()
        } else {
            false
        };
        ss_changed || power_changed
    }

    /// Frame-tick screensaver/caffeine advance: skips 120 Hz IOKit power polling when the 1 Hz
    /// `run_caffeine` worker owns a live window power backend.
    pub(crate) fn tick_caffeine_or_screensaver(&mut self) -> bool {
        if self.caffeine.has_window() {
            self.tick_screensaver()
        } else {
            self.tick_caffeine_from_clock()
        }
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

    /// Constructs a minimal runtime backed by [`BoringShell`]'s single [`crate::display_pack_store::DisplayPackStore`]
    /// and a disposed [`MuxAudioEngine`].
    pub fn new(clock: C, target: T, audio_backend: B) -> Result<Self, RenderError> {
        Self::from_shell(
            clock,
            target,
            audio_backend,
            BoringShell::new(),
            Arc::new(LiveMacOsHostProbe),
        )
    }

    /// Constructs a runtime pre-seeded with the full Variant `#16` showcase workspace
    /// (`OWO` 5 sessions + `REMOTE` `prod-api` DISCONNECTED, demo terminal & 6-gauge telemetry).
    pub fn new_demo(clock: C, target: T, audio_backend: B) -> Result<Self, RenderError> {
        Self::new_demo_with_probe(clock, target, audio_backend, Arc::new(LiveMacOsHostProbe))
    }

    /// Constructs a demo runtime wired to an explicit [`HostProbePort`] from line 1 (tests/sims).
    pub fn new_demo_with_probe(
        clock: C,
        target: T,
        audio_backend: B,
        probe: Arc<dyn HostProbePort>,
    ) -> Result<Self, RenderError> {
        Self::from_shell(
            clock,
            target,
            audio_backend,
            BoringShell::with_v16_demo_workspace(),
            probe,
        )
    }

    /// Constructs a 100% live dogfooding runtime (`OwO-Workshop/owo-core-v2#95`, Pillar 6)
    /// rooted in `cwd` (defaulting to current working directory) with zero placeholder data.
    pub fn new_live(
        clock: C,
        target: T,
        audio_backend: B,
        cwd: Option<PathBuf>,
    ) -> Result<Self, RenderError> {
        Self::new_live_with_probe(
            clock,
            target,
            audio_backend,
            cwd,
            Arc::new(LiveMacOsHostProbe),
        )
    }

    /// Constructs a live runtime bound immutably to `probe` before any startup workspace probes
    /// or `LiveDataPoller` threads can run (prevents post-start probe mismatch and live FS leaks).
    pub fn new_live_with_probe(
        clock: C,
        target: T,
        audio_backend: B,
        cwd: Option<PathBuf>,
        probe: Arc<dyn HostProbePort>,
    ) -> Result<Self, RenderError> {
        Self::from_shell(
            clock,
            target,
            audio_backend,
            BoringShell::with_v16_live_workspace(cwd, None),
            probe,
        )
    }

    fn from_shell(
        clock: C,
        target: T,
        audio_backend: B,
        mut shell: BoringShell,
        probe: Arc<dyn HostProbePort>,
    ) -> Result<Self, RenderError> {
        let shared_clock = Arc::new(clock);
        let clock_init_ms = shared_clock.now_ms();
        let host = HeadlessMuxHost::new(target, ArcClock(Arc::clone(&shared_clock)));

        let mut audio = MuxAudioEngine::new(audio_backend);
        audio.register_default_buddy_cues();

        let initial_active_sid = shell.left_rail().active_session_id().to_owned();
        let initial_active_cwd = shell.active_session_cwd().to_path_buf();
        let effect_outbox = Arc::new(Mutex::new(MuxOutbox::default()));
        shell.bind_effect_outbox(Arc::clone(&effect_outbox));
        let mut workspace = WorkspaceDataEngine::new(probe, ArcClock(Arc::clone(&shared_clock)));
        workspace.set_active_workspace(initial_active_sid.clone(), initial_active_cwd.clone());
        let mut runtime = Self {
            clock: shared_clock,
            shell,
            effect_outbox,
            host_effect_executor: None,
            audio,
            pacer: FramePacer::new_promotion(),
            host,
            owo_home: None,
            last_loaded_pack_rev: None,
            last_loaded_pack_index_blake3: None,
            #[cfg(test)]
            runtime_pack_reload_count: 0,
            live_pty_session_id: None,
            selection_revision: 0,
            last_selection_action: None,
            pty_id_by_session: HashMap::new(),
            detached_pty_ids: std::collections::HashSet::new(),
            session_activity: HashMap::new(),
            last_status_active_session_id: initial_active_sid,
            pty_idle_timeout_ms: PTY_IDLE_TIMEOUT_MS,
            pty_prompt_settle_ms: PTY_IDLE_PROMPT_SETTLE_MS,
            session_status_dirty: false,
            terminal_dirty: false,
            background_terminal_bytes: 0,
            replay_bytes: HashMap::new(),
            box_wake: false,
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
            print_shm_closes: Vec::new(),
            minigame_active: false,
            caffeine: Caffeine::default(),
            screensaver: ScreensaverState::new(clock_init_ms),
            screensaver_rpc_count: 0,
            workspace,
            artifact_opens: Default::default(),
            links: None,
            refresh_request: None,
            owod_refresh: false,
            workspace_refresh: None,
            workspace_refresh_all: false,
            discovered_component_plugins: BTreeMap::new(),
            discovered_service_plugins: BTreeMap::new(),
            window_stage: None,
            permission_url_opener: None,
            ptyd_remote_hosts: BTreeMap::new(),
            config_remote_hosts: BTreeMap::new(),
            ptyd_box_link_states: HashMap::new(),
            last_ptyd_usage_session: None,
            ptyd_refresh: false,
            helper_agent_runner: Arc::new(ControlHelper::default()),
            helper_agent_pref: HelperAgentPreference::Auto,
            helper_agent_timeout: DEFAULT_HELPER_AGENT_TIMEOUT,
            helper_agent_worker: None,
            host_wake: None,
            host_polls_pty: false,
            pty_attachment_epoch: 0,
            rpc_timeouts_total: 0,
            in_flight_rpcs: 0,
            last_health_at_ms: None,
            rpc_timeout_kinds: Vec::new(),
        };
        runtime.sync_helper_agent_badge();
        Ok(runtime)
    }

    #[must_use]
    pub fn with_owo_home(mut self, root: PathBuf) -> Self {
        self.host = self.host.with_owo_home(root.clone());
        self.shell
            .set_agent_registry(AgentRegistry::load_from_owo_home(&root));
        self.owo_home = Some(root);
        self.last_loaded_pack_rev = None;
        self.last_loaded_pack_index_blake3 = None;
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

    /// Scans `$OWO_HOME/global/palettes/`, `$OWO_HOME/packs/`, and `$OWO_HOME/buddy/`
    /// for runtime palettes, biomes, buddies, and audio packs via `owo-packs`.
    pub fn reload_runtime_packs(&mut self) -> Option<crate::pack_loader::RuntimePackLoadReport> {
        let home = self.owo_home.clone()?;
        #[cfg(test)]
        {
            self.runtime_pack_reload_count = self.runtime_pack_reload_count.saturating_add(1);
        }
        let report = self.shell.load_runtime_packs_from(&home);
        let _ = self.audio.load_audio_packs_from(&home);
        self.last_loaded_pack_rev = Some(self.shell.pack_rev());
        self.sync_runtime_side_effects();
        Some(report)
    }

    /// Read-only view of the encapsulated [`WorkspaceDataEngine`].
    #[must_use]
    pub fn workspace(&self) -> &WorkspaceDataEngine<Arc<dyn HostProbePort>, ArcClock<C>> {
        &self.workspace
    }

    /// Mutable access to the encapsulated [`WorkspaceDataEngine`].
    pub fn workspace_mut(
        &mut self,
    ) -> &mut WorkspaceDataEngine<Arc<dyn HostProbePort>, ArcClock<C>> {
        &mut self.workspace
    }

    /// Overrides the local-process CWD probe seam (defaults to `proc_pidinfo`; injectable for tests).
    pub fn set_process_cwd_probe(&mut self, probe: ProcessCwdProbe) {
        self.workspace.set_process_cwd_probe_override(probe);
    }

    #[must_use]
    pub fn chrome_style(&self) -> ChromeStyle {
        self.shell.chrome_style()
    }

    #[must_use]
    pub fn show_habitat(&self) -> bool {
        self.shell.show_habitat()
    }

    #[must_use]
    pub fn habitat_active(&self) -> bool {
        self.shell.habitat_active()
    }

    #[must_use]
    pub fn active_biome_id(&self) -> &str {
        self.shell.active_biome_id()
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
            biome: self.shell.active_biome_id().to_owned(),
            color_scheme: self.shell.active_color_scheme().to_owned(),
            custom_palette: self.shell.active_custom_palette().cloned(),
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

    pub(crate) fn has_unsynced_print_dismissals(&self) -> bool {
        self.shell.has_unsynced_print_dismissals()
    }

    pub(crate) fn print_dismissal_gen(&self) -> u64 {
        self.shell.print_dismissal_gen()
    }

    pub(crate) fn persisted_workspace_applied(&self) -> bool {
        self.shell.persisted_workspace_applied()
    }

    pub(crate) fn ack_print_dismissal_overrides(&mut self, acked_gen: u64) {
        self.shell.ack_print_dismissal_overrides(acked_gen);
    }

    pub(crate) fn mark_startup_workspace_absent(&mut self) {
        self.shell.mark_startup_workspace_absent();
    }

    /// Captures the default selection and the editable PTY catalog for Control.
    #[must_use]
    pub fn persisted_session_presets_state(&self) -> PersistedSessionPresetsState {
        PersistedSessionPresetsState {
            default_session_preset: self.shell.effective_default_session_preset().to_owned(),
            session_presets: self.shell.custom_session_presets().to_vec(),
        }
    }

    /// Atomically re-keys an optimistic local session ID to the authoritative `owo-ptyd` ID
    /// across `BoringShell`, `LeftRailState`, `SessionLedger`, `synced_pty_dims`,
    /// `session_activity`, and bridge-local session maps.
    pub fn rekey_session_id(&mut self, old_id: &str, new_id: &str) -> bool {
        if !self.shell.rekey_session_id(old_id, new_id) {
            return false;
        }
        self.pty_id_by_session.remove(old_id);
        self.pty_id_by_session
            .insert(new_id.to_owned(), new_id.to_owned());
        if self.detached_pty_ids.remove(old_id) {
            self.detached_pty_ids.insert(new_id.to_owned());
        }
        if let Some(act) = self.session_activity.remove(old_id) {
            self.session_activity.insert(new_id.to_owned(), act);
        }
        if let Some(replay) = self.replay_bytes.remove(old_id) {
            self.replay_bytes.insert(new_id.to_owned(), replay);
        }
        self.workspace.rename_session(old_id, new_id);
        if self.live_pty_session_id.as_deref() == Some(old_id) {
            self.live_pty_session_id = Some(new_id.to_owned());
        }
        if self.last_status_active_session_id == old_id {
            self.last_status_active_session_id = new_id.to_owned();
        }
        if self.last_ptyd_usage_session.as_deref() == Some(old_id) {
            self.last_ptyd_usage_session = Some(new_id.to_owned());
        }
        true
    }

    /// Removes PTY tracking state for a closed session so stale IDs are never reused.
    pub fn remove_closed_pty_mapping(&mut self, ui_session_id: &str, pty_session_id: &str) {
        self.pty_id_by_session.remove(ui_session_id);
        self.pty_id_by_session.remove(pty_session_id);
        self.session_activity.remove(ui_session_id);
        self.session_activity.remove(pty_session_id);
        self.replay_bytes.remove(ui_session_id);
        self.replay_bytes.remove(pty_session_id);
        self.workspace.probed_set_cwds_mut().remove(ui_session_id);
        self.workspace.probed_set_cwds_mut().remove(pty_session_id);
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
    pub const fn is_shm_attached(&self) -> bool {
        self.shell.pack_store().is_shm_attached()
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

    /// Records coordinator telemetry published through [`Self::status`].
    pub fn record_coordinator_telemetry(
        &mut self,
        rpc_timeouts_total: u64,
        in_flight_rpcs: u64,
        last_health_at_ms: Option<u64>,
        rpc_timeout_kinds: Vec<String>,
    ) {
        self.rpc_timeouts_total = rpc_timeouts_total;
        self.in_flight_rpcs = in_flight_rpcs;
        self.last_health_at_ms = last_health_at_ms;
        if !rpc_timeout_kinds.is_empty() {
            self.rpc_timeout_kinds = rpc_timeout_kinds;
        }
    }

    pub(crate) fn lock_outbox(&self) -> std::sync::MutexGuard<'_, MuxOutbox> {
        self.effect_outbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Builds the Control `mux.open_link` request for a drained hyperlink effect.
    pub fn link_request_for_open(
        &self,
        row: u16,
        column: u16,
        session: String,
        expected: String,
    ) -> Option<LinkRequest> {
        let socket = self.links.as_ref()?.0.clone();
        Some(Box::new(move || {
            let mut client = connect_config_client(&socket, "mux-link")?;
            let params = json!({"service_id":"mux","action":"open_link","arguments":{
                "row":row,"column":column,"session":session,"expected":expected
            },"timeout_ms":500,"idempotency_key":owo_ctl::generate_idempotency_key("mux-link")});
            let Value::Object(params) = params else {
                return Err(CtlError::InvalidParams("invalid link request".into()));
            };
            client.call("service.call", params)
        }))
    }

    pub fn apply_capture_state(
        &mut self,
        state: &crate::headless::HeadlessCaptureState,
        now_ms: u64,
    ) {
        self.shell.apply_capture_state(state, now_ms);
    }

    pub fn set_anim_boot_seed(&mut self, seed: u64) {
        self.shell.set_anim_boot_seed(seed);
    }

    pub fn require_selection_control(&mut self) {
        self.shell.require_selection_control();
    }

    /// Attaches a shared [`crate::mux_controller::HostEffectExecutor`] used by headless
    /// `mux.inject` RPC dispatch to drain host effects immediately through the single-entry seam.
    pub fn set_host_effect_executor(
        &mut self,
        executor: Option<Arc<Mutex<dyn crate::mux_controller::HostEffectExecutor + Send>>>,
    ) {
        self.host_effect_executor = executor;
    }

    /// Clones the attached headless host-effect executor, if configured.
    #[must_use]
    pub fn host_effect_executor(
        &self,
    ) -> Option<Arc<Mutex<dyn crate::mux_controller::HostEffectExecutor + Send>>> {
        self.host_effect_executor.as_ref().map(Arc::clone)
    }

    /// Current runtime clock timestamp in milliseconds (same epoch used by input injection).
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Advances a frozen test clock to wall time for live `owod` loop debounce/retry.
    pub fn catch_up_live_clock(&self)
    where
        C: LiveClockCatchUp,
    {
        self.clock.catch_up_live();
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
    fn attach_live_pty_for_session_framed(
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
    fn attach_live_pty_for_session_with_replay(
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
            && !self
                .shell
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == key)
            && !self.shell.is_contextual_pty_session(&key)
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
        let is_contextual = self.shell.is_contextual_pty_session(&key);
        if !initial_bytes.is_empty() {
            if framed || is_pooled {
                self.replay_bytes.remove(&key);
            } else if self.shell.terminal().session_id() == key || key.is_empty() || is_contextual {
                if let Some(term) = self.shell.terminal_for_session_mut(&key) {
                    term.feed_replay_bytes(&initial_bytes);
                }
                self.replay_bytes.remove(&key);
            } else {
                self.replay_bytes.insert(key.clone(), initial_bytes);
            }
            self.terminal_dirty = true;
            self.session_status_dirty = true;
            let _ = self.shell.sync_terminal_titles();
        } else if framed {
            self.replay_bytes.remove(&key);
        }
        if is_contextual {
            self.terminal_dirty = true;
            self.notify_host_wake();
        }
        self.pty_id_by_session
            .insert(key.clone(), pty_session_id.clone());
        if !is_contextual {
            self.live_pty_session_id = Some(pty_session_id);
        }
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
        let (bell_count, screen_gen, activity_signal, parsed_ctx, screen_quota) = self
            .shell
            .terminal_for_session(&key)
            .map_or((0, 0, AgentActivitySignal::Neutral, None, None), |t| {
                let snap = inspect_screen_telemetry(&agent_type, t, current_unix_ms(), false);
                (
                    t.with_vt(|vt| vt.bell_count()),
                    t.with_vt(|vt| vt.generation()),
                    snap.signal,
                    snap.ctx_pct,
                    snap.quota,
                )
            });
        if let Some(pct) = parsed_ctx {
            let _ = self.shell.record_layer_a_ctx(&key, pct, now_ms);
        }
        if let Some(q) = screen_quota {
            let _ = self.shell.set_provider_quota(q, false);
        }
        let (explicit_vt_status, vt_meta) = self
            .shell
            .terminal_for_session(&key)
            .map_or((None, SessionVtTelemetry::default()), |t| {
                vt_telemetry_from_screen(t)
            });
        let _ = self.shell.set_session_vt_telemetry(&key, vt_meta);
        {
            let ledger = self.shell.session_ledger_mut();
            let _ = ledger.mark_tracked(&key);
            let _ = ledger.set_explicit_vt_status(&key, explicit_vt_status);
            let _ = ledger.set_needs_attention(&key, false);
            let _ = ledger.set_last_emitted_status(&key, None);
        }
        self.session_activity.insert(
            key,
            SessionPtyActivity {
                last_output_ms: now_ms,
                last_bell_count: bell_count,
                last_screen_generation: screen_gen,
                last_telemetry_scan_ms: None,
                telemetry_scan_dirty: false,
                ever_attached: true,
                pty_error: false,
                activity_signal,
                last_output_reaction_ms: None,
                last_output_reaction_hash: None,
            },
        );
        let _ = self.sync_live_session_statuses(0);
        self.apply_ptyd_link_states();
        self.pty_attachment_epoch = self.pty_attachment_epoch.wrapping_add(1);
        self.terminal_dirty = true;
        self.session_status_dirty = true;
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

        self.session_activity.retain(|sid, _| {
            sessions.iter().any(|(id, _, _)| id == sid)
                || self.shell.is_contextual_pty_session(sid)
        });

        let mut any_output_attributed = false;
        let mut attached_tracked: Vec<String> = Vec::new();
        let mut layer_a_ctx_updates: Vec<(String, u8, u64)> = Vec::new();
        let mut vt_meta_updates: Vec<(String, SessionVtTelemetry)> = Vec::new();
        let mut vt_status_updates: Vec<(String, Option<OscProgramStatusState>)> = Vec::new();
        let mut needs_attention_updates: Vec<(String, bool)> = Vec::new();
        let mut clear_last_emitted: Vec<String> = Vec::new();
        let mut quota_updates: Vec<ProviderQuotaReading> = Vec::new();
        let mut output_reactions: Vec<(String, &'static str, String)> = Vec::new();
        let wall_unix_ms = current_unix_ms();

        for (sid, item_disconnected, agent_type) in &sessions {
            let term = self.shell.terminal_for_session(sid);
            let has_explicit_tele = self.shell.has_explicit_session_telemetry(sid);
            let mut cur_vt_status = self
                .shell
                .session_ledger()
                .telemetry_slot(sid)
                .and_then(TelemetrySlot::explicit_vt_status);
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
                            let snap = inspect_screen_telemetry(agent_type, t, wall_unix_ms, false);
                            let (ev_st, ev_meta) = vt_telemetry_from_screen(t);
                            (
                                t.with_vt(|vt| vt.bell_count()),
                                t.with_vt(|vt| vt.generation()),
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
                            layer_a_ctx_updates.push((sid.clone(), pct, now_ms));
                        }
                    }
                    vt_meta_updates.push((sid.clone(), vt_meta));
                    vt_status_updates.push((sid.clone(), explicit_vt_status));
                    cur_vt_status = explicit_vt_status;
                    needs_attention_updates.push((sid.clone(), false));
                    clear_last_emitted.push(sid.clone());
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
                            pty_error: disconnected,
                            activity_signal: signal,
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

            if disconnected_now {
                if is_attached {
                    act.ever_attached = true;
                }
                act.pty_error = true;
                needs_attention_updates.push((sid.clone(), false));
            } else if is_attached {
                act.ever_attached = true;
                act.pty_error = false;
                attached_tracked.push(sid.clone());
            }

            if let Some(t) = term {
                let mut bell_changed = false;
                let bell_count = t.with_vt(|vt| vt.bell_count());
                if bell_count > act.last_bell_count {
                    act.last_bell_count = bell_count;
                    act.last_output_ms = now_ms;
                    any_output_attributed = true;
                    bell_changed = true;
                    act.telemetry_scan_dirty = true;
                    if sid != &active_id && !act.pty_error {
                        needs_attention_updates.push((sid.clone(), true));
                    }
                }
                let next_vt_status = vt_screen_status_and_fields(t).explicit_status;
                let vt_status_changed = next_vt_status != cur_vt_status;
                if vt_status_changed {
                    vt_status_updates.push((sid.clone(), next_vt_status));
                    // Refresh `act.activity_signal` immediately even on `polled_bytes == 0` ticks
                    // (e.g. `OSC 7501;state=clear` observed during state-delta or timer sync).
                    act.telemetry_scan_dirty = true;
                }
                if !vt_telemetry_matches_screen(self.shell.session_vt_telemetry(sid), t) {
                    let (_, next_vt_meta) = vt_telemetry_from_screen(t);
                    vt_meta_updates.push((sid.clone(), next_vt_meta));
                }

                let mut osc_changed = vt_status_changed;
                if polled_bytes > 0 {
                    let next_gen = t.with_vt(|vt| vt.generation());
                    osc_changed |= t
                        .with_vt(|vt| vt.osc_agent_signal())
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
                    act.last_screen_generation = t.with_vt(|vt| vt.generation());
                    if !act.telemetry_scan_dirty {
                        act.last_telemetry_scan_ms = None;
                    }
                }
                let immediate = bell_changed || osc_changed || switched_to_this;
                let interval_elapsed = act
                    .last_telemetry_scan_ms
                    .is_none_or(|prev| now_ms.saturating_sub(prev) >= TELEMETRY_SCAN_INTERVAL_MS);
                if act.telemetry_scan_dirty && (immediate || interval_elapsed) {
                    let snap = inspect_screen_telemetry(agent_type, t, wall_unix_ms, true);
                    act.telemetry_scan_dirty = false;
                    act.last_telemetry_scan_ms = Some(now_ms);
                    act.activity_signal = snap.signal;
                    if !has_explicit_tele {
                        if let Some(pct) = snap.ctx_pct {
                            layer_a_ctx_updates.push((sid.clone(), pct, now_ms));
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
            let target_sid =
                if self.session_activity.get(&active_id).is_some_and(|a| {
                    !a.pty_error && attached_tracked.iter().any(|id| id == &active_id)
                }) {
                    Some(active_id.clone())
                } else if attached_tracked.len() == 1 {
                    Some(attached_tracked[0].clone())
                } else {
                    None
                };
            if let Some(target) = target_sid {
                let can_scan_now = self.session_activity.get(&target).is_some_and(|a| {
                    !a.pty_error
                        && a.last_telemetry_scan_ms.is_none_or(|prev| {
                            now_ms.saturating_sub(prev) >= TELEMETRY_SCAN_INTERVAL_MS
                        })
                });
                let target_term = self
                    .shell
                    .terminal_for_session(&target)
                    .filter(|t| t.with_vt(|vt| vt.scroll_offset()) > 0);
                let is_scrolled = target_term.is_some();
                let scrolled_update = target_term.filter(|_| can_scan_now).map(|t| {
                    let agent = sessions
                        .iter()
                        .find(|(id, _, _)| id == &target)
                        .map_or("", |(_, _, a)| a.as_str());
                    inspect_screen_telemetry(agent, t, wall_unix_ms, false)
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
                                    layer_a_ctx_updates.push((target, pct, now_ms));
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

        {
            let ledger = self.shell.session_ledger_mut();
            for sid in clear_last_emitted {
                let _ = ledger.mark_tracked(&sid);
                let _ = ledger.set_last_emitted_status(&sid, None);
            }
            for (sid, vt_status) in vt_status_updates {
                let _ = ledger.mark_tracked(&sid);
                let _ = ledger.set_explicit_vt_status(&sid, vt_status);
            }
            for (sid, needs_attn) in needs_attention_updates {
                let _ = ledger.mark_tracked(&sid);
                let _ = ledger.set_needs_attention(&sid, needs_attn);
            }
            if !active_id.is_empty() {
                let _ = ledger.set_needs_attention(&active_id, false);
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
            let quiet_ms = now_ms.saturating_sub(act.last_output_ms);
            let slot = self.shell.session_ledger().telemetry_slot(sid);
            let explicit_status = slot.and_then(TelemetrySlot::effective_explicit_status);
            let needs_attention = slot.is_some_and(TelemetrySlot::needs_attention);
            let prev_emitted_status = slot.and_then(TelemetrySlot::last_emitted_status);
            let base_status = if act.pty_error {
                SessionStatus::Error
            } else if let Some(st) = explicit_status {
                st
            } else if needs_attention || act.activity_signal == AgentActivitySignal::NeedsAttention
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
            let box_link = existing_hosts
                .get(sid)
                .and_then(|h| self.ptyd_box_link_states.get(h))
                .copied();
            let (status, link_state, disconnected) = if let Some(ls) = box_link {
                let disc = ls == SessionLinkState::Disconnected || act.pty_error;
                let effective_ls = if disc {
                    SessionLinkState::Disconnected
                } else if ls == SessionLinkState::Connected
                    && existing_link_states.get(sid) == Some(&SessionLinkState::Reconnecting)
                {
                    SessionLinkState::Reconnecting
                } else {
                    ls
                };
                let st = if disc {
                    SessionStatus::Error
                } else {
                    base_status
                };
                (st, effective_ls, disc)
            } else if act.pty_error {
                (SessionStatus::Error, SessionLinkState::Disconnected, true)
            } else if existing_link_states.get(sid) == Some(&SessionLinkState::Reconnecting) {
                (base_status, SessionLinkState::Reconnecting, false)
            } else {
                (base_status, SessionLinkState::Connected, false)
            };
            if prev_emitted_status == Some(SessionStatus::Running)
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
            updates.push((sid.clone(), status, link_state, disconnected));
        }

        {
            let ledger = self.shell.session_ledger_mut();
            for (sid, status, _, _) in &updates {
                let _ = ledger.mark_tracked(sid);
                let _ = ledger.set_last_emitted_status(sid, Some(*status));
            }
        }

        let mut changed = false;
        for (sid, vt_meta) in vt_meta_updates {
            if self.shell.set_session_vt_telemetry(&sid, vt_meta) {
                changed = true;
            }
        }
        for (sid, pct, ts) in layer_a_ctx_updates {
            if self.shell.record_layer_a_ctx(&sid, pct, ts) {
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
            self.session_status_dirty = true;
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
        let bg = std::mem::take(&mut self.background_terminal_bytes);
        let was_attached = self.shell.terminal().is_attached() || self.shell.terminal().is_pooled();
        let prev_active_gen = self.shell.terminal().with_vt(|vt| vt.generation());
        match self.shell.poll_terminal_result() {
            Ok(res) => {
                let attach_changed = self.shell.terminal().is_attached() != was_attached;
                if attach_changed {
                    self.pty_attachment_epoch = self.pty_attachment_epoch.wrapping_add(1);
                    self.terminal_dirty = true;
                    self.session_status_dirty = true;
                }
                let cwd_changed = self.shell.active_session_cwd() != prev_cwd;
                if cwd_changed {
                    let active_sid = self.shell.left_rail().active_session_id().to_owned();
                    self.workspace.probed_set_cwds_mut().remove(&active_sid);
                    let _ = self.sync_active_session_scope();
                    self.session_status_dirty = true;
                }
                let title_changed = self.shell.left_rail().title_revision() != prev_title_rev;
                if title_changed {
                    self.session_status_dirty = true;
                }
                let statuses_changed =
                    self.sync_live_session_statuses_split(res.active_bytes, res.bg_bytes);
                if res.active_bytes > 0
                    || self.shell.terminal().with_vt(|vt| vt.generation()) != prev_active_gen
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
                    self.workspace.probed_set_cwds_mut().remove(&active_id);
                }
                if let Some(act) = self.session_activity.get_mut(&active_id) {
                    act.pty_error = true;
                }
                let _ = self
                    .shell
                    .session_ledger_mut()
                    .set_needs_attention(&active_id, false);
                if self.shell.terminal().is_attached() != was_attached {
                    self.pty_attachment_epoch = self.pty_attachment_epoch.wrapping_add(1);
                    self.terminal_dirty = true;
                } else if bg > 0 {
                    self.terminal_dirty = true;
                }
                self.session_status_dirty = true;
                let _ = self.sync_live_session_statuses(0);
                Err(RenderError::CommandExecution(err.to_string()))
            }
        }
    }

    pub fn poll_active_terminal(&mut self) -> Result<usize, RenderError> {
        self.poll_terminal_result()
            .map(PollTerminalResult::total_bytes)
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
            self.session_status_dirty = true;
        }
        changed
    }

    /// Polls the active PTY from the background `owod` loop without stealing `ui.dirty` or
    /// `bytes_read > 0` burst activity from the AppKit render thread.
    pub(crate) fn poll_active_terminal_from_bridge(&mut self) -> Result<usize, RenderError> {
        let _ = self.sync_active_session_scope();
        let prev_cwd = self.shell.active_session_cwd().to_path_buf();
        let prev_title_rev = self.shell.left_rail().title_revision();
        let was_attached = self.shell.terminal().is_attached() || self.shell.terminal().is_pooled();
        let prev_generation = self.shell.terminal().with_vt(|vt| vt.generation());
        match self.shell.poll_terminal_result() {
            Ok(res) => {
                let attach_changed = self.shell.terminal().is_attached() != was_attached;
                if attach_changed {
                    self.pty_attachment_epoch = self.pty_attachment_epoch.wrapping_add(1);
                }
                let cwd_changed = self.shell.active_session_cwd() != prev_cwd;
                if cwd_changed {
                    let active_sid = self.shell.left_rail().active_session_id().to_owned();
                    self.workspace.probed_set_cwds_mut().remove(&active_sid);
                    let _ = self.sync_active_session_scope();
                }
                let title_changed = self.shell.left_rail().title_revision() != prev_title_rev;
                let statuses_changed =
                    self.sync_live_session_statuses_split(res.active_bytes, res.bg_bytes);
                let active_changed = res.active_bytes > 0
                    || attach_changed
                    || self.shell.terminal().with_vt(|vt| vt.generation()) != prev_generation;
                let meta_changed =
                    res.status_changed || cwd_changed || title_changed || statuses_changed;
                if res.active_bytes > 0 {
                    self.background_terminal_bytes = self
                        .background_terminal_bytes
                        .saturating_add(res.active_bytes);
                }
                if active_changed {
                    self.terminal_dirty = true;
                }
                if active_changed || meta_changed {
                    self.session_status_dirty = true;
                    if !self.pacer.is_occluded() {
                        self.notify_host_wake();
                    }
                }
                Ok(res.total_bytes())
            }
            Err(err) => {
                let active_id = self.shell.left_rail().active_session_id().to_owned();
                if self.shell.active_session_cwd() != prev_cwd {
                    self.workspace.probed_set_cwds_mut().remove(&active_id);
                }
                if let Some(act) = self.session_activity.get_mut(&active_id) {
                    act.pty_error = true;
                }
                let _ = self
                    .shell
                    .session_ledger_mut()
                    .set_needs_attention(&active_id, false);
                if self.shell.terminal().is_attached() != was_attached {
                    self.pty_attachment_epoch = self.pty_attachment_epoch.wrapping_add(1);
                }
                self.terminal_dirty = true;
                self.session_status_dirty = true;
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
                    self.now_ms(),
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
        let status_changed =
            self.shell.set_terminal_hub_connected(true) | self.shell.set_terminal_ptyd_error(None);
        self.shell.set_calc_hub_offline(false, None);
        if self.shell.is_live_workspace() {
            let mut tele = *self.shell.telemetry();
            if tele.link_offline {
                tele.link_offline = false;
                self.shell.set_telemetry(tele);
            }
            let active_id = self.shell.left_rail().active_session_id().to_owned();
            let box_reconnecting = self
                .shell
                .left_rail()
                .active_session()
                .and_then(|s| self.ptyd_box_link_states.get(&s.host).copied())
                == Some(SessionLinkState::Reconnecting);
            if !active_id.is_empty()
                && self.shell.terminal().link_state() == SessionLinkState::Reconnecting
                && !box_reconnecting
            {
                let _ = self
                    .shell
                    .apply_session_link_state(&active_id, SessionLinkState::Connected);
            }
            self.apply_ptyd_link_states();
        }
        self.session_status_dirty = true;
        if status_changed {
            self.notify_host_wake();
        }
    }

    /// Transitions `SessionControl` to disconnected (`Offline`) and surfaces a visible
    /// `"Reconnecting to OwO…"` status in UI and `mux.status` state.
    pub fn set_hub_reconnecting(&mut self, message: impl Into<String>) {
        self.shell.require_selection_control();
        self.hub_connection_state = HubConnectionState::Reconnecting;
        let msg = message.into();
        self.shell.set_calc_hub_offline(true, Some(msg.clone()));
        self.hub_status_message = Some(msg);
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
        self.session_status_dirty = true;
        if status_changed {
            self.notify_host_wake();
        }
    }

    /// Marks the `owod` hub connection permanently halted on a host-security violation.
    pub fn set_hub_security_halted(&mut self, message: impl Into<String>) {
        self.shell.require_selection_control();
        self.hub_connection_state = HubConnectionState::SecurityHalted;
        let msg = message.into();
        self.shell.set_calc_hub_offline(true, Some(msg.clone()));
        self.hub_status_message = Some(msg);
        let status_changed = self.shell.set_terminal_hub_connected(false)
            | self.shell.set_terminal_ptyd_available(false);
        self.session_status_dirty = true;
        if status_changed {
            self.notify_host_wake();
        }
    }

    /// Updates whether the `ptyd` service is currently advertised/online on `owod`.
    pub fn set_ptyd_available(&mut self, available: bool) {
        if self.shell.set_terminal_ptyd_available(available) {
            self.session_status_dirty = true;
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
            self.session_status_dirty = true;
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
            self.session_status_dirty = true;
        }
    }

    /// Queues a `ptyd.box_wake` RPC to fire on the next hub loop tick (e.g. after macOS sleep/wake).
    pub fn request_box_wake(&mut self) {
        self.box_wake = true;
        self.session_status_dirty = true;
    }

    /// Drains any pending macOS wake -> `ptyd.box_wake` trigger only when `ready` (`ptyd_seen`),
    /// preserving the request across reconnects until `owo-ptyd` is available.
    pub fn take_box_wake_requested_if(&mut self, ready: bool) -> bool {
        if !ready {
            return false;
        }
        std::mem::take(&mut self.box_wake)
    }

    pub fn write_active_terminal(&mut self, bytes: &[u8]) -> Result<usize, RenderError> {
        match self.shell.send_terminal_input(bytes) {
            Ok(written) => Ok(written),
            Err(err) => {
                if matches!(err, TerminalError::Io(_)) {
                    let active_id = self.shell.left_rail().active_session_id().to_owned();
                    if let Some(act) = self.session_activity.get_mut(&active_id) {
                        act.pty_error = true;
                    }
                    let _ = self
                        .shell
                        .session_ledger_mut()
                        .set_needs_attention(&active_id, false);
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
        self.shell
            .pack_store_mut()
            .attach_shm_fd(fd)
            .map_err(|e| RenderError::CommandExecution(e.to_string()))?;
        if self.shell.is_live_workspace() {
            self.shell.monitor_wire_mut().set_live_shm_attached(true);
        }
        Ok(())
    }

    pub fn detach_shm(&mut self) {
        self.shell.pack_store_mut().detach_shm();
        if self.shell.is_live_workspace() {
            self.shell.monitor_wire_mut().set_live_shm_attached(false);
        }
    }

    #[must_use]
    pub fn is_print_shm_attached(&self) -> bool {
        self.print_shm_receiver.is_attached()
    }

    pub(crate) const fn print_shm_stream_id(&self) -> Option<u32> {
        self.print_shm_stream_id
    }

    pub(crate) fn print_shm_device_id(&self) -> Option<&str> {
        self.print_shm_device_id.as_deref()
    }

    const fn print_shm_retry_after(&self) -> Option<u64> {
        self.print_shm_retry_after
    }

    pub(crate) fn reset_print_shm_backoff(&mut self) {
        self.print_shm_backoff.on_handshake_complete();
        self.print_shm_retry_after = None;
    }

    pub(crate) fn set_last_print_shm_error(&mut self, err: Option<String>) {
        if self.last_print_shm_error != err {
            self.last_print_shm_error = err;
            self.session_status_dirty = true;
        }
    }

    pub(crate) fn record_print_shm_failure(&mut self, err: String) {
        let delay = self.print_shm_backoff.on_failure();
        self.print_shm_retry_after = Some(
            self.clock
                .now_ms()
                .saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)),
        );
        self.last_print_shm_error = Some(err);
        self.session_status_dirty = true;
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
                if let Some(prev_view) = self.shell.surfaces_mut().print_view_mut(prev_dev) {
                    prev_view.camera_frame = None;
                }
            }
        }
        let replaced = self
            .print_shm_stream_id
            .replace(stream_id)
            .filter(|&old| old != stream_id);
        self.print_shm_device_id = Some(device_id);
        self.session_status_dirty = true;
        let _ = self.poll_print_shm();
        Ok(replaced)
    }

    pub fn detach_print_shm(&mut self) -> Option<u32> {
        self.print_shm_receiver.detach();
        if let Some(dev_id) = self.print_shm_device_id.take() {
            if let Some(view) = self.shell.surfaces_mut().print_view_mut(&dev_id) {
                if view.camera_frame.take().is_some() {
                    self.session_status_dirty = true;
                }
            }
        }
        self.print_shm_stream_id.take()
    }

    fn take_print_shm_closes(&mut self) -> Vec<(u32, &'static str)> {
        std::mem::take(&mut self.print_shm_closes)
    }

    /// Polls the attached `print_camera` `ShmRegion` seqlock and updates
    /// `SurfaceRegistry` print-view `camera_frame` for the attached device. Backoff resets only
    /// on a valid decoded `OWOR` frame so persistent malformed streams escalate backoff;
    /// malformed payloads fail closed by detaching, clearing `camera_frame` back to
    /// `CAMERA_OFFLINE_PLACEHOLDER`, and queuing `stream.close`.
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
                if let Some(view) = self.shell.surfaces_mut().print_view_mut(dev_id) {
                    view.camera_frame = Some(frame);
                    self.session_status_dirty = true;
                    true
                } else {
                    false
                }
            }
            crate::print_view::PrintShmPoll::Malformed => {
                self.corrupt_print_shm_frames = self.corrupt_print_shm_frames.saturating_add(1);
                if let Some(sid) = self.detach_print_shm() {
                    self.print_shm_closes.push((sid, "malformed_owor_frame"));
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
        let _ = self.reload_runtime_packs();
        if self.owo_home.is_some() {
            self.last_loaded_pack_rev = Some(pack_rev);
        }
    }

    pub fn set_buddy_enabled(&mut self, enabled: bool) {
        self.shell.set_buddy_enabled(enabled);
        if !enabled && self.shell.is_live_workspace() {
            self.shell.monitor_wire_mut().set_live_shm_attached(false);
        }
    }

    fn sync_runtime_side_effects(&mut self) {
        let settings_audio = self.shell.settings().display_audio();
        if self.audio.display_audio_enabled() != settings_audio {
            self.audio.set_display_audio_enabled(settings_audio);
        }
        self.pacer.set_reduce_motion(self.shell.reduce_motion());
    }

    /// Starts the non-blocking background [`LiveDataPoller`] thread for live host metrics and
    /// local agent telemetry, wired to this runtime's [`HostProbePort`] and [`Clock`].
    pub fn start_live_poller(&mut self)
    where
        C: Send + Sync + 'static,
    {
        if !self.workspace.has_live_poller() {
            let cwd = self.shell.active_session_cwd().to_path_buf();
            let active_sid = self.shell.left_rail().active_session_id().to_owned();
            let probe = Arc::clone(self.workspace.probe());
            let clock = Arc::clone(&self.clock) as Arc<dyn Clock + Send + Sync>;
            let wake = self.host_wake.clone();
            let paused = self.pacer.is_occluded() || self.screensaver.is_display_blocked();
            self.workspace
                .ensure_live_poller_started(probe, clock, active_sid, cwd, wake, paused);
        }
    }

    /// Starts (or replaces) the background [`LiveDataPoller`] with an explicit [`HostProbePort`]
    /// and custom metrics cadence (tests).
    pub fn start_live_poller_with_probe(
        &mut self,
        probe: Arc<dyn HostProbePort>,
        poll_workspace: bool,
        metrics_interval: Duration,
    ) where
        C: Send + Sync + 'static,
    {
        let wake = self.host_wake.clone();
        let paused = self.pacer.is_occluded() || self.screensaver.is_display_blocked();
        let poller = LiveDataPoller::spawn_with_init(
            probe,
            Arc::clone(&self.clock) as Arc<dyn Clock + Send + Sync>,
            crate::live_data::LivePollerInit {
                tcc_gate: self.workspace.tcc_gate().clone(),
                poll_workspace,
                metrics_interval,
                paused,
                single_owner_online: (self.workspace.authd_online(), false),
                active_workspace: None,
                ticket_workspaces: Vec::new(),
                artifacts_dir: self.workspace.artifacts_dir().to_owned(),
                session_targets: Vec::new(),
                wake_callback: wake,
            },
        );
        self.workspace.replace_live_poller(poller, paused);
    }

    /// Bind terminal activation to the window's own Control hub. Headless by default.
    pub fn set_link_opener(&mut self, socket: PathBuf, opener: LinkOpener) {
        self.links = Some((socket, opener));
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

    fn apply_workspace_projection(
        &mut self,
        projection: WorkspacePanelProjection,
        scope: PanelProjectionScope,
    ) -> bool {
        let is_live = self.shell.is_live_workspace();
        let unlock_target = projection.unlock_refresh_target.clone();
        let rp = self.shell.right_panel_mut();
        let changed = rp.apply_workspace_projection(projection, scope);
        if changed {
            let label = rp.tickets_updated_label();
            self.workspace.set_last_tickets_updated_label(Some(label));
        }
        if is_live {
            if let Some(target) = unlock_target {
                self.workspace_refresh = Some(target);
                self.workspace_refresh_all = true;
                self.trigger_live_refresh();
            }
        }
        changed
    }

    fn capture_panel_projection_inputs(
        &self,
    ) -> (
        Vec<crate::workspace_data_engine::TicketSessionDescriptor>,
        String,
        u64,
        Option<String>,
        bool,
    ) {
        let descriptors = self.shell.workspace_session_descriptors();
        let active_sid = self.shell.left_rail().active_session_id().to_owned();
        let title_revision = self.shell.left_rail().title_revision();
        let prev_empty = self.shell.right_panel().tickets_empty_reason.clone();
        let was_showing_tcc = self.shell.right_panel().is_showing_tcc_card();
        (
            descriptors,
            active_sid,
            title_revision,
            prev_empty,
            was_showing_tcc,
        )
    }

    fn project_and_apply_workspace_panel(
        &mut self,
        newly_unlocked_folders: Option<&BTreeSet<TccProtectedFolder>>,
        reconcile_active_tcc: bool,
        force_fallback_empty: bool,
        reset_artifact_preview: bool,
        scope: PanelProjectionScope,
    ) -> bool {
        let (descriptors, active_sid, title_revision, prev_empty, was_showing_tcc) =
            self.capture_panel_projection_inputs();
        let proj = self.workspace.project_panel(PanelProjectionRequest {
            ctx: PanelProjectionContext {
                sessions: &descriptors,
                active_session_id: &active_sid,
                title_revision,
                prev_tickets_empty_reason: prev_empty.as_deref(),
                was_showing_tcc_card: was_showing_tcc,
            },
            newly_unlocked_folders,
            reconcile_active_tcc,
            force_fallback_empty,
            reset_artifact_preview,
        });
        self.apply_workspace_projection(proj, scope)
    }

    fn apply_workspace_status_outcome(&mut self, outcome: WorkspaceStatusIngestOutcome) {
        if !outcome.accepted {
            return;
        }
        if outcome.auth_providers_updated {
            self.sync_live_auth_providers();
        }
        for reading in outcome.quotas {
            let _ = self.shell.set_provider_quota(reading, false);
        }
        let is_live = self.shell.is_live_workspace();
        if outcome.tcc_state_changed {
            self.refresh_monitor_health_and_surfaces();
            if !is_live {
                if let Some(proj) = outcome.projection {
                    let _ =
                        self.apply_workspace_projection(proj, PanelProjectionScope::TicketsOnly);
                }
            }
        } else if let Some(proj) = outcome.projection {
            let scope = if is_live {
                PanelProjectionScope::Full
            } else {
                PanelProjectionScope::TicketsOnly
            };
            let _ = self.apply_workspace_projection(proj, scope);
        }
        if let Some(note) = outcome.ticket_notification {
            self.shell
                .notify_ticket_update(note.completed, &note.title, self.clock.now_ms());
        }
    }

    fn is_local_connected_session(&self, session_id: &str) -> bool {
        if self.detached_pty_ids.contains(session_id) {
            return false;
        }
        self.shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == session_id)
            .is_none_or(|s| self.shell.is_local_session_host(&s.host) && !s.is_disconnected())
    }

    fn replay_in_flight_set_cwds(&mut self, in_flight: &HashMap<String, String>) -> bool {
        let active_id = self.shell.left_rail().active_session_id().to_owned();
        let mut replayed_active = false;
        for (sid, cwd) in in_flight {
            if self.workspace.probed_set_cwds_mut().contains_key(sid) {
                continue;
            }
            if !self
                .shell
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == *sid)
            {
                continue;
            }
            self.shell.ensure_ledger_tracked(sid);
            let _ = self.shell.session_ledger_mut().record_explicit_ptyd_cwd(
                sid,
                PathBuf::from(cwd),
                None,
            );
            if sid == &active_id {
                replayed_active = true;
            }
        }
        if replayed_active {
            let _ = self.sync_active_session_scope();
        }
        replayed_active
    }

    /// Drains shell-queued PTY actions merged with coalesced live-CWD `SetSessionCwd` actions
    /// (giving authoritative shell OSC 7 ownership precedence over probed CWDs).
    pub(crate) fn drain_pty_actions(&mut self) -> Vec<PtyShellAction> {
        let mut actions = self.shell.take_pty_actions();
        for action in &actions {
            if let PtyShellAction::SetSessionCwd { session_id, .. } = action {
                self.workspace.probed_set_cwds_mut().remove(session_id);
            }
        }
        for (session_id, cwd) in self.workspace.probed_set_cwds_mut().drain() {
            actions.push(PtyShellAction::SetSessionCwd { session_id, cwd });
        }
        actions
    }

    fn sync_active_session_scope(&mut self) -> bool {
        if let Some(replay) = self
            .replay_bytes
            .remove(self.shell.left_rail().active_session_id())
        {
            self.shell.terminal_mut().feed_replay_bytes(&replay);
            let _ = self.shell.sync_terminal_titles();
            let sid = self.shell.left_rail().active_session_id();
            if let Some(act) = self.session_activity.get_mut(sid) {
                act.telemetry_scan_dirty = true;
            }
            self.terminal_dirty = true;
            self.session_status_dirty = true;
        }
        let session_changed =
            self.workspace.active_panel_session_id() != self.shell.left_rail().active_session_id();
        if !session_changed {
            let (accepts_pty, active_ws_cwd) = self.shell.active_session_workspace_input();
            let tickets_cwd = self
                .workspace
                .effective_tickets_cwd_for_session_cached(accepts_pty, active_ws_cwd);
            let effective_panel_cwd = tickets_cwd.unwrap_or_else(|| self.shell.active_session_cwd());
            if self.workspace.active_panel_cwd() == effective_panel_cwd {
                if !self.shell.is_live_workspace() {
                    return false;
                }
                let title_rev = self.shell.left_rail().title_revision();
                let active_sid = self.shell.left_rail().active_session_id();
                if !self.workspace.is_projection_dirty(
                    active_sid,
                    title_rev,
                    self.shell.workspace_session_fp_iter(),
                ) {
                    return false;
                }
                return self.project_and_apply_workspace_panel(
                    None,
                    false,
                    false,
                    false,
                    PanelProjectionScope::Full,
                );
            }
        }

        let active_sid = self.shell.left_rail().active_session_id().to_owned();
        let mut active_cwd = self.shell.active_session_cwd().to_path_buf();
        if session_changed {
            let is_local_connected = self.is_local_connected_session(&active_sid);
            let osc7_owned = self
                .shell
                .session_ledger()
                .cwd_slot(&active_sid)
                .is_some_and(CwdSlot::is_osc7_owned);
            if is_local_connected && !osc7_owned && !is_workspace_uri(&active_cwd) {
                let child_pid = self
                    .workspace
                    .ptyd_session_targets()
                    .iter()
                    .find(|t| t.session_id == active_sid)
                    .and_then(|t| t.child_pid);
                if let Some(probed) = child_pid.and_then(|pid| self.workspace.probe_process_cwd(pid))
                {
                    let _ = self.shell.session_ledger_mut().mark_tracked(&active_sid);
                    if let CwdUpdate::Changed {
                        cwd,
                        should_sync_ptyd,
                    } = self.shell.session_ledger_mut().record_live_probe_cwd_with(
                        &active_sid,
                        &probed,
                        true,
                        paths_same_dir,
                    ) {
                        if should_sync_ptyd {
                            self.workspace
                                .probed_set_cwds_mut()
                                .insert(active_sid.clone(), cwd.to_string_lossy().into_owned());
                        }
                        active_cwd = cwd;
                    }
                }
            }
        }
        let (accepts_pty, active_ws_cwd) = self.shell.active_session_workspace_input();
        let tickets_cwd = self
            .workspace
            .effective_tickets_cwd_for_session_cached(accepts_pty, active_ws_cwd)
            .map(Path::to_path_buf);
        let effective_panel_cwd = tickets_cwd.clone().unwrap_or(active_cwd);

        if let Some(ref eff_cwd) = tickets_cwd {
            self.workspace
                .set_active_workspace(active_sid, eff_cwd.clone());
        } else {
            self.workspace
                .set_active_panel_scope_only(active_sid, effective_panel_cwd);
        }
        let live_ids: std::collections::HashSet<&str> = self
            .shell
            .left_rail()
            .sessions()
            .iter()
            .map(|s| s.id.as_str())
            .collect();
        self.workspace.retain_live_sessions(&live_ids);

        if !self.shell.is_live_workspace() {
            return false;
        }

        let _ = self.project_and_apply_workspace_panel(
            None,
            true,
            true,
            true,
            PanelProjectionScope::Full,
        );
        true
    }

    /// Immediately wakes [`LiveDataPoller`] (non-blocking) and requests an immediate `owod`
    /// `service.health` / `auth.list` / `ptyd.session_list` sync on the next bridge tick.
    pub fn trigger_live_refresh(&mut self) {
        self.workspace.trigger_refresh();
        self.owod_refresh = true;
    }

    /// Drains the `owod` immediate-sync flag set by [`Self::trigger_live_refresh`] / `Cmd+R`.
    pub fn take_owod_refresh_requested(&mut self) -> bool {
        std::mem::take(&mut self.owod_refresh)
    }

    /// Drains any pending user refresh / binary hot-reload request observed during `inject`.
    pub fn take_refresh_request(&mut self) -> Option<RefreshRequest> {
        let queued = self.refresh_request.take();
        let shell_req = self.lock_outbox().refresh.take();
        match (queued, shell_req) {
            (Some(RefreshRequest::ForceBinaryReload), _)
            | (_, Some(RefreshRequest::ForceBinaryReload)) => {
                Some(RefreshRequest::ForceBinaryReload)
            }
            (Some(req), _) | (_, Some(req)) => Some(req),
            (None, None) => None,
        }
    }

    /// Takes a pending binary reload without consuming a live refresh.
    pub fn take_force_binary_reload(&mut self) -> bool {
        if self.refresh_request == Some(RefreshRequest::ForceBinaryReload) {
            self.refresh_request = None;
            true
        } else {
            false
        }
    }

    /// Takes a pending live refresh without consuming a binary reload.
    pub fn take_live_refresh_request(&mut self) -> bool {
        if self.refresh_request == Some(RefreshRequest::LiveRefresh) {
            self.refresh_request = None;
            true
        } else {
            false
        }
    }

    fn handle_shell_refresh_request(&mut self, req: RefreshRequest) {
        self.refresh_request = match (self.refresh_request, req) {
            (Some(RefreshRequest::ForceBinaryReload), _)
            | (_, RefreshRequest::ForceBinaryReload) => Some(RefreshRequest::ForceBinaryReload),
            (_, RefreshRequest::LiveRefresh) => Some(RefreshRequest::LiveRefresh),
        };
        if req == RefreshRequest::LiveRefresh {
            // Only an explicit user action may start the external probe.
            let active_sid = self.shell.left_rail().active_session_id().to_owned();
            let descriptors = self.shell.workspace_session_descriptors();
            if let Some(target) = self
                .workspace
                .plan_explicit_refresh(&descriptors, &active_sid)
            {
                self.workspace_refresh = Some(target);
                self.workspace_refresh_all = true;
            } else {
                self.workspace_refresh = None;
                self.workspace_refresh_all = false;
                if self.shell.is_live_workspace() {
                    let _ = self.project_and_apply_workspace_panel(
                        None,
                        false,
                        false,
                        false,
                        PanelProjectionScope::Full,
                    );
                }
            }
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
                    self.owod_refresh = true;
                }
            }
        }
        changed
    }

    fn apply_live_root_tickets(
        &mut self,
        session_id: Option<&str>,
        cwd: &Path,
        refresh: IssuesRefresh,
        updated_unix_ms: u64,
    ) {
        let (descriptors, active_sid, title_revision, prev_empty, was_showing_tcc) =
            self.capture_panel_projection_inputs();
        let target_sid = session_id.unwrap_or(&active_sid);
        let (proj, note) = self.workspace.ingest_root_tickets(RootTicketsIngestInput {
            target_sid,
            cwd,
            refresh,
            updated_unix_ms,
            failed: false,
            refreshing: false,
            ctx: PanelProjectionContext {
                sessions: &descriptors,
                active_session_id: &active_sid,
                title_revision,
                prev_tickets_empty_reason: prev_empty.as_deref(),
                was_showing_tcc_card: was_showing_tcc,
            },
        });
        let scope = if self.shell.is_live_workspace() {
            PanelProjectionScope::Full
        } else {
            PanelProjectionScope::TicketsOnly
        };
        let _ = self.apply_workspace_projection(proj, scope);
        if let Some(note) = note {
            self.shell
                .notify_ticket_update(note.completed, &note.title, self.clock.now_ms());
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
                self.workspace.set_session_workspace_files(active_sid, files);
                let scope = if self.shell.is_live_workspace() {
                    PanelProjectionScope::Full
                } else {
                    PanelProjectionScope::ArtifactsOnly
                };
                let _ = self.project_and_apply_workspace_panel(None, false, false, false, scope);
            }
            LiveDataUpdate::SessionArtifacts {
                session_id, files, ..
            } => {
                let is_active = session_id == self.shell.left_rail().active_session_id();
                self.workspace.set_session_workspace_files(session_id, files);
                if is_active {
                    let scope = if self.shell.is_live_workspace() {
                        PanelProjectionScope::Full
                    } else {
                        PanelProjectionScope::ArtifactsOnly
                    };
                    let _ =
                        self.project_and_apply_workspace_panel(None, false, false, false, scope);
                }
            }
            LiveDataUpdate::GithubIssues {
                cwd,
                refresh,
                updated_unix_ms,
            } => self.apply_live_root_tickets(None, &cwd, refresh, updated_unix_ms),
            LiveDataUpdate::SessionGithubIssues {
                session_id,
                cwd,
                refresh,
                updated_unix_ms,
            } => self.apply_live_root_tickets(Some(&session_id), &cwd, refresh, updated_unix_ms),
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
                if let Some(probed) = live_cwd.filter(|p| p.is_absolute() && !is_placeholder_cwd(p))
                {
                    let is_local_connected = self.is_local_connected_session(&session_id);
                    if is_local_connected {
                        self.shell.ensure_ledger_tracked(&session_id);
                        match self.shell.session_ledger_mut().record_live_probe_cwd_with(
                            &session_id,
                            &probed,
                            true,
                            paths_same_dir,
                        ) {
                            CwdUpdate::Changed {
                                cwd,
                                should_sync_ptyd,
                            } => {
                                if should_sync_ptyd {
                                    self.workspace.probed_set_cwds_mut().insert(
                                        session_id.clone(),
                                        cwd.to_string_lossy().into_owned(),
                                    );
                                }
                                if session_id == self.shell.left_rail().active_session_id() {
                                    let _ = self.sync_active_session_scope();
                                }
                            }
                            CwdUpdate::Ignored => {
                                self.workspace.probed_set_cwds_mut().remove(&session_id);
                            }
                            CwdUpdate::Unchanged => {}
                        }
                    }
                }
                let current_agent_slug = self
                    .shell
                    .left_rail()
                    .sessions()
                    .iter()
                    .find(|s| s.id == session_id)
                    .map_or("shell", |s| s.agent_type.as_str())
                    .to_owned();
                let now_ms = self.clock.now_ms();
                let outcome = self.shell.apply_layer_b_probe(
                    &session_id,
                    LayerBProbe {
                        current_agent_slug: &current_agent_slug,
                        probed_agent_profile: &agent_profile,
                        probed_ctx_pct: ctx_pct,
                        now_ms,
                    },
                    |term, canonical| {
                        inspect_screen_telemetry(canonical, term, current_unix_ms(), false).ctx_pct
                    },
                );
                if matches!(outcome, LayerBOutcome::IgnoredExplicitActive) {
                    return;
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
        self.workspace.set_tcc_home_override(home);
    }

    /// Overrides the single-directory TCC unlock probe (`std::fs::read_dir`) for deterministic
    /// tests without triggering real macOS TCC popups.
    pub fn set_tcc_folder_probe(&mut self, probe: TccFolderProbe) {
        self.workspace.set_tcc_folder_probe_override(probe);
    }

    fn tcc_folder_probe(&self) -> TccFolderProbe {
        self.workspace.tcc_folder_probe_handle()
    }

    /// Resolves the active session's own workspace directory, returning `None` for non-PTY
    /// surfaces (`ExternalApp`, `Print`, `RegisteredSurface`) that do not own a repo CWD.
    pub(crate) fn effective_tickets_cwd(&self) -> Option<PathBuf> {
        let (accepts_pty, cwd) = self.shell.active_session_workspace_input();
        self.workspace
            .effective_tickets_cwd_for_session(accepts_pty, cwd)
            .map(Path::to_path_buf)
    }

    /// Returns a read-only view of this runtime's macOS TCC scope circuit breaker.
    #[must_use]
    pub fn tcc_gate(&self) -> &TccScopeGate {
        self.workspace.tcc_gate()
    }

    /// Enables or disables the one-shot startup `auth.perm_audit` fallback when
    /// `auth:permissions.local` arrives without an audited `dev.owo.mux` code-signing row.
    /// Enabled by default in production; hermetic parity tests isolating manual button clicks
    /// can disable it explicitly.
    pub fn set_auto_perm_audit_fallback(&mut self, enabled: bool) {
        self.workspace.set_auto_perm_audit_fallback(enabled);
    }

    /// Returns `true` when `auth_permissions_local` already contains an audited DR verdict for
    /// `dev.owo.mux` (`dr_stable.is_some()` with verified stable, fingerprint, or `code_signing` row).
    pub(crate) fn has_audited_mux_dr(&self) -> bool {
        self.workspace.has_audited_mux_dr()
    }

    /// Updates single-owner consolidation flags on [`WorkspaceDataEngine`] and any background poller.
    pub(crate) fn set_single_owner_online(&mut self, auth_online: bool, ptyd_online: bool) {
        self.workspace
            .set_single_owner_online(auth_online, ptyd_online);
    }

    /// Checks and records TCC gating for `path` without performing any filesystem syscalls.
    pub(crate) fn gate_workspace_path(&mut self, path: &Path) -> TccGateDecision {
        self.workspace.gate_workspace_path(path)
    }

    /// Surfaces a paused/latched TCC folder scope into [`WorkspaceDataEngine`], Right Panel
    /// projection, and `⌘M` System Health / Settings permissions list so `#451`'s UI can offer
    /// one-click Unlock.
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
        let changed = self
            .workspace
            .record_tcc_scope_paused(cwd, folder, reason, false);
        let needs_active_card = self.shell.is_live_workspace()
            && session_id == self.shell.left_rail().active_session_id()
            && self.shell.right_panel().tcc_card().is_none()
            && self
                .effective_tickets_cwd()
                .as_deref()
                .is_some_and(|eff| lexical_paths_equal(eff, cwd));
        if changed || needs_active_card {
            self.refresh_monitor_health_and_surfaces();
        }
    }

    /// Explicitly resets/unlocks a latched TCC folder scope (only when `dr_stable == true`),
    /// propagating the reset to [`WorkspaceDataEngine`] and refreshing `⌘M` Health surfaces.
    pub fn unlock_tcc_scope(&mut self, folder: TccProtectedFolder) -> bool {
        let unlocked = self.workspace.unlock_tcc_scope(folder);
        if unlocked {
            self.refresh_monitor_health_and_surfaces();
        }
        unlocked
    }

    /// Non-blocking drain of [`WorkspaceDataEngine`] / [`LiveDataPoller`] updates into shell state.
    /// Returns `true` if any metric, file list, issue list, Helper reply, or live session status changed.
    pub fn poll_live_data(&mut self) -> bool {
        let helper_changed = self.poll_helper_agent();
        let scope_changed = self.sync_active_session_scope();
        let print_shm_changed = self.poll_print_shm();
        let mut status_changed = self.sync_live_session_statuses(0)
            | std::mem::take(&mut self.session_status_dirty)
            | std::mem::take(&mut self.terminal_dirty)
            | helper_changed
            | scope_changed
            | print_shm_changed;
        let tickets_visible = self.shell.right_panel().open_ticket_idx.is_some()
            || (self.shell.right_panel().is_open
                && self.shell.right_panel().active_tab
                    == crate::right_panel::RightPanelTab::Tickets);
        if tickets_visible && self.shell.right_panel().tickets_updated_unix_ms.is_some() {
            let label = self.shell.right_panel().tickets_updated_label();
            if self.workspace.last_tickets_updated_label() != Some(label.as_str()) {
                self.workspace.set_last_tickets_updated_label(Some(label));
                status_changed = true;
            }
        }
        let updates = self.workspace.drain_updates();
        if updates.is_empty() {
            return status_changed;
        }
        for update in updates {
            self.apply_live_data_update(update);
        }
        true
    }

    /// Updates window occlusion/hidden state on both the frame pacer and [`WorkspaceDataEngine`]
    /// so minimized/hidden Mux burns `0.0%` idle CPU (`#596`).
    fn sync_live_poller_pause(&mut self) {
        let paused = self.pacer.is_occluded() || self.screensaver.is_display_blocked();
        self.workspace.set_paused(paused);
    }

    pub fn set_window_occluded(&mut self, occluded: bool) {
        self.pacer.set_occluded(occluded);
        self.sync_live_poller_pause();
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
            let snap = self.shell.monitor_wire_mut().snapshot_mut();
            snap.cpu_cores = cpu_sample.per_core;
            snap.cpu_p_core_count = cpu_sample.p_core_count;
            snap.cpu_e_core_count = cpu_sample.e_core_count;
            snap.cpu_p_core_pct = cpu_sample.p_core_pct;
            snap.cpu_e_core_pct = cpu_sample.e_core_pct;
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
        self.workspace.set_mux_tcc_probe_override(entries);
    }

    /// Returns the Mux TCC entries to self-report via `auth.perm_report`, including revocations
    /// when a previously granted optional preflight permission is no longer granted.
    #[must_use]
    pub fn mux_tcc_report_entries(&self) -> Vec<MuxTccProbeEntry> {
        self.workspace.mux_tcc_report_entries()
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

    /// Applies a full `auth:permissions.local` / `auth.perm_list` payload into the unified
    /// permissions projection and reconciles `⌘M`, Settings, and Right Panel surfaces once.
    pub fn apply_auth_permissions_payload(&mut self, payload: &Map<String, Value>) {
        self.workspace.ingest_permissions_projection(payload, true);
        self.refresh_monitor_health_and_surfaces();
    }

    /// Merges partial audited rows from an `auth.perm_audit` reply into `auth_permissions_local`
    /// without erasing unrelated bundles or bare-daemon warnings, then reconciles surfaces once.
    pub fn merge_auth_permissions_items(&mut self, payload: &Map<String, Value>) {
        self.workspace.ingest_permissions_projection(payload, false);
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
        let eff_cwd = self.effective_tickets_cwd();
        let (perms, newly_unlocked_folders) = self
            .workspace
            .reconcile_tcc_permissions_and_pauses(eff_cwd.as_deref());
        self.reconcile_active_permission_guide(&perms);
        {
            let snap = self.shell.monitor_wire_mut().snapshot_mut();
            let commits = snap.installed_commits.clone();
            reconcile_daemon_versions(
                &mut snap.daemons,
                self.workspace.component_health_meta(),
                &commits,
            );
            snap.dr_state = self.workspace.tcc_gate().dr_state();
            snap.permissions = perms;
        }
        if self.shell.is_live_workspace() {
            let _ = self.project_and_apply_workspace_panel(
                Some(&newly_unlocked_folders),
                true,
                false,
                false,
                PanelProjectionScope::Full,
            );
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
        let commits = self
            .shell
            .monitor_wire()
            .snapshot()
            .installed_commits
            .clone();
        let (daemons, speak_online) =
            self.workspace
                .apply_service_health(health_map, owod_online, &commits);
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
        self.workspace.set_authd_online(auth_online);
        self.shell.top_bar_mut().auth_online = auth_online;
        if !auth_online && is_live {
            self.workspace.authd_providers_mut().clear();
            self.sync_live_auth_providers();
        }
        self.set_ptyd_available(ptyd_online);
        (auth_online, speak_online, ptyd_online)
    }

    /// Feeds a workspace status/refresh payload from `owo-authd` into [`WorkspaceDataEngine`] and
    /// applies the single projected Right Panel snapshot, CLI auth providers, quotas, and TCC state.
    pub fn apply_workspace_status(
        &mut self,
        sid: String,
        cwd: &str,
        result: Option<&Map<String, Value>>,
    ) {
        let (descriptors, active_sid, title_revision, prev_empty, was_showing_tcc) =
            self.capture_panel_projection_inputs();
        let outcome = self
            .workspace
            .ingest_workspace_status(WorkspaceStatusIngestInput {
                sid: &sid,
                cwd: Path::new(cwd),
                result,
                ctx: PanelProjectionContext {
                    sessions: &descriptors,
                    active_session_id: &active_sid,
                    title_revision,
                    prev_tickets_empty_reason: prev_empty.as_deref(),
                    was_showing_tcc_card: was_showing_tcc,
                },
            });
        self.apply_workspace_status_outcome(outcome);
    }

    /// Applies owner-projected auth providers (`agy`, `gh`, `tailscale`) merged with
    /// any live `owo-authd` profiles into the Top Bar & Fleet Auth popover.
    pub fn apply_cli_auth_providers(&mut self, providers: Vec<AuthProviderSummary>) {
        *self.workspace.cli_auth_providers_mut() = providers;
        self.sync_live_auth_providers();
    }

    /// Applies a live `owo-authd` `auth.list` payload into the Top Bar & Fleet Auth popover.
    pub fn apply_auth_list(&mut self, auth_map: &Map<String, Value>) {
        self.workspace.set_authd_online(true);
        let now_unix_ms = self.workspace.probe().unix_now_ms();
        *self.workspace.authd_providers_mut() = map_auth_list_to_providers(auth_map, now_unix_ms);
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
        self.workspace.set_authd_online(true);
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
        self.workspace.set_authd_online(true);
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
        let merged = self.workspace.merged_auth_providers();
        if !merged.is_empty() {
            self.shell
                .settings_mut()
                .sync_available_auth_providers(merged.iter().map(|p| p.id.as_str()));
        }
        self.shell
            .top_bar_mut()
            .apply_live_auth_providers(merged, self.workspace.authd_online());
    }

    /// Applies a live `owo-speak` `speak.dictation_list` payload into the Right Panel Speak tab.
    pub fn apply_speak_dictations(&mut self, speak_map: &Map<String, Value>) {
        let dictations = map_speak_dictations(speak_map, self.workspace.probe().unix_now_ms());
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
        let contextual_ids = self.shell.live_contextual_pty_session_ids();
        self.detached_pty_ids
            .retain(|id| !live_ids.contains(id.as_str()));
        self.pty_id_by_session.retain(|k, v| {
            live_ids.contains(k.as_str())
                || self.shell.is_contextual_pty_session(k)
                || self.shell.is_contextual_pty_session(v)
        });
        self.session_activity.retain(|k, _| {
            live_ids.contains(k.as_str()) || self.shell.is_contextual_pty_session(k)
        });
        self.workspace
            .probed_set_cwds_mut()
            .retain(|k, _| live_ids.contains(k.as_str()));
        // Prune dead sessions and mark live/non-PTY/contextual sessions tracked before per-session CWD writes.
        let surface_ids = self.shell.live_surface_session_ids();
        let _ = self.shell.session_ledger_mut().retain_live(
            live_ids
                .iter()
                .copied()
                .chain(surface_ids.iter().map(String::as_str))
                .chain(contextual_ids.iter().map(String::as_str)),
        );
        let prev_pids: HashMap<String, Option<u32>> = self
            .workspace
            .ptyd_session_targets()
            .iter()
            .map(|t| (t.session_id.clone(), t.child_pid))
            .collect();
        if let Some(ref cur_live) = self.live_pty_session_id {
            if !live_ids.contains(cur_live.as_str()) {
                self.live_pty_session_id = sessions.first().map(|s| s.session_id.clone());
            }
        }

        let now_ms = self.clock.now_ms();
        for s in &sessions {
            self.pty_id_by_session
                .insert(s.session_id.clone(), s.session_id.clone());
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
                        pty_error: false,
                        activity_signal: AgentActivitySignal::Neutral,
                        last_output_reaction_ms: None,
                        last_output_reaction_hash: None,
                    });
            if s.disconnected || !s.live {
                entry.pty_error = true;
                let _ = self
                    .shell
                    .session_ledger_mut()
                    .set_needs_attention(&s.session_id, false);
            } else if !entry.ever_attached {
                entry.pty_error = false;
            }
        }
        // Build LiveDataPoller targets BEFORE mutating `s.cwd`, and omit `child_pid` on
        // remote/offline sessions so background probing never inspects unrelated local PIDs.
        let poll_targets: Vec<SessionPollTarget> = sessions
            .iter()
            .map(|s| {
                let is_local_host = self.shell.is_local_session_host(&s.host);
                let local_live = s.live
                    && !s.disconnected
                    && is_local_host
                    && !self.detached_pty_ids.contains(&s.session_id)
                    && s.link_state != SessionLinkState::Disconnected;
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
        self.workspace.set_session_targets(poll_targets);
        for s in &mut sessions {
            let is_local_host = self.shell.is_local_session_host(&s.host);
            let is_local_connected = is_local_host
                && !self.detached_pty_ids.contains(&s.session_id)
                && !s.disconnected
                && s.link_state != SessionLinkState::Disconnected;
            let pid_changed = prev_pids
                .get(&s.session_id)
                .is_some_and(|prev| *prev != s.child_pid);
            if !s.live || pid_changed {
                self.workspace.probed_set_cwds_mut().remove(&s.session_id);
            }
            let osc7_owned = self
                .shell
                .session_ledger()
                .cwd_slot(&s.session_id)
                .is_some_and(CwdSlot::is_osc7_owned);
            let raw_ptyd_cwd = s.cwd.clone();
            let probed_raw = if s.live
                && is_local_connected
                && !raw_ptyd_cwd.as_deref().is_some_and(is_workspace_uri)
                && (pid_changed || !osc7_owned)
            {
                s.child_pid.and_then(|pid| self.workspace.probe_process_cwd(pid))
            } else {
                None
            };
            let update = self
                .shell
                .session_ledger_mut()
                .reconcile_ptyd_session_cwd_with(
                    &s.session_id,
                    PtydCwdSync {
                        raw_ptyd_cwd: raw_ptyd_cwd.as_deref(),
                        child_pid: s.child_pid,
                        live: s.live,
                        is_local_connected,
                        probed_cwd: probed_raw.as_deref(),
                    },
                    paths_same_dir,
                );
            if let CwdUpdate::Changed {
                ref cwd,
                should_sync_ptyd,
            } = update
            {
                if should_sync_ptyd {
                    self.workspace
                        .probed_set_cwds_mut()
                        .insert(s.session_id.clone(), cwd.to_string_lossy().into_owned());
                }
            }
            if let Some(eff) = self
                .shell
                .session_ledger()
                .cwd(&s.session_id)
                .map(Path::to_path_buf)
            {
                let old_ws = raw_ptyd_cwd.as_deref().map(workspace_name_from_cwd);
                if !is_placeholder_cwd(&eff)
                    && (s.workspace.is_empty()
                        || s.workspace == "shell"
                        || s.workspace == "/"
                        || old_ws.as_deref() == Some(s.workspace.as_str()))
                {
                    s.workspace = workspace_name_from_cwd(&eff);
                }
                s.cwd = Some(eff);
            }
        }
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
                self.session_status_dirty = true;
            }
        }
        let _ = self.sync_active_session_scope();
        let _ = self.sync_live_session_statuses(0);
        !sessions.is_empty()
    }

    /// Safely samples local host CPU, RAM, and SSD telemetry into the `#v16Telemetry` strip and
    /// System Monitor gauges (fail-closed on any OS error; never panics).
    pub fn sample_local_telemetry(&mut self) {
        let (cpu, memory, volumes) = self.workspace.sample_local_metrics();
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
        self.workspace.component_health_meta_mut().clear();
        let mut settings_added = 0usize;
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
            self.workspace.component_health_meta_mut().insert(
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
                    .or_else(|| {
                        manifest_from_disk
                            .as_ref()
                            .and_then(|m| {
                                m.get("launch_action").and_then(Value::as_str).or_else(|| {
                                    m.get("launch")
                                        .and_then(|l| l.get("launch_action"))
                                        .and_then(Value::as_str)
                                })
                            })
                            .filter(|s| !s.trim().is_empty())
                    })
                    .map(str::to_owned);
                let running = obj
                    .get("state")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("running"));
                let surface_meta = manifest_from_disk.as_ref().and_then(|manifest| {
                    manifest
                        .get("surfaces")
                        .and_then(Value::as_array)
                        .and_then(|surfaces| surfaces.first())
                        .and_then(Value::as_object)
                });
                let icon_key = surface_meta
                    .and_then(|surface| surface.get("icon_key"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let surface_kind = surface_meta
                    .and_then(|surface| surface.get("surface_kind"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let start_without_launch_action = surface_meta
                    .and_then(|surface| surface.get("start_without_launch_action"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let launch_action = launch_action.or_else(|| {
                    surface_meta
                        .and_then(|surface| surface.get("launch_action"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                });
                self.discovered_component_plugins.insert(
                    service_id.to_owned(),
                    LivePluginSlot {
                        service_id: service_id.to_owned(),
                        display_name,
                        description,
                        launch_action,
                        running,
                        icon_key,
                        surface_kind,
                        start_without_launch_action,
                    },
                );
            }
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
                        matches!(suffix, "open" | "launch" | "studio" | "workbook_open")
                            .then(|| suffix.to_owned())
                    })
            });
            let running = obj.get("online").and_then(Value::as_bool).unwrap_or(true);
            let icon_key = first_surface
                .and_then(|surface| surface.get("icon_key"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let surface_kind = first_surface
                .and_then(|surface| surface.get("surface_kind"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let start_without_launch_action = first_surface
                .and_then(|surface| surface.get("start_without_launch_action"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let launch_action = launch_action.or_else(|| {
                first_surface
                    .and_then(|surface| surface.get("launch_action"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            self.discovered_service_plugins.insert(
                service_id.to_owned(),
                LivePluginSlot {
                    service_id: service_id.to_owned(),
                    display_name,
                    description,
                    launch_action,
                    running,
                    icon_key,
                    surface_kind,
                    start_without_launch_action,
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
        let sess = self
            .shell
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == session_id)?;
        let host = sess.host.trim();
        if self.shell.is_local_session_host(host) {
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
            self.apply_ptyd_link_states();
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
                        let _ = self.shell.left_rail_mut().set_session_host(sid, hid);
                    }
                }
                let link_state = match sobj.get("link_state").and_then(Value::as_str) {
                    Some(raw) => parse_ptyd_link_state(Some(raw)),
                    None => host_id
                        .and_then(|hid| self.ptyd_box_link_states.get(hid).copied())
                        .or_else(|| {
                            self.shell
                                .left_rail()
                                .sessions()
                                .iter()
                                .find(|s| s.id == sid)
                                .and_then(|s| self.ptyd_box_link_states.get(&s.host).copied())
                        })
                        .unwrap_or(SessionLinkState::Connected),
                };
                let _ = self.shell.apply_session_link_state(sid, link_state);
                if let Some(act) = self.session_activity.get_mut(sid) {
                    act.pty_error = link_state == SessionLinkState::Disconnected;
                }
                let is_remote = match host_id {
                    Some(h) => !self.shell.is_local_session_host(h),
                    None => self
                        .shell
                        .left_rail()
                        .sessions()
                        .iter()
                        .find(|s| s.id == sid)
                        .is_some_and(|s| !self.shell.is_local_session_host(&s.host)),
                };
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
                    let current_slug = existing_slug.as_deref().unwrap_or("shell");
                    if let Some(incoming_slug) = self
                        .shell
                        .session_ledger()
                        .resolve_overview_agent_profile(sid, current_slug, profile)
                    {
                        let _ = self.shell.set_session_agent_profile(sid, profile);
                        if incoming_slug == "shell"
                            || existing_slug
                                .as_deref()
                                .is_some_and(|prev| prev != incoming_slug)
                        {
                            let _ = self.shell.session_ledger_mut().clear_layer_a_ctx(sid);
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
                    self.session_status_dirty = true;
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
    }

    fn sync_poller_explicit_flags(&mut self) {
        let mut updated = self.workspace.ptyd_session_targets().to_vec();
        let mut changed = false;
        for target in &mut updated {
            let active = self
                .shell
                .has_explicit_session_telemetry(&target.session_id);
            if target.explicit_telemetry_active != active {
                target.explicit_telemetry_active = active;
                changed = true;
            }
        }
        if changed {
            self.workspace.set_session_targets(updated);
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
                self.session_status_dirty = true;
            }
        }
    }

    fn reset_untracked_session_status_on_clear(&mut self, sid: &str) {
        if !self.session_activity.contains_key(sid) {
            self.apply_explicit_status_to_rail(sid, SessionStatus::Idle);
        }
    }

    /// Applies an `owo-ptyd` `telemetry` (`ptyd.telemetry`) `StateTable` snapshot for both local
    /// and remote sessions regardless of `GenericShellProfile`, failing closed on invalid entries
    /// and reconciling explicit clears cleanly.
    pub fn apply_ptyd_telemetry(&mut self, removed: bool, payload: Option<&Map<String, Value>>) {
        if removed {
            let prev_ids = self.shell.explicit_telemetry_session_ids();
            if self.shell.clear_all_explicit_session_telemetry() {
                self.session_status_dirty = true;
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
            if !is_valid_session_id(sid_trimmed) {
                continue;
            }
            // Mark valid session IDs as present before entry validation so a malformed update
            // fails closed without wiping prior valid telemetry for that session.
            seen.insert(sid_trimmed.to_owned());
            let Ok(mut tele) = serde_json::from_value::<SessionTelemetry>(val.clone()) else {
                continue;
            };
            tele.source = TelemetrySource::Explicit;
            let explicit_ctx_null = val.get("ctx_pct").is_some_and(Value::is_null);
            let Ok(changed) = self.shell.set_session_explicit_telemetry_with_null(
                sid_trimmed,
                tele,
                explicit_ctx_null,
            ) else {
                continue;
            };
            if changed {
                self.session_status_dirty = true;
            }
            let effective_status = self
                .shell
                .session_telemetry(sid_trimmed)
                .and_then(|t| t.status)
                .and_then(explicit_status_to_session_status);
            if let Some(st) = effective_status {
                self.apply_explicit_status_to_rail(sid_trimmed, st);
            } else {
                self.reset_untracked_session_status_on_clear(sid_trimmed);
            }
        }
        if !truncated || session_count == Some(0) {
            for existing_sid in self.shell.explicit_telemetry_session_ids() {
                if !seen.contains(&existing_sid) {
                    if self.shell.clear_session_explicit_telemetry(&existing_sid) {
                        self.session_status_dirty = true;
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
                    self.session_status_dirty = true;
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
                Some(s) if is_valid_session_id(s) => Some(s),
                _ => return,
            },
        };
        if is_clear {
            if let Some(sid) = explicit_sid {
                if self.shell.clear_session_explicit_telemetry(sid) {
                    self.session_status_dirty = true;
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
                    self.session_status_dirty = true;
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
        if !is_valid_session_id(&sid) {
            return;
        }
        let incoming_ts = match obj.get("updated_unix_ms") {
            None => 0,
            Some(v) => match v.as_u64() {
                Some(ts) => ts,
                None => return,
            },
        };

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

        let quota = if five_h.is_some() || seven_d.is_some() {
            let prov = provider
                .clone()
                .or_else(|| agent.clone())
                .unwrap_or_else(|| "explicit".to_owned());
            Some(ProviderQuotaReading {
                provider: prov,
                five_h_pct: five_h,
                seven_d_pct: seven_d,
                pace_delta_pct: None,
                five_h_resets_at_unix_ms: None,
                seven_d_resets_at_unix_ms: None,
                five_h_reset_label: None,
                seven_d_reset_label: None,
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
            attention_kind: None,
            attention_message: None,
            progress: None,
            resume_id: None,
            quota,
            updated_unix_ms: incoming_ts,
        };
        let explicit_ctx_null = obj.get("ctx_pct").is_some_and(Value::is_null);
        match self
            .shell
            .apply_session_explicit_usage(&sid, tele, explicit_ctx_null)
        {
            Ok(ExplicitUsageOutcome::IgnoredStale) => {
                self.last_ptyd_usage_session = Some(sid);
                return;
            }
            Ok(ExplicitUsageOutcome::Applied { changed }) => {
                if changed {
                    self.session_status_dirty = true;
                }
            }
            Err(_) => return,
        }
        let status_opt = self
            .shell
            .session_telemetry(&sid)
            .and_then(|t| t.status)
            .and_then(explicit_status_to_session_status);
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
                let ls = self.ptyd_box_link_states.get(&s.host).copied()?;
                Some((s.id.clone(), ls))
            })
            .collect();
        for (sid, ls) in targets {
            let _ = self.shell.apply_session_link_state(&sid, ls);
            let is_attached = self
                .shell
                .terminal_for_session(&sid)
                .is_some_and(|t| t.is_attached());
            if let Some(act) = self.session_activity.get_mut(&sid) {
                act.pty_error = ls == SessionLinkState::Disconnected;
                if ls != SessionLinkState::Disconnected && !is_attached {
                    act.ever_attached = false;
                }
            }
        }
    }

    fn apply_ptyd_reconnect_state(
        &mut self,
        ui_session_id: &str,
        host_id: &str,
        ls: SessionLinkState,
    ) {
        if !host_id.is_empty() {
            self.ptyd_box_link_states.insert(host_id.to_owned(), ls);
        }
        if !ui_session_id.is_empty() {
            if !host_id.is_empty() && !host_id.eq_ignore_ascii_case("local") {
                let _ = self
                    .shell
                    .left_rail_mut()
                    .set_session_host(ui_session_id, host_id);
            }
            let _ = self.shell.apply_session_link_state(ui_session_id, ls);
            let is_attached = self
                .shell
                .terminal_for_session(ui_session_id)
                .is_some_and(|t| t.is_attached());
            if let Some(act) = self.session_activity.get_mut(ui_session_id) {
                act.pty_error = ls == SessionLinkState::Disconnected;
                if ls != SessionLinkState::Disconnected && !is_attached {
                    act.ever_attached = false;
                }
            }
        }
        self.apply_ptyd_link_states();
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
        self.apply_ptyd_reconnect_state(ui_session_id, host_id, ls);
        ls
    }

    /// Records a failed `ptyd.reconnect` RPC by marking the box and session `Disconnected`.
    pub fn apply_ptyd_reconnect_error(&mut self, ui_session_id: &str, host_id: &str) {
        self.apply_ptyd_reconnect_state(ui_session_id, host_id, SessionLinkState::Disconnected);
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
        self.workspace
            .record_pulled_artifact_path(artifact_id.to_owned(), local_path.clone());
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
        std::mem::take(&mut self.ptyd_refresh)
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

    /// Applies `config_kv` keys (`display.biome`, `display.audio`,
    /// `display.reduce_motion`/`accessibility.reduce_motion`, `mux.skin`, `mux.workspace`,
    /// `mux.buddy_gear`, `buddy.roaming`, `buddy.enabled`, `buddy.brain`) and hydrates all
    /// ingested/unknown keys into `SettingsViewState`.
    pub fn apply_config_map(
        &mut self,
        cfg: &Map<String, Value>,
    ) -> Result<ChromeStyle, RenderError> {
        self.apply_config_map_with_rev(cfg, None)
    }

    pub(crate) fn apply_config_map_with_rev(
        &mut self,
        cfg: &Map<String, Value>,
        config_rev: Option<u64>,
    ) -> Result<ChromeStyle, RenderError> {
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

        let mut invalid_biome_err: Option<String> = None;
        if let Some(biome) = cfg.get("display.biome").and_then(Value::as_str) {
            match crate::headless::HeadlessCaptureState::validate_biome(biome) {
                Ok(norm_biome) => {
                    if self.shell.apply_biome_from_config(&norm_biome) {
                        let canonical_biome = self.shell.active_biome_id().to_owned();
                        let _ = self.shell.settings_mut().set_value(
                            "display.biome",
                            Value::String(canonical_biome),
                            now,
                        );
                        if !cfg.contains_key("display.color_scheme") {
                            let inferred = self.shell.active_color_scheme().to_owned();
                            self.shell.settings_mut().set_color_scheme_silently(&inferred);
                        }
                    }
                }
                Err(err) => {
                    eprintln!("Mux rejected invalid display.biome '{biome}': {err}");
                    invalid_biome_err = Some(err);
                }
            }
        }

        if let Some(scheme) = cfg.get("display.color_scheme").and_then(Value::as_str) {
            let norm = scheme.trim().to_ascii_lowercase();
            if self.shell.apply_color_scheme_from_config(&norm) {
                self.shell.settings_mut().set_color_scheme_silently(&norm);
            } else {
                eprintln!("Mux ignored invalid display.color_scheme '{scheme}'");
            }
        }

        if let Some(custom_val) = cfg.get("display.custom_palette") {
            let opt_pal = if custom_val.is_null() {
                None
            } else {
                Some(custom_val.clone())
            };
            match self.shell.apply_custom_palette_from_config(opt_pal.clone()) {
                Ok(()) => {
                    self.shell.settings_mut().set_custom_palette_silently(opt_pal);
                }
                Err(err) => {
                    eprintln!("Mux rejected invalid display.custom_palette (keeping LKG): {err}");
                }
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

        if let Some(default_preset) = cfg
            .get("mux.default_session_preset")
            .and_then(Value::as_str)
        {
            let _ = self
                .shell
                .set_default_session_preset(Some(default_preset), now);
        }

        if let Some(artifacts_dir) = cfg.get("mux.artifacts_dir").and_then(Value::as_str) {
            self.workspace.set_artifacts_dir(artifacts_dir);
        }

        if let Some(ws_val) = cfg.get("mux.workspace") {
            if let Ok(ws) = serde_json::from_value::<PersistedMuxWorkspace>(ws_val.clone()) {
                let prev_active = self.shell.left_rail().active_session_id().to_owned();
                self.shell.apply_persisted_workspace(ws);
                if self.shell.left_rail().active_session_id() != prev_active {
                    let _ = self.sync_active_session_scope();
                }
            }
        }

        match cfg.get("mux.skin") {
            Some(Value::Null) => {
                let _ = self.shell.apply_custom_skin_json(None);
            }
            Some(Value::String(skin_raw)) => {
                if skin_raw.trim().is_empty() {
                    let _ = self.shell.apply_custom_skin_json(None);
                } else if let Some(outcome) = self.shell.apply_custom_skin_json(Some(skin_raw)) {
                    if let Some(notice) = outcome.fallback_notice {
                        eprintln!("Mux failed closed on invalid mux.skin: {notice}");
                    }
                }
            }
            Some(other) => {
                let raw = other.to_string();
                if let Some(outcome) = self.shell.apply_custom_skin_json(Some(&raw)) {
                    if let Some(notice) = outcome.fallback_notice {
                        eprintln!("Mux failed closed on non-string mux.skin: {notice}");
                    }
                }
            }
            None => {}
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
        let context_agent = owo_ctl::helper::resolve_context_agent_preference(
            cfg.get("context_agent.agent").and_then(Value::as_str),
            cfg.get("helper.agent").and_then(Value::as_str),
        );
        let context_effort = cfg
            .get("context_agent.effort")
            .and_then(Value::as_str)
            .unwrap_or("low");
        self.shell
            .set_context_agent_config(context_agent, context_effort);

        let _ = self
            .shell
            .settings_mut()
            .sync_from_config_map(cfg, config_rev);
        let active_biome = self.shell.active_biome_id().to_owned();
        self.shell.settings_mut().set_biome_silently(&active_biome);
        let _ = self.shell.sync_terminal_typography_from_settings();
        let ss_cfg = self.shell.settings().screensaver_config();
        self.screensaver.apply_config(ss_cfg, now);

        self.sync_helper_agent_badge();
        self.sync_runtime_side_effects();
        let effective_chrome_style = self.shell.pack_store().resolve_display().theme.chrome_style;
        self.refresh_caffeine();
        self.notify_host_wake();
        if let Some(err) = invalid_biome_err {
            return Err(RenderError::CommandExecution(err));
        }
        Ok(effective_chrome_style)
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
            if key == "buddy.ambient" {
                if let Some(obj) = payload {
                    let now_ms = self.clock.now_ms();
                    if let Some(enabled) = obj.get("buddy_enabled").and_then(Value::as_bool) {
                        self.set_buddy_enabled(enabled);
                    }
                    if let Some(new_rev) =
                        self.shell.pack_store_mut().apply_ambient_payload(obj)
                    {
                        self.notify_pack_rev(new_rev);
                    }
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
                    if self.owo_home.is_some() {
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
        if self.shell.surfaces().matches_state_key(service_id, key) {
            let effect = self
                .shell
                .surfaces_mut()
                .apply_state_delta(service_id, key, removed, payload);
            self.apply_surface_delta_effect(effect);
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
                    self.workspace.clear_auth_permissions_local();
                    self.refresh_monitor_health_and_surfaces();
                } else if let Some(obj) = payload {
                    self.apply_auth_permissions_payload(obj);
                }
            } else if key == "permissions" || key.ends_with(":permissions") {
                if removed {
                    self.workspace.permissions_by_service_mut().remove(svc);
                } else if let Some(obj) = payload {
                    let rows = parse_permissions_state_entry(svc, obj);
                    self.workspace
                        .permissions_by_service_mut()
                        .insert(svc.to_owned(), rows);
                }
                self.refresh_monitor_health_and_surfaces();
            }
        }
        if service_id == Some("auth") && key == "quota" && !removed {
            if let Some(obj) = payload {
                self.apply_auth_quota_payload(obj);
            }
        }
        if (key.starts_with("stats.") || service_id == Some("stats"))
            && !key.ends_with(".applied_config")
            && !removed
        {
            if let Some(obj) = payload {
                self.apply_stats_payload(obj);
            }
        }
        if key.starts_with("slot.ambient.") && !removed {
            if let Some(obj) = payload {
                match serde_json::to_vec(obj) {
                    Ok(bytes) => {
                        if let Err(err) = self.shell.pack_store_mut().apply_ambient_json(&bytes) {
                            eprintln!("Mux rejected invalid {key} slot descriptor: {err}");
                        }
                    }
                    Err(err) => {
                        eprintln!("Mux failed to serialize {key} slot descriptor: {err}");
                    }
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
            if self
                .workspace
                .apply_state_artifacts_delta(state_key, &active_sid, removed, payload)
            {
                let scope = if self.shell.is_live_workspace() {
                    PanelProjectionScope::Full
                } else {
                    PanelProjectionScope::ArtifactsOnly
                };
                let _ = self.project_and_apply_workspace_panel(None, false, false, false, scope);
            }
        }
    }

    fn apply_surface_delta_effect(&mut self, effect: crate::surface_registry::SurfaceDeltaEffect) {
        if !effect.handled {
            return;
        }
        let mut active_changed = false;
        for device_id in &effect.remove_print_devices {
            active_changed |= self.shell.remove_print_device(device_id);
        }
        for session_id in &effect.remove_external_sessions {
            active_changed |= self.shell.remove_external_session(session_id);
        }
        for session_id in &effect.remove_registered_sessions {
            active_changed |= self.shell.remove_registered_session(session_id);
        }
        for tile in effect.upsert_tiles {
            let _ = self.shell.left_rail_mut().upsert_surface_tile(tile);
        }
        for (wb_id, tab_id) in effect.calc_needs_tab_fetch {
            self.shell
                .queue_calc_action(crate::shell::CalcShellAction::TabGet { wb_id, tab_id });
        }
        if active_changed {
            let _ = self.sync_active_session_scope();
        }
    }

    fn reconcile_surface_snapshot_keys(&mut self, seen_surface_keys: &HashSet<String>) {
        let effect = self
            .shell
            .surfaces_mut()
            .reconcile_snapshot_keys(seen_surface_keys);
        self.apply_surface_delta_effect(effect);
    }

    /// Updates host window stage geometry/visibility telemetry supplied by AppKit (`main.rs`).
    pub fn update_window_stage_telemetry(
        &mut self,
        telemetry: crate::external_view::WindowStageTelemetry,
    ) {
        self.window_stage = Some(telemetry);
    }

    /// Computes the current [`crate::external_view::MuxStageSnapshot`] when host window telemetry
    /// is available, combining AppKit geometry/focus state with live active tab & overlay state.
    #[must_use]
    pub fn current_mux_stage_snapshot(
        &self,
        mux_pid: u32,
    ) -> Option<crate::external_view::MuxStageSnapshot> {
        let mut window = self.window_stage?;
        let stage_view_rect = window.view_size.map(|sz| self.shell.stage_pane_rect(sz));
        window.stage_rect = window.resolved_stage_rect(stage_view_rect);
        let active_session_id = self.shell.left_rail().active_session_id().to_owned();
        let active_service_id = self
            .shell
            .active_external_service_id()
            .map(ToOwned::to_owned);
        let active_external_pid = self.shell.active_external_pid();
        let modal_overlay_open = self.shell.any_overlay_open();
        Some(crate::external_view::MuxStageSnapshot::build(
            window,
            active_session_id,
            active_service_id,
            active_external_pid,
            mux_pid,
            modal_overlay_open,
        ))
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
        self.shell
            .session_ledger()
            .telemetry_slot(sid)
            .is_some_and(|slot| slot.is_layer_a_ctx_fresh(now_ms))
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
                extract_pct_u8(obj, &["ctx_pct", "context_pct", "ctx"]).map(|v| (sid.to_owned(), v))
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
                        updated_unix_ms: self.workspace.probe().unix_now_ms(),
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
            self.ptyd_refresh = true;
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
                self.workspace.ingest_event_artifacts(&target_sid, refs);
                if target_sid == active_sid {
                    let scope = if self.shell.is_live_workspace() {
                        PanelProjectionScope::Full
                    } else {
                        PanelProjectionScope::ArtifactsOnly
                    };
                    let _ =
                        self.project_and_apply_workspace_panel(None, false, false, false, scope);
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
        self.shell.sync_visible_terminals_from_slots();
        let _ = self.sync_active_session_scope();
        let _ = self.sync_live_session_statuses(0);
        self.session_status_dirty = false;
        self.sync_runtime_side_effects();
        let now_ms = self.clock.now_ms();
        self.shell
            .build_scene(logical_width, logical_height, scale, now_ms)
    }

    /// Serves `mux.capture` cleanly via the configured [`MuxRenderTarget`] + [`crate::display_pack_store::DisplayPackStore`].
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
        // Fail closed on unsafe `--out` BEFORE `build_scene` mutates runtime state.
        if let Some(ref explicit) = req.out_path {
            let _ = owo_ctl::validate_capture_out_path(explicit).map_err(|err| match err {
                owo_ctl::CaptureError::InvalidPath(msg)
                | owo_ctl::CaptureError::PermissionDenied(msg)
                | owo_ctl::CaptureError::NotFound(msg) => RenderError::PathRejected(msg),
                other => RenderError::Ctl(other.into()),
            })?;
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
        self.sync_runtime_side_effects();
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
        self.workspace
            .set_live_poller_wake_callback(Some(Arc::clone(&callback)));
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
        self.sync_runtime_side_effects();
        if let Some(path) = self.shell.right_panel_mut().take_pending_artifact_open() {
            self.handle_artifact_open_request(path);
        }
        if let Some(req) = self.shell.take_refresh_request() {
            self.handle_shell_refresh_request(req);
        }
        self.dispatch_pending_helper_requests();
        Ok(outcome)
    }

    /// Presents one frame to a live [`WindowSurfaceSeam`] host sharing the identical [`crate::display_pack_store::DisplayPackStore`].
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
    /// right-panel scope, live session statuses, and runtime side effects.
    pub fn cycle_session(&mut self, delta: isize) -> Option<String> {
        let active_id = self.shell.cycle_session(delta)?;
        let _ = self.sync_active_session_scope();
        let _ = self.sync_live_session_statuses(0);
        self.sync_runtime_side_effects();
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
            Value::Bool(self.shell.left_option_as_alt()),
        );
        out.insert(
            "right_option_as_alt".into(),
            Value::Bool(self.shell.right_option_as_alt()),
        );
        let metrics = self.shell.terminal_cell_metrics();
        out.insert(
            "font_family".into(),
            Value::String(self.shell.terminal_font_family()),
        );
        out.insert("font_size".into(), json!(self.shell.terminal_font_size()));
        out.insert("cell_width".into(), json!(metrics.cell_width));
        out.insert("line_height".into(), json!(metrics.line_height));
        out.insert(
            "service_id".into(),
            Value::String(MUX_SERVICE_ID.to_owned()),
        );
        let display = self.shell.pack_store().resolve_display();
        out.insert("biome".into(), Value::String(display.theme.palette_id));
        out.insert(
            "chrome_style".into(),
            Value::String(chrome_style_as_str(display.theme.chrome_style).to_owned()),
        );
        out.insert(
            "show_habitat".into(),
            Value::Bool(display.theme.show_habitat),
        );
        out.insert("skin".into(), Value::String(display.theme.skin));
        out.insert("buddy_enabled".into(), Value::Bool(self.buddy_enabled()));
        out.insert("pack_rev".into(), Value::from(display.pack_rev));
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
            Value::from(self.shell.pack_store().corrupt_shm_frames()),
        );
        out.insert("minigame_active".into(), Value::Bool(self.minigame_active));
        let pacing = self.pacer.metrics();
        out.insert(
            "frame_pacing".into(),
            json!({
                "presented_frames": pacing.presented_frames,
                "missed_deadlines": pacing.missed_deadlines,
                "skipped_occluded_frames": pacing.skipped_occluded_frames,
            }),
        );
        out.insert(
            "rpc_timeouts_total".into(),
            Value::from(self.rpc_timeouts_total),
        );
        out.insert("rpc_timeout_kinds".into(), json!(self.rpc_timeout_kinds));
        out.insert("in_flight_rpcs".into(), Value::from(self.in_flight_rpcs));
        out.insert("last_health_at_ms".into(), json!(self.last_health_at_ms));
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
            json!(self.shell.terminal().with_vt(|vt| vt.scroll_offset())),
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
        if let Some(notice) = display.skin_fallback_notice {
            out.insert("skin_fallback_notice".into(), Value::String(notice.to_owned()));
        }
        out
    }

    // Internal bridge domain transitions used exclusively by `MuxControlSession` and
    // `run_caffeine_on_controller` so correlated runtime/shell state is read or mutated atomically.

    pub(crate) fn clock_arc(&self) -> Arc<C> {
        Arc::clone(&self.clock)
    }

    pub(crate) fn host_owns_visible_pty(&self) -> bool {
        self.host_wake.is_some() && self.host_polls_pty && !self.pacer.is_occluded()
    }

    pub(crate) fn connect_session_control(
        &mut self,
        sender: mpsc::SyncSender<(u64, crate::shell::SessionIntent)>,
    ) {
        self.shell.session_control = crate::shell::SessionControl::Connected(sender);
        self.set_hub_connected();
        self.workspace.reset_remote_poll();
    }

    pub(crate) fn snapshot_persisted_config(
        &self,
        ptyd_seen: bool,
        pty_list_checked: bool,
    ) -> (
        PersistedDisplayState,
        Option<PersistedMuxWorkspace>,
        PersistedSessionPresetsState,
        BTreeMap<String, Value>,
    ) {
        let workspace_ready = !self.shell.is_live_workspace() || !ptyd_seen || pty_list_checked;
        (
            self.persisted_display_state(),
            workspace_ready.then(|| self.persisted_workspace_state()),
            self.persisted_session_presets_state(),
            self.persisted_settings_state(),
        )
    }

    pub(crate) fn snapshot_outbound_turn(
        &mut self,
        effects: MuxEffects,
        clock_now_ms: u64,
        input: &ControlTurnPollInput<'_>,
    ) -> OutboundTurn {
        let mux_pid = input.mux_pid;
        let ptyd_seen = input.ptyd_seen;
        let pty_list_checked = input.pty_list_checked;
        let pty_stream_ids = input.pty_stream_ids;
        let is_live_ws = self.shell.is_live_workspace();
        let active_ui_id = self.shell.left_rail().active_session_id().to_owned();
        let active_cwd = self
            .shell
            .active_session_cwd()
            .to_string_lossy()
            .into_owned();
        let stale_pty_streams = pty_stream_ids
            .iter()
            .filter_map(|(ui_id, &sid)| {
                let exists = self
                    .shell
                    .left_rail()
                    .sessions()
                    .iter()
                    .any(|s| s.id == *ui_id)
                    || self.shell.is_contextual_pty_session(ui_id);
                let detached = self
                    .shell
                    .terminal_for_session(ui_id)
                    .is_none_or(|t| !t.is_attached());
                (!exists || detached).then(|| (ui_id.clone(), sid))
            })
            .collect();
        let pending_print_closes = self.take_print_shm_closes();
        let stage_snapshot = self.current_mux_stage_snapshot(mux_pid);
        let force_owod_refresh = self.take_owod_refresh_requested();
        let ptyd_refresh_requested = self.take_ptyd_refresh_requested();
        let box_wake_requested = self.take_box_wake_requested_if(ptyd_seen);
        let artifact_opens = std::mem::take(&mut self.artifact_opens);
        let workspace_refresh = self.workspace_refresh.take();
        let workspace_refresh_all = std::mem::take(&mut self.workspace_refresh_all);
        let workspace_refresh_gate = if is_live_ws {
            workspace_refresh.as_ref().map(|(_, ref_cwd)| {
                let decision = self.gate_workspace_path(Path::new(ref_cwd));
                WorkspaceRefreshGateSnapshot {
                    decision,
                    probe: Arc::clone(self.workspace.probe()),
                    gate: self.tcc_gate().clone(),
                    folder_probe: self.tcc_folder_probe(),
                }
            })
        } else {
            None
        };
        let uncached_session_cwds = if is_live_ws {
            self.uncached_session_cwds_for_off_lock()
        } else {
            None
        };
        let tcc_report_entries = if input.need_tcc_report_entries {
            self.mux_tcc_report_entries()
        } else {
            Vec::new()
        };
        let needs_dr_audit_fallback = input.check_dr_audit_fallback
            && self.workspace.auth_permissions_local_received()
            && self.workspace.auto_perm_audit_fallback()
            && !self.has_audited_mux_dr();
        let show_files = self.shell.right_panel().is_open
            && self.shell.right_panel().active_tab == crate::right_panel::RightPanelTab::Files;
        let show_habitat = self.shell.show_habitat();
        let buddy_enabled = self.buddy_enabled();
        let helper_thinking_request_id = self.shell.helper_thinking_request_id();
        let wire_inspector_open =
            self.shell.monitor_wire().mode() == MonitorOverlay::WireInspector;
        let shm_attached = self.is_shm_attached();
        let active_print_device = self.shell.active_print_device_id().map(ToOwned::to_owned);
        let print_shm_attached = self.is_print_shm_attached();
        let attached_print_device = self.print_shm_device_id().map(ToOwned::to_owned);
        let print_shm_retry_ready =
            force_owod_refresh || self.print_shm_retry_after().is_none_or(|t| clock_now_ms >= t);
        let pty_attached = self.shell.terminal().is_attached();
        let active_is_non_pty = !self.shell.active_accepts_pty_input();
        let live_pty_id = self.pty_id_for_session(&active_ui_id).map(ToOwned::to_owned);
        let active_pty_detached = live_pty_id
            .as_deref()
            .is_some_and(|sid| self.detached_pty_ids.contains(sid));
        let (cols, rows) = self.shell.terminal().with_vt(|vt| (vt.cols(), vt.rows()));
        let terminal_cell_metrics = self.shell.terminal_cell_metrics();
        let pty_map_snapshot = self.pty_id_by_session.clone();
        let mut non_pty_session_ids = HashSet::new();
        let mut contextual_session_ids = HashSet::new();
        let mut remote_host_by_session = HashMap::new();
        for s in self.shell.left_rail().sessions() {
            if s.kind.is_non_pty() {
                non_pty_session_ids.insert(s.id.clone());
            } else if let Some(host_id) = self.remote_host_id_for_session(&s.id) {
                remote_host_by_session.insert(s.id.clone(), host_id);
            }
        }
        for eff in &effects.control {
            if let ControlEffect::Pty(PtyShellAction::ResizeSession { session_id, .. }) = eff {
                if self.shell.is_contextual_pty_session(session_id) {
                    contextual_session_ids.insert(session_id.clone());
                }
            }
        }
        let (display_snapshot, workspace_snapshot, presets_snapshot, settings_snapshot) =
            self.snapshot_persisted_config(ptyd_seen, pty_list_checked);
        let print_dismissal_gen = self.shell.print_dismissal_gen();
        OutboundTurn {
            effects,
            clock_now_ms,
            is_live_ws,
            active_ui_id,
            active_cwd,
            stale_pty_streams,
            pending_print_closes,
            stage_snapshot,
            force_owod_refresh,
            ptyd_refresh_requested,
            box_wake_requested,
            artifact_opens,
            workspace_refresh,
            workspace_refresh_all,
            workspace_refresh_gate,
            uncached_session_cwds,
            tcc_report_entries,
            needs_dr_audit_fallback,
            show_files,
            show_habitat,
            buddy_enabled,
            helper_thinking_request_id,
            wire_inspector_open,
            shm_attached,
            active_print_device,
            print_shm_attached,
            attached_print_device,
            print_shm_retry_ready,
            pty_attached,
            active_pty_detached,
            active_is_non_pty,
            live_pty_id,
            cols,
            rows,
            terminal_cell_metrics,
            pty_map_snapshot,
            non_pty_session_ids,
            contextual_session_ids,
            remote_host_by_session,
            display_snapshot,
            workspace_snapshot,
            print_dismissal_gen,
            presets_snapshot,
            settings_snapshot,
        }
    }

    pub(crate) fn apply_state_watch_snapshot(&mut self, entries: &[Value], refresh_and_wake: bool) {
        let mut seen_surface_keys = HashSet::new();
        let mut seen_helper_approvals = false;
        self.shell.clear_helper_approval_submitting();
        for entry in entries {
            if let Some(obj) = entry.as_object() {
                let svc_id = obj.get("service_id").and_then(Value::as_str);
                let key = obj.get("key").and_then(Value::as_str).unwrap_or_default();
                let payload = obj.get("payload").and_then(Value::as_object);
                if svc_id == Some("ptyd") {
                    self.set_ptyd_available(true);
                    if key == "helper.approvals" {
                        seen_helper_approvals = true;
                    }
                }
                if let Some(track) = self.shell.surfaces().snapshot_tracking_key(svc_id, key) {
                    seen_surface_keys.insert(track);
                }
                self.apply_state_delta(svc_id, key, false, payload);
            }
        }
        if !seen_helper_approvals {
            self.shell.set_helper_pending_approval(None);
        }
        self.reconcile_surface_snapshot_keys(&seen_surface_keys);
        if refresh_and_wake {
            self.refresh_monitor_health_and_surfaces();
            self.notify_host_wake();
        }
    }

    fn record_wire_frame(
        &mut self,
        src: &str,
        dst: &str,
        label: &str,
        latency_us: u32,
        bytes: usize,
        payload: Value,
    ) {
        let ts = self.clock.now_ms();
        let mw = self.shell.monitor_wire_mut();
        mw.set_constellation_clock_ms(ts);
        mw.record_wire_frame(ts, src, dst, label, latency_us, bytes, payload);
        self.wake_if_wire_inspector_active();
    }

    fn wake_if_wire_inspector_active(&self) {
        let mw = self.shell.monitor_wire();
        if mw.mode() == MonitorOverlay::WireInspector && !mw.wire_paused() {
            self.notify_host_wake();
        }
    }

    pub(crate) fn record_wire_frame_record(&mut self, rec: WireFrameRecord) {
        self.record_wire_frame(
            &rec.src,
            &rec.dst,
            &rec.label,
            rec.latency_us,
            rec.bytes,
            rec.payload,
        );
    }

    /// Applies one batched list of [`ControlDelta`] mutations atomically under a single lock,
    /// collapsing multiple wire-frame, telemetry, error, and domain reply updates.
    pub(crate) fn apply_control_deltas(&mut self, deltas: Vec<ControlDelta>) {
        let mut wake = false;
        for delta in deltas {
            match delta {
                ControlDelta::RecordWireFrame(rec) => self.record_wire_frame_record(rec),
                ControlDelta::RecordCoordinatorTelemetry {
                    rpc_timeouts_total,
                    in_flight_rpcs,
                    last_health_at_ms,
                    timed_out_kinds,
                } => {
                    self.record_coordinator_telemetry(
                        rpc_timeouts_total,
                        in_flight_rpcs,
                        last_health_at_ms,
                        timed_out_kinds,
                    );
                }
                ControlDelta::ApplyRpcTimeoutSweep(sweep) => {
                    self.apply_rpc_timeout_sweep(sweep);
                }
                ControlDelta::RollbackFailedPresetSync { dropped, err_msg } => {
                    self.rollback_failed_preset_sync(&dropped, &err_msg);
                }
                ControlDelta::ReloadAgentRegistryFromOwoHome => {
                    self.reload_agent_registry_from_owo_home();
                }
                ControlDelta::ResetPrintShmBackoff => {
                    self.reset_print_shm_backoff();
                }
                ControlDelta::DetachBuddyShm => {
                    self.detach_shm();
                    self.set_last_shm_error(None);
                }
                ControlDelta::SetLastShmError(err) => self.set_last_shm_error(err),
                ControlDelta::SetLastPtydError(err) => self.set_last_ptyd_error(err),
                ControlDelta::RecordPrintShmFailureIfActive { device_id, err_msg } => {
                    self.record_print_shm_failure_if_active(&device_id, err_msg);
                }
                ControlDelta::RemoveClosedPtyMapping {
                    ui_session_id,
                    target_pty,
                } => {
                    self.remove_closed_pty_mapping(&ui_session_id, &target_pty);
                }
                ControlDelta::ClearContextualPty {
                    context_key,
                    session_id,
                } => {
                    self.clear_contextual_pty(context_key.as_deref(), &session_id);
                }
                ControlDelta::FailContextualEnsure {
                    context_key,
                    retry_after_ms,
                    err_msg,
                } => {
                    self.fail_contextual_ensure_with_error(&context_key, retry_after_ms, err_msg);
                }
                ControlDelta::ApplyBuddyAskOutcome {
                    request_id,
                    result,
                    sync_side_effects,
                    wake: w,
                } => {
                    self.apply_buddy_ask_outcome(request_id, result, sync_side_effects);
                    wake |= w;
                }
                ControlDelta::ApplyBuddyAmbientResult(result) => {
                    self.apply_buddy_ambient_result(&result);
                }
                ControlDelta::ApplyHelperApprovalOutcome {
                    approval_id,
                    result,
                } => {
                    let res_ref = match &result {
                        Ok(s) => Ok(s.as_str()),
                        Err(s) => Err(s.as_str()),
                    };
                    self.apply_helper_approval_outcome(&approval_id, res_ref);
                    wake = true;
                }
                ControlDelta::ApplyConfigSchema(map) => {
                    let _ = self.apply_config_schema(&map);
                }
                ControlDelta::ApplyComponentList(map) => {
                    let _ = self.apply_component_list(&map);
                }
                ControlDelta::ApplyServiceDiscover(result) => {
                    let _ = self.apply_service_discover(&result);
                }
                ControlDelta::ApplyPtydBoxes(map) => {
                    let _ = self.apply_ptyd_boxes(&map);
                }
                ControlDelta::ApplyPtydFilePush {
                    ui_session_id,
                    result,
                } => {
                    let _ = self.apply_ptyd_file_push_result(&ui_session_id, &result);
                }
                ControlDelta::ApplyPtydArtifactPull {
                    artifact_id,
                    result,
                } => match result {
                    Ok(map) => {
                        let _ = self.apply_ptyd_artifact_pull_result(&artifact_id, &map);
                    }
                    Err(msg) => self.apply_ptyd_artifact_pull_error(&artifact_id, &msg),
                },
                ControlDelta::ApplyPtydReconnectError {
                    ui_session_id,
                    host_id,
                } => {
                    self.apply_ptyd_reconnect_error(&ui_session_id, &host_id);
                }
                ControlDelta::ApplyArtifactListError {
                    session,
                    pty,
                    cwd,
                    err_msg,
                } => {
                    let _ = self.apply_artifact_list_outcome(&session, &pty, &cwd, Err(err_msg));
                }
                ControlDelta::ApplyArtifactPreview {
                    session,
                    path,
                    preview,
                } => {
                    self.apply_artifact_preview(&session, &path, preview);
                }
                ControlDelta::ApplyAuthList(map) => self.apply_auth_list(&map),
                ControlDelta::ApplyAuthSwitchResult(map) => self.apply_auth_switch_result(&map),
                ControlDelta::ApplyAuthSwitchConfirmResult(map) => {
                    self.apply_auth_switch_confirm_result(&map);
                }
                ControlDelta::ApplyAuthPermissionsPayload(map) => {
                    self.apply_auth_permissions_payload(&map);
                    wake = true;
                }
                ControlDelta::ApplySpeakDictations(map) => self.apply_speak_dictations(&map),
                ControlDelta::ApplyCalcWorkbookOpen { wb_id, result } => {
                    let res_ref = match &result {
                        Ok(m) => Ok(m),
                        Err(e) => Err(e.as_str()),
                    };
                    self.shell.apply_calc_workbook_open_result(&wb_id, res_ref);
                    wake = true;
                }
                ControlDelta::ApplyCalcTabGet { wb_id, result } => {
                    let res_ref = match &result {
                        Ok(m) => Ok(m),
                        Err(e) => Err(e.as_str()),
                    };
                    self.shell.apply_calc_tab_get_result(&wb_id, res_ref);
                    wake = true;
                }
                ControlDelta::ApplyCalcTabEdit {
                    wb_id,
                    tab_id,
                    client_edit_seq,
                    result,
                } => {
                    let res_ref = match &result {
                        Ok(m) => Ok(m),
                        Err((c, e)) => Err((*c, e.as_str())),
                    };
                    self.shell.apply_calc_tab_edit_result(
                        &wb_id,
                        &tab_id,
                        client_edit_seq,
                        res_ref,
                    );
                    wake = true;
                }
                ControlDelta::ApplyLivePtydFolders(map) => self.apply_live_ptyd_folders(&map),
                ControlDelta::PushHelperPluginLaunchError {
                    service_id,
                    message,
                } => {
                    self.push_helper_plugin_launch_error(&service_id, &message);
                }
                ControlDelta::SetActivePermissionGuide(guide) => {
                    self.set_active_permission_guide(Some(guide));
                    wake = true;
                }
                ControlDelta::IngestLogRecord(params) => {
                    self.ingest_log_record(&params);
                    self.wake_if_wire_inspector_active();
                }
                ControlDelta::ApplyWorkspacePollError {
                    sid,
                    cwd,
                    is_refresh,
                    is_explicit,
                    is_conflict,
                } => {
                    self.handle_workspace_poll_error(
                        &sid,
                        &cwd,
                        is_refresh,
                        is_explicit,
                        is_conflict,
                    );
                }
                ControlDelta::OnRemotePollDispatchFailed {
                    sid,
                    cwd,
                    is_refresh,
                    is_explicit,
                } => {
                    self.workspace.on_remote_poll_dispatch_failed(
                        sid,
                        cwd,
                        is_refresh,
                        is_explicit,
                    );
                }
                ControlDelta::ApplyWorkspacePollReply {
                    sid,
                    cwd,
                    result,
                    auto_prime_key,
                } => {
                    self.handle_workspace_poll_reply(
                        &sid,
                        &cwd,
                        &result,
                        auto_prime_key.as_deref(),
                    );
                }
                ControlDelta::ApplyStateDelta {
                    service_id,
                    key,
                    removed,
                    payload,
                    invalidate_workspace_poll,
                    print_went_online,
                    ptyd_online_edge,
                } => {
                    if invalidate_workspace_poll {
                        self.workspace.invalidate_remote_poll();
                    }
                    if print_went_online {
                        self.reset_print_shm_backoff();
                    }
                    match ptyd_online_edge {
                        Some(true) => self.set_ptyd_available(true),
                        Some(false) => self.on_ptyd_disconnected(),
                        None => {}
                    }
                    self.apply_state_delta(
                        service_id.as_deref(),
                        &key,
                        removed,
                        payload.as_ref(),
                    );
                }
                ControlDelta::ApplyJobProgress { method, params } => {
                    let _ = self.apply_event(&method, &params);
                }
                ControlDelta::NotifyHostWake => {
                    wake = true;
                }
            }
        }
        if wake {
            self.notify_host_wake();
        }
    }

    pub(crate) fn attach_prepared_pty_stream(
        &mut self,
        ui_session_id: &str,
        pty_session_id: String,
        prepared: PreparedPtyStream,
        framed: bool,
    ) -> Result<bool, RenderError> {
        if framed {
            self.attach_live_pty_for_session_framed(
                ui_session_id,
                pty_session_id,
                prepared.stream,
                prepared.initial_replay,
            )
        } else {
            self.attach_live_pty_for_session_with_replay(
                ui_session_id,
                pty_session_id,
                prepared.stream,
                prepared.initial_replay,
            )
        }
    }

    #[cfg(test)]
    pub(crate) fn check_print_shm_attach_eligible(
        &self,
        print_online: bool,
        device_id: &str,
    ) -> Result<(), &'static str> {
        if !print_online {
            Err("print_offline")
        } else if self.shell.active_print_device_id() != Some(device_id) {
            Err("print_tile_changed")
        } else {
            Ok(())
        }
    }

    #[cfg(test)]
    pub(crate) fn check_pty_stream_attach_eligible(
        &self,
        ui_session_id: &str,
        pty_session_id: &str,
    ) -> bool {
        let key = if ui_session_id.is_empty() {
            pty_session_id
        } else {
            ui_session_id
        };
        !self.shell.is_live_workspace()
            || self
                .shell
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == key)
            || self.shell.is_contextual_pty_session(key)
    }

    pub(crate) fn on_cmd_r_audit_ok(
        &mut self,
        result: &Map<String, Value>,
        dr_ok: bool,
        sid: String,
        cwd: String,
    ) {
        self.merge_auth_permissions_items(result);
        let still_live = self.has_live_session_matching_path(&sid, Path::new(&cwd));
        if dr_ok && self.workspace.tcc_gate().dr_state() == TccDrState::Stable && still_live {
            self.workspace_refresh = Some((sid, cwd));
            self.workspace_refresh_all = true;
        }
        self.notify_host_wake();
    }

    pub(crate) fn finish_recheck_tcc_probe(
        &mut self,
        active_ui_id: &str,
        probe_path: &Path,
        probe_outcome: Option<(TccProtectedFolder, &'static str, io::Result<()>)>,
    ) -> Vec<MuxTccProbeEntry> {
        let mut folder_recheck_entry: Option<MuxTccProbeEntry> = None;
        if let Some((folder, slug, read_res)) = probe_outcome {
            match read_res {
                Ok(()) => {
                    self.workspace.observe_tcc_probe_success(probe_path);
                    folder_recheck_entry = Some(MuxTccProbeEntry {
                        permission: slug.to_owned(),
                        status: "granted".to_owned(),
                    });
                }
                Err(err) if is_permission_denied_io_error(&err) => {
                    self.record_tcc_scope_paused(
                        active_ui_id,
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
        let mut entries = self.mux_tcc_report_entries();
        if let Some(entry) = folder_recheck_entry {
            entries.retain(|e| e.permission != entry.permission);
            entries.push(entry);
        }
        entries
    }

    pub(crate) fn snapshot_shutdown_flush(
        &mut self,
        ptyd_seen: bool,
        pty_list_checked: bool,
    ) -> ShutdownFlushSnapshot {
        let pending_print_closes = self.take_print_shm_closes();
        let active_print_sid = self.detach_print_shm();
        let pty_map = self.pty_id_by_session.clone();
        let final_pty_actions = self.drain_pty_actions();
        let (display_snapshot, workspace_snapshot, presets_snapshot, settings_snapshot) =
            self.snapshot_persisted_config(ptyd_seen, pty_list_checked);
        ShutdownFlushSnapshot {
            pending_print_closes,
            active_print_sid,
            pty_map,
            final_pty_actions,
            display_snapshot,
            workspace_snapshot,
            presets_snapshot,
            settings_snapshot,
        }
    }

    pub(crate) fn apply_service_health_for_bridge(
        &mut self,
        result: &Map<String, Value>,
    ) -> (bool, bool, bool, bool) {
        let (auth_on, speak_on, ptyd_on) = self.apply_service_health(result, true);
        let buddy_on = self
            .shell
            .monitor_wire()
            .snapshot()
            .daemons
            .iter()
            .any(|d| d.name == "owo-buddyd" && d.online);
        (auth_on, speak_on, ptyd_on, buddy_on)
    }

    fn apply_buddy_ask_outcome(
        &mut self,
        request_id: u64,
        result: Result<BuddyAskPayload, String>,
        sync_side_effects: bool,
    ) {
        let ok = result.is_ok();
        let now_ms = self.clock.now_ms();
        let _ = self
            .shell
            .apply_buddy_ask_response(request_id, result, now_ms);
        if sync_side_effects && ok {
            self.sync_runtime_side_effects();
        }
    }

    fn apply_helper_approval_outcome(
        &mut self,
        approval_id: &str,
        result: Result<&str, &str>,
    ) {
        self.shell
            .apply_helper_approval_result(approval_id, result);
    }

    fn record_print_shm_failure_if_active(&mut self, device_id: &str, err_msg: String) {
        if self.shell.active_print_device_id() == Some(device_id) {
            self.record_print_shm_failure(err_msg);
        }
    }

    fn apply_rpc_timeout_sweep(&mut self, sweep: TimeoutSweepDelta) {
        for request_id in sweep.buddy_asks {
            self.apply_buddy_ask_outcome(
                request_id,
                Err("Buddy request timed out.".to_owned()),
                false,
            );
        }
        for approval_id in sweep.helper_approvals {
            self.apply_helper_approval_outcome(&approval_id, Err("approval request timed out"));
        }
        for (context_key, retry_after_ms, err_msg) in sweep.contextual_ensure_timeouts {
            self.fail_contextual_ensure_with_error(&context_key, retry_after_ms, err_msg);
        }
        if let Some(err_msg) = sweep.shm_timeout_err {
            self.set_last_shm_error(Some(err_msg));
        }
        if let Some((device_id, err_msg)) = sweep.print_shm_timeout {
            self.record_print_shm_failure_if_active(&device_id, err_msg);
        }
        for (cwd, is_refresh) in sweep.workspace_timeouts {
            self.workspace
                .on_remote_poll_timeout(Path::new(&cwd), is_refresh);
        }
        for (wb_id, tab_id, client_edit_seq, err_msg) in sweep.calc_tab_edit_timeouts {
            self.shell.apply_calc_tab_edit_result(
                &wb_id,
                &tab_id,
                client_edit_seq,
                Err((ErrorCode::Timeout, err_msg.as_str())),
            );
        }
    }

    fn uncached_session_cwds_for_off_lock(&self) -> Option<OffLockSessionCwdBatch> {
        if !self.shell.is_live_workspace() {
            return None;
        }
        let (epoch, uncached) = self.workspace.collect_uncached_session_cwds(
            self.shell
                .workspace_session_fp_iter()
                .filter_map(|(_, _, cwd)| cwd),
        );
        if uncached.is_empty() {
            return None;
        }
        Some(OffLockSessionCwdBatch {
            epoch,
            probe: Arc::clone(self.workspace.probe()),
            gate: self.tcc_gate().clone(),
            cwds: uncached,
        })
    }

    pub(crate) fn plan_remote_poll_step(
        &mut self,
        resolved_session_cwds: Option<ResolvedSessionCwdBatch>,
        urgent_refresh: Option<(String, PathBuf)>,
        urgent_tcc_pause: Option<(String, String, TccProtectedFolder, TccGateBlockReason)>,
        refresh_all_roots: bool,
        auth_online: bool,
        workspace_pending: bool,
    ) -> Option<WorkspacePollAction> {
        if let Some(batch) = resolved_session_cwds {
            self.workspace
                .commit_resolved_session_cwds(batch.epoch, batch.resolved);
        }
        let descriptors = self.shell.workspace_session_descriptors();
        let active_sid = self.shell.left_rail().active_session_id().to_owned();
        let is_live_workspace = self.shell.is_live_workspace();
        let outcome = self.workspace.plan_remote_poll_step(RemotePollStepInput {
            sessions: &descriptors,
            active_session_id: &active_sid,
            urgent_refresh,
            urgent_tcc_pause,
            refresh_all_roots,
            is_live_workspace,
            auth_online,
            workspace_pending,
        });
        if outcome.tcc_state_changed {
            self.refresh_monitor_health_and_surfaces();
            self.notify_host_wake();
        }
        outcome.action
    }

    fn handle_workspace_poll_reply(
        &mut self,
        sid: &str,
        cwd: &Path,
        result: &Map<String, Value>,
        auto_prime_key: Option<&Path>,
    ) {
        let (descriptors, active_sid, title_revision, prev_empty, was_showing_tcc) =
            self.capture_panel_projection_inputs();
        let outcome = self.workspace.on_remote_poll_reply(RemotePollReplyInput {
            sid,
            cwd,
            result,
            auto_prime_key,
            ctx: PanelProjectionContext {
                sessions: &descriptors,
                active_session_id: &active_sid,
                title_revision,
                prev_tickets_empty_reason: prev_empty.as_deref(),
                was_showing_tcc_card: was_showing_tcc,
            },
        });
        self.apply_workspace_status_outcome(outcome);
        self.notify_host_wake();
    }

    fn handle_workspace_poll_error(
        &mut self,
        sid: &str,
        cwd: &Path,
        is_refresh: bool,
        is_explicit: bool,
        is_conflict: bool,
    ) {
        let (descriptors, active_sid, title_revision, prev_empty, was_showing_tcc) =
            self.capture_panel_projection_inputs();
        let outcome = self.workspace.on_remote_poll_error(RemotePollErrorInput {
            sid,
            cwd,
            is_refresh,
            is_explicit,
            is_conflict,
            ctx: PanelProjectionContext {
                sessions: &descriptors,
                active_session_id: &active_sid,
                title_revision,
                prev_tickets_empty_reason: prev_empty.as_deref(),
                was_showing_tcc_card: was_showing_tcc,
            },
        });
        let accepted = outcome.accepted;
        self.apply_workspace_status_outcome(outcome);
        if accepted {
            self.notify_host_wake();
        }
    }

    fn has_live_session_matching_path(&self, sid: &str, cwd: &Path) -> bool {
        let target_root = self.workspace.resolve_allowed_workspace_root(cwd);
        self.shell
            .workspace_session_fp_iter()
            .any(|(sess_id, _, sess_cwd)| {
                if sess_id != sid {
                    return false;
                }
                if sess_cwd.is_some_and(|raw| lexical_paths_equal(raw, cwd)) {
                    return true;
                }
                target_root.as_deref().is_some_and(|root| {
                    self.workspace.session_workspace_root(sess_id) == Some(root)
                })
            })
    }

    fn rollback_failed_preset_sync(&mut self, dropped: &[PtyShellAction], err_msg: &str) {
        for action in dropped {
            if let PtyShellAction::CreateSession { session_id, .. } = action {
                self.shell.rollback_optimistic_session(session_id);
            }
        }
        self.shell.report_preset_error(err_msg);
    }

    fn clear_contextual_pty(&mut self, context_key: Option<&str>, session_id: &str) {
        if let Some(key) = context_key {
            self.shell.clear_contextual_pty_session(key);
        } else {
            self.shell.clear_contextual_pty_by_session_id(session_id);
        }
        self.pty_id_by_session.remove(session_id);
    }

    pub(crate) fn bind_contextual_pty_and_check_open(
        &mut self,
        context_key: &str,
        sid: &str,
        agent_pill: Option<&str>,
        open_in_flight: bool,
    ) -> bool {
        self.shell
            .bind_contextual_pty_session(context_key, sid, agent_pill);
        !open_in_flight
            && self
                .shell
                .terminal_for_session(sid)
                .is_none_or(|t| !t.is_attached())
    }

    fn fail_contextual_ensure_with_error(
        &mut self,
        context_key: &str,
        retry_after_ms: u64,
        err_msg: String,
    ) {
        self.shell
            .fail_contextual_ensure(context_key, retry_after_ms);
        self.set_last_ptyd_error(Some(err_msg));
    }

    pub(crate) fn detach_closed_pty_streams(&mut self, ui_ids: &[String]) {
        for ui_id in ui_ids {
            self.shell.detach_pty_stream(ui_id);
        }
    }

    pub(crate) fn on_ptyd_disconnected(&mut self) {
        self.set_ptyd_available(false);
        self.shell.detach_all_pty_streams();
    }

    pub(crate) fn apply_config_get_snapshot(
        &mut self,
        cfg_map: &Map<String, Value>,
        rev: Option<u64>,
        reset_omitted: bool,
        config_sync: &ConfigSyncState,
    ) -> (Map<String, Value>, Result<ChromeStyle, RenderError>) {
        let mut live = cfg_map.clone();
        live.remove("mux.session_presets");
        if !reset_omitted {
            config_sync.preserve_unconflicted_pending(&mut live);
        }
        if reset_omitted {
            self.shell.clear_local_print_dismissal_overrides();
            self.shell
                .settings_mut()
                .reset_omitted_generic_defaults(&live);
            if !live.contains_key("display.color_scheme") {
                let inferred = live
                    .get("display.biome")
                    .and_then(Value::as_str)
                    .and_then(owo_packs::resolve_legacy_minimal_scheme_override)
                    .unwrap_or(owo_packs::DEFAULT_COLOR_SCHEME_ID);
                live.insert(
                    "display.color_scheme".into(),
                    Value::String(inferred.to_owned()),
                );
            }
            if !live.contains_key("display.custom_palette") {
                live.insert("display.custom_palette".into(), Value::Null);
            }
            if !live.contains_key("mux.skin") {
                live.insert("mux.skin".into(), Value::Null);
            }
        }
        let res = self.apply_config_map_with_rev(&live, rev);
        (live, res)
    }

    pub(crate) fn apply_artifact_list_outcome(
        &mut self,
        session: &str,
        pty: &str,
        cwd: &str,
        outcome: Result<(&Map<String, Value>, Vec<ArtifactEntry>), String>,
    ) -> bool {
        if self.pty_id_for_session(session) != Some(pty)
            || session != self.shell.left_rail().active_session_id()
        {
            return false;
        }
        let scope = if self.shell.is_live_workspace() {
            PanelProjectionScope::Full
        } else {
            PanelProjectionScope::ArtifactsOnly
        };
        match outcome {
            Ok((result, files)) => {
                if self.shell.active_session_cwd() != Path::new(cwd) {
                    return false;
                }
                let tcc_changed =
                    self.workspace
                        .apply_owner_artifacts(session, Path::new(cwd), files, result);
                if tcc_changed {
                    self.refresh_monitor_health_and_surfaces();
                } else {
                    let _ =
                        self.project_and_apply_workspace_panel(None, false, false, false, scope);
                }
                self.notify_host_wake();
                true
            }
            Err(err) => {
                self.workspace
                    .set_session_artifact_error(session, Some(err));
                let _ = self.project_and_apply_workspace_panel(None, false, false, false, scope);
                self.notify_host_wake();
                true
            }
        }
    }

    fn apply_buddy_ambient_result(&mut self, result: &Map<String, Value>) {
        if let Some(snap) = result.get("snapshot") {
            self.shell
                .left_rail_mut()
                .apply_ambient_prop_states(std::slice::from_ref(snap));
        }
        if let Some(stats) = result.get("stats") {
            self.shell.left_rail_mut().apply_ambient_stats_value(stats);
        }
    }

    pub(crate) fn apply_ptyd_session_list_reply(
        &mut self,
        requested_active: &str,
        result: &Map<String, Value>,
        clear_if_empty: bool,
        in_flight_set_cwds: &HashMap<String, String>,
        arm_workspace: bool,
        can_attach: bool,
    ) -> Option<(bool, Option<PersistedMuxWorkspace>, Option<String>)> {
        if self.shell.left_rail().active_session_id() != requested_active {
            return None;
        }
        let had_live = self.apply_live_ptyd_sessions_inner(result, clear_if_empty);
        let _ = self.replay_in_flight_set_cwds(in_flight_set_cwds);
        if had_live || clear_if_empty {
            self.set_last_ptyd_error(None);
        }
        let baseline = arm_workspace.then(|| self.persisted_workspace_state());
        let attach = (had_live
            && can_attach
            && !self.shell.terminal().is_attached()
            && self.shell.active_accepts_pty_input())
        .then(|| self.shell.left_rail().active_session_id().to_owned());
        Some((had_live, baseline, attach))
    }

    pub(crate) fn try_attach_print_shm(
        &mut self,
        print_online: bool,
        device_id: &str,
        fd: &std::os::fd::OwnedFd,
        sid: u32,
    ) -> (Option<(u32, &'static str)>, Option<String>) {
        let still_active = print_online && self.shell.active_print_device_id() == Some(device_id);
        if !still_active {
            let reason = if print_online {
                "print_tile_changed"
            } else {
                "print_offline"
            };
            return (Some((sid, reason)), None);
        }
        match self.attach_print_shm_fd(fd, sid, device_id.to_owned()) {
            Ok(replaced) => {
                self.notify_host_wake();
                (replaced.map(|old| (old, "print_shm_replaced")), None)
            }
            Err(err) => {
                let msg = format!("attach_print_shm_fd(stream_id={sid}) failed: {err}");
                self.record_print_shm_failure(msg.clone());
                (Some((sid, "print_shm_attach_failed")), Some(msg))
            }
        }
    }

    pub(crate) fn resolve_created_pty_session(
        &mut self,
        ui_session_id: &str,
        sid: &str,
        is_auto_bootstrap: bool,
        result: &Map<String, Value>,
    ) -> (String, bool, bool) {
        self.set_last_ptyd_error(None);
        let mut queue_refresh = false;
        let mut rekeyed = false;
        let resolved_ui = if self.shell.is_live_workspace()
            && (is_auto_bootstrap || self.shell.left_rail().sessions().is_empty())
        {
            let mut entry = result.clone();
            entry.entry("live".to_owned()).or_insert(Value::Bool(true));
            let mut list_map = Map::new();
            list_map.insert("sessions".to_owned(), Value::Array(vec![Value::Object(entry)]));
            let _ = self.apply_live_ptyd_sessions_inner(&list_map, true);
            sid.to_owned()
        } else if self.shell.is_live_workspace()
            && !ui_session_id.is_empty()
            && sid != ui_session_id
            && self.rekey_session_id(ui_session_id, sid)
        {
            rekeyed = true;
            queue_refresh = true;
            sid.to_owned()
        } else if self.shell.is_live_workspace()
            && self.shell.left_rail().sessions().iter().any(|s| s.id == sid)
        {
            sid.to_owned()
        } else {
            if self.shell.is_live_workspace() && sid != ui_session_id {
                queue_refresh = true;
            }
            ui_session_id.to_owned()
        };
        if let Some(cwd) = result
            .get("session")
            .and_then(|s| s.get("cwd"))
            .and_then(Value::as_str)
        {
            self.shell.apply_session_cwd(&resolved_ui, cwd);
        }
        (resolved_ui, queue_refresh, rekeyed)
    }

    pub(crate) fn apply_synced_presets(
        &mut self,
        entries: Vec<CustomSessionPreset>,
        startup_default: Option<&str>,
        apply_startup_default: bool,
    ) {
        let now = self.now_ms();
        self.shell.set_custom_session_presets(entries, now);
        if apply_startup_default {
            if let Some(default) = startup_default {
                self.shell.set_default_session_preset(Some(default), now);
            }
        }
    }

    pub(crate) fn apply_synced_agents(
        &mut self,
        registry: AgentRegistry,
        startup_default: Option<&str>,
        allow_startup_default: bool,
    ) -> Option<String> {
        let now = self.now_ms();
        self.shell.set_agent_registry(registry);
        if allow_startup_default && self.shell.default_session_preset().is_none() {
            if let Some(default) = startup_default {
                if self.shell.set_default_session_preset(Some(default), now) {
                    return Some(self.shell.effective_default_session_preset().to_owned());
                }
            }
        }
        None
    }

    fn push_helper_plugin_launch_error(&mut self, service_id: &str, message: &str) {
        self.shell
            .push_helper_plugin_launch_error(service_id, message);
        self.notify_host_wake();
    }

    pub(crate) fn take_recheck_tcc_unlock_target(
        &mut self,
        active_cwd: &Path,
    ) -> Option<(TccProtectedFolder, &'static str, TccFolderProbe)> {
        let unlock_target = self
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
                    .or_else(|| TccProtectedFolder::from_permission_slug(&g.permission))
            })?;
        if !self.unlock_tcc_scope(unlock_target) {
            return None;
        }
        unlock_target
            .permission_slug()
            .filter(|_| self.workspace().tcc_gate().classify_path(active_cwd) == unlock_target)
            .map(|slug| (unlock_target, slug, self.tcc_folder_probe()))
    }

    pub(crate) fn dr_unstable_offenders_for_bundle(&self, bundle_id: &str) -> Vec<String> {
        self.shell
            .monitor_wire()
            .snapshot()
            .permissions
            .iter()
            .filter(|r| r.has_unstable_dr() && (r.bundle_id == bundle_id || r.is_bare_daemon))
            .map(|r| r.app_name.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn pending_settings_url_open(
        &self,
    ) -> Option<(crate::monitor_wire::PermissionGuideState, Option<LinkOpener>)> {
        let guide = self
            .shell
            .monitor_wire()
            .snapshot()
            .active_permission_guide
            .clone()?;
        if guide.dr_blocked {
            return None;
        }
        Some((guide, self.permission_url_opener()))
    }

    fn record_caffeine_rpc_error(&mut self, is_screensaver_rpc: bool) {
        if is_screensaver_rpc {
            self.shell
                .settings_mut()
                .show_screensaver_power_description(
                    "Cannot save. Check OwO Control and retry.".to_owned(),
                );
        } else {
            let mode = self.caffeine.mode;
            self.shell.settings_mut().show_caffeine(
                mode,
                "Cannot save. Check OwO Control and retry.".to_owned(),
            );
        }
        self.notify_host_wake();
    }

    fn reset_caffeine_on_shutdown(&mut self) {
        self.caffeine = Caffeine::default();
        self.shell.top_bar_mut().display_awake_active = false;
    }
}

/// Uncached session CWDs snapshotted under lock for off-lock workspace root resolution.
pub(crate) struct OffLockSessionCwdBatch {
    pub(crate) epoch: u64,
    pub(crate) probe: Arc<dyn HostProbePort>,
    pub(crate) gate: TccScopeGate,
    pub(crate) cwds: Vec<PathBuf>,
}

pub(crate) struct ResolvedSessionCwdBatch {
    pub(crate) epoch: u64,
    pub(crate) resolved: Vec<ResolvedSessionCwd>,
}

pub(crate) struct WorkspaceRefreshGateSnapshot {
    pub(crate) decision: TccGateDecision,
    pub(crate) probe: Arc<dyn HostProbePort>,
    pub(crate) gate: TccScopeGate,
    pub(crate) folder_probe: TccFolderProbe,
}

pub(crate) struct ShutdownFlushSnapshot {
    pub(crate) pending_print_closes: Vec<(u32, &'static str)>,
    pub(crate) active_print_sid: Option<u32>,
    pub(crate) pty_map: HashMap<String, String>,
    pub(crate) final_pty_actions: Vec<PtyShellAction>,
    pub(crate) display_snapshot: PersistedDisplayState,
    pub(crate) workspace_snapshot: Option<PersistedMuxWorkspace>,
    pub(crate) presets_snapshot: PersistedSessionPresetsState,
    pub(crate) settings_snapshot: BTreeMap<String, Value>,
}

pub(crate) struct PreparedPtyStream {
    stream: UnixStream,
    initial_replay: Vec<u8>,
}

/// Converts a received `SCM_RIGHTS` PTY socket FD into a [`PreparedPtyStream`] and drains its
/// initial scrollback burst strictly outside `controller.lock()`.
pub(crate) fn prepare_pty_stream_off_lock(fd: OwnedFd) -> PreparedPtyStream {
    let mut stream = UnixStream::from(fd);
    let initial_replay = drain_initial_replay_bytes(&mut stream, Duration::from_millis(20));
    PreparedPtyStream {
        stream,
        initial_replay,
    }
}

/// Atomic single-lock control turn drained by [`crate::mux_control_session::MuxControlSession::poll_session_turn`].
///
/// Captures `MuxEffects` together with all correlated active-session, PTY, SHM, TCC gate, and
/// persisted config state under one lock so outbound dispatch avoids repeated re-locking.
pub(crate) struct OutboundTurn {
    pub(crate) effects: MuxEffects,
    pub(crate) clock_now_ms: u64,
    pub(crate) is_live_ws: bool,
    pub(crate) active_ui_id: String,
    pub(crate) active_cwd: String,
    pub(crate) stale_pty_streams: Vec<(String, u32)>,
    pub(crate) pending_print_closes: Vec<(u32, &'static str)>,
    pub(crate) stage_snapshot: Option<crate::external_view::MuxStageSnapshot>,
    pub(crate) force_owod_refresh: bool,
    pub(crate) ptyd_refresh_requested: bool,
    pub(crate) box_wake_requested: bool,
    pub(crate) artifact_opens: VecDeque<(String, PathBuf)>,
    pub(crate) workspace_refresh: Option<(String, String)>,
    pub(crate) workspace_refresh_all: bool,
    pub(crate) workspace_refresh_gate: Option<WorkspaceRefreshGateSnapshot>,
    pub(crate) uncached_session_cwds: Option<OffLockSessionCwdBatch>,
    pub(crate) tcc_report_entries: Vec<MuxTccProbeEntry>,
    pub(crate) needs_dr_audit_fallback: bool,
    pub(crate) show_files: bool,
    pub(crate) show_habitat: bool,
    pub(crate) buddy_enabled: bool,
    pub(crate) helper_thinking_request_id: Option<u64>,
    pub(crate) wire_inspector_open: bool,
    pub(crate) shm_attached: bool,
    pub(crate) active_print_device: Option<String>,
    pub(crate) print_shm_attached: bool,
    pub(crate) attached_print_device: Option<String>,
    pub(crate) print_shm_retry_ready: bool,
    pub(crate) pty_attached: bool,
    pub(crate) active_pty_detached: bool,
    pub(crate) active_is_non_pty: bool,
    pub(crate) live_pty_id: Option<String>,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) terminal_cell_metrics: crate::raster::TerminalCellMetrics,
    pub(crate) pty_map_snapshot: HashMap<String, String>,
    pub(crate) non_pty_session_ids: HashSet<String>,
    pub(crate) contextual_session_ids: HashSet<String>,
    pub(crate) remote_host_by_session: HashMap<String, String>,
    pub(crate) display_snapshot: PersistedDisplayState,
    pub(crate) workspace_snapshot: Option<PersistedMuxWorkspace>,
    pub(crate) print_dismissal_gen: u64,
    pub(crate) presets_snapshot: PersistedSessionPresetsState,
    pub(crate) settings_snapshot: BTreeMap<String, Value>,
}

/// Runs the 1Hz caffeine/screensaver power worker loop against a shared [`MuxController`].
pub(crate) fn run_caffeine_on_controller<
    T: MuxRenderTarget,
    C: Clock,
    B: AudioOutputBackend,
>(
    controller: Arc<Mutex<MuxController<T, C, B>>>,
    socket: Option<PathBuf>,
    rx: std::sync::mpsc::Receiver<Value>,
    shutdown: Arc<AtomicBool>,
) {
    use std::sync::mpsc::RecvTimeoutError;
    while !shutdown.load(Ordering::Acquire) {
        let mut is_screensaver_rpc = false;
        let wait_ms = controller
            .lock()
            .ok()
            .map(|guard| {
                let now_ms = guard.now_ms();
                1_000_u64.saturating_sub(now_ms % 1_000).max(1)
            })
            .unwrap_or(1_000);
        let result = match rx.recv_timeout(Duration::from_millis(wait_ms)) {
            Ok(payload) => {
                let (action, arguments, client_name) =
                    if let Some(action) = payload.get("action").and_then(Value::as_str) {
                        is_screensaver_rpc = true;
                        (action.to_owned(), json!({}), "mux-screensaver-ui")
                    } else {
                        (
                            "caffeine".to_owned(),
                            json!({"mode": payload}),
                            "mux-caffeine-ui",
                        )
                    };
                let params = Map::from_iter([
                    ("service_id".into(), json!("mux")),
                    ("action".into(), json!(action)),
                    ("arguments".into(), arguments),
                    (
                        "idempotency_key".into(),
                        json!(owo_ctl::generate_idempotency_key("mux-ui")),
                    ),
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
        let Ok(mut ctrl) = controller.lock() else {
            eprintln!("Caffeine controller unavailable");
            break;
        };
        let guard = ctrl.runtime_mut();
        if let Err(err) = result {
            if is_screensaver_rpc {
                eprintln!("Screensaver control RPC failed: {err}");
            } else {
                eprintln!("Caffeine change failed: {err}");
            }
            guard.record_caffeine_rpc_error(is_screensaver_rpc);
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
    // AppKit can retain the controller after the window loop exits.
    if let Ok(mut ctrl) = controller.lock() {
        ctrl.runtime_mut().reset_caffeine_on_shutdown();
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
                "Return current biome, chrome_style, show_habitat, active skin, pack_rev, shm state, and audio gating.",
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
                spec.input_schema
                    .insert("required".into(), json!(["row", "column"]));
                spec.input_schema.insert(
                    "properties".into(),
                    json!({
                        "row":{"type":"integer","minimum":0},
                        "column":{"type":"integer","minimum":0},
                        "expected":{"type":"string"},
                        "session":{"type":"string"}
                    }),
                );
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
            description: "120Hz Apple Silicon Variant #16 cockpit with DisplayPackStore.".to_owned(),
            route_params: Vec::new(),
            supports_capture: true,
            supports_inject: true,
            extra: Map::new(),
        }],
        macro_layers: Vec::new(),
        extra: Map::new(),
    }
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

fn should_retry_session_intent(attempt: u8, is_idempotent_select: bool, err: &CtlError) -> bool {
    attempt == 0 && is_idempotent_select && is_reconnectable_io_error(err)
}

fn coalesce_next_session_intent(
    queue: &mut VecDeque<(u64, crate::shell::SessionIntent)>,
) -> Option<(u64, crate::shell::SessionIntent)> {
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

pub(crate) fn start_session_client<C: LiveClockCatchUp + Send + Sync + 'static>(
    socket: PathBuf,
    connected: std::sync::Weak<()>,
    clock: Arc<C>,
) -> io::Result<mpsc::SyncSender<(u64, crate::shell::SessionIntent)>> {
    use crate::shell::SessionIntent;
    let (tx, rx) = mpsc::sync_channel::<(u64, SessionIntent)>(32);
    let socket_timeout = Duration::from_millis(SESSION_SELECT_BUDGET_MS);
    thread::Builder::new()
        .name("mux-session-selection".into())
        .spawn(move || {
            let mut client: Option<CtlClient<UnixStream>> = connect_config_client_with_timeout(
                &socket,
                "mux-session-selection",
                socket_timeout,
            )
            .ok();
            let mut queue: VecDeque<(u64, SessionIntent)> = VecDeque::new();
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
                let Some((_, intent)) = coalesce_next_session_intent(&mut queue) else {
                    continue;
                };
                clock.catch_up_live();
                let created = clock.now_ms();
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
                let idem_key = owo_ctl::generate_idempotency_key("mux-select");
                for attempt in 0..2u8 {
                    let elapsed_ms = clock.now_ms().saturating_sub(created);
                    let budget =
                        Duration::from_millis(SESSION_SELECT_BUDGET_MS.saturating_sub(elapsed_ms));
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
                        ("idempotency_key".into(), json!(idem_key)),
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
    let mut client =
        CtlClient::connect_with_policy(socket_path, timeout, &PeerAuthPolicy::default())?;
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
    expected_rev: Option<u64>,
) -> Result<Map<String, Value>, CtlError> {
    let params = ConfigSetParams {
        entries,
        expected_rev,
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
    let params = build_config_set_params(origin_client_id, entries, None)?;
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
        if cur_display.biome != prev.biome {
            out.push((
                "display.biome".to_owned(),
                Value::String(cur_display.biome.clone()),
            ));
        }
        if cur_display.color_scheme != prev.color_scheme {
            out.push((
                "display.color_scheme".to_owned(),
                Value::String(cur_display.color_scheme.clone()),
            ));
        }
        if cur_display.custom_palette != prev.custom_palette {
            out.push((
                "display.custom_palette".to_owned(),
                cur_display
                    .custom_palette
                    .clone()
                    .unwrap_or(Value::Null),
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
pub(crate) struct DisplayStartupOverrides {
    biome: bool,
}

impl DisplayStartupOverrides {
    pub(crate) fn from_pre_startup(display: &PersistedDisplayState) -> Self {
        Self {
            biome: display.biome != DEFAULT_BIOME,
        }
    }

    pub(crate) fn filter_startup_cfg(self, cfg_map: &Map<String, Value>) -> Map<String, Value> {
        let mut filtered = cfg_map.clone();
        if self.biome {
            filtered.remove("display.biome");
        }
        filtered
    }
}

pub(crate) struct ConfigSyncState {
    pub(crate) origin_client_id: String,
    pub(crate) known_config_rev: Arc<AtomicU64>,
    last_display: Option<PersistedDisplayState>,
    pub(crate) last_workspace: Option<PersistedMuxWorkspace>,
    pub(crate) last_presets: Option<PersistedSessionPresetsState>,
    pub(crate) last_settings: Option<BTreeMap<String, Value>>,
    pub(crate) preset_edits: Vec<Value>,
    pub(crate) pending_entries: BTreeMap<String, Value>,
    pending_baselines: HashMap<String, Value>,
    in_flight_keys: HashSet<String>,
    in_flight_superseded: HashSet<String>,
    pending_print_dismissal_gen: Option<u64>,
    in_flight_print_dismissal_gen: Option<u64>,
    acked_print_dismissal_gen: Option<u64>,
    first_dirty_at: Option<u64>,
    last_dirty_at: Option<u64>,
    retry_after: Option<u64>,
    writer: Option<CtlClient<UnixStream>>,
}

impl ConfigSyncState {
    pub(crate) fn new() -> Self {
        let pid = std::process::id().max(1);
        let seq = CONFIG_WRITER_SEQ.fetch_add(1, Ordering::Relaxed);
        Self {
            origin_client_id: format!("owo-mux-cfg-{pid}-{seq}"),
            known_config_rev: Arc::new(AtomicU64::new(0)),
            last_display: None,
            last_workspace: None,
            last_presets: None,
            last_settings: None,
            preset_edits: Vec::new(),
            pending_entries: BTreeMap::new(),
            pending_baselines: HashMap::new(),
            in_flight_keys: HashSet::new(),
            in_flight_superseded: HashSet::new(),
            pending_print_dismissal_gen: None,
            in_flight_print_dismissal_gen: None,
            acked_print_dismissal_gen: None,
            first_dirty_at: None,
            last_dirty_at: None,
            retry_after: None,
            writer: None,
        }
    }

    pub(crate) fn note_config_rev(&self, rev: Option<u64>) {
        if let Some(r) = rev {
            if r > 0 {
                let _ = self.known_config_rev.fetch_max(r, Ordering::AcqRel);
            }
        }
    }

    pub(crate) fn arm_display_baseline(&mut self, display: PersistedDisplayState) {
        self.last_display = Some(display);
    }

    pub(crate) fn arm_display_baseline_and_seed(
        &mut self,
        display: PersistedDisplayState,
        startup_cfg: Option<&Map<String, Value>>,
        overrides: DisplayStartupOverrides,
        now_ms: u64,
    ) {
        if let Some(cfg_map) = startup_cfg {
            let stored = cfg_map.get("display.biome").and_then(Value::as_str);
            if stored.is_none() || (overrides.biome && stored != Some(display.biome.as_str())) {
                self.pending_entries.insert(
                    "display.biome".to_owned(),
                    Value::String(display.biome.clone()),
                );
            }
            if !self.pending_entries.is_empty() {
                self.first_dirty_at.get_or_insert(now_ms);
                self.last_dirty_at = Some(now_ms);
            }
        }
        self.arm_display_baseline(display);
    }

    pub(crate) fn arm_workspace_baseline(&mut self, ws: PersistedMuxWorkspace) {
        self.last_workspace = Some(ws);
    }

    pub(crate) fn arm_workspace_baseline_and_seed(
        &mut self,
        ws: PersistedMuxWorkspace,
        seed_write: bool,
        remote_ws_baseline: Option<&Value>,
        print_dismissal_gen: u64,
        now_ms: u64,
    ) {
        if seed_write {
            if let Ok(val) = serde_json::to_value(&ws) {
                if let Some(base) = remote_ws_baseline {
                    self.pending_baselines
                        .entry("mux.workspace".to_owned())
                        .or_insert_with(|| base.clone());
                }
                self.pending_entries.insert("mux.workspace".to_owned(), val);
                self.pending_print_dismissal_gen = Some(print_dismissal_gen);
                self.first_dirty_at.get_or_insert(now_ms);
                self.last_dirty_at = Some(now_ms);
            }
        }
        self.arm_workspace_baseline(ws);
    }

    pub(crate) fn note_pending_print_dismissal_gen(&mut self, gen: u64) {
        if self.pending_entries.contains_key("mux.workspace") {
            self.pending_print_dismissal_gen = Some(gen);
        }
    }

    pub(crate) fn take_acked_print_dismissal_gen(&mut self) -> Option<u64> {
        self.acked_print_dismissal_gen.take()
    }

    /// Re-queues `"mux.workspace"` after a remote config apply when local unsynced print
    /// dismissals/reopens were preserved over stale/diverged remote workspace JSON.
    pub(crate) fn reconcile_unsynced_workspace_after_remote_apply(
        &mut self,
        remote_ws_val: Option<&Value>,
        local_ws: &PersistedMuxWorkspace,
        print_dismissal_gen: u64,
        now_ms: u64,
    ) {
        self.in_flight_superseded.remove("mux.workspace");
        if let Some(base) = remote_ws_val {
            self.pending_baselines
                .insert("mux.workspace".to_owned(), base.clone());
        }
        if let Ok(val) = serde_json::to_value(local_ws) {
            self.pending_entries.insert("mux.workspace".to_owned(), val);
            self.pending_print_dismissal_gen = Some(print_dismissal_gen);
            self.first_dirty_at.get_or_insert(now_ms);
            self.last_dirty_at = Some(now_ms);
        }
    }

    pub(crate) fn arm_presets_baseline(&mut self, presets: PersistedSessionPresetsState) {
        self.last_presets = Some(presets);
    }

    pub(crate) fn arm_settings_baseline(&mut self, settings: BTreeMap<String, Value>) {
        self.last_settings = Some(settings);
    }

    pub(crate) fn observe_settings(&mut self, settings: BTreeMap<String, Value>, now_ms: u64) {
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
                    self.pending_baselines
                        .entry(key.clone())
                        .or_insert_with(|| prev_val.clone());
                    self.pending_entries.insert(key.clone(), val.clone());
                    changed = true;
                }
            }
        }
        self.last_settings = Some(settings);
        if changed {
            self.first_dirty_at.get_or_insert(now_ms);
            self.last_dirty_at = Some(now_ms);
        }
    }

    pub(crate) fn on_remote_presets_applied(&mut self, presets: PersistedSessionPresetsState) {
        self.last_presets = Some(presets);
    }

    pub(crate) fn observe_presets(&mut self, presets: PersistedSessionPresetsState, now_ms: u64) {
        let Some(prev) = self.last_presets.as_ref() else {
            self.last_presets = Some(presets);
            return;
        };
        let mut changed = false;
        if presets.default_session_preset != prev.default_session_preset {
            self.pending_baselines
                .entry("mux.default_session_preset".to_owned())
                .or_insert_with(|| Value::String(prev.default_session_preset.clone()));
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
            self.first_dirty_at.get_or_insert(now_ms);
            self.last_dirty_at = Some(now_ms);
        }
    }

    // Serialize catalog edits on the existing control writer, outside the UI
    // lock. A launch in the same batch must follow the owner's acknowledgement.
    pub(crate) fn sync_presets(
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
            params.insert(
                "idempotency_key".into(),
                Value::String(generate_idempotency_key("mux-preset")),
            );
            let mut client = match self.writer.take() {
                Some(client) => client,
                None => connect_config_client(socket_path, &self.origin_client_id)?,
            };
            let mut reply = client.call("service.call", params)?;
            self.writer = Some(client);
            let entries = reply
                .remove("presets")
                .ok_or_else(|| CtlError::InvalidFrame("missing ptyd preset catalog".into()))?;
            latest = Some(
                serde_json::from_value(entries)
                    .map_err(|e| CtlError::InvalidFrame(e.to_string()))?,
            );
        }
        Ok(latest)
    }

    pub(crate) fn should_suppress_echo(&self, payload: Option<&Map<String, Value>>) -> bool {
        payload
            .and_then(|p| p.get("origin_client_id"))
            .and_then(Value::as_str)
            == Some(self.origin_client_id.as_str())
    }

    /// Removes from `live` any locally-edited pending key whose remote value still equals our
    /// pre-edit baseline (no concurrent remote edit on that key), preserving unconflicted local
    /// edits across unrelated `config.changed` refreshes.
    fn preserve_unconflicted_pending(&self, live: &mut Map<String, Value>) {
        if self.pending_entries.is_empty() && self.in_flight_keys.is_empty() {
            return;
        }
        for key in self.pending_entries.keys().chain(self.in_flight_keys.iter()) {
            if let Some(base) = self.pending_baselines.get(key) {
                if live.get(key) == Some(base) {
                    live.remove(key);
                }
            }
        }
    }

    pub(crate) fn on_remote_config_applied(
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
            self.pending_baselines.remove(key);
            if key == "mux.workspace" {
                self.pending_print_dismissal_gen = None;
            }
            self.in_flight_superseded.insert(key.clone());
        }
        if self.pending_entries.is_empty() {
            self.first_dirty_at = None;
            self.last_dirty_at = None;
        }
    }

    pub(crate) fn observe(
        &mut self,
        display: PersistedDisplayState,
        workspace: Option<PersistedMuxWorkspace>,
        now_ms: u64,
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
        if !changes.is_empty() {
            for (k, v) in changes {
                if k == "mux.workspace" && !self.pending_baselines.contains_key("mux.workspace") {
                    if let Some(prev_val) = self
                        .last_workspace
                        .as_ref()
                        .and_then(|ws| serde_json::to_value(ws).ok())
                    {
                        self.pending_baselines.insert(k.clone(), prev_val);
                    }
                }
                self.pending_entries.insert(k, v);
            }
            self.first_dirty_at.get_or_insert(now_ms);
            self.last_dirty_at = Some(now_ms);
        }
        self.last_display = Some(display);
        if let Some(ws) = workspace {
            self.last_workspace = Some(ws);
        }
    }

    pub(crate) fn flush_now(&mut self, socket_path: &Path, now_ms: u64) {
        if self.pending_entries.is_empty() {
            return;
        }
        let batch: Vec<(String, Value)> = self
            .pending_entries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        match send_config_batch(
            &mut self.writer,
            socket_path,
            &self.origin_client_id,
            &self.known_config_rev,
            &batch,
        ) {
            Ok(_) => {
                if let Some(gen) = self.pending_print_dismissal_gen.take() {
                    self.acked_print_dismissal_gen = Some(gen);
                }
                self.pending_entries.clear();
                self.pending_baselines.clear();
                self.in_flight_keys.clear();
                self.first_dirty_at = None;
                self.last_dirty_at = None;
                self.retry_after = None;
            }
            Err((err, _conflict)) => {
                self.retry_after = Some(now_ms.saturating_add(
                    u64::try_from(CONFIG_WRITE_RETRY_BACKOFF.as_millis()).unwrap_or(u64::MAX),
                ));
                eprintln!("owo-mux config.set persist warning: {err}");
            }
        }
    }

    fn take_due_entries(
        &mut self,
        now_ms: u64,
        hold_default_preset: bool,
    ) -> Option<Vec<(String, Value)>> {
        self.take_entries_inner(now_ms, hold_default_preset, false)
    }

    fn take_entries_now(
        &mut self,
        now_ms: u64,
        hold_default_preset: bool,
    ) -> Option<Vec<(String, Value)>> {
        self.take_entries_inner(now_ms, hold_default_preset, true)
    }

    fn take_entries_inner(
        &mut self,
        now_ms: u64,
        hold_default_preset: bool,
        force: bool,
    ) -> Option<Vec<(String, Value)>> {
        if self.pending_entries.is_empty() {
            return None;
        }
        if !force && self.retry_after.is_some_and(|t| now_ms < t) {
            return None;
        }
        if !force {
            let debounce_ready = self.last_dirty_at.is_some_and(|t| {
                now_ms.saturating_sub(t)
                    >= u64::try_from(CONFIG_WRITE_DEBOUNCE.as_millis()).unwrap_or(u64::MAX)
            });
            let max_wait_ready = self.first_dirty_at.is_some_and(|t| {
                now_ms.saturating_sub(t)
                    >= u64::try_from(CONFIG_WRITE_MAX_WAIT.as_millis()).unwrap_or(u64::MAX)
            });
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
        self.in_flight_keys = batch.iter().map(|(k, _)| k.clone()).collect();
        self.in_flight_print_dismissal_gen = if self.in_flight_keys.contains("mux.workspace") {
            self.pending_print_dismissal_gen.take()
        } else {
            None
        };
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
        now_ms: u64,
        immediate_conflict_retry: bool,
    ) {
        let superseded = std::mem::take(&mut self.in_flight_superseded);
        self.in_flight_keys.clear();
        let in_flight_gen = self.in_flight_print_dismissal_gen.take();
        match result {
            Ok(()) => {
                if let Some(gen) = in_flight_gen {
                    self.acked_print_dismissal_gen = Some(gen);
                }
                self.retry_after = None;
                self.pending_baselines
                    .retain(|k, _| self.pending_entries.contains_key(k));
            }
            Err((failed_entries, err_msg)) => {
                for (key, value) in failed_entries {
                    if !superseded.contains(&key) {
                        self.pending_entries.entry(key).or_insert(value);
                    }
                }
                if self.pending_entries.contains_key("mux.workspace")
                    && self.pending_print_dismissal_gen.is_none()
                {
                    self.pending_print_dismissal_gen = in_flight_gen;
                }
                if !self.pending_entries.is_empty() {
                    self.first_dirty_at.get_or_insert(now_ms);
                    self.last_dirty_at.get_or_insert(now_ms);
                }
                self.retry_after = if immediate_conflict_retry {
                    Some(now_ms)
                } else {
                    Some(now_ms.saturating_add(
                        u64::try_from(CONFIG_WRITE_RETRY_BACKOFF.as_millis()).unwrap_or(u64::MAX),
                    ))
                };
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
) -> Result<Map<String, Value>, CtlError> {
    let mut outcome: Result<Map<String, Value>, CtlError> =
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
            Ok(res) => {
                *writer = Some(client);
                outcome = Ok(res);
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
    outcome
}

fn send_config_batch(
    writer: &mut Option<CtlClient<UnixStream>>,
    socket_path: &Path,
    origin_client_id: &str,
    known_config_rev: &AtomicU64,
    batch: &[(String, Value)],
) -> Result<Option<u64>, (String, bool)> {
    let entries: Vec<ConfigSetEntry> = batch
        .iter()
        .map(|(key, value)| ConfigSetEntry {
            key: key.clone(),
            value: value.clone(),
            extra: Map::new(),
        })
        .collect();
    let expected = {
        let cur = known_config_rev.load(Ordering::Acquire);
        (cur > 0).then_some(cur)
    };
    let params = match build_config_set_params(origin_client_id, entries, expected) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("owo-mux config.set serialize warning: {err}");
            return Ok(None);
        }
    };
    match send_config_rpc(writer, socket_path, origin_client_id, "config.set", params) {
        Ok(res) => {
            let new_rev = res.get("config_rev").and_then(Value::as_u64);
            if let Some(r) = new_rev {
                if r > 0 {
                    let _ = known_config_rev.fetch_max(r, Ordering::AcqRel);
                }
            }
            Ok(new_rev)
        }
        Err(CtlError::Remote(err_obj)) if err_obj.code == ErrorCode::Conflict => {
            if let Some(cur) = err_obj
                .data
                .as_ref()
                .and_then(|d| d.get("current_rev"))
                .and_then(Value::as_u64)
            {
                known_config_rev.store(cur, Ordering::Release);
            }
            Err((
                format!("{}: {}", err_obj.code.as_str(), err_obj.message),
                true,
            ))
        }
        Err(err) => Err((err.to_string(), false)),
    }
}

pub(crate) enum ConfigWriteJob {
    SetBatch(Vec<(String, Value)>),
    UndoLast,
}

type SetBatchErr = (Vec<(String, Value)>, String, bool);

enum ConfigWriteOutcome {
    SetBatch(Result<Option<u64>, SetBatchErr>),
    Undo(Result<(), String>),
}

/// Dedicated background `PeerRole::Client` worker that executes debounced `config.set` and
/// `config.undo` RPCs off `run_owod_mux_loop` so slow DB writes or reconnects never stall
/// incoming hub frames.
pub(crate) struct ConfigWriterWorker {
    tx: Option<mpsc::Sender<ConfigWriteJob>>,
    rx: mpsc::Receiver<ConfigWriteOutcome>,
    handle: Option<thread::JoinHandle<()>>,
    in_flight: bool,
}

impl ConfigWriterWorker {
    #[cfg(test)]
    pub(crate) fn in_memory() -> (Self, mpsc::Receiver<ConfigWriteJob>) {
        let (job_tx, job_rx) = mpsc::channel::<ConfigWriteJob>();
        let (_res_tx, res_rx) = mpsc::channel();
        (
            Self {
                tx: Some(job_tx),
                rx: res_rx,
                handle: None,
                in_flight: false,
            },
            job_rx,
        )
    }

    pub(crate) fn spawn(
        socket_path: PathBuf,
        origin_client_id: String,
        known_config_rev: Arc<AtomicU64>,
    ) -> io::Result<Self> {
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
                            &known_config_rev,
                            &batch,
                        ) {
                            Ok(new_rev) => ConfigWriteOutcome::SetBatch(Ok(new_rev)),
                            Err((err, conflict)) => {
                                ConfigWriteOutcome::SetBatch(Err((batch, err, conflict)))
                            }
                        },
                        ConfigWriteJob::UndoLast => ConfigWriteOutcome::Undo(
                            send_config_rpc(
                                &mut writer,
                                &socket_path,
                                &origin_client_id,
                                "config.undo",
                                Map::new(),
                            )
                            .map(|res| {
                                if let Some(r) = res.get("config_rev").and_then(Value::as_u64) {
                                    known_config_rev.store(r, Ordering::Release);
                                }
                            })
                            .map_err(|err| err.to_string()),
                        ),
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

    pub(crate) fn poll_completions(&mut self, config_sync: &mut ConfigSyncState, now_ms: u64) -> bool {
        let mut needs_config_refresh = false;
        while let Ok(outcome) = self.rx.try_recv() {
            self.in_flight = false;
            match outcome {
                ConfigWriteOutcome::SetBatch(Ok(new_rev)) => {
                    config_sync.note_config_rev(new_rev);
                    config_sync.on_async_flush_result(Ok(()), now_ms, false);
                }
                ConfigWriteOutcome::SetBatch(Err((failed, err, conflict))) => {
                    // On `expected_rev` CONFLICT, `send_config_batch` has already
                    // advanced `known_config_rev` to `current_rev`. Retry the queued batch
                    // immediately against `current_rev` instead of triggering a destructive
                    // `config.get(reset_omitted=true)` that would revert the user's edit.
                    config_sync.on_async_flush_result(Err((failed, err)), now_ms, conflict);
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

    pub(crate) fn send_undo(&mut self, action: &ConfigUndoAction, config_sync: &mut ConfigSyncState) -> bool {
        let ConfigUndoAction::UndoLast { key } = action;
        // If the undone edit was still sitting in the local debounce queue (never written to
        // `owod`), cancel it locally so we never undo an unrelated prior global revision.
        if config_sync.pending_entries.remove(key).is_some() {
            if key == "mux.workspace" {
                config_sync.pending_print_dismissal_gen = None;
            }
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
        config_sync.pending_print_dismissal_gen = None;
        config_sync.first_dirty_at = None;
        config_sync.last_dirty_at = None;
        if tx.send(ConfigWriteJob::UndoLast).is_ok() {
            self.in_flight = true;
            true
        } else {
            false
        }
    }

    pub(crate) fn flush_if_due(
        &mut self,
        config_sync: &mut ConfigSyncState,
        now_ms: u64,
        hold_default_preset: bool,
    ) {
        self.flush_inner(config_sync, now_ms, hold_default_preset, false);
    }

    pub(crate) fn flush_now_async(
        &mut self,
        config_sync: &mut ConfigSyncState,
        now_ms: u64,
        hold_default_preset: bool,
    ) {
        self.flush_inner(config_sync, now_ms, hold_default_preset, true);
    }

    /// Force-flush pending startup config and wait until the writer finishes or times out.
    pub(crate) fn flush_pending_blocking<C: LiveClockCatchUp>(
        &mut self,
        config_sync: &mut ConfigSyncState,
        clock: &C,
    ) {
        if config_sync.pending_entries.is_empty() {
            return;
        }
        clock.catch_up_live();
        let start_ms = clock.now_ms();
        self.flush_now_async(config_sync, start_ms, false);
        let deadline = start_ms.saturating_add(2_000);
        loop {
            clock.catch_up_live();
            let now_ms = clock.now_ms();
            let _ = self.poll_completions(config_sync, now_ms);
            if !self.in_flight || now_ms >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        clock.catch_up_live();
        let _ = self.poll_completions(config_sync, clock.now_ms());
    }

    fn flush_inner(
        &mut self,
        config_sync: &mut ConfigSyncState,
        now_ms: u64,
        hold_default_preset: bool,
        force: bool,
    ) {
        if self.in_flight || self.tx.is_none() {
            return;
        }
        let batch = if force {
            config_sync.take_entries_now(now_ms, hold_default_preset)
        } else {
            config_sync.take_due_entries(now_ms, hold_default_preset)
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
                        now_ms,
                        false,
                    );
                }
                Err(_) => {}
            }
        }
    }

    pub(crate) fn finish_and_join(&mut self, config_sync: &mut ConfigSyncState, now_ms: u64) {
        self.tx = None;
        if let Some(handle) = self.handle.take() {
            if handle.join().is_err() {
                eprintln!("owo-mux config writer thread panicked during shutdown");
            }
        }
        let _ = self.poll_completions(config_sync, now_ms);
    }
}

impl Drop for ConfigWriterWorker {
    fn drop(&mut self) {
        self.tx = None;
    }
}

pub(crate) fn service_entry_is_online(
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

pub(crate) fn fail_closed_mux_gate_decision(cwd: &Path) -> TccGateDecision {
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

pub(crate) struct ConnectedMuxHub {
    pub(crate) session: DaemonSession<UnixStream>,
    pub(crate) max_frame_bytes: usize,
    pub(crate) pid: u32,
}

pub(crate) struct SessionControlGuard<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> {
    controller: Arc<Mutex<MuxController<T, C, B>>>,
    _selection_lifetime: Arc<()>,
    clean_shutdown: bool,
}

impl<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> SessionControlGuard<T, C, B> {
    pub(crate) const fn new(
        controller: Arc<Mutex<MuxController<T, C, B>>>,
        selection_lifetime: Arc<()>,
    ) -> Self {
        Self {
            controller,
            _selection_lifetime: selection_lifetime,
            clean_shutdown: false,
        }
    }

    pub(crate) const fn mark_clean_shutdown(&mut self) {
        self.clean_shutdown = true;
    }
}

impl<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> Drop for SessionControlGuard<T, C, B> {
    fn drop(&mut self) {
        if let Ok(mut ctrl) = self.controller.lock() {
            let guard = ctrl.runtime_mut();
            let detached_print = guard.detach_print_shm().is_some();
            guard.print_shm_closes.clear();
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
pub fn run_owod_mux_reconnecting_loop<
    T: MuxRenderTarget,
    C: LiveClockCatchUp + Send + Sync + 'static,
    B: AudioOutputBackend,
>(
    socket_path: &Path,
    controller: Arc<Mutex<MuxController<T, C, B>>>,
    shutdown: Arc<AtomicBool>,
) -> RunnerExit {
    if let Ok(mut ctrl) = controller.lock() {
        let guard = ctrl.runtime_mut();
        guard.shell.require_selection_control();
        guard.helper_agent_runner.bind_control(socket_path);
        if !socket_path.exists() {
            guard.set_hub_reconnecting(RECONNECTING_TO_OWO_MSG);
        }
    }
    let sync_cursor = std::cell::RefCell::new(SyncCursor::new());
    let idempotency = std::cell::RefCell::new(IdempotencyTable::default());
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
                        if let Ok(mut ctrl) = controller.lock() {
                            ctrl.runtime_mut()
                                .set_hub_reconnecting(RECONNECTING_TO_OWO_MSG);
                        }
                    }
                    Err(err)
                }
            }
        },
        |hub| {
            let mut cursor_slot = sync_cursor.borrow_mut();
            let mut idem_slot = idempotency.borrow_mut();
            match MuxControlSession::run_unix_connected_session(
                socket_path,
                hub,
                Arc::clone(&controller),
                Arc::clone(&shutdown),
                &mut cursor_slot,
                &mut idem_slot,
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
        if let Ok(mut ctrl) = controller.lock() {
            let msg = runner.last_error().map_or_else(
                || "OwO Control halted on security error".to_owned(),
                |e| format!("OwO Control security error: {e}"),
            );
            ctrl.runtime_mut().set_hub_security_halted(msg);
        }
    }
    exit
}

/// Runs a single connected session of the outbound-only `owo-mux` service loop on `owod.sock`
/// (`service_id = "mux"`), handling `state.delta`, `event.emit`, `log.record` (`log.subscribe`),
/// `stream.open` buddy SHM and `owo-ptyd` `socketpair` PTY handoffs, and `mux.capture`/`mux.inject`.
pub fn run_owod_mux_loop<
    T: MuxRenderTarget,
    C: LiveClockCatchUp + Send + Sync + 'static,
    B: AudioOutputBackend,
>(
    socket_path: &Path,
    controller: Arc<Mutex<MuxController<T, C, B>>>,
    shutdown: Arc<AtomicBool>,
) -> Result<MuxExitReason, RenderError> {
    {
        let mut ctrl = controller
            .lock()
            .map_err(|_| RenderError::CommandExecution("Mux controller unavailable".into()))?;
        let guard = ctrl.runtime_mut();
        guard.shell.require_selection_control();
        guard.helper_agent_runner.bind_control(socket_path);
    }
    let mut cursor = SyncCursor::new();
    let mut idempotency = IdempotencyTable::default();
    let hub = connect_mux_hub(socket_path, cursor.clone())?;
    match MuxControlSession::run_unix_connected_session(
        socket_path,
        hub,
        controller,
        shutdown,
        &mut cursor,
        &mut idempotency,
    )? {
        ConnectedMuxExit::HubDraining { .. } => Ok(MuxExitReason::HubDraining),
        ConnectedMuxExit::ShutdownSignal => Ok(MuxExitReason::ShutdownSignal),
        ConnectedMuxExit::HubDisconnected => Ok(MuxExitReason::HubDisconnected),
    }
}

pub(crate) fn set_caffeine<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
    socket: &Path,
    controller: &Arc<Mutex<MuxController<T, C, B>>>,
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
    let mut ctrl = controller
        .lock()
        .map_err(|_| (ErrorCode::InternalError, "Mux unavailable".to_owned()))?;
    write_owod_global_config(socket, "mux-caffeine", vec![entry]).map_err(|err| {
        (
            ErrorCode::InternalError,
            format!("Cannot save Caffeine. {err}. Check OwO Control and retry."),
        )
    })?;
    let guard = ctrl.runtime_mut();
    guard.caffeine.mode = mode;
    guard.refresh_caffeine();
    Ok(Map::from_iter([(
        "caffeine".into(),
        guard.caffeine.status(),
    )]))
}

pub(crate) fn handle_mux_service_call<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend>(
    controller: &Arc<Mutex<MuxController<T, C, B>>>,
    action: &str,
    arguments: Option<&Map<String, Value>>,
    deadline_unix_ms: Option<u64>,
) -> Result<Map<String, Value>, (ErrorCode, String)> {
    let _metric = owo_ctl::metrics::span("mux", "mux.service_call").with_field("action", action);
    let mut ctrl = controller.lock().map_err(|_| {
        (
            ErrorCode::InternalError,
            "mux controller lock poisoned".to_owned(),
        )
    })?;
    match action {
        "status" => Ok(ctrl.status()),
        "screensaver_start" | "screensaver_stop" | "screensaver_status" => {
            if arguments.is_some_and(|a| !a.is_empty()) {
                return Err((
                    ErrorCode::InvalidParams,
                    format!("mux.{action} takes no arguments"),
                ));
            }
            let guard = ctrl.runtime_mut();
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
            let shell = ctrl.runtime_mut().shell_mut();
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
            let guard = ctrl.runtime();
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
            drop(ctrl);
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
            let cap = ctrl.capture(&req).map_err(render_err_to_wire)?;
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
            let outcome = ctrl.handle_inject(&batch).map_err(render_err_to_wire)?;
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
            let direction =
                crate::terminal_vt::PromptJumpDirection::parse(dir_str).ok_or_else(invalid)?;
            let shell = ctrl.runtime_mut().shell_mut();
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
            let shell = ctrl.runtime_mut().shell_mut();
            validate_terminal_action_target(shell, args.get("session"), &invalid)?;
            if let Some(row) = vis_row {
                if row >= usize::from(shell.terminal().with_vt(|vt| vt.rows())) {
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
            let guard = ctrl.runtime_mut();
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
    use std::time::Instant;

    use super::*;
    use crate::audio_queue::MockAudioBackend;
    use crate::clock::ManualClock;
    use crate::monitor_wire::MonitorAction;
    use crate::raster::DEFAULT_TERMINAL_FONT_FAMILY;
    use crate::render_target::MetalOffscreenTarget;
    use crate::right_panel::{ActiveTccCardUpdate, RightPanelTccCard, TicketEntry};
    use crate::shell::{load_buddy_sprite_sheet, BuddyShellAction, SpeakShellAction};
    use crate::workspace_data_engine::{
        auto_prime_candidate_key, canonical_workspace_key, EXTERNAL_APP_NO_REPO_TICKETS_MSG,
        NON_GIT_NO_TICKETS_MSG,
    };
    use owo_ctl::{recv_stream_fd, write_frame, Envelope, RegisterParams, ShmRegion, StreamFdKind};
    use serde_json::json;

    #[test]
    fn workspace_replies_are_scoped_and_stale_cache_keeps_timestamp(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let cwd = std::env::temp_dir().join(format!("owo-ws-scoped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(cwd.join(".git"))?;
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(cwd.clone()),
        )?;
        let sid = rt.shell().left_rail().active_session_id().to_owned();
        let response = json!({"tickets":[{"number":1,"title":"Cached"}],
            "updated_unix_ms":12, "stale":true});
        let path = cwd.to_str().ok_or("test directory")?;
        rt.apply_workspace_status(sid.clone(), "/other", response.as_object());
        assert!(rt.shell().right_panel().tickets.is_empty());
        rt.apply_workspace_status("bg-session".to_owned(), path, response.as_object());
        assert_eq!(rt.shell().right_panel().tickets.len(), 1);
        rt.apply_workspace_status(sid, path, None);
        let panel = rt.shell().right_panel();
        assert_eq!(panel.tickets_updated_unix_ms, Some(12));
        assert_eq!(panel.tickets.len(), 1);
        assert!(panel.tickets_updated_label().contains("Cached"));
        let _ = std::fs::remove_dir_all(&cwd);
        Ok(())
    }

    #[test]
    fn display_pack_store_slot_returns_none_in_minimal_and_respects_pack_rev_and_layout_invariance(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let target = MetalOffscreenTarget::new()?;
        let mut rt = MuxRuntime::new(ManualClock::new(1_000), target, MockAudioBackend::new())?;

        // Publish a bounded `slot.ambient.habitat` descriptor at pack_rev = 1 before switching modes:
        // minimal mode MUST ignore it; pixel mode MUST render it; pack_rev = 3 MUST invalidate it.
        let ambient_payload = json!({
            "pack_rev": 1,
            "frame_seq": 1,
            "sprites": [],
            "quads": [{
                "id": "habitat_biome_bar",
                "kind": "habitat_ambient",
                "x": 8.0,
                "y": 80.0,
                "width": 120.0,
                "height": 2.0,
                "color": [125, 211, 252, 255]
            }]
        });
        rt.apply_state_delta(
            Some("buddy"),
            "slot.ambient.habitat",
            false,
            ambient_payload.as_object(),
        );

        assert_eq!(rt.chrome_style(), ChromeStyle::Minimal);
        assert!(rt.is_audio_disposed());

        let (minimal_scene, minimal_rects) =
            rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert!(
            !minimal_scene
                .quads
                .iter()
                .any(|q| q.kind == "shm_quad" || q.kind == "habitat_ambient"),
            "Minimal boot must render 0 habitat slot quads"
        );
        assert!(
            !minimal_scene.sprites.iter().any(|s| {
                (s.tex_w == 64 && s.tex_h == 64)
                    || s.id.contains("buddy")
                    || s.id.starts_with("hab_")
                    || s.z_layer == crate::render_target::Z_BACKDROP
                    || s.z_layer == crate::render_target::Z_CHROME_ORNAMENT
                    || s.z_layer == crate::render_target::Z_MODAL_ORNAMENT
            }),
            "Minimal boot must emit 0 buddy, habitat, backdrop, or ornament sprites"
        );
        assert!(
            !minimal_scene.quads.iter().any(|q| {
                q.z_layer == crate::render_target::Z_BACKDROP
                    || q.z_layer == crate::render_target::Z_CHROME_ORNAMENT
                    || q.z_layer == crate::render_target::Z_MODAL_ORNAMENT
            }) && minimal_scene.glows.is_empty(),
            "Minimal boot must emit 0 backdrop/ornament quads and 0 glows"
        );

        let _ = crate::pack_loader::load_biome_pack_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/deep-ocean"),
            rt.shell_mut().palette_registry_mut(),
        )?;
        let _ = rt.apply_config_map(
            json!({ "display.biome": "deep-ocean", "display.audio": true })
                .as_object()
                .ok_or("obj")?,
        )?;
        assert_eq!(rt.chrome_style(), ChromeStyle::Pixel);
        assert!(rt.habitat_active());

        let (pixel_scene, pixel_rects) =
            rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        for id in [
            "top_bar",
            "left_rail",
            "habitat_stage",
            "terminal_viewport",
            "right_panel",
        ] {
            let min_r = minimal_rects
                .iter()
                .find(|r| r.id == id)
                .ok_or_else(|| format!("missing minimal rect {id}"))?;
            let pix_r = pixel_rects
                .iter()
                .find(|r| r.id == id)
                .ok_or_else(|| format!("missing pixel rect {id}"))?;
            assert_eq!(
                (min_r.x, min_r.y, min_r.width, min_r.height),
                (pix_r.x, pix_r.y, pix_r.width, pix_r.height),
                "§3.4 layout invariance must hold for {id}"
            );
        }
        assert!(
            pixel_scene
                .quads
                .iter()
                .any(|q| q.kind == "habitat_ambient"),
            "Pixel biome with show_habitat=true must render SlotCanvas ambient descriptor inside HabitatStrip"
        );
        assert!(
            !pixel_scene
                .sprites
                .iter()
                .any(|s| s.tex_w == 64 && s.tex_h == 64),
            "build without runtime buddy sprite packs must emit 0 embedded buddy sprites"
        );

        rt.notify_pack_rev(3);
        let _ = rt.apply_config_map(json!({ "display.audio": false }).as_object().ok_or("obj")?)?;
        assert!(
            rt.is_audio_disposed(),
            "display.audio = false must dispose CoreAudio immediately even in a pixel biome"
        );
        let _ = rt.apply_config_map(
            json!({ "display.biome": "slate-dark" })
                .as_object()
                .ok_or("obj")?,
        )?;
        assert_eq!(rt.chrome_style(), ChromeStyle::Minimal);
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
        let mut rt = MuxRuntime::new(ManualClock::new(1_000), target, MockAudioBackend::new())?
            .with_owo_home(root);
        let _ = crate::pack_loader::load_biome_pack_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/ancient-temple"),
            rt.shell_mut().palette_registry_mut(),
        )?;

        let _ = rt.apply_config_map(
            json!({ "display.biome": "ancient-temple" })
                .as_object()
                .ok_or("pixel cfg")?,
        )?;
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        let first = rt.shell().buddy_sheet().ok_or("expected loaded sheet")?;
        assert_eq!(first.pack_rev(), 1);
        assert_eq!(
            first.extract_frame_rgba(0),
            expected_pincer.extract_frame_rgba(0),
            "initial habitat build_scene must load disk override sheet"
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

        // Switching to a minimal biome (show_habitat = false) clears the sheet; switching back reloads it.
        let _ = rt.apply_config_map(
            json!({ "display.biome": "slate-dark" })
                .as_object()
                .ok_or("minimal cfg")?,
        )?;
        assert!(rt.shell().buddy_sheet().is_none());
        let _ = rt.apply_config_map(
            json!({ "display.biome": "ancient-temple" })
                .as_object()
                .ok_or("pixel cfg 2")?,
        )?;
        assert!(rt.shell().buddy_sheet().is_some());
        Ok(())
    }

    #[test]
    fn config_sync_coalesces_diffs_and_suppresses_self_echo(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut sync = ConfigSyncState::new();
        let base_display = PersistedDisplayState {
            biome: "ancient-temple".into(),
            color_scheme: crate::palette::DEFAULT_COLOR_SCHEME.into(),
            custom_palette: None,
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
        let t0 = 1_000_u64;
        sync.arm_display_baseline(base_display.clone());

        // Identical state produces zero pending writes.
        sync.observe(base_display.clone(), None, t0);
        assert!(sync.pending_entries.is_empty());

        // Rapid biome edits coalesce to the latest biome value without touching unchanged keys.
        let mut d1 = base_display.clone();
        d1.biome = "space".into();
        sync.observe(d1, None, t0 + 10);

        let mut d2 = base_display;
        d2.biome = "sakura-shrine".into();
        d2.reduce_motion = true;
        sync.observe(d2.clone(), None, t0 + 20);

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
            dismissed_print_devices: Vec::new(),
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
        let t0 = 1_000_u64;
        let pixel_display = PersistedDisplayState {
            biome: "ancient-temple".into(),
            color_scheme: crate::palette::DEFAULT_COLOR_SCHEME.into(),
            custom_palette: None,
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

        // 1. Empty startup config seeds display.biome.
        let mut sync = ConfigSyncState::new();
        let empty = Map::new();
        sync.arm_display_baseline_and_seed(
            pixel_display.clone(),
            Some(&empty),
            DisplayStartupOverrides::from_pre_startup(&pixel_display),
            t0,
        );
        assert_eq!(sync.pending_entries.len(), 1);
        assert_eq!(
            sync.pending_entries.get("display.biome"),
            Some(&json!("ancient-temple"))
        );
        assert_eq!(sync.first_dirty_at, Some(t0));
        assert_eq!(sync.last_dirty_at, Some(t0));

        // 2. Complete matching startup config queues nothing.
        let mut sync_clean = ConfigSyncState::new();
        let full_cfg = json!({
            "display.biome": "ancient-temple",
        });
        sync_clean.arm_display_baseline_and_seed(
            pixel_display.clone(),
            full_cfg.as_object(),
            DisplayStartupOverrides::default(),
            t0,
        );
        assert!(sync_clean.pending_entries.is_empty());

        // 3. Explicit --biome override over stored slate-dark queues display.biome.
        let mut sync_override = ConfigSyncState::new();
        let stored_minimal = json!({
            "display.biome": DEFAULT_BIOME,
            "display.audio": true,
        });
        let stored_map = stored_minimal.as_object().ok_or("stored_minimal obj")?;
        let overrides = DisplayStartupOverrides::from_pre_startup(&pixel_display);
        let filtered = overrides.filter_startup_cfg(stored_map);
        assert!(!filtered.contains_key("display.biome"));
        assert_eq!(filtered.get("display.audio"), Some(&json!(true)));
        sync_override.arm_display_baseline_and_seed(
            pixel_display.clone(),
            Some(stored_map),
            overrides,
            t0,
        );
        assert_eq!(sync_override.pending_entries.len(), 1);
        assert_eq!(
            sync_override.pending_entries.get("display.biome"),
            Some(&json!("ancient-temple"))
        );

        // 4. Default slate-dark without explicit override never clobbers persisted pixel biome.
        let mut sync_default = ConfigSyncState::new();
        let default_display = PersistedDisplayState {
            biome: DEFAULT_BIOME.into(),
            ..pixel_display.clone()
        };
        sync_default.arm_display_baseline_and_seed(
            default_display.clone(),
            full_cfg.as_object(),
            DisplayStartupOverrides::default(),
            t0,
        );
        assert!(sync_default.pending_entries.is_empty());

        // 5. Partial startup config missing display.biome seeds only display.biome.
        let mut sync_partial = ConfigSyncState::new();
        let partial = json!({ "display.audio": false });
        sync_partial.arm_display_baseline_and_seed(
            default_display,
            partial.as_object(),
            DisplayStartupOverrides::default(),
            t0,
        );
        assert_eq!(sync_partial.pending_entries.len(), 1);
        assert_eq!(
            sync_partial.pending_entries.get("display.biome"),
            Some(&json!(DEFAULT_BIOME))
        );

        // 6. Missing startup config object queues nothing.
        let mut sync_none = ConfigSyncState::new();
        sync_none.arm_display_baseline_and_seed(
            pixel_display,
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
        assert_eq!(
            parse_ctx_pct_for_profile("claude", "context: 42%"),
            Some(42)
        );
        assert_eq!(parse_ctx_pct_for_profile("codex", "42% context"), Some(42));
        assert_eq!(
            parse_ctx_pct_for_profile("kimi", "42% of context"),
            Some(42)
        );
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
        assert_eq!(parse_ctx_pct_for_profile("agy", "ctx 120k/200k"), Some(60));
        assert_eq!(parse_ctx_pct_for_profile("agy", "120k/200k"), None);
        assert_eq!(
            parse_ctx_pct_for_profile("claude", "84.5k / 200k tokens"),
            Some(42)
        );
        assert_eq!(
            parse_ctx_pct_for_profile("codex", "120,000/200,000 tokens"),
            Some(60)
        );
        assert_eq!(parse_ctx_pct_for_profile("agy", "45k/1M tokens"), Some(5));
        assert_eq!(parse_ctx_pct_for_profile("agy", "120k/0k tokens"), None);
        assert_eq!(
            parse_ctx_pct_for_profile("agy", "\x1b[32mContext:\x1b[0m 42%"),
            Some(42)
        );

        // Pillar 6 truthfulness.
        assert_eq!(parse_ctx_pct_for_profile("shell", "ctx: 42%"), None);
        assert_eq!(parse_ctx_pct_for_profile("shell", "CPU 45% RAM 60%"), None);
        assert_eq!(parse_ctx_pct_for_profile("agy", "battery 42% left"), None);
        assert_eq!(
            parse_ctx_pct_for_profile("shell", "test result: ok. 10/10"),
            None
        );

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
        let mut store = crate::display_pack_store::DisplayPackStore::new();
        let payload = json!({ "active_buddy_id": "pincer", "pack_rev": 2 });
        let updated = store.apply_ambient_payload(payload.as_object().ok_or("payload obj")?);
        assert_eq!(updated, Some(2));
        assert_eq!(store.active_buddy_id(), "pincer");
        assert_eq!(store.pack_rev(), 2);

        let fallback = json!({ "buddy_id": "moth", "pack_rev": 3 });
        let updated2 = store.apply_ambient_payload(fallback.as_object().ok_or("fallback obj")?);
        assert_eq!(updated2, Some(3));
        assert_eq!(store.active_buddy_id(), "moth");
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

        use crate::mux_control_session::FakeControlTransport;
        let (mut session, _rx) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            PathBuf::from("/sim/owod.sock"),
        );
        let _ = session.request_buddy_shell_action(&action)?;
        let frame = session
            .transport
            .take_sent()
            .into_iter()
            .next()
            .ok_or("expected sent Req frame")?;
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
        )?;
        assert!(rt.shell().mux_buddy_gear());
        assert!(rt.shell().buddy_roaming());
        let cfg = json!({
            "mux.buddy_gear": false,
            "buddy.roaming": false
        });
        let _ = rt.apply_config_map(cfg.as_object().ok_or("cfg obj")?)?;
        assert!(!rt.shell().mux_buddy_gear());
        assert!(!rt.shell().buddy_roaming());

        let mut sync = ConfigSyncState::new();
        let t0 = 1_000_u64;
        let base = rt.persisted_display_state();
        sync.arm_display_baseline(base.clone());
        let mut updated = base;
        updated.mux_buddy_gear = true;
        updated.buddy_roaming = true;
        sync.observe(updated, None, t0 + 10);
        assert_eq!(
            sync.pending_entries.get("mux.buddy_gear"),
            Some(&json!(true))
        );
        assert_eq!(
            sync.pending_entries.get("buddy.roaming"),
            Some(&json!(true))
        );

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
        assert_eq!(rt.shell().pack_store().active_buddy_id(), "pincer");
        assert!(rt.shell().left_rail().habitat().left_prop.active);
        assert_eq!(rt.shell().left_rail().habitat().left_prop.state, "flaring");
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
    fn ticket_151_independent_buddy_enabled_and_audio_pack_playback(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp_home = std::env::temp_dir().join(format!(
            "owo_mux_ticket_151_{}_{}",
            std::process::id(),
            current_unix_ms()
        ));
        let audio_dst = tmp_home.join("buddy/global/audio/starter-temple");
        std::fs::create_dir_all(&audio_dst)?;
        let starter_audio =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/audio/starter-temple");
        for fname in ["audio.json", "ping.wav", "hum.ogg", "tones.json"] {
            std::fs::copy(starter_audio.join(fname), audio_dst.join(fname))?;
        }

        let target = crate::raster::SceneRasterTarget::new()?;
        let mut rt = MuxRuntime::new_demo(
            crate::clock::ManualClock::new(1_000),
            target,
            crate::audio_queue::MockAudioBackend::new(),
        )?
        .with_owo_home(tmp_home.clone());

        let _ = crate::pack_loader::load_biome_pack_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/ancient-temple"),
            rt.shell_mut().palette_registry_mut(),
        )?;
        let pixel_cfg = json!({
            "display.biome": "ancient-temple",
            "display.audio": true,
            "buddy.enabled": true
        });
        let _ = rt.apply_config_map(pixel_cfg.as_object().ok_or("pixel_cfg obj")?)?;
        assert_eq!(rt.chrome_style(), ChromeStyle::Pixel);
        assert!(rt.habitat_active());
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

        // Attach SHM, then toggle buddy.enabled = false while keeping Pixel biome intact!
        let shm_dir = tmp_home.join("shm");
        std::fs::create_dir_all(&shm_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shm_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let (_shm_writer, shm_fd) = owo_ctl::ShmRegion::create_unlinked(&shm_dir, 4_096)?;
        rt.attach_shm_fd(&shm_fd)?;
        assert!(rt.is_shm_attached());

        let pause_cfg = json!({ "buddy.enabled": false });
        let _ = rt.apply_config_map(pause_cfg.as_object().ok_or("pause_cfg obj")?)?;
        assert!(!rt.buddy_enabled());
        assert!(!rt.habitat_active());
        assert_eq!(rt.chrome_style(), ChromeStyle::Pixel);
        assert_eq!(rt.shell().active_biome_id(), "ancient-temple");
        assert!(!rt.is_shm_attached());

        // Rendered paused scene keeps pixel chrome, renders live SYSTEM METRICS status strip with zero buddy/SHM quads.
        let (paused_scene, paused_hits) = rt.shell_mut().build_scene(1440, 900, 1.0, 2_000)?;
        assert_eq!(paused_scene.chrome_style, ChromeStyle::Pixel);
        assert!(paused_scene
            .quads
            .iter()
            .any(|q| q.id == "habitat_stage" && q.kind == "status_strip"));
        assert!(!paused_scene
            .quads
            .iter()
            .any(|q| q.id == "habitat_buddy_shadow"));
        assert!(!paused_scene.quads.iter().any(|q| q.id == "habitat_bubble"));
        assert!(!paused_scene
            .sprites
            .iter()
            .any(|s| s.id == "habitat_buddy_sprite"));
        assert!(paused_scene
            .texts
            .iter()
            .any(|t| t.text.contains("SYSTEM METRICS")));
        assert!(!paused_scene
            .texts
            .iter()
            .any(|t| t.text.contains("owo-buddy: paused")));

        // Re-enabling buddy.enabled = true restores habitat diorama + buddy actor with identical outer geometry.
        let resume_cfg = json!({ "buddy.enabled": true });
        let _ = rt.apply_config_map(resume_cfg.as_object().ok_or("resume_cfg obj")?)?;
        assert!(rt.buddy_enabled());
        assert!(rt.habitat_active());
        assert_eq!(rt.chrome_style(), ChromeStyle::Pixel);
        let (resumed_scene, resumed_hits) = rt.shell_mut().build_scene(1440, 900, 1.0, 3_000)?;
        assert!(resumed_scene
            .quads
            .iter()
            .any(|q| q.id == "habitat_buddy_shadow"));
        assert!(resumed_scene.quads.iter().any(|q| q.id == "habitat_bubble"));
        let paused_stage = paused_hits
            .iter()
            .find(|r| r.id == "habitat_stage")
            .ok_or("paused habitat_stage rect")?;
        let resumed_stage = resumed_hits
            .iter()
            .find(|r| r.id == "habitat_stage")
            .ok_or("resumed habitat_stage rect")?;
        assert_eq!(
            (
                paused_stage.x,
                paused_stage.y,
                paused_stage.width,
                paused_stage.height
            ),
            (
                resumed_stage.x,
                resumed_stage.y,
                resumed_stage.width,
                resumed_stage.height
            ),
            "workspace status strip and habitat diorama must share exact 92px geometry"
        );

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
        let rt = Arc::new(Mutex::new(MuxController::new(MuxRuntime::new(
            ManualClock::new(5_000),
            target,
            MockAudioBackend::new(),
        )?)));

        let session_ids: Vec<String> = {
            let guard = rt.lock().map_err(|_| "rt lock")?;
            guard
                .runtime()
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
            guard
                .runtime()
                .shell()
                .left_rail()
                .active_session_id()
                .to_owned()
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
            assert_eq!(
                guard.runtime().shell().left_rail().active_session_id(),
                next_id
            );
            assert_eq!(guard.runtime().shell().terminal().session_id(), next_id);
            assert!(
                guard.runtime_mut().shell_mut().take_animation_dirty(),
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
            assert_eq!(
                guard.runtime().shell().left_rail().active_session_id(),
                initial_id
            );
            assert_eq!(guard.runtime().shell().terminal().session_id(), initial_id);
        }

        Ok(())
    }

    #[test]
    fn ticket_242_cmd_n_flushes_with_runtime_clock_at_high_uptime_and_ptyd_bumps_detached_seq(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let high_uptime_ms = 700_000_000u64;
        let clock = ManualClock::new(high_uptime_ms);
        let target = MetalOffscreenTarget::new()?;
        let mut rt = MuxRuntime::new_live(clock.clone(), target, MockAudioBackend::new(), None)?;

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
    fn session_preset_mux_refresh_recovers_after_invalid_edit(
    ) -> Result<(), Box<dyn std::error::Error>> {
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
        params.insert(
            "entries".into(),
            json!([{"key":"mux.session_presets","value":[preset]}]),
        );
        client.call("config.set", params)?;
        let mut daemon = PtydDaemon::start(
            socket.clone(),
            PtydService::open(PtydConfig::in_dir(&data))?,
        )?;
        let start = Instant::now();
        while !daemon.is_connected() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(daemon.is_connected(), "{:?}", daemon.last_error());
        let mut sync = ConfigSyncState::new();
        let imported = sync
            .sync_presets(&socket, true)?
            .ok_or("missing imported catalog")?;
        assert_eq!(imported[0].id, "legacy");
        let path = data.join("session-presets.json");
        std::fs::write(&path, b"not valid json")?;
        assert!(sync.sync_presets(&socket, true).is_err());
        std::fs::write(&path, b"[]")?;
        assert_eq!(sync.sync_presets(&socket, true)?, Some(Vec::new()));
        sync.preset_edits
            .push(json!({"op":"upsert","preset":preset}));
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
        assert_eq!(
            rt.shell().custom_session_presets(),
            std::slice::from_ref(&preset)
        );
        assert_eq!(rt.shell().default_session_preset(), Some("agy-matt-pocock"));
        assert_eq!(
            rt.shell().settings().default_session_preset(),
            "agy-matt-pocock"
        );

        // 2. ConfigSyncState baseline & diff emission for preset updates.
        let mut sync = ConfigSyncState::new();
        let t0 = 1_000_u64;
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
        sync.observe_presets(rt.persisted_session_presets_state(), t0 + 20);
        assert!(!sync.pending_entries.contains_key("mux.session_presets"));
        assert_eq!(sync.preset_edits.len(), 1);
        assert_eq!(sync.preset_edits[0]["op"], "upsert");
        assert_eq!(sync.preset_edits[0]["preset"]["id"], "claude-review");
        assert!(!sync
            .pending_entries
            .contains_key("mux.default_session_preset"));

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
        assert!(
            matches!(actions.as_slice(), [PtyShellAction::CreateSession {
            preset_id: Some(id), title, agent: Some(agent), program: None, args, ..
        }] if id == "agy-matt-pocock" && title == "Agy + Matt Pocock Skills" && agent == "agy" && args.is_empty())
        );
        assert_eq!(std::fs::read_dir(&parent_dir)?.count(), 0);

        let _ = std::fs::remove_dir_all(&parent_dir);
        Ok(())
    }

    #[test]
    fn pixel_biome_renders_before_buddy_connects_and_persists_biome(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let target = crate::raster::SceneRasterTarget::new()?;
        let mut rt = MuxRuntime::new_demo(
            crate::clock::ManualClock::new(1_000),
            target,
            crate::audio_queue::MockAudioBackend::new(),
        )?;
        let _ = crate::pack_loader::load_biome_pack_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/ancient-temple"),
            rt.shell_mut().palette_registry_mut(),
        )?;
        let cfg = json!({ "display.biome": "ancient-temple" });
        let _ = rt.apply_config_map(cfg.as_object().ok_or("cfg obj")?)?;

        // Renders Pixel chrome immediately based on the biome pack even before owo-buddyd connects.
        assert_eq!(rt.chrome_style(), ChromeStyle::Pixel);
        assert_eq!(rt.persisted_display_state().biome, "ancient-temple");

        let ambient = json!({ "buddy_enabled": true });
        rt.apply_state_delta(Some("buddy"), "buddy.ambient", false, ambient.as_object());
        assert_eq!(rt.chrome_style(), ChromeStyle::Pixel);
        Ok(())
    }

    #[test]
    fn ticket_308_session_control_disconnects_when_hub_loop_ends_and_switch_returns_error(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use owod::hub::{HubConfig, HubServer, MicrokernelHub};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("owo-308-unit-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let sock = root.join("owod.sock");
        let mut server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;

        let rt = Arc::new(Mutex::new(MuxController::new(MuxRuntime::new_live(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(root.clone()),
        )?)));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let s = sock.clone();
            let r = Arc::clone(&rt);
            let st = Arc::clone(&stop);
            thread::spawn(move || run_owod_mux_loop(&s, r, st))
        };

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if rt
                .lock()
                .is_ok_and(|g| g.runtime().is_session_control_connected())
            {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        {
            let guard = rt.lock().map_err(|_| "rt lock")?;
            assert!(guard.runtime().is_session_control_connected());
            assert_eq!(
                guard.runtime().hub_connection_state(),
                HubConnectionState::Connected
            );
        }

        // Kill `owod` so the hub loop ends with `HubDisconnected`.
        server.stop();
        let exit = handle.join().map_err(|_| "hub loop panicked")??;
        assert_eq!(exit, MuxExitReason::HubDisconnected);

        {
            let mut guard = rt.lock().map_err(|_| "rt lock")?;
            assert!(
                !guard.runtime().is_session_control_connected(),
                "SessionControl must transition to Offline when hub loop ends"
            );
            assert_eq!(
                guard.runtime().hub_connection_state(),
                HubConnectionState::Reconnecting
            );
            assert_eq!(
                guard.runtime().hub_status_message(),
                Some(RECONNECTING_TO_OWO_MSG)
            );
            let st = guard.status();
            assert_eq!(st.get("hub_connected"), Some(&Value::Bool(false)));
            assert_eq!(st.get("hub_state"), Some(&json!("reconnecting")));
            let err = guard
                .runtime_mut()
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
        use crate::mux_control_session::{
            FakeControlTransport, InflightEntry, InflightSlotKey, PendingMuxReq,
            PENDING_RPC_TIMEOUT_MS,
        };
        let now = 21_000_u64;
        let stale = now - 20_000;
        let fresh = now - 1_000;
        let (mut session, _rx) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            PathBuf::from("/sim/owod.sock"),
        );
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
            (
                11,
                PendingMuxReq::BuddyAsk { request_id: 42 },
                "service.call",
                stale,
            ),
            (13, PendingMuxReq::SpeakDictationList, "service.call", fresh),
        ] {
            session.inflight.insert(
                id,
                InflightEntry {
                    kind,
                    method: method.into(),
                    dst: "owod".into(),
                    sent_at_ms: sent_at,
                    req_bytes: 16,
                },
            );
        }

        let (sweep, preset_sync, _, _) =
            session.sweep_expired_pending(now, PENDING_RPC_TIMEOUT_MS);
        assert_eq!(preset_sync, None);

        assert!(!session.inflight.is_in_flight(InflightSlotKey::LogSubscription));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::BuddyShmOpen));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::ServiceHealth));
        assert!(!session.inflight.is_in_flight(InflightSlotKey::PtySessionList));
        assert!(!session.inflight.is_pty_bootstrap_in_flight());
        assert!(!session.inflight.is_in_flight(InflightSlotKey::AuthList));
        assert!(
            session.inflight.is_in_flight(InflightSlotKey::SpeakDictationList),
            "fresh RPC must remain pending"
        );
        assert_eq!(session.inflight.len(), 1);
        assert_eq!(sweep.buddy_asks, vec![42]);
        assert!(sweep.shm_timeout_err.is_some());
        assert_eq!(session.backoffs.shm.attempt(), 1);
    }

    #[test]
    fn ticket_308_bridge_poll_preserves_ui_dirty_and_bytes_read_for_appkit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write as _;
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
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
            .with_vt(|vt| {
                let rows = usize::from(vt.rows());
                let mut out = Vec::with_capacity(rows);
                for r in 0..rows {
                    let mut line = String::new();
                    vt.visit_visible_row(r, &mut |view| line.push(view.ch));
                    out.push(line);
                }
                out
            })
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
        use crate::mux_control_session::FakeControlTransport;
        let (mut session, _rx) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            PathBuf::from("/sim/owod.sock"),
        );
        session.buddy_seen = true;
        session.buddy_online = true;
        let delay = session.backoffs.shm.on_failure();
        session.backoffs.shm_retry_after =
            Some(1_000_u64.saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)));
        assert_eq!(session.backoffs.shm.attempt(), 1);

        // Steady-state `buddy` state.delta while already online must preserve exponential backoff.
        session.on_buddy_state_delta(false);
        assert_eq!(session.backoffs.shm.attempt(), 1);
        assert!(session.backoffs.shm_retry_after.is_some());

        // Buddy going offline (`removed: true`) clears `buddy_online`, then re-registering resets backoff.
        session.on_buddy_state_delta(true);
        assert!(!session.buddy_online);
        session.on_buddy_state_delta(false);
        assert!(session.buddy_online);
        assert_eq!(session.backoffs.shm.attempt(), 0);
        assert!(session.backoffs.shm_retry_after.is_none());
    }

    #[test]
    fn ticket_346_background_poll_preserves_dirty_across_build_scene_and_eof_detach(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write as _;
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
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
            "interleaved build_scene must NOT clear attach/replay terminal_dirty"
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
        rt.shell_mut().terminal_mut().feed_bytes(b"\x1b[6n");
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
            "error in poll_active_terminal after background drain must preserve terminal_dirty"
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

        let now = 1_000_u64;
        let check = |res: &Map<String, Value>,
                     cwd: &Path,
                     primed: &HashMap<PathBuf, u64>,
                     now_ms: u64| {
            let Some(key) = auto_prime_candidate_key(&LiveMacOsHostProbe, res, cwd) else {
                return false;
            };
            primed.get(&key).is_none_or(|last| {
                now_ms.saturating_sub(*last)
                    >= crate::workspace_data_engine::WORKSPACE_AUTO_PRIME_COOLDOWN.as_millis() as u64
            })
        };
        let mut primed = HashMap::new();
        assert!(check(&unprimed, &git_repo, &primed, now));
        assert!(!check(&unprimed, &non_git, &primed, now));
        assert!(!check(&refreshing, &git_repo, &primed, now));
        assert!(!check(&failed, &git_repo, &primed, now));
        assert!(!check(&fresh, &git_repo, &primed, now));

        primed.insert(canonical_workspace_key(&LiveMacOsHostProbe, &git_repo), now);
        assert!(!check(&unprimed, &git_repo, &primed, now));
        assert!(check(&unprimed, &git_repo, &primed, now + 60_000));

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
        assert_eq!(rt.workspace.active_panel_cwd(), dir_proj.as_path());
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
    fn sync_runtime_side_effects_keeps_pacer_and_display_store_aligned(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut rt = MuxRuntime::new_demo(
            ManualClock::new(5_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
        )?;
        let _ = crate::pack_loader::load_biome_pack_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/ancient-temple"),
            rt.shell_mut().palette_registry_mut(),
        )?;
        let (scene0, _) = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert_eq!(scene0.chrome_style, ChromeStyle::Minimal);
        assert_eq!(
            rt.status().get("skin").and_then(Value::as_str),
            Some(scene0.skin.as_str())
        );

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
        assert!(!rt.pacer.reduce_motion());

        let now = rt.now_ms();
        rt.shell_mut().set_reduce_motion(true, now);
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert!(rt.pacer.reduce_motion());
        assert!(rt.shell().pack_store().reduce_motion());

        let _ = rt.shell_mut().select_biome("ancient-temple");
        let (pixel_scene, _) =
            rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert_eq!(rt.chrome_style(), ChromeStyle::Pixel);
        assert_eq!(pixel_scene.chrome_style, ChromeStyle::Pixel);
        assert_eq!(
            rt.status().get("chrome_style").and_then(Value::as_str),
            Some("pixel")
        );

        rt.shell_mut().set_buddy_enabled(false);
        let _ = rt.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert!(!rt.habitat_active());

        Ok(())
    }

    #[test]
    fn coalesce_next_session_intent_merges_superseded_selects_and_keeps_relative_order() {
        use crate::shell::SessionIntent;
        let t0 = 1_000u64;
        let t1 = 1_005u64;
        let t2 = 1_010u64;
        let t3 = 1_015u64;
        let mut q = VecDeque::from([
            (t0, SessionIntent::Select("a".into())),
            (t1, SessionIntent::Select("b".into())),
            (t2, SessionIntent::Select("c".into())),
            (t3, SessionIntent::Next),
            (t3, SessionIntent::Previous),
            (t3, SessionIntent::Select("d".into())),
        ]);

        let first = coalesce_next_session_intent(&mut q);
        assert!(
            matches!(first, Some((ts, SessionIntent::Select(ref id))) if ts == t2 && id == "c")
        );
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
        assert!(!is_reconnectable_io_error(&CtlError::Timeout(
            "expired".into()
        )));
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
        let t0 = 1_000_u64;
        let base_display = PersistedDisplayState {
            biome: DEFAULT_BIOME.into(),
            color_scheme: crate::palette::DEFAULT_COLOR_SCHEME.into(),
            custom_palette: None,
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
            dismissed_print_devices: Vec::new(),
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

        let t_due = t0 + 120;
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
        sync.on_remote_config_applied(&remote_cfg, base_display.clone(), ws.clone());

        // In-flight write fails: display.audio was superseded by remote config and must NOT resurrect.
        sync.on_async_flush_result(
            Err((
                vec![("display.audio".to_owned(), json!(true))],
                "transient error".into(),
            )),
            t_due,
            false,
        );
        assert!(
            !sync.pending_entries.contains_key("display.audio"),
            "remote-superseded key must not resurrect after async write failure"
        );

        // an unrelated remote key refresh must NOT drop or revert an unconflicted local edit.
        let mut s2 = ConfigSyncState::new();
        let mut init_settings = BTreeMap::new();
        init_settings.insert("mux.font_size".to_owned(), json!(14));
        s2.arm_settings_baseline(init_settings);
        let mut edited_settings = BTreeMap::new();
        edited_settings.insert("mux.font_size".to_owned(), json!(16));
        s2.observe_settings(edited_settings, 100);
        assert_eq!(s2.pending_entries.get("mux.font_size"), Some(&json!(16)));

        let mut unrelated_remote = Map::new();
        unrelated_remote.insert("mux.font_size".into(), json!(14));
        unrelated_remote.insert("speak.model".into(), json!("tiny"));
        s2.preserve_unconflicted_pending(&mut unrelated_remote);
        assert!(
            !unrelated_remote.contains_key("mux.font_size"),
            "unchanged remote key must not overwrite unconflicted pending local edit"
        );
        assert_eq!(unrelated_remote.get("speak.model"), Some(&json!("tiny")));
        s2.on_remote_config_applied(&unrelated_remote, base_display, ws);
        assert_eq!(
            s2.pending_entries.get("mux.font_size"),
            Some(&json!(16)),
            "unconflicted local edit must survive unrelated remote config.changed"
        );
    }

    #[test]
    fn replay_bytes_on_session_switch_extracts_layer_a_ctx_immediately(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let clock = ManualClock::new(10_000);
        let mut rt = MuxRuntime::new_live(
            clock,
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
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
        assert!(rt.replay_bytes.contains_key(&s2));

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
            "switching to session with replay_bytes must extract Layer A ctx_pct immediately"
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
        )?
        .with_owo_home(root);
        let after_home = rt.runtime_pack_reload_count;
        assert_eq!(after_home, 1);

        // First buddy.ambient delta brings buddy online at pack_rev = 1 (already loaded at with_owo_home) -> 0 extra reloads.
        let ambient_rev1 = json!({ "active_buddy_id": "owo_bot", "pack_rev": 1 });
        rt.apply_state_delta(
            Some("buddy"),
            "buddy.ambient",
            false,
            ambient_rev1.as_object(),
        );
        let after_connect = rt.runtime_pack_reload_count;
        assert_eq!(after_connect, after_home);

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
        assert_eq!(rt.workspace.active_panel_cwd(), repo_a.as_path());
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
            .workspace
            .ptyd_session_targets()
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
            rt.workspace.ptyd_session_targets(),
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
        assert_eq!(rt.workspace.active_panel_cwd(), repo_b.as_path());

        // 3. Explicit non-placeholder CWD (e.g. from OSC 7) is NOT clobbered even after a
        //    matching live_cwd poll followed by a different live_cwd poll.
        let explicit_dir = PathBuf::from("/tmp/owo-410-explicit-osc7");
        let _ = rt
            .shell_mut()
            .session_ledger_mut()
            .record_osc7_cwd("sess-local", &explicit_dir);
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
        assert_eq!(rt.workspace.active_panel_cwd(), explicit_dir.as_path());

        // 4. Explicit `cd /` (probe returning Some("/")) clears live_probed cache instead of
        //    resurrecting stale repo_a/repo_b, AND repeated poll_live_data() ticks at "/" perform
        //    zero synchronous main-thread proc_pidinfo syscalls.
        if let Ok(mut g) = probed_dir.lock() {
            *g = Some(PathBuf::from("/"));
        }
        assert!(rt.apply_live_ptyd_sessions(ptyd_list.as_object().ok_or("obj")?));
        assert_eq!(rt.shell().session_cwd("sess-empty"), Some(Path::new("/")));
        assert!(rt
            .shell()
            .session_ledger()
            .cwd_slot("sess-empty")
            .and_then(CwdSlot::live_probed)
            .is_none());
        assert!(rt.shell_mut().select_session("sess-empty"));
        let _ = rt.sync_active_session_scope();
        assert_eq!(rt.shell().active_session_cwd(), Path::new("/"));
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
        let root =
            std::env::temp_dir().join(format!("owo-453-mux-cwd-{}-{nanos}", std::process::id()));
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
        assert_eq!(
            rt.shell().session_cwd("sess-disc"),
            Some(fake_home.as_path())
        );
        assert_eq!(
            rt.shell().session_cwd("sess-uri"),
            Some(Path::new("local:scratch")),
            "logical workspace URI must never be overwritten by OS CWD probe"
        );
        assert_eq!(
            rt.workspace
                .ptyd_session_targets()
                .iter()
                .find(|t| t.session_id == "sess-disc")
                .and_then(|t| t.child_pid),
            None,
            "disconnected local session must omit child_pid from poll targets"
        );
        // Workspace URI LiveDataUpdate must not overwrite or claim LocalOsc7 ownership.
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: "sess-uri".to_owned(),
            agent_profile: "generic_shell".to_owned(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: Some(repo_a.clone()),
        });
        assert_eq!(
            rt.shell().session_cwd("sess-uri"),
            Some(Path::new("local:scratch"))
        );
        assert!(!rt
            .shell()
            .session_ledger()
            .cwd_slot("sess-uri")
            .is_some_and(CwdSlot::is_osc7_owned));

        // 2. User runs `cd repo_a` inside sess-a and `cd repo_b` inside sess-b (no OSC 7 hooks).
        //    Background LiveDataPoller probes PID 5001 -> repo_a & PID 5002 -> repo_b, updates
        //    SessionLedger, queues SetSessionCwd, and fetch_workspace_tickets populates Right Panel!
        if let Ok(mut g) = pid_a_dir.lock() {
            *g = Some(repo_a.clone());
        }
        if let Ok(mut g) = pid_b_dir.lock() {
            *g = Some(repo_b.clone());
        }
        let updates = crate::live_data::probe_sessions_agent_telemetry_with_meta(
            rt.workspace.ptyd_session_targets(),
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
        assert_eq!(rt.workspace.active_panel_cwd(), repo_a.as_path());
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
        let refresh_a = crate::live_data::fetch_workspace_tickets_with_probe(
            &LiveMacOsHostProbe,
            rt.shell().active_session_cwd(),
            None,
        )
        .unwrap_or(IssuesRefresh {
            tickets: Vec::new(),
            empty_message: String::new(),
        });
        assert_eq!(refresh_a.tickets.len(), 1);
        assert_eq!(refresh_a.tickets[0].id, "#442");
        rt.apply_live_data_update(LiveDataUpdate::SessionGithubIssues {
            session_id: "sess-a".to_owned(),
            cwd: repo_a.clone(),
            refresh: refresh_a,
            updated_unix_ms: 25_100,
        });
        assert_eq!(rt.shell().right_panel().tickets.len(), 1);
        assert_eq!(
            rt.shell().right_panel().tickets[0].title,
            "Alpha live ticket"
        );

        // 3. Switching active session from sess-a (repo_a) to sess-b (repo_b) updates Active
        //    Tickets cleanly to repo_b's tickets, and switching back restores repo_a's tickets.
        assert!(rt.shell_mut().select_session("sess-b"));
        assert!(rt.sync_active_session_scope());
        assert_eq!(rt.workspace.active_panel_cwd(), repo_b.as_path());
        let refresh_b = crate::live_data::fetch_workspace_tickets_with_probe(
            &LiveMacOsHostProbe,
            rt.shell().active_session_cwd(),
            None,
        )
        .unwrap_or(IssuesRefresh {
            tickets: Vec::new(),
            empty_message: String::new(),
        });
        assert_eq!(refresh_b.tickets.len(), 1);
        assert_eq!(refresh_b.tickets[0].id, "#443");
        rt.apply_live_data_update(LiveDataUpdate::SessionGithubIssues {
            session_id: "sess-b".to_owned(),
            cwd: repo_b.clone(),
            refresh: refresh_b,
            updated_unix_ms: 25_200,
        });
        assert_eq!(rt.shell().right_panel().tickets.len(), 2);
        assert_eq!(
            rt.shell().right_panel().tickets[0].title,
            "Beta live ticket"
        );
        assert_eq!(
            rt.shell().right_panel().tickets[1].title,
            "Alpha live ticket"
        );

        // 4. `cd /` -> switch -> `cd repo_a` recovers cleanly without claiming `LocalOsc7`.
        if let Ok(mut g) = pid_a_dir.lock() {
            *g = Some(PathBuf::from("/"));
        }
        assert!(rt.shell_mut().select_session("sess-a"));
        assert!(rt.sync_active_session_scope());
        assert_eq!(rt.shell().active_session_cwd(), Path::new("/"));
        assert!(!rt
            .shell()
            .session_ledger()
            .cwd_slot("sess-a")
            .is_some_and(CwdSlot::is_osc7_owned));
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
        let refresh_a_again = crate::live_data::fetch_workspace_tickets_with_probe(
            &LiveMacOsHostProbe,
            rt.shell().active_session_cwd(),
            None,
        )
        .unwrap_or(IssuesRefresh {
            tickets: Vec::new(),
            empty_message: String::new(),
        });
        rt.apply_live_data_update(LiveDataUpdate::SessionGithubIssues {
            session_id: "sess-a".to_owned(),
            cwd: repo_a.clone(),
            refresh: refresh_a_again,
            updated_unix_ms: 25_300,
        });
        assert_eq!(
            rt.shell().right_panel().tickets[0].title,
            "Alpha live ticket"
        );

        // 5. Real OSC 7 byte stream through `poll_active_terminal` claims `LocalOsc7`,
        //    takes precedence over `probe_process_cwd`, wins `drain_pty_actions` conflict,
        //    and preserves OSC 7 `cd /` across `sync_active_session_scope`.
        let (mut pty_write, mux_read) = std::os::unix::net::UnixStream::pair()?;
        rt.shell_mut().attach_active_pty_stream(mux_read)?;
        rt.workspace
            .probed_set_cwds_mut()
            .insert("sess-a".to_owned(), repo_a.to_string_lossy().into_owned());
        rt.workspace
            .probed_set_cwds_mut()
            .insert("sess-b".to_owned(), repo_b.to_string_lossy().into_owned());
        let osc7_bytes = format!("\x1b]7;file://localhost{}\x07", osc7_repo.display());
        std::io::Write::write_all(&mut pty_write, osc7_bytes.as_bytes())?;
        let _ = rt.poll_active_terminal()?;
        assert!(
            rt.shell()
                .session_ledger()
                .cwd_slot("sess-a")
                .is_some_and(CwdSlot::is_osc7_owned),
            "real terminal OSC 7 must populate LocalOsc7 immediately"
        );
        assert_eq!(rt.shell().active_session_cwd(), osc7_repo.as_path());
        assert_eq!(rt.workspace.active_panel_cwd(), osc7_repo.as_path());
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
        assert!(rt
            .shell()
            .session_ledger()
            .cwd_slot("sess-a")
            .is_some_and(CwdSlot::is_osc7_owned));

        // 6. Respawn under the same `session_id` with a new `child_pid` clears `LocalOsc7`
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
            !rt.shell()
                .session_ledger()
                .cwd_slot("sess-a")
                .is_some_and(CwdSlot::is_osc7_owned),
            "session respawn (new child_pid) must clear stale LocalOsc7 ownership"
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
        let root =
            std::env::temp_dir().join(format!("owo-453-baseline-{}-{nanos}", std::process::id()));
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
        //    Mux must preserve `dir_explicit`, record `explicit_ptyd_baseline`, and emit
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
            rt.shell()
                .session_ledger()
                .cwd_slot("sess-1")
                .and_then(CwdSlot::explicit_ptyd_baseline),
            Some(dir_home.as_path()),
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
        assert!(rt
            .shell()
            .session_ledger()
            .cwd_slot("sess-1")
            .and_then(CwdSlot::explicit_ptyd_baseline)
            .is_none());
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
        let root =
            std::env::temp_dir().join(format!("owo-455-print-{}-{nanos}", std::process::id()));
        let hub_dir = root.join("hub");
        let ptyd_dir = root.join("ptyd");
        std::fs::create_dir_all(&hub_dir)?;
        std::fs::create_dir_all(&ptyd_dir)?;
        let socket = root.join("owod.sock");

        let mut server =
            HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;
        let mut ptyd = PtydDaemon::start(
            socket.clone(),
            PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
        )?;
        let start = Instant::now();
        while !ptyd.is_connected() && start.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            ptyd.is_connected(),
            "ptyd failed to connect: {:?}",
            ptyd.last_error()
        );

        let mut runtime = MuxRuntime::new_live(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(root.clone()),
        )?
        .with_owo_home(root.clone());
        runtime.shell_mut().left_rail_mut().upsert_surface_tile(
            crate::surface_registry::print_tile_from_rail_args(
                "print:x1c-lab",
                "X1C Lab",
                "printing",
            ),
        );
        assert!(runtime.shell_mut().select_session("print:x1c-lab"));
        assert!(runtime.shell().active_context_descriptor().is_some());

        let shared = Arc::new(Mutex::new(MuxController::new(runtime)));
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
                    .is_ok_and(|g| g.runtime().is_session_control_connected())
                {
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            if !shared
                .lock()
                .map_err(|_| "runtime lock")?
                .runtime()
                .is_session_control_connected()
            {
                return Err("mux bridge failed to connect to owod".into());
            }

            // Trigger and await a full ptyd refresh cycle so we deterministically prove the
            // bridge processed live ptyd ticks while active_is_print && !bootstrapped_initial_pty.
            {
                let mut guard = shared.lock().map_err(|_| "runtime lock")?;
                guard.runtime_mut().ptyd_refresh = true;
            }
            let tick_deadline = Instant::now() + Duration::from_secs(3);
            let mut consumed_refresh = false;
            while Instant::now() < tick_deadline {
                if shared.lock().is_ok_and(|g| !g.runtime().ptyd_refresh) {
                    consumed_refresh = true;
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            if !consumed_refresh {
                return Err("bridge never consumed initial ptyd_refresh".into());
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
                let ctrl = shared.lock().map_err(|_| "runtime lock")?;
                let guard = ctrl.runtime();
                if guard.shell().left_rail().active_session_id() != "print:x1c-lab"
                    || guard.shell().active_context_descriptor().is_none()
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
                guard.runtime_mut().ptyd_refresh = true;
            }

            let refresh_deadline = Instant::now() + Duration::from_secs(3);
            let mut hydrated_ext = false;
            while Instant::now() < refresh_deadline {
                if let Ok(guard) = shared.lock() {
                    if guard
                        .runtime()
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
                let ctrl = shared.lock().map_err(|_| "runtime lock")?;
                let guard = ctrl.runtime();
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
                    || guard.shell().active_context_descriptor().is_none()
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
        assert_eq!(runtime.shell().surfaces().print_views().len(), 2);

        // Attach a camera frame to x1c-lab and verify a sibling update + telemetry update preserve it.
        if let Some(x1c_view) = runtime
            .shell_mut()
            .surfaces_mut()
            .print_views_mut()
            .get_mut("x1c-lab")
        {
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
            !runtime
                .shell()
                .surfaces()
                .print_views()
                .contains_key("huge-printer"),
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
                .surfaces()
                .print_views()
                .get("x1c-lab")
                .and_then(|v| v.camera_frame.as_ref())
                .is_some(),
            "subsequent state.delta on x1c-lab must preserve its attached camera frame"
        );
        assert!(
            runtime
                .shell()
                .surfaces()
                .print_views()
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
        assert!(runtime
            .shell()
            .surfaces()
            .print_views()
            .contains_key("h2c-desk"));

        // Retargeting `print.status` from `h2c-desk` to `x1c-lab` removes orphaned `h2c-desk`,
        // and removing `print.status` does NOT delete `x1c-lab` while `print.x1c-lab` still owns it.
        runtime.apply_state_delta(Some("print"), "print.status", false, x1c_update.as_object());
        assert!(
            !runtime
                .shell()
                .surfaces()
                .print_views()
                .contains_key("h2c-desk"),
            "retargeting print.status away from h2c-desk must remove the orphaned printer"
        );
        runtime.apply_state_delta(Some("print"), "print.status", true, None);
        assert!(
            runtime
                .shell()
                .surfaces()
                .print_views()
                .contains_key("x1c-lab"),
            "removing alias print.status must keep x1c-lab while print.x1c-lab is still live"
        );
        assert!(runtime
            .shell()
            .surfaces()
            .print_views()
            .contains_key("a1-mini"));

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
        assert!(runtime
            .shell()
            .surfaces()
            .print_views()
            .contains_key("p1s-bench"));
        let seen_snapshot: HashSet<String> = ["print:print.x1c-lab", "print:print.a1-mini"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        runtime.reconcile_surface_snapshot_keys(&seen_snapshot);
        assert!(!runtime
            .shell()
            .surfaces()
            .print_views()
            .contains_key("p1s-bench"));
        assert!(
            runtime
                .shell()
                .surfaces()
                .print_views()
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
        assert!(runtime.shell().surfaces().print_views().is_empty());
        assert!(!runtime
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.kind == crate::left_rail::SessionKind::Print));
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

    fn encode_test_owor_frame(
        width: u32,
        height: u32,
        timestamp_ms: u64,
        fill: [u8; 4],
    ) -> Vec<u8> {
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
            None,
        )?;
        let x1c_payload = json!({
            "device_id": "x1c-lab",
            "device_name": "Bambu X1C",
            "state": "printing",
            "progress_pct": 50
        });
        runtime.apply_state_delta(
            Some("print"),
            "print.x1c-lab",
            false,
            x1c_payload.as_object(),
        );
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
            runtime.take_print_shm_closes(),
            vec![(42, "malformed_owor_frame")]
        );
        let (scene_offline, _) = runtime.build_scene(1200, 800, 1.0)?;
        assert!(!scene_offline
            .sprites
            .iter()
            .any(|s| s.id == "print_camera_frame"));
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
            runtime.take_print_shm_closes(),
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
            assert_eq!(
                runtime.attach_print_shm_fd(&cfd, 100 + cycle, "x1c-lab")?,
                None
            );
            drop(cfd);
            assert_eq!(runtime.detach_print_shm(), Some(100 + cycle));
        }

        // 4. Unit-verify `request_shm_stream` wire payload + `recv_shm_stream_open_fd` edge cases.
        use crate::mux_control_session::{
            FakeControlTransport, InflightEntry, InflightSlotKey, PendingMuxReq, ShmStreamSpec,
            UnixControlTransport, PENDING_RPC_TIMEOUT_MS,
        };
        let (mut fake_session, _rx4) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            root.join("owod.sock"),
        );
        fake_session.clock_now_ms = 1_000;
        let mut extra = Map::new();
        extra.insert("device_id".into(), Value::String("x1c-lab".into()));
        let _ = fake_session.request_shm_stream(ShmStreamSpec {
            service_id: "print",
            purpose: "print_camera",
            max_bytes: PRINT_CAMERA_SHM_REQUEST_BYTES,
            extra,
            kind: PendingMuxReq::StreamOpenPrintShm {
                device_id: "x1c-lab".into(),
            },
        })?;
        assert!(fake_session.inflight.is_in_flight(InflightSlotKey::PrintShmOpen));
        let Envelope::Req { method, params, .. } = fake_session
            .transport
            .take_sent()
            .into_iter()
            .next()
            .ok_or("expected Req frame")?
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
        let (mut unix_session, _rx_unix) = MuxControlSession::new_for_test(
            UnixControlTransport::new(rx_sock, MAX_FRAME_BYTES),
            root.join("owod.sock"),
        );
        // 4a. stream_id == 0 rejected even if SCM_RIGHTS FD arrives (FD drained, close_sid == None).
        let (_w0, fd0) = owo_ctl::ShmRegion::create_unlinked(&root, 4_096)?;
        owo_ctl::send_stream_fd(tx_sock.as_raw_fd(), &0u32.to_be_bytes(), fd0.as_fd())?;
        drop(fd0);
        let res0 = json!({ "stream_id": 0, "transport": "shm", "fd_kind": "shm" });
        let err0 = unix_session
            .recv_shm_stream_open_fd(res0.as_object().ok_or("obj")?)
            .err()
            .ok_or("stream_id == 0 must fail")?;
        assert_eq!(err0.0, None);
        // 4b. Bad fd_kind rejected (FD drained, close_sid == Some(8)).
        let (_w8, fd8) = owo_ctl::ShmRegion::create_unlinked(&root, 4_096)?;
        owo_ctl::send_stream_fd(tx_sock.as_raw_fd(), &8u32.to_be_bytes(), fd8.as_fd())?;
        drop(fd8);
        let res8 = json!({ "stream_id": 8, "transport": "shm", "fd_kind": "socket" });
        let err8 = unix_session
            .recv_shm_stream_open_fd(res8.as_object().ok_or("obj")?)
            .err()
            .ok_or("bad fd_kind must fail")?;
        assert_eq!(err8.0, Some(8));
        // 4c. Non-conformant transport == "fd" drains socket FD so stream stays synchronized.
        let (pair_a, _pair_b) = UnixStream::pair()?;
        let fd_sock: OwnedFd = pair_a.into();
        owo_ctl::send_stream_fd(tx_sock.as_raw_fd(), &9u32.to_be_bytes(), fd_sock.as_fd())?;
        drop(fd_sock);
        let res9 = json!({ "stream_id": 9, "transport": "fd", "fd_kind": "socket" });
        let err9 = unix_session
            .recv_shm_stream_open_fd(res9.as_object().ok_or("obj")?)
            .err()
            .ok_or("transport == fd must fail")?;
        assert_eq!(err9.0, Some(9));

        // 5. Sweep timeout for PendingMuxReq::StreamOpenPrintShm releases PrintShmOpen slot.
        let now = 21_000_u64;
        let (mut timeout_session, _rx5) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            root.join("owod.sock"),
        );
        timeout_session.inflight.insert(
            77,
            InflightEntry {
                kind: PendingMuxReq::StreamOpenPrintShm {
                    device_id: "x1c-lab".into(),
                },
                method: "stream.open".into(),
                dst: "print".into(),
                sent_at_ms: now.saturating_sub(20_000),
                req_bytes: 64,
            },
        );
        let (sweep, _, _, _) =
            timeout_session.sweep_expired_pending(now, PENDING_RPC_TIMEOUT_MS);
        assert!(!timeout_session.inflight.is_in_flight(InflightSlotKey::PrintShmOpen));
        assert_eq!(
            sweep.print_shm_timeout.as_ref().map(|(d, _)| d.as_str()),
            Some("x1c-lab")
        );
        Ok(())
    }

    #[test]
    fn ticket_458_live_owod_print_camera_shm_attach_switch_malformed_and_offline(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use owod::hub::{HubConfig, HubServer, MicrokernelHub};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::PermissionsExt as _;

        let root = unique_test_dir_458("o458l")?;
        let hub_dir = root.join("h");
        std::fs::create_dir_all(&hub_dir)?;
        let _root_guard = TempDirGuard458(root.clone());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        std::fs::set_permissions(&hub_dir, std::fs::Permissions::from_mode(0o700))?;
        let socket = root.join("o.sock");

        let server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;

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
                            let region = owo_ctl::ShmRegion::map_from_fd(&fd, true)
                                .map_err(|e| e.to_string())?;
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
            None,
        )?;
        let shared = Arc::new(Mutex::new(MuxController::new(runtime)));
        harness.worker = Some({
            let sock = socket.clone();
            let rt = Arc::clone(&shared);
            let sig = Arc::clone(&stop);
            thread::spawn(move || run_owod_mux_loop(&sock, rt, sig))
        });

        assert!(
            wait_until_458(Duration::from_secs(3), || {
                shared.lock().is_ok_and(|c| {
                    let g = c.runtime();
                    g.is_session_control_connected()
                        && g.shell().surfaces().print_views().contains_key("x1c-lab")
                        && g.shell().surfaces().print_views().contains_key("a1-mini")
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
            .runtime_mut()
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared.lock().is_ok_and(|mut c| {
                let g = c.runtime_mut();
                let _ = g.poll_print_shm();
                g.is_print_shm_attached()
                    && g.print_shm_device_id() == Some("x1c-lab")
                    && g.shell()
                        .surfaces()
                        .print_views()
                        .get("x1c-lab")
                        .and_then(|v| v.camera_frame.as_ref())
                        .is_some()
            })
        }));
        let x1c_sid = shared
            .lock()
            .map_err(|_| "lock")?
            .runtime()
            .print_shm_stream_id()
            .ok_or("missing x1c_sid")?;
        {
            let mut c = shared.lock().map_err(|_| "lock")?;
            let (scene, _) = c.runtime_mut().build_scene(1200, 800, 1.0)?;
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
            .runtime_mut()
            .shell_mut()
            .select_session("print:a1-mini"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            let x1c_closed = closed_streams.lock().is_ok_and(|c| {
                c.iter()
                    .any(|(s, r)| *s == x1c_sid && r == "print_device_switched")
            });
            x1c_closed
                && shared.lock().is_ok_and(|mut c| {
                    let g = c.runtime_mut();
                    let _ = g.poll_print_shm();
                    g.is_print_shm_attached()
                        && g.print_shm_device_id() == Some("a1-mini")
                        && g.shell()
                            .surfaces()
                            .print_views()
                            .get("a1-mini")
                            .and_then(|v| v.camera_frame.as_ref())
                            .is_some()
                })
        }));
        let a1_sid = shared
            .lock()
            .map_err(|_| "lock")?
            .runtime()
            .print_shm_stream_id()
            .ok_or("missing a1_sid")?;
        assert_ne!(a1_sid, x1c_sid);
        {
            let mut c = shared.lock().map_err(|_| "lock")?;
            let g = c.runtime_mut();
            assert!(g
                .shell()
                .surfaces()
                .print_views()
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
                closed_streams.lock().is_ok_and(|c| {
                    c.iter()
                        .any(|(s, r)| *s == a1_sid && r == "malformed_owor_frame")
                }) && shared.lock().is_ok_and(|c| {
                    let g = c.runtime();
                    g.corrupt_print_shm_frames >= 1 && g.print_shm_backoff.attempt() >= 1
                })
            }),
            "malformed OWOR must emit stream.close(malformed_owor_frame) and advance backoff"
        );
        {
            let mut c = shared.lock().map_err(|_| "lock")?;
            let g = c.runtime_mut();
            assert!(g
                .shell()
                .surfaces()
                .print_views()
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
            .runtime_mut()
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(
            wait_until_458(Duration::from_secs(3), || {
                shared.lock().is_ok_and(|c| {
                    let g = c.runtime();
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
            .runtime()
            .print_shm_stream_id()
            .ok_or("missing x1c_sid_2")?;
        {
            let mut c = shared.lock().map_err(|_| "lock")?;
            let g = c.runtime_mut();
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
                closed_streams.lock().is_ok_and(|c| {
                    c.iter()
                        .any(|(s, r)| *s == x1c_sid_2 && r == "print_inactive")
                }) && shared
                    .lock()
                    .is_ok_and(|c| !c.runtime().is_print_shm_attached())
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
            .runtime_mut()
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared
                .lock()
                .is_ok_and(|c| c.runtime().is_print_shm_attached())
        }));

        print_stop.store(true, Ordering::Release);
        assert!(wait_until_458(Duration::from_secs(4), || {
            shared
                .lock()
                .is_ok_and(|c| !c.runtime().is_print_shm_attached())
        }));
        {
            let c = shared.lock().map_err(|_| "lock")?;
            let g = c.runtime();
            assert!(!g.is_print_shm_attached());
            assert!(g
                .shell()
                .surfaces()
                .print_views()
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
                                    capabilities: vec![
                                        "commands".into(),
                                        "state".into(),
                                        "events".into(),
                                    ],
                                    snapshot: owo_ctl::HelloSnapshot::default(),
                                    features: vec![FEATURE_SCM_RIGHTS.into()],
                                    client_id: None,
                                    hub_epoch: Some(1),
                                };
                                let map = match serde_json::to_value(&hello_res) {
                                    Ok(Value::Object(m)) => m,
                                    _ => Map::new(),
                                };
                                write_frame(
                                    &mut stream,
                                    &Envelope::ResOk { id, result: map },
                                    MAX_FRAME_BYTES,
                                )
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
                                        &encode_test_owor_frame(
                                            4,
                                            2,
                                            u64::from(sid),
                                            [9, 8, 7, 255],
                                        ),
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
            clock_ticker: Option<thread::JoinHandle<()>>,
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
                if let Some(h) = self.clock_ticker.take() {
                    let _ = h.join();
                }
            }
        }

        let clock = ManualClock::new(5_000);
        let clock_tick = clock.clone();
        let tick_stop = Arc::clone(&mux_stop);
        let clock_ticker = thread::spawn(move || {
            while !tick_stop.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
                clock_tick.advance_ms(10);
            }
        });
        let runtime = MuxRuntime::new_live(
            clock,
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            None,
        )?;
        let shared = Arc::new(Mutex::new(MuxController::new(runtime)));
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
            clock_ticker: Some(clock_ticker),
        };

        assert!(wait_until_458(Duration::from_secs(3), || {
            shared
                .lock()
                .is_ok_and(|c| c.runtime().shell().surfaces().print_views().contains_key("x1c-lab"))
        }));

        // Case A: SCM_RIGHTS tag mismatch fails closed with stream.close + backoff + zero attach.
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .runtime_mut()
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            captured_closes.lock().is_ok_and(|c| {
                c.iter()
                    .any(|(s, r)| *s == 77 && r == "print_shm_attach_failed")
            }) && shared.lock().is_ok_and(|c| {
                let g = c.runtime();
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
            .runtime_mut()
            .shell_mut()
            .select_session("print:a1-mini"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared.lock().is_ok_and(|c| {
                let g = c.runtime();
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
            .runtime_mut()
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            inflight_arrived.load(Ordering::Acquire)
        }));
        let non_print_id = shared
            .lock()
            .map_err(|_| "lock")?
            .runtime()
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
            .runtime_mut()
            .shell_mut()
            .select_session(&non_print_id));
        inflight_gate.store(true, Ordering::Release);
        assert!(wait_until_458(Duration::from_secs(3), || {
            captured_closes
                .lock()
                .is_ok_and(|c| c.iter().any(|(_, r)| r == "print_tile_changed"))
        }));
        {
            let c = shared.lock().map_err(|_| "lock")?;
            let g = c.runtime();
            assert!(!g.is_print_shm_attached());
            assert_eq!(g.print_shm_backoff.attempt(), 0);
        }

        // Case D: Normal attach, unrelated server stream.close ignored, matching server stream.close
        //         detaches with backoff & reverts viewport to CAMERA_OFFLINE_PLACEHOLDER.
        open_mode.store(3, Ordering::Release);
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .runtime_mut()
            .shell_mut()
            .select_session("print:x1c-lab"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared.lock().is_ok_and(|c| {
                let g = c.runtime();
                g.is_print_shm_attached()
                    && g.shell()
                        .surfaces()
                        .print_views()
                        .get("x1c-lab")
                        .and_then(|v| v.camera_frame.as_ref())
                        .is_some()
            })
        }));
        let live_sid = shared
            .lock()
            .map_err(|_| "lock")?
            .runtime()
            .print_shm_stream_id()
            .ok_or("missing live_sid")?;
        *send_server_close.lock().map_err(|_| "lock")? = Some((live_sid + 500, "unrelated"));
        thread::sleep(Duration::from_millis(80));
        assert!(shared
            .lock()
            .map_err(|_| "lock")?
            .runtime()
            .is_print_shm_attached());

        *send_server_close.lock().map_err(|_| "lock")? = Some((live_sid, "producer_reset"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared.lock().is_ok_and(|c| {
                let g = c.runtime();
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
            .runtime_mut()
            .shell_mut()
            .select_session("print:a1-mini"));
        assert!(wait_until_458(Duration::from_secs(3), || {
            shared.lock().is_ok_and(|c| {
                let g = c.runtime();
                g.is_print_shm_attached() && g.print_shm_device_id() == Some("a1-mini")
            })
        }));
        let health_sid = shared
            .lock()
            .map_err(|_| "lock")?
            .runtime()
            .print_shm_stream_id()
            .ok_or("missing health_sid")?;
        print_health_on.store(false, Ordering::Release);
        assert!(wait_until_458(Duration::from_secs(4), || {
            captured_closes.lock().is_ok_and(|c| {
                c.iter()
                    .any(|(s, r)| *s == health_sid && r == "print_offline")
            }) && shared
                .lock()
                .is_ok_and(|c| !c.runtime().is_print_shm_attached())
        }));
        {
            let mut c = shared.lock().map_err(|_| "lock")?;
            let (scene, _) = c.runtime_mut().build_scene(1200, 800, 1.0)?;
            assert!(scene
                .texts
                .iter()
                .any(|t| t.text == crate::print_view::CAMERA_OFFLINE_PLACEHOLDER));
        }

        print_health_on.store(true, Ordering::Release);
        assert!(wait_until_458(Duration::from_secs(4), || {
            shared.lock().is_ok_and(|c| {
                let g = c.runtime();
                g.is_print_shm_attached() && g.print_shm_device_id() == Some("a1-mini")
            })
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
        let root = std::env::temp_dir().join(format!("owo-mux-450-bridge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;

        let mut rt = MuxRuntime::new_live(
            ManualClock::new(1_000),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::new(),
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
        rt.session_status_dirty = false;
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
        assert!(rt.session_status_dirty);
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
        rt.session_status_dirty = false;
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
        assert!(rt.session_status_dirty);
        assert_eq!(
            rt.shell().left_rail().effective_title_for_id("sess-dyn"),
            Some("CLI Renamed Session")
        );
        assert!(rt.shell().left_rail().is_session_title_pinned("sess-dyn"));

        // Background attached session OSC 2 title sets session_status_dirty even when the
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
            crate::terminal_workspace::ReplayFrameDecoder::Live,
        )?;
        rt.session_status_dirty = false;
        let long_vt_title = "Investigating multi-box stream backpressure regression 450";
        std::io::Write::write_all(&mut bg_tx, format!("\x1b]2;{long_vt_title}\x07").as_bytes())?;
        let _ = rt.poll_active_terminal()?;
        assert!(
            rt.session_status_dirty,
            "background session OSC 2 title change must mark session_status_dirty"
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
        rt.apply_state_delta(Some("ptyd"), "helper.approvals", false, payload.as_object());
        assert!(rt.shell().helper_pending_approval().is_some());

        // Simulate expired in-flight PendingMuxReq::HelperApprove -> sweep must return its id.
        use crate::mux_control_session::{
            FakeControlTransport, InflightEntry, PendingMuxReq, PENDING_RPC_TIMEOUT_MS,
        };
        let (mut session, _rx) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            PathBuf::from("/sim/owod.sock"),
        );
        let t0 = 1_000_u64;
        session.inflight.insert(
            99,
            InflightEntry {
                method: "service.call".into(),
                dst: "ptyd.helper".into(),
                req_bytes: 0,
                kind: PendingMuxReq::HelperApprove {
                    approval_id: "apr_abcdef0123456789abcdef0123456789".into(),
                    decision: "allow".into(),
                },
                sent_at_ms: t0,
            },
        );
        let (sweep, _, _, _) = session.sweep_expired_pending(t0 + 20_000, PENDING_RPC_TIMEOUT_MS);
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

    #[test]
    fn ticket_531_atomic_rekey_migrates_ledger_dims_activity_and_early_telemetry(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(50_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(PathBuf::from("/tmp/owo-531-rekey-home")),
        )?;
        let old_id = rt.shell().left_rail().active_session_id().to_owned();
        let new_id = "ptyd-auth-99";
        let osc7_dir = PathBuf::from("/tmp/owo-531-osc7-dir");

        // Seed CwdSlot (LocalOsc7), TelemetrySlot (explicit + VT + precedence fields),
        // synced_pty_dims, session_activity, and bridge maps on the optimistic UI session.
        let _ = rt
            .shell_mut()
            .session_ledger_mut()
            .record_osc7_cwd(&old_id, &osc7_dir);
        assert!(rt.shell_mut().set_session_explicit_telemetry(
            &old_id,
            SessionTelemetry {
                source: TelemetrySource::Explicit,
                agent: Some("pi".into()),
                model: Some("claude-sonnet-4-6".into()),
                ctx_pct: Some(64),
                updated_unix_ms: 50_000,
                ..SessionTelemetry::default()
            },
        ));
        assert!(rt.shell_mut().set_session_vt_telemetry(
            &old_id,
            SessionVtTelemetry {
                progress: Some(75),
                ..SessionVtTelemetry::default()
            },
        ));
        {
            let ledger = rt.shell_mut().session_ledger_mut();
            let _ = ledger.set_explicit_vt_status(&old_id, Some(OscProgramStatusState::Working));
            let _ = ledger.set_needs_attention(&old_id, true);
            let _ = ledger.set_last_emitted_status(&old_id, Some(SessionStatus::Running));
        }
        assert!(rt
            .shell_mut()
            .left_rail_mut()
            .set_session_dynamic_title(&old_id, Some("cargo test"),));
        let _ = rt.shell_mut().resize_active_terminal(132, 43)?;
        assert_eq!(rt.shell().synced_pty_dims_for(&old_id), Some((132, 43)));
        rt.pty_id_by_session.insert(old_id.clone(), old_id.clone());
        rt.replay_bytes.insert(old_id.clone(), b"hello".to_vec());
        rt.workspace
            .probed_set_cwds_mut()
            .insert(old_id.clone(), "/tmp/probed".to_owned());
        rt.workspace.set_active_workspace(old_id.clone(), osc7_dir.clone());
        rt.live_pty_session_id = Some(old_id.clone());
        rt.last_status_active_session_id = old_id.clone();
        rt.last_ptyd_usage_session = Some(old_id.clone());
        rt.session_activity.insert(
            old_id.clone(),
            SessionPtyActivity {
                last_output_ms: 49_500,
                last_bell_count: 3,
                last_screen_generation: 17,
                last_telemetry_scan_ms: Some(49_000),
                telemetry_scan_dirty: true,
                ever_attached: true,
                pty_error: false,
                activity_signal: AgentActivitySignal::Busy,
                last_output_reaction_ms: Some(48_000),
                last_output_reaction_hash: Some(0xBEEF),
            },
        );

        assert!(rt.rekey_session_id(&old_id, new_id));

        // Zero stale state under old_id.
        assert!(rt.shell().session_ledger().cwd_slot(&old_id).is_none());
        assert!(rt
            .shell()
            .session_ledger()
            .telemetry_slot(&old_id)
            .is_none());
        assert!(rt.shell().synced_pty_dims_for(&old_id).is_none());
        assert!(!rt.session_activity.contains_key(&old_id));
        assert!(!rt.pty_id_by_session.contains_key(&old_id));
        assert!(!rt.replay_bytes.contains_key(&old_id));
        assert!(!rt.workspace.probed_set_cwds_mut().contains_key(&old_id));

        // Full CwdSlot (LocalOsc7), TelemetrySlot, synced_pty_dims, dynamic_title, and
        // session_activity migrated atomically to new_id.
        assert_eq!(rt.shell().left_rail().active_session_id(), new_id);
        assert_eq!(rt.shell().active_session_cwd(), osc7_dir.as_path());
        assert!(rt
            .shell()
            .session_ledger()
            .cwd_slot(new_id)
            .is_some_and(CwdSlot::is_osc7_owned));
        assert_eq!(
            rt.shell().session_ledger().effective_ctx_pct(new_id),
            Some(64)
        );
        assert_eq!(
            rt.shell()
                .session_vt_telemetry(new_id)
                .and_then(|v| v.progress),
            Some(75)
        );
        let tslot = rt
            .shell()
            .session_ledger()
            .telemetry_slot(new_id)
            .ok_or("missing migrated telemetry slot")?;
        assert_eq!(
            tslot.explicit_vt_status(),
            Some(OscProgramStatusState::Working)
        );
        assert!(tslot.needs_attention());
        assert_eq!(tslot.last_emitted_status(), Some(SessionStatus::Running));
        assert_eq!(
            rt.shell().left_rail().session_dynamic_title(new_id),
            Some("cargo test")
        );
        assert_eq!(rt.shell().synced_pty_dims_for(new_id), Some((132, 43)));
        let act = rt
            .session_activity
            .get(new_id)
            .ok_or("missing migrated session_activity")?;
        assert_eq!(act.last_output_ms, 49_500);
        assert_eq!(act.last_bell_count, 3);
        assert_eq!(act.activity_signal, AgentActivitySignal::Busy);
        assert_eq!(
            rt.pty_id_by_session.get(new_id).map(String::as_str),
            Some(new_id)
        );
        assert_eq!(
            rt.replay_bytes.get(new_id).map(Vec::as_slice),
            Some(&b"hello"[..])
        );
        assert_eq!(rt.workspace.active_panel_session_id(), new_id);
        assert_eq!(rt.live_pty_session_id.as_deref(), Some(new_id));
        assert_eq!(rt.last_status_active_session_id, new_id);
        assert_eq!(rt.last_ptyd_usage_session.as_deref(), Some(new_id));

        // Migrated LocalOsc7 still blocks a subsequent LiveDataUpdate probe from clobbering CWD.
        rt.apply_live_data_update(LiveDataUpdate::SessionAgentTelemetry {
            session_id: new_id.to_owned(),
            agent_profile: "generic_shell".to_owned(),
            ctx_pct: None,
            model: None,
            quota: None,
            live_cwd: Some(PathBuf::from("/tmp/should-not-clobber")),
        });
        assert_eq!(rt.shell().active_session_cwd(), osc7_dir.as_path());

        // Early untracked telemetry arriving at new_id2 merges cleanly during optimistic rekey.
        let opt_id = rt
            .shell_mut()
            .left_rail_mut()
            .create_live_shell_session(None, "opt", "mbp", "opt");
        let _ = rt.shell_mut().session_ledger_mut().mark_tracked(&opt_id);
        let _ = rt
            .shell_mut()
            .session_ledger_mut()
            .seed_cwd(&opt_id, "/tmp/owo-531-opt-cwd");
        let auth_id2 = "ptyd-auth-100";
        assert!(rt.shell_mut().set_session_explicit_telemetry(
            auth_id2,
            SessionTelemetry {
                source: TelemetrySource::Explicit,
                agent: Some("codex".into()),
                ctx_pct: Some(29),
                updated_unix_ms: 51_000,
                ..SessionTelemetry::default()
            },
        ));
        assert!(rt.rekey_session_id(&opt_id, auth_id2));
        assert_eq!(
            rt.shell().session_cwd(auth_id2),
            Some(Path::new("/tmp/owo-531-opt-cwd"))
        );
        assert_eq!(
            rt.shell().session_ledger().effective_ctx_pct(auth_id2),
            Some(29)
        );
        // Merged early explicit telemetry projects immediately onto LeftRailState.
        let merged_item = rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == auth_id2)
            .ok_or("missing rekeyed auth_id2")?;
        assert_eq!(merged_item.agent_type, "codex");
        assert_eq!(merged_item.ctx_pct, Some(29));

        // Invalid bidi/control new_id fails atomically without mutating left_rail or ledger.
        assert!(!rt.rekey_session_id(auth_id2, "bad\u{202E}id"));
        assert!(rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == auth_id2));
        assert!(rt.shell().session_ledger().is_tracked(auth_id2));
        Ok(())
    }

    #[test]
    fn ticket_531_reconnect_updates_session_item_host_and_link_state_directly(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(60_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(PathBuf::from("/tmp/owo-531-reconn")),
        )?;
        let ptyd_list = json!({
            "sessions": [
                {
                    "session_id": "s-remote",
                    "title": "prod-shell",
                    "host_id": "box-alpha",
                    "cwd": "/srv/app",
                    "live": true,
                    "disconnected": true,
                    "link_state": "disconnected"
                }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd_list.as_object().ok_or("obj")?));
        let item = rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == "s-remote")
            .ok_or("missing s-remote")?;
        assert_eq!(item.host, "box-alpha");
        assert_eq!(item.link_state, SessionLinkState::Disconnected);
        assert!(item.is_disconnected());
        assert_eq!(
            rt.remote_host_id_for_session("s-remote").as_deref(),
            Some("box-alpha")
        );

        // Reconnect succeeds -> SessionItem.{host, link_state} + terminal + activity update directly.
        let ok_res = json!({ "link_state": "connected" });
        let ls = rt.apply_ptyd_reconnect_result(
            "s-remote",
            "box-alpha",
            ok_res.as_object().ok_or("obj")?,
        );
        assert_eq!(ls, SessionLinkState::Connected);
        let item = rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == "s-remote")
            .ok_or("missing s-remote")?;
        assert_eq!(item.host, "box-alpha");
        assert_eq!(item.link_state, SessionLinkState::Connected);
        assert!(!item.is_disconnected());
        assert_eq!(
            rt.shell().terminal().link_state(),
            SessionLinkState::Connected
        );
        assert!(!rt
            .session_activity
            .get("s-remote")
            .is_some_and(|a| a.pty_error));

        // Reconnect error -> marks SessionItem Disconnected directly.
        rt.apply_ptyd_reconnect_error("s-remote", "box-alpha");
        let item = rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == "s-remote")
            .ok_or("missing s-remote")?;
        assert_eq!(item.link_state, SessionLinkState::Disconnected);
        assert!(item.is_disconnected());
        assert!(rt
            .session_activity
            .get("s-remote")
            .is_some_and(|a| a.pty_error));

        // Reconnect with updated host_id updates SessionItem.host and link_state directly.
        let reconn_res = json!({ "link_state": "reconnecting" });
        let ls2 = rt.apply_ptyd_reconnect_result(
            "s-remote",
            "box-beta",
            reconn_res.as_object().ok_or("obj")?,
        );
        assert_eq!(ls2, SessionLinkState::Reconnecting);
        let item = rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == "s-remote")
            .ok_or("missing s-remote")?;
        assert_eq!(item.host, "box-beta");
        assert_eq!(item.link_state, SessionLinkState::Reconnecting);
        assert_eq!(
            rt.remote_host_id_for_session("s-remote").as_deref(),
            Some("box-beta")
        );
        Ok(())
    }

    #[test]
    fn ticket_531_review_ratchets_malformed_telemetry_box_sibling_reconnect_and_inflight_replay(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(70_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(PathBuf::from("/tmp/owo-531-ratchets")),
        )?;
        let ptyd_list = json!({
            "sessions": [
                {
                    "session_id": "s-box-1",
                    "title": "remote-1",
                    "host_id": "box-alpha",
                    "cwd": "/srv/a",
                    "live": true,
                    "disconnected": true,
                    "link_state": "disconnected"
                },
                {
                    "session_id": "s-box-2",
                    "title": "remote-2",
                    "host_id": "box-alpha",
                    "cwd": "/srv/b",
                    "live": true,
                    "disconnected": true,
                    "link_state": "disconnected"
                }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd_list.as_object().ok_or("obj")?));

        // 1. Box reconnect clears pty_error for BOTH active s-box-1 and unattached sibling s-box-2,
        //    and sync_live_session_statuses(0) keeps both Connected without reverting s-box-2.
        let ok_res = json!({ "link_state": "connected" });
        assert_eq!(
            rt.apply_ptyd_reconnect_result(
                "s-box-1",
                "box-alpha",
                ok_res.as_object().ok_or("obj")?
            ),
            SessionLinkState::Connected
        );
        let _ = rt.sync_live_session_statuses(0);
        for sid in ["s-box-1", "s-box-2"] {
            let item = rt
                .shell()
                .left_rail()
                .sessions()
                .iter()
                .find(|s| s.id == sid)
                .ok_or("missing box session")?;
            assert_eq!(
                item.link_state,
                SessionLinkState::Connected,
                "{sid} must stay Connected after box reconnect + status tick"
            );
            assert!(!item.is_disconnected());
        }

        // 2. Per-session Reconnecting survives sync_live_session_statuses and fresh session_list
        //    even while ptyd_box_link_states["box-alpha"] is Connected.
        let reconn_list = json!({
            "sessions": [
                {
                    "session_id": "s-box-1",
                    "title": "remote-1",
                    "host_id": "box-alpha",
                    "cwd": "/srv/a",
                    "live": true,
                    "disconnected": false,
                    "link_state": "reconnecting"
                },
                {
                    "session_id": "s-box-2",
                    "title": "remote-2",
                    "host_id": "box-alpha",
                    "cwd": "/srv/b",
                    "live": true,
                    "disconnected": false,
                    "link_state": "connected"
                }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(reconn_list.as_object().ok_or("obj")?));
        let _ = rt.sync_live_session_statuses(0);
        assert_eq!(
            rt.shell()
                .left_rail()
                .sessions()
                .iter()
                .find(|s| s.id == "s-box-1")
                .map(|s| s.link_state),
            Some(SessionLinkState::Reconnecting)
        );

        // 3. Malformed ptyd.telemetry entry (status="error" + invalid ctx_pct=250) against a
        //    session holding valid explicit telemetry (status: None) fails closed without
        //    mutating left_rail status.
        let valid_tele = json!({
            "sessions": {
                "s-box-2": {
                    "agent": "pi",
                    "ctx_pct": 40,
                    "updated_unix_ms": 70_000
                }
            }
        });
        rt.apply_ptyd_telemetry(false, valid_tele.as_object());
        let status_before = rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .find(|s| s.id == "s-box-2")
            .map(|s| s.status);
        let bad_tele = json!({
            "sessions": {
                "s-box-2": {
                    "agent": "pi",
                    "ctx_pct": 250,
                    "status": { "state": "error" },
                    "updated_unix_ms": 71_000
                }
            }
        });
        rt.apply_ptyd_telemetry(false, bad_tele.as_object());
        assert_eq!(
            rt.shell()
                .left_rail()
                .sessions()
                .iter()
                .find(|s| s.id == "s-box-2")
                .map(|s| s.status),
            status_before,
            "malformed ptyd.telemetry must not leak unvalidated status onto left_rail"
        );
        assert_eq!(
            rt.shell().session_ledger().effective_ctx_pct("s-box-2"),
            Some(40)
        );

        // 4. replay_in_flight_set_cwds overrides baselined CWD, works for remote sessions, and
        //    never re-inserts pruned sessions.
        let _ = rt
            .shell_mut()
            .session_ledger_mut()
            .record_explicit_ptyd_cwd(
                "s-box-1",
                "/srv/stale",
                Some(PathBuf::from("/srv/inflight-target")),
            );
        let mut in_flight = HashMap::new();
        in_flight.insert("s-box-1".to_owned(), "/srv/inflight-target".to_owned());
        in_flight.insert("s-pruned-gone".to_owned(), "/tmp/orphan".to_owned());
        let _ = rt.replay_in_flight_set_cwds(&in_flight);
        assert_eq!(
            rt.shell().session_cwd("s-box-1"),
            Some(Path::new("/srv/inflight-target"))
        );
        assert!(rt
            .shell()
            .session_ledger()
            .cwd_slot("s-pruned-gone")
            .is_none());
        Ok(())
    }

    fn drain_envelopes_from_stream(
        stream: &mut UnixStream,
    ) -> Result<Vec<Envelope>, Box<dyn std::error::Error>> {
        stream.set_read_timeout(Some(Duration::from_millis(500)))?;
        let mut out = Vec::new();
        while wait_ready(
            stream.as_raw_fd(),
            PollInterest::Readable,
            Duration::from_millis(20),
        )?
        .readable
        {
            match owo_ctl::read_frame(stream, MAX_FRAME_BYTES) {
                Ok(env) => out.push(env),
                Err(CtlError::Io { ref source, .. })
                    if matches!(
                        source.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(err) => return Err(Box::new(err)),
            }
        }
        Ok(out)
    }

    #[test]
    fn connected_session_dispatch_outbound_isolates_mux_buddy_events_and_holds_preset_edits(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::mux_control_session::{
            FakeControlTransport, InflightEntry, InflightSlotKey, PendingMuxReq,
        };
        let rt = Arc::new(Mutex::new(MuxController::new(MuxRuntime::new_live(
            ManualClock::new(10_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(PathBuf::from("/tmp/owo-532-outbound")),
        )?)));
        let (mut state, config_job_rx) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            PathBuf::from("/tmp/owo-532-nonexistent.sock"),
        );
        state.last_health_at = Some(10_000);
        state.ptyd_seen = true;
        state.pty_list_checked = true;
        state.bootstrapped_initial_pty = true;
        state.agents_loaded = true;
        state.box_status_checked = true;
        state.preset_sync.loaded = true;

        // 1. pending_mux_buddy_events drop-oldest cap (32) stays strictly isolated from other
        //    outbound action queues (monitor, speak, PTY).
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            for idx in 0..37u64 {
                guard.shell_mut().notify_ticket_update(
                    true,
                    &format!("ticket-{idx:02}"),
                    10_000 + idx * 1_000,
                );
            }
            guard
                .workspace_mut()
                .probed_set_cwds_mut()
                .insert("s1".to_owned(), "/tmp/owo-532-outbound/sub".to_owned());
        }
        let mut turn = state.poll_session_turn(&rt)?;
        turn.effects
            .control
            .push(ControlEffect::Monitor(MonitorAction::UpdateNow));
        turn.effects
            .control
            .push(ControlEffect::Speak(SpeakShellAction::DictationToggle));
        turn.effects
            .control
            .push(ControlEffect::Pty(PtyShellAction::RenameSession {
                session_id: "s1".to_owned(),
                title: "renamed-shell".to_owned(),
            }));
        assert_eq!(
            turn.effects
                .control
                .iter()
                .filter(|effect| matches!(effect, ControlEffect::MuxBuddy(_)))
                .count(),
            32,
            "buddy event queue must drop oldest beyond cap=32"
        );
        state.dispatch_outbound(&rt, turn)?;

        let frames = state.transport.take_sent();
        let buddy_summaries: Vec<String> = frames
            .iter()
            .filter_map(|env| match env {
                Envelope::Notify { method, params, .. } if method == "events.emit" => params
                    .get("payload")
                    .and_then(|p| p.get("summary"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                _ => None,
            })
            .collect();
        assert_eq!(buddy_summaries.len(), 32);
        assert!(
            buddy_summaries[0].contains("ticket-05") && buddy_summaries[31].contains("ticket-36"),
            "buddy events must drop oldest 5 and retain newest 32 in order: first={:?}, last={:?}",
            buddy_summaries.first(),
            buddy_summaries.last()
        );
        let service_actions: Vec<(&str, &str)> = frames
            .iter()
            .filter_map(|env| match env {
                Envelope::Req { method, params, .. } if method == "service.call" => Some((
                    params.get("service_id").and_then(Value::as_str)?,
                    params.get("action").and_then(Value::as_str)?,
                )),
                _ => None,
            })
            .collect();
        assert!(service_actions.contains(&("updater", "check")));
        assert!(service_actions.contains(&("speak", "dictation_toggle")));
        assert!(service_actions.contains(&("ptyd", "session_rename")));
        assert!(service_actions.contains(&("ptyd", "session_set_cwd")));

        // 2. While a preset edit is in flight, `dispatch_outbound` holds `mux.default_session_preset`
        //    back (flushing other due config keys normally) and defers preset `CreateSession`;
        //    on `ResErr` for the edit, both roll back cleanly and report the preset error.
        state.inflight.insert(
            501,
            InflightEntry {
                kind: PendingMuxReq::PtyPresetSync { is_edit: true },
                method: "service.call".to_owned(),
                dst: "ptyd".to_owned(),
                sent_at_ms: 0,
                req_bytes: 32,
            },
        );
        let past_debounce = 5_000_u64;
        state.config_sync.first_dirty_at = Some(past_debounce);
        state.config_sync.last_dirty_at = Some(past_debounce);
        state
            .config_sync
            .pending_entries
            .insert("mux.default_session_preset".to_owned(), json!("custom-1"));
        state
            .config_sync
            .pending_entries
            .insert("display.fps_overlay".to_owned(), json!(true));
        let opt_sid = {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            ctrl.runtime_mut()
                .shell_mut()
                .left_rail_mut()
                .create_quick_session(None)
        };

        let mut turn2 = state.poll_session_turn(&rt)?;
        turn2
            .effects
            .control
            .push(ControlEffect::Pty(PtyShellAction::CreateSession {
                preset_id: Some("custom-1".to_owned()),
                session_id: opt_sid.clone(),
                title: "Custom".to_owned(),
                folder_id: None,
                cols: 80,
                rows: 24,
                cwd: None,
                host_id: None,
                transport: None,
                ssh_target: None,
                agent: None,
                program: None,
                args: Vec::new(),
            }));
        state.dispatch_outbound(&rt, turn2)?;
        match config_job_rx.try_recv()? {
            ConfigWriteJob::SetBatch(batch) => {
                assert!(
                    batch.iter().any(|(k, _)| k == "display.fps_overlay"),
                    "non-preset due config entry must flush through dispatch_outbound"
                );
                assert!(
                    !batch.iter().any(|(k, _)| k == "mux.default_session_preset"),
                    "dispatch_outbound must hold mux.default_session_preset while preset edit is in flight"
                );
            }
            ConfigWriteJob::UndoLast => return Err("expected SetBatch config job".into()),
        }
        assert!(state
            .config_sync
            .pending_entries
            .contains_key("mux.default_session_preset"));
        assert_eq!(state.preset_sync.deferred_creates.len(), 1);
        assert!(
            state.transport.take_sent().is_empty(),
            "deferred preset CreateSession must not be dispatched while preset edit is in flight"
        );

        let mut cursor = SyncCursor::new();
        let exit = state.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResErr {
                id: 501,
                error: owo_ctl::ErrorObject::new(ErrorCode::InvalidParams, "preset rejected"),
            },
        )?;
        assert!(exit.is_none());
        assert!(!state.inflight.is_in_flight(InflightSlotKey::PtyPresetSync));
        assert!(!state.inflight.is_preset_edit_in_flight());
        assert!(state.preset_sync.deferred_creates.is_empty());
        assert!(
            !state
                .config_sync
                .pending_entries
                .contains_key("mux.default_session_preset"),
            "failed preset edit must drop held mux.default_session_preset"
        );
        assert!(state.pty_refresh_queued);
        {
            let ctrl = rt.lock().map_err(|_| "lock")?;
            assert!(
                !ctrl
                    .runtime()
                    .shell()
                    .left_rail()
                    .sessions()
                    .iter()
                    .any(|s| s.id == opt_sid),
                "failed preset edit must roll back optimistic session from left rail"
            );
        }
        Ok(())
    }

    #[test]
    fn connected_session_handle_inbound_envelope_drains_scm_rights_on_mismatch_late_and_tile_switch(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::mux_control_session::{
            InflightEntry, MuxControlTransport as _, PendingMuxReq, UnixControlTransport,
        };
        use std::os::fd::AsFd;
        use std::os::unix::fs::PermissionsExt;

        let root = unique_test_dir_458("owo-532-inbound")?;
        std::fs::create_dir_all(&root)?;
        let _tmp_guard = TempDirGuard458(root.clone());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let rt = Arc::new(Mutex::new(MuxController::new(MuxRuntime::new_live(
            ManualClock::new(20_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(root.clone()),
        )?)));
        let (mux_stream, mut hub_stream) = UnixStream::pair()?;
        mux_stream.set_read_timeout(Some(Duration::from_secs(1)))?;
        mux_stream.set_write_timeout(Some(Duration::from_secs(1)))?;
        hub_stream.set_read_timeout(Some(Duration::from_secs(1)))?;
        hub_stream.set_write_timeout(Some(Duration::from_secs(1)))?;

        let (mut state, _cfg_rx) = MuxControlSession::new_for_test(
            UnixControlTransport::new(mux_stream, MAX_FRAME_BYTES),
            root.join("owod.sock"),
        );
        let mut cursor = SyncCursor::new();

        // 1. PtyStreamOpen receiving unexpected `transport == "shm"` drains the SCM_RIGHTS SHM FD,
        //    sends `stream.close(pty_attach_failed)`, and keeps socket framing synchronized.
        state.inflight.insert(
            201,
            InflightEntry {
                kind: PendingMuxReq::PtyStreamOpen {
                    ui_session_id: "s1".to_owned(),
                    pty_session_id: "s1".to_owned(),
                    framed: true,
                    is_contextual: false,
                },
                method: "stream.open".to_owned(),
                dst: "owod".to_owned(),
                sent_at_ms: 0,
                req_bytes: 32,
            },
        );
        let (_shm1, shm_fd1) = ShmRegion::create_unlinked(&root, 4_096)?;
        owo_ctl::send_stream_fd(
            hub_stream.as_raw_fd(),
            &77u32.to_be_bytes(),
            shm_fd1.as_fd(),
        )?;
        drop(shm_fd1);
        write_frame(
            &mut hub_stream,
            &Envelope::Ping { ts_ms: 4242 },
            MAX_FRAME_BYTES,
        )?;

        let pty_mismatch_res = json!({ "transport": "shm", "stream_id": 77 });
        let exit = state.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: 201,
                result: pty_mismatch_res.as_object().ok_or("obj")?.clone(),
            },
        )?;
        assert!(exit.is_none());
        let next_env = state.transport.recv_frame()?;
        assert!(matches!(next_env, Envelope::Ping { ts_ms: 4242 }));
        let _ = state.handle_inbound_envelope(&rt, &mut cursor, next_env)?;

        let sent = drain_envelopes_from_stream(&mut hub_stream)?;
        assert!(sent.iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == "stream.close"
                    && params.get("stream_id") == Some(&json!(77))
                    && params.get("reason") == Some(&json!("pty_attach_failed"))
        )));
        assert!(sent
            .iter()
            .any(|e| matches!(e, Envelope::Pong { ts_ms: 4242 })));

        // 1b. PtyStreamOpen with `stream_id == 0` (for both `shm` and `fd`) drains any FD,
        //     rejects attach, keeps framing in sync, and emits NO `stream.close(0)`.
        for (req_id, transport, ping_ts) in [(205u64, "shm", 8181u64), (206, "fd", 8282)] {
            state.inflight.insert(
                req_id,
                InflightEntry {
                    kind: PendingMuxReq::PtyStreamOpen {
                        ui_session_id: "s1".to_owned(),
                        pty_session_id: "s1".to_owned(),
                        framed: true,
                        is_contextual: false,
                    },
                    method: "stream.open".to_owned(),
                    dst: "owod".to_owned(),
                    sent_at_ms: 0,
                    req_bytes: 32,
                },
            );
            if transport == "shm" {
                let (_shm0, shm_fd0) = ShmRegion::create_unlinked(&root, 4_096)?;
                owo_ctl::send_stream_fd(
                    hub_stream.as_raw_fd(),
                    &0u32.to_be_bytes(),
                    shm_fd0.as_fd(),
                )?;
                drop(shm_fd0);
            } else {
                let (sock_a, _sock_b) = UnixStream::pair()?;
                let sock_fd0: OwnedFd = sock_a.into();
                owo_ctl::send_stream_fd(
                    hub_stream.as_raw_fd(),
                    &0u32.to_be_bytes(),
                    sock_fd0.as_fd(),
                )?;
                drop(sock_fd0);
            }
            write_frame(
                &mut hub_stream,
                &Envelope::Ping { ts_ms: ping_ts },
                MAX_FRAME_BYTES,
            )?;
            let zero_res = json!({ "transport": transport, "stream_id": 0 });
            let _ = state.handle_inbound_envelope(
                &rt,
                &mut cursor,
                Envelope::ResOk {
                    id: req_id,
                    result: zero_res.as_object().ok_or("obj")?.clone(),
                },
            )?;
            assert!(matches!(
                state.transport.recv_frame()?,
                Envelope::Ping { ts_ms } if ts_ms == ping_ts
            ));
            let sent_zero = drain_envelopes_from_stream(&mut hub_stream)?;
            assert!(
                !sent_zero.iter().any(|e| matches!(
                    e,
                    Envelope::Notify { method, .. } if method == "stream.close"
                )),
                "PtyStreamOpen stream_id==0 ({transport}) must never emit stream.close(0)"
            );
            assert!(
                !state.pty_stream_ids.values().any(|&sid| sid == 0),
                "stream_id==0 must never be stored in pty_stream_ids"
            );
        }

        // 2. Late/untracked stream.open ResOk drains socket FD, closes with `late_timeout`,
        //    and preserves subsequent frame sync.
        let (pair_a, _pair_b) = UnixStream::pair()?;
        let sock_fd: OwnedFd = pair_a.into();
        owo_ctl::send_stream_fd(
            hub_stream.as_raw_fd(),
            &88u32.to_be_bytes(),
            sock_fd.as_fd(),
        )?;
        drop(sock_fd);
        write_frame(
            &mut hub_stream,
            &Envelope::Ping { ts_ms: 5353 },
            MAX_FRAME_BYTES,
        )?;

        let late_res = json!({ "transport": "fd", "stream_id": 88 });
        let _ = state.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: 9999,
                result: late_res.as_object().ok_or("obj")?.clone(),
            },
        )?;
        assert!(matches!(
            state.transport.recv_frame()?,
            Envelope::Ping { ts_ms: 5353 }
        ));
        let sent2 = drain_envelopes_from_stream(&mut hub_stream)?;
        assert!(sent2.iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == "stream.close"
                    && params.get("stream_id") == Some(&json!(88))
                    && params.get("reason") == Some(&json!("late_timeout"))
        )));

        // 3. StreamOpenPrintShm with unexpected `transport == "fd"` drains FD & closes stream,
        //    and valid SHM arriving after tile switch closes with `print_tile_changed`.
        state.print_online = true;
        state.inflight.insert(
            203,
            InflightEntry {
                kind: PendingMuxReq::StreamOpenPrintShm {
                    device_id: "dev-a".to_owned(),
                },
                method: "stream.open".to_owned(),
                dst: "owod".to_owned(),
                sent_at_ms: 0,
                req_bytes: 32,
            },
        );
        let (pair_c, _pair_d) = UnixStream::pair()?;
        let sock_fd2: OwnedFd = pair_c.into();
        owo_ctl::send_stream_fd(
            hub_stream.as_raw_fd(),
            &91u32.to_be_bytes(),
            sock_fd2.as_fd(),
        )?;
        drop(sock_fd2);
        write_frame(
            &mut hub_stream,
            &Envelope::Ping { ts_ms: 6464 },
            MAX_FRAME_BYTES,
        )?;
        let print_mismatch = json!({ "transport": "fd", "stream_id": 91 });
        let _ = state.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: 203,
                result: print_mismatch.as_object().ok_or("obj")?.clone(),
            },
        )?;
        assert!(matches!(
            state.transport.recv_frame()?,
            Envelope::Ping { ts_ms: 6464 }
        ));

        state.inflight.insert(
            204,
            InflightEntry {
                kind: PendingMuxReq::StreamOpenPrintShm {
                    device_id: "dev-switched-away".to_owned(),
                },
                method: "stream.open".to_owned(),
                dst: "owod".to_owned(),
                sent_at_ms: 0,
                req_bytes: 32,
            },
        );
        let (_shm2, shm_fd2) = ShmRegion::create_unlinked(&root, 4_096)?;
        owo_ctl::send_stream_fd(
            hub_stream.as_raw_fd(),
            &92u32.to_be_bytes(),
            shm_fd2.as_fd(),
        )?;
        drop(shm_fd2);
        write_frame(
            &mut hub_stream,
            &Envelope::Ping { ts_ms: 7575 },
            MAX_FRAME_BYTES,
        )?;
        let print_ok = json!({ "transport": "shm", "stream_id": 92, "fd_kind": "shm" });
        let _ = state.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: 204,
                result: print_ok.as_object().ok_or("obj")?.clone(),
            },
        )?;
        assert!(matches!(
            state.transport.recv_frame()?,
            Envelope::Ping { ts_ms: 7575 }
        ));
        let sent3 = drain_envelopes_from_stream(&mut hub_stream)?;
        assert!(sent3.iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == "stream.close"
                    && params.get("stream_id") == Some(&json!(91))
                    && params.get("reason") == Some(&json!("print_shm_attach_failed"))
        )));
        assert!(sent3.iter().any(|e| matches!(
            e,
            Envelope::Notify { method, params, .. }
                if method == "stream.close"
                    && params.get("stream_id") == Some(&json!(92))
                    && params.get("reason") == Some(&json!("print_tile_changed"))
        )));

        // 4. `hub.draining` notify surfaces `ConnectedMuxExit::HubDraining`.
        let draining = json!({ "reconnect_after_ms": 1250 });
        let exit = state.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::Notify {
                method: "hub.draining".to_owned(),
                params: draining.as_object().ok_or("obj")?.clone(),
                seq: None,
                ts_ms: None,
            },
        )?;
        assert!(matches!(
            exit,
            Some(ConnectedMuxExit::HubDraining {
                reconnect_after_ms: 1250
            })
        ));
        Ok(())
    }

    #[test]
    fn connected_session_shutdown_flush_closes_all_streams_and_drains_final_pty_actions(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::mux_control_session::FakeControlTransport;
        let rt = Arc::new(Mutex::new(MuxController::new(MuxRuntime::new_live(
            ManualClock::new(30_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(PathBuf::from("/tmp/owo-532-shutdown")),
        )?)));
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            guard.print_shm_closes.push((33, "prior_close"));
            guard
                .workspace_mut()
                .probed_set_cwds_mut()
                .insert("s1".to_owned(), "/tmp/final-cwd".to_owned());
        }
        let (mut state, _cfg_rx) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            PathBuf::from("/tmp/owo-532-nonexistent-shutdown.sock"),
        );
        state.shm_stream_id = Some(11);
        state.pty_stream_ids.insert("s1".to_owned(), 22);

        state.shutdown_flush(&rt);
        assert!(state.shm_stream_id.is_none());
        assert!(state.pty_stream_ids.is_empty());

        let frames = state.transport.take_sent();
        for sid in [11u64, 33, 22] {
            assert!(
                frames.iter().any(|e| matches!(
                    e,
                    Envelope::Notify { method, params, .. }
                        if method == "stream.close"
                            && params.get("stream_id") == Some(&json!(sid))
                            && params.get("reason") == Some(&json!("mux_shutdown"))
                )),
                "shutdown_flush must emit stream.close(mux_shutdown) for stream_id={sid}"
            );
        }
        assert!(frames.iter().any(|e| matches!(
            e,
            Envelope::Req { method, params, .. }
                if method == "service.call"
                    && params.get("service_id") == Some(&json!("ptyd"))
                    && params.get("action") == Some(&json!("session_set_cwd"))
        )));
        Ok(())
    }

    #[test]
    fn connected_session_security_halted_fails_closed_on_symlink_and_unauthorized_handshake(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let root = unique_test_dir_458("owo-532-sec")?;
        std::fs::create_dir_all(&root)?;
        let _tmp_guard = TempDirGuard458(root.clone());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;

        // 1. Symlinked socket path fails closed immediately with RunnerExit::SecurityHalted
        //    and HubConnectionState::SecurityHalted.
        let symlink_sock = root.join("symlink-owod.sock");
        std::os::unix::fs::symlink(root.join("target.sock"), &symlink_sock)?;
        let rt1 = Arc::new(Mutex::new(MuxController::new(MuxRuntime::new_live(
            ManualClock::new(40_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(root.clone()),
        )?)));
        let shutdown1 = Arc::new(AtomicBool::new(false));
        let exit1 = run_owod_mux_reconnecting_loop(&symlink_sock, Arc::clone(&rt1), shutdown1);
        assert_eq!(exit1, RunnerExit::SecurityHalted);
        assert_eq!(
            rt1.lock().map_err(|_| "lock")?.runtime().hub_connection_state,
            HubConnectionState::SecurityHalted
        );

        // 2. Unauthorized error during `MuxControlSession::handshake_unix` propagates as a
        //    security error and fails closed with SecurityHalted.
        let sock_path = root.join("auth-fail-owod.sock");
        let listener = UnixListener::bind(&sock_path)?;
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;
        let server = thread::spawn(move || -> Result<(), CtlError> {
            let (mut conn, _) = listener
                .accept()
                .map_err(|err| CtlError::io("accept", err))?;
            conn.set_read_timeout(Some(Duration::from_secs(2)))
                .map_err(|err| CtlError::io("set_read_timeout", err))?;
            if let Envelope::Req { id, .. } = owo_ctl::read_frame(&mut conn, MAX_FRAME_BYTES)? {
                let hello_res = owo_ctl::HelloResult {
                    protocol: PROTOCOL_NAME.to_owned(),
                    negotiated_protocol_version: PROTOCOL_VERSION,
                    server_protocol_version: PROTOCOL_VERSION,
                    server_min_protocol_version: MIN_PROTOCOL_VERSION,
                    protocol_compat: None,
                    daemon_version: "2.0.0-test".to_owned(),
                    session_id: "ses_0123456789abcdef0123456789abcdef".to_owned(),
                    max_frame_bytes: MAX_FRAME_BYTES as u32,
                    ping_interval_ms: 15_000,
                    idle_timeout_ms: 60_000,
                    capabilities: vec!["commands".into(), "state".into(), "events".into()],
                    snapshot: owo_ctl::HelloSnapshot::default(),
                    features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
                    client_id: None,
                    hub_epoch: Some(1),
                };
                let map = match serde_json::to_value(&hello_res) {
                    Ok(Value::Object(m)) => m,
                    _ => Map::new(),
                };
                write_frame(
                    &mut conn,
                    &Envelope::ResOk { id, result: map },
                    MAX_FRAME_BYTES,
                )?;
            }
            if let Envelope::Req { id, .. } = owo_ctl::read_frame(&mut conn, MAX_FRAME_BYTES)? {
                write_frame(
                    &mut conn,
                    &Envelope::ResErr {
                        id,
                        error: owo_ctl::ErrorObject::new(
                            ErrorCode::Unauthorized,
                            "host security policy denied mux",
                        ),
                    },
                    MAX_FRAME_BYTES,
                )?;
            }
            Ok(())
        });

        let rt2 = Arc::new(Mutex::new(MuxController::new(MuxRuntime::new_live(
            ManualClock::new(41_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(root),
        )?)));
        let shutdown2 = Arc::new(AtomicBool::new(false));
        let exit2 = run_owod_mux_reconnecting_loop(&sock_path, Arc::clone(&rt2), shutdown2);
        server
            .join()
            .map_err(|_| "mock hub server thread panicked")??;
        assert_eq!(exit2, RunnerExit::SecurityHalted);
        assert_eq!(
            rt2.lock().map_err(|_| "lock")?.runtime().hub_connection_state,
            HubConnectionState::SecurityHalted
        );
        Ok(())
    }

    #[test]
    fn cmd_r_unlocks_permission_unapproved_documents_scope_while_background_ticks_never_probe(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("owo-572-cmdr-tcc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fake_home = root.join("home");
        let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
        std::fs::create_dir_all(docs_repo.join(".git"))?;

        let probe_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probe_mode = Arc::new(std::sync::atomic::AtomicU8::new(0)); // 0=Ok, 1=EPERM
        let calls_ref = Arc::clone(&probe_calls);
        let mode_ref = Arc::clone(&probe_mode);

        let rt = Arc::new(Mutex::new(MuxController::new(MuxRuntime::new_live(
            ManualClock::new(20_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(docs_repo.clone()),
        )?)));
        let stable_dr_payload = json!({
            "items": [
                {
                    "bundle_id": "dev.owo.mux",
                    "id": "code_signing",
                    "status": "granted",
                    "dr_stable": true
                }
            ]
        });
        let unstable_dr_payload = json!({
            "items": [
                {
                    "bundle_id": "dev.owo.mux",
                    "id": "code_signing",
                    "status": "unknown",
                    "dr_stable": false
                }
            ]
        });
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            guard.set_tcc_home_override(Some(fake_home.clone()));
            guard.apply_auth_permissions_payload(
                stable_dr_payload.as_object().ok_or("stable payload")?,
            );
            guard.set_mux_tcc_probe_override(Vec::new());
            guard.set_tcc_folder_probe(Arc::new(move |_path| {
                calls_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if mode_ref.load(std::sync::atomic::Ordering::SeqCst) == 1 {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "Operation not permitted",
                    ))
                } else {
                    Ok(())
                }
            }));
        }

        use crate::mux_control_session::FakeControlTransport;
        let (mut state, _cfg_rx) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            root.join("nonexistent.sock"),
        );
        state.auth_online = true;
        state.mux_perms_bootstrapped = true;
        state.last_health_at = Some(10_000);
        state.last_auth_at = Some(10_000);
        state.ptyd_seen = true;
        state.pty_list_checked = true;
        state.bootstrapped_initial_pty = true;
        state.agents_loaded = true;
        state.box_status_checked = true;
        state.preset_sync.loaded = true;

        // 1. Background tick while PermissionUnapproved must NEVER call read_dir probe or emit workspace RPCs.
        let bg_turn = state.poll_session_turn(&rt)?;
        state.dispatch_outbound(&rt, bg_turn)?;
        let bg_frames = state.transport.take_sent();
        assert_eq!(
            probe_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "background ticks must never probe TCC folders"
        );
        assert!(
            !bg_frames.iter().any(|env| matches!(
                env,
                Envelope::Req { method, params, .. }
                    if method == "service.call"
                        && params.get("service_id").and_then(Value::as_str) == Some("auth")
                        && matches!(
                            params.get("action").and_then(Value::as_str),
                            Some("perm_report" | "workspace_status" | "workspace_refresh")
                        )
            )),
            "background ticks on PermissionUnapproved must not send perm_report or workspace RPCs"
        );

        // 2. Explicit Cmd+R when probe returns Ok(()) unlocks Documents, reports granted, and dispatches workspace_refresh.
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            ctrl.runtime_mut()
                .handle_shell_refresh_request(RefreshRequest::LiveRefresh);
        }
        let cmdr_turn = state.poll_session_turn(&rt)?;
        state.dispatch_outbound(&rt, cmdr_turn)?;
        let cmdr_frames = state.transport.take_sent();
        assert_eq!(
            probe_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "explicit Cmd+R must perform exactly one user-initiated folder probe"
        );
        let auth_calls: Vec<(&str, &Map<String, Value>)> = cmdr_frames
            .iter()
            .filter_map(|env| match env {
                Envelope::Req { method, params, .. }
                    if method == "service.call"
                        && params.get("service_id").and_then(Value::as_str) == Some("auth") =>
                {
                    Some((params.get("action").and_then(Value::as_str)?, params))
                }
                _ => None,
            })
            .collect();
        let perm_idx = auth_calls
            .iter()
            .position(|(action, params)| {
                *action == "perm_report"
                    && params
                        .get("arguments")
                        .and_then(|a| a.get("permissions"))
                        .and_then(Value::as_array)
                        .is_some_and(|entries| {
                            entries.iter().any(|e| {
                                e.get("permission").and_then(Value::as_str)
                                    == Some("documents_folder")
                                    && e.get("status").and_then(Value::as_str) == Some("granted")
                            })
                        })
            })
            .ok_or("expected auth.perm_report(documents_folder=granted) on Cmd+R unlock")?;
        let refresh_idx = auth_calls
            .iter()
            .position(|(action, _)| *action == "workspace_refresh")
            .ok_or("expected auth.workspace_refresh immediately after Cmd+R unlock")?;
        assert!(
            perm_idx < refresh_idx,
            "auth.perm_report must be dispatched before auth.workspace_refresh"
        );
        assert!(
            rt.lock()
                .map_err(|_| "lock")?
                .runtime()
                .tcc_gate()
                .check_path(&docs_repo)
                .is_allowed(),
            "local TccScopeGate must be synced to Allowed after granted Cmd+R probe"
        );

        // 3. Explicit Cmd+R when probe returns EPERM reports denied, latches EpermLatched, and sends 0 workspace_refresh.
        probe_mode.store(1, std::sync::atomic::Ordering::SeqCst);
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            *guard.workspace_mut().tcc_gate_mut() = TccScopeGate::with_home(Some(fake_home.clone()));
            guard.apply_auth_permissions_payload(
                stable_dr_payload.as_object().ok_or("stable payload")?,
            );
            guard.handle_shell_refresh_request(RefreshRequest::LiveRefresh);
        }
        let _ = state.inflight.clear();
        let denied_turn = state.poll_session_turn(&rt)?;
        state.dispatch_outbound(&rt, denied_turn)?;
        let denied_frames = state.transport.take_sent();
        assert_eq!(probe_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let reported_denied = denied_frames.iter().any(|env| match env {
            Envelope::Req { method, params, .. }
                if method == "service.call"
                    && params.get("service_id").and_then(Value::as_str) == Some("auth")
                    && params.get("action").and_then(Value::as_str) == Some("perm_report") =>
            {
                params
                    .get("arguments")
                    .and_then(|a| a.get("permissions"))
                    .and_then(Value::as_array)
                    .is_some_and(|entries| {
                        entries.iter().any(|e| {
                            e.get("permission").and_then(Value::as_str) == Some("documents_folder")
                                && e.get("status").and_then(Value::as_str) == Some("denied")
                        })
                    })
            }
            _ => false,
        });
        assert!(reported_denied, "EPERM on Cmd+R must report denied");
        assert!(
            !denied_frames.iter().any(|env| matches!(
                env,
                Envelope::Req { method, params, .. }
                    if method == "service.call"
                        && params.get("action").and_then(Value::as_str) == Some("workspace_refresh")
            )),
            "EPERM on Cmd+R must NOT dispatch workspace_refresh"
        );
        assert_eq!(
            rt.lock()
                .map_err(|_| "lock")?
                .runtime()
                .tcc_gate()
                .check_path(&docs_repo),
            TccGateDecision::Paused {
                folder: TccProtectedFolder::Documents,
                reason: TccGateBlockReason::EpermLatched,
            }
        );

        // 4. Explicit Cmd+R while EpermLatched or DrUnstable must perform 0 additional probes.
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            ctrl.runtime_mut()
                .handle_shell_refresh_request(RefreshRequest::LiveRefresh);
        }
        let latched_turn = state.poll_session_turn(&rt)?;
        state.dispatch_outbound(&rt, latched_turn)?;
        let _ = state.transport.take_sent();
        assert_eq!(
            probe_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "Cmd+R while EpermLatched must NOT re-probe"
        );
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            *guard.workspace_mut().tcc_gate_mut() = TccScopeGate::with_home(Some(fake_home));
            guard.apply_auth_permissions_payload(
                unstable_dr_payload.as_object().ok_or("unstable payload")?,
            );
            guard.handle_shell_refresh_request(RefreshRequest::LiveRefresh);
        }
        let dr_turn = state.poll_session_turn(&rt)?;
        state.dispatch_outbound(&rt, dr_turn)?;
        let _ = state.transport.take_sent();
        assert_eq!(
            probe_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "Cmd+R while DrUnstable must NOT probe"
        );

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn external_app_and_non_git_empty_states_and_local_ticket_auto_prime(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root =
            std::env::temp_dir().join(format!("owo-572-empty-states-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let plain_dir = root.join("plain-parent");
        let git_repo = root.join("real-repo");
        let local_tickets_dir = root.join("local-only-proj");
        std::fs::create_dir_all(&plain_dir)?;
        std::fs::create_dir_all(git_repo.join(".git"))?;
        std::fs::create_dir_all(local_tickets_dir.join("tickets"))?;
        std::fs::write(
            local_tickets_dir.join("tickets").join("001.md"),
            "# Local task\n",
        )?;

        // 1. Non-git directory without local tickets gets actionable empty-state message (not "Press ⌘R").
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(25_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(plain_dir.clone()),
        )?;
        let sid = rt.shell().left_rail().active_session_id().to_owned();
        let plain_str = plain_dir.to_string_lossy().into_owned();
        let unprimed = json!({
            "refreshing": false,
            "failed": false,
            "stale": true,
            "tickets": null
        });
        rt.apply_workspace_status(sid.clone(), &plain_str, unprimed.as_object());
        assert_eq!(
            rt.shell().right_panel().tickets_empty_reason.as_deref(),
            Some(NON_GIT_NO_TICKETS_MSG)
        );
        let empty_cached = json!({
            "refreshing": false,
            "failed": false,
            "stale": false,
            "updated_unix_ms": 25_000,
            "tickets": []
        });
        rt.apply_workspace_status(sid.clone(), &plain_str, empty_cached.as_object());
        assert_eq!(
            rt.shell().right_panel().tickets_empty_reason.as_deref(),
            Some(NON_GIT_NO_TICKETS_MSG)
        );

        // 2. Local-ticket non-git directory DOES auto-prime, while plain non-git dir does not.
        let unprimed_map: Map<String, Value> = serde_json::from_value(unprimed)?;
        assert!(auto_prime_candidate_key(
            &LiveMacOsHostProbe,
            &unprimed_map,
            &local_tickets_dir
        )
        .is_some());
        assert!(auto_prime_candidate_key(&LiveMacOsHostProbe, &unprimed_map, &plain_dir).is_none());

        // 3. ExternalApp with no prior valid PTY workspace CWD shows "Select a repo shell to view tickets."
        //    and skips workspace polling.
        rt.shell_mut().left_rail_mut().upsert_surface_tile(
            crate::surface_registry::external_tile_from_rail_args(
                "osrs:main",
                "osrs",
                "OSRS",
                "RuneLite",
                "running",
            ),
        );
        assert!(rt.shell_mut().left_rail_mut().select_session("osrs:main"));
        assert!(rt.sync_active_session_scope());
        assert_eq!(rt.effective_tickets_cwd(), None);
        assert_eq!(
            rt.shell().right_panel().tickets_empty_reason.as_deref(),
            Some(EXTERNAL_APP_NO_REPO_TICKETS_MSG)
        );
        rt.handle_shell_refresh_request(RefreshRequest::LiveRefresh);
        assert!(
            rt.workspace_refresh.is_none(),
            "Cmd+R on ExternalApp without a repo CWD must not enqueue workspace_refresh"
        );
        assert_eq!(
            rt.shell().right_panel().tickets_empty_reason.as_deref(),
            Some(EXTERNAL_APP_NO_REPO_TICKETS_MSG)
        );

        assert!(rt.shell_mut().left_rail_mut().select_session(&sid));
        let repo_str = git_repo.to_string_lossy().into_owned();
        rt.shell_mut().apply_session_cwd(&sid, &repo_str);
        assert!(rt.sync_active_session_scope());
        let repo_resp = json!({
            "refreshing": false,
            "failed": false,
            "stale": false,
            "updated_unix_ms": 26_000,
            "tickets": [{"number": 572, "title": "Fix tickets UX"}]
        });
        rt.apply_workspace_status(sid.clone(), &repo_str, repo_resp.as_object());
        assert_eq!(rt.shell().right_panel().tickets.len(), 1);

        assert!(rt.shell_mut().left_rail_mut().select_session("osrs:main"));
        assert!(rt.sync_active_session_scope());
        assert_eq!(rt.effective_tickets_cwd(), None);
        assert_eq!(rt.shell().right_panel().tickets.len(), 1);
        assert_eq!(rt.shell().right_panel().tickets[0].id, "#572");
        assert_eq!(
            rt.shell().right_panel().tickets[0]
                .sessions
                .iter()
                .map(|s| s.session_id.as_str())
                .collect::<Vec<_>>(),
            vec![sid.as_str()]
        );

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn apply_auth_permissions_payload_unlock_enqueues_workspace_refresh_once(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = crate::host_probe::FakeHostProbe::new();
        let fake_home = PathBuf::from("/sim/home");
        let docs_repo = fake_home.join("Documents/repo");
        probe.add_dir(docs_repo.join(".git"));
        let mut rt = MuxRuntime::new_live_with_probe(
            ManualClock::new(10_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(docs_repo.clone()),
            Arc::new(probe),
        )?;
        rt.set_tcc_home_override(Some(fake_home));
        rt.workspace_refresh = None;
        rt.refresh_request = None;

        let granted = json!({
            "items": [
                { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "granted", "dr_stable": true },
                { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "granted", "dr_stable": true }
            ]
        });
        rt.apply_auth_permissions_payload(granted.as_object().ok_or("obj")?);
        assert!(
            rt.shell().right_panel().tcc_card().is_none(),
            "TCC card must clear once Documents transitions Paused -> Allowed"
        );
        assert_eq!(
            rt.workspace_refresh.as_ref().map(|(_, cwd)| cwd.as_str()),
            Some("/sim/home/Documents/repo"),
            "#597 regression: apply_auth_permissions_payload must preserve newly_unlocked_folders and enqueue workspace_refresh"
        );
        Ok(())
    }

    #[test]
    fn ticket_684_cross_session_visibility_non_context_chat_artifacts_isolation_and_tcc_coexistence(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = crate::host_probe::FakeHostProbe::new();
        let fake_home = PathBuf::from("/sim/home");
        let repo_a = PathBuf::from("/sim/work/alpha-repo");
        let repo_b = PathBuf::from("/sim/work/beta-repo");
        let plain_dir = PathBuf::from("/sim/work/plain-scratch");
        let docs_repo = fake_home.join("Documents/locked-repo");
        probe.set_env("HOME", &fake_home);
        probe.add_dir(repo_a.join(".git"));
        probe.add_dir(repo_b.join(".git"));
        probe.add_dir(&plain_dir);
        probe.add_dir(docs_repo.join(".git"));

        let mut rt = MuxRuntime::new_live_with_probe(
            ManualClock::new(30_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(repo_a.clone()),
            Arc::new(probe),
        )?;
        rt.set_tcc_home_override(Some(fake_home));

        let ptyd_list = json!({
            "sessions": [
                { "session_id": "sess-alpha", "title": "alpha-shell", "cwd": repo_a.to_string_lossy(), "live": true },
                { "session_id": "sess-beta", "title": "beta-shell", "cwd": repo_b.to_string_lossy(), "live": true },
                { "session_id": "sess-plain", "title": "scratch", "cwd": plain_dir.to_string_lossy(), "live": true },
                { "session_id": "sess-docs", "title": "docs-locked", "cwd": docs_repo.to_string_lossy(), "live": true }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd_list.as_object().ok_or("ptyd")?));
        rt.shell_mut().left_rail_mut().upsert_surface_tile(
            crate::surface_registry::external_tile_from_rail_args(
                "osrs:main",
                "osrs",
                "OSRS",
                "RuneLite",
                "running",
            ),
        );
        rt.apply_state_delta(
            Some("print"),
            "print.status",
            false,
            json!({
                "device_id": "h2c",
                "device_name": "Bambu H2C",
                "state": "printing"
            })
            .as_object(),
        );

        rt.apply_live_data_update(LiveDataUpdate::SessionArtifacts {
            session_id: "sess-alpha".into(),
            cwd: repo_a.clone(),
            files: vec![ArtifactEntry {
                title: "alpha-only.md".into(),
                kind: "Plan".into(),
                updated_label: "now".into(),
                preview: String::new(),
                path: Some(repo_a.join("artifacts/alpha-only.md")),
                remote_ref: None,
            }],
        });
        rt.apply_workspace_status(
            "sess-alpha".into(),
            &repo_a.to_string_lossy(),
            json!({
                "refreshing": false,
                "failed": false,
                "stale": false,
                "updated_unix_ms": 31_000,
                "tickets": [{ "number": 10, "title": "Alpha task", "repo": "OwO-Workshop/alpha-repo" }]
            })
            .as_object(),
        );
        rt.apply_workspace_status(
            "sess-beta".into(),
            &repo_b.to_string_lossy(),
            json!({
                "refreshing": false,
                "failed": false,
                "stale": false,
                "updated_unix_ms": 32_000,
                "tickets": [{ "number": 20, "title": "Beta task", "repo": "OwO-Workshop/beta-repo" }]
            })
            .as_object(),
        );
        rt.apply_workspace_status(
            "sess-plain".into(),
            &plain_dir.to_string_lossy(),
            json!({
                "refreshing": false,
                "failed": false,
                "stale": true,
                "tickets": null
            })
            .as_object(),
        );

        for sid in ["sess-alpha", "sess-plain", "osrs:main"] {
            assert!(rt.shell_mut().select_session(sid));
            let _ = rt.sync_active_session_scope();
            assert!(rt.shell().right_panel().ctx_agent.is_none());
            assert_eq!(rt.shell().right_panel().tickets.len(), 2, "on {sid}");
            assert_eq!(
                rt.shell().right_panel().active_workspace_label.as_deref(),
                Some("2 repos"),
                "on {sid}"
            );
            if sid == "sess-alpha" {
                assert_eq!(rt.shell().right_panel().artifacts.len(), 1);
            } else {
                assert!(
                    rt.shell().right_panel().artifacts.is_empty(),
                    "artifacts must never bleed onto {sid}"
                );
            }
        }

        assert!(rt.shell_mut().select_session("print:h2c"));
        let _ = rt.sync_active_session_scope();
        assert!(rt.shell().right_panel().ctx_agent.is_some());

        assert!(rt.shell_mut().select_session("sess-docs"));
        let _ = rt.sync_active_session_scope();
        assert!(rt.shell().right_panel().ctx_agent.is_none());
        assert_eq!(rt.shell().right_panel().tickets.len(), 2);
        assert!(rt.shell().right_panel().tcc_card().is_some());
        assert!(rt.shell().right_panel().artifacts.is_empty());

        let shrunk = json!({
            "sessions": [
                { "session_id": "sess-alpha", "title": "alpha-shell", "cwd": repo_a.to_string_lossy(), "live": true }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(shrunk.as_object().ok_or("shrunk")?));
        assert_eq!(rt.shell().right_panel().tickets.len(), 1);
        assert_eq!(rt.shell().right_panel().tickets[0].id, "#10");
        assert_eq!(
            rt.shell().right_panel().active_workspace_label.as_deref(),
            Some("alpha-repo")
        );

        let mut demo_rt = MuxRuntime::new(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::default(),
        )?;
        demo_rt.apply_live_data_update(LiveDataUpdate::GithubIssues {
            cwd: PathBuf::from("."),
            refresh: IssuesRefresh {
                tickets: vec![TicketEntry {
                    id: "#155".into(),
                    title: "Polish".into(),
                    status: "open".into(),
                    repo: "OwO-Workshop/owo-core-v2".into(),
                    body: "Body".into(),
                    labels: Vec::new(),
                    url: None,
                    ..TicketEntry::default()
                }],
                empty_message: String::new(),
            },
            updated_unix_ms: 5_000_000,
        });
        assert_eq!(
            demo_rt.shell().right_panel().tickets_updated_unix_ms,
            Some(5_000_000)
        );
        assert_eq!(demo_rt.shell().right_panel().tickets.len(), 1);
        Ok(())
    }

    #[test]
    fn pty_session_list_recovery_does_not_overwrite_armed_workspace_baseline(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::mux_control_session::{FakeControlTransport, InflightEntry, PendingMuxReq};
        let rt = Arc::new(Mutex::new(MuxController::new(MuxRuntime::new_live_with_probe(
            ManualClock::new(10_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(PathBuf::from("/sim/ws")),
            Arc::new(crate::host_probe::FakeHostProbe::new()),
        )?)));
        let (mut state, _cfg_rx) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            PathBuf::from("/tmp/owo-ws-recovery-nonexistent.sock"),
        );
        state.ptyd_seen = true;
        state.pty_list_checked = true;
        state.bootstrapped_initial_pty = true;

        // Arm initial display + workspace baselines as after startup hydration.
        let active_id = {
            let ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime();
            state
                .config_sync
                .arm_display_baseline(guard.persisted_display_state());
            state
                .config_sync
                .arm_workspace_baseline(guard.persisted_workspace_state());
            guard.shell().left_rail().active_session_id().to_owned()
        };

        // Transient PTY attach failure resets `pty_list_checked` while user edits workspace.
        state.pty_list_checked = false;
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            guard.shell_mut().right_panel_mut().is_open = false;
            guard
                .shell_mut()
                .right_panel_mut()
                .set_tab(crate::right_panel::RightPanelTab::Speak);
        }

        // Recovery PtySessionList reply arrives: must NOT re-arm baseline and swallow the edit.
        state.inflight.insert(
            77,
            InflightEntry {
                kind: PendingMuxReq::PtySessionList {
                    requested_active: active_id.clone(),
                },
                method: "service.call".into(),
                dst: "ptyd".into(),
                sent_at_ms: 10_000,
                req_bytes: 0,
            },
        );
        let list_result = json!({
            "sessions": [{
                "live": true,
                "link_state": "connected",
                "session": {
                    "session_id": active_id,
                    "title": "zsh",
                    "host_id": "local",
                    "cwd": "/sim/ws"
                }
            }]
        });
        let mut cursor = SyncCursor::new();
        let _ = state.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: 77,
                result: list_result
                    .as_object()
                    .cloned()
                    .ok_or("sessions obj")?,
            },
        )?;
        assert!(state.pty_list_checked);

        // Next observe must detect the pending workspace edit and queue `mux.workspace`.
        let (disp, ws) = {
            let ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime();
            (
                guard.persisted_display_state(),
                guard.persisted_workspace_state(),
            )
        };
        state.config_sync.observe(disp, Some(ws), 10_200);
        let persisted = state
            .config_sync
            .pending_entries
            .get("mux.workspace")
            .ok_or("recovery PtySessionList must not swallow unpersisted workspace edits")?;
        assert_eq!(persisted["right_panel_open"], json!(false));
        assert_eq!(persisted["right_panel_tab"], json!("speak"));
        Ok(())
    }

    #[test]
    fn ticket_683_contextual_bridge_preserves_live_pty_skips_list_churn_and_protects_resize(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::mux_control_session::{FakeControlTransport, InflightEntry, PendingMuxReq};
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let rt = Arc::new(Mutex::new(MuxController::new(MuxRuntime::new_live_with_probe(
            ManualClock::new(20_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(PathBuf::from("/sim/ws")),
            Arc::new(crate::host_probe::FakeHostProbe::new()),
        )?)));
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let pool = crate::pty_pool::PtyWorkerPool::new(
            2,
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }),
        )?;

        let (mut state, _cfg_rx) = MuxControlSession::new_for_test(
            FakeControlTransport::new(),
            PathBuf::from("/tmp/owo-683-bridge-nonexistent.sock"),
        );
        state.ptyd_seen = true;
        state.pty_list_checked = true;
        state.bootstrapped_initial_pty = true;

        let (_primary_peer, mut ctx_peer) = {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            guard.shell_mut().set_pty_worker_pool(Arc::clone(&pool));
            let list_map = json!({
                "sessions": [{
                    "live": true,
                    "link_state": "connected",
                    "session": {
                        "session_id": "primary-1",
                        "title": "zsh",
                        "host_id": "local",
                        "cwd": "/sim/ws"
                    }
                }]
            });
            let _ = guard.apply_live_ptyd_sessions_inner(
                list_map.as_object().ok_or("list obj")?,
                true,
            );
            let (p_client, p_peer) = UnixStream::pair()?;
            let _ = guard.attach_live_pty_for_session_with_replay(
                "primary-1",
                "primary-1".into(),
                p_client,
                Vec::new(),
            )?;
            assert_eq!(guard.live_pty_session_id.as_deref(), Some("primary-1"));

            let pv_payload = json!({
                "device_id": "h2c",
                "device_name": "Bambu H2C",
                "state": "printing",
                "stage": "Printing",
                "progress_pct": 42
            });
            let pv = crate::print_view::PrintViewState::from_state_payload(
                pv_payload.as_object().ok_or("pv obj")?,
            )
            .ok_or("valid pv")?;
            guard.shell_mut().surfaces_mut().insert_print_view(pv);
            guard.shell_mut().left_rail_mut().upsert_surface_tile(
                crate::surface_registry::print_tile_from_rail_args(
                    "print:h2c",
                    "Bambu H2C",
                    "printing",
                ),
            );
            assert!(guard.shell_mut().select_session("print:h2c"));
            guard.shell_mut().bind_contextual_pty_session(
                "print:h2c",
                "ctx-print-h2c",
                Some("CODEX · LOW"),
            );
            let (c_client, c_peer) = UnixStream::pair()?;
            guard
                .shell_mut()
                .session_ledger_mut()
                .seed_cwd("ctx-print-h2c", "/sim/ws");
            let attached = guard.attach_live_pty_for_session_with_replay(
                "ctx-print-h2c",
                "ctx-print-h2c".into(),
                c_client,
                Vec::new(),
            )?;
            assert!(attached);

            assert_eq!(
                guard.live_pty_session_id.as_deref(),
                Some("primary-1"),
                "contextual PTY attach must never overwrite live_pty_session_id"
            );
            assert_eq!(
                guard
                    .pty_id_by_session
                    .get("ctx-print-h2c")
                    .map(String::as_str),
                Some("ctx-print-h2c")
            );
            (p_peer, c_peer)
        };

        state.inflight.insert(
            101,
            InflightEntry {
                kind: PendingMuxReq::PtySessionList {
                    requested_active: "print:h2c".into(),
                },
                method: "service.call".into(),
                dst: "ptyd".into(),
                sent_at_ms: 20_100,
                req_bytes: 0,
            },
        );
        let mut cursor = SyncCursor::new();
        let primary_list = json!({
            "sessions": [{
                "live": true,
                "link_state": "connected",
                "session": {
                    "session_id": "primary-1",
                    "title": "zsh",
                    "host_id": "local",
                    "cwd": "/sim/ws"
                }
            }]
        });
        let _ = state.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: 101,
                result: primary_list.as_object().cloned().ok_or("primary list")?,
            },
        )?;
        {
            let ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime();
            assert!(
                guard
                    .shell()
                    .terminal_for_session("ctx-print-h2c")
                    .is_some_and(|t| t.is_attached()),
                "PtySessionList must not evict attached contextual PTY"
            );
            assert_eq!(
                guard
                    .pty_id_by_session
                    .get("ctx-print-h2c")
                    .map(String::as_str),
                Some("ctx-print-h2c"),
                "PtySessionList must retain contextual entry in pty_id_by_session"
            );
            assert!(
                guard.session_activity.contains_key("ctx-print-h2c"),
                "PtySessionList must retain contextual entry in session_activity"
            );
            assert!(
                guard.shell().session_ledger().is_tracked("ctx-print-h2c"),
                "PtySessionList must retain contextual entry in session_ledger"
            );
        }

        state.inflight.insert(
            102,
            InflightEntry {
                kind: PendingMuxReq::PtyContextualList,
                method: "service.call".into(),
                dst: "ptyd".into(),
                sent_at_ms: 20_200,
                req_bytes: 0,
            },
        );
        state.inflight.insert(
            199,
            InflightEntry {
                kind: PendingMuxReq::PtyStreamOpen {
                    ui_session_id: "ctx-buddy-inflight".into(),
                    pty_session_id: "ctx-buddy-inflight".into(),
                    framed: true,
                    is_contextual: true,
                },
                method: "stream.open".into(),
                dst: "ptyd".into(),
                sent_at_ms: 20_190,
                req_bytes: 0,
            },
        );
        let ctx_list = json!({
            "sessions": [
                {
                    "live": true,
                    "session": {
                        "session_id": "ctx-print-h2c",
                        "context_key": "print:h2c",
                        "context_agent": "codex",
                        "context_effort": "low",
                        "session_role": "contextual"
                    }
                },
                {
                    "live": false,
                    "session": {
                        "session_id": "ctx-dead",
                        "context_key": "print:dead",
                        "session_role": "contextual"
                    }
                },
                {
                    "live": true,
                    "session": {
                        "session_id": "ctx-buddy-inflight",
                        "context_key": "buddy:workspace",
                        "session_role": "contextual"
                    }
                }
            ]
        });
        let pending_before = state.inflight.len();
        let _ = state.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: 102,
                result: ctx_list.as_object().cloned().ok_or("ctx list")?,
            },
        )?;
        assert_eq!(
            state.inflight.len(),
            pending_before.saturating_sub(1),
            "PtyContextualList must skip already-attached, dead, and in-flight stream.open sessions"
        );
        {
            let ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime();
            assert_eq!(
                guard
                    .shell()
                    .right_panel()
                    .ctx_agent
                    .as_ref()
                    .map(|a| a.agent_pill.as_str()),
                Some("CODEX · LOW"),
                "PtyContextualList must preserve resolved agent_pill"
            );
            assert!(
                guard
                    .shell()
                    .contextual_session_id_for_key("print:dead")
                    .is_none(),
                "PtyContextualList must ignore live: false sessions"
            );
        }
        state.inflight.remove(199);

        ctx_peer.write_all(b"\x1b[>2uBRIDGE_CTX_OK\r\n")?;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut active_bytes = 0usize;
        while std::time::Instant::now() < deadline {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            let (bg_bytes, _) = guard.shell_mut().sync_background_pooled_sessions();
            assert_eq!(
                bg_bytes, 0,
                "sync_background_pooled_sessions must skip visible contextual PTY"
            );
            let res = guard.poll_terminal_result()?;
            active_bytes += res.active_bytes;
            if active_bytes > 0 {
                break;
            }
            drop(ctrl);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(active_bytes > 0);
        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            let guard = ctrl.runtime_mut();
            guard.shell_mut().right_panel_mut().ctx_agent_focused = true;
            assert!(guard.shell().any_pty_input_active());
            assert!(guard.shell().any_pty_report_event_types());
        }

        // Drive both ResizeSession actions through `poll_session_turn` -> `dispatch_outbound`
        // so `snapshot_outbound_turn` itself derives `non_pty_session_ids`,
        // `contextual_session_ids`, and `stale_pty_streams` (without hand-coding context sets).
        state.agents_loaded = true;
        state.box_status_checked = true;
        state.preset_sync.loaded = true;
        state.last_health_at = Some(20_000);
        state.pty_stream_ids.insert("ctx-print-h2c".into(), 77);
        let _ = state.transport.take_sent();
        {
            let ctrl = rt.lock().map_err(|_| "lock")?;
            let mut outbox = ctrl.runtime().lock_outbox();
            outbox.pty_actions.clear();
            outbox.pty_actions.push(PtyShellAction::ResizeSession {
                session_id: "print:h2c".into(),
                cols: 120,
                rows: 40,
            });
            outbox.pty_actions.push(PtyShellAction::ResizeSession {
                session_id: "ctx-print-h2c".into(),
                cols: 62,
                rows: 28,
            });
        }
        let turn = state.poll_session_turn(&rt)?;
        assert!(
            turn.non_pty_session_ids.contains("print:h2c"),
            "snapshot_outbound_turn must identify print:h2c as non-PTY"
        );
        assert!(
            turn.contextual_session_ids.contains("ctx-print-h2c"),
            "snapshot_outbound_turn must identify ctx-print-h2c as a contextual PTY"
        );
        assert!(
            turn.stale_pty_streams.is_empty(),
            "attached contextual PTY stream must NOT be flagged stale in stale_pty_streams"
        );
        state.dispatch_outbound(&rt, turn)?;
        assert_eq!(
            state.pty_stream_ids.get("ctx-print-h2c"),
            Some(&77),
            "attached contextual PTY stream_id must remain tracked across outbound turns"
        );
        let sent_resize_frames = state.transport.take_sent();
        let resize_targets: Vec<String> = sent_resize_frames
            .iter()
            .filter_map(|env| match env {
                Envelope::Req { method, params, .. }
                    if method == "service.call"
                        && params.get("service_id") == Some(&json!("ptyd"))
                        && params.get("action") == Some(&json!("session_resize")) =>
                {
                    params
                        .get("arguments")
                        .and_then(|a| a.get("session_id"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            resize_targets,
            vec!["ctx-print-h2c".to_owned()],
            "ResizeSession for print:* must never fall back to primary-1, while mapped contextual PTY emits exactly one resize"
        );
        assert!(
            !sent_resize_frames.iter().any(|env| matches!(
                env,
                Envelope::Notify { method, .. } if method == "stream.close"
            )),
            "dispatch_outbound must not emit stream.close for a live attached contextual PTY"
        );

        {
            let mut ctrl = rt.lock().map_err(|_| "lock")?;
            assert!(ctrl.runtime_mut().shell_mut().select_session("primary-1"));
        }
        state.inflight.insert(
            103,
            InflightEntry {
                kind: PendingMuxReq::PtyContextualPromote {
                    session_id: "ctx-print-h2c".into(),
                },
                method: "service.call".into(),
                dst: "ptyd".into(),
                sent_at_ms: 20_300,
                req_bytes: 0,
            },
        );
        let _ = state.handle_inbound_envelope(
            &rt,
            &mut cursor,
            Envelope::ResOk {
                id: 103,
                result: Map::new(),
            },
        )?;
        {
            let ctrl = rt.lock().map_err(|_| "lock")?;
            assert!(
                ctrl.runtime()
                    .shell()
                    .contextual_session_id_for_key("print:h2c")
                    .is_none(),
                "PtyContextualPromote must clear the promoted session's own key even when another surface is active"
            );
        }
        Ok(())
    }

    #[test]
    fn ticket_684_step4_review_invariants_zero_bleed_zero_idle_fs_and_rollover_repaint(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = crate::host_probe::FakeHostProbe::new();
        let fake_home = PathBuf::from("/sim/home");
        let plain_dir = PathBuf::from("/sim/work/plain");
        let docs_repo = fake_home.join("Documents/locked-repo");
        let git_repo = PathBuf::from("/sim/work/git-repo");
        probe.set_env("HOME", &fake_home);
        probe.set_unix_now_ms(1_750_000_000_000);
        probe.add_dir(&plain_dir);
        probe.add_dir(docs_repo.join(".git"));
        probe.add_dir(git_repo.join(".git"));

        let mut rt = MuxRuntime::new_live_with_probe(
            ManualClock::new(40_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(plain_dir.clone()),
            Arc::new(probe.clone()),
        )?;
        rt.set_tcc_home_override(Some(fake_home));

        let ptyd_list = json!({
            "sessions": [
                { "session_id": "sess-plain", "title": "plain", "cwd": plain_dir.to_string_lossy(), "live": true },
                { "session_id": "sess-docs", "title": "docs", "cwd": docs_repo.to_string_lossy(), "live": true }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd_list.as_object().ok_or("ptyd")?));
        assert!(rt.shell().right_panel().tcc_card().is_none());
        assert!(rt.shell().right_panel().tickets_tcc_card().is_some());
        rt.handle_shell_refresh_request(RefreshRequest::LiveRefresh);
        assert_eq!(
            rt.workspace_refresh.as_ref().map(|(s, _)| s.as_str()),
            Some("sess-docs"),
            "⌘R on plain session with TCC-paused sibling must target sibling for unlock"
        );
        assert!(rt.workspace_refresh_all);

        let _ = rt.poll_live_data();
        let plain_probes_before = probe.path_probe_count(&plain_dir);
        let docs_probes_before = probe.path_probe_count(&docs_repo);
        for _ in 0..10 {
            let _ = rt.poll_live_data();
        }
        assert_eq!(
            probe.path_probe_count(&plain_dir),
            plain_probes_before,
            "steady-state poll_live_data with 0 tickets must perform zero FS probes"
        );
        assert_eq!(probe.path_probe_count(&docs_repo), docs_probes_before);

        let ptyd_plain_only = json!({
            "sessions": [
                { "session_id": "sess-plain", "title": "plain", "cwd": plain_dir.to_string_lossy(), "live": true }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd_plain_only.as_object().ok_or("ptyd")?));
        assert!(rt.shell().right_panel().tickets_tcc_card().is_none());
        assert_ne!(
            rt.shell().right_panel().tickets_empty_reason.as_deref(),
            Some("Refreshing issues…")
        );

        let ptyd_git = json!({
            "sessions": [
                { "session_id": "sess-git", "title": "git", "cwd": git_repo.to_string_lossy(), "live": true }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd_git.as_object().ok_or("ptyd")?));
        rt.apply_live_data_update(LiveDataUpdate::SessionArtifacts {
            session_id: "sess-git".into(),
            cwd: git_repo.clone(),
            files: vec![ArtifactEntry {
                title: "git-only.md".into(),
                kind: "Plan".into(),
                updated_label: "now".into(),
                preview: String::new(),
                path: Some(git_repo.join("artifacts/git-only.md")),
                remote_ref: None,
            }],
        });
        rt.apply_workspace_status(
            "sess-git".into(),
            &git_repo.to_string_lossy(),
            json!({
                "refreshing": false,
                "failed": false,
                "stale": false,
                "updated_unix_ms": 1_750_000_000_000_u64,
                "tickets": [
                    { "number": 1, "title": "One", "repo": "OwO-Workshop/git-repo" },
                    { "number": 2, "title": "Two", "repo": "OwO-Workshop/git-repo" }
                ]
            })
            .as_object(),
        );
        rt.shell_mut().left_rail_mut().upsert_surface_tile(
            crate::surface_registry::external_tile_from_rail_args(
                "osrs:main",
                "osrs",
                "OSRS",
                "RuneLite",
                "running",
            ),
        );
        assert!(rt.shell_mut().select_session("osrs:main"));
        let _ = rt.sync_active_session_scope();
        assert_eq!(rt.effective_tickets_cwd(), None);
        assert!(rt.shell().right_panel().artifacts.is_empty());
        assert_eq!(rt.shell().right_panel().tickets.len(), 2);
        for t in &rt.shell().right_panel().tickets {
            assert_eq!(
                t.sessions
                    .iter()
                    .map(|s| s.session_id.as_str())
                    .collect::<Vec<_>>(),
                vec!["sess-git"]
            );
        }

        rt.shell_mut().right_panel_mut().is_open = true;
        rt.shell_mut().right_panel_mut().active_tab = crate::right_panel::RightPanelTab::Tickets;
        rt.shell_mut().right_panel_mut().now_unix_ms_override = Some(1_750_000_005_000);
        let _ = rt.poll_live_data();
        assert!(!rt.poll_live_data(), "steady state within same minute must return false");
        rt.shell_mut().right_panel_mut().now_unix_ms_override = Some(1_750_000_125_000);
        assert!(
            rt.poll_live_data(),
            "poll_live_data must return true when Updated Xm ago rolls over"
        );

        rt.shell_mut().right_panel_mut().toggle_ticket_expanded(1);
        rt.shell_mut().right_panel_mut().focused_item_idx = Some(2);
        rt.apply_workspace_status(
            "sess-git".into(),
            &git_repo.to_string_lossy(),
            json!({
                "refreshing": false,
                "failed": false,
                "stale": false,
                "updated_unix_ms": 1_750_000_130_000_u64,
                "tickets": [
                    { "number": 1, "title": "One", "repo": "OwO-Workshop/git-repo" }
                ]
            })
            .as_object(),
        );
        assert_eq!(rt.shell().right_panel().focused_item_idx, Some(0));
        assert!(rt.shell().right_panel().expanded_tickets.is_empty());

        let ptyd_empty = json!({ "sessions": [] });
        let _ = rt.apply_live_ptyd_sessions(ptyd_empty.as_object().ok_or("ptyd")?);
        let _ = rt.sync_active_session_scope();
        assert!(rt.shell().right_panel().tickets.is_empty());
        assert_eq!(
            rt.shell().right_panel().tickets_empty_reason.as_deref(),
            Some(EXTERNAL_APP_NO_REPO_TICKETS_MSG)
        );
        Ok(())
    }

    #[test]
    fn ticket_684_eperm_evicts_stale_root_tickets_and_recovers_after_eperm_clears(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = crate::host_probe::FakeHostProbe::new();
        let ws0 = PathBuf::from("/sim/work/alpha");
        let ws1 = PathBuf::from("/sim/home/Documents/protected");
        let ws2 = PathBuf::from("/sim/work/beta");
        probe.add_dir(&ws0);
        probe.add_dir(&ws1);
        probe.add_dir(&ws2);
        probe.set_unix_now_ms(1_750_000_000_000);

        let mut rt = MuxRuntime::new_live_with_probe(
            ManualClock::new(50_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(ws0.clone()),
            Arc::new(probe.clone()),
        )?;
        let ptyd = json!({
            "sessions": [
                { "session_id": "sess-0", "title": "alpha", "cwd": ws0.to_string_lossy(), "live": true },
                { "session_id": "sess-1", "title": "docs", "cwd": ws1.to_string_lossy(), "live": true },
                { "session_id": "sess-2", "title": "beta", "cwd": ws2.to_string_lossy(), "live": true }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd.as_object().ok_or("ptyd")?));

        let deliver = |rt: &mut MuxRuntime<_, _, _>, sid: &str, cwd: &Path, id: &str| {
            rt.apply_live_data_update(LiveDataUpdate::SessionGithubIssues {
                session_id: sid.to_owned(),
                cwd: cwd.to_path_buf(),
                refresh: IssuesRefresh {
                    tickets: vec![TicketEntry {
                        id: id.to_owned(),
                        repo: format!("org/{sid}"),
                        title: format!("Ticket {id}"),
                        status: "open".into(),
                        ..TicketEntry::default()
                    }],
                    empty_message: String::new(),
                },
                updated_unix_ms: 50_000,
            });
        };

        deliver(&mut rt, "sess-0", &ws0, "#00");
        deliver(&mut rt, "sess-1", &ws1, "#10");
        deliver(&mut rt, "sess-2", &ws2, "#20");
        let ids: Vec<&str> = rt.shell().right_panel().tickets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["#00", "#10", "#20"]);

        probe.set_path_error(&ws1, Some(io::ErrorKind::PermissionDenied));
        deliver(&mut rt, "sess-1", &ws1, "#11");
        let ids_blocked: Vec<&str> = rt.shell().right_panel().tickets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids_blocked, vec!["#00", "#20"]);

        probe.set_path_error(&ws1, None);
        deliver(&mut rt, "sess-1", &ws1, "#12");
        let ids_recovered: Vec<&str> = rt.shell().right_panel().tickets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids_recovered, vec!["#00", "#12", "#20"]);
        assert_eq!(
            rt.shell().right_panel().tickets[1]
                .sessions
                .iter()
                .map(|s| (s.session_id.as_str(), s.is_active))
                .collect::<Vec<_>>(),
            vec![("sess-1", false)]
        );
        Ok(())
    }

    #[test]
    fn ticket_684_steady_state_workspace_status_and_poll_preserve_active_tcc_card_for_audit_cta(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = crate::host_probe::FakeHostProbe::new();
        let plain = PathBuf::from("/sim/work/plain-audit");
        probe.add_dir(&plain);
        probe.set_unix_now_ms(1_750_000_000_000);

        let mut rt = MuxRuntime::new_live_with_probe(
            ManualClock::new(30_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(plain.clone()),
            Arc::new(probe),
        )?;
        let sid = rt.shell().left_rail().active_session_id().to_owned();
        let unstable = json!({
            "items": [
                { "bundle_id": "dev.owo.mux", "id": "code_signing", "status": "denied", "dr_stable": false }
            ]
        });
        rt.apply_auth_permissions_payload(unstable.as_object().ok_or("obj")?);

        rt.shell_mut().right_panel_mut().is_open = true;
        rt.shell_mut().right_panel_mut().active_tab = crate::right_panel::RightPanelTab::Tickets;
        let _ = rt.shell_mut().right_panel_mut().apply_workspace_projection(
            WorkspacePanelProjection::tcc_cards(
                ActiveTccCardUpdate::Replace(Some(RightPanelTccCard {
                    folder: TccProtectedFolder::Documents,
                    reason: TccGateBlockReason::DrUnstable,
                    unstable_bundles: vec!["OwO Mux".to_owned()],
                })),
                None,
            ),
            PanelProjectionScope::TccCardsOnly,
        );

        rt.apply_workspace_status(
            sid,
            &plain.to_string_lossy(),
            json!({
                "refreshing": false,
                "failed": false,
                "stale": true,
                "tickets": null
            })
            .as_object(),
        );
        let _ = rt.poll_live_data();
        assert!(
            rt.shell().right_panel().tcc_card().is_some(),
            "steady-state workspace_status/poll must not wipe active tcc_card"
        );

        let click_audit = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![owo_ctl::InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("right_tickets_empty_audit".into()),
                meta: false,
            }],
            extra: Map::new(),
        };
        let outcome = rt.inject(&click_audit)?;
        assert!(
            outcome
                .dispatched
                .iter()
                .any(|d| d.hit_target_id.as_deref() == Some("right_tickets_empty_audit")),
            "right_tickets_empty_audit must remain clickable in layout_rects: {:?}",
            outcome.dispatched
        );
        Ok(())
    }

    #[test]
    fn ticket_692_demo_mode_cmd_r_and_artifact_updates_preserve_seeded_tickets(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut demo_rt = MuxRuntime::new(
            ManualClock::new(1_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::default(),
        )?;
        let seeded_ticket_ids: Vec<String> = demo_rt
            .shell()
            .right_panel()
            .tickets
            .iter()
            .map(|t| t.id.clone())
            .collect();
        assert!(
            !seeded_ticket_ids.is_empty(),
            "demo runtime must start with seeded tickets"
        );

        demo_rt.handle_shell_refresh_request(RefreshRequest::LiveRefresh);
        assert_eq!(
            demo_rt
                .shell()
                .right_panel()
                .tickets
                .iter()
                .map(|t| t.id.clone())
                .collect::<Vec<_>>(),
            seeded_ticket_ids,
            "Cmd+R in demo mode must not wipe seeded demo tickets"
        );

        demo_rt.apply_live_data_update(LiveDataUpdate::WorkspaceFiles {
            cwd: PathBuf::from("."),
            files: vec![ArtifactEntry {
                title: "demo-file.md".into(),
                kind: "Plan".into(),
                updated_label: "now".into(),
                preview: "hello".into(),
                path: Some(PathBuf::from("/tmp/demo-file.md")),
                remote_ref: None,
            }],
        });
        assert_eq!(demo_rt.shell().right_panel().artifacts.len(), 1);
        assert_eq!(demo_rt.shell().right_panel().artifacts[0].title, "demo-file.md");
        assert_eq!(
            demo_rt
                .shell()
                .right_panel()
                .tickets
                .iter()
                .map(|t| t.id.clone())
                .collect::<Vec<_>>(),
            seeded_ticket_ids,
            "artifact updates in demo mode must not wipe seeded demo tickets"
        );

        let active_sid = demo_rt.shell().left_rail().active_session_id().to_owned();
        demo_rt.apply_live_data_update(LiveDataUpdate::SessionArtifacts {
            session_id: active_sid,
            cwd: PathBuf::from("."),
            files: vec![ArtifactEntry {
                title: "session-demo.md".into(),
                kind: "Spec".into(),
                updated_label: "now".into(),
                preview: "body".into(),
                path: Some(PathBuf::from("/tmp/session-demo.md")),
                remote_ref: None,
            }],
        });
        assert_eq!(
            demo_rt.shell().right_panel().artifacts[0].title,
            "session-demo.md"
        );
        assert_eq!(
            demo_rt
                .shell()
                .right_panel()
                .tickets
                .iter()
                .map(|t| t.id.clone())
                .collect::<Vec<_>>(),
            seeded_ticket_ids,
            "session artifact updates in demo mode must preserve seeded demo tickets"
        );

        demo_rt.apply_live_data_update(LiveDataUpdate::GithubIssues {
            cwd: PathBuf::from("."),
            refresh: IssuesRefresh {
                tickets: vec![TicketEntry {
                    id: "#692".into(),
                    title: "Deepen WorkspaceDataEngine".into(),
                    status: "open".into(),
                    repo: "OwO-Workshop/owo-core".into(),
                    ..TicketEntry::default()
                }],
                empty_message: String::new(),
            },
            updated_unix_ms: 2_000,
        });
        assert_eq!(demo_rt.shell().right_panel().tickets.len(), 1);
        assert_eq!(demo_rt.shell().right_panel().tickets[0].id, "#692");
        assert_eq!(
            demo_rt.shell().right_panel().artifacts[0].title,
            "session-demo.md",
            "ticket updates in demo mode must preserve existing artifacts"
        );
        Ok(())
    }

    #[test]
    fn ticket_692_steady_state_non_pty_session_with_plain_cwd_performs_zero_fs_probes(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let probe = crate::host_probe::FakeHostProbe::new();
        let repo_dir = PathBuf::from("/sim/work/repo");
        let plain_dir = PathBuf::from("/sim/work/plain-surface");
        probe.add_dir(repo_dir.join(".git"));
        probe.add_dir(&plain_dir);
        probe.set_unix_now_ms(1_750_000_000_000);

        let mut rt = MuxRuntime::new_live_with_probe(
            ManualClock::new(10_000),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(repo_dir.clone()),
            Arc::new(probe.clone()),
        )?;
        let ptyd = json!({
            "sessions": [
                { "session_id": "sess-repo", "title": "repo", "cwd": repo_dir.to_string_lossy(), "live": true }
            ]
        });
        assert!(rt.apply_live_ptyd_sessions(ptyd.as_object().ok_or("ptyd")?));
        let tile = crate::surface_registry::external_tile_from_rail_args(
            "osrs:main",
            "osrs",
            "OSRS",
            "RuneLite",
            "running",
        );
        let _ = rt.shell_mut().left_rail_mut().upsert_surface_tile(tile);
        rt.shell_mut()
            .apply_session_cwd("osrs:main", &plain_dir.to_string_lossy());
        assert_eq!(rt.shell().session_cwd("osrs:main"), Some(plain_dir.as_path()));
        assert!(rt.shell_mut().select_session("osrs:main"));

        let _ = rt.poll_live_data();
        // Force a cache invalidation (as triggered by Cmd+R) and verify that after a single
        // cache-populating tick, steady-state 120 Hz ticks perform strictly 0 FS probes.
        rt.workspace.trigger_refresh();
        let _ = rt.poll_live_data();

        let plain_before = probe.path_probe_count(&plain_dir);
        let repo_before = probe.path_probe_count(&repo_dir);
        for _ in 0..20 {
            let _ = rt.poll_live_data();
            let _ = rt.sync_active_session_scope();
        }
        assert_eq!(
            probe.path_probe_count(&plain_dir),
            plain_before,
            "steady-state non-PTY session with plain CWD must perform zero FS probes"
        );
        assert_eq!(
            probe.path_probe_count(&repo_dir),
            repo_before,
            "steady-state sibling repo must perform zero FS probes"
        );
        Ok(())
    }

    fn hold_close_print_batch(device_id: &str) -> owo_ctl::InjectBatchParams {
        owo_ctl::InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![owo_ctl::InjectEvent::PointerHold {
                x: 0.0,
                y: 0.0,
                duration_ms: crate::shell::HOLD_DELETE_DURATION_MS,
                button: Some("left".into()),
                target_id: Some(format!("session_close_print:{device_id}")),
            }],
            extra: Map::new(),
        }
    }

    #[test]
    fn ticket_708_closed_print_tile_stays_dismissed_across_state_deltas_and_reopens_explicitly(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let clock = ManualClock::new(2_000);
        let mut rt = MuxRuntime::new_live(
            clock.clone(),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            None,
        )?;
        let pty_id = rt.shell().left_rail().active_session_id().to_owned();
        let x1c = json!({
            "device_id": "x1c-lab",
            "device_name": "Bambu X1C",
            "state": "printing",
            "stage": "Printing",
            "progress_pct": 42
        });
        let a1 = json!({
            "device_id": "a1-mini",
            "device_name": "Bambu A1 Mini",
            "state": "idle",
            "stage": "Ready",
            "progress_pct": 0
        });
        rt.apply_state_delta(Some("print"), "print.status.x1c-lab", false, x1c.as_object());
        rt.apply_state_delta(Some("print"), "print.status.a1-mini", false, a1.as_object());
        assert!(rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == "print:x1c-lab"));
        assert!(rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == "print:a1-mini"));

        // Focus print:x1c-lab, render so hit rects exist, then hold-delete its close button.
        assert!(rt.shell_mut().select_session("print:x1c-lab"));
        assert!(
            rt.shell().right_panel().ctx_agent.is_some(),
            "active print tile must mount right_panel.ctx_agent"
        );
        let _ = rt.shell_mut().take_pty_actions();
        let _ = rt.shell_mut().build_scene(1_200, 800, 1.0, 2_100)?;
        let hold = hold_close_print_batch("x1c-lab");
        let _ = rt.shell_mut().inject_batch(&hold, &clock)?;
        assert_eq!(
            rt.shell()
                .right_panel()
                .ctx_agent
                .as_ref()
                .map(|a| a.device_id.as_str()),
            Some("a1-mini"),
            "closing active print:x1c-lab with sibling print:a1-mini next must hand ctx_agent to a1-mini"
        );
        assert!(
            !rt.shell()
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == "print:x1c-lab"),
            "closed print:x1c-lab tile must be removed from left_rail"
        );
        assert!(
            rt.shell()
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == "print:a1-mini"),
            "sibling print:a1-mini tile must stay on left_rail"
        );
        assert!(
            !rt.shell_mut().take_pty_actions().iter().any(|act| matches!(
                act,
                crate::shell::PtyShellAction::CloseSession { session_id }
                    if session_id == "print:x1c-lab"
            )),
            "closing a print tile must never queue PtyShellAction::CloseSession to owo-ptyd"
        );

        // Subsequent print state.delta updates print_views in the background without resurrecting tile.
        let x1c_next = json!({
            "device_id": "x1c-lab",
            "device_name": "Bambu X1C",
            "state": "printing",
            "stage": "Printing",
            "progress_pct": 77
        });
        let a1_next = json!({
            "device_id": "a1-mini",
            "device_name": "Bambu A1 Mini",
            "state": "heating",
            "stage": "Heating",
            "progress_pct": 5
        });
        rt.apply_state_delta(
            Some("print"),
            "print.status.x1c-lab",
            false,
            x1c_next.as_object(),
        );
        rt.apply_state_delta(
            Some("print"),
            "print.status.a1-mini",
            false,
            a1_next.as_object(),
        );
        assert!(
            !rt.shell()
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == "print:x1c-lab"),
            "periodic print state.delta must not resurrect dismissed print:x1c-lab tile"
        );
        assert_eq!(
            rt.shell()
                .surfaces()
                .print_view("x1c-lab")
                .and_then(|v| v.progress_pct),
            Some(77),
            "background print_views must keep updating for Cmd+P picker and Buddy context"
        );
        assert_eq!(
            rt.shell()
                .left_rail()
                .sessions()
                .iter()
                .find(|s| s.id == "print:a1-mini")
                .map(|s| s.workspace.as_str()),
            Some("heating"),
            "non-dismissed sibling printer must continue receiving tile updates"
        );

        // owo-printd disconnect (removed: true) followed by reconnect must preserve dismissal.
        rt.apply_state_delta(Some("print"), "print.status.x1c-lab", true, None);
        assert!(rt.shell().surfaces().print_view("x1c-lab").is_none());
        let x1c_reconnected = json!({
            "device_id": "x1c-lab",
            "device_name": "Bambu X1C",
            "state": "printing",
            "stage": "Printing",
            "progress_pct": 88
        });
        rt.apply_state_delta(
            Some("print"),
            "print.status.x1c-lab",
            false,
            x1c_reconnected.as_object(),
        );
        assert!(
            !rt.shell()
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == "print:x1c-lab"),
            "printd reconnect after removed:true must not resurrect dismissed print:x1c-lab"
        );
        assert_eq!(
            rt.shell()
                .surfaces()
                .print_view("x1c-lab")
                .and_then(|v| v.progress_pct),
            Some(88)
        );

        // Explicit Cmd+P picker selection reopens and focuses print:x1c-lab.
        let open_picker = owo_ctl::InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![owo_ctl::InjectEvent::KeyTap {
                key: "p".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            extra: Map::new(),
        };
        let open_res = rt.shell_mut().inject_batch(&open_picker, &clock)?;
        assert!(open_res.session_picker_open);
        let (_, picker_hits) = rt.shell_mut().build_scene(1_200, 800, 1.0, 3_000)?;
        assert!(
            picker_hits
                .iter()
                .any(|r| r.id == "session_picker_core_live-print-x1c-lab"),
            "dismissed live printer must remain selectable in Cmd+P picker"
        );
        let click_picker = owo_ctl::InjectBatchParams {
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
        };
        let click_res = rt.shell_mut().inject_batch(&click_picker, &clock)?;
        assert!(!click_res.session_picker_open);
        assert_eq!(
            rt.shell().left_rail().active_session_id(),
            "print:x1c-lab"
        );

        // Close again while non-active, then reopen via explicit select_session (mux.session_select).
        assert!(rt.shell_mut().select_session(&pty_id));
        let _ = rt.shell_mut().build_scene(1_200, 800, 1.0, 3_100)?;
        let _ = rt.shell_mut().inject_batch(&hold, &clock)?;
        assert!(!rt
            .shell()
            .left_rail()
            .sessions()
            .iter()
            .any(|s| s.id == "print:x1c-lab"));
        assert!(
            rt.shell_mut().select_session("print:x1c-lab"),
            "explicit select_session(print:<device_id>) must reopen a dismissed live printer"
        );
        assert_eq!(
            rt.shell().left_rail().active_session_id(),
            "print:x1c-lab"
        );

        // Unknown print device still fails closed.
        assert!(
            !rt.shell_mut().select_session("print:missing"),
            "unknown print:<missing> must fail closed"
        );
        Ok(())
    }

    #[test]
    fn ticket_708_config_sync_persists_print_dismissal_and_survives_unrelated_config_changed_and_offline_reconnect(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let clock = ManualClock::new(5_000);
        let mut rt = MuxRuntime::new_live(
            clock.clone(),
            crate::raster::SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            None,
        )?;
        let x1c = json!({
            "device_id": "x1c-lab",
            "device_name": "Bambu X1C",
            "state": "printing"
        });
        rt.apply_state_delta(Some("print"), "print.status.x1c-lab", false, x1c.as_object());

        let mut sync = ConfigSyncState::new();
        sync.arm_display_baseline(rt.persisted_display_state());
        sync.arm_workspace_baseline(rt.persisted_workspace_state());

        // 1. Hold-close print:x1c-lab -> ConfigSyncState::observe queues mux.workspace with dismissed_print_devices.
        let _ = rt.shell_mut().build_scene(1_200, 800, 1.0, 5_100)?;
        let hold = hold_close_print_batch("x1c-lab");
        let _ = rt.shell_mut().inject_batch(&hold, &clock)?;
        let gen1 = rt.print_dismissal_gen();
        let pre_edit_ws_val = serde_json::to_value(
            sync.last_workspace
                .as_ref()
                .ok_or("baseline workspace")?,
        )?;
        sync.observe(
            rt.persisted_display_state(),
            Some(rt.persisted_workspace_state()),
            5_200,
        );
        sync.note_pending_print_dismissal_gen(gen1);
        let queued = sync
            .pending_entries
            .get("mux.workspace")
            .ok_or("closing print tile must queue mux.workspace persistence")?;
        assert_eq!(queued["dismissed_print_devices"], json!(["x1c-lab"]));

        // 2. In-flight config.set + concurrent unrelated config.changed (CONFLICT race):
        //    even after take_entries_now drains pending_entries into in_flight_keys,
        //    preserve_unconflicted_pending shields mux.workspace and CONFLICT retries it.
        let in_flight_batch = sync
            .take_entries_now(5_400, false)
            .ok_or("expected in-flight batch")?;
        assert!(sync.pending_entries.is_empty());
        let mut remote_cfg = Map::new();
        remote_cfg.insert("display.biome".into(), json!("deep-ocean"));
        remote_cfg.insert("mux.workspace".into(), pre_edit_ws_val.clone());
        let (live, apply_res) = rt.apply_config_get_snapshot(&remote_cfg, Some(9), false, &sync);
        apply_res?;
        assert!(
            !live.contains_key("mux.workspace"),
            "preserve_unconflicted_pending must shield in-flight unconflicted mux.workspace edit"
        );
        sync.on_remote_config_applied(
            &live,
            rt.persisted_display_state(),
            rt.persisted_workspace_state(),
        );
        // Simulate expected_rev CONFLICT on the in-flight batch -> must re-queue for immediate retry.
        sync.on_async_flush_result(
            Err((in_flight_batch, "expected_rev conflict".into())),
            5_450,
            true,
        );
        assert_eq!(
            sync.pending_entries
                .get("mux.workspace")
                .and_then(|v| v.get("dismissed_print_devices")),
            Some(&json!(["x1c-lab"])),
            "CONFLICT during concurrent unrelated config.changed must re-queue mux.workspace"
        );

        // 3. Seeded reconnect write + diverged legacy remote JSON + unrelated config.changed:
        //    reconcile_unsynced_workspace_after_remote_apply keeps mux.workspace queued.
        let legacy_remote_ws = json!({
            "version": 1,
            "active_session_id": "old-boot-session",
            "right_panel_open": true,
            "right_panel_tab": "tickets"
        });
        let stale_ws: PersistedMuxWorkspace = serde_json::from_value(legacy_remote_ws.clone())?;
        rt.shell_mut().apply_persisted_workspace(stale_ws);
        assert!(rt.shell().surfaces().is_print_device_dismissed("x1c-lab"));
        assert!(rt.has_unsynced_print_dismissals());
        let mut reconnect_sync = ConfigSyncState::new();
        reconnect_sync.arm_display_baseline(rt.persisted_display_state());
        reconnect_sync.arm_workspace_baseline_and_seed(
            rt.persisted_workspace_state(),
            rt.has_unsynced_print_dismissals(),
            Some(&legacy_remote_ws),
            rt.print_dismissal_gen(),
            6_000,
        );
        let mut diverged_cfg = Map::new();
        diverged_cfg.insert("display.audio".into(), json!(true));
        diverged_cfg.insert(
            "mux.workspace".into(),
            json!({
                "version": 1,
                "active_session_id": "another-boot-session",
                "right_panel_open": false,
                "right_panel_tab": "tickets"
            }),
        );
        let (live2, res2) =
            rt.apply_config_get_snapshot(&diverged_cfg, Some(10), false, &reconnect_sync);
        res2?;
        let local_ws2 = rt.persisted_workspace_state();
        reconnect_sync.on_remote_config_applied(
            &live2,
            rt.persisted_display_state(),
            local_ws2.clone(),
        );
        if rt.has_unsynced_print_dismissals() {
            reconnect_sync.reconcile_unsynced_workspace_after_remote_apply(
                diverged_cfg.get("mux.workspace"),
                &local_ws2,
                rt.print_dismissal_gen(),
                6_050,
            );
        }
        assert_eq!(
            reconnect_sync
                .pending_entries
                .get("mux.workspace")
                .and_then(|v| v.get("dismissed_print_devices")),
            Some(&json!(["x1c-lab"])),
            "diverged remote config.changed must never silently drop seeded print dismissal"
        );

        // 4. Ack on config.set Ok clears local overrides -> subsequent remote reopen / config.undo
        //    takes full effect instead of being permanently overridden.
        let _ = reconnect_sync.take_entries_now(6_100, false);
        reconnect_sync.on_async_flush_result(Ok(()), 6_120, false);
        let acked = reconnect_sync
            .take_acked_print_dismissal_gen()
            .ok_or("SetBatch(Ok) must yield acked print dismissal generation")?;
        rt.ack_print_dismissal_overrides(acked);
        assert!(
            !rt.has_unsynced_print_dismissals(),
            "acking matching generation must clear local override journal"
        );
        // Remote config.changed clears dismissed_print_devices -> local shell adopts it cleanly.
        let mut remote_clear = Map::new();
        remote_clear.insert("mux.workspace".into(), pre_edit_ws_val);
        let (_live3, res3) =
            rt.apply_config_get_snapshot(&remote_clear, Some(11), false, &reconnect_sync);
        res3?;
        assert!(
            !rt.shell().surfaces().is_print_device_dismissed("x1c-lab"),
            "after config.set ack, remote mux.workspace clearing dismissal must take effect"
        );

        // Re-dismiss, then simulate config.undo (reset_omitted = true) -> clears dismissal.
        rt.apply_state_delta(Some("print"), "print.status.x1c-lab", false, x1c.as_object());
        let _ = rt.shell_mut().build_scene(1_200, 800, 1.0, 6_200)?;
        let _ = rt.shell_mut().inject_batch(&hold, &clock)?;
        assert!(rt.shell().surfaces().is_print_device_dismissed("x1c-lab"));
        let (_live_undo, res_undo) =
            rt.apply_config_get_snapshot(&remote_clear, Some(12), true, &reconnect_sync);
        res_undo?;
        assert!(
            !rt.shell().surfaces().is_print_device_dismissed("x1c-lab"),
            "config.undo (reset_omitted=true) must revert local dismissal cleanly"
        );

        // 5. Re-dismiss, then explicit mux.session_select RPC via handle_mux_service_call reopens
        //    dismissed printer, bumps selection_revision, and queues mux.workspace clearing dismissal.
        rt.apply_state_delta(Some("print"), "print.status.x1c-lab", false, x1c.as_object());
        let _ = rt.shell_mut().build_scene(1_200, 800, 1.0, 6_300)?;
        let _ = rt.shell_mut().inject_batch(&hold, &clock)?;
        reconnect_sync.arm_workspace_baseline(rt.persisted_workspace_state());
        let ctrl_arc = Arc::new(Mutex::new(MuxController::new(rt)));
        let sel_args = json!({ "session_id": "print:x1c-lab" });
        let reply = handle_mux_service_call(
            &ctrl_arc,
            "session_select",
            sel_args.as_object(),
            None,
        )
        .map_err(|(code, msg)| format!("{code:?}: {msg}"))?;
        assert_eq!(reply.get("active_session_id"), Some(&json!("print:x1c-lab")));
        let bad_args = json!({ "session_id": "print:missing" });
        let bad = handle_mux_service_call(&ctrl_arc, "session_select", bad_args.as_object(), None);
        assert!(
            matches!(bad, Err((ErrorCode::InvalidParams, _))),
            "unknown print:<missing> must fail closed with InvalidParams"
        );
        let (disp_after, ws_after, rev_after) = {
            let guard = ctrl_arc.lock().map_err(|_| "lock")?;
            let r = guard.runtime();
            assert!(!r.shell().surfaces().is_print_device_dismissed("x1c-lab"));
            (
                r.persisted_display_state(),
                r.persisted_workspace_state(),
                r.selection_revision,
            )
        };
        assert_eq!(rev_after, 1);
        assert!(ws_after.dismissed_print_devices.is_empty());
        reconnect_sync.observe(disp_after, Some(ws_after), 6_400);
        let reopen_queued = reconnect_sync
            .pending_entries
            .get("mux.workspace")
            .ok_or("reopening dismissed printer must queue mux.workspace persistence")?;
        assert!(
            reopen_queued.get("dismissed_print_devices").is_none(),
            "reopening dismissed printer must clear dismissed_print_devices in persisted mux.workspace"
        );
        Ok(())
    }
}
