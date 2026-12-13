//! Buddy-blind, `display.mode`-blind `HwBroker` state machine and live `owod.sock` service
//! runner (`service_id = "hw"`, `CHARTER.md` §§6, 9).
//!
//! Enforces Infinite-Loop Guardrail #1 structurally: `hw.draw` is strictly one-way output and
//! never emits `hw.input.*` events.

use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use owo_ctl::{
    AbilityManifest, CaptureRequest, CaptureResult, ClientIdentity, Clock, CommandSpec, CtlClient,
    CtlError, DrawCmd, Envelope, ErrorCode, EventEmitParams, EventSpec, FEATURE_RPC_CANCEL,
    HelloParams, InjectBatchParams, InjectEvent, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION,
    PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR, PeerAuthPolicy, PeerRole, PollInterest,
    RegisterParams, RiskTier, ServiceCallParams, StatePublishParams, SummaryState, SurfaceSpec,
    UptimeClock, wait_ready, write_frame,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::cobs::{
    AssetUploadOutcome, DEFAULT_PSRAM_BUDGET_BYTES, PsramAssetCache, encode_draw_batch_cobs,
};
use crate::error::HwError;
use crate::framebuffer::{DISPLAY_HEIGHT, DISPLAY_WIDTH, Rgb565Framebuffer, resolve_owo_home};
use crate::lease::{
    DisplayActiveState, LeaseAcquireParams, LeaseOwnerIdentity, LeaseTransition, SurfaceLease,
    SurfaceLeaseStack,
};
use crate::sim_window::{SimWindowBridge, SimWindowLayout};
use crate::usb::{
    PadActor, PadKey, PadKeyEvent, PadTransport, RealUsbPadTransport, RealUsbTerminalTransport,
    TerminalActor, TerminalSubmitOutcome, TerminalTransport, USB_SETTLE_DELAY_MS,
    USB_VID_OWO_PAD, USB_VID_OWO_TERMINAL, VirtualPadTransport, VirtualTerminalTransport,
};

/// Registered service identifier on `owod`.
pub const HW_SERVICE_ID: &str = "hw";

/// Retained `StateTable` key published by `owo-hw-broker`.
pub const STATE_KEY_DISPLAY_ACTIVE: &str = "hw.display_active";

/// Event topic emitted on `owod` `EventBus` for hardware pad key presses/releases/chords.
pub const EVENT_TOPIC_INPUT_KEY: &str = "hw.input.key";

/// Hardware adapter mode selected at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterMode {
    /// Adapter 1: Real USB (`OwO Pad` `VID 0x1209` + `OwO Terminal` `VID 0x303A`).
    RealUsb,
    /// Adapter 2: Headless Virtual (`--virtual-pad --virtual-terminal` + `hw.inject`/`hw.capture`).
    HeadlessVirtual,
    /// Adapter 3: Live Virtual Hardware Simulator Window (`owo hw sim` / `--sim-window`).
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

/// Result of `hw.inject` batch execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InjectOutcome {
    pub events_emitted: Vec<PadKeyEvent>,
    pub advanced_ms: u64,
    pub end_clock_ms: u64,
}

