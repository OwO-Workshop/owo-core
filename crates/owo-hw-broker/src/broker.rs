//! Buddy-blind, biome-blind `HwBroker` state machine and live `owod.sock` service
//! runner (`service_id = "hw"`, `CHARTER.md` §§6, 9).
//!
//! Enforces Infinite-Loop Guardrail #1 structurally: `hw.draw` is strictly one-way output and
//! never emits `hw.input.*` events.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::{
    drain_wake_fd, parse_hub_draining_reconnect_ms, write_frame, AbilityManifest, BackoffConfig,
    CaptureRequest, CaptureResult, ClientIdentity, Clock, CommandSpec, CtlClient, CtlError,
    DrawCmd, Envelope, ErrorCode, EventEmitParams, EventReactor, EventSpec, FdPoller,
    FdPollerWaker, HelloParams, InjectBatchParams, InjectEvent, PeerAuthPolicy, PeerRole,
    PollEvent, PollInterest, ProductDaemonRunner, RegisterParams, RiskTier, RunnerExit,
    ServiceCallParams, SessionExit, StatePublishParams, SummaryState, SurfaceSpec, UptimeClock,
    WakePipe, FEATURE_RPC_CANCEL, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
    PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::cobs::{
    encode_asset_upload_packets, encode_audio_set_mute_cobs, encode_audio_stop_cobs,
    encode_draw_batch_cobs, AssetUploadOutcome, PsramAssetCache, TonePacket,
    DEFAULT_PSRAM_BUDGET_BYTES, DEFAULT_TONE_DUTY, DEFAULT_TONE_VOLUME,
};
use crate::error::HwError;
use crate::framebuffer::{resolve_owo_home, Rgb565Framebuffer, DISPLAY_HEIGHT, DISPLAY_WIDTH};
use crate::lease::{
    DisplayActiveState, LeaseAcquireParams, LeaseOwnerIdentity, LeaseTransition, SurfaceLease,
    SurfaceLeaseStack,
};
use crate::sim_window::{render_standby_hud_rgba, SimWindowBridge, SimWindowLayout};
use crate::usb::{
    AlwaysGrantedPermissionBackend, HidOpenError, LedCommand, LedMode, LedSlotState, PadActor,
    PadKey, PadKeyEvent, PadTransport, PermissionBackend, PermissionStatus, RealUsbPadTransport,
    RealUsbTerminalTransport, SystemPermissionBackend, TerminalActor, TerminalSubmitOutcome,
    TerminalTransport, VirtualPadTransport, VirtualTerminalTransport,
    INPUT_MONITORING_PERMISSION_ID, INPUT_MONITORING_SETTINGS_URL, PAD_LED_COUNT, PAD_LED_MASK_ALL,
    USB_SETTLE_DELAY_MS, USB_VID_OWO_PAD, USB_VID_OWO_TERMINAL,
};

/// Registered service identifier on `owod`.
pub const HW_SERVICE_ID: &str = "hw";

/// Retained `StateTable` key published by `owo-hw-broker`.
pub const STATE_KEY_DISPLAY_ACTIVE: &str = "hw.display_active";

/// Retained `StateTable` key publishing unified macOS TCC permission state (`hw:permissions`).
pub const STATE_KEY_PERMISSIONS: &str = "permissions";

/// Unified `StateTable` `permissions` payload schema version.
const PERMISSIONS_SCHEMA_VERSION: u32 = 1;

/// Bounded monotonic TTL (`120 s`) for watching/re-attempting HID open after a permission request.
pub const PERMISSION_WATCH_TTL_MS: u64 = 120_000;

/// Minimum monotonic interval (`1 s`) between TCC re-checks while watching.
const PERMISSION_WATCH_POLL_INTERVAL_MS: u64 = 1_000;

/// Event topic emitted on `owod` `EventBus` for hardware pad key press/release edges.
pub const EVENT_TOPIC_INPUT_KEY: &str = "hw.input.key";

/// Hardware adapter mode selected at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterMode {
    /// Adapter 1: Real USB (`OwO Pad` `VID 0x1209` + `OwO Terminal` `VID 0x303A`).
    RealUsb,
    /// Adapter 2: Headless Virtual (`--virtual-pad --virtual-terminal` + `hw.inject`/`hw.capture`).
    HeadlessVirtual,
    /// Adapter 3: In-process virtual hardware fixture for simulator tests.
    SimWindow,
}

impl AdapterMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RealUsb => "real_usb",
            Self::HeadlessVirtual => "headless_virtual",
            Self::SimWindow => "sim_window",
        }
    }
}

/// Configuration for constructing an [`HwBroker`].
#[derive(Debug, Clone)]
pub struct HwBrokerConfig {
    pub virtual_pad: bool,
    pub virtual_terminal: bool,
    pub sim_window: bool,
    pub owo_home: Option<PathBuf>,
    pub socket_path: Option<PathBuf>,
    pub psram_budget_bytes: usize,
    pub live_os_proc_watch: bool,
}

impl Default for HwBrokerConfig {
    fn default() -> Self {
        Self {
            virtual_pad: false,
            virtual_terminal: false,
            sim_window: false,
            owo_home: None,
            socket_path: None,
            psram_budget_bytes: DEFAULT_PSRAM_BUDGET_BYTES,
            live_os_proc_watch: true,
        }
    }
}

impl HwBrokerConfig {
    #[must_use]
    pub fn headless_virtual(owo_home: PathBuf) -> Self {
        Self {
            virtual_pad: true,
            virtual_terminal: true,
            sim_window: false,
            owo_home: Some(owo_home),
            socket_path: None,
            psram_budget_bytes: DEFAULT_PSRAM_BUDGET_BYTES,
            live_os_proc_watch: false,
        }
    }

    #[must_use]
    pub const fn adapter_mode(&self) -> AdapterMode {
        if self.sim_window {
            AdapterMode::SimWindow
        } else if self.virtual_pad || self.virtual_terminal {
            AdapterMode::HeadlessVirtual
        } else {
            AdapterMode::RealUsb
        }
    }
}

/// Parameters for `hw.lease_release` (`owner_id` required to prevent cross-owner hijacking).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseReleaseParams {
    pub lease_id: String,
    pub owner_id: String,
}

/// Parameters for `hw.draw`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawRequestParams {
    pub lease_id: String,
    pub commands: Vec<DrawCmd>,
}

/// Result of `hw.draw` (strictly one-way output; zero `hw.input.*` events ever emitted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrawOutcome {
    pub lease_id: String,
    pub visible: bool,
    pub commands_applied: usize,
    pub frame_seq: u64,
    pub terminal: Option<TerminalSubmitOutcome>,
}

/// Parameters for `hw.asset_upload` (RGB565 pixel array uploaded to BLAKE3 PSRAM cache).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetUploadParams {
    pub width: u16,
    pub height: u16,
    pub pixels_rgb565: Vec<u16>,
}

/// Parameters for generic `hw.tone` buzzer/tone RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToneRequestParams {
    pub freq_hz: u16,
    pub duration_ms: u16,
    #[serde(default)]
    pub duty: Option<u8>,
    #[serde(default)]
    pub volume: Option<u8>,
}

/// Result of `hw.tone` (strictly one-way output; honors Tier 3 audio hard-mute).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToneOutcome {
    pub freq_hz: u16,
    pub duration_ms: u16,
    pub duty: u8,
    pub volume: u8,
    pub muted: bool,
    pub dispatched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<TerminalSubmitOutcome>,
}

/// Snapshot of the last `hw.tone` command recorded by `HwBroker` for `hw.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToneSnapshot {
    pub freq_hz: u16,
    pub duration_ms: u16,
    pub duty: u8,
    pub volume: u8,
    pub muted: bool,
    pub dispatched: bool,
    pub timestamp_ms: u64,
}

/// Parameters for generic `hw.led` RGB LED control RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedRequestParams {
    #[serde(default)]
    pub index: Option<u8>,
    #[serde(default)]
    pub mask: Option<u8>,
    #[serde(default)]
    pub r: Option<u8>,
    #[serde(default)]
    pub g: Option<u8>,
    #[serde(default)]
    pub b: Option<u8>,
    #[serde(default)]
    pub rgb8: Option<[u8; 3]>,
    #[serde(default)]
    pub brightness: Option<u8>,
    #[serde(default)]
    pub mode: Option<LedMode>,
}

/// Result of `hw.led` (strictly one-way output; never emits `hw.input.*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedOutcome {
    pub mask: u8,
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub brightness: u8,
    pub mode: LedMode,
    pub dispatched: bool,
}

/// Result of `hw.inject` batch execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InjectOutcome {
    pub events_emitted: Vec<PadKeyEvent>,
    pub advanced_ms: u64,
    pub end_clock_ms: u64,
}

const fn default_sim_launch() -> bool {
    true
}

/// Optional parameters for `hw.sim` (`owo hw sim [--launch=false]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimRequestParams {
    #[serde(default = "default_sim_launch")]
    pub launch: bool,
}

impl Default for SimRequestParams {
    fn default() -> Self {
        Self {
            launch: default_sim_launch(),
        }
    }
}

/// Result of `hw.sim` status/launch RPC (`owo hw sim`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimStatusResult {
    pub adapter_mode: String,
    pub sim_window_active: bool,
    pub launched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_pid: Option<u32>,
    pub virtual_pad: bool,
    pub virtual_terminal: bool,
    pub layout: SimWindowLayout,
    pub launch_command: String,
}

/// Status snapshot returned by `hw.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HwStatusResult {
    pub service_id: String,
    pub version: String,
    pub adapter_mode: String,
    pub pad_vid: String,
    pub pad_connected: bool,
    pub pad_adapter: String,
    pub pad_heartbeat_seq: u32,
    pub pad_firmware_fallback_expected: bool,
    pub terminal_vid: String,
    pub terminal_connected: bool,
    pub terminal_adapter: String,
    pub terminal_settled: bool,
    pub terminal_settle_remaining_ms: u64,
    pub terminal_packets_sent: u64,
    pub psram_used_bytes: usize,
    pub psram_capacity_bytes: usize,
    pub psram_asset_count: usize,
    pub display_active: DisplayActiveState,
    pub leases: Vec<SurfaceLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tone: Option<ToneSnapshot>,
    #[serde(default)]
    pub led_states: Vec<LedSlotState>,
}

/// Single macOS TCC permission entry in the unified `hw:permissions` `StateTable` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionItem {
    pub id: String,
    pub label: String,
    pub required: bool,
    pub status: PermissionStatus,
    pub can_prompt: bool,
    pub settings_url: String,
    pub requires_restart: bool,
    pub watching: bool,
    pub affects: Vec<String>,
    pub checked_at_unix_ms: u64,
}

impl PermissionItem {
    fn semantic_eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.label == other.label
            && self.required == other.required
            && self.status == other.status
            && self.can_prompt == other.can_prompt
            && self.settings_url == other.settings_url
            && self.requires_restart == other.requires_restart
            && self.watching == other.watching
            && self.affects == other.affects
    }
}

/// Compact non-volatile summary mirrored under `payload.permissions` alongside canonical
/// `payload.items` so legacy `*:permissions` subscribers (`OwO Mux`, `OwO Buddy`) and canonical
/// `items[]` consumers (`owo doctor`, `owo-authd`) observe identical status without duplicate drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSummaryItem {
    pub id: String,
    pub label: String,
    pub required: bool,
    pub status: PermissionStatus,
    pub settings_url: String,
    pub requires_restart: bool,
}

impl From<&PermissionItem> for PermissionSummaryItem {
    fn from(item: &PermissionItem) -> Self {
        Self {
            id: item.id.clone(),
            label: item.label.clone(),
            required: item.required,
            status: item.status,
            settings_url: item.settings_url.clone(),
            requires_restart: item.requires_restart,
        }
    }
}

/// Unified `StateTable` payload published under `service_id = "hw"`, `key = "permissions"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionsState {
    pub schema_version: u32,
    pub service_id: String,
    pub gui_capable: bool,
    pub items: Vec<PermissionItem>,
    #[serde(default)]
    pub permissions: Vec<PermissionSummaryItem>,
}

impl PermissionsState {
    /// Compares semantic fields while ignoring volatile `checked_at_unix_ms` timestamps.
    #[must_use]
    pub fn semantic_eq(&self, other: &Self) -> bool {
        self.schema_version == other.schema_version
            && self.service_id == other.service_id
            && self.gui_capable == other.gui_capable
            && self.permissions == other.permissions
            && self.items.len() == other.items.len()
            && self
                .items
                .iter()
                .zip(other.items.iter())
                .all(|(a, b)| a.semantic_eq(b))
    }

    fn needs_attention(&self) -> bool {
        self.items.iter().any(|item| {
            item.required && (item.status != PermissionStatus::Granted || item.requires_restart)
        })
    }
}

/// Action mode for `hw.request_permission`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPermissionMode {
    #[default]
    Auto,
    Prompt,
    OpenSettings,
    Recheck,
}

/// Parameters for `hw.request_permission`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestPermissionParams {
    pub permission: String,
    #[serde(default)]
    pub mode: RequestPermissionMode,
}

/// Action taken by `hw.request_permission`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionActionTaken {
    AlreadyGranted,
    Prompted,
    OpenedSettings,
    ReturnedSettingsUrl,
    Rechecked,
}

/// Result returned by `hw.request_permission`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestPermissionOutcome {
    pub permission: String,
    pub status: PermissionStatus,
    pub action_taken: PermissionActionTaken,
    pub watching: bool,
    pub requires_restart: bool,
    pub settings_url: String,
}

