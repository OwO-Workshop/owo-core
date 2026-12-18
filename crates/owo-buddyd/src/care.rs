//! Non-punishing soft-floor Tamagotchi care model (`CHARTER.md` §5, `v2-master.md` §4.4).
//!
//! - `hearts`: simplified `0..=3` Minecraft-style hearts mapped cleanly onto `happiness` tiers
//!   (`40→0`, `60→1`, `80→2`, `100→3`) so `buddy.db` v1 needs zero destructive migration.
//! - `happiness`: soft floor `40..=100` (never dies, never guilt-trips).
//! - `energy`: soft floor `30..=100` (recharges during idle/naps).
//! - `focus_xp`: strictly monotonic (`u64`, never decays).
//! - All soft-floor decay pauses automatically in Boring mode or while sleeping.

use serde::{Deserialize, Serialize};

/// Canonical `9x8` Minecraft-style pixel heart bitmap shared by OLED (`hw_push`) and `OwO Buddy.app`.
pub(crate) const PIXEL_HEART_GRID: [&[u8; 9]; 8] = [
    b".OO...OO.",
    b"OHFO.OFFO",
    b"OFFFOFFFO",
    b"OFFFFFFSO",
    b".OFFFFSO.",
    b"..OFFAO..",
    b"...OSO...",
    b"....O....",
];

/// Maximum number of biome-styled Buddy hearts (`0..=3`).
pub const HEARTS_MAX: u8 = 3;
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

/// Maps persisted `happiness` (`40..=100`) onto `0..=3` hearts (`40→0, 60→1, 80→2, 100→3`).
#[must_use]
pub const fn hearts_from_happiness(happiness: u8) -> u8 {
    let clamped = clamp_u8(happiness, HAPPINESS_MIN, HAPPINESS_MAX);
    let tier = (clamped - HAPPINESS_MIN + 10) / 20;
    if tier > HEARTS_MAX {
        HEARTS_MAX
    } else {
        tier
    }
}

/// Maps `hearts` (`0..=3`) back to its canonical `buddy.db` v1 `happiness` tier (`40/60/80/100`).
#[must_use]
pub const fn happiness_for_hearts(hearts: u8) -> u8 {
    match hearts {
        0 => HAPPINESS_MIN,
        1 => 60,
        2 => 80,
        _ => HAPPINESS_MAX,
    }
}

#[derive(Deserialize)]
struct RawTamagotchiStats {
    happiness: u8,
    energy: u8,
    focus_xp: u64,
    #[serde(default)]
    hearts: Option<u8>,
}

/// Non-punishing soft-floor Tamagotchi state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawTamagotchiStats")]
pub struct TamagotchiStats {
    pub happiness: u8,
    pub energy: u8,
    pub focus_xp: u64,
    pub hearts: u8,
}

impl From<RawTamagotchiStats> for TamagotchiStats {
    fn from(raw: RawTamagotchiStats) -> Self {
        let mut happiness = clamp_u8(raw.happiness, HAPPINESS_MIN, HAPPINESS_MAX);
        let energy = clamp_u8(raw.energy, ENERGY_MIN, ENERGY_MAX);
        let hearts = match raw.hearts {
            Some(h) => {
                let clamped = h.min(HEARTS_MAX);
                if hearts_from_happiness(happiness) != clamped {
                    happiness = happiness_for_hearts(clamped);
                }
                clamped
            }
            None => hearts_from_happiness(happiness),
        };
        Self {
            happiness,
            energy,
            focus_xp: raw.focus_xp,
            hearts,
        }
    }
}