/// Optional parameters for `hw.sim` (`owo hw sim [--launch]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimRequestParams {
    #[serde(default)]
    pub launch: bool,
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
                "inject",
                "Inject deterministic in-process virtual hardware pad keys/chords and clock steps.",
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
                "Inspect or launch the live 600x450 virtual hardware simulator window.",
                RiskTier::Write,
                true,
            ),
        ],
        events: vec![EventSpec {
            topic: EVENT_TOPIC_INPUT_KEY.to_owned(),
            description: "Hardware pad key press, release, and <=60ms chord event.".to_owned(),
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

/// Core 100% buddy-blind and `display.mode`-blind hardware broker orchestrating:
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
    sim_bridge: Option<Arc<SimWindowBridge>>,
    launched_sim_child: Option<Child>,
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

        let pad_transport: Box<dyn PadTransport> = if config.sim_window {
            Box::new(VirtualPadTransport::new("sim-window-pad"))
        } else if config.virtual_pad {
            Box::new(VirtualPadTransport::new("virtual-pad"))
        } else {
            Box::new(RealUsbPadTransport::new())
        };

        let term_transport: Box<dyn TerminalTransport> = if config.sim_window {
            Box::new(VirtualTerminalTransport::new("sim-window-terminal"))
        } else if config.virtual_terminal {
            Box::new(VirtualTerminalTransport::new("virtual-terminal"))
        } else {
            Box::new(RealUsbTerminalTransport::new())
        };

        let mut broker = Self::with_transports(
            adapter_mode,
            clock,
            pad_transport,
            term_transport,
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
    /// implementations.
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
        let virtual_pad = adapter_mode != AdapterMode::RealUsb && pad_transport.is_connected();
        let virtual_terminal =
            adapter_mode != AdapterMode::RealUsb && term_transport.is_connected();
        Ok(Self {
            adapter_mode,
            virtual_pad,
            virtual_terminal,
            clock,
            clock_offset_ms: 0,
            last_draw_mono_ms: connected_at_ms,
            pad: PadActor::new(pad_transport),
            terminal: TerminalActor::new(term_transport, connected_at_ms),
            leases: SurfaceLeaseStack::new(live_os_proc_watch)?,
            psram: PsramAssetCache::new(psram_budget_bytes),
            owo_home,
            socket_path: None,
            capture_seq: 0,
            sim_bridge: None,
            launched_sim_child: None,
        })
    }

    /// Attaches a [`SimWindowBridge`] so every visible frame updates the live macOS simulator
    /// window and every `K1`/`K2`/`K3` button click feeds the pad actor.
    pub fn attach_sim_bridge(&mut self, bridge: Arc<SimWindowBridge>) {
        bridge.publish_rgba_frame(self.leases.live_framebuffer().to_rgba8());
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

    /// Builds the current `hw.display_active` state projection.
    #[must_use]
    pub fn display_active_state(&self) -> DisplayActiveState {
        self.leases.display_active_state()
    }

    /// Returns adaptive poll interval (`16 ms` active / `250 ms` completely idle).
    #[must_use]
    pub fn recommended_poll_timeout(&self) -> Duration {
        if self.sim_bridge.is_some()
            || self.pad.is_connected()
            || self.leases.active_tier().is_some()
        {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(250)
        }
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
            display_active: self.leases.display_active_state(),
            leases: self.leases.list_leases(),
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

        // 3. Flush settled terminal queue & update idle ±2px/60s burn-in shift.
        let _ = self.terminal.flush_settled(now)?;
        let idle_ms = now.saturating_sub(self.last_draw_mono_ms);
        self.leases.update_active_burn_in_shift(idle_ms);

        // 4. Unconditional Pad heartbeat (sets firmware fallback flag on disconnect) + sim clicks.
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

        Ok((state_dirty, key_events))
    }

    /// Handles a manual owner-exit signal (for deterministic synthetic-PID tests).
    pub fn handle_owner_exit(&mut self, owner: LeaseOwnerIdentity) -> Result<LeaseTransition, HwError> {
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

    /// Uploads an RGB565 asset into the BLAKE3 PSRAM cache.
    pub fn asset_upload(&mut self, params: AssetUploadParams) -> Result<AssetUploadOutcome, HwError> {
        self.psram
            .upload_rgb565(params.width, params.height, params.pixels_rgb565)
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
        let encoded_packets = encode_draw_batch_cobs(&params.commands)?;

        let visible =
            self.leases
                .apply_draw(&params.lease_id, &params.commands, &mut self.psram)?;
        self.last_draw_mono_ms = now;

        let terminal_outcome = if visible {
            let outcome = self
                .terminal
                .submit_encoded_packets(encoded_packets, now)?;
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
                    let _ = self.terminal.flush_settled(now)?;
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
            "inject" => {
                let params: InjectBatchParams = from_json_map(arguments, "hw.inject")?;
                let outcome = self.inject(&params)?;
                let emitted = outcome.events_emitted.clone();
                let res = to_json_map(&outcome)?;
                Ok(ActionDispatchOutcome {
                    result: res,
                    state_dirty: outcome.advanced_ms > 0,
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
            other => Err(HwError::MethodNotFound(format!("unknown hw action '{other}'"))),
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
            return Ok(false);
        }
        if !tr.resume_cmds.is_empty() {
            let _ = self.terminal.submit_draw_cmds(&tr.resume_cmds, now_mono_ms)?;
        }
        self.sync_sim_window_frame();
        Ok(true)
    }

    fn sync_sim_window_frame(&self) {
        if let Some(ref bridge) = self.sim_bridge {
            bridge.publish_rgba_frame(self.leases.live_framebuffer().to_rgba8());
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
/// registering its `AbilityManifest`, publishing `hw.display_active`, forwarding `hw.input.key`,
/// and answering `service.call` RPCs until `shutdown` is set or the peer closes cleanly.
pub fn run_owod_service_loop(
    socket_path: &Path,
    broker: Arc<Mutex<HwBroker>>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), HwError> {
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

    let max_frame_bytes = client.max_frame_bytes();
    let mut stream = client.into_inner();
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;

    // Publish initial `hw.display_active` via one-way Notify to avoid any interleaved-frame race.
    let mut last_published_state: Option<DisplayActiveState> = None;
    {
        let initial_snap = broker
            .lock()
            .map_err(|_| HwError::Ctl(CtlError::LockPoisoned))?
            .display_active_state();
        publish_display_state_if_changed(
            &mut stream,
            &initial_snap,
            &mut last_published_state,
            max_frame_bytes,
        )?;
    }

    while !shutdown.load(Ordering::Acquire) {
        let (pad_events, current_state, poll_timeout) = {
            let mut guard = broker
                .lock()
                .map_err(|_| HwError::Ctl(CtlError::LockPoisoned))?;
            let (_, events) = guard.tick(Duration::ZERO)?;
            (
                events,
                guard.display_active_state(),
                guard.recommended_poll_timeout(),
            )
        };

        publish_display_state_if_changed(
            &mut stream,
            &current_state,
            &mut last_published_state,
            max_frame_bytes,
        )?;
        for ev in pad_events {
            emit_pad_key_notify(&mut stream, &ev, max_frame_bytes)?;
        }

        match wait_ready(stream.as_raw_fd(), PollInterest::Readable, poll_timeout) {
            Ok(ready) if ready.readable => {}
            Ok(ready) if ready.hangup => return Ok(()),
            Ok(_) => continue,
            Err(err) => return Err(HwError::Ctl(err)),
        }

        let env = match owo_ctl::read_frame(&mut stream, max_frame_bytes) {
            Ok(e) => e,
            Err(CtlError::Io { ref source, .. })
                if matches!(
                    source.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ) =>
            {
                return Ok(());
            }
            Err(err) => return Err(HwError::Ctl(err)),
        };

        match env {
            Envelope::Ping { ts_ms } => {
                write_frame(&mut stream, &Envelope::Pong { ts_ms }, max_frame_bytes)?;
            }
            Envelope::Pong { .. } | Envelope::Notify { .. } => {}
            Envelope::Req { id, method, params } => {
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
                                &mut stream,
                                &Envelope::ResErr {
                                    id,
                                    error: err.to_error_object(),
                                },
                                max_frame_bytes,
                            )?;
                            continue;
                        }
                    };

                    let (dispatch_res, post_state) = {
                        let mut guard = broker
                            .lock()
                            .map_err(|_| HwError::Ctl(CtlError::LockPoisoned))?;
                        let res = guard.dispatch_action(&action, &arguments);
                        (res, guard.display_active_state())
                    };

                    // Always publish state deltas — even if an action errored after sweeping an expired lease!
                    publish_display_state_if_changed(
                        &mut stream,
                        &post_state,
                        &mut last_published_state,
                        max_frame_bytes,
                    )?;

                    match dispatch_res {
                        Ok(outcome) => {
                            for ev in &outcome.emitted_input_events {
                                emit_pad_key_notify(&mut stream, ev, max_frame_bytes)?;
                            }
                            write_frame(
                                &mut stream,
                                &Envelope::ResOk {
                                    id,
                                    result: outcome.result,
                                },
                                max_frame_bytes,
                            )?;
                        }
                        Err(err) => {
                            write_frame(
                                &mut stream,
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
                        &mut stream,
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
            Envelope::ResOk { .. } | Envelope::ResErr { .. } => {}
            _ => {}
        }
    }

    Ok(())
}

/// Runs a client-attached simulator worker (`--sim-attach`) against an already-running `hw`
/// service over `owod.sock`: forwards `K1`/`K2`/`K3` button clicks via `service.call("hw", "inject")`
/// without registering a duplicate `service_id = "hw"`.
pub fn run_sim_attach_client_loop(
    socket_path: &Path,
    bridge: Arc<SimWindowBridge>,
    shutdown: Arc<AtomicBool>,
) -> Result<(), HwError> {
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

    while !shutdown.load(Ordering::Acquire) && !bridge.is_shutdown() {
        let actions = bridge.drain_key_actions();
        if !actions.is_empty() {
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
            let call = ServiceCallParams {
                service_id: HW_SERVICE_ID.to_owned(),
                action: "inject".to_owned(),
                arguments: to_json_map(&batch)?,
                timeout_ms: Some(2_000),
                call_stack: Vec::new(),
                deadline_unix_ms: None,
                idempotency_key: None,
                target_host: None,
                approval_token: None,
            };
            let _ = client.call("service.call", to_json_map(&call)?)?;
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    Ok(())
}

fn publish_display_state_if_changed<W: io::Write>(
    stream: &mut W,
    state: &DisplayActiveState,
    last_published: &mut Option<DisplayActiveState>,
    max_frame_bytes: usize,
) -> Result<(), HwError> {
    if last_published.as_ref() == Some(state) {
        return Ok(());
    }
    let publish = StatePublishParams {
        service_id: HW_SERVICE_ID.to_owned(),
        key: STATE_KEY_DISPLAY_ACTIVE.to_owned(),
        summary_state: Some(if state.active {
            SummaryState::Working
        } else {
            SummaryState::Idle
        }),
        payload: to_json_map(state)?,
        host_id: None,
    };
    let notify = Envelope::Notify {
        method: "state.publish".to_owned(),
        seq: None,
        ts_ms: None,
        params: to_json_map(&publish)?,
    };
    write_frame(stream, &notify, max_frame_bytes)?;
    *last_published = Some(state.clone());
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