/// Side effects produced by a single [`HwBroker::dispatch_action`] call for emission to `owod`.
///
/// Notice that `hw.draw` NEVER populates `emitted_input_events` (Infinite-Loop Guardrail #1).
#[derive(Debug, Clone)]
pub struct ActionDispatchOutcome {
    pub result: Map<String, Value>,
    pub state_dirty: bool,
    pub emitted_input_events: Vec<PadKeyEvent>,
}

/// Builds the canonical `AbilityManifest` advertised by `owo-hw-broker` (`service_id = "hw"`).
#[must_use]
pub fn build_ability_manifest() -> AbilityManifest {
    let empty_obj = || {
        let mut m = Map::new();
        m.insert("type".into(), Value::String("object".into()));
        m
    };
    let cmd = |action: &str, desc: &str, risk: RiskTier, idempotent: bool| CommandSpec {
        name: format!("{HW_SERVICE_ID}.{action}"),
        description: desc.to_owned(),
        input_schema: empty_obj(),
        output_schema: empty_obj(),
        risk_tier: risk,
        requires_approval: false,
        async_job: false,
        idempotent,
        deprecated: false,
        since_version: Some("2.0.0".to_owned()),
        reversibility: None,
        extra: Map::new(),
    };

    AbilityManifest {
        commands: vec![
            cmd(
                "status",
                "Return hardware adapter, USB actor, PSRAM cache, and 4-tier lease status.",
                RiskTier::ReadOnly,
                true,
            ),
            cmd(
                "lease_acquire",
                "Acquire or renew a priority surface lease (tiers 0..=3; tier 3 ttl_ms <= 60000).",
                RiskTier::Write,
                false,
            ),
            cmd(
                "lease_release",
                "Release a held surface lease and resume the next lower tier shadow buffer in 0-RTT.",
                RiskTier::Write,
                true,
            ),
            cmd(
                "draw",
                "Submit DrawCmd batch for a held lease (COBS < 2 KB, one-way output, never emits hw.input).",
                RiskTier::Write,
                false,
            ),
            cmd(
                "asset_upload",
                "Upload an RGB565 asset into the BLAKE3-indexed PSRAM cache.",
                RiskTier::Write,
                true,
            ),
            cmd(
                "tone",
                "Emit a bounded generic buzzer/tone packet (suppressed when Tier 3 audio hard-mute is active; never emits hw.input).",
                RiskTier::Write,
                false,
            ),
            cmd(
                "led",
                "Update addressable OwO Pad RGB LEDs via Raw HID 0xFF60 (one-way output; never emits hw.input).",
                RiskTier::Write,
                true,
            ),
            {
                let mut spec = cmd(
                    "request_permission",
                    "Check, prompt, or open System Settings for a required macOS hardware permission (input_monitoring).",
                    RiskTier::Write,
                    false,
                );
                spec.input_schema = serde_json::json!({
                    "type": "object",
                    "properties": {
                        "permission": {
                            "type": "string",
                            "enum": [INPUT_MONITORING_PERMISSION_ID]
                        },
                        "mode": {
                            "type": "string",
                            "enum": ["auto", "prompt", "open_settings", "recheck"]
                        }
                    },
                    "required": ["permission"],
                    "additionalProperties": false
                })
                .as_object()
                .cloned()
                .unwrap_or_else(empty_obj);
                spec
            },
            cmd(
                "inject",
                "Inject deterministic in-process virtual hardware pad key edges and clock steps.",
                RiskTier::Write,
                false,
            ),
            cmd(
                "capture",
                "Capture the 600x450 RGB565 virtual hardware framebuffer as an atomic 0600 PNG.",
                RiskTier::Write,
                true,
            ),
            cmd(
                "sim",
                "Launch or inspect the live 600x450 virtual hardware simulator window (defaults to launch=true; pass --launch=false for status only).",
                RiskTier::Write,
                true,
            ),
            cmd(
                "wake",
                "Wake the hardware display panel so hw.display_active becomes true.",
                RiskTier::Write,
                true,
            ),
            cmd(
                "sleep",
                "Clear explicit display wake so hw.display_active reflects active leases only.",
                RiskTier::Write,
                true,
            ),
        ],
        events: vec![EventSpec {
            topic: EVENT_TOPIC_INPUT_KEY.to_owned(),
            description: "Hardware pad raw key press or release edge.".to_owned(),
            payload_schema: Some(empty_obj()),
            extra: Map::new(),
        }],
        surfaces: vec![SurfaceSpec {
            surface: HW_SERVICE_ID.to_owned(),
            path: None,
            title: "OwO Hardware Display".to_owned(),
            description: "600x450 RGB565 hardware display surface with 3-key pad input.".to_owned(),
            route_params: Vec::new(),
            supports_capture: true,
            supports_inject: true,
            extra: Map::new(),
        }],
        macro_layers: Vec::new(),
        extra: Map::new(),
    }
}

/// Core 100% buddy-blind and biome-blind hardware broker orchestrating:
/// - independent `OwO Pad` (`VID 0x1209`) and `OwO Terminal` (`VID 0x303A`) actors,
/// - 4-tier priority surface lease stack with zero-copy 0-RTT shadow resume and `EVFILT_PROC`,
/// - BLAKE3 PSRAM asset cache,
/// - headless `hw.inject` / `hw.capture` and live `SimWindowBridge` frame synchronization.
pub struct HwBroker {
    adapter_mode: AdapterMode,
    virtual_pad: bool,
    virtual_terminal: bool,
    clock: Arc<dyn Clock + Send + Sync>,
    clock_offset_ms: u64,
    last_draw_mono_ms: u64,
    pad: PadActor,
    terminal: TerminalActor,
    leases: SurfaceLeaseStack,
    psram: PsramAssetCache,
    owo_home: Option<PathBuf>,
    socket_path: Option<PathBuf>,
    capture_seq: u64,
    last_tone: Option<ToneSnapshot>,
    sim_bridge: Option<Arc<SimWindowBridge>>,
    launched_sim_child: Option<Child>,
    permissions_backend: Arc<dyn PermissionBackend>,
    input_monitoring_status: PermissionStatus,
    input_monitoring_requires_restart: bool,
    input_monitoring_checked_at_unix_ms: u64,
    permission_watch: Option<(u64, u64)>,
    last_session_wakeups: u64,
    terminal_asset_digests: HashSet<String>,
    pending_asset_sync: VecDeque<String>,
    last_wire_audio_muted: bool,
    pending_mute_sync: bool,
    terminal_link_up: bool,
}

impl Drop for HwBroker {
    fn drop(&mut self) {
        if let Some(ref mut child) = self.launched_sim_child {
            let _ = child.try_wait();
        }
    }
}

