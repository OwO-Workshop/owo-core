//! Single Clock-driven Mux coordinator returning typed [`MuxEffects`].
//!
//! AppKit, headless, and `owod` adapters apply [`HostEffect`] and [`ControlEffect`]
//! values. They do not reach through [`crate::shell::BoringShell`].

use owo_ctl::{Clock, InjectBatchParams};

use crate::audio_queue::AudioOutputBackend;
use crate::caffeine::Mode as CaffeineMode;
use crate::monitor_wire::MonitorAction;
use crate::render_target::{MuxRenderTarget, RenderError};
use crate::runtime_bridge::MuxRuntime;
use crate::shell::{
    AuthShellAction, BuddyShellAction, ConfigUndoAction, HelperApprovalAction, MuxBuddyEvent,
    PtyShellAction, ShellInjectOutcome, SpeakShellAction,
};

/// Host-side work produced by one coordinator transition.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEffect {
    ActivateExternalApp { pid: u32 },
    ClipboardCopy { text: String },
    HyperlinkOpen {
        url: String,
        row: u16,
        column: u16,
        session: String,
    },
    LiveRefresh,
    TerminalGridResize { cols: u16, rows: u16 },
    ReloadBinary,
    Shutdown,
    AudioCue { name: String },
    Caffeine { mode: CaffeineMode },
    PresentScene,
}

/// Control-plane work produced by one coordinator transition.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlEffect {
    Pty(PtyShellAction),
    Auth(AuthShellAction),
    Buddy(BuddyShellAction),
    Monitor(MonitorAction),
    Speak(SpeakShellAction),
    HelperApproval(HelperApprovalAction),
    ConfigUndo(ConfigUndoAction),
    MuxBuddy(MuxBuddyEvent),
    Refresh,
    WorkspaceRestore,
}

/// Wake hint returned with every [`MuxEffects`] batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WakeHint {
    #[default]
    Idle,
    Dirty,
    PtyActivity,
}

/// Typed effects from one [`MuxController`] transition.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MuxEffects {
    pub host: Vec<HostEffect>,
    pub control: Vec<ControlEffect>,
    pub wake: WakeHint,
}

impl MuxEffects {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.host.is_empty() && self.control.is_empty() && self.wake == WakeHint::Idle
    }
}

/// Shared host-effect execution seam implemented by live AppKit (`main.rs`) and headless/test
/// (`runtime_bridge.rs` / `control_parity`) adapters so every host effect executes once through
/// one canonical drain.
pub trait HostEffectExecutor {
    fn execute_host_effect(&mut self, effect: HostEffect);
}

/// Deterministic recording [`HostEffectExecutor`] sink for headless `mux.inject` and Tier 5 tests.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RecordingHostEffectExecutor {
    pub executed: Vec<HostEffect>,
}

impl RecordingHostEffectExecutor {
    #[must_use]
    pub fn new() -> Self {
        Self {
            executed: Vec::new(),
        }
    }

    #[must_use]
    pub fn external_activations(&self) -> Vec<u32> {
        self.executed
            .iter()
            .filter_map(|effect| match effect {
                HostEffect::ActivateExternalApp { pid } => Some(*pid),
                _ => None,
            })
            .collect()
    }
}

impl HostEffectExecutor for RecordingHostEffectExecutor {
    fn execute_host_effect(&mut self, effect: HostEffect) {
        self.executed.push(effect);
    }
}

/// Production headless [`HostEffectExecutor`] used by `owo-mux --headless` so `mux.inject`
/// drains typed [`HostEffect`] queues through the same [`MuxController`] seam without stealing
/// OS focus or touching AppKit.
#[derive(Debug, Default)]
pub struct HeadlessHostEffectExecutor;

impl HostEffectExecutor for HeadlessHostEffectExecutor {
    fn execute_host_effect(&mut self, _effect: HostEffect) {}
}

/// Clock-driven coordinator owning UI, session, and host-effect collection.
pub struct MuxController<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> {
    runtime: MuxRuntime<T, C, B>,
}

impl<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> MuxController<T, C, B> {
    #[must_use]
    pub fn new(runtime: MuxRuntime<T, C, B>) -> Self {
        Self { runtime }
    }

    #[must_use]
    pub fn runtime(&self) -> &MuxRuntime<T, C, B> {
        &self.runtime
    }

    pub fn runtime_mut(&mut self) -> &mut MuxRuntime<T, C, B> {
        &mut self.runtime
    }

    #[must_use]
    pub fn into_runtime(self) -> MuxRuntime<T, C, B> {
        self.runtime
    }

