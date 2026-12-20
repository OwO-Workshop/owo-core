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

/// Calm Screensaver Buddy window-roaming cadence in Hz (`50 ms/frame`, 15–20 FPS budget; `#404`).
pub const SCREENSAVER_ROAM_HZ: u32 = 20;

/// Brief Screensaver biome poof / ledge-hop burst cadence in Hz (`~300ms` transitions; `#404`).
pub const SCREENSAVER_BURST_HZ: u32 = STANDARD_REFRESH_HZ;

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
    /// Screensaver Buddy calm window roaming (`20 Hz`, within 15–20 FPS low-power budget).
    ScreensaverRoam,
    /// Screensaver `~300ms` biome poof or ledge-hop burst (`60 Hz`).
    ScreensaverBurst,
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

    /// Selects the active presentation driver for the live macOS window host (`#350`).
    ///
    /// - Returns [`PresentDriver::Parked`] when occluded (`0 fps`) or completely idle with `kqueue`
    ///   PTY FD wakeup armed (`0.0%` idle CPU, `CVDisplayLink` stopped, zero timers).
    /// - Returns [`PresentDriver::DisplayLink`] for vblank-locked high-rate presentation (dirty
    ///   commits, active PTY bursts, live resize drags, minigames, and >8 Hz motion).
    /// - Returns [`PresentDriver::OneShotTimer`] for low-rate periodic wakes (Fun 8 Hz / 2 Hz
    ///   ambient, 2 Hz blinking pips, resize debounce, chord timeouts, or detached 1 Hz fallback).
    #[must_use]
    pub fn select_present_driver(
        &self,
        now_ns: u64,
        post_demand: ActivityDemand,
        ctx: PresentWakeContext,
    ) -> PresentDriver {
        if self.is_occluded() {
            return PresentDriver::Parked;
        }
        let needs_display_link = ctx.live_resizing
            || ctx.pty_burst_active
            || matches!(post_demand, ActivityDemand::DiscreteDirty)
            || matches!(
                post_demand,
                ActivityDemand::InteractiveStream { desired_hz }
                    if desired_hz > FUN_AMBIENT_ACTIVE_HZ
            )
            || matches!(
                post_demand,
                ActivityDemand::AmbientAnimation { desired_hz }
                    if desired_hz >= STANDARD_REFRESH_HZ && !self.reduce_motion
            );
        if needs_display_link {
            return PresentDriver::DisplayLink;
        }
        if ctx.pty_fd_wakeup_armed
            && ctx.pending_resize_ms.is_none()
            && !ctx.has_pending_chords
            && self.next_wake_ns(now_ns, post_demand).is_none()
        {
            return PresentDriver::Parked;
        }
        match self.next_timer_delay(
            now_ns,
            post_demand,
            false,
            ctx.pending_resize_ms,
            ctx.has_pending_chords,
        ) {
            Some(delay) => PresentDriver::OneShotTimer(delay),
            None => PresentDriver::Parked,
        }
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

/// Host wake conditions evaluated by [`FramePacer::select_present_driver`] (`#350`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PresentWakeContext {
    pub pty_burst_active: bool,
    pub pending_resize_ms: Option<u64>,
    pub has_pending_chords: bool,
    pub live_resizing: bool,
    pub pty_fd_wakeup_armed: bool,
}

/// Active presentation driver selected for the macOS window host (`#350`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentDriver {
    /// `CVDisplayLink` stopped and zero timers armed (`0.0%` idle CPU / `0 fps` occluded).
    Parked,
    /// VSync-locked `CVDisplayLink` driving active presentation frames.
    DisplayLink,
    /// `CVDisplayLink` stopped; a single non-repeating one-shot timer handles the next low-rate wake.
    OneShotTimer(Duration),
}

/// Kernel `kqueue` (`EVFILT_READ` + `EV_DISPATCH`) PTY FD readiness watcher (`#350`).
///
/// Sleeps at `0.0%` CPU inside blocking `kevent()` until spontaneous bytes arrive on any watched
/// `owo-ptyd` `socketpair` FD, then invokes its wake callback in `< 1 frame` without spin loops.
/// Uses `EV_DISPATCH` so each readable FD fires once until the main thread drains and calls
/// [`Self::rearm`], and pauses delivery while occluded (`0 fps`).
#[cfg(target_os = "macos")]
pub struct PtyFdWakeup {
    kq_fd: i32,
    shared: std::sync::Arc<std::sync::Mutex<PtyWakeupShared>>,
    watching_any: std::sync::atomic::AtomicBool,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "macos")]
struct PtyWakeupShared {
    desired_fds: Vec<i32>,
    attach_epoch: u64,
    needs_rearm: bool,
    paused: bool,
    shutdown: bool,
    generation: u64,
}

#[cfg(target_os = "macos")]
impl PtyFdWakeup {
    const USER_WAKE_IDENT: usize = 1;

