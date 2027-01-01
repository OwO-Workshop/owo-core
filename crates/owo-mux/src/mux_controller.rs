//! Single Clock-driven Mux coordinator returning typed [`MuxEffects`].
//!
//! AppKit and headless window adapters own [`MuxController`] and apply [`HostEffect`] and
//! [`ControlEffect`] values through cohesive coordinator methods rather than reaching into
//! [`crate::shell::BoringShell`] or duplicating frame-tick orchestration.

use std::os::fd::RawFd;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use owo_ctl::{CaptureRequest, CaptureResult, Clock, InjectBatchParams, InjectEvent};
use serde_json::{Map, Value};

use crate::atlas_cache::BuddyPose;
use crate::audio_queue::AudioOutputBackend;
use crate::clock::LiveClockCatchUp;
use crate::external_view::WindowStageTelemetry;
use crate::frame_pacing::{
    compute_frame_demand, ActivityDemand, FrameAction, FunAmbientState, PresentDriver,
    PresentWakeContext,
};
use crate::left_rail::KeybarKeyId;
use crate::monitor_wire::MonitorAction;
use crate::mux_control_session::{ControlDelta, ControlTurnPollInput};
use crate::pty_pool::PtyWorkerPool;
use crate::render_target::{MuxRenderTarget, Rect, RenderError, RenderScene};
use crate::runtime_bridge::{LinkRequest, MuxRuntime, OutboundTurn};
use crate::screensaver::ScreensaverPhase;
use crate::shell::{
    AuthShellAction, BuddyShellAction, CalcShellAction, ConfigUndoAction, HelperApprovalAction,
    MuxBuddyEvent, MuxCursorKind, PanelFocus, PasteDestination, PtyShellAction, ShellInjectOutcome,
    SpeakShellAction,
};
use crate::text_editor::DroppedPayload;
use crate::wire_constellation::MuxFrameStats;
use crate::MonitorOverlay;

/// Host-side work produced by one coordinator transition.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEffect {
    /// Activates the docked external app process (`pid`) via AppKit without TCC prompts.
    ActivateExternalApp { pid: u32 },
    /// Copies `text` to the host clipboard.
    ClipboardCopy { text: String },
    /// Opens a visible terminal hyperlink verified at `(row, column)` in `session`.
    HyperlinkOpen {
        /// Target URL or local path text captured on activation.
        url: String,
        /// Zero-based viewport row of the activated link.
        row: u16,
        /// Zero-based viewport column of the activated link.
        column: u16,
        /// Session ID owning the terminal viewport where the link appeared.
        session: String,
    },
    /// Triggers a live viewport/terminal refresh or binary-update check.
    LiveRefresh,
    /// Resizes the active terminal grid to `(cols, rows)`.
    TerminalGridResize { cols: u16, rows: u16 },
    /// Forces a hot-reload into a replacement `owo-mux` binary on disk.
    ReloadBinary,
}

/// Control-plane work produced by one coordinator transition.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlEffect {
    /// Outbound `owo-ptyd` session/folder/contextual PTY RPC intent.
    Pty(PtyShellAction),
    /// Outbound `owo-authd` account/provider action.
    Auth(AuthShellAction),
    /// Outbound `owo-buddyd` prop/helper action.
    Buddy(BuddyShellAction),
    /// Outbound Monitor/System Health action (`updater`, `service.*`, permissions).
    Monitor(MonitorAction),
    /// Outbound `owo-speak` dictation/meeting control action.
    Speak(SpeakShellAction),
    /// Outbound `owo-calcd` workbook/tab/eval control action.
    Calc(CalcShellAction),
    /// Outbound Helper micro-approval decision sent to `owo-ptyd`.
    HelperApproval(HelperApprovalAction),
    /// Outbound `config.undo` request from Unified Settings.
    ConfigUndo(ConfigUndoAction),
    /// Outbound `events.emit` buddy reaction event.
    MuxBuddy(MuxBuddyEvent),
}

/// Wake hint returned with every [`MuxEffects`] batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WakeHint {
    /// No local repaint or PTY burst wake is required.
    #[default]
    Idle,
    /// Local UI state changed and requires a repaint.
    Dirty,
    /// Active PTY output arrived and requires both a repaint and burst activity tracking.
    PtyActivity,
}

/// Typed effects from one [`MuxController`] transition.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MuxEffects {
    /// Host-side effects executed by AppKit or headless adapters.
    pub host: Vec<HostEffect>,
    /// Control-plane effects dispatched over `owod.sock` by `MuxControlSession`.
    pub control: Vec<ControlEffect>,
    /// Wake hint describing whether a repaint or PTY activity burst is needed.
    pub wake: WakeHint,
}

impl MuxEffects {
    /// Returns `true` when no host effects, control effects, or wake hints are pending.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.host.is_empty() && self.control.is_empty() && self.wake == WakeHint::Idle
    }
}

/// Snapshot of local UI state before/after an AppKit input batch, used to defer redundant
/// pre-echo frames on pure attached-PTY keystrokes while waking immediately on local UI deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LocalUiInputSnapshot {
    attached: bool,
    scroll_offset: usize,
    overlay_fp: u64,
    focused_panel: Option<PanelFocus>,
    cursor_blink_visible: bool,
    hold_delete_active: bool,
    pressed_keycap: Option<KeybarKeyId>,
    right_panel_open: bool,
    term_generation: u64,
    has_pending_chords: bool,
    display_awake_active: bool,
    screensaver_phase: ScreensaverPhase,
}

/// Host wake classification for one AppKit input batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputWakeAction {
    /// Mark the surface dirty and schedule a frame render immediately.
    MarkDirty,
    /// Record PTY burst activity without forcing a pre-echo repaint.
    RecordPtyActivityOnly,
    /// Take no wake action (for example an unconsumed `KeyUp`).
    NoOp,
}

/// Classifies the AppKit wake action for an input batch by comparing pre/post local UI snapshots.
#[must_use]
fn classify_input_wake_action(
    events: &[InjectEvent],
    outcome: &ShellInjectOutcome,
    before: LocalUiInputSnapshot,
    after: LocalUiInputSnapshot,
    kitty_report_event_types: bool,
) -> InputWakeAction {
    if before != after || !after.attached || outcome.dispatched.is_empty() {
        return InputWakeAction::MarkDirty;
    }
    if events
        .iter()
        .all(|e| matches!(e, InjectEvent::KeyUp { .. }))
        && outcome
            .dispatched
            .iter()
            .all(|d| d.action.starts_with("key_up:"))
    {
        let has_cmd = events.iter().any(|e| {
            matches!(
                e,
                InjectEvent::KeyUp { modifiers, .. }
                    if modifiers.iter().any(|m| m.eq_ignore_ascii_case("cmd"))
            )
        });
        return if kitty_report_event_types && !has_cmd {
            InputWakeAction::RecordPtyActivityOnly
        } else {
            InputWakeAction::NoOp
        };
    }
    let all_key_down_or_text = events.iter().all(|e| {
        matches!(
            e,
            InjectEvent::Text { .. } | InjectEvent::KeyTap { .. } | InjectEvent::KeyDown { .. }
        )
    });
    if all_key_down_or_text && outcome.pure_pty_key_batch {
        return InputWakeAction::RecordPtyActivityOnly;
    }
    InputWakeAction::MarkDirty
}

/// Outcome returned by [`MuxController::handle_input`].
pub struct WindowInputOutcome {
    /// Result of dispatching the input batch into the shell state machine.
    pub result: Result<ShellInjectOutcome, RenderError>,
    /// Classified host wake action derived from pre/post local UI snapshots.
    pub wake_action: InputWakeAction,
}

/// Result of syncing macOS modifier flags onto [`MuxController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModifierSyncOutcome {
    /// True when the Command modifier state toggled (requiring shortcut hint repaint).
    pub cmd_changed: bool,
    /// User preference for treating Left Option as terminal Alt/Meta.
    pub left_option_as_alt: bool,
    /// User preference for treating Right Option as terminal Alt/Meta.
    pub right_option_as_alt: bool,
    /// True when an attached terminal currently owns direct keyboard input.
    pub pty_input_active: bool,
}

/// Result of routing a pointer move through [`MuxController::handle_pointer_move`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerMoveOutcome {
    /// Cursor shape requested at the pointer position.
    pub cursor_kind: MuxCursorKind,
    /// True when hover, overlay, drag, or screensaver state changed and needs a repaint.
    pub dirty: bool,
}

/// Parameters for frame demand evaluation and scene building in [`MuxController::prepare_frame`].
#[derive(Debug, Clone, Copy)]
pub struct FramePrepareParams {
    /// Monotonic frame-scheduler timestamp in nanoseconds.
    pub now_ns: u64,
    /// Current display maximum refresh rate in Hz.
    pub display_hz: u32,
    /// Logical window width in points.
    pub width: u32,
    /// Logical window height in points.
    pub height: u32,
    /// Backing pixel scale factor (e.g. `2.0` on Retina).
    pub scale: f64,
    /// True when pending host dirtiness requires rendering on this tick.
    pub dirty: bool,
}

/// Scheduler wake inputs passed to [`MuxController::select_present_driver`] and
/// [`MuxController::select_wake_driver`].
#[derive(Debug, Clone, Copy)]
pub struct PresentScheduleInput {
    /// Monotonic frame-scheduler timestamp in nanoseconds.
    pub now_ns: u64,
    /// Current display maximum refresh rate in Hz.
    pub display_hz: u32,
    /// True when the host surface is marked dirty.
    pub dirty: bool,
    /// True when recent PTY output/input keeps burst cadence warm.
    pub pty_burst_active: bool,
    /// Remaining debounce window in ms for an active resize, if any.
    pub pending_resize_ms: Option<u64>,
    /// True while AppKit is inside a live window resize drag.
    pub live_resizing: bool,
    /// True when a `kqueue` or worker-pool PTY FD wakeup is armed.
    pub pty_fd_wakeup_armed: bool,
}

/// Outcome of handling a live window resize event in [`MuxController::on_window_live_resize`].
pub struct LiveResizeOutcome {
    /// Computed terminal grid column count for the resized viewport.
    pub cols: u16,
    /// Computed terminal grid row count for the resized viewport.
    pub rows: u16,
    /// Optional scene built synchronously when `live_resizing` is active.
    pub scene: Option<RenderScene>,
    /// True when docked external app views require stage telemetry synchronization.
    pub has_external_views: bool,
}

/// Window focus, occlusion, scale, and display-rate transitions routed into
/// [`MuxController::on_window_lifecycle`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowLifecycleEvent {
    /// AppKit window became key; returns `true` when focus visuals changed.
    Focus,
    /// AppKit window resigned key; returns `true` when focus visuals changed.
    Blur,
    /// Window occlusion state changed; returns the previous occlusion state.
    Occluded(bool),
    /// Backing pixel scale factor changed (e.g. moving between 1x and 2x displays).
    BackingScale(f64),
    /// Active display maximum refresh rate changed in Hz.
    DisplayHz(u32),
}