    /// Injects a host input batch and returns the typed effects adapters must apply.
    pub fn handle_input(
        &mut self,
        batch: &InjectBatchParams,
        width: u32,
        height: u32,
        auto_repeat: bool,
    ) -> Result<(ShellInjectOutcome, MuxEffects), RenderError> {
        let outcome =
            Self::apply_window_input(&mut self.runtime, batch, width, height, auto_repeat)?;
        let mut effects = self.collect_effects();
        if !outcome.dispatched.is_empty() {
            effects.wake = WakeHint::Dirty;
        }
        Ok((outcome, effects))
    }

    /// AppKit / headless input seam. Adapters collect host or control effects separately.
    pub fn apply_window_input(
        runtime: &mut MuxRuntime<T, C, B>,
        batch: &InjectBatchParams,
        width: u32,
        height: u32,
        auto_repeat: bool,
    ) -> Result<ShellInjectOutcome, RenderError> {
        runtime.inject_window_input(batch, width, height, auto_repeat)
    }

    /// Headless `mux.inject` seam against canonical Variant `#16` geometry.
    pub fn apply_inject(
        runtime: &mut MuxRuntime<T, C, B>,
        batch: &InjectBatchParams,
    ) -> Result<ShellInjectOutcome, RenderError> {
        runtime.inject(batch)
    }

    /// Single-entry host-effect drain shared by AppKit and headless adapters.
    pub fn drain_host_effects_with<E: HostEffectExecutor + ?Sized>(
        runtime: &mut MuxRuntime<T, C, B>,
        executor: &mut E,
    ) -> usize {
        let host_effects = Self::collect_host_effects_from(runtime).host;
        let count = host_effects.len();
        for effect in host_effects {
            executor.execute_host_effect(effect);
        }
        count
    }

    /// AppKit input seam that applies input and drains host effects through `executor` in one call.
    /// Drains any partial host effects queued before a mid-batch error so none are stranded.
    pub fn apply_window_input_with_executor<E: HostEffectExecutor + ?Sized>(
        runtime: &mut MuxRuntime<T, C, B>,
        batch: &InjectBatchParams,
        width: u32,
        height: u32,
        auto_repeat: bool,
        executor: &mut E,
    ) -> Result<ShellInjectOutcome, RenderError> {
        let result = Self::apply_window_input(runtime, batch, width, height, auto_repeat);
        let _ = Self::drain_host_effects_with(runtime, executor);
        result
    }

    /// Headless `mux.inject` seam that applies input and drains host effects through `executor` in one call.
    /// Drains any partial host effects queued before a mid-batch error so none are stranded.
    pub fn apply_inject_with_executor<E: HostEffectExecutor + ?Sized>(
        runtime: &mut MuxRuntime<T, C, B>,
        batch: &InjectBatchParams,
        executor: &mut E,
    ) -> Result<ShellInjectOutcome, RenderError> {
        let result = Self::apply_inject(runtime, batch);
        let _ = Self::drain_host_effects_with(runtime, executor);
        result
    }

    /// Pointer-move / hover inject against the live window viewport.
    pub fn apply_viewport_input(
        runtime: &mut MuxRuntime<T, C, B>,
        batch: &InjectBatchParams,
        width: u32,
        height: u32,
    ) -> Result<ShellInjectOutcome, RenderError> {
        runtime.inject_in_viewport(batch, width, height)
    }

    /// Native hover-scroll inject against the live window viewport.
    pub fn apply_window_scroll(
        runtime: &mut MuxRuntime<T, C, B>,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        width: u32,
        height: u32,
    ) -> Result<ShellInjectOutcome, RenderError> {
        runtime.inject_window_scroll(x, y, dx, dy, width, height)
    }

    /// Advances chord, animation, and pending host work for one tick.
    pub fn handle_tick(&mut self, width: u32, height: u32) -> MuxEffects {
        let now_ms = self.runtime.now_ms();
        let mut dirty = self.runtime.poll_pending_chords(now_ms);
        let _ = self.runtime.tick_animations(now_ms);
        dirty |= self.runtime.take_animation_dirty();
        if self.runtime.poll_live_data() {
            dirty = true;
        }
        if self.runtime.tick_caffeine_from_clock() {
            dirty = true;
        }
        let (cols, rows) = self.runtime.terminal_grid_for_current_state(width, height);
        let mut effects = self.collect_effects();
        if self.runtime.terminal_cols() != cols || self.runtime.terminal_rows() != rows {
            effects
                .host
                .push(HostEffect::TerminalGridResize { cols, rows });
        }
        if dirty {
            effects.wake = WakeHint::Dirty;
        }
        effects
    }

