//! Window occlusion (`0 fps` pause), Apple ProMotion deadline pacing (`120 Hz` / `60 Hz` /
//! variable refresh), and macOS `Reduce Motion` accessibility support for `owo-mux`
//! (`OwO-Workshop/owo-core-v2#11`, `CHARTER.md` §§6, 10.6).

use crate::TARGET_REFRESH_HZ;

/// Nanoseconds per second for drift-free integer frame pacing arithmetic.
pub const NS_PER_SEC: u64 = 1_000_000_000;

/// Apple Silicon ProMotion peak refresh rate in Hz (aliases [`TARGET_REFRESH_HZ`]).
pub const PROMOTION_MAX_HZ: u32 = TARGET_REFRESH_HZ;

/// Standard non-ProMotion macOS display refresh rate in Hz.
pub const STANDARD_REFRESH_HZ: u32 = 60;

/// Default cap for decorative animation frames (`mux.animation_fps`, `owo-core#307`).
pub const DEFAULT_ANIMATION_FPS: u32 = 30;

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

    #[must_use]
    pub const fn metrics(&self) -> FramePacingMetrics {
        FramePacingMetrics {
            presented_frames: self.presented_frames,
            skipped_occluded_frames: self.skipped_occluded_frames,
            missed_deadlines: self.missed_deadlines,
        }
    }
}

