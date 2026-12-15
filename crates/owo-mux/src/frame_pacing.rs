//! Window occlusion (`0 fps` pause), Apple ProMotion deadline pacing (`120 Hz` / `60 Hz` /
//! variable refresh), demand-driven idle wake scheduling, and macOS `Reduce Motion` accessibility
//! support for `owo-mux` (`OwO-Workshop/owo-core-v2#11`, `#307`, `CHARTER.md` §§6, 10.6).

use std::time::Duration;

use crate::TARGET_REFRESH_HZ;

/// Nanoseconds per second for drift-free integer frame pacing arithmetic.
pub const NS_PER_SEC: u64 = 1_000_000_000;

/// Apple Silicon ProMotion peak refresh rate in Hz (aliases [`TARGET_REFRESH_HZ`]).
pub const PROMOTION_MAX_HZ: u32 = TARGET_REFRESH_HZ;

/// Standard non-ProMotion macOS display refresh rate in Hz.
pub const STANDARD_REFRESH_HZ: u32 = 60;

/// Idle Fun-mode ambient sprite animation cadence in Hz (~125 ms/frame).
pub const FUN_AMBIENT_ACTIVE_HZ: u32 = 8;

/// Idle Fun-mode snoozing buddy / slow ambient cadence in Hz (~500 ms/frame).
pub const FUN_AMBIENT_SNOOZING_HZ: u32 = 2;

/// Blinking warning / attention status pip cadence in Hz (~500 ms/frame).
pub const BLINKING_PIP_HZ: u32 = 2;

/// Slow idle background poll interval when visible with zero active animations (`1 Hz`).
pub const IDLE_POLL_INTERVAL_NS: u64 = NS_PER_SEC;

/// Active PTY / input burst poll cap in Hz (coalesces output bursts without 120 Hz spin).
pub const PTY_BURST_POLL_MAX_HZ: u32 = STANDARD_REFRESH_HZ;

/// Duration in milliseconds that recent input or PTY output keeps burst polling armed.
pub const PTY_BURST_HOLD_MS: u64 = 250;

/// Ambient animation demand level for Fun mode when no high-rate interaction is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FunAmbientState {
    /// No ambient animation active (`0 Hz`: Boring mode, buddy disabled, or `Reduce Motion`).
    #[default]
    Inactive,
    /// Buddy is snoozing or only slow ambient pips are active (`2 Hz`).
    Snoozing,
    /// Buddy / biome ambient sprite animations are running (`8 Hz`).
    Active,
}

/// AppKit `NSWindowOcclusionStateVisible` bit (`1UL << 1`).
pub const NS_WINDOW_OCCLUSION_STATE_VISIBLE: usize = 1 << 1;

/// Observed visibility state of the host `NSWindow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowOcclusionState {
    #[default]
    Visible,
    Occluded,
}

impl WindowOcclusionState {
    /// Decodes macOS `-[NSWindow occlusionState]` bitmask (`NSWindowOcclusionStateVisible = 1 << 1`).
    #[must_use]
    pub const fn from_nswindow_occlusion_state(raw_bits: usize) -> Self {
        if (raw_bits & NS_WINDOW_OCCLUSION_STATE_VISIBLE) != 0 {
            Self::Visible
        } else {
            Self::Occluded
        }
    }
}

/// Queries macOS `NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion` once.
///
/// Safe to call at startup or on `NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification`
/// instead of per-frame (avoiding 120 Hz ObjC messaging on the hot render loop).
#[must_use]
pub fn query_system_reduce_motion() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos_reduce_motion::query_accessibility_reduce_motion()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(target_os = "macos")]
mod macos_reduce_motion {
    use std::ffi::{c_char, c_void, CStr};
    use std::ptr::NonNull;

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_autoreleasePoolPush() -> Option<NonNull<c_void>>;
        fn objc_autoreleasePoolPop(pool: NonNull<c_void>);
        fn objc_getClass(name: *const c_char) -> Option<NonNull<c_void>>;
        fn sel_registerName(name: *const c_char) -> Option<NonNull<c_void>>;
        fn objc_msgSend();
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    struct AutoreleasePool {
        token: Option<NonNull<c_void>>,
    }