    fn kevent_apply(kq_fd: i32, ev: &libc::kevent) -> i32 {
        // SAFETY: Caller provides a valid open `kq_fd` and initialized `kevent`.
        unsafe {
            libc::kevent(
                kq_fd,
                ev,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        }
    }

    /// Starts the kernel `kqueue` watcher thread. `on_ready` is invoked from the watcher thread
    /// whenever one or more watched PTY FDs become readable.
    pub fn new<F>(on_ready: F) -> std::io::Result<Self>
    where
        F: Fn() + Send + 'static,
    {
        // SAFETY: `kqueue()` returns a new owned fd or `-1` on error.
        let kq_fd = unsafe { libc::kqueue() };
        if kq_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `kq_fd` is a valid open descriptor owned by this struct.
        let _ = unsafe { libc::fcntl(kq_fd, libc::F_SETFD, libc::FD_CLOEXEC) };

        let user_ev = libc::kevent {
            ident: Self::USER_WAKE_IDENT,
            filter: libc::EVFILT_USER,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        if Self::kevent_apply(kq_fd, &user_ev) < 0 {
            let err = std::io::Error::last_os_error();
            // SAFETY: Closing newly created `kq_fd` on setup failure.
            unsafe { libc::close(kq_fd) };
            return Err(err);
        }

        let shared = std::sync::Arc::new(std::sync::Mutex::new(PtyWakeupShared {
            desired_fds: Vec::new(),
            attach_epoch: 0,
            needs_rearm: false,
            paused: false,
            shutdown: false,
            generation: 0,
        }));
        let shared_bg = std::sync::Arc::clone(&shared);

        let worker = std::thread::Builder::new()
            .name("owo-mux-pty-wake".into())
            .spawn(move || {
                Self::run_loop(kq_fd, shared_bg, on_ready);
            })
            .inspect_err(|_| {
                // SAFETY: Thread spawn failed; close owned `kq_fd`.
                unsafe { libc::close(kq_fd) };
            })?;

        Ok(Self {
            kq_fd,
            shared,
            watching_any: std::sync::atomic::AtomicBool::new(false),
            worker: Some(worker),
        })
    }

    fn trigger_control_wake(&self) {
        let trig = libc::kevent {
            ident: Self::USER_WAKE_IDENT,
            filter: libc::EVFILT_USER,
            flags: 0,
            fflags: libc::NOTE_TRIGGER,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let _ = Self::kevent_apply(self.kq_fd, &trig);
    }

    /// Synchronizes the watched raw PTY FDs (non-owning; `PtyTransport` retains ownership).
    /// `attach_epoch` distinguishes recycled POSIX FD integers after close + reattach.
    pub fn sync_fds(&self, raw_fds: &[i32], attach_epoch: u64) {
        let mut next: Vec<i32> = raw_fds.iter().copied().filter(|&fd| fd >= 0).collect();
        next.sort_unstable();
        next.dedup();
        self.watching_any
            .store(!next.is_empty(), std::sync::atomic::Ordering::Release);

        let should_wake = if let Ok(mut guard) = self.shared.lock() {
            if guard.desired_fds != next || guard.attach_epoch != attach_epoch {
                guard.desired_fds = next;
                guard.attach_epoch = attach_epoch;
                guard.needs_rearm = false;
                guard.generation = guard.generation.wrapping_add(1);
                true
            } else {
                false
            }
        } else {
            false
        };
        if should_wake {
            self.trigger_control_wake();
        }
    }

    /// Re-enables `EV_DISPATCH` filters after the main thread drains ready PTY sockets.
    /// No-op unless a readiness wakeup actually fired since the last sync/rearm.
    pub fn rearm(&self) {
        let should_wake = if let Ok(mut guard) = self.shared.lock() {
            if guard.needs_rearm && !guard.paused && !guard.desired_fds.is_empty() {
                guard.needs_rearm = false;
                guard.generation = guard.generation.wrapping_add(1);
                true
            } else {
                guard.needs_rearm = false;
                false
            }
        } else {
            false
        };
        if should_wake {
            self.trigger_control_wake();
        }
    }

    /// Pauses or resumes readiness delivery (e.g. while occluded at `0 fps`).
    pub fn set_paused(&self, paused: bool) {
        let changed = if let Ok(mut guard) = self.shared.lock() {
            if guard.paused != paused {
                guard.paused = paused;
                if !paused {
                    guard.needs_rearm = false;
                }
                guard.generation = guard.generation.wrapping_add(1);
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            self.trigger_control_wake();
        }
    }

    /// Returns `true` when at least one valid PTY FD is currently registered.
    #[must_use]
    pub fn is_watching_any(&self) -> bool {
        self.watching_any
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn apply_fd_filter(kq_fd: i32, fd: i32, flags: u16) {
        let ev = libc::kevent {
            ident: fd as usize,
            filter: libc::EVFILT_READ,
            flags,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // Individual registration ensures an already-closed FD (`EBADF`/`ENOENT`) never aborts siblings.
        let _ = Self::kevent_apply(kq_fd, &ev);
    }

    fn run_loop<F>(
        kq_fd: i32,
        shared: std::sync::Arc<std::sync::Mutex<PtyWakeupShared>>,
        on_ready: F,
    ) where
        F: Fn() + Send + 'static,
    {
        let mut registered_fds: Vec<i32> = Vec::new();
        let mut applied_gen: u64 = u64::MAX;
        let mut events: [libc::kevent; 16] = [libc::kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        }; 16];

        loop {
            let (desired, paused, shutdown, cur_gen) = match shared.lock() {
                Ok(guard) => (
                    guard.desired_fds.clone(),
                    guard.paused,
                    guard.shutdown,
                    guard.generation,
                ),
                Err(_) => break,
            };
            if shutdown {
                break;
            }
            if cur_gen != applied_gen {
                for &fd in &registered_fds {
                    if paused || !desired.contains(&fd) {
                        Self::apply_fd_filter(kq_fd, fd, libc::EV_DELETE);
                    }
                }
                registered_fds.clear();
                if !paused {
                    for &fd in &desired {
                        Self::apply_fd_filter(
                            kq_fd,
                            fd,
                            libc::EV_ADD | libc::EV_ENABLE | libc::EV_DISPATCH,
                        );
                        registered_fds.push(fd);
                    }
                }
                applied_gen = cur_gen;
            }

            // SAFETY: Blocks cleanly at 0.0% CPU until a watched PTY FD or `EVFILT_USER` fires.
            let n = unsafe {
                libc::kevent(
                    kq_fd,
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as i32,
                    std::ptr::null(),
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let count = (n as usize).min(events.len());
            if events[..count]
                .iter()
                .any(|ev| ev.filter == libc::EVFILT_READ)
            {
                let should_fire = if let Ok(mut guard) = shared.lock() {
                    if guard.paused || guard.shutdown {
                        false
                    } else {
                        guard.needs_rearm = true;
                        true
                    }
                } else {
                    false
                };
                if should_fire {
                    on_ready();
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for PtyFdWakeup {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.shutdown = true;
            guard.generation = guard.generation.wrapping_add(1);
        }
        self.trigger_control_wake();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        // SAFETY: Worker thread has exited; `kq_fd` was validated `>= 0` in `new()`.
        unsafe { libc::close(self.kq_fd) };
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
        let cap_hz = if display_hz == 0 { 1 } else { display_hz };
        match fun_ambient {
            FunAmbientState::ScreensaverBurst => ActivityDemand::AmbientAnimation {
                desired_hz: if SCREENSAVER_BURST_HZ < cap_hz {
                    SCREENSAVER_BURST_HZ
                } else {
                    cap_hz
                },
            },
            FunAmbientState::ScreensaverRoam => ActivityDemand::AmbientAnimation {
                desired_hz: if SCREENSAVER_ROAM_HZ < cap_hz {
                    SCREENSAVER_ROAM_HZ
                } else {
                    cap_hz
                },
            },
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

    #[test]
    fn screensaver_roaming_paces_to_20hz_bursts_to_60hz_and_pauses_occluded_or_reduce_motion() {
        let roam = compute_frame_demand(
            DisplayMode::Fun,
            120,
            false,
            false,
            FunAmbientState::ScreensaverRoam,
            false,
            false,
        );
        assert_eq!(
            roam,
            ActivityDemand::AmbientAnimation {
                desired_hz: SCREENSAVER_ROAM_HZ
            }
        );

        let burst = compute_frame_demand(
            DisplayMode::Fun,
            120,
            false,
            false,
            FunAmbientState::ScreensaverBurst,
            false,
            false,
        );
        assert_eq!(
            burst,
            ActivityDemand::AmbientAnimation {
                desired_hz: SCREENSAVER_BURST_HZ
            }
        );

        // Reduce Motion and Boring mode drop Screensaver motion to 0 fps (`Idle`).
        assert_eq!(
            compute_frame_demand(
                DisplayMode::Fun,
                120,
                true,
                false,
                FunAmbientState::ScreensaverRoam,
                false,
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
                FunAmbientState::ScreensaverBurst,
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
                FunAmbientState::ScreensaverRoam,
                false,
                false,
            ),
            ActivityDemand::Idle
        );

        let mut pacer = FramePacer::new(120, false);
        let ctx = PresentWakeContext {
            pty_fd_wakeup_armed: true,
            ..PresentWakeContext::default()
        };
        // Calm 20 Hz roaming stays on OneShotTimer (never spins CVDisplayLink).
        assert!(matches!(
            pacer.select_present_driver(1_000_000_000, roam, ctx),
            PresentDriver::OneShotTimer(_)
        ));
        // Brief ~300ms poof/hop burst promotes to DisplayLink (60 Hz).
        assert_eq!(
            pacer.select_present_driver(1_000_000_000, burst, ctx),
            PresentDriver::DisplayLink
        );
        // Occluded window drops strictly to 0 fps (`Parked` + `PausedOccluded`).
        pacer.set_occluded(true);
        assert_eq!(
            pacer.select_present_driver(1_000_000_000, roam, ctx),
            PresentDriver::Parked
        );
        assert_eq!(
            pacer.poll_frame(1_000_000_000, burst),
            FrameAction::PausedOccluded
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_reduce_motion_query_does_not_panic() {
        let mut pacer = FramePacer::new_promotion();
        let _ = pacer.refresh_system_reduce_motion();
    }
}
