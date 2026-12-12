//! Window occlusion (`0 fps` pause), Apple ProMotion deadline pacing (`120 Hz` / `60 Hz` /
//! variable refresh), and macOS `Reduce Motion` accessibility support for `owo-mux`
//! (`OwO-Workshop/owo-core-v2#11`, `CHARTER.md` §§6, 10.6).

/// Nanoseconds per second for drift-free integer frame pacing arithmetic.
pub const NS_PER_SEC: u64 = 1_000_000_000;

/// Apple Silicon ProMotion peak refresh rate in Hz.
pub const PROMOTION_MAX_HZ: u32 = 120;

/// Standard non-ProMotion macOS display refresh rate in Hz.
pub const STANDARD_REFRESH_HZ: u32 = 60;

/// Lower interactive streaming cadence bound (`30 Hz`).
pub const INTERACTIVE_MIN_HZ: u32 = 30;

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

/// Injectable source for macOS `Reduce Motion` accessibility preference.
pub trait MotionPreferenceSource: Send {
    fn should_reduce_motion(&self) -> bool;
}

/// Deterministic [`MotionPreferenceSource`] for tests and headless runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedMotionPreference {
    reduce_motion: bool,
}

impl FixedMotionPreference {
    #[must_use]
    pub const fn new(reduce_motion: bool) -> Self {
        Self { reduce_motion }
    }
}

impl MotionPreferenceSource for FixedMotionPreference {
    fn should_reduce_motion(&self) -> bool {
        self.reduce_motion
    }
}

/// Live macOS `NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion` query.
#[cfg(target_os = "macos")]
#[derive(Debug, Default, Clone, Copy)]
pub struct MacOsMotionPreference;

#[cfg(target_os = "macos")]
impl MotionPreferenceSource for MacOsMotionPreference {
    fn should_reduce_motion(&self) -> bool {
        macos_reduce_motion::query_accessibility_reduce_motion()
    }
}

#[cfg(target_os = "macos")]
mod macos_reduce_motion {
    use std::ffi::{CStr, c_char, c_void};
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

    pub fn query_accessibility_reduce_motion() -> bool {
        // SAFETY: Balanced autorelease pool push/pop on the calling thread.
        let pool = unsafe { objc_autoreleasePoolPush() };
        let result = query_inner();
        if let Some(token) = pool {
            // SAFETY: `token` came from `objc_autoreleasePoolPush` above.
            unsafe { objc_autoreleasePoolPop(token) };
        }
        result
    }

