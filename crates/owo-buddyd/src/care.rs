//! Non-punishing soft-floor Tamagotchi care model (`CHARTER.md` §5, `v2-master.md` §4.4).
//!
//! - `happiness`: soft floor `40..=100` (never dies, never guilt-trips).
//! - `energy`: soft floor `30..=100` (recharges during idle/naps).
//! - `focus_xp`: strictly monotonic (`u64`, never decays).
//! - All soft-floor decay pauses automatically in Boring mode or while sleeping.

use serde::{Deserialize, Serialize};

/// Non-punishing soft floor for buddy happiness.
pub const HAPPINESS_MIN: u8 = 40;
/// Maximum buddy happiness.
pub const HAPPINESS_MAX: u8 = 100;
/// Non-punishing soft floor for buddy energy.
pub const ENERGY_MIN: u8 = 30;
/// Maximum buddy energy.
pub const ENERGY_MAX: u8 = 100;

/// Milliseconds per 1-point gentle decay tick when active & awake (5 minutes).
pub const DECAY_INTERVAL_MS: u64 = 300_000;

/// Milliseconds per 1-point energy recharge tick while napping (30 seconds).
pub const NAP_RECHARGE_INTERVAL_MS: u64 = 30_000;

/// Non-punishing soft-floor Tamagotchi state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TamagotchiStats {
    pub happiness: u8,
    pub energy: u8,
    pub focus_xp: u64,
}

impl Default for TamagotchiStats {
    fn default() -> Self {
        Self {
            happiness: 80,
            energy: 80,
            focus_xp: 0,
        }
    }
}

/// Care action applied via `buddy.care` or workspace events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CareAction {
    Pet,
    Feed,
    Play,
    Nap,
    Wake,
}

/// Result of applying a care action or decay tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CareDelta {
    pub delta_happiness: i32,
    pub delta_energy: i32,
    pub delta_xp: u64,
    pub stats: TamagotchiStats,
}

impl TamagotchiStats {
    /// Returns a copy with `happiness` clamped to `40..=100` and `energy` clamped to `30..=100`.
    #[must_use]
    pub const fn clamped(self) -> Self {
        Self {
            happiness: clamp_u8(self.happiness, HAPPINESS_MIN, HAPPINESS_MAX),
            energy: clamp_u8(self.energy, ENERGY_MIN, ENERGY_MAX),
            focus_xp: self.focus_xp,
        }
    }

    /// Applies signed deltas to `happiness` and `energy` (preserving soft floors) and adds
    /// strictly non-negative `xp_gain` to `focus_xp`.
    pub fn apply(&mut self, delta_happiness: i32, delta_energy: i32, xp_gain: u64) -> CareDelta {
        let prev_h = self.happiness;
        let prev_e = self.energy;
        let prev_xp = self.focus_xp;

        let next_h = i32::from(self.happiness)
            .saturating_add(delta_happiness)
            .clamp(i32::from(HAPPINESS_MIN), i32::from(HAPPINESS_MAX)) as u8;
        let next_e = i32::from(self.energy)
            .saturating_add(delta_energy)
            .clamp(i32::from(ENERGY_MIN), i32::from(ENERGY_MAX)) as u8;
        let next_xp = self.focus_xp.saturating_add(xp_gain);

        self.happiness = next_h;
        self.energy = next_e;
        self.focus_xp = next_xp;

        CareDelta {
            delta_happiness: i32::from(next_h) - i32::from(prev_h),
            delta_energy: i32::from(next_e) - i32::from(prev_e),
            delta_xp: next_xp.saturating_sub(prev_xp),
            stats: *self,
        }
    }

    /// Applies a discrete care action (`pet`, `feed`, `play`, `nap`, `wake`).
    pub fn apply_action(&mut self, action: CareAction) -> CareDelta {
        match action {
            CareAction::Pet => self.apply(8, 0, 2),
            CareAction::Feed => self.apply(6, 15, 2),
            CareAction::Play => self.apply(12, -8, 5),
            CareAction::Nap => self.apply(2, 20, 0),
            CareAction::Wake => self.apply(0, 0, 0),
        }
    }

    /// Applies time-based gentle decay or nap recharge.
    ///
    /// - Pauses completely (`0` change) when `paused_or_boring` is `true`.
    /// - Recharges energy when `sleeping` is `true` (never decays happiness or XP).
    /// - Never drops `happiness` below `40`, never drops `energy` below `30`, and NEVER
    ///   decreases `focus_xp`.
    pub fn tick_elapsed(
        &mut self,
        elapsed_ms: u64,
        paused_or_boring: bool,
        sleeping: bool,
    ) -> CareDelta {
        if paused_or_boring || elapsed_ms == 0 {
            return CareDelta {
                delta_happiness: 0,
                delta_energy: 0,
                delta_xp: 0,
                stats: *self,
            };
        }
        if sleeping {
            let steps = (elapsed_ms / NAP_RECHARGE_INTERVAL_MS).min(u64::from(ENERGY_MAX));
            return self.apply(0, steps as i32, 0);
        }
        let steps = (elapsed_ms / DECAY_INTERVAL_MS).min(100);
        if steps == 0 {
            return CareDelta {
                delta_happiness: 0,
                delta_energy: 0,
                delta_xp: 0,
                stats: *self,
            };
        }
        let decay = -(steps as i32);
        self.apply(decay, decay, 0)
    }
}

const fn clamp_u8(val: u8, min: u8, max: u8) -> u8 {
    if val < min {
        min
    } else if val > max {
        max
    } else {
        val
    }
}
