//! Compile-time testability and simulation clock seam (`RULE-030` / `PROG-035`).
//!
//! Compiled ONLY under `#[cfg(any(test, feature = "sim"))]`; release builds contain zero sim symbols.

use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use crate::clock::{Clock, UptimeClock};

/// Deterministic simulated clock with zero wall-clock sleeps.
#[derive(Debug, Clone)]
pub struct SimClock {
    now_ms: Arc<Mutex<u64>>,
}

impl SimClock {
    /// Creates a new simulated clock starting at `initial_ms`.
    #[must_use]
    pub fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: Arc::new(Mutex::new(initial_ms)),
        }
    }

    /// Advances the clock by `delta_ms` milliseconds (clamping at `u64::MAX` on overflow).
    pub fn advance_ms(&self, delta_ms: u64) {
        let mut guard = self
            .now_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Clamping keeps simulated monotonic time well-defined on huge advances.
        *guard = guard.saturating_add(delta_ms);
    }

    /// Advances the clock by `delta`.
    pub fn advance(&self, delta: Duration) {
        // Clamp `u128` milliseconds at `u64::MAX` to match `advance_ms` saturating semantics.
        let add = u64::try_from(delta.as_millis()).unwrap_or(u64::MAX);
        self.advance_ms(add);
    }
}

impl Clock for SimClock {
    fn now_ms(&self) -> u64 {
        *self
            .now_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn sleep(&self, duration: Duration) {
        self.advance(duration);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sim_clock_advance_ms_is_deterministic_and_saturating() {
        let clock = SimClock::new(100);
        assert_eq!(clock.now_ms(), 100);

        clock.advance_ms(0);
        assert_eq!(clock.now_ms(), 100);

        clock.advance_ms(250);
        assert_eq!(clock.now_ms(), 350);

        clock.sleep(Duration::from_millis(50));
        assert_eq!(clock.now_ms(), 400);

        clock.advance_ms(u64::MAX);
        assert_eq!(clock.now_ms(), u64::MAX);
    }
}