impl HwBroker {
    /// Constructs an [`HwBroker`] from `config` and an injectable monotonic [`Clock`].
    pub fn new(
        config: HwBrokerConfig,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<Self, HwError> {
        let adapter_mode = config.adapter_mode();
        let now_ms = clock.now_ms();

        let permissions_backend: Arc<dyn PermissionBackend> =
            if config.sim_window || config.virtual_pad {
                Arc::new(AlwaysGrantedPermissionBackend)
            } else {
                Arc::new(SystemPermissionBackend)
            };

        let pad_transport: Box<dyn PadTransport> = if config.sim_window {
            Box::new(VirtualPadTransport::new("sim-window-pad"))
        } else if config.virtual_pad {
            Box::new(VirtualPadTransport::new("virtual-pad"))
        } else {
            Box::new(RealUsbPadTransport::with_permissions(Arc::clone(
                &permissions_backend,
            )))
        };

        let term_transport: Box<dyn TerminalTransport> = if config.sim_window {
            Box::new(VirtualTerminalTransport::new("sim-window-terminal"))
        } else if config.virtual_terminal {
            Box::new(VirtualTerminalTransport::new("virtual-terminal"))
        } else {
            Box::new(RealUsbTerminalTransport::new())
        };

        let mut broker = Self::with_transports_and_permissions(
            adapter_mode,
            clock,
            pad_transport,
            term_transport,
            permissions_backend,
            config.owo_home,
            config.psram_budget_bytes,
            config.live_os_proc_watch,
            now_ms,
        )?;
        broker.virtual_pad = config.virtual_pad || config.sim_window;
        broker.virtual_terminal = config.virtual_terminal || config.sim_window;
        broker.socket_path = config.socket_path;
        Ok(broker)
    }

    /// Constructs an [`HwBroker`] with explicit [`PadTransport`] and [`TerminalTransport`]
    /// implementations (defaulting virtual/sim adapters to [`AlwaysGrantedPermissionBackend`] so
    /// headless tests never touch macOS TCC).
    #[allow(clippy::too_many_arguments)]
    pub fn with_transports(
        adapter_mode: AdapterMode,
        clock: Arc<dyn Clock + Send + Sync>,
        pad_transport: Box<dyn PadTransport>,
        term_transport: Box<dyn TerminalTransport>,
        owo_home: Option<PathBuf>,
        psram_budget_bytes: usize,
        live_os_proc_watch: bool,
        connected_at_ms: u64,
    ) -> Result<Self, HwError> {
        let permissions_backend: Arc<dyn PermissionBackend> =
            if adapter_mode == AdapterMode::RealUsb {
                Arc::new(SystemPermissionBackend)
            } else {
                Arc::new(AlwaysGrantedPermissionBackend)
            };
        Self::with_transports_and_permissions(
            adapter_mode,
            clock,
            pad_transport,
            term_transport,
            permissions_backend,
            owo_home,
            psram_budget_bytes,
            live_os_proc_watch,
            connected_at_ms,
        )
    }

    /// Constructs an [`HwBroker`] with explicit transports and an injectable [`PermissionBackend`].
    #[allow(clippy::too_many_arguments)]
    pub fn with_transports_and_permissions(
        adapter_mode: AdapterMode,
        clock: Arc<dyn Clock + Send + Sync>,
        pad_transport: Box<dyn PadTransport>,
        term_transport: Box<dyn TerminalTransport>,
        permissions_backend: Arc<dyn PermissionBackend>,
        owo_home: Option<PathBuf>,
        psram_budget_bytes: usize,
        live_os_proc_watch: bool,
        connected_at_ms: u64,
    ) -> Result<Self, HwError> {
        let virtual_pad = adapter_mode != AdapterMode::RealUsb && pad_transport.is_connected();
        let terminal_connected_at_init = term_transport.is_connected();
        let virtual_terminal = adapter_mode != AdapterMode::RealUsb && terminal_connected_at_init;
        let initial_awake = adapter_mode == AdapterMode::SimWindow
            || (adapter_mode == AdapterMode::RealUsb && term_transport.is_connected());
        let mut leases = SurfaceLeaseStack::new(live_os_proc_watch)?;
        leases.set_display_awake(initial_awake);

        let mut pad = PadActor::new(pad_transport);
        let initial_access = permissions_backend.check_input_monitoring();
        // If TCC flipped Granted between pad construction and broker init, attempt live open once.
        if initial_access == PermissionStatus::Granted && !pad.requires_restart() {
            let _ = pad.try_reopen();
        }
        let input_monitoring_requires_restart =
            initial_access == PermissionStatus::Granted && pad.requires_restart();

        Ok(Self {
            adapter_mode,
            virtual_pad,
            virtual_terminal,
            clock,
            clock_offset_ms: 0,
            last_draw_mono_ms: connected_at_ms,
            pad,
            terminal: TerminalActor::new(term_transport, connected_at_ms),
            leases,
            psram: PsramAssetCache::new(psram_budget_bytes),
            owo_home,
            socket_path: None,
            capture_seq: 0,
            last_tone: None,
            sim_bridge: None,
            launched_sim_child: None,
            permissions_backend,
            input_monitoring_status: initial_access,
            input_monitoring_requires_restart,
            input_monitoring_checked_at_unix_ms: unix_now_ms(),
            permission_watch: None,
            last_session_wakeups: 0,
            terminal_asset_digests: HashSet::new(),
            pending_asset_sync: VecDeque::new(),
            last_wire_audio_muted: false,
            pending_mute_sync: false,
            terminal_link_up: terminal_connected_at_init,
        })
    }

    /// Attaches a [`SimWindowBridge`] so every visible frame updates the live macOS simulator
    /// window and every `K1`/`K2`/`K3` button press feeds the pad actor.
    pub fn attach_sim_bridge(&mut self, bridge: Arc<SimWindowBridge>) {
        self.leases.set_display_awake(true);
        if self.leases.active_tier().is_some() {
            bridge.publish_rgba_frame(self.leases.live_framebuffer().to_rgba8());
        }
        self.sim_bridge = Some(bridge);
    }

    /// Current effective monotonic milliseconds (`CLOCK_UPTIME_RAW` + deterministic `advance_ms`).
    #[must_use]
    pub fn now_mono_ms(&self) -> u64 {
        self.clock.now_ms().saturating_add(self.clock_offset_ms)
    }

    /// Advances the deterministic offset clock (used by `hw.inject` `AdvanceMs` and tests).
    pub fn advance_ms(&mut self, delta_ms: u64) -> u64 {
        self.clock_offset_ms = self.clock_offset_ms.saturating_add(delta_ms);
        self.now_mono_ms()
    }

    #[must_use]
    pub const fn leases(&self) -> &SurfaceLeaseStack {
        &self.leases
    }

    #[must_use]
    pub const fn pad(&self) -> &PadActor {
        &self.pad
    }

    #[must_use]
    pub const fn terminal(&self) -> &TerminalActor {
        &self.terminal
    }

    /// Mutable terminal actor access for reconnect tests and sim adapters.
    pub fn terminal_mut(&mut self) -> &mut TerminalActor {
        &mut self.terminal
    }

    /// Builds the current `hw.display_active` state projection.
    #[must_use]
    pub fn display_active_state(&self) -> DisplayActiveState {
        let mut state = self.leases.display_active_state();
        state.terminal_connected = self.terminal.is_connected() || self.sim_bridge.is_some();
        state
    }

    /// Builds the unified `hw:permissions` `StateTable` projection (`schema_version = 1`).
    #[must_use]
    pub fn permissions_state(&self) -> PermissionsState {
        let items = vec![PermissionItem {
            id: INPUT_MONITORING_PERMISSION_ID.to_owned(),
            label: "Input Monitoring".to_owned(),
            required: true,
            status: self.input_monitoring_status,
            can_prompt: self.input_monitoring_status == PermissionStatus::NotDetermined,
            settings_url: INPUT_MONITORING_SETTINGS_URL.to_owned(),
            requires_restart: self.input_monitoring_requires_restart,
            watching: self.permission_watch.is_some(),
            affects: vec!["hw.pad_input".to_owned()],
            checked_at_unix_ms: self.input_monitoring_checked_at_unix_ms,
        }];
        let permissions = items.iter().map(PermissionSummaryItem::from).collect();
        PermissionsState {
            schema_version: PERMISSIONS_SCHEMA_VERSION,
            service_id: HW_SERVICE_ID.to_owned(),
            gui_capable: false,
            items,
            permissions,
        }
    }

    /// Executes `hw.request_permission` (fail-closed validation, prompt on `NotDetermined`,
    /// Aqua-gated System Settings deep-link on `Denied`, bounded 120s watch + live HID re-open,
    /// and `requires_restart: true` when `kIOReturnNotPermitted` persists after grant).
    pub fn request_permission(
        &mut self,
        params: &RequestPermissionParams,
    ) -> Result<RequestPermissionOutcome, HwError> {
        if params.permission != INPUT_MONITORING_PERMISSION_ID {
            return Err(HwError::InvalidParams(format!(
                "unknown hw permission '{}' (expected '{INPUT_MONITORING_PERMISSION_ID}')",
                params.permission
            )));
        }

        let access = self.permissions_backend.check_input_monitoring();
        self.input_monitoring_status = access;
        self.input_monitoring_checked_at_unix_ms = unix_now_ms();

        let action_taken = match (params.mode, access) {
            (RequestPermissionMode::Recheck, PermissionStatus::Granted) => {
                self.attempt_pad_reopen_after_grant();
                PermissionActionTaken::Rechecked
            }
            (RequestPermissionMode::Recheck, _) => {
                self.input_monitoring_requires_restart = false;
                let now = self.now_mono_ms();
                if self
                    .permission_watch
                    .is_some_and(|(deadline, _)| now >= deadline)
                {
                    self.permission_watch = None;
                }
                PermissionActionTaken::Rechecked
            }
            (RequestPermissionMode::OpenSettings, PermissionStatus::Granted) => {
                self.attempt_pad_reopen_after_grant();
                if self.input_monitoring_requires_restart {
                    self.open_settings_action()?
                } else {
                    PermissionActionTaken::AlreadyGranted
                }
            }
            (
                RequestPermissionMode::Prompt | RequestPermissionMode::Auto,
                PermissionStatus::Granted,
            ) => {
                self.attempt_pad_reopen_after_grant();
                PermissionActionTaken::AlreadyGranted
            }
            (
                RequestPermissionMode::Prompt | RequestPermissionMode::Auto,
                PermissionStatus::NotDetermined,
            ) => {
                let granted_now = self.permissions_backend.request_input_monitoring();
                let post_access = if granted_now {
                    PermissionStatus::Granted
                } else {
                    self.permissions_backend.check_input_monitoring()
                };
                self.input_monitoring_status = post_access;
                self.input_monitoring_checked_at_unix_ms = unix_now_ms();
                if post_access == PermissionStatus::Granted {
                    self.attempt_pad_reopen_after_grant();
                } else {
                    self.input_monitoring_requires_restart = false;
                    self.arm_permission_watch();
                }
                PermissionActionTaken::Prompted
            }
            (RequestPermissionMode::Prompt, PermissionStatus::Denied) => {
                self.input_monitoring_requires_restart = false;
                self.arm_permission_watch();
                PermissionActionTaken::ReturnedSettingsUrl
            }
            (RequestPermissionMode::OpenSettings, _)
            | (RequestPermissionMode::Auto, PermissionStatus::Denied) => {
                self.input_monitoring_requires_restart = false;
                let action = self.open_settings_action()?;
                self.arm_permission_watch();
                action
            }
        };

        Ok(RequestPermissionOutcome {
            permission: INPUT_MONITORING_PERMISSION_ID.to_owned(),
            status: self.input_monitoring_status,
            action_taken,
            watching: self.permission_watch.is_some(),
            requires_restart: self.input_monitoring_requires_restart,
            settings_url: INPUT_MONITORING_SETTINGS_URL.to_owned(),
        })
    }

    fn open_settings_action(&self) -> Result<PermissionActionTaken, HwError> {
        let opened = self.permissions_backend.open_input_monitoring_settings()?;
        Ok(if opened {
            PermissionActionTaken::OpenedSettings
        } else {
            PermissionActionTaken::ReturnedSettingsUrl
        })
    }

    fn arm_permission_watch(&mut self) {
        let now = self.now_mono_ms();
        self.permission_watch = Some((now.saturating_add(PERMISSION_WATCH_TTL_MS), now));
    }

    fn attempt_pad_reopen_after_grant(&mut self) {
        match self.pad.try_reopen() {
            Ok(()) => {
                self.input_monitoring_requires_restart = false;
                self.permission_watch = None;
            }
            Err(HidOpenError::InputMonitoringDenied) => {
                if self.pad.requires_restart() {
                    self.input_monitoring_requires_restart = true;
                    self.permission_watch = None;
                } else {
                    // TOCTOU: TCC flipped Denied between broker check and try_reopen().
                    self.input_monitoring_status = PermissionStatus::Denied;
                    self.input_monitoring_requires_restart = false;
                }
            }
            Err(HidOpenError::InputMonitoringNotDetermined) => {
                self.input_monitoring_status = PermissionStatus::NotDetermined;
                self.input_monitoring_requires_restart = false;
            }
            Err(HidOpenError::OpenFailed { .. } | HidOpenError::CoreFoundationInitFailed) => {
                // TCC is already Granted; stop polling instead of spinning on a non-TCC open error.
                self.input_monitoring_requires_restart = false;
                self.permission_watch = None;
            }
        }
    }

    fn poll_permission_watch(&mut self, now_mono_ms: u64) -> bool {
        let Some((deadline, last_probe)) = self.permission_watch else {
            return false;
        };
        let expired = now_mono_ms >= deadline;
        let probe_due = now_mono_ms.saturating_sub(last_probe) >= PERMISSION_WATCH_POLL_INTERVAL_MS;
        if !expired && !probe_due {
            return false;
        }

        let prev_status = self.input_monitoring_status;
        let prev_restart = self.input_monitoring_requires_restart;

        // Always perform a final check on expiry so a grant in the last <1s is never missed.
        self.permission_watch = Some((deadline, now_mono_ms));
        let access = self.permissions_backend.check_input_monitoring();
        self.input_monitoring_status = access;
        self.input_monitoring_checked_at_unix_ms = unix_now_ms();
        if access == PermissionStatus::Granted {
            self.attempt_pad_reopen_after_grant();
        } else {
            self.input_monitoring_requires_restart = false;
        }

        if expired {
            self.permission_watch = None;
        }

        self.input_monitoring_status != prev_status
            || self.input_monitoring_requires_restart != prev_restart
            || self.permission_watch.is_none()
    }

    /// Returns the underlying `EVFILT_PROC` `kqueue` fd for outer [`EventReactor`] registration.
    #[must_use]
    pub fn proc_watcher_kq_fd(&self) -> Option<RawFd> {
        self.leases.proc_watcher_kq_fd()
    }

    /// Attaches (or detaches) an [`FdPollerWaker`] to the USB CDC & HID IOKit `IONotificationPort`s.
    pub fn set_hotplug_waker(&mut self, waker: Option<FdPollerWaker>) {
        self.terminal.set_hotplug_waker(waker.clone());
        self.pad.set_hotplug_waker(waker);
    }

    /// Returns the number of reactor wait returns observed in the most recent live session.
    #[must_use]
    pub const fn last_session_wakeups(&self) -> u64 {
        self.last_session_wakeups
    }

    /// Computes the exact next timer deadline for [`EventReactor::wait`], returning `None`
    /// (indefinite `kqueue` wait, **0 timer wakeups**) whenever the broker is completely idle.
    #[must_use]
    pub fn next_wake_timeout(&self) -> Option<Duration> {
        let now = self.now_mono_ms();
        let mut next_ms: Option<u64> = None;
        let mut clamp_min = |ms: u64| {
            let clamped = ms.max(1);
            next_ms = Some(match next_ms {
                Some(cur) => cur.min(clamped),
                None => clamped,
            });
        };

        if self
            .sim_bridge
            .as_ref()
            .is_some_and(|bridge| bridge.has_pending_keys())
        {
            clamp_min(1);
        }
        // Only physical connected Pad hardware needs periodic HID polling / heartbeat ticks;
        // if disconnected without OS HID hotplug notifications, fall back to bounded probe.
        if self.adapter_mode == AdapterMode::RealUsb && self.pad.is_connected() {
            clamp_min(16);
        } else if self.adapter_mode == AdapterMode::RealUsb
            && !self.pad.is_connected()
            && !self.pad.uses_hotplug_notifications()
        {
            clamp_min(crate::usb::USB_CDC_PROBE_INTERVAL_MS);
        }
        if let Some(exp_ms) = self.leases.next_expiry_mono_ms() {
            clamp_min(exp_ms.saturating_sub(now));
        }
        if self.terminal.is_connected()
            && (!self.terminal.is_settled(now) || self.terminal.has_pending_settle_packets())
        {
            clamp_min(self.terminal.settle_remaining_ms(now));
        }
        if self.adapter_mode == AdapterMode::RealUsb
            && !self.terminal.is_connected()
            && !self.terminal.uses_hotplug_notifications()
        {
            clamp_min(crate::usb::USB_CDC_PROBE_INTERVAL_MS);
        }
        if let Some((deadline, last_probe)) = self.permission_watch {
            let until_probe = last_probe
                .saturating_add(PERMISSION_WATCH_POLL_INTERVAL_MS)
                .saturating_sub(now);
            let until_deadline = deadline.saturating_sub(now);
            clamp_min(until_probe.min(until_deadline));
        }
        if self.leases.display_awake() && self.terminal.is_connected() {
            clamp_min(crate::framebuffer::BURN_IN_SHIFT_PERIOD_MS);
        }

        next_ms.map(Duration::from_millis)
    }

    /// Builds the full `hw.status` snapshot.
    #[must_use]
    pub fn status(&self) -> HwStatusResult {
        let now = self.now_mono_ms();
        HwStatusResult {
            service_id: HW_SERVICE_ID.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            adapter_mode: self.adapter_mode.as_str().to_owned(),
            pad_vid: format!("0x{USB_VID_OWO_PAD:04X}"),
            pad_connected: self.pad.is_connected(),
            pad_adapter: self.pad.adapter_name().to_owned(),
            pad_heartbeat_seq: self.pad.heartbeat_seq(),
            pad_firmware_fallback_expected: self.pad.firmware_fallback_expected(),
            terminal_vid: format!("0x{USB_VID_OWO_TERMINAL:04X}"),
            terminal_connected: self.terminal.is_connected(),
            terminal_adapter: self.terminal.adapter_name().to_owned(),
            terminal_settled: self.terminal.is_settled(now),
            terminal_settle_remaining_ms: self.terminal.settle_remaining_ms(now),
            terminal_packets_sent: self.terminal.packets_sent(),
            psram_used_bytes: self.psram.used_bytes(),
            psram_capacity_bytes: self.psram.capacity_bytes(),
            psram_asset_count: self.psram.len(),
            display_active: self.display_active_state(),
            leases: self.leases.list_leases(),
            last_tone: self.last_tone,
            led_states: self.pad.led_states().to_vec(),
        }
    }

    /// Runs periodic broker housekeeping:
    /// 1. Polls `EVFILT_PROC` for exited lease owners and releases their leases (0-RTT resume).
    /// 2. Sweeps expired `CLOCK_UPTIME_RAW` lease TTLs (0-RTT resume).
    /// 3. Flushes deferred `OwO Terminal` COBS packets once `250 ms` USB settle completes.
    /// 4. Updates idle ±2px/60s burn-in shift, ticks `OwO Pad` Raw HID `0xFF60` heartbeat
    ///    unconditionally (setting fallback flag when disconnected), and drains key events.
    pub fn tick(
        &mut self,
        proc_poll_timeout: Duration,
    ) -> Result<(bool, Vec<PadKeyEvent>), HwError> {
        let now = self.now_mono_ms();
        let mut state_dirty = false;

        // Reap any exited launched simulator child cleanly.
        self.reap_launched_sim_child();

        // 1. `EVFILT_PROC` owner exits.
        let exit_tr = self.leases.poll_exited_owners(proc_poll_timeout)?;
        if self.apply_lease_transition(&exit_tr, now)? {
            state_dirty = true;
        }

        // 2. `CLOCK_UPTIME_RAW` TTL sweep.
        if self.sweep_expired_and_apply(now)? {
            state_dirty = true;
        }

        // 3. Probe/sync USB CDC terminal connection (auto-open & 250 ms settle re-arm),
        //    flush settled terminal queue, and update idle ±2px/60s burn-in shift.
        if self.terminal.sync_connection(now) {
            state_dirty = true;
            if self.adapter_mode == AdapterMode::RealUsb && self.terminal.is_connected() {
                self.leases.set_display_awake(true);
            }
        }
        // Stream queued PSRAM assets before flushing deferred draw packets so a blit
        // that waited out the settle window cannot race ahead of its upload.
        self.sync_terminal_link_and_wire(now)?;
        if let Err(err) = self.terminal.flush_settled(now) {
            if matches!(err, HwError::DeviceOffline(_)) {
                let _ = self.terminal.sync_connection(now);
                state_dirty = true;
            } else {
                return Err(err);
            }
        }
        self.sync_terminal_link_and_wire(now)?;
        let idle_ms = now.saturating_sub(self.last_draw_mono_ms);
        self.leases.update_active_burn_in_shift(idle_ms);

        // 4. Bounded 120s TCC watch re-probe (zero work / 0% idle CPU when not watching).
        if self.poll_permission_watch(now) {
            state_dirty = true;
        }

        // 5. Unconditional Pad heartbeat (sets firmware fallback flag on disconnect) + sim clicks.
        if let Err(err) = self.pad.tick_heartbeat(now) {
            if !matches!(err, HwError::DeviceOffline(_)) {
                return Err(err);
            }
        }
        if let Some(ref bridge) = self.sim_bridge {
            for action in bridge.drain_key_actions() {
                if let Err(err) = self.pad.inject_key(action.key, action.pressed) {
                    if !matches!(err, HwError::DeviceOffline(_)) {
                        return Err(err);
                    }
                }
            }
        }
        let key_events = self.pad.poll_events(now)?;
        if key_events.iter().any(|ev| ev.pressed) && !self.leases.display_awake() {
            self.leases.set_display_awake(true);
            state_dirty = true;
        }

        Ok((state_dirty, key_events))
    }

    /// Handles a manual owner-exit signal (for deterministic synthetic-PID tests).
    pub fn handle_owner_exit(
        &mut self,
        owner: LeaseOwnerIdentity,
    ) -> Result<LeaseTransition, HwError> {
        let now = self.now_mono_ms();
        let tr = self.leases.handle_owner_exit(owner);
        let _ = self.apply_lease_transition(&tr, now)?;
        Ok(tr)
    }

    /// Acquires or renews a priority surface lease, first applying any pending TTL expiries so
    /// 0-RTT terminal resumes and `hw.display_active` updates are never dropped.
    pub fn lease_acquire(
        &mut self,
        params: &LeaseAcquireParams,
    ) -> Result<(SurfaceLease, LeaseTransition), HwError> {
        let now = self.now_mono_ms();
        let _ = self.sweep_expired_and_apply(now)?;
        let (lease, tr) = self.leases.acquire(params, now)?;
        let _ = self.apply_lease_transition(&tr, now)?;
        self.sync_sim_window_frame();
        Ok((lease, tr))
    }

    /// Releases a held lease (requiring matching `owner_id`) and resumes the next lower tier's
    /// shadow buffer in 0-RTT.
    pub fn lease_release(
        &mut self,
        params: &LeaseReleaseParams,
    ) -> Result<LeaseTransition, HwError> {
        let now = self.now_mono_ms();
        let _ = self.sweep_expired_and_apply(now)?;
        let tr = self.leases.release(&params.lease_id, &params.owner_id)?;
        let _ = self.apply_lease_transition(&tr, now)?;
        Ok(tr)
    }

    /// Uploads an RGB565 asset into the host BLAKE3 PSRAM cache and streams
    /// `OP_ASSET_BEGIN`/`CHUNK`/`COMMIT` to a connected terminal.
    pub fn asset_upload(
        &mut self,
        params: AssetUploadParams,
    ) -> Result<AssetUploadOutcome, HwError> {
        let now = self.now_mono_ms();
        let outcome =
            self.psram
                .upload_rgb565(params.width, params.height, params.pixels_rgb565)?;
        self.sync_asset_to_terminal(&outcome.asset_blake3, now)?;
        Ok(outcome)
    }

    /// Validates and dispatches a generic `hw.tone` buzzer packet over COBS, honoring Tier 3
    /// audio hard-mute (`leases.audio_muted()`) and Infinite-Loop Guardrail #1.
    pub fn tone(&mut self, params: &ToneRequestParams) -> Result<ToneOutcome, HwError> {
        let packet = TonePacket {
            freq_hz: params.freq_hz,
            duration_ms: params.duration_ms,
            duty: params.duty.unwrap_or(DEFAULT_TONE_DUTY),
            volume: params.volume.unwrap_or(DEFAULT_TONE_VOLUME),
        };
        packet.validate()?;

        let now = self.now_mono_ms();
        let _ = self.sweep_expired_and_apply(now)?;

        if self.leases.audio_muted() {
            self.last_tone = Some(ToneSnapshot {
                freq_hz: packet.freq_hz,
                duration_ms: packet.duration_ms,
                duty: packet.duty,
                volume: packet.volume,
                muted: true,
                dispatched: false,
                timestamp_ms: now,
            });
            return Ok(ToneOutcome {
                freq_hz: packet.freq_hz,
                duration_ms: packet.duration_ms,
                duty: packet.duty,
                volume: packet.volume,
                muted: true,
                dispatched: false,
                terminal: None,
            });
        }

        let terminal_outcome = self.terminal.submit_tone(&packet, now)?;
        let dispatched =
            terminal_outcome.packets_sent_now > 0 || terminal_outcome.packets_deferred_settling > 0;
        self.last_tone = Some(ToneSnapshot {
            freq_hz: packet.freq_hz,
            duration_ms: packet.duration_ms,
            duty: packet.duty,
            volume: packet.volume,
            muted: false,
            dispatched,
            timestamp_ms: now,
        });
        Ok(ToneOutcome {
            freq_hz: packet.freq_hz,
            duration_ms: packet.duration_ms,
            duty: packet.duty,
            volume: packet.volume,
            muted: false,
            dispatched,
            terminal: Some(terminal_outcome),
        })
    }

    /// Validates and dispatches a generic `hw.led` Raw HID `0xFF60` command, preserving
    /// Infinite-Loop Guardrail #1 (strictly one-way output).
    pub fn led(&mut self, params: &LedRequestParams) -> Result<LedOutcome, HwError> {
        let mask = match (params.index, params.mask) {
            (Some(_), Some(_)) => {
                return Err(HwError::InvalidParams(
                    "hw.led accepts either index or mask, not both".into(),
                ));
            }
            (Some(idx), None) => {
                if idx >= PAD_LED_COUNT {
                    return Err(HwError::InvalidParams(format!(
                        "hw.led index {idx} outside 0..={}",
                        PAD_LED_COUNT - 1
                    )));
                }
                1u8 << idx
            }
            (None, Some(m)) => {
                if m == 0 || (m & !PAD_LED_MASK_ALL) != 0 {
                    return Err(HwError::InvalidParams(format!(
                        "hw.led mask 0x{m:02X} outside 0x01..=0x{PAD_LED_MASK_ALL:02X}"
                    )));
                }
                m
            }
            (None, None) => PAD_LED_MASK_ALL,
        };

        let mode = params.mode.unwrap_or_default();
        let any_channel = params.r.is_some() || params.g.is_some() || params.b.is_some();
        let (r, g, b) = match (params.rgb8, any_channel) {
            (Some(_), true) => {
                return Err(HwError::InvalidParams(
                    "hw.led accepts either rgb8 or r/g/b channels, not both".into(),
                ));
            }
            (Some([r, g, b]), false) => (r, g, b),
            (None, true) => match (params.r, params.g, params.b) {
                (Some(r), Some(g), Some(b)) => (r, g, b),
                _ => {
                    return Err(HwError::InvalidParams(
                        "hw.led requires all three r, g, and b channels when setting RGB".into(),
                    ));
                }
            },
            (None, false) if mode == LedMode::Off => (0, 0, 0),
            (None, false) => {
                return Err(HwError::InvalidParams(
                    "hw.led requires rgb8 or r/g/b unless mode is 'off'".into(),
                ));
            }
        };

        let brightness = if mode == LedMode::Off {
            0
        } else {
            params.brightness.unwrap_or(u8::MAX)
        };
        let cmd = LedCommand {
            mask,
            r,
            g,
            b,
            brightness,
            mode,
        };
        let dispatched = self.pad.send_led(cmd)?;
        Ok(LedOutcome {
            mask,
            r,
            g,
            b,
            brightness,
            mode,
            dispatched,
        })
    }

    /// Atomically validates, COBS-encodes (`< 2 KB`), rasterizes, and transmits `hw.draw`.
    ///
    /// **Infinite-Loop Guardrail #1:** Strictly one-way output — has zero path to emit
    /// `hw.input.*` events.
    pub fn draw(&mut self, params: &DrawRequestParams) -> Result<DrawOutcome, HwError> {
        if params.commands.is_empty() {
            return Err(HwError::InvalidParams(
                "hw.draw commands array must not be empty".into(),
            ));
        }
        let now = self.now_mono_ms();
        let _ = self.sweep_expired_and_apply(now)?;

        // Pre-validate all commands (scale limits, cached BlitAsset digests) and `< 2 KB` COBS
        // packet framing BEFORE mutating any framebuffer so failures leave zero torn state.
        Rgb565Framebuffer::validate_cmds(&params.commands, &self.psram)?;
        self.sync_terminal_link_and_wire(now)?;
        for cmd in &params.commands {
            if let DrawCmd::BlitAsset { asset_blake3, .. } = cmd {
                self.sync_asset_to_terminal(asset_blake3, now)?;
            }
        }
        let encoded_packets = encode_draw_batch_cobs(&params.commands)?;

        let visible =
            self.leases
                .apply_draw(&params.lease_id, &params.commands, &mut self.psram)?;
        self.last_draw_mono_ms = now;

        let terminal_outcome = if visible {
            let outcome = self.terminal.submit_encoded_packets(encoded_packets, now)?;
            self.sync_sim_window_frame();
            Some(outcome)
        } else {
            None
        };

        Ok(DrawOutcome {
            lease_id: params.lease_id.clone(),
            visible,
            commands_applied: params.commands.len(),
            frame_seq: self.leases.frame_seq(),
            terminal: terminal_outcome,
        })
    }

    /// Executes `hw.inject` (virtual pad keys, clicks on `k1..k3`, and `advance_ms` steps),
    /// returning canonical `hw.input.key` events to emit through `owod`.
    pub fn inject(&mut self, batch: &InjectBatchParams) -> Result<InjectOutcome, HwError> {
        batch.validate()?;
        if let Some(ref surf) = batch.surface {
            if surf != HW_SERVICE_ID {
                return Err(HwError::InvalidParams(format!(
                    "owo-hw-broker only serves surface 'hw', got '{surf}'"
                )));
            }
        }
        let layout = SimWindowLayout::canonical();
        let mut emitted = Vec::new();
        let mut advanced_ms = 0u64;

        for event in &batch.events {
            match event {
                InjectEvent::HardwareKey { key_id, pressed } => {
                    let key = PadKey::parse(key_id)?;
                    self.inject_pad_key(key, *pressed, &mut emitted)?;
                }
                InjectEvent::KeyDown { key, .. } => {
                    let pad_key = PadKey::parse(key)?;
                    self.inject_pad_key(pad_key, true, &mut emitted)?;
                }
                InjectEvent::KeyUp { key, .. } => {
                    let pad_key = PadKey::parse(key)?;
                    self.inject_pad_key(pad_key, false, &mut emitted)?;
                }
                InjectEvent::KeyTap { key, count, .. } => {
                    let pad_key = PadKey::parse(key)?;
                    for _ in 0..*count {
                        self.inject_pad_key(pad_key, true, &mut emitted)?;
                        self.inject_pad_key(pad_key, false, &mut emitted)?;
                    }
                }
                InjectEvent::PointerClick {
                    x,
                    y,
                    count,
                    target_id,
                    ..
                } => {
                    let pad_key = match target_id.as_deref() {
                        Some("hw.pad.k1") => PadKey::K1,
                        Some("hw.pad.k2") => PadKey::K2,
                        Some("hw.pad.k3") => PadKey::K3,
                        Some(other) => {
                            return Err(HwError::InvalidParams(format!(
                                "unknown hardware target_id '{other}' (expected hw.pad.k1..k3)"
                            )));
                        }
                        None => layout.hit_test_pad_key(*x, *y).ok_or_else(|| {
                            HwError::InvalidParams(format!(
                                "pointer_click ({x}, {y}) did not hit hw.pad.k1..k3"
                            ))
                        })?,
                    };
                    for _ in 0..*count {
                        self.inject_pad_key(pad_key, true, &mut emitted)?;
                        self.inject_pad_key(pad_key, false, &mut emitted)?;
                    }
                }
                InjectEvent::AdvanceMs { ms } => {
                    let now = self.advance_ms(*ms);
                    advanced_ms = advanced_ms.saturating_add(*ms);
                    let _ = self.sweep_expired_and_apply(now)?;
                    // Resync PSRAM before flushing deferred draw packets so a blit that
                    // waited out the settle window cannot race ahead of its upload.
                    self.sync_terminal_link_and_wire(now)?;
                    let _ = self.terminal.flush_settled(now)?;
                    self.sync_terminal_link_and_wire(now)?;
                    let _ = self.poll_permission_watch(now);
                }
                other => {
                    return Err(HwError::InvalidParams(format!(
                        "unsupported hw.inject event kind: {other:?}"
                    )));
                }
            }
        }

        Ok(InjectOutcome {
            events_emitted: emitted,
            advanced_ms,
            end_clock_ms: self.now_mono_ms(),
        })
    }

    fn inject_pad_key(
        &mut self,
        key: PadKey,
        pressed: bool,
        emitted: &mut Vec<PadKeyEvent>,
    ) -> Result<(), HwError> {
        self.pad.inject_key(key, pressed)?;
        if pressed && !self.leases.display_awake() {
            self.leases.set_display_awake(true);
        }
        let now = self.now_mono_ms();
        emitted.extend(self.pad.poll_events(now)?);
        Ok(())
    }

    /// Renders an atomic `0600` `600x450` RGB565 PNG capture into `~/.owo/global/captures/`
    /// (or validated `.png` caller `out_path`) and returns a validated [`CaptureResult`].
    pub fn capture(&mut self, req: &CaptureRequest) -> Result<CaptureResult, HwError> {
        let now = self.now_mono_ms();
        let _ = self.sweep_expired_and_apply(now)?;
        let owo_home = resolve_owo_home(self.owo_home.as_deref())?;
        self.capture_seq = self.capture_seq.saturating_add(1);
        self.leases
            .live_framebuffer()
            .capture_png(req, &owo_home, self.capture_seq)
    }

    /// Returns live simulator status & geometry (`owo hw sim`). When `launch == true` and no
    /// window or launched child is active, spawns `owo-hw-broker --sim-window --sim-attach`
    /// (reaping any exited child so zero zombies or conflicting `hw` registrations occur).
    pub fn sim_status_or_launch(&mut self, launch: bool) -> Result<SimStatusResult, HwError> {
        self.reap_launched_sim_child();
        let mut launched = false;
        let mut launched_pid = self.launched_sim_child.as_ref().map(Child::id);

        if launch && self.sim_bridge.is_none() && self.launched_sim_child.is_none() {
            let exe = std::env::current_exe().map_err(HwError::Io)?;
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("--sim-window").arg("--sim-attach");
            if let Some(ref sock) = self.socket_path {
                cmd.arg("--socket").arg(sock);
            }
            if let Some(ref home) = self.owo_home {
                cmd.arg("--owo-home").arg(home);
            }
            let child = cmd.spawn().map_err(HwError::Io)?;
            launched_pid = Some(child.id());
            self.launched_sim_child = Some(child);
            launched = true;
        }

        Ok(SimStatusResult {
            adapter_mode: self.adapter_mode.as_str().to_owned(),
            sim_window_active: self.sim_bridge.is_some() || self.launched_sim_child.is_some(),
            launched,
            launched_pid,
            virtual_pad: self.virtual_pad,
            virtual_terminal: self.virtual_terminal,
            layout: SimWindowLayout::canonical(),
            launch_command: "owo-hw-broker --sim-window".to_owned(),
        })
    }

    /// Dispatches one `service.call` action targeting `service_id = "hw"`.
    pub fn dispatch_action(
        &mut self,
        action: &str,
        arguments: &Map<String, Value>,
    ) -> Result<ActionDispatchOutcome, HwError> {
        let _metric = owo_ctl::metrics::span("hw", "hw.action").with_field("action", action);
        match action {
            "status" => {
                let res = to_json_map(&self.status())?;
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: false,
                    emitted_input_events: Vec::new(),
                })
            }
            "lease_acquire" => {
                let params: LeaseAcquireParams = from_json_map(arguments, "hw.lease_acquire")?;
                let (lease, tr) = self.lease_acquire(&params)?;
                let mut res = to_json_map(&lease)?;
                res.insert(
                    "active_tier_changed".into(),
                    Value::Bool(tr.active_tier_changed),
                );
                res.insert("audio_muted".into(), Value::Bool(self.leases.audio_muted()));
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: true,
                    emitted_input_events: Vec::new(),
                })
            }
            "lease_release" => {
                let params: LeaseReleaseParams = from_json_map(arguments, "hw.lease_release")?;
                let tr = self.lease_release(&params)?;
                let mut res = Map::new();
                res.insert(
                    "released".into(),
                    Value::Bool(!tr.released_lease_ids.is_empty()),
                );
                res.insert(
                    "active_tier_changed".into(),
                    Value::Bool(tr.active_tier_changed),
                );
                res.insert("shadow_resumed".into(), Value::Bool(tr.shadow_resumed));
                res.insert(
                    "new_active_tier".into(),
                    tr.new_active_tier
                        .map_or(Value::Null, |t| Value::from(t.as_u8())),
                );
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: true,
                    emitted_input_events: Vec::new(),
                })
            }
            "draw" => {
                let params: DrawRequestParams = from_json_map(arguments, "hw.draw")?;
                let outcome = self.draw(&params)?;
                let res = to_json_map(&outcome)?;
                // Infinite-Loop Guardrail #1: `hw.draw` ALWAYS returns empty `emitted_input_events`.
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: outcome.visible,
                    emitted_input_events: Vec::new(),
                })
            }
            "asset_upload" => {
                let params: AssetUploadParams = from_json_map(arguments, "hw.asset_upload")?;
                let outcome = self.asset_upload(params)?;
                let res = to_json_map(&outcome)?;
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: false,
                    emitted_input_events: Vec::new(),
                })
            }
            "tone" => {
                let params: ToneRequestParams = from_json_map(arguments, "hw.tone")?;
                let outcome = self.tone(&params)?;
                let res = to_json_map(&outcome)?;
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: false,
                    emitted_input_events: Vec::new(),
                })
            }
            "led" => {
                let params: LedRequestParams = from_json_map(arguments, "hw.led")?;
                let outcome = self.led(&params)?;
                let res = to_json_map(&outcome)?;
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: false,
                    emitted_input_events: Vec::new(),
                })
            }
            "request_permission" => {
                let params: RequestPermissionParams =
                    from_json_map(arguments, "hw.request_permission")?;
                let outcome = self.request_permission(&params)?;
                let res = to_json_map(&outcome)?;
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: true,
                    emitted_input_events: Vec::new(),
                })
            }
            "inject" => {
                let params: InjectBatchParams = from_json_map(arguments, "hw.inject")?;
                let was_awake = self.leases.display_awake();
                let outcome = self.inject(&params)?;
                let emitted = outcome.events_emitted.clone();
                let res = to_json_map(&outcome)?;
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: outcome.advanced_ms > 0
                        || self.leases.display_awake() != was_awake,
                    emitted_input_events: emitted,
                })
            }
            "capture" => {
                let req: CaptureRequest = from_json_map(arguments, "hw.capture")?;
                let cap = self.capture(&req)?;
                let res = to_json_map(&cap)?;
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: false,
                    emitted_input_events: Vec::new(),
                })
            }
            "sim" => {
                let params: SimRequestParams = from_json_map(arguments, "hw.sim")?;
                let res = to_json_map(&self.sim_status_or_launch(params.launch)?)?;
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: false,
                    emitted_input_events: Vec::new(),
                })
            }
            "wake" => {
                self.leases.set_display_awake(true);
                let state = self.display_active_state();
                let mut res = Map::new();
                res.insert("active".into(), Value::Bool(state.active));
                res.insert("display_awake".into(), Value::Bool(true));
                res.insert(
                    "terminal_connected".into(),
                    Value::Bool(state.terminal_connected),
                );
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: true,
                    emitted_input_events: Vec::new(),
                })
            }
            "sleep" => {
                self.leases.set_display_awake(false);
                let state = self.display_active_state();
                let mut res = Map::new();
                res.insert("active".into(), Value::Bool(state.active));
                res.insert("display_awake".into(), Value::Bool(false));
                res.insert(
                    "terminal_connected".into(),
                    Value::Bool(state.terminal_connected),
                );
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: true,
                    emitted_input_events: Vec::new(),
                })
            }
            other => Err(HwError::MethodNotFound(format!(
                "unknown hw action '{other}'"
            ))),
        }
    }

    fn sweep_expired_and_apply(&mut self, now_mono_ms: u64) -> Result<bool, HwError> {
        let exp_tr = self.leases.sweep_expired(now_mono_ms);
        self.apply_lease_transition(&exp_tr, now_mono_ms)
    }

    fn apply_lease_transition(
        &mut self,
        tr: &LeaseTransition,
        now_mono_ms: u64,
    ) -> Result<bool, HwError> {
        if !tr.active_tier_changed && tr.released_lease_ids.is_empty() {
            self.sync_audio_mute_wire(now_mono_ms)?;
            return Ok(false);
        }
        if !tr.resume_cmds.is_empty() {
            self.sync_terminal_assets(now_mono_ms)?;
            for cmd in &tr.resume_cmds {
                if let DrawCmd::BlitAsset { asset_blake3, .. } = cmd {
                    self.sync_asset_to_terminal(asset_blake3, now_mono_ms)?;
                }
            }
            let _ = self
                .terminal
                .submit_draw_cmds(&tr.resume_cmds, now_mono_ms)?;
        }
        self.sync_audio_mute_wire(now_mono_ms)?;
        self.sync_sim_window_frame();
        Ok(true)
    }

    fn sync_terminal_link_and_wire(&mut self, now_mono_ms: u64) -> Result<(), HwError> {
        let connected = self.terminal.is_connected();
        if self.terminal_link_up && !connected {
            self.terminal_asset_digests.clear();
            self.pending_asset_sync.clear();
            self.last_wire_audio_muted = false;
            self.pending_mute_sync = self.leases.audio_muted();
        }
        if !self.terminal_link_up && connected {
            self.terminal_asset_digests.clear();
            self.pending_asset_sync = self.psram.digests().into();
            self.pending_mute_sync = true;
        }
        self.terminal_link_up = connected;
        if !connected {
            return Ok(());
        }
        if !self.terminal.is_settled(now_mono_ms) {
            return Ok(());
        }
        self.sync_terminal_assets(now_mono_ms)?;
        if self.pending_mute_sync || self.leases.audio_muted() != self.last_wire_audio_muted {
            self.sync_audio_mute_wire(now_mono_ms)?;
        }
        Ok(())
    }

    fn sync_terminal_assets(&mut self, now_mono_ms: u64) -> Result<(), HwError> {
        if !self.terminal.is_connected() || !self.terminal.is_settled(now_mono_ms) {
            return Ok(());
        }
        // Truncated settle-queue uploads cannot complete after FIFO eviction. Drop them
        // and re-stream every host-cached digest before deferred blits flush.
        let _ = self.terminal.drop_pending_asset_packets();
        if self.pending_asset_sync.is_empty() && !self.psram.is_empty() {
            self.pending_asset_sync = self.psram.digests().into();
        }
        while let Some(digest) = self.pending_asset_sync.pop_front() {
            self.stream_asset_packets(&digest, now_mono_ms)?;
        }
        let _ = self.terminal.flush_settled(now_mono_ms)?;
        Ok(())
    }

    fn sync_asset_to_terminal(&mut self, digest: &str, now_mono_ms: u64) -> Result<(), HwError> {
        if !self.terminal.is_connected() {
            return Ok(());
        }
        if self.terminal_asset_digests.contains(digest) {
            return Ok(());
        }
        if !self.terminal.is_settled(now_mono_ms) {
            if !self
                .pending_asset_sync
                .iter()
                .any(|queued| queued == digest)
            {
                self.pending_asset_sync.push_back(digest.to_owned());
            }
            return Ok(());
        }
        self.stream_asset_packets(digest, now_mono_ms)
    }

    fn stream_asset_packets(&mut self, digest: &str, now_mono_ms: u64) -> Result<(), HwError> {
        if self.terminal_asset_digests.contains(digest) {
            return Ok(());
        }
        let Some(asset) = self.psram.get(digest) else {
            return Ok(());
        };
        let packets =
            encode_asset_upload_packets(digest, asset.width, asset.height, &asset.pixels_rgb565)?;
        if self.terminal.is_settled(now_mono_ms) {
            // Write immediately so a post-settle resync cannot flush deferred blits first.
            let _ = self
                .terminal
                .write_encoded_packets_now(packets, now_mono_ms)?;
            self.terminal_asset_digests.insert(digest.to_owned());
        } else {
            let _ = self.terminal.submit_encoded_packets(packets, now_mono_ms)?;
            if !self
                .pending_asset_sync
                .iter()
                .any(|queued| queued == digest)
            {
                self.pending_asset_sync.push_back(digest.to_owned());
            }
        }
        Ok(())
    }

    fn sync_audio_mute_wire(&mut self, now_mono_ms: u64) -> Result<(), HwError> {
        let muted = self.leases.audio_muted();
        if !self.terminal.is_connected() {
            self.pending_mute_sync = muted;
            self.last_wire_audio_muted = false;
            return Ok(());
        }
        if !self.terminal.is_settled(now_mono_ms) {
            self.pending_mute_sync = true;
            return Ok(());
        }
        if muted && (!self.last_wire_audio_muted || self.pending_mute_sync) {
            let stop = encode_audio_stop_cobs()?;
            let mute = encode_audio_set_mute_cobs(true, true)?;
            let _ = self
                .terminal
                .submit_encoded_packets(vec![stop, mute], now_mono_ms)?;
        } else if !muted && self.last_wire_audio_muted {
            let unmute = encode_audio_set_mute_cobs(false, true)?;
            let _ = self
                .terminal
                .submit_encoded_packets(vec![unmute], now_mono_ms)?;
        }
        self.last_wire_audio_muted = muted;
        self.pending_mute_sync = false;
        Ok(())
    }

    fn sync_sim_window_frame(&self) {
        if let Some(ref bridge) = self.sim_bridge {
            let rgba = if self.leases.active_tier().is_some() {
                self.leases.live_framebuffer().to_rgba8()
            } else {
                render_standby_hud_rgba()
            };
            bridge.publish_rgba_frame(rgba);
        }
    }

    fn reap_launched_sim_child(&mut self) {
        if let Some(ref mut child) = self.launched_sim_child {
            if let Ok(Some(_)) = child.try_wait() {
                self.launched_sim_child = None;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Live outbound-only `owod.sock` service runner & `--sim-attach` client loop
// ---------------------------------------------------------------------------

/// Runs `owo-hw-broker` as an outbound-only `owod.sock` product service (`service_id = "hw"`),
/// reconnecting via `owo_ctl::ProductDaemonRunner` on hub hangup/EOF or `hub.draining` and
/// exiting cleanly only on explicit shutdown (`shutdown` / `lifecycle.quit`) or fail-closed on
/// security/fatal errors.
pub fn run_owod_service_loop(
    socket_path: &Path,
    broker: Arc<Mutex<HwBroker>>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), HwError> {
    run_owod_service_loop_with_stop(socket_path, broker, &shutdown)
}

/// Same as [`run_owod_service_loop`], accepting any `&AtomicBool` shutdown flag.
pub fn run_owod_service_loop_with_stop(
    socket_path: &Path,
    broker: Arc<Mutex<HwBroker>>,
    shutdown: &AtomicBool,
) -> Result<(), HwError> {
    run_owod_service_loop_with_wake(socket_path, broker, shutdown, None)
}

/// Runs `owo-hw-broker` against `owod.sock` with automatic reconnection and an optional
/// async-signal-safe [`owo_ctl::WakePipe`] read descriptor for true `0 Hz` indefinite `kqueue`
/// waits (`EVFILT_READ` on `owod.sock` + `LeaseProcWatcher::kq_fd` + IOKit `IONotificationPort`).
pub fn run_owod_service_loop_with_wake(
    socket_path: &Path,
    broker: Arc<Mutex<HwBroker>>,
    shutdown: &AtomicBool,
    wake_fd: Option<RawFd>,
) -> Result<(), HwError> {
    let fatal_error: std::cell::RefCell<Option<HwError>> = std::cell::RefCell::new(None);
    let mut last_logged_err: Option<String> = None;
    let mut runner = ProductDaemonRunner::new_uptime(
        BackoffConfig::default(),
        0x4857_4252_u64 ^ u64::from(std::process::id()),
    )
    .with_socket_path(socket_path);

    let exit = runner.run(
        shutdown,
        || match connect_hw_session(socket_path, &broker) {
            Ok(session) => {
                last_logged_err = None;
                Ok(Some(session))
            }
            Err(HwError::Ctl(err)) => {
                let msg = err.to_string();
                if last_logged_err.as_deref() != Some(msg.as_str()) {
                    eprintln!("owo-hw-broker: hub connect/register failed (will retry): {msg}");
                    last_logged_err = Some(msg);
                }
                Err(err)
            }
            Err(err) => {
                *fatal_error.borrow_mut() = Some(err);
                Ok(None)
            }
        },
        |maybe_session| {
            let Some((mut stream, max_frame_bytes, mut published_state)) = maybe_session else {
                return SessionExit::Shutdown;
            };
            match serve_hw_session(
                &mut stream,
                max_frame_bytes,
                &mut published_state,
                &broker,
                shutdown,
                wake_fd,
            ) {
                Ok(session_exit) => session_exit,
                Err(HwError::Ctl(err)) if err.is_peer_closed() => SessionExit::Disconnected,
                Err(HwError::Ctl(err)) => SessionExit::Error(err),
                Err(err) => {
                    *fatal_error.borrow_mut() = Some(err);
                    SessionExit::Shutdown
                }
            }
        },
    );

    if let Some(err) = fatal_error.into_inner() {
        return Err(err);
    }
    if exit == RunnerExit::SecurityHalted {
        return Err(HwError::Ctl(CtlError::PeerAuth(
            runner.last_error().map_or_else(
                || "hub peer security check failed".to_owned(),
                ToString::to_string,
            ),
        )));
    }
    Ok(())
}

#[derive(Default)]
struct PublishedHwState {
    display_active: Option<DisplayActiveState>,
    permissions: Option<PermissionsState>,
    reported_input_monitoring: Option<&'static str>,
    pending_perm_report: Option<(u64, &'static str)>,
    perm_report_hold: Option<&'static str>,
    auth_online: bool,
    next_perm_report_id: u64,
}

impl PublishedHwState {
    fn publish_if_changed<W: io::Write>(
        &mut self,
        stream: &mut W,
        display: &DisplayActiveState,
        permissions: &PermissionsState,
        max_frame_bytes: usize,
    ) -> Result<(), HwError> {
        if !self
            .display_active
            .as_ref()
            .is_some_and(|prev| prev.semantic_eq(display))
        {
            let summary = if display.active {
                SummaryState::Working
            } else {
                SummaryState::Idle
            };
            publish_state_notify(
                stream,
                STATE_KEY_DISPLAY_ACTIVE,
                summary,
                display,
                max_frame_bytes,
            )?;
            self.display_active = Some(display.clone());
        }
        if !self
            .permissions
            .as_ref()
            .is_some_and(|prev| prev.semantic_eq(permissions))
        {
            let summary = if permissions.needs_attention() {
                SummaryState::Alert
            } else {
                SummaryState::Idle
            };
            publish_state_notify(
                stream,
                STATE_KEY_PERMISSIONS,
                summary,
                permissions,
                max_frame_bytes,
            )?;
            self.permissions = Some(permissions.clone());
        }
        self.report_input_monitoring_if_changed(stream, permissions, max_frame_bytes)?;
        Ok(())
    }

    fn report_input_monitoring_if_changed<W: io::Write>(
        &mut self,
        stream: &mut W,
        permissions: &PermissionsState,
        max_frame_bytes: usize,
    ) -> Result<(), HwError> {
        if !self.auth_online {
            return Ok(());
        }
        let Some(item) = permissions.items.first() else {
            return Ok(());
        };
        let status = match item.status {
            PermissionStatus::Granted => "granted",
            PermissionStatus::Denied => "denied",
            PermissionStatus::NotDetermined => "not_determined",
        };
        if self.reported_input_monitoring == Some(status) {
            return Ok(());
        }
        if self
            .pending_perm_report
            .is_some_and(|(_, pending)| pending == status)
        {
            return Ok(());
        }
        if self.perm_report_hold == Some(status) {
            return Ok(());
        }
        if self.next_perm_report_id == 0 {
            self.next_perm_report_id = 101;
        }
        let req_id = self.next_perm_report_id;
        self.next_perm_report_id = self.next_perm_report_id.saturating_add(2);
        let arguments = owo_ctl::tcc_gate::permissions::auth_perm_report_args(
            "dev.owo.hw-broker",
            "input_monitoring",
            status,
        );
        let argument_map = arguments.as_object().cloned().ok_or_else(|| {
            HwError::InvalidParams("auth.perm_report arguments must be a JSON object".into())
        })?;
        let call = ServiceCallParams {
            service_id: "auth".to_owned(),
            action: "perm_report".to_owned(),
            arguments: argument_map,
            timeout_ms: Some(2_000),
            call_stack: Vec::new(),
            deadline_unix_ms: None,
            idempotency_key: None,
            target_host: None,
            approval_token: None,
        };
        let env = Envelope::Req {
            id: req_id,
            method: "service.call".to_owned(),
            params: to_json_map(&call)?,
        };
        write_frame(stream, &env, max_frame_bytes)?;
        self.pending_perm_report = Some((req_id, status));
        Ok(())
    }

    fn note_perm_report_reply(&mut self, id: u64, ok: bool) {
        let Some((pending_id, status)) = self.pending_perm_report else {
            return;
        };
        if pending_id != id {
            return;
        }
        self.pending_perm_report = None;
        if ok {
            self.reported_input_monitoring = Some(status);
            self.perm_report_hold = None;
        } else {
            // Hold until the next inbound RPC so a rejected report cannot busy-loop idle serve.
            self.perm_report_hold = Some(status);
        }
    }

    fn clear_perm_report_hold(&mut self) {
        self.perm_report_hold = None;
    }
}

fn discover_auth_online(client: &mut CtlClient<std::os::unix::net::UnixStream>) -> bool {
    let Ok(resp) = client.call("service.discover", Map::new()) else {
        return false;
    };
    resp.get("products")
        .and_then(Value::as_array)
        .is_some_and(|products| {
            products.iter().any(|product| {
                product.get("service_id").and_then(Value::as_str) == Some("auth")
                    && product.get("online").and_then(Value::as_bool) == Some(true)
            })
        })
}

fn connect_hw_session(
    socket_path: &Path,
    broker: &Arc<Mutex<HwBroker>>,
) -> Result<(std::os::unix::net::UnixStream, usize, PublishedHwState), HwError> {
    let mut client = CtlClient::connect_with_policy(
        socket_path,
        Duration::from_secs(5),
        &PeerAuthPolicy::default(),
    )?;

    let pid = std::process::id().max(1);
    let hello = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Product,
        client: ClientIdentity {
            service_id: Some(HW_SERVICE_ID.to_owned()),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid,
            instance_id: format!("owo-hw-broker-{pid}"),
        },
        capabilities: vec![
            "commands".into(),
            "events.emit".into(),
            "state.publish".into(),
        ],
        features: vec![FEATURE_RPC_CANCEL.into()],
        required_features: Vec::new(),
    };
    let _ = client.handshake(&hello)?;

    let reg = RegisterParams {
        service_id: HW_SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid,
        host_id: None,
        capabilities: vec![
            "commands".into(),
            "events.emit".into(),
            "state.publish".into(),
        ],
        abilities: build_ability_manifest(),
        extra: Map::new(),
    };
    let reg_map = to_json_map(&reg)?;
    let _ = client.call("service.register", reg_map)?;

    let mut published = PublishedHwState {
        auth_online: discover_auth_online(&mut client),
        ..PublishedHwState::default()
    };
    if published.auth_online {
        let permissions = {
            let guard = broker
                .lock()
                .map_err(|_| HwError::Ctl(CtlError::LockPoisoned))?;
            guard.permissions_state()
        };
        if let Some(item) = permissions.items.first() {
            let status = match item.status {
                PermissionStatus::Granted => "granted",
                PermissionStatus::Denied => "denied",
                PermissionStatus::NotDetermined => "not_determined",
            };
            let arguments = owo_ctl::tcc_gate::permissions::auth_perm_report_args(
                "dev.owo.hw-broker",
                "input_monitoring",
                status,
            );
            let mut call = Map::new();
            call.insert("service_id".into(), Value::String("auth".into()));
            call.insert("action".into(), Value::String("perm_report".into()));
            call.insert("arguments".into(), arguments);
            call.insert("timeout_ms".into(), Value::from(2_000u64));
            if client.call("service.call", call).is_ok() {
                published.reported_input_monitoring = Some(status);
            }
        }
    }

    let max_frame_bytes = client.max_frame_bytes();
    let mut stream = client.into_inner();
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;

    // Publish initial `hw.display_active` and `hw:permissions` via one-way Notify to avoid any
    // interleaved-frame race.
    {
        let (initial_display, initial_perms) = {
            let guard = broker
                .lock()
                .map_err(|_| HwError::Ctl(CtlError::LockPoisoned))?;
            (guard.display_active_state(), guard.permissions_state())
        };
        published.publish_if_changed(
            &mut stream,
            &initial_display,
            &initial_perms,
            max_frame_bytes,
        )?;
    }

    Ok((stream, max_frame_bytes, published))
}

fn serve_hw_session(
    stream: &mut std::os::unix::net::UnixStream,
    max_frame_bytes: usize,
    published: &mut PublishedHwState,
    broker: &Arc<Mutex<HwBroker>>,
    shutdown: &AtomicBool,
    wake_fd: Option<RawFd>,
) -> Result<SessionExit, HwError> {
    const TOK_STREAM: usize = 1;
    const TOK_WAKE: usize = 2;
    const TOK_PROC_KQ: usize = 3;

    let mut reactor = EventReactor::new()?;
    let stream_fd = stream.as_raw_fd();
    reactor.register_read(stream_fd, TOK_STREAM)?;
    if let Some(wfd) = wake_fd {
        reactor.register_read(wfd, TOK_WAKE)?;
    }

    let proc_kq_fd = {
        let mut guard = broker
            .lock()
            .map_err(|_| HwError::Ctl(CtlError::LockPoisoned))?;
        guard.set_hotplug_waker(Some(reactor.waker()));
        guard.proc_watcher_kq_fd()
    };
    if let Some(kq_fd) = proc_kq_fd {
        reactor.register_read(kq_fd, TOK_PROC_KQ)?;
    }

    struct SessionReactorGuard<'a> {
        reactor: EventReactor,
        stream_fd: RawFd,
        active_wake_fd: Option<RawFd>,
        proc_kq_fd: Option<RawFd>,
        broker: &'a Arc<Mutex<HwBroker>>,
    }
    impl Drop for SessionReactorGuard<'_> {
        fn drop(&mut self) {
            if let Ok(mut guard) = self.broker.lock() {
                guard.set_hotplug_waker(None);
                guard.last_session_wakeups = self.reactor.wakeups();
            }
            let _ = self.reactor.deregister(self.stream_fd);
            if let Some(wfd) = self.active_wake_fd {
                let _ = self.reactor.deregister(wfd);
            }
            if let Some(kq_fd) = self.proc_kq_fd {
                let _ = self.reactor.deregister(kq_fd);
            }
        }
    }
    let mut reactor_guard = SessionReactorGuard {
        reactor,
        stream_fd,
        active_wake_fd: wake_fd,
        proc_kq_fd,
        broker,
    };

    let mut events: Vec<PollEvent> = Vec::with_capacity(8);
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(SessionExit::Shutdown);
        }
        let (pad_events, current_display, current_perms, wake_timeout) = {
            let mut guard = broker
                .lock()
                .map_err(|_| HwError::Ctl(CtlError::LockPoisoned))?;
            let (_, evs) = guard.tick(Duration::ZERO)?;
            (
                evs,
                guard.display_active_state(),
                guard.permissions_state(),
                guard.next_wake_timeout(),
            )
        };

        published.publish_if_changed(stream, &current_display, &current_perms, max_frame_bytes)?;
        for ev in pad_events {
            emit_pad_key_notify(stream, &ev, max_frame_bytes)?;
        }

        // Indefinite wait when a live wake FD is wired and no timer is active (`0 Hz` idle);
        // bounded fallback only for legacy `&AtomicBool`-only test harnesses (or closed wake pipe).
        let effective_timeout = if reactor_guard.active_wake_fd.is_some() {
            wake_timeout
        } else {
            let cap = Duration::from_millis(50);
            Some(wake_timeout.map_or(cap, |t| t.min(cap)))
        };

        reactor_guard
            .reactor
            .wait(&mut events, effective_timeout)
            .map_err(HwError::Ctl)?;

        let mut stream_readable = false;
        let mut stream_hangup = false;
        for ev in &events {
            if ev.token == TOK_WAKE {
                if let Some(wfd) = reactor_guard.active_wake_fd {
                    let _ = drain_wake_fd(wfd);
                    if ev.hangup {
                        let _ = reactor_guard.reactor.deregister(wfd);
                        reactor_guard.active_wake_fd = None;
                    }
                }
            } else if ev.token == TOK_STREAM {
                if ev.readable {
                    stream_readable = true;
                }
                if ev.hangup {
                    stream_hangup = true;
                }
            }
        }
        if shutdown.load(Ordering::Acquire) {
            return Ok(SessionExit::Shutdown);
        }
        if !stream_readable {
            if stream_hangup {
                return Ok(SessionExit::Disconnected);
            }
            continue;
        }

        let env = match owo_ctl::read_frame(stream, max_frame_bytes) {
            Ok(e) => e,
            Err(err) if err.is_peer_closed() => return Ok(SessionExit::Disconnected),
            Err(err) => return Err(HwError::Ctl(err)),
        };

        match env {
            Envelope::Ping { ts_ms } => {
                write_frame(stream, &Envelope::Pong { ts_ms }, max_frame_bytes)?;
            }
            Envelope::Notify {
                ref method,
                ref params,
                ..
            } if method == "hub.draining" => {
                return Ok(SessionExit::Draining {
                    reconnect_after_ms: parse_hub_draining_reconnect_ms(params),
                });
            }
            Envelope::Notify { ref method, .. } if method == "lifecycle.quit" => {
                return Ok(SessionExit::Shutdown);
            }
            Envelope::Pong { .. } | Envelope::Notify { .. } => {}
            Envelope::Req { id, method, params } => {
                if published.reported_input_monitoring.is_none()
                    && published.pending_perm_report.is_none()
                {
                    // Auth may have come online after hw registered; retry on the next inbound RPC.
                    published.auth_online = true;
                }
                published.clear_perm_report_hold();
                if method == "service.call" {
                    let action = params
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let arguments = match params.get("arguments") {
                        None | Some(Value::Null) => Map::new(),
                        Some(Value::Object(map)) => map.clone(),
                        Some(_) => {
                            let err = HwError::InvalidParams(
                                "service.call arguments must be a JSON object".into(),
                            );
                            write_frame(
                                stream,
                                &Envelope::ResErr {
                                    id,
                                    error: err.to_error_object(),
                                },
                                max_frame_bytes,
                            )?;
                            continue;
                        }
                    };

                    let (dispatch_res, post_display, post_perms) = {
                        let mut guard = broker
                            .lock()
                            .map_err(|_| HwError::Ctl(CtlError::LockPoisoned))?;
                        let res = guard.dispatch_action(&action, &arguments);
                        (res, guard.display_active_state(), guard.permissions_state())
                    };

                    // Always publish state deltas — even if an action errored after sweeping an expired lease!
                    published.publish_if_changed(
                        stream,
                        &post_display,
                        &post_perms,
                        max_frame_bytes,
                    )?;

                    match dispatch_res {
                        Ok(outcome) => {
                            for ev in &outcome.emitted_input_events {
                                emit_pad_key_notify(stream, ev, max_frame_bytes)?;
                            }
                            write_frame(
                                stream,
                                &Envelope::ResOk {
                                    id,
                                    result: outcome.result,
                                },
                                max_frame_bytes,
                            )?;
                        }
                        Err(err) => {
                            write_frame(
                                stream,
                                &Envelope::ResErr {
                                    id,
                                    error: err.to_error_object(),
                                },
                                max_frame_bytes,
                            )?;
                        }
                    }
                } else {
                    write_frame(
                        stream,
                        &Envelope::ResErr {
                            id,
                            error: owo_ctl::ErrorObject::new(
                                ErrorCode::MethodNotFound,
                                format!("owo-hw-broker does not handle direct method '{method}'"),
                            ),
                        },
                        max_frame_bytes,
                    )?;
                }
            }
            Envelope::ResOk { id, .. } => {
                published.note_perm_report_reply(id, true);
            }
            Envelope::ResErr { id, .. } => {
                published.note_perm_report_reply(id, false);
            }
            _ => {}
        }
    }
}