    impl AutoreleasePool {
        fn push() -> Self {
            // SAFETY: Balanced with `objc_autoreleasePoolPop` on drop.
            Self {
                token: unsafe { objc_autoreleasePoolPush() },
            }
        }
    }

    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            if let Some(token) = self.token.take() {
                // SAFETY: `token` came from `objc_autoreleasePoolPush` on this thread.
                unsafe { objc_autoreleasePoolPop(token) };
            }
        }
    }

    pub fn query_accessibility_reduce_motion() -> bool {
        let _pool = AutoreleasePool::push();
        let cls_name: &CStr = c"NSWorkspace";
        let sel_shared_name: &CStr = c"sharedWorkspace";
        let sel_responds_name: &CStr = c"respondsToSelector:";
        let sel_reduce_name: &CStr = c"accessibilityDisplayShouldReduceMotion";

        // SAFETY: Valid NUL-terminated C strings passed to ObjC runtime lookup functions.
        let Some(cls) = (unsafe { objc_getClass(cls_name.as_ptr()) }) else {
            return false;
        };
        let Some(sel_shared) = (unsafe { sel_registerName(sel_shared_name.as_ptr()) }) else {
            return false;
        };
        let Some(sel_responds) = (unsafe { sel_registerName(sel_responds_name.as_ptr()) }) else {
            return false;
        };
        let Some(sel_reduce) = (unsafe { sel_registerName(sel_reduce_name.as_ptr()) }) else {
            return false;
        };

        // SAFETY: `objc_msgSend` cast to exact non-variadic arm64/x86_64 C ABI signatures;
        // verify `respondsToSelector:` before messaging `accessibilityDisplayShouldReduceMotion`.
        unsafe {
            let msg_obj: unsafe extern "C" fn(
                NonNull<c_void>,
                NonNull<c_void>,
            ) -> Option<NonNull<c_void>> = std::mem::transmute(objc_msgSend as *const c_void);
            let Some(workspace) = msg_obj(cls, sel_shared) else {
                return false;
            };
            let msg_responds: unsafe extern "C" fn(
                NonNull<c_void>,
                NonNull<c_void>,
                NonNull<c_void>,
            ) -> i8 = std::mem::transmute(objc_msgSend as *const c_void);
            if msg_responds(workspace, sel_responds, sel_reduce) == 0 {
                return false;
            }
            let msg_bool: unsafe extern "C" fn(NonNull<c_void>, NonNull<c_void>) -> i8 =
                std::mem::transmute(objc_msgSend as *const c_void);
            msg_bool(workspace, sel_reduce) != 0
        }
    }
}

/// Requested render cadence from the viewer for the current tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityDemand {
    /// Nothing dirty and no active animations; sleep at `0 fps`.
    Idle,
    /// Continuous decorative/ambient animation; suppressed to `0 fps` under `Reduce Motion`.
    AmbientAnimation { desired_hz: u32 },
    /// Interactive live stream (e.g. `30-60 Hz` `shm` or `120 Hz` scroll/input).
    InteractiveStream { desired_hz: u32 },
    /// Discrete state change (cursor/text/focus update); always renders once when visible.
    DiscreteDirty,
}

/// Scheduling instruction returned by [`FramePacer::poll_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameAction {
    /// `NSWindow` is occluded — strictly `0 fps` with zero scheduled wakes.
    PausedOccluded,
    /// Window is visible but nothing requires a frame right now.
    IdleSleep,
    /// Render immediately and target completion by `deadline_ns`.
    RenderNow {
        frame_seq: u64,
        deadline_ns: u64,
        target_hz: u32,
        animations_enabled: bool,
    },
    /// Next scheduled frame is not yet due; sleep until `next_tick_ns`.
    WaitUntil { next_tick_ns: u64, target_hz: u32 },
}

/// Telemetry counters reported by [`FramePacer::metrics`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramePacingMetrics {
    pub presented_frames: u64,
    pub skipped_occluded_frames: u64,
    pub missed_deadlines: u64,
}