/// macOS power and screen-lock lifecycle events routed into [`MuxController::on_system_power_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemPowerEvent {
    /// System woke from sleep (`NSWorkspaceDidWakeNotification`).
    WorkspaceWake,
    /// Displays entered sleep (`NSWorkspaceScreensDidSleepNotification`).
    ScreensSlept,
    /// Displays woke from sleep (`NSWorkspaceScreensDidWakeNotification`).
    ScreensWoke,
    /// Session screen locked (`com.apple.screenIsLocked`).
    ScreenLocked,
    /// Session screen unlocked (`com.apple.screenIsUnlocked`).
    ScreenUnlocked,
}

/// Shared host-effect execution seam implemented by live AppKit (`main.rs`) and headless/test
/// (`runtime_bridge.rs` / `control_parity`) adapters so every host effect executes once through
/// one canonical drain.
pub trait HostEffectExecutor {
    /// Executes one drained [`HostEffect`] on the host adapter.
    fn execute_host_effect(&mut self, effect: HostEffect);
}

/// Deterministic recording [`HostEffectExecutor`] sink for headless `mux.inject` and Tier 5 tests.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RecordingHostEffectExecutor {
    /// Ordered log of every [`HostEffect`] executed through this sink.
    pub executed: Vec<HostEffect>,
}

impl RecordingHostEffectExecutor {
    /// Creates an empty recording executor sink.
    #[must_use]
    pub fn new() -> Self {
        Self {
            executed: Vec::new(),
        }
    }

    /// Returns all external-app activation PIDs recorded in execution order.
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

/// Clock-driven coordinator owning [`MuxRuntime`], host-tick pacing, and effect draining.
pub struct MuxController<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> {
    runtime: MuxRuntime<T, C, B>,
    last_tick_fast_motion: bool,
}

impl<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> MuxController<T, C, B> {
    /// Wraps `runtime` in the single production coordinator.
    #[must_use]
    pub fn new(runtime: MuxRuntime<T, C, B>) -> Self {
        Self {
            runtime,
            last_tick_fast_motion: false,
        }
    }

    /// Read-only access to the owned [`MuxRuntime`].
    #[must_use]
    pub fn runtime(&self) -> &MuxRuntime<T, C, B> {
        &self.runtime
    }

    /// Mutable access to the owned [`MuxRuntime`].
    pub fn runtime_mut(&mut self) -> &mut MuxRuntime<T, C, B> {
        &mut self.runtime
    }

    /// Installs or clears the shared [`HostEffectExecutor`] used by headless/test `mux.inject`
    /// RPC dispatch to drain host effects immediately through the coordinator seam.
    pub fn set_host_effect_executor(
        &mut self,
        executor: Option<Arc<Mutex<dyn HostEffectExecutor + Send>>>,
    ) {
        self.runtime.set_host_effect_executor(executor);
    }

    /// Current monotonic coordinator clock timestamp in milliseconds.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        self.runtime.now_ms()
    }

    /// Renders a deterministic `mux.capture` result through the coordinator.
    pub fn capture(&mut self, req: &CaptureRequest) -> Result<CaptureResult, RenderError> {
        self.runtime.capture(req)
    }

    /// Returns the coordinator status map, including frame-pacing and RPC timeout telemetry.
    #[must_use]
    pub fn status(&self) -> Map<String, Value> {
        self.runtime.status()
    }

    fn capture_local_ui_snapshot(&self) -> LocalUiInputSnapshot {
        let now_ms = self.runtime.now_ms();
        let shell = self.runtime.shell();
        let (scroll_offset, term_generation) = shell.focused_terminal_vt_snapshot();
        LocalUiInputSnapshot {
            attached: shell.any_pty_input_active() || shell.terminal().is_attached(),
            scroll_offset,
            overlay_fp: shell.terminal_overlay_fingerprint(),
            focused_panel: shell.focused_panel(),
            cursor_blink_visible: shell.is_terminal_cursor_blink_visible(now_ms),
            hold_delete_active: shell.active_hold_delete().is_some(),
            pressed_keycap: shell.left_rail().pressed_key,
            right_panel_open: shell.right_panel().is_open,
            term_generation,
            has_pending_chords: shell.has_pending_chords(),
            display_awake_active: self.runtime.display_awake_active(),
            screensaver_phase: self.runtime.screensaver().phase(),
        }
    }

    fn resolve_fun_ambient_state(&self, now_ms: u64) -> FunAmbientState {
        let shell = self.runtime.shell();
        if !shell.habitat_active() || shell.reduce_motion() {
            return FunAmbientState::Inactive;
        }
        if let Some(roam_state) = shell.screensaver_roam_pacing(now_ms) {
            return roam_state;
        }
        if shell.left_rail().habitat().is_moving() {
            return FunAmbientState::Active;
        }
        let (pose, _) = shell.left_rail().habitat_buddy_pose_and_col(now_ms, 0, false);
        if pose == BuddyPose::Snoozing {
            FunAmbientState::Snoozing
        } else {
            FunAmbientState::Active
        }
    }

    /// Live AppKit input seam: captures pre/post local UI snapshots, dispatches window input,
    /// drains host effects through `executor` (including a `TerminalGridResize` if the right
    /// panel toggled), leaves control effects queued for `MuxControlSession`, and classifies
    /// the host wake action. Drains partial host effects even when a mid-batch error occurs.
    pub fn handle_input<E: HostEffectExecutor + ?Sized>(
        &mut self,
        batch: &InjectBatchParams,
        width: u32,
        height: u32,
        auto_repeat: bool,
        executor: &mut E,
    ) -> WindowInputOutcome {
        let before = self.capture_local_ui_snapshot();
        let result = self
            .runtime
            .inject_window_input(batch, width, height, auto_repeat);
        let _ = self.drain_host_effects_with(executor);
        let after = self.capture_local_ui_snapshot();
        if after.right_panel_open != before.right_panel_open && width > 0 && height > 0 {
            let (cols, rows) = self
                .runtime
                .shell()
                .terminal_grid_for_current_state(width, height);
            executor.execute_host_effect(HostEffect::TerminalGridResize { cols, rows });
        }
        let wake_action = match &result {
            Ok(outcome) => {
                let shell = self.runtime.shell();
                let kitty_report_events =
                    shell.any_pty_input_active() && shell.any_pty_report_event_types();
                classify_input_wake_action(
                    &batch.events,
                    outcome,
                    before,
                    after,
                    kitty_report_events,
                )
            }
            Err(_) => InputWakeAction::MarkDirty,
        };
        WindowInputOutcome {
            result,
            wake_action,
        }
    }

    /// Headless `mux.inject` seam that applies input against canonical Variant `#16` geometry and
    /// drains host effects through the attached [`HostEffectExecutor`] when configured, including
    /// partial host effects queued before a mid-batch error.
    pub fn handle_inject(
        &mut self,
        batch: &InjectBatchParams,
    ) -> Result<ShellInjectOutcome, RenderError> {
        if let Some(executor_arc) = self.runtime.host_effect_executor() {
            let mut exec = executor_arc.lock().map_err(|_| {
                RenderError::CommandExecution("mux host effect executor lock poisoned".into())
            })?;
            let result = self.runtime.inject(batch);
            let _ = self.drain_host_effects_with(&mut *exec);
            result
        } else {
            self.runtime.inject(batch)
        }
    }

    /// Native hover-scroll inject against the live window viewport.
    pub fn handle_window_scroll(
        &mut self,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        width: u32,
        height: u32,
    ) -> Result<ShellInjectOutcome, RenderError> {
        self.runtime
            .inject_window_scroll(x, y, dx, dy, width, height)
    }