/// Runs a client-attached simulator worker (`--sim-attach`) against an already-running `hw`
/// service over `owod.sock`: forwards `K1`/`K2`/`K3` key edges via `service.call("hw", "inject")`,
/// polls `hw.status` / `hw.capture` to sync live `600x450` frames into `bridge`, answers `Ping`
/// with `Pong`, handles `hub.draining`, and survives transient RPC errors without closing the UI.
pub fn run_sim_attach_client_loop(
    socket_path: &Path,
    bridge: Arc<SimWindowBridge>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), HwError> {
    // Drop queued input on every disconnect, including handshake failure and clean EOF.
    struct Connection<'a>(&'a SimWindowBridge);
    impl Drop for Connection<'_> {
        fn drop(&mut self) {
            self.0.set_available(false);
            self.0.set_key_wake_fd(-1);
        }
    }
    let _connection = Connection(&bridge);
    let mut client = CtlClient::connect_with_policy(
        socket_path,
        Duration::from_secs(5),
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
            instance_id: format!("owo-hw-sim-attach-{pid}"),
        },
        capabilities: vec!["commands".into()],
        features: vec![FEATURE_RPC_CANCEL.into()],
        required_features: Vec::new(),
    })?;

    let max_frame_bytes = client.max_frame_bytes();
    let mut next_req_id = client.next_request_id();
    let mut stream = client.into_inner();
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;

    static SIM_ATTACH_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SIM_ATTACH_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let capture_tmp = TempFileCleanup(PathBuf::from(format!(
        "/tmp/owo-hw-sim-attach-{pid}-{seq}.png"
    )));
    let capture_tmp_str = capture_tmp.0.to_string_lossy().into_owned();

    let mut last_synced_frame_seq: Option<u64> = None;
    let mut last_had_active_lease = false;

    let key_wake = WakePipe::new().map_err(HwError::Ctl)?;
    bridge.set_key_wake_fd(key_wake.raw_write_fd());
    // `AtomicBool` has no wait primitive. Sample `shutdown` off the reactor so idle
    // sim-attach stays 0 Hz, then wake the key pipe within 50 ms of a stop flag.
    let watch_done = Arc::new(AtomicBool::new(false));
    let watch_handle = {
        let shutdown = Arc::clone(&shutdown);
        let watch_done = Arc::clone(&watch_done);
        let wake_fd = key_wake.raw_write_fd();
        thread::Builder::new()
            .name("owo-hw-sim-stop".to_owned())
            .spawn(move || {
                while !watch_done.load(Ordering::Acquire) {
                    if shutdown.load(Ordering::Acquire) {
                        owo_ctl::wake_raw_fd(wake_fd);
                        return;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            })
            .map_err(HwError::Io)?
    };
    struct StopWatch {
        done: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }
    impl Drop for StopWatch {
        fn drop(&mut self) {
            self.done.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
    let _stop_watch = StopWatch {
        done: watch_done,
        handle: Some(watch_handle),
    };
    let mut poller = FdPoller::new().map_err(HwError::Ctl)?;
    poller
        .register(stream.as_raw_fd(), 1, PollInterest::Readable)
        .map_err(HwError::Ctl)?;
    poller
        .register(key_wake.read_fd(), 2, PollInterest::Readable)
        .map_err(HwError::Ctl)?;
    let mut poll_events = Vec::new();

    let mut pending_sync = true;
    while !shutdown.load(Ordering::Acquire) && !bridge.is_shutdown() {
        // 1. Park on the hub socket and key wake pipe until a frame, hangup, or key edge arrives.
        let mut woke = pending_sync || bridge.has_pending_keys();
        if !woke {
            poll_events.clear();
            poller.wait(&mut poll_events, None).map_err(HwError::Ctl)?;
            for event in &poll_events {
                if event.hangup && event.token == 1 {
                    return Ok(());
                }
                if event.readable && event.token == 1 {
                    woke = true;
                    match owo_ctl::read_frame(&mut stream, max_frame_bytes) {
                        Ok(Envelope::Ping { ts_ms }) => {
                            write_frame(&mut stream, &Envelope::Pong { ts_ms }, max_frame_bytes)?;
                        }
                        Ok(Envelope::Notify { ref method, .. }) if method == "hub.draining" => {
                            return Ok(());
                        }
                        Ok(_) => {}
                        Err(err) if err.is_peer_closed() => return Ok(()),
                        Err(err) => return Err(HwError::Ctl(err)),
                    }
                }
                if event.readable && event.token == 2 {
                    woke = true;
                    drain_wake_fd(key_wake.read_fd());
                }
            }
        }

        // 2. Forward pending K1/K2/K3 press/release edges without crashing on transient RPC errors.
        let actions = bridge.drain_key_actions();
        if !actions.is_empty() {
            woke = true;
            let events: Vec<InjectEvent> = actions
                .into_iter()
                .map(|a| InjectEvent::HardwareKey {
                    key_id: a.key.as_str().to_owned(),
                    pressed: a.pressed,
                })
                .collect();
            let batch = InjectBatchParams {
                surface: Some(HW_SERVICE_ID.to_owned()),
                events,
                extra: Map::new(),
            };
            match sim_attach_hw_call(
                &mut stream,
                &mut next_req_id,
                max_frame_bytes,
                "inject",
                to_json_map(&batch)?,
            ) {
                Ok(SimAttachCall::Ok(_)) => {}
                Ok(SimAttachCall::Draining) => return Ok(()),
                Ok(SimAttachCall::RemoteError(err)) => {
                    eprintln!(
                        "owo-hw-broker sim-attach hw.inject transient error ({:?}): {}",
                        err.code, err.message
                    );
                }
                Err(err) => return Err(err),
            }
        }

        // 3. Sync `hw.capture` after a hub event, local key edge, or the initial attach.
        if woke {
            pending_sync = false;
            let status_map = match sim_attach_hw_call(
                &mut stream,
                &mut next_req_id,
                max_frame_bytes,
                "status",
                Map::new(),
            ) {
                Ok(SimAttachCall::Ok(map)) => map,
                Ok(SimAttachCall::Draining) => return Ok(()),
                Ok(SimAttachCall::RemoteError(err)) => {
                    if bridge.is_available() {
                        eprintln!("owo-hw-broker hw unavailable: {}", err.message);
                        bridge.set_available(false);
                    }
                    continue;
                }
                Err(err) => return Err(err),
            };

            bridge.set_available(true);
            let display_obj = status_obj_field(&status_map, "display_active");
            let frame_seq = display_obj
                .and_then(|d| d.get("frame_seq"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let has_active_lease = display_obj
                .and_then(|d| d.get("active_tier"))
                .is_some_and(|v| !v.is_null());

            if has_active_lease {
                if last_synced_frame_seq != Some(frame_seq) {
                    let cap_req = CaptureRequest {
                        surface: Some(HW_SERVICE_ID.to_owned()),
                        out_path: Some(capture_tmp_str.clone()),
                        width: Some(DISPLAY_WIDTH),
                        height: Some(DISPLAY_HEIGHT),
                        scale: Some(1.0),
                        include_layout_rects: false,
                        host_id: None,
                        extra: Map::new(),
                    };
                    match sim_attach_hw_call(
                        &mut stream,
                        &mut next_req_id,
                        max_frame_bytes,
                        "capture",
                        to_json_map(&cap_req)?,
                    ) {
                        Ok(SimAttachCall::Ok(cap_map)) => {
                            let png_path = cap_map
                                .get("png_path")
                                .and_then(Value::as_str)
                                .unwrap_or(&capture_tmp_str);
                            match fs::read(png_path)
                                .map_err(HwError::Io)
                                .and_then(|bytes| decode_rgba_png(&bytes))
                            {
                                Ok((w, h, rgba)) if w == DISPLAY_WIDTH && h == DISPLAY_HEIGHT => {
                                    bridge.publish_rgba_frame(rgba);
                                    last_synced_frame_seq = Some(frame_seq);
                                    last_had_active_lease = true;
                                }
                                Ok((w, h, _)) => {
                                    eprintln!(
                                        "owo-hw-broker sim-attach unexpected capture dimensions {w}x{h}"
                                    );
                                }
                                Err(err) => {
                                    eprintln!(
                                        "owo-hw-broker sim-attach capture decode error: {err}"
                                    );
                                }
                            }
                        }
                        Ok(SimAttachCall::Draining) => return Ok(()),
                        Ok(SimAttachCall::RemoteError(err)) => {
                            eprintln!(
                                "owo-hw-broker sim-attach hw.capture transient error ({:?}): {}",
                                err.code, err.message
                            );
                        }
                        Err(err) => return Err(err),
                    }
                }
            } else if last_had_active_lease {
                bridge.publish_rgba_frame(render_standby_hud_rgba());
                last_synced_frame_seq = None;
                last_had_active_lease = false;
            }
        }
    }
    Ok(())
}

struct TempFileCleanup(PathBuf);
impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

enum SimAttachCall {
    Ok(Map<String, Value>),
    RemoteError(owo_ctl::ErrorObject),
    Draining,
}

fn sim_attach_hw_call<S: io::Read + io::Write>(
    stream: &mut S,
    next_req_id: &mut u64,
    max_frame_bytes: usize,
    action: &str,
    arguments: Map<String, Value>,
) -> Result<SimAttachCall, HwError> {
    const MAX_INTERLEAVED_ENVELOPES: usize = 512;
    let call = ServiceCallParams {
        service_id: HW_SERVICE_ID.to_owned(),
        action: action.to_owned(),
        arguments,
        timeout_ms: Some(2_000),
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };
    let req_id = *next_req_id;
    *next_req_id = next_req_id.saturating_add(2);
    let env = Envelope::Req {
        id: req_id,
        method: "service.call".to_owned(),
        params: to_json_map(&call)?,
    };
    write_frame(stream, &env, max_frame_bytes)?;

    for _ in 0..=MAX_INTERLEAVED_ENVELOPES {
        match owo_ctl::read_frame(stream, max_frame_bytes) {
            Ok(Envelope::ResOk { id, result }) if id == req_id => {
                return Ok(SimAttachCall::Ok(result));
            }
            Ok(Envelope::ResErr { id, error }) if id == req_id => {
                return Ok(SimAttachCall::RemoteError(error));
            }
            Ok(Envelope::Ping { ts_ms }) => {
                write_frame(stream, &Envelope::Pong { ts_ms }, max_frame_bytes)?;
            }
            Ok(Envelope::Notify { ref method, .. }) if method == "hub.draining" => {
                return Ok(SimAttachCall::Draining);
            }
            Ok(Envelope::Notify { .. } | Envelope::Pong { .. }) => {}
            Ok(other) => {
                return Err(HwError::Ctl(CtlError::InvalidFrame(format!(
                    "unexpected envelope in sim-attach awaiting id {req_id}: {other:?}"
                ))));
            }
            Err(err) if err.is_peer_closed() => return Ok(SimAttachCall::Draining),
            Err(err) => return Err(HwError::Ctl(err)),
        }
    }
    Err(HwError::Ctl(CtlError::InvalidFrame(format!(
        "exceeded {MAX_INTERLEAVED_ENVELOPES} interleaved frames in sim-attach"
    ))))
}

fn status_obj_field<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    map.get(key).and_then(Value::as_object)
}

fn decode_rgba_png(png: &[u8]) -> Result<(u32, u32, Vec<u8>), HwError> {
    let decoded =
        owo_packs::decode_png_rgba(png).map_err(|err| HwError::PngEncoding(err.to_string()))?;
    Ok((decoded.width, decoded.height, decoded.rgba))
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn publish_state_notify<W: io::Write, T: Serialize>(
    stream: &mut W,
    key: &str,
    summary_state: SummaryState,
    payload: &T,
    max_frame_bytes: usize,
) -> Result<(), HwError> {
    let publish = StatePublishParams {
        service_id: HW_SERVICE_ID.to_owned(),
        key: key.to_owned(),
        summary_state: Some(summary_state),
        payload: to_json_map(payload)?,
        host_id: None,
    };
    let notify = Envelope::Notify {
        method: "state.publish".to_owned(),
        seq: None,
        ts_ms: None,
        params: to_json_map(&publish)?,
    };
    write_frame(stream, &notify, max_frame_bytes)?;
    Ok(())
}

fn emit_pad_key_notify<W: io::Write>(
    stream: &mut W,
    event: &PadKeyEvent,
    max_frame_bytes: usize,
) -> Result<(), HwError> {
    let emit = EventEmitParams {
        topic: EVENT_TOPIC_INPUT_KEY.to_owned(),
        source_service: HW_SERVICE_ID.to_owned(),
        payload: to_json_map(event)?,
        hub_epoch: None,
        seq: None,
        origin_host: None,
        hop_count: None,
    };
    let notify = Envelope::Notify {
        method: "events.emit".to_owned(),
        seq: None,
        ts_ms: None,
        params: to_json_map(&emit)?,
    };
    write_frame(stream, &notify, max_frame_bytes)?;
    Ok(())
}

fn to_json_map<T: Serialize>(value: &T) -> Result<Map<String, Value>, HwError> {
    let v = serde_json::to_value(value)
        .map_err(|err| HwError::InvalidParams(format!("serialize json object: {err}")))?;
    match v {
        Value::Object(map) => Ok(map),
        _ => Err(HwError::InvalidParams(
            "serialized payload must be a JSON object".into(),
        )),
    }
}

fn from_json_map<T: for<'de> Deserialize<'de>>(
    map: &Map<String, Value>,
    label: &str,
) -> Result<T, HwError> {
    serde_json::from_value(Value::Object(map.clone()))
        .map_err(|err| HwError::InvalidParams(format!("invalid {label} params: {err}")))
}

/// Renders a crisp, neutral, domain-blind diagnostic test pattern onto a `600x450` virtual
/// hardware broker and captures an atomic `0600` PNG (used by `--headless-capture` & proof runs).
pub fn run_headless_self_capture(
    out_path: Option<String>,
    owo_home: Option<PathBuf>,
) -> Result<CaptureResult, HwError> {
    let clock = Arc::new(UptimeClock::new());
    let cfg = HwBrokerConfig {
        virtual_pad: true,
        virtual_terminal: true,
        sim_window: false,
        owo_home,
        socket_path: None,
        psram_budget_bytes: DEFAULT_PSRAM_BUDGET_BYTES,
        live_os_proc_watch: false,
    };
    let mut broker = HwBroker::new(cfg, clock)?;
    let _ = broker.advance_ms(USB_SETTLE_DELAY_MS + 10);

    let pid = i32::try_from(std::process::id()).unwrap_or(1).max(1);
    let (lease, _) = broker.lease_acquire(&LeaseAcquireParams {
        tier: 0,
        owner_id: "hw-self-capture".to_owned(),
        owner_pid: pid,
        pidversion: 1,
        ttl_ms: 10_000,
        audio_policy: crate::lease::AudioPolicy::Allow,
    })?;

    let bg = crate::hash::rgb8_to_rgb565(18, 22, 32);
    let panel = crate::hash::rgb8_to_rgb565(30, 36, 52);
    let accent = crate::hash::rgb8_to_rgb565(94, 234, 212);
    let amber = crate::hash::rgb8_to_rgb565(251, 191, 36);
    let text_hi = crate::hash::rgb8_to_rgb565(241, 245, 249);
    let text_dim = crate::hash::rgb8_to_rgb565(148, 163, 184);

    let mut sprite = Vec::with_capacity(16 * 16);
    for y in 0..16u16 {
        for x in 0..16u16 {
            sprite.push(if ((x / 4) + (y / 4)) % 2 == 0 {
                accent
            } else {
                panel
            });
        }
    }
    let asset = broker.asset_upload(AssetUploadParams {
        width: 16,
        height: 16,
        pixels_rgb565: sprite,
    })?;

    let _ = broker.draw(&DrawRequestParams {
        lease_id: lease.lease_id,
        commands: vec![
            DrawCmd::Clear { color_rgb565: bg },
            DrawCmd::FillRect {
                x: 20,
                y: 20,
                width: (DISPLAY_WIDTH - 40) as u16,
                height: 64,
                color_rgb565: panel,
            },
            DrawCmd::DrawRect {
                x: 20,
                y: 20,
                width: (DISPLAY_WIDTH - 40) as u16,
                height: 64,
                color_rgb565: accent,
                stroke_px: 2,
            },
            DrawCmd::DrawText {
                x: 36,
                y: 38,
                text: "OWO HARDWARE BROKER 600X450 RGB565".to_owned(),
                color_rgb565: text_hi,
                scale: Some(2),
            },
            DrawCmd::FillRect {
                x: 20,
                y: 104,
                width: 270,
                height: 180,
                color_rgb565: panel,
            },
            DrawCmd::DrawRect {
                x: 20,
                y: 104,
                width: 270,
                height: 180,
                color_rgb565: text_dim,
                stroke_px: 1,
            },
            DrawCmd::DrawText {
                x: 34,
                y: 122,
                text: "TERMINAL VID 0X303A\nSETTLE 250MS COBS <2KB\nPSRAM BLAKE3 CACHED".to_owned(),
                color_rgb565: accent,
                scale: Some(1),
            },
            DrawCmd::BlitAsset {
                asset_blake3: asset.asset_blake3,
                x: 34,
                y: 196,
                src_x: None,
                src_y: None,
                width: None,
                height: None,
            },
            DrawCmd::FillRect {
                x: 310,
                y: 104,
                width: 270,
                height: 180,
                color_rgb565: panel,
            },
            DrawCmd::DrawRect {
                x: 310,
                y: 104,
                width: 270,
                height: 180,
                color_rgb565: amber,
                stroke_px: 1,
            },
            DrawCmd::DrawText {
                x: 324,
                y: 122,
                text: "PAD VID 0X1209 0XFF60\nKEYS K1 K2 K3 READY\nLEASE TIER 0 ACTIVE".to_owned(),
                color_rgb565: amber,
                scale: Some(1),
            },
            DrawCmd::FillRect {
                x: 20,
                y: 304,
                width: (DISPLAY_WIDTH - 40) as u16,
                height: 126,
                color_rgb565: panel,
            },
            DrawCmd::DrawRect {
                x: 20,
                y: 304,
                width: (DISPLAY_WIDTH - 40) as u16,
                height: 126,
                color_rgb565: accent,
                stroke_px: 1,
            },
            DrawCmd::DrawText {
                x: 36,
                y: 326,
                text: "4-TIER LEASE STACK: 3 OVERLAY > 2 INTERACTIVE > 1 AMBIENT > 0 FALLBACK"
                    .to_owned(),
                color_rgb565: text_hi,
                scale: Some(1),
            },
            DrawCmd::DrawText {
                x: 36,
                y: 356,
                text: "ZONE B1 ZERO-NETWORK | 0-RTT SHADOW BUFFER RESUME | EVFILT_PROC".to_owned(),
                color_rgb565: text_dim,
                scale: Some(1),
            },
            DrawCmd::Present,
        ],
    })?;

    let req = CaptureRequest {
        surface: Some(HW_SERVICE_ID.to_owned()),
        out_path,
        width: Some(DISPLAY_WIDTH),
        height: Some(DISPLAY_HEIGHT),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    };
    broker.capture(&req)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_rgba_png_round_trips_and_rejects_corrupt_input() -> Result<(), HwError> {
        let mut rgba = vec![0u8; 4 * 3 * 4];
        for (idx, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (idx as u8).wrapping_mul(17);
            px[1] = (idx as u8).wrapping_mul(31);
            px[2] = (idx as u8).wrapping_mul(53);
            px[3] = 255;
        }
        let png = crate::hash::encode_rgba_png(4, 3, &rgba)?;
        let (w, h, decoded) = decode_rgba_png(&png)?;
        assert_eq!((w, h), (4, 3));
        assert_eq!(decoded, rgba);

        assert!(decode_rgba_png(b"not-a-png").is_err());
        Ok(())
    }

    #[test]
    fn permissions_state_mirrors_canonical_items_and_compat_permissions() -> Result<(), HwError> {
        let clock = Arc::new(owo_ctl::UptimeClock);
        let broker = HwBroker::with_transports(
            AdapterMode::HeadlessVirtual,
            clock,
            Box::new(VirtualPadTransport::new("test-pad")),
            Box::new(VirtualTerminalTransport::new("test-term")),
            None,
            DEFAULT_PSRAM_BUDGET_BYTES,
            false,
            1_000,
        )?;
        let state = broker.permissions_state();
        let json =
            serde_json::to_value(&state).map_err(|err| HwError::InvalidParams(err.to_string()))?;
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.permissions.len(), 1);
        assert_eq!(json["items"][0]["id"], json["permissions"][0]["id"]);
        assert_eq!(json["items"][0]["label"], json["permissions"][0]["label"]);
        assert_eq!(json["items"][0]["status"], json["permissions"][0]["status"]);
        assert_eq!(
            json["items"][0]["settings_url"],
            json["permissions"][0]["settings_url"]
        );
        assert_eq!(
            json["items"][0]["requires_restart"],
            json["permissions"][0]["requires_restart"]
        );
        assert!(json["permissions"][0].get("checked_at_unix_ms").is_none());
        Ok(())
    }
}