    fn query_inner() -> bool {
        let cls_name: &CStr = c"NSWorkspace";
        let sel_shared_name: &CStr = c"sharedWorkspace";
        let sel_reduce_name: &CStr = c"accessibilityDisplayShouldReduceMotion";

        // SAFETY: Valid NUL-terminated C strings passed to ObjC runtime lookup functions.
        let Some(cls) = (unsafe { objc_getClass(cls_name.as_ptr()) }) else {
            return false;
        };
        let Some(sel_shared) = (unsafe { sel_registerName(sel_shared_name.as_ptr()) }) else {
            return false;
        };
        let Some(sel_reduce) = (unsafe { sel_registerName(sel_reduce_name.as_ptr()) }) else {
            return false;
        };

        // SAFETY: `objc_msgSend` cast to exact non-variadic arm64 C ABI signatures for
        // `+[NSWorkspace sharedWorkspace]` and `-[NSWorkspace accessibilityDisplayShouldReduceMotion]`.
        unsafe {
            let msg_obj: unsafe extern "C" fn(
                NonNull<c_void>,
                NonNull<c_void>,
            ) -> Option<NonNull<c_void>> = std::mem::transmute(objc_msgSend as *const c_void);
            let Some(workspace) = msg_obj(cls, sel_shared) else {
                return false;
            };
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

/// Counters and state reported by [`FramePacer::metrics`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramePacingMetrics {
    pub presented_frames: u64,
    pub skipped_occluded_frames: u64,
    pub missed_deadlines: u64,
    pub last_frame_duration_ns: u64,
    pub last_target_hz: u32,
    pub occluded: bool,
    pub reduce_motion: bool,
}

/// Drift-free integer-nanosecond frame pacer honoring `NSWindow` occlusion (`0 fps`),
/// ProMotion display deadlines, and macOS `Reduce Motion`.
pub struct FramePacer {
    display_max_hz: u32,
    occlusion: WindowOcclusionState,
    motion_source: Box<dyn MotionPreferenceSource>,
    reduce_motion_override: Option<bool>,
    next_tick_ns: Option<u64>,
    active_frame_start_ns: Option<u64>,
    active_frame_deadline_ns: Option<u64>,
    frame_seq: u64,
    presented_frames: u64,
    skipped_occluded_frames: u64,
    missed_deadlines: u64,
    last_frame_duration_ns: u64,
    last_target_hz: u32,
}

impl FramePacer {
    /// Constructs a ProMotion (`120 Hz`) pacer wired to macOS `NSWorkspace` `Reduce Motion`
    /// on Darwin (or `FixedMotionPreference(false)` elsewhere).
    #[must_use]
    pub fn new_promotion() -> Self {
        #[cfg(target_os = "macos")]
        let source: Box<dyn MotionPreferenceSource> = Box::new(MacOsMotionPreference);
        #[cfg(not(target_os = "macos"))]
        let source: Box<dyn MotionPreferenceSource> = Box::new(FixedMotionPreference::new(false));
        Self::with_motion_source(PROMOTION_MAX_HZ, source)
    }

    /// Constructs a [`FramePacer`] with an explicit display max refresh rate and motion source.
    #[must_use]
    pub fn with_motion_source(
        display_max_hz: u32,
        motion_source: Box<dyn MotionPreferenceSource>,
    ) -> Self {
        Self {
            display_max_hz: display_max_hz.clamp(1, 240),
            occlusion: WindowOcclusionState::Visible,
            motion_source,
            reduce_motion_override: None,
            next_tick_ns: None,
            active_frame_start_ns: None,
            active_frame_deadline_ns: None,
            frame_seq: 0,
            presented_frames: 0,
            skipped_occluded_frames: 0,
            missed_deadlines: 0,
            last_frame_duration_ns: 0,
            last_target_hz: 0,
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
            if occluded {
                self.active_frame_start_ns = None;
                self.active_frame_deadline_ns = None;
                self.last_target_hz = 0;
            }
        }
    }

    /// Applies raw `-[NSWindow occlusionState]` flags (`NSWindowOcclusionStateVisible = 1 << 1`).
    pub fn apply_nswindow_occlusion_bits(&mut self, raw_bits: usize) {
        let state = WindowOcclusionState::from_nswindow_occlusion_state(raw_bits);
        self.set_occluded(state == WindowOcclusionState::Occluded);
    }

    /// Updates the display's hardware peak refresh rate (e.g. `120 Hz` ProMotion vs `60 Hz`).
    pub fn set_display_max_hz(&mut self, max_hz: u32) {
        self.display_max_hz = max_hz.clamp(1, 240);
    }

    /// Overrides the OS `Reduce Motion` flag (`None` delegates back to `MotionPreferenceSource`).
    pub fn set_reduce_motion_override(&mut self, override_val: Option<bool>) {
        self.reduce_motion_override = override_val;
    }

    #[must_use]
    pub const fn is_occluded(&self) -> bool {
        matches!(self.occlusion, WindowOcclusionState::Occluded)
    }

    #[must_use]
    pub fn reduce_motion(&self) -> bool {
        self.reduce_motion_override
            .unwrap_or_else(|| self.motion_source.should_reduce_motion())
    }

    /// Returns `true` iff decorative continuous animations are permitted right now.
    #[must_use]
    pub fn animations_enabled(&self) -> bool {
        !self.is_occluded() && !self.reduce_motion()
    }

    /// Resolves the effective target refresh rate in Hz (`0` when occluded, idle, or
    /// decorative ambient motion under `Reduce Motion`).
    #[must_use]
    pub fn effective_target_hz(&self, demand: ActivityDemand) -> u32 {
        if self.is_occluded() {
            return 0;
        }
        match demand {
            ActivityDemand::Idle => 0,
            ActivityDemand::DiscreteDirty => self.display_max_hz,
            ActivityDemand::AmbientAnimation { desired_hz } => {
                if self.reduce_motion() || desired_hz == 0 {
                    0
                } else {
                    desired_hz.min(self.display_max_hz)
                }
            }
            ActivityDemand::InteractiveStream { desired_hz } => {
                if desired_hz == 0 {
                    0
                } else {
                    desired_hz.min(self.display_max_hz)
                }
            }
        }
    }

    /// Evaluates whether a frame should be rendered at monotonic `now_ns`.
    pub fn poll_frame(&mut self, now_ns: u64, demand: ActivityDemand) -> FrameAction {
        if self.is_occluded() {
            self.skipped_occluded_frames = self.skipped_occluded_frames.saturating_add(1);
            self.last_target_hz = 0;
            return FrameAction::PausedOccluded;
        }

        let target_hz = self.effective_target_hz(demand);
        let Some(interval_ns) = Self::frame_interval_ns(target_hz) else {
            self.next_tick_ns = None;
            self.last_target_hz = 0;
            return FrameAction::IdleSleep;
        };

        let is_continuous = matches!(
            demand,
            ActivityDemand::AmbientAnimation { .. } | ActivityDemand::InteractiveStream { .. }
        );
        if is_continuous {
            if let Some(due_ns) = self.next_tick_ns {
                if now_ns < due_ns {
                    self.last_target_hz = target_hz;
                    return FrameAction::WaitUntil {
                        next_tick_ns: due_ns,
                        target_hz,
                    };
                }
            }
        }

        self.frame_seq = self.frame_seq.saturating_add(1);
        let deadline_ns = now_ns.saturating_add(interval_ns);
        self.active_frame_start_ns = Some(now_ns);
        self.active_frame_deadline_ns = Some(deadline_ns);
        self.last_target_hz = target_hz;

        if is_continuous {
            // Advance on the exact phase grid when on time; resync cleanly on wake/overrun.
            let next_on_grid = self
                .next_tick_ns
                .map(|prev| prev.saturating_add(interval_ns))
                .filter(|&candidate| candidate > now_ns);
            self.next_tick_ns = Some(next_on_grid.unwrap_or(deadline_ns));
        } else {
            self.next_tick_ns = None;
        }

        FrameAction::RenderNow {
            frame_seq: self.frame_seq,
            deadline_ns,
            target_hz,
            animations_enabled: self.animations_enabled(),
        }
    }

    /// Records frame completion at monotonic `finish_ns`. Returns `true` when the frame
    /// met its ProMotion deadline (`finish_ns <= deadline_ns`).
    pub fn finish_frame(&mut self, finish_ns: u64) -> bool {
        let start = self.active_frame_start_ns.take();
        let deadline = self.active_frame_deadline_ns.take();
        if let Some(start_ns) = start {
            self.last_frame_duration_ns = finish_ns.saturating_sub(start_ns);
        }
        self.presented_frames = self.presented_frames.saturating_add(1);
        if let Some(deadline_ns) = deadline {
            if finish_ns > deadline_ns {
                self.missed_deadlines = self.missed_deadlines.saturating_add(1);
                return false;
            }
        }
        true
    }

    #[must_use]
    pub fn metrics(&self) -> FramePacingMetrics {
        FramePacingMetrics {
            presented_frames: self.presented_frames,
            skipped_occluded_frames: self.skipped_occluded_frames,
            missed_deadlines: self.missed_deadlines,
            last_frame_duration_ns: self.last_frame_duration_ns,
            last_target_hz: self.last_target_hz,
            occluded: self.is_occluded(),
            reduce_motion: self.reduce_motion(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_interval_handles_zero_and_standard_rates() {
        assert_eq!(FramePacer::frame_interval_ns(0), None);
        assert_eq!(FramePacer::frame_interval_ns(60), Some(16_666_666));
        assert_eq!(FramePacer::frame_interval_ns(120), Some(8_333_333));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_reduce_motion_query_does_not_panic() {
        let pacer = FramePacer::new_promotion();
        let _ = pacer.reduce_motion();
    }
}
