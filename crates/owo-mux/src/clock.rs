//! Injectable deterministic clock seam for `owo-mux` (`CHARTER.md` §9).
//!
//! Re-exports [`owo_ctl::Clock`] and [`owo_ctl::UptimeClock`] so live and headless
//! surfaces share the workspace's single monotonic clock contract without wall-clock
//! flakiness in headless captures, input gesture windows, or animation ticks.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub use owo_ctl::{Clock, UptimeClock};

/// Live `owod` loops catch frozen test clocks up to wall time so debounce and
/// retry windows still progress. Deterministic inject/sim paths never call this.
pub trait LiveClockCatchUp: Clock {
    fn catch_up_live(&self);
}

impl LiveClockCatchUp for UptimeClock {
    fn catch_up_live(&self) {}
}

/// Lock-free, monotonically non-decreasing manual clock for deterministic headless runs.
///
/// Cloning shares the same underlying millisecond counter so `HeadlessMuxHost`,
/// `InputInjector`, and E2E harnesses stay synchronized.
#[derive(Debug, Clone)]
pub struct ManualClock {
    now_ms: Arc<AtomicU64>,
    live_anchor: Arc<Mutex<Option<Instant>>>,
}

impl ManualClock {
    #[must_use]
    pub fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: Arc::new(AtomicU64::new(initial_ms)),
            live_anchor: Arc::new(Mutex::new(None)),
        }
    }

    /// Advances monotonically by `delta_ms` (saturating at `u64::MAX`) and returns the new value.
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

    /// Advances monotonically by `duration` and returns the new timestamp.
    pub fn advance(&self, duration: Duration) -> u64 {
        let delta_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        self.advance_ms(delta_ms)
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

impl LiveClockCatchUp for ManualClock {
    fn catch_up_live(&self) {
        let Ok(mut anchor) = self.live_anchor.lock() else {
            return;
        };
        let now = Instant::now();
        match *anchor {
            None => *anchor = Some(now),
            Some(prev) => {
                let delta_ms = u64::try_from(now.saturating_duration_since(prev).as_millis())
                    .unwrap_or(u64::MAX);
                if delta_ms > 0 {
                    let _ = self.advance_ms(delta_ms);
                    *anchor = Some(prev + Duration::from_millis(delta_ms));
                }
            }
        }
    }
}

/// Unified clock adapter for runtime selection between live `CLOCK_UPTIME_RAW` and
/// deterministic headless (`ManualClock`) execution.
#[derive(Debug, Clone)]
pub enum MuxClock {
    Uptime(UptimeClock),
    Manual(ManualClock),
}

impl MuxClock {
    #[must_use]
    pub const fn uptime() -> Self {
        Self::Uptime(UptimeClock::new())
    }

    #[must_use]
    pub fn manual(initial_ms: u64) -> Self {
        Self::Manual(ManualClock::new(initial_ms))
    }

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

impl LiveClockCatchUp for MuxClock {
    fn catch_up_live(&self) {
        match self {
            Self::Uptime(clock) => clock.catch_up_live(),
            Self::Manual(clock) => clock.catch_up_live(),
        }
    }
}

/// Deterministic frame index for `elapsed_ms` at `target_hz` (returns `0` when `target_hz == 0`).
#[must_use]
pub fn frame_tick(elapsed_ms: u64, target_hz: u32) -> u64 {
    if target_hz == 0 {
        return 0;
    }
    let ticks = u128::from(elapsed_ms).saturating_mul(u128::from(target_hz)) / 1_000;
    u64::try_from(ticks).unwrap_or(u64::MAX)
}

/// Returns `true` when `now_ms >= since_ms` and `now_ms - since_ms <= window_ms`.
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

        assert_eq!(clock.advance_ms(u64::MAX), u64::MAX);
        assert_eq!(shared.now_ms(), u64::MAX);
    }

    #[test]
    fn frame_tick_is_deterministic_at_120hz() {
        assert_eq!(frame_tick(0, 120), 0);
        assert_eq!(frame_tick(1_000, 120), 120);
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

    #[test]
    fn manual_clock_live_catch_up_advances_with_wall_time() {
        let clock = ManualClock::new(4_000);
        clock.catch_up_live();
        assert_eq!(clock.now_ms(), 4_000);
        std::thread::sleep(Duration::from_millis(20));
        clock.catch_up_live();
        assert!(
            clock.now_ms() >= 4_020,
            "live catch-up must advance a frozen ManualClock with wall time"
        );
    }
}