    /// Collects effects after an inbound control-plane event has been applied.
    pub fn handle_control_event(&mut self) -> MuxEffects {
        let _ = self.runtime.poll_live_data();
        self.collect_control_effects()
    }

    /// Returns the coordinator status map, including frame-pacing and RPC timeout telemetry.
    #[must_use]
    pub fn status(&self) -> serde_json::Map<String, serde_json::Value> {
        self.runtime.status()
    }

    /// Drains pending host and control work into typed effects.
    pub fn collect_effects(&mut self) -> MuxEffects {
        let mut effects = Self::collect_host_effects_from(&mut self.runtime);
        let control = Self::collect_control_effects_from(&mut self.runtime);
        effects.control = control.control;
        effects
    }

    /// Drains host-side effects without consuming control-plane queues.
    pub fn collect_host_effects(&mut self) -> MuxEffects {
        Self::collect_host_effects_from(&mut self.runtime)
    }

    /// Drains control-plane effects without consuming host queues.
    pub fn collect_control_effects(&mut self) -> MuxEffects {
        Self::collect_control_effects_from(&mut self.runtime)
    }

    pub(crate) fn collect_host_effects_from(runtime: &mut MuxRuntime<T, C, B>) -> MuxEffects {
        let mut host = Vec::new();
        if let Some(text) = runtime.take_pending_clipboard_copy() {
            host.push(HostEffect::ClipboardCopy { text });
        }
        if let Some(pid) = runtime.take_pending_external_activate_pid() {
            host.push(HostEffect::ActivateExternalApp { pid });
        }
        if let Some(link) = runtime.take_link_activation() {
            host.push(HostEffect::HyperlinkOpen {
                url: link.text,
                row: link.row,
                column: link.col,
                session: link.session,
            });
        }
        if let Some(req) = runtime.take_refresh_request() {
            match req {
                crate::shell::RefreshRequest::ForceBinaryReload => {
                    host.push(HostEffect::ReloadBinary);
                }
                crate::shell::RefreshRequest::LiveRefresh => {
                    host.push(HostEffect::LiveRefresh);
                }
            }
        }
        MuxEffects {
            host,
            control: Vec::new(),
            wake: WakeHint::Idle,
        }
    }

    pub(crate) fn collect_control_effects_from(runtime: &mut MuxRuntime<T, C, B>) -> MuxEffects {
        let mut control = Vec::new();
        for action in runtime.drain_pty_actions() {
            control.push(ControlEffect::Pty(action));
        }
        for action in runtime.take_auth_actions() {
            control.push(ControlEffect::Auth(action));
        }
        for action in runtime.take_buddy_actions() {
            control.push(ControlEffect::Buddy(action));
        }
        for action in runtime.take_monitor_actions() {
            control.push(ControlEffect::Monitor(action));
        }
        for action in runtime.take_speak_actions() {
            control.push(ControlEffect::Speak(action));
        }
        for action in runtime.take_helper_approval_actions() {
            control.push(ControlEffect::HelperApproval(action));
        }
        for action in runtime.take_config_undo_actions() {
            control.push(ControlEffect::ConfigUndo(action));
        }
        for event in runtime.take_mux_buddy_events() {
            control.push(ControlEffect::MuxBuddy(event));
        }
        MuxEffects {
            host: Vec::new(),
            control,
            wake: WakeHint::Idle,
        }
    }