/// Drift-free integer-nanosecond frame pacer honoring `NSWindow` occlusion (`0 fps`),
/// ProMotion display deadlines, and cached macOS `Reduce Motion`.
#[derive(Debug, Clone)]
pub struct FramePacer {
    display_max_hz: u32,
    occlusion: WindowOcclusionState,
    reduce_motion: bool,
    last_render_ns: Option<u64>,
    last_poll_ns: Option<u64>,
    next_tick_ns: Option<u64>,
    active_frame_deadline_ns: Option<u64>,
    frame_seq: u64,
    presented_frames: u64,
    skipped_occluded_frames: u64,
    missed_deadlines: u64,
}

impl FramePacer {
    /// Constructs a ProMotion (`120 Hz`) pacer seeded once from macOS `Reduce Motion`.
    #[must_use]
    pub fn new_promotion() -> Self {
        Self::new(PROMOTION_MAX_HZ, query_system_reduce_motion())
    }

    /// Constructs a [`FramePacer`] with explicit peak refresh rate and `Reduce Motion` flag.
    #[must_use]
    pub const fn new(display_max_hz: u32, reduce_motion: bool) -> Self {
        let clamped = if display_max_hz == 0 {
            1
        } else if display_max_hz > 240 {
            240
        } else {
            display_max_hz
        };
        Self {
            display_max_hz: clamped,
            occlusion: WindowOcclusionState::Visible,
            reduce_motion,
            last_render_ns: None,
            last_poll_ns: None,
            next_tick_ns: None,
            active_frame_deadline_ns: None,
            frame_seq: 0,
            presented_frames: 0,
            skipped_occluded_frames: 0,
            missed_deadlines: 0,
        }
    }

    /// Integer frame budget in nanoseconds for `hz` (`None` when `hz == 0`).
    #[must_use]
    pub const fn frame_interval_ns(hz: u32) -> Option<u64> {
        if hz == 0 {
            None
        } else {
            Some(NS_PER_SEC / (hz as u64))
        }
    }

    /// Updates the active display's peak refresh rate (e.g., 60 Hz external vs 120 Hz ProMotion).
    pub fn set_display_max_hz(&mut self, display_max_hz: u32) {
        self.display_max_hz = display_max_hz.clamp(1, 240);
    }

    #[must_use]
    pub const fn display_max_hz(&self) -> u32 {
        self.display_max_hz
    }

    /// Updates `NSWindow` occlusion state directly. Becoming occluded clears pending deadlines
    /// so resuming later never triggers a catch-up frame burst.
    pub fn set_occluded(&mut self, occluded: bool) {
        let next = if occluded {
            WindowOcclusionState::Occluded
        } else {
            WindowOcclusionState::Visible
        };
        if next != self.occlusion {
            self.occlusion = next;
            self.next_tick_ns = None;
            self.last_render_ns = None;
            if occluded {
                self.active_frame_deadline_ns = None;
            }
        }
    }

    /// Applies raw `-[NSWindow occlusionState]` flags (`NSWindowOcclusionStateVisible = 1 << 1`).
    pub fn apply_nswindow_occlusion_bits(&mut self, raw_bits: usize) {
        let state = WindowOcclusionState::from_nswindow_occlusion_state(raw_bits);
        self.set_occluded(state == WindowOcclusionState::Occluded);
    }

    /// Sets cached `Reduce Motion` preference explicitly.
    pub fn set_reduce_motion(&mut self, reduce_motion: bool) {
        self.reduce_motion = reduce_motion;
    }

    /// Refreshes cached `Reduce Motion` preference from macOS `NSWorkspace`.
    pub fn refresh_system_reduce_motion(&mut self) -> bool {
        self.reduce_motion = query_system_reduce_motion();
        self.reduce_motion
    }

    #[must_use]
    pub const fn is_occluded(&self) -> bool {
        matches!(self.occlusion, WindowOcclusionState::Occluded)
    }

    #[must_use]
    pub const fn reduce_motion(&self) -> bool {
        self.reduce_motion
    }

    /// Returns `true` iff decorative continuous animations are permitted right now.
    #[must_use]
    pub const fn animations_enabled(&self) -> bool {
        !self.is_occluded() && !self.reduce_motion
    }

