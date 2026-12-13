//! Organic desynchronized animation primitives for `owo-mux` (`OwO-Workshop/owo-core-v2#87`).
//!
//! Provides [`SeededAnimation`], [`OrganicAnim`], SplitMix64 seed derivation
//! ([`derive_anim_seed`]), and live OS entropy seeding ([`boot_random_seed`]) so no two
//! torches, buddies, LEDs, lanterns, petals, or status pips ever tick in robotic lockstep,
//! while `reduce_motion == true` deterministically freezes every animation at phase `0`.

use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Organic seeded animation contract guaranteeing per-element phase offsets, subtle tempo
/// jitter, and deterministic `reduce_motion` freeze at phase `0`.
pub trait SeededAnimation {
    fn base_period_ms(&self) -> u64;
    fn start_tick_offset_ms(&self, seed: u64) -> u64;
    fn jittered_period_ms(&self, seed: u64) -> u64;
    fn phase_ms(&self, now_ms: u64, seed: u64, reduce_motion: bool) -> u64;
    fn step(&self, now_ms: u64, seed: u64, steps: u64, reduce_motion: bool) -> u64;
    fn phase_unit(&self, now_ms: u64, seed: u64, reduce_motion: bool) -> f64;
}

/// Periodic animation with per-instance SplitMix64 start offset and `+/- jitter_pct%` tempo
/// variation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrganicAnim {
    pub period_ms: u64,
    pub jitter_pct: u8,
}

impl OrganicAnim {
    #[must_use]
    pub const fn new(period_ms: u64, jitter_pct: u8) -> Self {
        Self {
            period_ms,
            jitter_pct,
        }
    }
}

impl SeededAnimation for OrganicAnim {
    fn base_period_ms(&self) -> u64 {
        self.period_ms.max(1)
    }

    fn jittered_period_ms(&self, seed: u64) -> u64 {
        let base = self.base_period_ms();
        let pct = u64::from(self.jitter_pct.min(40));
        if pct == 0 {
            return base;
        }
        // Map SplitMix64 output uniformly into tenths of a percent in `[-pct*10, +pct*10]`.
        let span = pct * 20 + 1;
        let mixed = splitmix64(seed ^ 0x9E37_79B9_7F4A_7C15);
        let offset = (mixed % span) as i128 - (pct as i128 * 10);
        let scaled = (i128::from(base) * (1_000 + offset)) / 1_000;
        u64::try_from(scaled.max(1)).unwrap_or(base)
    }

    fn start_tick_offset_ms(&self, seed: u64) -> u64 {
        let period = self.jittered_period_ms(seed).max(1);
        let mixed = splitmix64(seed ^ 0xBF58_476D_1CE4_E5B9);
        mixed % period
    }

    fn phase_ms(&self, now_ms: u64, seed: u64, reduce_motion: bool) -> u64 {
        if reduce_motion {
            return 0;
        }
        let period = self.jittered_period_ms(seed).max(1);
        let offset = self.start_tick_offset_ms(seed);
        now_ms.wrapping_add(offset) % period
    }

    fn step(&self, now_ms: u64, seed: u64, steps: u64, reduce_motion: bool) -> u64 {
        if reduce_motion || steps == 0 {
            return 0;
        }
        let period = self.jittered_period_ms(seed).max(1);
        let phase = self.phase_ms(now_ms, seed, false);
        let idx = (u128::from(phase).saturating_mul(u128::from(steps))) / u128::from(period);
        u64::try_from(idx).unwrap_or(0) % steps
    }

    fn phase_unit(&self, now_ms: u64, seed: u64, reduce_motion: bool) -> f64 {
        if reduce_motion {
            return 0.0;
        }
        let period = self.jittered_period_ms(seed).max(1);
        let phase = self.phase_ms(now_ms, seed, false);
        (phase as f64) / (period as f64)
    }
}

/// Canonical SplitMix64 bit mixer (`Sebastiano Vigna`).
#[must_use]
pub const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Derives a unique, well-distributed per-element seed from `boot_seed` and `key` using
/// SplitMix64 mixing.
#[must_use]
pub fn derive_anim_seed(boot_seed: u64, key: &str) -> u64 {
    let mut state = splitmix64(boot_seed ^ 0x517C_C1B7_2722_0A95);
    for byte in key.as_bytes() {
        state = splitmix64(state ^ u64::from(*byte));
    }
    splitmix64(state ^ (key.len() as u64))
}

/// Generates a fresh per-launch entropy seed for the live windowed viewer using OS entropy
/// (`/dev/urandom`) mixed with monotonic time, PID, and stack address.
#[must_use]
pub fn boot_random_seed() -> u64 {
    static CALL_COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = CALL_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut entropy = splitmix64(seq ^ u64::from(std::process::id()));

    if let Ok(dur) = SystemTime::now().duration_since(UNIX_EPOCH) {
        let nanos = u64::try_from(dur.as_nanos() & u128::from(u64::MAX)).unwrap_or(0);
        entropy = splitmix64(entropy ^ nanos);
    }

    let mut buf = [0u8; 8];
    if let Ok(mut file) = File::open("/dev/urandom") {
        if file.read_exact(&mut buf).is_ok() {
            entropy = splitmix64(entropy ^ u64::from_le_bytes(buf));
        }
    }

    let stack_addr = (&raw const entropy) as usize as u64;
    splitmix64(entropy ^ stack_addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_keys_produce_distinct_offsets_and_phases_while_reduce_motion_freezes() {
        let anim = OrganicAnim::new(450, 12);
        let seed_l = derive_anim_seed(0, "torch_top_l");
        let seed_r = derive_anim_seed(0, "torch_top_r");
        assert_ne!(seed_l, seed_r);
        assert_ne!(
            anim.start_tick_offset_ms(seed_l),
            anim.start_tick_offset_ms(seed_r)
        );
        assert_ne!(
            anim.phase_ms(1_000, seed_l, false),
            anim.phase_ms(1_000, seed_r, false)
        );

        let jl = anim.jittered_period_ms(seed_l);
        assert!(
            (396..=504).contains(&jl),
            "jittered period {jl} out of +/-12%"
        );

        assert_eq!(anim.phase_ms(1_000, seed_l, true), 0);
        assert_eq!(anim.phase_ms(1_000, seed_r, true), 0);
        assert_eq!(anim.step(1_000, seed_l, 8, true), 0);
        assert_eq!(anim.phase_unit(1_000, seed_r, true), 0.0);
    }

    #[test]
    fn zero_period_and_zero_steps_are_safe() {
        let anim = OrganicAnim::new(0, 10);
        assert_eq!(anim.base_period_ms(), 1);
        assert_eq!(anim.step(500, 42, 0, false), 0);
        assert_eq!(anim.phase_ms(500, 42, true), 0);
    }

    #[test]
    fn boot_random_seed_varies_across_calls() {
        let a = boot_random_seed();
        let b = boot_random_seed();
        assert_ne!(a, b);
    }
}