/// Resolves per-tick render cadence for the live window loop (`OwO-Workshop/owo-core-v2#103`).
///
/// - Minigames target full `display_hz` (60–120 Hz ProMotion) on the Metal GPU renderer.
/// - Fast animations and visible Fun mode without `Reduce Motion` target `animation_max_hz`
///   (`mux.animation_fps`, default [`DEFAULT_ANIMATION_FPS`]), never above `display_hz`.
/// - Blinking status pips without `Reduce Motion` wake at `2 Hz`.
/// - Boring mode and `Reduce Motion` remain strictly event-driven (`DiscreteDirty` or `0 FPS` `Idle`).
#[must_use]
pub const fn compute_frame_demand(
    display_mode: crate::DisplayMode,
    display_hz: u32,
    reduce_motion: bool,
    minigame_active: bool,
    fast_motion: bool,
    has_blinking_pip: bool,
    dirty: bool,
    animation_max_hz: u32,
) -> ActivityDemand {
    let clamped_hz = if display_hz < STANDARD_REFRESH_HZ {
        STANDARD_REFRESH_HZ
    } else if display_hz > PROMOTION_MAX_HZ {
        PROMOTION_MAX_HZ
    } else {
        display_hz
    };
    let animation_hz = if animation_max_hz < clamped_hz {
        animation_max_hz
    } else {
        clamped_hz
    };
    if minigame_active {
        ActivityDemand::InteractiveStream {
            desired_hz: clamped_hz,
        }
    } else if fast_motion {
        ActivityDemand::InteractiveStream {
            desired_hz: animation_hz,
        }
    } else if matches!(display_mode, crate::DisplayMode::Fun) && !reduce_motion {
        ActivityDemand::AmbientAnimation {
            desired_hz: animation_hz,
        }
    } else if !reduce_motion && has_blinking_pip {
        ActivityDemand::InteractiveStream { desired_hz: 2 }
    } else if dirty {
        ActivityDemand::DiscreteDirty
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
    }

    #[test]
    fn compute_frame_demand_keeps_fun_ambient_smooth_and_preserves_boring_and_occlusion_idle() {
        // Fun ambient without Reduce Motion scales up to full display refresh (60 Hz or 120 Hz ProMotion).
        let fun_ambient_60 =
            compute_frame_demand(DisplayMode::Fun, 60, false, false, false, false, false, u32::MAX);
        assert_eq!(
            fun_ambient_60,
            ActivityDemand::AmbientAnimation { desired_hz: 60 }
        );
        let fun_ambient_120 =
            compute_frame_demand(DisplayMode::Fun, 120, false, false, false, false, false, u32::MAX);
        assert_eq!(
            fun_ambient_120,
            ActivityDemand::AmbientAnimation { desired_hz: 120 }
        );

        // Fast motion and minigames scale up to display refresh (60 Hz or 120 Hz ProMotion).
        assert_eq!(
            compute_frame_demand(DisplayMode::Fun, 120, false, false, true, false, false, u32::MAX),
            ActivityDemand::InteractiveStream { desired_hz: 120 }
        );
        assert_eq!(
            compute_frame_demand(DisplayMode::Fun, 120, false, true, false, false, false, u32::MAX),
            ActivityDemand::InteractiveStream { desired_hz: 120 }
        );
        assert_eq!(
            compute_frame_demand(DisplayMode::Fun, 60, false, false, true, false, false, u32::MAX),
            ActivityDemand::InteractiveStream { desired_hz: 60 }
        );

        // Boring mode and Reduce Motion stay event-driven (Idle when clean, DiscreteDirty when dirty).
        assert_eq!(
            compute_frame_demand(DisplayMode::Boring, 120, false, false, false, false, false, u32::MAX),
            ActivityDemand::Idle
        );
        assert_eq!(
            compute_frame_demand(DisplayMode::Boring, 120, false, false, false, false, true, u32::MAX),
            ActivityDemand::DiscreteDirty
        );
        assert_eq!(
            compute_frame_demand(DisplayMode::Boring, 120, false, false, false, true, false, u32::MAX),
            ActivityDemand::InteractiveStream { desired_hz: 2 }
        );
        assert_eq!(
            compute_frame_demand(DisplayMode::Fun, 120, true, false, false, true, false, u32::MAX),
            ActivityDemand::Idle
        );
        assert_eq!(
            compute_frame_demand(DisplayMode::Fun, 120, true, false, false, false, true, u32::MAX),
            ActivityDemand::DiscreteDirty
        );

        // End-to-end with FramePacer: ProMotion 120 Hz active for Fun ambient, 0 FPS occluded.
        let mut pacer = FramePacer::new(120, false);
        assert_eq!(pacer.display_max_hz(), 120);
        assert!(matches!(
            pacer.poll_frame(1_000_000, fun_ambient_120),
            FrameAction::RenderNow { target_hz: 120, .. }
        ));
        pacer.set_display_max_hz(60);
        assert_eq!(pacer.display_max_hz(), 60);
        assert_eq!(
            pacer.effective_target_hz(ActivityDemand::InteractiveStream { desired_hz: 120 }),
            60
        );
        pacer.set_occluded(true);
        assert_eq!(
            pacer.poll_frame(
                50_000_000,
                ActivityDemand::InteractiveStream { desired_hz: 120 }
            ),
            FrameAction::PausedOccluded
        );
    }

    /// `owo-core#307`: decorative animation renders at the `mux.animation_fps` cap, not 120 Hz.
    #[test]
    fn animation_cap_limits_ambient_and_fast_motion_but_not_minigames() {
        let cap = DEFAULT_ANIMATION_FPS;
        let demand = |fast, minigame| {
            compute_frame_demand(DisplayMode::Fun, 120, false, minigame, fast, false, false, cap)
        };
        assert_eq!(demand(false, false), ActivityDemand::AmbientAnimation { desired_hz: 30 });
        assert_eq!(demand(true, false), ActivityDemand::InteractiveStream { desired_hz: 30 });
        assert_eq!(demand(false, true), ActivityDemand::InteractiveStream { desired_hz: 120 });
        // A cap above the display rate never exceeds the display.
        assert_eq!(
            compute_frame_demand(DisplayMode::Fun, 60, false, false, false, false, false, 120),
            ActivityDemand::AmbientAnimation { desired_hz: 60 }
        );

        // One simulated second of 120 Hz timer ticks presents exactly `cap` frames.
        let mut pacer = FramePacer::new(120, false);
        let tick_ns = NS_PER_SEC / 120;
        let rendered = (0..120u64)
            .filter(|i| {
                matches!(
                    pacer.poll_frame(i * tick_ns, demand(false, false)),
                    FrameAction::RenderNow { .. }
                )
            })
            .count();
        assert!((28..=30).contains(&rendered), "rendered {rendered} frames");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_reduce_motion_query_does_not_panic() {
        let mut pacer = FramePacer::new_promotion();
        let _ = pacer.refresh_system_reduce_motion();
    }
}