    /// Resolves the effective target refresh rate in Hz (`0` when occluded, idle, or
    /// decorative ambient motion under `Reduce Motion`).
    #[must_use]
    pub const fn effective_target_hz(&self, demand: ActivityDemand) -> u32 {
        if self.is_occluded() {
            return 0;
        }
        match demand {
            ActivityDemand::Idle => 0,
            ActivityDemand::DiscreteDirty => self.display_max_hz,
            ActivityDemand::AmbientAnimation { .. } if self.reduce_motion => 0,
            ActivityDemand::AmbientAnimation { desired_hz }
            | ActivityDemand::InteractiveStream { desired_hz } => {
                if desired_hz < self.display_max_hz {
                    desired_hz
                } else {
                    self.display_max_hz
                }
            }
        }
    }

    /// Evaluates whether a frame should be rendered at monotonic `now_ns`.
    pub fn poll_frame(&mut self, now_ns: u64, demand: ActivityDemand) -> FrameAction {
        if let Some(prev_poll) = self.last_poll_ns {
            if now_ns < prev_poll {
                // Resync phase cleanly if a caller passes a backwards/reset timestamp.
                self.next_tick_ns = None;
                self.last_render_ns = None;
            }
        }
        self.last_poll_ns = Some(now_ns);

        if self.is_occluded() {
            self.skipped_occluded_frames = self.skipped_occluded_frames.saturating_add(1);
            return FrameAction::PausedOccluded;
        }

        let target_hz = self.effective_target_hz(demand);
        let Some(interval_ns) = Self::frame_interval_ns(target_hz) else {
            self.next_tick_ns = None;
            return FrameAction::IdleSleep;
        };

        let is_continuous = matches!(
            demand,
            ActivityDemand::AmbientAnimation { .. } | ActivityDemand::InteractiveStream { .. }
        );
        if is_continuous {
            if let Some(due_ns) = self.next_tick_ns {
                // Clamp against `last_render_ns + interval_ns` so upgrading e.g. 30 Hz -> 120 Hz
                // never stalls waiting for the old slower deadline.
                let effective_due = match self.last_render_ns {
                    Some(last_ns) => due_ns.min(last_ns.saturating_add(interval_ns)),
                    None => due_ns,
                };
                if now_ns < effective_due {
                    return FrameAction::WaitUntil {
                        next_tick_ns: effective_due,
                        target_hz,
                    };
                }
            }
        }

        self.frame_seq = self.frame_seq.saturating_add(1);
        self.last_render_ns = Some(now_ns);

        // On continuous pacing, tie deadline_ns to the next grid tick so late wakes
        // never push the deadline past the next vblank.
        let deadline_ns = if is_continuous {
            let next_tick = self
                .next_tick_ns
                .map(|prev| prev.saturating_add(interval_ns))
                .filter(|&candidate| {
                    candidate > now_ns && candidate <= now_ns.saturating_add(interval_ns)
                })
                .unwrap_or_else(|| now_ns.saturating_add(interval_ns));
            self.next_tick_ns = Some(next_tick);
            next_tick
        } else {
            self.next_tick_ns = None;
            now_ns.saturating_add(interval_ns)
        };
        self.active_frame_deadline_ns = Some(deadline_ns);

        FrameAction::RenderNow {
            frame_seq: self.frame_seq,
            deadline_ns,
            target_hz,
            animations_enabled: self.animations_enabled(),
        }
    }

    /// Records frame completion at monotonic `finish_ns`. Returns `true` when the frame
    /// met its ProMotion deadline (`finish_ns <= deadline_ns`). No-op if no frame is active.
    pub fn finish_frame(&mut self, finish_ns: u64) -> bool {
        let Some(deadline_ns) = self.active_frame_deadline_ns.take() else {
            return true;
        };
        self.presented_frames = self.presented_frames.saturating_add(1);
        if finish_ns > deadline_ns {
            self.missed_deadlines = self.missed_deadlines.saturating_add(1);
            return false;
        }
        true
    }