impl Default for TamagotchiStats {
    fn default() -> Self {
        Self {
            happiness: 80,
            energy: 80,
            focus_xp: 0,
            hearts: 2,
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
    pub delta_hearts: i32,
    pub already_full: bool,
    pub stats: TamagotchiStats,
}

impl TamagotchiStats {
    /// Returns a copy with `happiness` clamped to `40..=100`, `energy` clamped to `30..=100`,
    /// and `hearts` synchronized to `0..=3`.
    #[must_use]
    pub const fn clamped(self) -> Self {
        let happiness = clamp_u8(self.happiness, HAPPINESS_MIN, HAPPINESS_MAX);
        let energy = clamp_u8(self.energy, ENERGY_MIN, ENERGY_MAX);
        Self {
            happiness,
            energy,
            focus_xp: self.focus_xp,
            hearts: hearts_from_happiness(happiness),
        }
    }

    /// Applies signed deltas to `happiness` and `energy` (preserving soft floors) and adds
    /// strictly non-negative `xp_gain` to `focus_xp`, keeping `hearts` synchronized.
    pub fn apply(&mut self, delta_happiness: i32, delta_energy: i32, xp_gain: u64) -> CareDelta {
        let prev_h = self.happiness;
        let prev_e = self.energy;
        let prev_xp = self.focus_xp;
        let prev_hearts = self.hearts.min(HEARTS_MAX);

        let next_h = i32::from(self.happiness)
            .saturating_add(delta_happiness)
            .clamp(i32::from(HAPPINESS_MIN), i32::from(HAPPINESS_MAX)) as u8;
        let next_e = i32::from(self.energy)
            .saturating_add(delta_energy)
            .clamp(i32::from(ENERGY_MIN), i32::from(ENERGY_MAX)) as u8;
        let next_xp = self.focus_xp.saturating_add(xp_gain);
        let next_hearts = hearts_from_happiness(next_h);

        self.happiness = next_h;
        self.energy = next_e;
        self.focus_xp = next_xp;
        self.hearts = next_hearts;

        CareDelta {
            delta_happiness: i32::from(next_h) - i32::from(prev_h),
            delta_energy: i32::from(next_e) - i32::from(prev_e),
            delta_xp: next_xp.saturating_sub(prev_xp),
            delta_hearts: i32::from(next_hearts) - i32::from(prev_hearts),
            already_full: prev_hearts >= HEARTS_MAX && delta_happiness > 0,
            stats: *self,
        }
    }

    /// Fills Buddy's hearts by `+1` (clamped at [`HEARTS_MAX`]) and aligns persisted `happiness`
    /// onto the matching tier (`40→0, 60→1, 80→2, 100→3`).
    pub fn fill_heart(&mut self, delta_energy: i32, xp_gain: u64) -> CareDelta {
        let prev_h = self.happiness;
        let prev_e = self.energy;
        let prev_xp = self.focus_xp;
        let prev_hearts = self.hearts.min(HEARTS_MAX);
        let already_full = prev_hearts >= HEARTS_MAX;
        let next_hearts = prev_hearts.saturating_add(1).min(HEARTS_MAX);
        let next_h = happiness_for_hearts(next_hearts)
            .max(clamp_u8(self.happiness, HAPPINESS_MIN, HAPPINESS_MAX))
            .min(HAPPINESS_MAX);
        let next_e = i32::from(self.energy)
            .saturating_add(delta_energy)
            .clamp(i32::from(ENERGY_MIN), i32::from(ENERGY_MAX)) as u8;
        let next_xp = self.focus_xp.saturating_add(xp_gain);

        self.happiness = next_h;
        self.energy = next_e;
        self.focus_xp = next_xp;
        self.hearts = next_hearts;

        CareDelta {
            delta_happiness: i32::from(next_h) - i32::from(prev_h),
            delta_energy: i32::from(next_e) - i32::from(prev_e),
            delta_xp: next_xp.saturating_sub(prev_xp),
            delta_hearts: i32::from(next_hearts) - i32::from(prev_hearts),
            already_full,
            stats: *self,
        }
    }

    /// Applies a discrete care action (`pet`, `feed`, `play`, `nap`, `wake`), filling `+1` heart
    /// (clamped at [`HEARTS_MAX`]).
    pub fn apply_action(&mut self, action: CareAction) -> CareDelta {
        match action {
            CareAction::Pet => self.fill_heart(0, 2),
            CareAction::Feed => self.fill_heart(15, 2),
            CareAction::Play => self.fill_heart(-8, 5),
            CareAction::Nap => self.fill_heart(20, 0),
            CareAction::Wake => self.fill_heart(0, 0),
        }
    }

    /// Applies time-based gentle decay or nap recharge.
    ///
    /// - Pauses completely (`0` change) when `paused_or_boring` is `true`.
    /// - Recharges energy when `sleeping` is `true` (never decays hearts, happiness, or XP).
    /// - Never drops `happiness` below `40` (`0` hearts), never drops `energy` below `30`, and
    ///   NEVER decreases `focus_xp`.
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
                delta_hearts: 0,
                already_full: false,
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
                delta_hearts: 0,
                already_full: false,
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