    /// Routes a live window pointer-move event, returning `(outcome, optional_error)` so the host
    /// can log any dispatch error without dropping hover/overlay dirty updates already applied.
    pub fn handle_pointer_move(
        &mut self,
        pt: (f64, f64),
        viewport: (u32, u32),
    ) -> (PointerMoveOutcome, Option<RenderError>) {
        let prev_hover = self.runtime.shell().hovered_id().map(str::to_owned);
        let prev_overlay_fp = self.runtime.shell().terminal_overlay_fingerprint();
        let prev_display_awake = self.runtime.display_awake_active();
        let prev_screensaver_phase = self.runtime.screensaver().phase();
        let batch = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::PointerMove { x: pt.0, y: pt.1 }],
            extra: Map::new(),
        };
        let err = self
            .runtime
            .inject_in_viewport(&batch, viewport.0, viewport.1)
            .err();
        let cursor_kind = self.runtime.shell().cursor_kind_at(pt, viewport);
        let dirty = self.runtime.shell().hovered_id() != prev_hover.as_deref()
            || self.runtime.shell().terminal_overlay_fingerprint() != prev_overlay_fp
            || self.runtime.display_awake_active() != prev_display_awake
            || self.runtime.screensaver().phase() != prev_screensaver_phase
            || self.runtime.shell().left_rail().dragged_session_id().is_some();
        (PointerMoveOutcome { cursor_kind, dirty }, err)
    }

    /// Advances chords, animations, terminal polling, live data, and screensaver state for one
    /// host tick, returning drained host effects and the resulting wake hint.
    ///
    /// Leaves control-plane queues intact in `MuxOutbox` so `MuxControlSession` drains them
    /// exclusively via [`Self::handle_control_event`].
    pub fn handle_tick(&mut self, width: u32, height: u32) -> MuxEffects {
        let now_ms = self.runtime.now_ms();
        let mut dirty = self.runtime.shell_mut().poll_pending_chords(now_ms);
        self.last_tick_fast_motion = self.runtime.shell_mut().tick_animations(now_ms);
        dirty |= self.runtime.shell_mut().take_animation_dirty();

        let was_attached = {
            let term = self.runtime.shell().terminal();
            term.is_attached() || term.is_pooled()
        };
        let mut pty_activity = false;
        match self.runtime.poll_terminal_result() {
            Ok(res) => {
                if res.active_bytes > 0 {
                    self.runtime.shell_mut().record_cursor_activity(now_ms);
                    dirty = true;
                    pty_activity = true;
                } else if res.status_changed
                    || self.runtime.shell().terminal().is_attached() != was_attached
                {
                    // Discrete status/title/attach repaint without waking 120 Hz CVDisplayLink burst.
                    dirty = true;
                }
            }
            Err(err) => {
                eprintln!("owo-mux terminal poll warning: {err}");
                if self.runtime.shell().terminal().is_attached() != was_attached {
                    dirty = true;
                }
            }
        }

        if self.runtime.poll_live_data() {
            dirty = true;
        }
        if self.runtime.tick_caffeine_or_screensaver() {
            dirty = true;
        }

        let mut effects = self.collect_host_effects();
        if width > 0 && height > 0 {
            let (cols, rows) = self
                .runtime
                .shell()
                .terminal_grid_for_current_state(width, height);
            let (cur_cols, cur_rows) = self
                .runtime
                .shell()
                .terminal()
                .with_vt(|vt| (vt.cols(), vt.rows()));
            if cols > 0 && rows > 0 && (cur_cols != cols || cur_rows != rows) {
                effects
                    .host
                    .push(HostEffect::TerminalGridResize { cols, rows });
                dirty = true;
            }
        }
        effects.wake = if pty_activity {
            WakeHint::PtyActivity
        } else if dirty {
            WakeHint::Dirty
        } else {
            WakeHint::Idle
        };
        effects
    }

    /// Polls live data when visible and then drains outbound control-plane effects for `owod`.
    ///
    /// Polling before draining ensures control intents produced by `poll_live_data()` (such as
    /// `SetSessionCwd` or `MuxBuddyEvent`) return in the same [`MuxEffects`] batch. Leaves
    /// host-side effect queues untouched for AppKit / headless executors and avoids waking
    /// AppKit while occluded.
    pub fn handle_control_event(&mut self) -> MuxEffects {
        if self.runtime.host_wake.is_none() {
            // Headless loops have no AppKit tick driver; advance pending chord deadlines here.
            let now_ms = self.runtime.now_ms();
            let _ = self.runtime.shell_mut().poll_pending_chords(now_ms);
        }
        let polled = !self.runtime.pacer().is_occluded() && self.runtime.poll_live_data();
        let mut effects = self.collect_control_effects();
        if polled {
            self.runtime.notify_host_wake();
            effects.wake = WakeHint::Dirty;
        }
        effects
    }

    /// Drains host-side effects without consuming control-plane queues.
    pub fn collect_host_effects(&mut self) -> MuxEffects {
        let mut host = Vec::new();
        let (clipboard_copy, external_activate_pid, hyperlink_open) = {
            let mut outbox = self.runtime.lock_outbox();
            (
                outbox.clipboard_copy.take(),
                outbox.external_activate_pid.take(),
                outbox.hyperlink_open.take(),
            )
        };
        if let Some(text) = clipboard_copy {
            host.push(HostEffect::ClipboardCopy { text });
        }
        if let Some(pid) = external_activate_pid {
            host.push(HostEffect::ActivateExternalApp { pid });
        }
        if let Some(link) = hyperlink_open {
            host.push(HostEffect::HyperlinkOpen {
                url: link.text,
                row: link.row,
                column: link.col,
                session: link.session,
            });
        }
        if let Some(req) = self.runtime.take_refresh_request() {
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

    /// Drains control-plane effects without consuming host queues.
    pub fn collect_control_effects(&mut self) -> MuxEffects {
        let mut control = Vec::new();
        for action in self.runtime.drain_pty_actions() {
            control.push(ControlEffect::Pty(action));
        }
        let shell = self.runtime.shell_mut();
        for action in shell.take_auth_actions() {
            control.push(ControlEffect::Auth(action));
        }
        for action in shell.take_buddy_actions() {
            control.push(ControlEffect::Buddy(action));
        }
        for action in shell.take_monitor_actions() {
            control.push(ControlEffect::Monitor(action));
        }
        for action in shell.take_speak_actions() {
            control.push(ControlEffect::Speak(action));
        }
        for action in shell.take_calc_actions() {
            control.push(ControlEffect::Calc(action));
        }
        for action in shell.take_helper_approval_actions() {
            control.push(ControlEffect::HelperApproval(action));
        }
        for action in shell.take_config_undo_actions() {
            control.push(ControlEffect::ConfigUndo(action));
        }
        for event in shell.take_mux_buddy_events() {
            control.push(ControlEffect::MuxBuddy(event));
        }
        MuxEffects {
            host: Vec::new(),
            control,
            wake: WakeHint::Idle,
        }
    }

    /// Single-entry host-effect drain shared by AppKit, headless, and test adapters.
    pub fn drain_host_effects_with<E: HostEffectExecutor + ?Sized>(
        &mut self,
        executor: &mut E,
    ) -> usize {
        let host_effects = self.collect_host_effects().host;
        let count = host_effects.len();
        for effect in host_effects {
            executor.execute_host_effect(effect);
        }
        count
    }

    fn sync_viewport_grid(&mut self, width: u32, height: u32, scale: f64, display_hz: u32) -> (u16, u16) {
        self.runtime.pacer_mut().set_display_max_hz(display_hz);
        let _ = self.runtime.shell_mut().sync_display_scale(scale);
        self.runtime.shell_mut().set_viewport_size(width, height);
        self.runtime
            .shell()
            .terminal_grid_for_current_state(width, height)
    }

    /// Initializes pacer, local telemetry, scale, viewport grid, and the first window scene.
    pub fn bootstrap_window(
        &mut self,
        width: u32,
        height: u32,
        scale: f64,
        display_hz: u32,
    ) -> Result<RenderScene, RenderError> {
        self.runtime.sample_local_telemetry();
        let (cols, rows) = self.sync_viewport_grid(width, height, scale, display_hz);
        if let Err(err) = self.runtime.resize_active_terminal(cols, rows) {
            eprintln!("owo-mux initial resize warning: {err}");
        }
        self.runtime
            .build_scene(width, height, scale)
            .map(|(scene, _)| scene)
    }

    /// Applies an observed tick-time viewport resize without triggering background-tab reflow.
    pub fn on_window_tick_resize(
        &mut self,
        width: u32,
        height: u32,
        scale: f64,
        display_hz: u32,
    ) -> (u16, u16) {
        let (cols, rows) = self.sync_viewport_grid(width, height, scale, display_hz);
        if let Err(err) = self
            .runtime
            .shell_mut()
            .resize_active_local_terminal_grid(cols, rows)
        {
            eprintln!("owo-mux tick resize warning: {err}");
        }
        (cols, rows)
    }

    /// Handles `windowDidResize:` by updating display Hz, resizing the local active terminal grid,
    /// and optionally building an immediate synchronous scene during live window resize drags.
    pub fn on_window_live_resize(
        &mut self,
        width: u32,
        height: u32,
        scale: f64,
        display_hz: u32,
        live_resizing: bool,
        make_wire_stats: impl FnOnce(u32) -> MuxFrameStats,
    ) -> LiveResizeOutcome {
        let (cols, rows) = self.sync_viewport_grid(width, height, scale, display_hz);
        // Defer background-tab reflow out of live drag frames (`#350`).
        if let Err(err) = self
            .runtime
            .shell_mut()
            .resize_active_local_terminal_grid(cols, rows)
        {
            eprintln!("owo-mux live resize warning: {err}");
        }
        let scene = if live_resizing {
            if self.runtime.shell().monitor_wire().mode() == MonitorOverlay::WireInspector {
                self.runtime
                    .shell_mut()
                    .monitor_wire_mut()
                    .set_mux_frame_stats(make_wire_stats(display_hz));
            }
            match self.runtime.build_scene(width, height, scale) {
                Ok((scene, _rects)) => Some(scene),
                Err(err) => {
                    eprintln!("owo-mux live resize render warning: {err}");
                    None
                }
            }
        } else {
            None
        };
        LiveResizeOutcome {
            cols,
            rows,
            scene,
            has_external_views: self.runtime.shell().surfaces().has_docked_surfaces(),
        }
    }

    /// Commits a full viewport-driven terminal resize across primary and visible contextual tabs.
    pub fn commit_terminal_resize(
        &mut self,
        width: u32,
        height: u32,
        cols_rows: Option<(u16, u16)>,
    ) -> Result<(), RenderError> {
        self.runtime.shell_mut().set_viewport_size(width, height);
        let (cols, rows) = cols_rows.unwrap_or_else(|| {
            self.runtime
                .shell()
                .terminal_grid_for_current_state(width, height)
        });
        self.runtime.resize_active_terminal(cols, rows)
    }

    /// Executes a `HostEffect::LiveRefresh` viewport/terminal resync.
    pub fn apply_live_refresh(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
        self.runtime.shell_mut().set_viewport_size(width, height);
        let (cols, rows) = self
            .runtime
            .shell()
            .terminal_grid_for_current_state(width, height);
        let (cur_cols, cur_rows) = self
            .runtime
            .shell()
            .terminal()
            .with_vt(|vt| (vt.cols(), vt.rows()));
        if cols != cur_cols || rows != cur_rows {
            self.runtime.resize_active_terminal(cols, rows)
        } else {
            let _ = self
                .runtime
                .shell_mut()
                .sync_terminal_grid_for_viewport(width, height);
            Ok(())
        }
    }

    fn current_frame_demand(
        &self,
        display_hz: u32,
        dirty: bool,
    ) -> (ActivityDemand, FunAmbientState, bool, bool, bool) {
        let now_ms = self.runtime.now_ms();
        let fun_ambient = self.resolve_fun_ambient_state(now_ms);
        let shell = self.runtime.shell();
        let has_blinking = shell.has_blinking_status_pip() || shell.has_blinking_terminal_cursor();
        let ambient_enabled = shell.habitat_active();
        let reduce_motion = shell.reduce_motion();
        let fast_motion = !self.runtime.pacer().is_occluded()
            && (self.runtime.minigame_active() || self.last_tick_fast_motion);
        let demand = compute_frame_demand(
            ambient_enabled,
            display_hz,
            reduce_motion,
            fast_motion,
            fun_ambient,
            has_blinking,
            dirty,
        );
        (demand, fun_ambient, ambient_enabled, reduce_motion, has_blinking)
    }

    /// Polls the frame pacer for the current tick and builds a [`RenderScene`] when
    /// [`FrameAction::RenderNow`] fires. Call [`Self::handle_tick`] immediately beforehand so
    /// animation motion demand is fresh.
    pub fn prepare_frame(
        &mut self,
        params: FramePrepareParams,
        make_wire_stats: impl FnOnce(u32) -> MuxFrameStats,
    ) -> Result<Option<RenderScene>, RenderError> {
        self.runtime.set_window_occluded(false);
        let (demand, fun_ambient, ambient_enabled, reduce_motion, has_blinking) =
            self.current_frame_demand(params.display_hz, params.dirty);
        // Always poll the pacer (never short-circuit on `dirty`) so `finish_frame` records accurate metrics.
        let action = self.runtime.pacer_mut().poll_frame(params.now_ns, demand);
        if !matches!(action, FrameAction::RenderNow { .. }) {
            return Ok(None);
        }
        if self.runtime.shell().monitor_wire().mode() == MonitorOverlay::WireInspector {
            let calm_ambient = match fun_ambient {
                FunAmbientState::ScreensaverBurst => FunAmbientState::ScreensaverRoam,
                other => other,
            };
            let steady_demand = if matches!(demand, ActivityDemand::DiscreteDirty)
                || matches!(fun_ambient, FunAmbientState::ScreensaverBurst)
            {
                compute_frame_demand(
                    ambient_enabled,
                    params.display_hz,
                    reduce_motion,
                    false,
                    calm_ambient,
                    has_blinking,
                    false,
                )
            } else {
                demand
            };
            let target_hz = self.runtime.pacer().effective_target_hz(steady_demand);
            self.runtime
                .shell_mut()
                .monitor_wire_mut()
                .set_mux_frame_stats(make_wire_stats(target_hz));
        }
        self.runtime
            .build_scene(params.width, params.height, params.scale)
            .map(|(scene, _rects)| Some(scene))
    }

    /// Records a finished frame and returns whether the deadline was met.
    pub fn finish_frame(&mut self, finish_ns: u64) -> bool {
        self.runtime.pacer_mut().finish_frame(finish_ns)
    }

    /// Computes the next [`PresentDriver`] from current coordinator state after a frame tick.
    #[must_use]
    pub fn select_present_driver(&self, input: PresentScheduleInput) -> PresentDriver {
        let (post_demand, _, _, _, _) = self.current_frame_demand(input.display_hz, input.dirty);
        self.select_wake_driver(input, post_demand)
    }

    /// Computes the [`PresentDriver`] for an explicit wake `demand` (dirty wakeup or PTY burst).
    #[must_use]
    pub fn select_wake_driver(
        &self,
        input: PresentScheduleInput,
        demand: ActivityDemand,
    ) -> PresentDriver {
        self.runtime.pacer().select_present_driver(
            input.now_ns,
            demand,
            PresentWakeContext {
                pty_burst_active: input.pty_burst_active,
                pending_resize_ms: input.pending_resize_ms,
                has_pending_chords: self.runtime.shell().has_pending_chords(),
                live_resizing: input.live_resizing,
                pty_fd_wakeup_armed: input.pty_fd_wakeup_armed,
            },
        )
    }

    /// Returns `(attached_pty_fds, pty_attachment_epoch, pending_outbound_len)` for host kqueue
    /// synchronization.
    #[must_use]
    pub fn pty_fd_sync_info(&self) -> (Vec<RawFd>, u64, usize) {
        let shell = self.runtime.shell();
        (
            shell.attached_pty_fds(),
            self.runtime.pty_attachment_epoch(),
            shell.terminal().pending_outbound_len(),
        )
    }

    /// Clones the attached [`PtyWorkerPool`], if configured.
    #[must_use]
    pub fn pty_worker_pool(&self) -> Option<Arc<PtyWorkerPool>> {
        self.runtime.shell().pty_worker_pool().cloned()
    }

    /// Synchronizes macOS modifier keys and returns the Option-as-Alt and PTY focus context.
    pub fn sync_modifiers(
        &mut self,
        cmd: bool,
        shift: bool,
        alt: bool,
        ctrl: bool,
    ) -> ModifierSyncOutcome {
        let shell = self.runtime.shell_mut();
        let cmd_changed = shell.cmd_held() != cmd;
        shell.set_cmd_held(cmd);
        shell.set_shift_held(shift);
        shell.set_alt_held(alt);
        shell.set_ctrl_held(ctrl);
        ModifierSyncOutcome {
            cmd_changed,
            left_option_as_alt: shell.left_option_as_alt(),
            right_option_as_alt: shell.right_option_as_alt(),
            pty_input_active: shell.any_pty_input_active(),
        }
    }

    /// Returns `Some((left_option_as_alt, right_option_as_alt))` when `keyUp:` must be forwarded
    /// (Kitty `REPORT_EVENT_TYPES`, active hold-delete, or a depressed habitat keybar keycap).
    #[must_use]
    pub fn key_up_context(&self, has_cmd: bool) -> Option<(bool, bool)> {
        let shell = self.runtime.shell();
        let kitty_report_events =
            shell.any_pty_input_active() && !has_cmd && shell.any_pty_report_event_types();
        let hold_delete_active = shell.active_hold_delete().is_some();
        let has_pressed_keycap = shell.left_rail().pressed_key.is_some();
        (kitty_report_events || hold_delete_active || has_pressed_keycap)
            .then(|| (shell.left_option_as_alt(), shell.right_option_as_alt()))
    }

    /// Returns `(terminal_pointer_captured, terminal_mouse_button_down)` for AppKit mouse handoff.
    #[must_use]
    pub fn pointer_capture_state(&self) -> (bool, bool) {
        let shell = self.runtime.shell();
        (
            shell.terminal_pointer_captured(),
            shell.terminal_mouse_button_down().is_some(),
        )
    }

    /// Queries the cursor shape requested at logical viewport point `pt`.
    #[must_use]
    pub fn cursor_kind_at(&self, pt: (f64, f64), viewport: (u32, u32)) -> MuxCursorKind {
        self.runtime.shell().cursor_kind_at(pt, viewport)
    }

    /// Clears pointer hover state on mouse exit, returning `true` if hover state changed.
    pub fn clear_hover(&mut self) -> bool {
        self.runtime.shell_mut().clear_hover()
    }

    /// Updates IME composition preedit text, returning `true` if the preedit string changed.
    pub fn sync_ime_preedit(&mut self, preedit: Option<String>) -> bool {
        if self.runtime.shell().ime_preedit() == preedit.as_deref() {
            return false;
        }
        self.runtime.shell_mut().set_ime_preedit(preedit);
        true
    }

    /// Returns the active cursor viewport rect for IME candidate window anchoring.
    #[must_use]
    pub fn cursor_viewport_rect(&self) -> Option<Rect> {
        self.runtime.shell().cursor_viewport_rect()
    }

    /// Copies the active selection, if any.
    #[must_use]
    pub fn copy_selection(&self) -> Option<String> {
        self.runtime.shell().copy_selection()
    }

    /// Cuts the active selection, if any.
    pub fn cut_selection(&mut self) -> Option<String> {
        self.runtime.shell_mut().cut_selection()
    }

    /// Captures the active paste destination snapshot before reading the native clipboard.
    #[must_use]
    pub fn paste_destination(&self) -> Option<PasteDestination> {
        self.runtime.shell().paste_destination()
    }

    /// Pastes clipboard `text` into the currently focused destination.
    pub fn paste_clipboard(&mut self, text: &str) -> Result<String, RenderError> {
        self.runtime.shell_mut().paste_clipboard(text)
    }

    /// Delivers a native drag-and-drop payload into the shell at viewport coordinates `pt`.
    pub fn handle_dropped_payload(
        &mut self,
        payload: &DroppedPayload,
        pt: (f64, f64),
        logical_width: u32,
        logical_height: u32,
    ) -> String {
        self.runtime
            .shell_mut()
            .handle_dropped_payload(payload, pt, logical_width, logical_height)
    }

    /// Updates drag-and-drop hover visuals, returning `true` when hover state changed.
    pub fn set_file_drag_hover(
        &mut self,
        hovering: bool,
        point: Option<(f64, f64)>,
        logical_width: u32,
        logical_height: u32,
    ) -> bool {
        self.runtime
            .shell_mut()
            .set_file_drag_hover(hovering, point, logical_width, logical_height)
    }

    /// Applies an AppKit window focus, blur, occlusion, backing-scale, or display-rate transition.
    ///
    /// Returns `true` when focus visuals changed (`Focus`/`Blur`), or the prior occlusion state
    /// (`Occluded`). Clears cached fast-motion demand when entering occlusion so subsequent
    /// driver queries never retain stale 120 Hz demand.
    pub fn on_window_lifecycle(&mut self, event: WindowLifecycleEvent) -> bool {
        match event {
            WindowLifecycleEvent::Focus => self.runtime.shell_mut().on_window_focus(),
            WindowLifecycleEvent::Blur => self.runtime.shell_mut().on_window_blur(),
            WindowLifecycleEvent::Occluded(occluded) => {
                let was_occluded = self.runtime.pacer().is_occluded();
                if occluded {
                    self.last_tick_fast_motion = false;
                }
                self.runtime.set_window_occluded(occluded);
                was_occluded
            }
            WindowLifecycleEvent::BackingScale(scale) => {
                let _ = self.runtime.shell_mut().sync_display_scale(scale);
                true
            }
            WindowLifecycleEvent::DisplayHz(display_hz) => {
                self.runtime.pacer_mut().set_display_max_hz(display_hz);
                true
            }
        }
    }

    /// Applies a macOS sleep/wake or screen-lock notification to power and poller state.
    pub fn on_system_power_event(&mut self, event: SystemPowerEvent) {
        match event {
            SystemPowerEvent::WorkspaceWake => {
                self.runtime.request_box_wake();
                self.runtime.on_display_woke();
            }
            SystemPowerEvent::ScreensSlept => self.runtime.on_display_slept(),
            SystemPowerEvent::ScreensWoke => self.runtime.on_display_woke(),
            SystemPowerEvent::ScreenLocked => self.runtime.on_screen_locked(),
            SystemPowerEvent::ScreenUnlocked => self.runtime.on_screen_unlocked(),
        }
    }

    /// Returns `true` when any docked external app view surface is active.
    #[must_use]
    pub fn has_external_views(&self) -> bool {
        self.runtime.shell().surfaces().has_docked_surfaces()
    }

    /// Publishes latest AppKit window stage geometry/visibility telemetry into the runtime.
    pub fn update_window_stage_telemetry(&mut self, telemetry: WindowStageTelemetry) {
        self.runtime.update_window_stage_telemetry(telemetry);
    }

    /// Evicts cached decoded display atlases under macOS memory pressure.
    #[must_use]
    pub fn purge_display_atlases(&mut self) -> usize {
        self.runtime.shell_mut().pack_store_mut().purge_atlas()
    }

    /// Builds the Control `mux.open_link` request for a drained hyperlink host effect.
    #[must_use]
    pub fn link_request_for_open(
        &self,
        row: u16,
        column: u16,
        session: String,
        expected: String,
    ) -> Option<LinkRequest> {
        self.runtime
            .link_request_for_open(row, column, session, expected)
    }

    /// Atomically polls one control-plane turn for [`crate::mux_control_session::MuxControlSession`]:
    /// catches up live clock, polls parked/active PTYs when the host does not own visible PTY
    /// polling, drains control effects via [`Self::handle_control_event`], and snapshots all
    /// correlated outbound metadata under one lock.
    pub(crate) fn poll_control_turn(&mut self, input: ControlTurnPollInput<'_>) -> OutboundTurn
    where
        C: LiveClockCatchUp,
    {
        let mut need_wake = false;
        let clock_now_ms = {
            let guard = self.runtime_mut();
            guard.catch_up_live_clock();
            let now_ms = guard.now_ms();
            if guard.host_owns_visible_pty() {
                if now_ms.saturating_sub(*input.last_parked_status_sync) >= 500 {
                    *input.last_parked_status_sync = now_ms;
                    need_wake |= guard.sync_parked_background_sessions();
                }
            } else if let Err(err) = guard.poll_active_terminal_from_bridge() {
                eprintln!("owo-mux active terminal poll error: {err}");
            }
            now_ms
        };
        let effects = self.handle_control_event();
        let guard = self.runtime_mut();
        if need_wake && effects.wake == WakeHint::Idle {
            guard.notify_host_wake();
        }
        guard.snapshot_outbound_turn(effects, clock_now_ms, &input)
    }

    /// Applies one batch of [`ControlDelta`] mutations atomically under a single lock.
    pub(crate) fn apply_control_deltas(&mut self, deltas: Vec<ControlDelta>) {
        self.runtime.apply_control_deltas(deltas);
    }

    /// Runs the 1Hz power/caffeine worker thread against `controller`, independent of frame ticks.
    pub fn run_caffeine(
        controller: Arc<Mutex<Self>>,
        socket: Option<PathBuf>,
        rx: std::sync::mpsc::Receiver<Value>,
        shutdown: Arc<AtomicBool>,
    ) {
        crate::runtime_bridge::run_caffeine_on_controller(controller, socket, rx, shutdown);
    }
}

#[cfg(test)]
pub(crate) use tests::{contains_dot_shell_token, strip_rust_comments_and_strings};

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

    /// Strips line/block comments, string/raw-string literals, and char/byte literals while
    /// preserving Rust lifetime tokens (`'a`, `'static`, `'label`) for prod-only static ratchets.
    pub(crate) fn strip_rust_comments_and_strings(src: &str) -> String {
        let bytes = src.as_bytes();
        let mut out = String::with_capacity(src.len());
        let mut i = 0usize;
        let mut block_depth = 0usize;
        let mut in_line_comment = false;
        let mut in_string = false;
        while i < bytes.len() {
            if in_line_comment {
                if bytes[i] == b'\n' {
                    in_line_comment = false;
                    out.push('\n');
                }
                i += 1;
                continue;
            }
            if block_depth > 0 {
                if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    block_depth += 1;
                    i += 2;
                } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    block_depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
                continue;
            }
            if in_string {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else if bytes[i] == b'"' {
                    in_string = false;
                    out.push('"');
                    i += 1;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                in_line_comment = true;
                i += 2;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth = 1;
                i += 2;
                continue;
            }
            // Skip char/byte literals (`'"'`, `b'"'`, `'\''`, `'\u{22}'`) without swallowing lifetimes.
            if bytes[i] == b'\'' {
                if i + 2 < bytes.len() && bytes[i + 1] == b'\\' {
                    let mut j = i + 2;
                    while j < bytes.len() && bytes[j] != b'\n' {
                        if bytes[j] == b'\\' && j + 1 < bytes.len() {
                            j += 2;
                            continue;
                        }
                        if bytes[j] == b'\'' {
                            out.push_str("''");
                            i = j + 1;
                            break;
                        }
                        j += 1;
                    }
                    if i == j + 1 {
                        continue;
                    }
                } else if let Some(ch) = src[i + 1..].chars().next() {
                    let next_idx = i + 1 + ch.len_utf8();
                    if ch != '\''
                        && ch != '\n'
                        && next_idx < bytes.len()
                        && bytes[next_idx] == b'\''
                    {
                        out.push_str("''");
                        i = next_idx + 1;
                        continue;
                    }
                }
            }
            // Handle raw string literals (`r"..."`, `r#"..."#`, `br"..."`, `cr"..."`).
            if bytes[i] == b'r'
                && (i == 0
                    || !bytes[i - 1].is_ascii_alphanumeric()
                    || matches!(bytes[i - 1], b'b' | b'c'))
            {
                let mut hashes = 0usize;
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    out.push_str("\"\"");
                    j += 1;
                    while j < bytes.len() {
                        if bytes[j] == b'"' {
                            let mut closing = 0usize;
                            while closing < hashes
                                && j + 1 + closing < bytes.len()
                                && bytes[j + 1 + closing] == b'#'
                            {
                                closing += 1;
                            }
                            if closing == hashes {
                                j += 1 + hashes;
                                break;
                            }
                        }
                        if bytes[j] == b'\n' {
                            out.push('\n');
                        }
                        j += 1;
                    }
                    i = j;
                    continue;
                }
            }
            if bytes[i] == b'"' {
                in_string = true;
                out.push('"');
                i += 1;
                continue;
            }
            out.push(bytes[i] as char);
            i += 1;
        }
        out
    }

    pub(crate) fn contains_dot_shell_token(code: &str) -> bool {
        let bytes = code.as_bytes();
        let needle = b".shell";
        let mut idx = 0usize;
        while let Some(pos) = code[idx..].find(".shell") {
            let abs = idx + pos;
            let after = abs + needle.len();
            let boundary = after >= bytes.len()
                || !(bytes[after].is_ascii_alphanumeric() || bytes[after] == b'_');
            if boundary {
                return true;
            }
            idx = abs + 1;
        }
        false
    }

    #[test]
    fn strip_rust_comments_and_strings_handles_char_byte_literals_and_lifetimes() {
        let sample = r#"fn f<'a>(c: char) -> bool { c == '"' || b'"' == b'\'' || c == '\"' } // comment "x"
let after = UnixStream::connect("ignored");"#;
        let stripped = strip_rust_comments_and_strings(sample);
        assert!(stripped.contains("fn f<'a>"));
        assert!(stripped.contains("UnixStream::connect(\"\")"));
        assert!(!stripped.contains("ignored"));
        assert!(!stripped.contains("comment"));
    }

    #[test]
    fn appkit_and_headless_observe_the_same_effects_for_equivalent_input() -> TestResult {
        // Trigger both a concrete HostEffect (Cmd+R -> LiveRefresh) and a concrete ControlEffect
        // (Cmd+N -> CreateSession) through the REAL AppKit seam (`handle_input`) and REAL
        // headless seam (`set_host_effect_executor` + `handle_inject`).
        let batch = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "r".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::KeyTap {
                    key: "n".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::AdvanceMs { ms: 350 },
            ],
            ..InjectBatchParams::default()
        };

        let mut appkit = demo_controller()?;
        appkit.runtime_mut().build_scene(1_440, 900, 1.0)?;
        let mut appkit_sink = RecordingHostEffectExecutor::new();
        let appkit_outcome = appkit.handle_input(&batch, 1_440, 900, false, &mut appkit_sink);
        let _ = appkit_outcome.result?;
        let appkit_control = appkit.collect_control_effects().control;

        let mut headless = demo_controller()?;
        headless.runtime_mut().build_scene(1_440, 900, 1.0)?;
        let headless_sink = Arc::new(Mutex::new(RecordingHostEffectExecutor::new()));
        headless.set_host_effect_executor(Some(Arc::clone(&headless_sink)
            as Arc<Mutex<dyn HostEffectExecutor + Send>>));
        let _ = headless.handle_inject(&batch)?;
        let headless_host = headless_sink
            .lock()
            .map_err(|_| "sink lock")?
            .executed
            .clone();
        let headless_control = headless.collect_control_effects().control;

        assert!(
            appkit_sink.executed.contains(&HostEffect::LiveRefresh),
            "expected non-empty LiveRefresh host effect, got {:?}",
            appkit_sink.executed
        );
        assert!(
            appkit_control
                .iter()
                .any(|e| matches!(e, ControlEffect::Pty(PtyShellAction::CreateSession { .. }))),
            "expected non-empty CreateSession control effect, got {appkit_control:?}"
        );
        assert_eq!(appkit_sink.executed, headless_host);
        assert_eq!(appkit_control, headless_control);
        Ok(())
    }

    #[test]
    fn main_rs_has_zero_shell_reach_through() -> TestResult {
        let main_prod = include_str!("main.rs")
            .split("\n#[cfg(test)]\nmod tests")
            .next()
            .ok_or("main.rs missing prod section")?;
        let code = strip_rust_comments_and_strings(main_prod);
        assert!(
            !contains_dot_shell_token(&code) && !code.contains(".shell_mut("),
            "main.rs must not reach through BoringShell (.shell / .shell() / .shell_mut())"
        );
        assert!(
            code.contains(".handle_input("),
            "AppKit input must enter through MuxController::handle_input"
        );
        assert!(
            !code.contains(".collect_host_effects("),
            "main.rs must drain host effects exclusively through MuxController seams"
        );
        assert!(
            code.contains("impl HostEffectExecutor for AppKitHostEffectExecutor"),
            "main.rs must use the shared HostEffectExecutor drain"
        );
        let activate_calls = code.matches("activate_external_app_pid(").count();
        assert_eq!(
            activate_calls, 2,
            "main.rs must contain exactly 1 definition + 1 single call site for activate_external_app_pid, found {activate_calls}"
        );
        Ok(())
    }

    #[test]
    fn docked_external_app_click_emits_and_executes_exactly_one_activation_across_appkit_and_headless()
    -> TestResult {
        use crate::external_view::{ExternalAppViewState, EXTERNAL_VIEWPORT_HIT_ID};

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
            let _ = controller.drain_host_effects_with(&mut setup_sink);
            controller.runtime_mut().build_scene(1_440, 900, 2.0)?;
            Ok(controller)
        }

        let batch = click(EXTERNAL_VIEWPORT_HIT_ID);

        let mut appkit = make_docked_controller()?;
        let mut appkit_sink = RecordingHostEffectExecutor::new();
        let appkit_outcome = appkit.handle_input(&batch, 1_440, 900, false, &mut appkit_sink);
        let _ = appkit_outcome.result?;
        assert_eq!(appkit_sink.external_activations(), vec![42_424]);
        // Subsequent drain emits zero duplicate activations.
        assert_eq!(appkit.drain_host_effects_with(&mut appkit_sink), 0);
        assert_eq!(appkit_sink.external_activations(), vec![42_424]);

        let mut headless = make_docked_controller()?;
        let headless_sink = Arc::new(Mutex::new(RecordingHostEffectExecutor::new()));
        headless.set_host_effect_executor(Some(Arc::clone(&headless_sink)
            as Arc<Mutex<dyn HostEffectExecutor + Send>>));
        let _ = headless.handle_inject(&batch)?;
        let headless_exec = headless_sink.lock().map_err(|_| "sink lock")?;
        assert_eq!(headless_exec.external_activations(), vec![42_424]);
        assert_eq!(appkit_sink.executed, headless_exec.executed);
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
        let cfg = serde_json::json!({
            crate::screensaver::KEY_ENABLED: true,
            crate::screensaver::KEY_IDLE_MINUTES: 5
        });
        let _ = controller
            .runtime_mut()
            .apply_config_map(cfg.as_object().ok_or("config obj")?)?;
        assert_eq!(
            controller.runtime().screensaver().phase(),
            ScreensaverPhase::Inactive
        );

        let started = std::time::Instant::now();
        clock.advance_ms(300_000);
        let effects = controller.handle_tick(1_440, 900);
        assert_eq!(controller.runtime().now_ms(), 301_000);
        assert_eq!(
            effects.wake,
            WakeHint::Dirty,
            "crossing screensaver idle threshold via handle_tick must return WakeHint::Dirty"
        );
        assert_ne!(
            controller.runtime().screensaver().phase(),
            ScreensaverPhase::Inactive,
            "handle_tick must advance screensaver/caffeine state without wall-sleep"
        );
        assert!(
            started.elapsed().as_millis() < 50,
            "caffeine/screensaver clock tick must not wall-sleep"
        );
        Ok(())
    }

    #[test]
    fn handle_tick_and_handle_control_event_keep_host_and_control_queues_isolated() -> TestResult {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let mut controller = demo_controller()?;
        controller
            .runtime_mut()
            .set_host_wake_callback(Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }));

        {
            let mut outbox = controller.runtime_mut().lock_outbox();
            outbox.clipboard_copy = Some("from-host".into());
            outbox.monitor_actions.push(MonitorAction::UpdateNow);
        }

        let tick_effects = controller.handle_tick(1_440, 900);
        assert!(
            tick_effects
                .host
                .iter()
                .any(|e| e == &HostEffect::ClipboardCopy {
                    text: "from-host".into()
                }),
            "handle_tick must drain host effects"
        );
        assert!(
            tick_effects.control.is_empty(),
            "handle_tick must leave control effects queued for handle_control_event"
        );

        {
            let mut outbox = controller.runtime_mut().lock_outbox();
            outbox.clipboard_copy = Some("keep-for-host".into());
        }
        let ctrl_effects = controller.handle_control_event();
        assert!(
            ctrl_effects
                .control
                .contains(&ControlEffect::Monitor(MonitorAction::UpdateNow))
        );
        assert!(ctrl_effects.host.is_empty());

        let mut sink = RecordingHostEffectExecutor::new();
        assert_eq!(controller.drain_host_effects_with(&mut sink), 1);
        assert_eq!(
            sink.executed,
            vec![HostEffect::ClipboardCopy {
                text: "keep-for-host".into()
            }]
        );

        // Seed a real pending live-data scope change on a live-workspace controller:
        // while occluded, handle_control_event must skip poll_live_data and emit 0 host wakes;
        // once unoccluded, poll_live_data runs BEFORE collect_control_effects so the update
        // wakes AppKit and drains in the very same MuxEffects batch.
        let live_wakes = Arc::new(AtomicUsize::new(0));
        let live_wakes_cb = Arc::clone(&live_wakes);
        let mut live_ctrl = MuxController::new(MuxRuntime::new_live_with_probe(
            ManualClock::new(2_000),
            SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(PathBuf::from("/tmp/owo-687-initial")),
            Arc::new(crate::host_probe::FakeHostProbe::default()),
        )?);
        live_ctrl
            .runtime_mut()
            .set_host_wake_callback(Arc::new(move || {
                live_wakes_cb.fetch_add(1, Ordering::SeqCst);
            }));
        let _ = live_ctrl.handle_control_event();
        let active_id = live_ctrl
            .runtime()
            .shell()
            .left_rail()
            .active_session_id()
            .to_owned();
        let _ = live_ctrl.on_window_lifecycle(WindowLifecycleEvent::Occluded(true));
        live_ctrl
            .runtime_mut()
            .shell_mut()
            .apply_session_cwd(&active_id, "/tmp/owo-687-occlusion-scope");
        let wakes_before = live_wakes.load(Ordering::SeqCst);
        let occluded_effects = live_ctrl.handle_control_event();
        assert_eq!(
            occluded_effects.wake,
            WakeHint::Idle,
            "occluded handle_control_event must not poll live data or mark dirty"
        );
        assert_eq!(
            live_wakes.load(Ordering::SeqCst),
            wakes_before,
            "occluded handle_control_event must fire zero host wakes"
        );

        // Unocclude: now handle_control_event polls live data BEFORE draining control effects.
        assert!(live_ctrl.on_window_lifecycle(WindowLifecycleEvent::Occluded(false)));
        let visible_effects = live_ctrl.handle_control_event();
        assert_eq!(
            visible_effects.wake,
            WakeHint::Dirty,
            "unoccluded handle_control_event must drain deferred live-data scope update"
        );
        assert_eq!(live_wakes.load(Ordering::SeqCst), wakes_before + 1);
        Ok(())
    }

    #[test]
    fn handle_tick_emits_terminal_grid_resize_with_dirty_wake_and_occlusion_clears_fast_motion()
    -> TestResult {
        let mut controller = demo_controller()?;
        let _ = controller.bootstrap_window(1_440, 900, 1.0, 60)?;
        let effects = controller.handle_tick(900, 600);
        assert!(
            effects
                .host
                .iter()
                .any(|e| matches!(e, HostEffect::TerminalGridResize { cols, rows } if *cols > 0 && *rows > 0)),
            "handle_tick must emit HostEffect::TerminalGridResize when viewport grid differs, got {:?}",
            effects.host
        );
        assert_eq!(
            effects.wake,
            WakeHint::Dirty,
            "TerminalGridResize emitted by handle_tick must mark WakeHint::Dirty"
        );

        // Establish continuous pacer cadence on the first clean poll, then a clean tick
        // immediately within the pacer interval must skip rendering, and occlusion must clear
        // cached fast motion.
        let rendered = controller.prepare_frame(
            FramePrepareParams {
                now_ns: 100_000_000,
                display_hz: 120,
                width: 900,
                height: 600,
                scale: 1.0,
                dirty: false,
            },
            |hz| MuxFrameStats {
                display_hz: 120,
                target_hz: Some(hz),
                ..MuxFrameStats::default()
            },
        )?;
        assert!(rendered.is_some(), "initial prepare_frame must render a scene");
        let _ = controller.finish_frame(102_000_000);
        let clean = controller.prepare_frame(
            FramePrepareParams {
                now_ns: 103_000_000,
                display_hz: 120,
                width: 900,
                height: 600,
                scale: 1.0,
                dirty: false,
            },
            |hz| MuxFrameStats {
                display_hz: 120,
                target_hz: Some(hz),
                ..MuxFrameStats::default()
            },
        )?;
        assert!(clean.is_none(), "clean idle prepare_frame within cadence must skip render");

        controller.last_tick_fast_motion = true;
        let _ = controller.on_window_lifecycle(WindowLifecycleEvent::Occluded(true));
        assert!(
            !controller.last_tick_fast_motion,
            "entering occlusion must clear cached last_tick_fast_motion"
        );
        let driver = controller.select_present_driver(PresentScheduleInput {
            now_ns: 200_000_000,
            display_hz: 120,
            dirty: false,
            pty_burst_active: false,
            pending_resize_ms: None,
            live_resizing: false,
            pty_fd_wakeup_armed: true,
        });
        assert_eq!(
            driver,
            PresentDriver::Parked,
            "occluded controller must stay parked instead of retaining stale FastMotion"
        );
        Ok(())
    }

    #[test]
    fn handle_input_drains_partial_host_effects_on_error_and_handle_inject_rejects_poisoned_executor()
    -> TestResult {
        let mut controller = demo_controller()?;
        controller.runtime_mut().build_scene(1_440, 900, 1.0)?;
        let failing_batch = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyTap {
                    key: "r".into(),
                    modifiers: vec!["cmd".into()],
                    count: 1,
                },
                InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("nonexistent_target_687".into()),
                    meta: false,
                },
            ],
            ..InjectBatchParams::default()
        };
        let mut sink = RecordingHostEffectExecutor::new();
        let outcome = controller.handle_input(&failing_batch, 1_440, 900, false, &mut sink);
        assert!(outcome.result.is_err(), "unknown target_id must error");
        assert_eq!(outcome.wake_action, InputWakeAction::MarkDirty);
        assert!(
            sink.executed.contains(&HostEffect::LiveRefresh),
            "partial host effects queued before a mid-batch error must still drain"
        );

        // Poisoned shared HostEffectExecutor must surface a clean RenderError without panicking.
        let poisoned_exec = Arc::new(Mutex::new(RecordingHostEffectExecutor::new()));
        let poison_clone = Arc::clone(&poisoned_exec);
        let _ = std::thread::spawn(move || {
            let _guard = poison_clone.lock();
            std::panic::resume_unwind(Box::new(()));
        })
        .join();
        controller.set_host_effect_executor(Some(
            poisoned_exec as Arc<Mutex<dyn HostEffectExecutor + Send>>,
        ));
        let err = controller
            .handle_inject(&click("session_tile_mux-dev"))
            .err()
            .ok_or("expected poisoned executor error")?;
        assert!(err.to_string().contains("poisoned"), "unexpected err: {err}");
        Ok(())
    }

    #[test]
    fn classify_input_wake_action_defers_pre_echo_for_pure_pty_and_marks_dirty_on_local_ui_delta() {
        use crate::headless::DispatchedInput;

        let base_snap = LocalUiInputSnapshot {
            attached: true,
            scroll_offset: 0,
            overlay_fp: 42,
            focused_panel: None,
            cursor_blink_visible: true,
            hold_delete_active: false,
            pressed_keycap: None,
            right_panel_open: false,
            term_generation: 10,
            has_pending_chords: false,
            display_awake_active: false,
            screensaver_phase: ScreensaverPhase::Inactive,
        };
        let make_outcome = |actions: &[&str], pure_pty_key_batch: bool| ShellInjectOutcome {
            dispatched: actions
                .iter()
                .map(|a| DispatchedInput {
                    timestamp_ms: 1,
                    action: (*a).to_owned(),
                    hit_target_id: Some("terminal_viewport".to_owned()),
                    point: None,
                })
                .collect(),
            end_clock_ms: 1,
            focused_id: Some("terminal_viewport".to_owned()),
            monitor_overlay: MonitorOverlay::Closed,
            settings_open: false,
            command_palette_open: false,
            helper_modal_open: false,
            session_picker_open: false,
            buddy_picker_open: false,
            ticket_modal_open: false,
            auth_popover_open: false,
            right_panel_open: false,
            hold_delete_triggered: false,
            pure_pty_key_batch,
        };

        let text_ev = [InjectEvent::Text {
            text: "a".to_owned(),
        }];
        assert_eq!(
            classify_input_wake_action(
                &text_ev,
                &make_outcome(&["text:pty_stream"], true),
                base_snap,
                base_snap,
                false,
            ),
            InputWakeAction::RecordPtyActivityOnly
        );
        let tap_ev = [InjectEvent::KeyTap {
            key: "Enter".to_owned(),
            modifiers: Vec::new(),
            count: 1,
        }];
        assert_eq!(
            classify_input_wake_action(
                &tap_ev,
                &make_outcome(&["key_tap:enter->pty"], true),
                base_snap,
                base_snap,
                false,
            ),
            InputWakeAction::RecordPtyActivityOnly
        );
        let esc_ev = [
            InjectEvent::KeyDown {
                key: "Escape".to_owned(),
                modifiers: Vec::new(),
            },
            InjectEvent::KeyTap {
                key: "Escape".to_owned(),
                modifiers: Vec::new(),
                count: 1,
            },
        ];
        assert_eq!(
            classify_input_wake_action(
                &esc_ev,
                &make_outcome(&["key_down:escape", "key_tap:escape->pty"], true),
                base_snap,
                base_snap,
                false,
            ),
            InputWakeAction::RecordPtyActivityOnly
        );
        let key_up_ev = [InjectEvent::KeyUp {
            key: "a".to_owned(),
            modifiers: Vec::new(),
        }];
        assert_eq!(
            classify_input_wake_action(
                &key_up_ev,
                &make_outcome(&["key_up:a"], false),
                base_snap,
                base_snap,
                true,
            ),
            InputWakeAction::RecordPtyActivityOnly
        );
        assert_eq!(
            classify_input_wake_action(
                &key_up_ev,
                &make_outcome(&["key_up:a"], false),
                base_snap,
                base_snap,
                false,
            ),
            InputWakeAction::NoOp
        );
        let cmd_key_up_ev = [InjectEvent::KeyUp {
            key: "k".to_owned(),
            modifiers: vec!["cmd".to_owned()],
        }];
        assert_eq!(
            classify_input_wake_action(
                &cmd_key_up_ev,
                &make_outcome(&["key_up:k"], false),
                base_snap,
                base_snap,
                true,
            ),
            InputWakeAction::NoOp
        );
        for (label, changed) in [
            ("overlay_fp", LocalUiInputSnapshot { overlay_fp: 99, ..base_snap }),
            ("scroll_offset", LocalUiInputSnapshot { scroll_offset: 12, ..base_snap }),
            ("cursor_blink", LocalUiInputSnapshot { cursor_blink_visible: false, ..base_snap }),
            ("focused_panel", LocalUiInputSnapshot { focused_panel: Some(PanelFocus::LeftRail), ..base_snap }),
            ("detached", LocalUiInputSnapshot { attached: false, ..base_snap }),
            ("hold_delete", LocalUiInputSnapshot { hold_delete_active: true, ..base_snap }),
            ("pressed_keycap", LocalUiInputSnapshot { pressed_keycap: Some(KeybarKeyId::CmdK), ..base_snap }),
            ("display_awake", LocalUiInputSnapshot { display_awake_active: true, ..base_snap }),
            ("screensaver_phase", LocalUiInputSnapshot { screensaver_phase: ScreensaverPhase::Active, ..base_snap }),
        ] {
            assert_eq!(
                classify_input_wake_action(
                    &text_ev,
                    &make_outcome(&["text:pty_stream"], true),
                    base_snap,
                    changed,
                    false,
                ),
                InputWakeAction::MarkDirty,
                "local UI change '{label}' must force MarkDirty"
            );
        }
        assert_eq!(
            classify_input_wake_action(
                &text_ev,
                &make_outcome(&["text:command_palette"], false),
                base_snap,
                base_snap,
                false,
            ),
            InputWakeAction::MarkDirty
        );
        assert_eq!(
            classify_input_wake_action(
                &tap_ev,
                &make_outcome(&["key_tap:pageup->scroll"], false),
                base_snap,
                base_snap,
                false,
            ),
            InputWakeAction::MarkDirty
        );
        let click_ev = [InjectEvent::PointerClick {
            x: 10.0,
            y: 10.0,
            button: Some("left".to_owned()),
            count: 1,
            target_id: None,
            meta: false,
        }];
        assert_eq!(
            classify_input_wake_action(
                &click_ev,
                &make_outcome(&["text:pty_stream"], true),
                base_snap,
                base_snap,
                false,
            ),
            InputWakeAction::MarkDirty
        );
    }

    #[test]
    fn handle_input_defers_pre_echo_uniformly_for_primary_and_contextual_terminal_slots()
    -> TestResult {
        use std::os::unix::net::UnixStream;

        let mut controller = demo_controller()?;
        let (p_client, _p_peer) = UnixStream::pair()?;
        controller
            .runtime_mut()
            .shell_mut()
            .attach_active_pty_stream(p_client)?;
        controller.runtime_mut().build_scene(1_440, 900, 1.0)?;

        let mut sink = RecordingHostEffectExecutor::new();
        let text_batch = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::Text { text: "a".into() }],
            ..InjectBatchParams::default()
        };
        let primary_out = controller.handle_input(&text_batch, 1_440, 900, false, &mut sink);
        assert!(primary_out.result?.pure_pty_key_batch);
        assert_eq!(
            primary_out.wake_action,
            InputWakeAction::RecordPtyActivityOnly,
            "attached primary PTY typing must defer pre-echo repaint"
        );

        // Mount and focus a Print contextual PTY slot and verify identical wake classification.
        let pv_payload = serde_json::json!({
            "device_id": "h2c",
            "device_name": "Bambu H2C",
            "state": "printing",
            "stage": "Printing",
            "progress_pct": 50
        });
        let pv = crate::print_view::PrintViewState::from_state_payload(
            pv_payload.as_object().ok_or("pv obj")?,
        )
        .ok_or("valid pv")?;
        let (c_client, mut c_peer) = UnixStream::pair()?;
        let (mut p_peer, c_client) = (_p_peer, c_client);
        {
            let shell = controller.runtime_mut().shell_mut();
            shell.surfaces_mut().insert_print_view(pv);
            shell.left_rail_mut().upsert_surface_tile(
                crate::surface_registry::print_tile_from_rail_args(
                    "print:h2c",
                    "Bambu H2C",
                    "printing",
                ),
            );
            assert!(shell.select_session("print:h2c"));
            shell.bind_contextual_pty_session("print:h2c", "ctx-h2c", Some("CLAUDE · LOW"));
            shell.attach_pty_stream_for_session("ctx-h2c", c_client)?;
            shell.right_panel_mut().ctx_agent_focused = true;
        }
        controller.runtime_mut().build_scene(1_440, 900, 1.0)?;
        let ctx_out = controller.handle_input(&text_batch, 1_440, 900, false, &mut sink);
        assert!(ctx_out.result?.pure_pty_key_batch);
        assert_eq!(
            ctx_out.wake_action,
            InputWakeAction::RecordPtyActivityOnly,
            "attached contextual PTY typing must defer pre-echo repaint via structured slot dispatch"
        );

        // Positive contextual KeyTap chords: Enter, Ctrl+C, and [KeyDown(Escape), KeyTap(Escape)].
        let key_enter = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            }],
            ..InjectBatchParams::default()
        };
        let enter_out = controller.handle_input(&key_enter, 1_440, 900, false, &mut sink);
        assert!(enter_out.result?.pure_pty_key_batch);
        assert_eq!(enter_out.wake_action, InputWakeAction::RecordPtyActivityOnly);

        let key_ctrl_c = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "c".into(),
                modifiers: vec!["ctrl".into()],
                count: 1,
            }],
            ..InjectBatchParams::default()
        };
        let ctrl_c_out = controller.handle_input(&key_ctrl_c, 1_440, 900, false, &mut sink);
        assert!(ctrl_c_out.result?.pure_pty_key_batch);
        assert_eq!(ctrl_c_out.wake_action, InputWakeAction::RecordPtyActivityOnly);

        let esc_pair = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![
                InjectEvent::KeyDown {
                    key: "Escape".into(),
                    modifiers: Vec::new(),
                },
                InjectEvent::KeyTap {
                    key: "Escape".into(),
                    modifiers: Vec::new(),
                    count: 1,
                },
            ],
            ..InjectBatchParams::default()
        };
        let esc_out = controller.handle_input(&esc_pair, 1_440, 900, false, &mut sink);
        assert!(esc_out.result?.pure_pty_key_batch);
        assert_eq!(esc_out.wake_action, InputWakeAction::RecordPtyActivityOnly);

        // Negative counterexamples on contextual slot: PageUp scrollback, Cmd+F open search,
        // and typing into search MUST produce pure_pty_key_batch=false and MarkDirty.
        let page_up = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "PageUp".into(),
                modifiers: Vec::new(),
                count: 1,
            }],
            ..InjectBatchParams::default()
        };
        let page_out = controller.handle_input(&page_up, 1_440, 900, false, &mut sink);
        assert!(!page_out.result?.pure_pty_key_batch);
        assert_eq!(page_out.wake_action, InputWakeAction::MarkDirty);

        let cmd_f = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "f".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            }],
            ..InjectBatchParams::default()
        };
        let search_open_out = controller.handle_input(&cmd_f, 1_440, 900, false, &mut sink);
        assert!(!search_open_out.result?.pure_pty_key_batch);
        assert_eq!(search_open_out.wake_action, InputWakeAction::MarkDirty);

        let search_type_out = controller.handle_input(&text_batch, 1_440, 900, false, &mut sink);
        assert!(!search_type_out.result?.pure_pty_key_batch);
        assert_eq!(search_type_out.wake_action, InputWakeAction::MarkDirty);

        // Close search, then verify BuddyModalContext attached vs detached pre-echo parity.
        let esc_close = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "Escape".into(),
                modifiers: Vec::new(),
                count: 1,
            }],
            ..InjectBatchParams::default()
        };
        let _ = controller.handle_input(&esc_close, 1_440, 900, false, &mut sink);

        let (b_client, mut b_peer) = UnixStream::pair()?;
        let open_buddy = InjectBatchParams {
            surface: Some("mux".into()),
            events: vec![InjectEvent::KeyTap {
                key: "k".into(),
                modifiers: vec!["cmd".into()],
                count: 2,
            }],
            ..InjectBatchParams::default()
        };
        let _ = controller.handle_input(&open_buddy, 1_440, 900, false, &mut sink).result?;
        {
            let shell = controller.runtime_mut().shell_mut();
            shell.bind_contextual_pty_session("buddy:workspace", "ctx-buddy", Some("CODEX · LOW"));
            shell.attach_pty_stream_for_session("ctx-buddy", b_client)?;
        }
        controller.runtime_mut().build_scene(1_440, 900, 1.0)?;
        let buddy_out = controller.handle_input(&text_batch, 1_440, 900, false, &mut sink);
        assert!(buddy_out.result?.pure_pty_key_batch);
        assert_eq!(buddy_out.wake_action, InputWakeAction::RecordPtyActivityOnly);

        // Detached contextual slot must NOT defer repaint (pure_pty_key_batch == false).
        {
            let shell = controller.runtime_mut().shell_mut();
            if let Some(term) = shell.terminal_for_session_mut("ctx-buddy") {
                term.detach_stream();
            }
        }
        let buddy_detached = controller.handle_input(&text_batch, 1_440, 900, false, &mut sink);
        assert!(!buddy_detached.result?.pure_pty_key_batch);
        assert_eq!(buddy_detached.wake_action, InputWakeAction::MarkDirty);

        let mut buf = [0u8; 16];
        let n_p = std::io::Read::read(&mut p_peer, &mut buf)?;
        assert_eq!(&buf[..n_p], b"a");
        let n_c = std::io::Read::read(&mut c_peer, &mut buf)?;
        assert_eq!(&buf[..n_c], b"a\r\x03\x1b");
        let n_b = std::io::Read::read(&mut b_peer, &mut buf)?;
        assert_eq!(&buf[..n_b], b"a");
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
            .ok_or("set_caffeine must lock controller")?;
        let write_at = body
            .find("write_owod_global_config")
            .ok_or("set_caffeine must persist mux.caffeine")?;
        assert!(
            lock_at < write_at,
            "set_caffeine must acquire controller.lock() before write_owod_global_config"
        );
        Ok(())
    }

    fn parse_enum_variants(src: &str, enum_name: &str) -> Result<Vec<String>, String> {
        let marker = format!("pub enum {enum_name} {{");
        let start = src
            .find(&marker)
            .ok_or_else(|| format!("missing `{marker}`"))?
            + marker.len();
        let rest = &src[start..];
        let mut depth = 1usize;
        let mut body = String::new();
        for ch in rest.chars() {
            match ch {
                '{' => {
                    depth += 1;
                    body.push(ch);
                }
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    body.push(ch);
                }
                _ => body.push(ch),
            }
        }
        let mut variants = Vec::new();
        let mut brace_depth = 0usize;
        for raw_line in body.lines() {
            let line = raw_line.split("//").next().unwrap_or("").trim();
            if brace_depth == 0 && !line.is_empty() && !line.starts_with('#') {
                let ident: String = line
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if ident
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_uppercase())
                {
                    variants.push(ident);
                }
            }
            for ch in line.chars() {
                match ch {
                    '{' => brace_depth += 1,
                    '}' => brace_depth = brace_depth.saturating_sub(1),
                    _ => {}
                }
            }
        }
        Ok(variants)
    }

    #[test]
    fn mux_controller_is_single_real_coordinator_with_zero_dead_effects_or_tick_duplication()
    -> TestResult {
        let mc_prod = strip_rust_comments_and_strings(
            include_str!("mux_controller.rs")
                .split("\n#[cfg(test)]\nmod tests")
                .next()
                .ok_or("mux_controller.rs missing prod section")?,
        );
        let main_prod = strip_rust_comments_and_strings(
            include_str!("main.rs")
                .split("\n#[cfg(test)]\nmod tests")
                .next()
                .ok_or("main.rs missing prod section")?,
        );
        let rb_prod = strip_rust_comments_and_strings(
            include_str!("runtime_bridge.rs")
                .split("\n#[cfg(test)]\nmod tests")
                .next()
                .ok_or("runtime_bridge.rs missing prod section")?,
        );
        let mcs_prod = strip_rust_comments_and_strings(
            include_str!("mux_control_session.rs")
                .split("\n#[cfg(test)]\nmod tests")
                .next()
                .ok_or("mux_control_session.rs missing prod section")?,
        );

        // (a) Production construction and ownership of MuxController in main.rs.
        let new_calls = main_prod.matches("MuxController::new(").count();
        assert!(
            new_calls >= 2,
            "main.rs must construct MuxController::new in windowed and capture/headless paths (found {new_calls})"
        );
        assert!(
            !main_prod.contains("Arc<Mutex<MuxRuntime<"),
            "main.rs must hold Arc<Mutex<MuxController<...>>> instead of Arc<Mutex<MuxRuntime<...>>>"
        );
        assert!(
            !main_prod.contains(".runtime()") && !main_prod.contains(".runtime_mut()"),
            "main.rs must interact through MuxController methods rather than reaching into .runtime()/.runtime_mut()"
        );
        for required in [".handle_input(", ".handle_tick(", ".finish_frame("] {
            assert!(
                main_prod.contains(required),
                "main.rs must route production coordination through MuxController::{required}"
            );
        }

        // (b) Every declared HostEffect and ControlEffect variant has a real producer inside
        //     `impl MuxController` (not a match arm) AND a real consumer in main.rs / mux_control_session.rs.
        let ctrl_impl_start = mc_prod
            .find("impl<T: MuxRenderTarget, C: Clock, B: AudioOutputBackend> MuxController<T, C, B>")
            .ok_or("missing impl MuxController block")?;
        let ctrl_impl_code = &mc_prod[ctrl_impl_start..];
        for (enum_name, prefix, consumer_code) in [
            ("HostEffect", "HostEffect::", main_prod.as_str()),
            ("ControlEffect", "ControlEffect::", mcs_prod.as_str()),
        ] {
            let variants = parse_enum_variants(&mc_prod, enum_name)?;
            assert!(
                !variants.is_empty(),
                "{enum_name} must declare at least one variant"
            );
            for variant in variants {
                let ctor = format!("{prefix}{variant}");
                let has_producer = ctrl_impl_code
                    .lines()
                    .any(|line| line.contains(&ctor) && !line.contains("=>"));
                assert!(
                    has_producer,
                    "unproduced {enum_name} variant `{variant}`: no `{ctor}` constructor inside impl MuxController"
                );
                assert!(
                    consumer_code.contains(&ctor),
                    "unconsumed {enum_name} variant `{variant}`: no `{ctor}` consumer in production adapter"
                );
            }
        }

        // (c) SessionTick, 8-Vec ControlEffect unpacking, ConnectedSessionState, and
        //     MuxControlSession `.shell` access (field OR method) are deleted.
        for (file, prod) in [
            ("runtime_bridge.rs", rb_prod.as_str()),
            ("mux_control_session.rs", mcs_prod.as_str()),
        ] {
            assert!(
                !prod.contains("struct SessionTick") && !prod.contains("SessionTick {"),
                "SessionTick shadow copy must be deleted from {file}"
            );
            assert!(
                !prod.contains("ConnectedSessionState"),
                "ConnectedSessionState must be deleted from {file}"
            );
            for forbidden_unpack in [
                "auth_actions =",
                "buddy_actions =",
                "monitor_actions =",
                "speak_actions =",
                "helper_approval_actions =",
                "config_undo_actions =",
                "mux_buddy_events =",
            ] {
                assert!(
                    !prod.contains(forbidden_unpack),
                    "{file} must not unpack ControlEffect back into `{forbidden_unpack}`"
                );
            }
        }
        assert!(
            mcs_prod.contains(".poll_control_turn(") && mcs_prod.contains(".apply_control_deltas("),
            "MuxControlSession must exchange batched turns/deltas through MuxController::poll_control_turn and apply_control_deltas"
        );
        assert!(
            ctrl_impl_code.contains("self.handle_control_event()"),
            "MuxController::poll_control_turn must delegate control drain to MuxController::handle_control_event"
        );
        assert!(
            !contains_dot_shell_token(&mcs_prod) && !mcs_prod.contains(".shell_mut("),
            "mux_control_session.rs must not reach through .shell field or .shell()/.shell_mut()"
        );

        // (d) main.rs must not duplicate handle_tick orchestration.
        for forbidden_tick in [
            ".poll_pending_chords(",
            ".tick_animations(",
            ".take_animation_dirty(",
            ".poll_terminal_result(",
            ".poll_live_data(",
            "fn resolve_fun_ambient_state(",
            "LocalUiInputSnapshot::capture(",
        ] {
            assert!(
                !main_prod.contains(forbidden_tick),
                "main.rs must not duplicate MuxController::handle_tick logic (`{forbidden_tick}`)"
            );
        }
        let tick_start = main_prod
            .find("fn run_frame_tick(")
            .ok_or("missing run_frame_tick in main.rs")?;
        let tick_end = main_prod[tick_start..]
            .find("fn ensure_target_class(")
            .map(|off| tick_start + off)
            .ok_or("missing ensure_target_class after run_frame_tick")?;
        assert!(
            main_prod[tick_start..tick_end].contains(".handle_tick("),
            "run_frame_tick must delegate tick orchestration to MuxController::handle_tick"
        );

        // (e) Deleted MuxRuntime shallow pass-through forwarders and stale-ID cross-lock helpers
        //     must stay deleted regardless of visibility.
        for forbidden_fwd in [
            "fn collect_host_effects(",
            "fn collect_control_effects(",
            "fn terminal_viewport_focused(",
            "fn terminal_report_event_types(",
            "fn terminal_cols(",
            "fn terminal_rows(",
            "fn terminal_is_attached(",
            "fn terminal_is_pooled(",
            "fn terminal_pending_outbound_len(",
            "fn terminal_scroll_offset(",
            "fn terminal_generation(",
            "fn habitat_is_moving(",
            "fn habitat_buddy_pose_and_col(",
            "fn right_panel_open(",
            "fn poll_pending_chords(",
            "fn tick_animations(",
            "fn take_animation_dirty(",
            "fn set_cmd_held(",
            "fn set_shift_held(",
            "fn set_alt_held(",
            "fn set_ctrl_held(",
            "fn cmd_held(",
            "fn hold_delete_active(",
            "fn pressed_keycap(",
            "fn has_blinking_status_pip(",
            "fn has_blinking_terminal_cursor(",
            "fn monitor_wire_inspector_open(",
            "fn wire_inspector_open(",
            "fn has_external_views(",
            "fn take_auth_actions(",
            "fn take_buddy_actions(",
            "fn take_monitor_actions(",
            "fn take_speak_actions(",
            "fn take_helper_approval_actions(",
            "fn take_config_undo_actions(",
            "fn take_mux_buddy_events(",
            "fn reduce_motion(",
            "fn dragged_session_id(",
            "fn cursor_viewport_rect(",
            "fn left_option_as_alt(",
            "fn right_option_as_alt(",
            "fn take_link_request(",
            "fn pty_bootstrap_state(",
            "fn pty_dispatch_state(",
        ] {
            assert!(
                !rb_prod.contains(forbidden_fwd),
                "deleted MuxRuntime forwarder/stale-ID helper `{forbidden_fwd}` must stay deleted"
            );
        }

        Ok(())
    }
}