    /// Pure read-only calculation of the next monotonic wake timestamp in nanoseconds for `demand`
    /// without mutating pacer state. Returns `None` when occluded or completely idle (`0 Hz`).
    #[must_use]
    pub fn next_wake_ns(&self, now_ns: u64, demand: ActivityDemand) -> Option<u64> {
        if self.is_occluded() {
            return None;
        }
        let target_hz = self.effective_target_hz(demand);
        let interval_ns = Self::frame_interval_ns(target_hz)?;
        if matches!(demand, ActivityDemand::DiscreteDirty) {
            return Some(match self.last_render_ns {
                Some(last_ns) => last_ns.saturating_add(interval_ns).max(now_ns),
                None => now_ns,
            });
        }
        if let Some(due_ns) = self.next_tick_ns {
            let effective_due = match self.last_render_ns {
                Some(last_ns) => due_ns.min(last_ns.saturating_add(interval_ns)),
                None => due_ns,
            };
            Some(effective_due)
        } else if let Some(last_ns) = self.last_render_ns {
            Some(last_ns.saturating_add(interval_ns))
        } else {
            Some(now_ns)
        }
    }

    /// Computes the next one-shot run-loop timer delay for the live window host.
    ///
    /// - Returns `None` (`0 Hz`) when the window is occluded.
    /// - Schedules exactly to `next_wake_ns` for active animations / dirty coalescing, falling back
    ///   to `1 Hz` (`IDLE_POLL_INTERVAL_NS`) when visible and completely idle.
    /// - Clamps to `<= 60 Hz` during active PTY / input bursts, pending debounced resizes, or
    ///   pending double-tap chord timeouts.
    #[must_use]
    pub fn next_timer_delay(
        &self,
        now_ns: u64,
        post_demand: ActivityDemand,
        pty_burst_active: bool,
        pending_resize_ms: Option<u64>,
        has_pending_chords: bool,
    ) -> Option<Duration> {
        if self.is_occluded() {
            return None;
        }
        let mut delay_ns = match self.next_wake_ns(now_ns, post_demand) {
            Some(wake_ns) => wake_ns.saturating_sub(now_ns),
            None => IDLE_POLL_INTERVAL_NS,
        };
        if pty_burst_active {
            let burst_hz = self.display_max_hz.clamp(1, PTY_BURST_POLL_MAX_HZ);
            let burst_interval_ns = NS_PER_SEC / u64::from(burst_hz);
            delay_ns = delay_ns.min(burst_interval_ns);
        }
        if let Some(resize_ms) = pending_resize_ms {
            delay_ns = delay_ns.min(resize_ms.saturating_mul(1_000_000));
        }
        if has_pending_chords {
            delay_ns = delay_ns.min(50_000_000);
        }
        Some(Duration::from_nanos(delay_ns))
    }

    #[must_use]
    pub const fn metrics(&self) -> FramePacingMetrics {
        FramePacingMetrics {
            presented_frames: self.presented_frames,
            skipped_occluded_frames: self.skipped_occluded_frames,
            missed_deadlines: self.missed_deadlines,
        }
    }
}