    /// Records a finished frame and returns whether the deadline was missed.
    pub fn finish_frame(&mut self, finish_ns: u64) -> bool {
        self.runtime.pacer_mut().finish_frame(finish_ns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_queue::MockAudioBackend;
    use crate::clock::ManualClock;
    use crate::raster::SceneRasterTarget;
    use owo_ctl::InjectEvent;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn click(target_id: &str) -> InjectBatchParams {
        InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some(target_id.into()),
                meta: false,
            }],
            ..InjectBatchParams::default()
        }
    }

    fn demo_controller() -> Result<
        MuxController<SceneRasterTarget, ManualClock, MockAudioBackend>,
        Box<dyn std::error::Error>,
    > {
        demo_controller_with_clock(ManualClock::new(1_000))
    }

    fn demo_controller_with_clock(
        clock: ManualClock,
    ) -> Result<
        MuxController<SceneRasterTarget, ManualClock, MockAudioBackend>,
        Box<dyn std::error::Error>,
    > {
        Ok(MuxController::new(MuxRuntime::new_demo(
            clock,
            SceneRasterTarget::new()?,
            MockAudioBackend::new(),
        )?))
    }

    #[test]
    fn appkit_and_headless_observe_the_same_effects_for_equivalent_input() -> TestResult {
        let batch = click("session_tile_mux-dev");
        let mut appkit = demo_controller()?;
        let mut headless = demo_controller()?;
        appkit.runtime_mut().build_scene(1_440, 900, 2.0)?;
        headless.runtime_mut().build_scene(1_440, 900, 2.0)?;
        let (_, appkit_effects) = appkit.handle_input(&batch, 1_440, 900, false)?;
        let _headless_outcome = MuxController::apply_inject(headless.runtime_mut(), &batch)?;
        let headless_effects = headless.collect_effects();
        assert_eq!(appkit_effects.host, headless_effects.host);
        assert_eq!(appkit_effects.control, headless_effects.control);
        Ok(())
    }

    #[test]
    fn main_rs_has_zero_shell_reach_through() {
        let src = include_str!("main.rs");
        assert!(
            !src.contains(".shell()"),
            "main.rs must not reach through MuxRuntime::shell()"
        );
        assert!(
            !src.contains(".shell_mut()"),
            "main.rs must not reach through MuxRuntime::shell_mut()"
        );
        assert!(
            src.contains("MuxController::apply_window_input"),
            "AppKit input must enter through MuxController"
        );
        assert!(
            !src.contains("rt.collect_host_effects()"),
            "main.rs must drain host effects exclusively via MuxController::drain_host_effects_with"
        );
        assert!(
            src.contains("MuxController::drain_host_effects_with"),
            "main.rs must use the shared HostEffectExecutor drain"
        );
        let activate_calls = src.matches("activate_external_app_pid(").count();
        assert_eq!(
            activate_calls, 2,
            "main.rs must contain exactly 1 definition + 1 single call site for activate_external_app_pid, found {activate_calls}"
        );
    }

    #[test]
    fn docked_external_app_click_emits_and_executes_exactly_one_activation_across_appkit_and_headless()
    -> TestResult {
        use crate::external_view::{EXTERNAL_VIEWPORT_HIT_ID, ExternalAppViewState};

        fn make_docked_controller() -> Result<
            MuxController<SceneRasterTarget, ManualClock, MockAudioBackend>,
            Box<dyn std::error::Error>,
        > {
            let mut controller = demo_controller()?;
            let running_payload = serde_json::json!({
                "session_id": "osrs:main",
                "title": "Old School RuneScape",
                "service_id": "osrs",
                "pid": 42_424,
                "running": true,
                "bridge_connected": true,
                "state": "running",
                "subtitle": "World 330 - GE",
                "docked": true,
                "updated_at_unix_ms": 1_700_000_000_000u64,
            });
            let view = ExternalAppViewState::from_state_payload(
                "osrs",
                running_payload.as_object().ok_or("expected object")?,
            )
            .ok_or("expected valid external view")?;
            let rail_sub = view.rail_subtitle();
            let rail_state = view.rail_state_tag().to_owned();
            let shell = controller.runtime_mut().shell_mut();
            shell.surfaces_mut().insert_external_view(view);
            shell.left_rail_mut().upsert_surface_tile(
                crate::surface_registry::external_tile_from_rail_args(
                    "osrs:main",
                    "osrs",
                    "Old School RuneScape",
                    &rail_sub,
                    &rail_state,
                ),
            );
            let _ = shell.left_rail_mut().select_session("osrs:main");
            // Drain any setup effects so we isolate the docked-stage click intent.
            let mut setup_sink = RecordingHostEffectExecutor::new();
            let _ =
                MuxController::drain_host_effects_with(controller.runtime_mut(), &mut setup_sink);
            controller.runtime_mut().build_scene(1_440, 900, 2.0)?;
            Ok(controller)
        }

        let batch = click(EXTERNAL_VIEWPORT_HIT_ID);

        let mut appkit = make_docked_controller()?;
        let mut appkit_sink = RecordingHostEffectExecutor::new();
        let _ = MuxController::apply_window_input_with_executor(
            appkit.runtime_mut(),
            &batch,
            1_440,
            900,
            false,
            &mut appkit_sink,
        )?;
        assert_eq!(appkit_sink.external_activations(), vec![42_424]);
        // Subsequent drain emits zero duplicate activations.
        assert_eq!(
            MuxController::drain_host_effects_with(appkit.runtime_mut(), &mut appkit_sink),
            0
        );
        assert_eq!(appkit_sink.external_activations(), vec![42_424]);

        let mut headless = make_docked_controller()?;
        let mut headless_sink = RecordingHostEffectExecutor::new();
        let _ = MuxController::apply_inject_with_executor(
            headless.runtime_mut(),
            &batch,
            &mut headless_sink,
        )?;
        assert_eq!(headless_sink.external_activations(), vec![42_424]);
        assert_eq!(appkit_sink.executed, headless_sink.executed);
        Ok(())
    }

    #[test]
    fn tick_snapshot_is_deleted_from_runtime_bridge() {
        let src = include_str!("runtime_bridge.rs");
        assert!(
            !src.contains("struct TickSnapshot"),
            "TickSnapshot must be deleted"
        );
        assert!(
            !src.contains("TickSnapshot {"),
            "TickSnapshot construction must be deleted"
        );
    }

    #[test]
    fn boring_shell_pending_queues_are_deleted() {
        let src = include_str!("shell.rs");
        for field in [
            "pending_helper_agent_requests:",
            "pending_helper_approval_actions:",
            "pending_hyperlink_open:",
            "pending_clipboard_copy:",
            "pending_arrow_undo:",
            "pending_cmd_n_deadline:",
            "pending_pty_actions:",
            "pending_auth_actions:",
            "pending_buddy_actions:",
            "pending_monitor_actions:",
            "pending_speak_actions:",
            "pending_config_undo_actions:",
            "pending_mux_buddy_events:",
            "pending_refresh:",
            "pending_workspace_restore:",
            "pending_external_activate_pid:",
        ] {
            assert!(
                !src.contains(field),
                "BoringShell::{field} must be deleted; effects live on MuxOutbox"
            );
        }
        assert!(
            src.contains("effect_outbox: Arc<Mutex<MuxOutbox>>"),
            "BoringShell must write intents into the coordinator MuxOutbox"
        );
    }

    #[test]
    fn mux_status_reports_rpc_timeouts_and_missed_deadlines() -> TestResult {
        use crate::frame_pacing::{ActivityDemand, FrameAction};
        let mut controller = demo_controller()?;
        let status = controller.status();
        assert!(status.contains_key("rpc_timeouts_total"));
        assert_eq!(status["rpc_timeouts_total"], 0);
        assert!(status["frame_pacing"]["missed_deadlines"].is_u64());

        let action = controller
            .runtime_mut()
            .pacer_mut()
            .poll_frame(1_000_000, ActivityDemand::DiscreteDirty);
        let FrameAction::RenderNow { deadline_ns, .. } = action else {
            return Err(format!("expected RenderNow, got {action:?}").into());
        };
        let met_deadline = controller.finish_frame(deadline_ns.saturating_add(12_000_000));
        assert!(!met_deadline);
        controller.runtime_mut().record_coordinator_telemetry(
            3,
            1,
            Some(1_000),
            vec!["AuthPermList".into()],
        );
        let status = controller.status();
        assert_eq!(status["rpc_timeouts_total"], 3);
        assert_eq!(status["frame_pacing"]["missed_deadlines"], 1);
        assert_eq!(status["in_flight_rpcs"], 1);
        assert_eq!(status["last_health_at_ms"], 1_000);
        Ok(())
    }

    #[test]
    fn manual_clock_handle_tick_advances_caffeine_without_sleep() -> TestResult {
        let clock = ManualClock::new(1_000);
        let mut controller = demo_controller_with_clock(clock.clone())?;
        let started = std::time::Instant::now();
        clock.advance_ms(1_000);
        let _ = controller.handle_tick(1_440, 900);
        assert_eq!(controller.runtime().now_ms(), 2_000);
        assert!(
            started.elapsed().as_millis() < 50,
            "caffeine clock tick must not wall-sleep"
        );
        Ok(())
    }

    #[test]
    fn set_caffeine_locks_runtime_before_persisting_config() -> TestResult {
        let src = include_str!("runtime_bridge.rs");
        let start = src
            .find("fn set_caffeine<")
            .ok_or("set_caffeine must exist")?;
        let end = start.saturating_add(1_200).min(src.len());
        let body = &src[start..end];
        let lock_at = body
            .find(".lock()")
            .ok_or("set_caffeine must lock runtime")?;
        let write_at = body
            .find("write_owod_global_config")
            .ok_or("set_caffeine must persist mux.caffeine")?;
        assert!(
            lock_at < write_at,
            "set_caffeine must acquire runtime.lock() before write_owod_global_config"
        );
        Ok(())
    }
}
