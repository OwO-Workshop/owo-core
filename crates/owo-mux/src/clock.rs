//! Injectable deterministic clock seam for `owo-mux` (`CHARTER.md` §9).
//!
//! Re-exports [`owo_ctl::Clock`] and [`owo_ctl::UptimeClock`] so live and headless
//! surfaces share the workspace's single monotonic clock contract without wall-clock
//! flakiness in headless captures, input gesture windows, or animation ticks.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub use owo_ctl::{Clock, UptimeClock};

/// Lock-free, monotonically non-decreasing manual clock for deterministic headless runs.
///
/// Cloning a [`ManualClock`] shares the same underlying millisecond counter so
/// `HeadlessMuxHost`, `InputInjector`, and external E2E harnesses stay synchronized.
#[derive(Debug, Clone)]
pub struct ManualClock {
    now_ms: Arc<AtomicU64>,
}

impl ManualClock {
    /// Creates a new deterministic clock initialized at `initial_ms`.
    #[must_use]
    pub fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: Arc::new(AtomicU64::new(initial_ms)),
        }
    }

    /// Advances the clock monotonically by `delta_ms` (saturating at `u64::MAX`)
    /// and returns the new timestamp in milliseconds.
    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        let mut current = self.now_ms.load(Ordering::Acquire);
        loop {
            let next = current.saturating_add(delta_ms);
            match self
                .now_ms
                .compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
    }

    /// Advances the clock monotonically by `duration` and returns the new timestamp.
    pub fn advance(&self, duration: Duration) -> u64 {
        let delta_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        self.advance_ms(delta_ms)
    }

    /// Advances the clock by `frames` frames at `target_hz` (e.g., `120` Hz).
    ///
    /// Returns the new timestamp in milliseconds. If `target_hz == 0`, returns the
    /// unchanged timestamp without panicking.
    pub fn advance_frames(&self, frames: u64, target_hz: u32) -> u64 {
        if target_hz == 0 || frames == 0 {
            return self.now_ms();
        }
        let hz = u128::from(target_hz);
        // Round up to guarantee each frame step crosses at least one frame boundary.
        let delta_ms = u128::from(frames)
            .saturating_mul(1_000)
            .saturating_add(hz - 1)
            / hz;
        let clamped = u64::try_from(delta_ms).unwrap_or(u64::MAX);
        self.advance_ms(clamped)
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Acquire)
    }

    fn sleep(&self, duration: Duration) {
        let _ = self.advance(duration);
    }
}

/// Unified clock adapter supporting both production (`CLOCK_UPTIME_RAW`) and
/// deterministic headless (`ManualClock`) execution behind one concrete type.
#[derive(Debug, Clone)]
pub enum MuxClock {
    /// Live monotonic uptime clock backed by `CLOCK_UPTIME_RAW`.
    Uptime(UptimeClock),
    /// Deterministic injectable clock advanced via `advance_ms` / `sleep`.
    Manual(ManualClock),
}

impl MuxClock {
    /// Creates a live [`MuxClock`] backed by [`UptimeClock`].
    #[must_use]
    pub const fn uptime() -> Self {
        Self::Uptime(UptimeClock::new())
    }

    /// Creates a deterministic [`MuxClock`] starting at `initial_ms`.
    #[must_use]
    pub fn manual(initial_ms: u64) -> Self {
        Self::Manual(ManualClock::new(initial_ms))
    }

    /// Advances by `delta_ms`: steps immediately for [`MuxClock::Manual`], or
    /// sleeps for [`MuxClock::Uptime`], returning the updated timestamp.
    pub fn advance_ms(&self, delta_ms: u64) -> u64 {
        match self {
            Self::Uptime(clock) => {
                if delta_ms > 0 {
                    clock.sleep(Duration::from_millis(delta_ms));
                }
                clock.now_ms()
            }
            Self::Manual(clock) => clock.advance_ms(delta_ms),
        }
    }
}

impl Clock for MuxClock {
    fn now_ms(&self) -> u64 {
        match self {
            Self::Uptime(clock) => clock.now_ms(),
            Self::Manual(clock) => clock.now_ms(),
        }
    }

    fn sleep(&self, duration: Duration) {
        match self {
            Self::Uptime(clock) => clock.sleep(duration),
            Self::Manual(clock) => clock.sleep(duration),
        }
    }
}

/// Computes the deterministic frame index for `elapsed_ms` at `target_hz`.
///
/// Returns `0` when `target_hz == 0`.
#[must_use]
pub fn frame_tick(elapsed_ms: u64, target_hz: u32) -> u64 {
    if target_hz == 0 {
        return 0;
    }
    let ticks = u128::from(elapsed_ms).saturating_mul(u128::from(target_hz)) / 1_000;
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

/// Returns `true` when `now_ms >= since_ms` and `now_ms - since_ms <= window_ms`.
///
/// Used for gesture timing windows such as `<= 300ms` double-taps.
#[must_use]
pub const fn is_within_window(since_ms: u64, now_ms: u64, window_ms: u64) -> bool {
    match now_ms.checked_sub(since_ms) {
        Some(delta) => delta <= window_ms,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_advances_monotonically_and_shares_state() {
        let clock = ManualClock::new(1_000);
        let shared = clock.clone();

        assert_eq!(clock.now_ms(), 1_000);
        assert_eq!(shared.advance_ms(250), 1_250);
        assert_eq!(clock.now_ms(), 1_250);

        clock.sleep(Duration::from_millis(50));
        assert_eq!(shared.now_ms(), 1_300);

        // Saturates cleanly on overflow without wrapping or panicking.
        assert_eq!(clock.advance_ms(u64::MAX), u64::MAX);
        assert_eq!(shared.now_ms(), u64::MAX);
    }

    #[test]
    fn frame_tick_and_advance_frames_stay_deterministic_at_120hz() {
        let clock = ManualClock::new(0);
        assert_eq!(frame_tick(clock.now_ms(), 120), 0);

        clock.advance_frames(1, 120);
        assert!(frame_tick(clock.now_ms(), 120) >= 1);

        let clock_sec = ManualClock::new(0);
        clock_sec.advance_frames(120, 120);
        assert_eq!(clock_sec.now_ms(), 1_000);
        assert_eq!(frame_tick(clock_sec.now_ms(), 120), 120);
        assert_eq!(frame_tick(500, 0), 0);
    }

    #[test]
    fn window_check_handles_boundaries_and_reverse_timestamps() {
        assert!(is_within_window(100, 100, 300));
        assert!(is_within_window(100, 400, 300));
        assert!(!is_within_window(100, 401, 300));
        assert!(!is_within_window(500, 400, 300));
    }

    #[test]
    fn mux_clock_bridges_manual_and_uptime() {
        let manual = MuxClock::manual(42);
        assert_eq!(manual.now_ms(), 42);
        assert_eq!(manual.advance_ms(8), 50);

        let uptime = MuxClock::uptime();
        let t0 = uptime.now_ms();
        let t1 = uptime.now_ms();
        assert!(t1 >= t0);
    }
}