/// Resolves per-tick render cadence for the live window loop (`OwO-Workshop/owo-core-v2#103`, `#307`).
///
/// - Minigames and active high-rate motion (`fast_motion`) target full `display_hz` (60–120 Hz
///   ProMotion) on the Metal GPU renderer.
/// - Discrete state changes (`dirty`) render immediately (`DiscreteDirty`) when visible.
/// - Idle Fun mode without `Reduce Motion` is capped to actual sprite/pip cadence (`8 Hz` active
///   ambient, `2 Hz` snoozing, `0 Hz` inactive).
/// - Blinking status pips without `Reduce Motion` wake at `2 Hz`.
/// - Boring mode and `Reduce Motion` remain strictly event-driven (`DiscreteDirty` or `0 Hz` `Idle`).
#[must_use]
pub const fn compute_frame_demand(
    display_mode: crate::DisplayMode,
    display_hz: u32,
    reduce_motion: bool,
    high_rate_motion: bool,
    fun_ambient: FunAmbientState,
    has_blinking_pip: bool,
    dirty: bool,
) -> ActivityDemand {
    let clamped_hz = if display_hz < STANDARD_REFRESH_HZ {
        STANDARD_REFRESH_HZ
    } else if display_hz > PROMOTION_MAX_HZ {
        PROMOTION_MAX_HZ
    } else {
        display_hz
    };
    if high_rate_motion {
        ActivityDemand::InteractiveStream {
            desired_hz: clamped_hz,
        }
    } else if dirty {
        ActivityDemand::DiscreteDirty
    } else if matches!(display_mode, crate::DisplayMode::Fun) && !reduce_motion {
        match fun_ambient {
            FunAmbientState::Active => ActivityDemand::AmbientAnimation {
                desired_hz: FUN_AMBIENT_ACTIVE_HZ,
            },
            FunAmbientState::Snoozing => ActivityDemand::AmbientAnimation {
                desired_hz: FUN_AMBIENT_SNOOZING_HZ,
            },
            FunAmbientState::Inactive => {
                if has_blinking_pip {
                    ActivityDemand::InteractiveStream {
                        desired_hz: BLINKING_PIP_HZ,
                    }
                } else {
                    ActivityDemand::Idle
                }
            }
        }
    } else if !reduce_motion && has_blinking_pip {
        ActivityDemand::InteractiveStream {
            desired_hz: BLINKING_PIP_HZ,
        }
    } else {
        ActivityDemand::Idle
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DisplayMode;

    #[test]
    fn frame_interval_handles_zero_and_standard_rates() {
        assert_eq!(FramePacer::frame_interval_ns(0), None);
        assert_eq!(FramePacer::frame_interval_ns(60), Some(16_666_666));
        assert_eq!(FramePacer::frame_interval_ns(120), Some(8_333_333));
        assert_eq!(
            FramePacer::frame_interval_ns(FUN_AMBIENT_ACTIVE_HZ),
            Some(125_000_000)
        );
        assert_eq!(
            FramePacer::frame_interval_ns(FUN_AMBIENT_SNOOZING_HZ),
            Some(500_000_000)
        );
    }

    #[test]
    fn compute_frame_demand_caps_fun_idle_and_reserves_promotion_for_motion_and_minigames() {
        // Fun ambient at rest caps to 8 Hz (active), 2 Hz (snoozing), and 0 Hz (inactive).
        let fun_active = compute_frame_demand(
            DisplayMode::Fun,
            120,
            false,
            false,
            FunAmbientState::Active,
            false,
            false,
        );
        assert_eq!(
            fun_active,
            ActivityDemand::AmbientAnimation {
                desired_hz: FUN_AMBIENT_ACTIVE_HZ
            }
        );
        let fun_snoozing = compute_frame_demand(
            DisplayMode::Fun,
            120,
            false,
            false,
            FunAmbientState::Snoozing,
            false,
            false,
        );
        assert_eq!(
            fun_snoozing,
            ActivityDemand::AmbientAnimation {
                desired_hz: FUN_AMBIENT_SNOOZING_HZ
            }
        );
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Fun,
                120,
                false,
                false,
                FunAmbientState::Inactive,
                false,
                false,
            ),
            ActivityDemand::Idle
        );
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Fun,
                120,
                false,
                false,
                FunAmbientState::Inactive,
                true,
                false,
            ),
            ActivityDemand::InteractiveStream {
                desired_hz: BLINKING_PIP_HZ
            }
        );

        // Dirty discrete updates take precedence over slow ambient/pip cadence for instant wake.
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Fun,
                120,
                false,
                false,
                FunAmbientState::Active,
                true,
                true,
            ),
            ActivityDemand::DiscreteDirty
        );
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Boring,
                120,
                false,
                false,
                FunAmbientState::Inactive,
                true,
                true,
            ),
            ActivityDemand::DiscreteDirty
        );

        // Fast motion and minigames still scale up to full display refresh (60-120 Hz ProMotion).
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Fun,
                120,
                false,
                true,
                FunAmbientState::Active,
                false,
                false,
            ),
            ActivityDemand::InteractiveStream { desired_hz: 120 }
        );
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Fun,
                120,
                false,
                true,
                FunAmbientState::Snoozing,
                false,
                false,
            ),
            ActivityDemand::InteractiveStream { desired_hz: 120 }
        );
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Fun,
                60,
                false,
                true,
                FunAmbientState::Active,
                false,
                false,
            ),
            ActivityDemand::InteractiveStream { desired_hz: 60 }
        );

        // Boring mode and Reduce Motion stay strictly event-driven.
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Boring,
                120,
                false,
                false,
                FunAmbientState::Inactive,
                false,
                false,
            ),
            ActivityDemand::Idle
        );
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Boring,
                120,
                false,
                false,
                FunAmbientState::Inactive,
                false,
                true,
            ),
            ActivityDemand::DiscreteDirty
        );
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Boring,
                120,
                false,
                false,
                FunAmbientState::Inactive,
                true,
                false,
            ),
            ActivityDemand::InteractiveStream { desired_hz: 2 }
        );
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Fun,
                120,
                true,
                false,
                FunAmbientState::Active,
                true,
                false,
            ),
            ActivityDemand::Idle
        );
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Fun,
                120,
                true,
                false,
                FunAmbientState::Active,
                false,
                true,
            ),
            ActivityDemand::DiscreteDirty
        );
    }

    #[test]
    fn demand_driven_one_shot_pacing_enforces_occluded_0hz_fun_8hz_snooze_2hz_and_instant_dirty_wake()
    -> Result<(), &'static str> {
        // 1. Fun active idle over 1 simulated second must render <= 8 frames (125 ms cadence).
        let mut pacer = FramePacer::new(120, false);
        let fun_active = compute_frame_demand(
            DisplayMode::Fun,
            120,
            false,
            false,
            FunAmbientState::Active,
            false,
            false,
        );
        let mut now_ns = 0u64;
        let mut renders = 0u64;
        while now_ns < NS_PER_SEC {
            if matches!(
                pacer.poll_frame(now_ns, fun_active),
                FrameAction::RenderNow { target_hz: 8, .. }
            ) {
                renders += 1;
                assert!(pacer.finish_frame(now_ns + 1_000_000));
            }
            let delay = pacer
                .next_timer_delay(now_ns + 1_000_000, fun_active, false, None, false)
                .ok_or("visible Fun active must schedule next wake")?;
            assert!(
                delay >= Duration::from_millis(120) && delay <= Duration::from_millis(125),
                "expected ~124ms one-shot delay for 8 Hz Fun active, got {delay:?}"
            );
            now_ns = now_ns + 1_000_000 + u64::try_from(delay.as_nanos()).unwrap_or(0);
        }
        assert_eq!(renders, 8, "1 second of 8 Hz Fun active must render 8 frames");
        assert_eq!(pacer.metrics().presented_frames, 8);

        // 2. Fun snoozing idle over 1 simulated second must render <= 2 frames (500 ms cadence).
        let mut snooze_pacer = FramePacer::new(120, false);
        let fun_snooze = compute_frame_demand(
            DisplayMode::Fun,
            120,
            false,
            false,
            FunAmbientState::Snoozing,
            false,
            false,
        );
        let mut snooze_ns = 0u64;
        let mut snooze_renders = 0u64;
        while snooze_ns < NS_PER_SEC {
            if matches!(
                snooze_pacer.poll_frame(snooze_ns, fun_snooze),
                FrameAction::RenderNow { target_hz: 2, .. }
            ) {
                snooze_renders += 1;
                assert!(snooze_pacer.finish_frame(snooze_ns + 500_000));
            }
            let delay = snooze_pacer
                .next_timer_delay(snooze_ns + 500_000, fun_snooze, false, None, false)
                .ok_or("visible Fun snooze must schedule next wake")?;
            assert!(
                delay >= Duration::from_millis(495) && delay <= Duration::from_millis(500),
                "expected ~500ms one-shot delay for 2 Hz snoozing, got {delay:?}"
            );
            snooze_ns = snooze_ns + 500_000 + u64::try_from(delay.as_nanos()).unwrap_or(0);
        }
        assert_eq!(
            snooze_renders, 2,
            "1 second of 2 Hz snoozing must render 2 frames"
        );

        // 3. Boring idle schedules 1 Hz slow poll, renders 0 frames, and wakes immediately on dirty.
        let mut idle_pacer = FramePacer::new(120, false);
        assert_eq!(
            idle_pacer.poll_frame(1_000_000, ActivityDemand::Idle),
            FrameAction::IdleSleep
        );
        assert_eq!(
            idle_pacer.next_timer_delay(1_000_000, ActivityDemand::Idle, false, None, false),
            Some(Duration::from_secs(1)),
            "completely idle visible window must drop to 1 Hz slow poll"
        );
        assert_eq!(
            idle_pacer.next_timer_delay(
                50_000_000,
                ActivityDemand::DiscreteDirty,
                false,
                None,
                false
            ),
            Some(Duration::ZERO),
            "dirty input at rest must wake immediately (0ms delay)"
        );
        assert!(matches!(
            idle_pacer.poll_frame(50_000_000, ActivityDemand::DiscreteDirty),
            FrameAction::RenderNow { .. }
        ));
        assert!(idle_pacer.finish_frame(50_500_000));
        // Rapid dirty burst 1 ms later coalesces to next 120 Hz vblank (~7.3 ms) instead of double-rendering.
        let coalesce = idle_pacer
            .next_timer_delay(
                51_000_000,
                ActivityDemand::DiscreteDirty,
                false,
                None,
                false,
            )
            .ok_or("visible dirty burst must schedule coalesced wake")?;
        assert!(
            coalesce >= Duration::from_millis(7) && coalesce <= Duration::from_millis(8),
            "rapid dirty burst must coalesce to 120 Hz vblank, got {coalesce:?}"
        );

        // 4. Occluded window schedules None (0 Hz) and renders 0 frames even under fast_motion / burst.
        idle_pacer.set_occluded(true);
        assert_eq!(
            idle_pacer.poll_frame(
                100_000_000,
                ActivityDemand::InteractiveStream { desired_hz: 120 }
            ),
            FrameAction::PausedOccluded
        );
        assert_eq!(
            idle_pacer.next_timer_delay(
                100_000_000,
                ActivityDemand::InteractiveStream { desired_hz: 120 },
                true,
                Some(50),
                true,
            ),
            None,
            "occluded window must schedule zero timers (0 Hz)"
        );
        Ok(())
    }

    #[test]
    fn coalesced_click_burst_renders_once_and_records_pacer_metrics() -> Result<(), &'static str> {
        let mut pacer = FramePacer::new_promotion();
        // Simulate PointerDown + PointerClick arriving in the same run-loop turn while idle:
        // both request a DiscreteDirty wake at t = 100ms, yielding identical 0ms delay so
        // only one timer fires and only one frame renders.
        let t_click_ns = 100_000_000;
        let wake_down = pacer
            .next_timer_delay(t_click_ns, ActivityDemand::DiscreteDirty, true, None, false)
            .ok_or("PointerDown must schedule immediate wake")?;
        let wake_click = pacer
            .next_timer_delay(t_click_ns, ActivityDemand::DiscreteDirty, true, None, false)
            .ok_or("PointerClick must coalesce onto the same wake")?;
        assert_eq!(wake_down, Duration::ZERO);
        assert_eq!(wake_click, Duration::ZERO);

        // Single timer tick always polls the pacer (no `dirty || ...` short-circuit) and calls finish_frame.
        let action = pacer.poll_frame(t_click_ns, ActivityDemand::DiscreteDirty);
        assert!(matches!(
            action,
            FrameAction::RenderNow {
                frame_seq: 1,
                target_hz: 120,
                ..
            }
        ));
        assert!(pacer.finish_frame(t_click_ns + 1_000_000));
        assert_eq!(pacer.metrics().presented_frames, 1);
        assert_eq!(pacer.metrics().missed_deadlines, 0);

        // Next idle poll during post-click PTY burst sees dirty=false -> IdleSleep (no second GPU render).
        assert_eq!(
            pacer.poll_frame(t_click_ns + 17_000_000, ActivityDemand::Idle),
            FrameAction::IdleSleep
        );
        assert_eq!(pacer.metrics().presented_frames, 1);

        // A slow dirty frame that exceeds its 8.33ms deadline accurately increments missed_deadlines.
        let t_slow_ns = 200_000_000;
        assert!(matches!(
            pacer.poll_frame(t_slow_ns, ActivityDemand::DiscreteDirty),
            FrameAction::RenderNow { frame_seq: 2, .. }
        ));
        assert!(!pacer.finish_frame(t_slow_ns + 12_000_000));
        assert_eq!(pacer.metrics().presented_frames, 2);
        assert_eq!(pacer.metrics().missed_deadlines, 1);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_reduce_motion_query_does_not_panic() {
        let mut pacer = FramePacer::new_promotion();
        let _ = pacer.refresh_system_reduce_motion();
    }
}
