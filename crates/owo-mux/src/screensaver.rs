//! Pure deterministic Screensaver lifecycle and human-input-only idle state machine (`#403`).
//!
//! Tracks human keyboard/pointer activity only (PTY/agent output never resets idle and `<= 2px`
//! mouse jitter is ignored), enforces configurable AC/battery policy + `max_awake_minutes` cap,
//! and exposes read-only phase/timing hooks for `#404` Buddy roaming and biome poof FX.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::caffeine::Mode;

pub const KEY_ENABLED: &str = "mux.screensaver.enabled";
pub const KEY_IDLE_MINUTES: &str = "mux.screensaver.idle_minutes";
pub const KEY_POWER_MODE: &str = "mux.screensaver.power_mode";
pub const KEY_MAX_AWAKE_MINUTES: &str = "mux.screensaver.max_awake_minutes";

/// Mouse movements within `<= 2.0` logical pixels are treated as desk/sensor jitter.
pub const MOUSE_JITTER_THRESHOLD_PX: f64 = 2.0;

/// Default maximum display-awake duration in minutes (`0` = unlimited).
pub const DEFAULT_MAX_AWAKE_MINUTES: u64 = 60;

/// Upper bound for `mux.screensaver.max_awake_minutes` (`24h`).
pub const MAX_AWAKE_MINUTES_LIMIT: u64 = 1440;

const MS_PER_MINUTE: u64 = 60_000;

/// Configurable human-input idle timeout before Screensaver auto-starts.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdleMinutes {
    Off,
    #[serde(rename = "2")]
    Two,
    #[default]
    #[serde(rename = "5")]
    Five,
    #[serde(rename = "10")]
    Ten,
    #[serde(rename = "15")]
    Fifteen,
}

impl IdleMinutes {
    /// Canonical string option matching `SettingsViewState` enum values.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Two => "2",
            Self::Five => "5",
            Self::Ten => "10",
            Self::Fifteen => "15",
        }
    }

    /// Idle threshold in milliseconds, or `None` when auto-start timeout is `Off`.
    #[must_use]
    pub const fn timeout_ms(self) -> Option<u64> {
        match self {
            Self::Off => None,
            Self::Two => Some(2 * MS_PER_MINUTE),
            Self::Five => Some(5 * MS_PER_MINUTE),
            Self::Ten => Some(10 * MS_PER_MINUTE),
            Self::Fifteen => Some(15 * MS_PER_MINUTE),
        }
    }

    /// Parses either string (`"Off"`, `"2"`, `"5"`, `"10"`, `"15"`) or numeric (`0`, `2`, `5`, `10`, `15`).
    #[must_use]
    pub fn from_json_value(value: &Value) -> Option<Self> {
        if let Some(s) = value.as_str() {
            return match s.trim().to_ascii_lowercase().as_str() {
                "off" | "0" => Some(Self::Off),
                "2" => Some(Self::Two),
                "5" => Some(Self::Five),
                "10" => Some(Self::Ten),
                "15" => Some(Self::Fifteen),
                _ => None,
            };
        }
        if let Some(n) = value.as_u64() {
            return match n {
                0 => Some(Self::Off),
                2 => Some(Self::Two),
                5 => Some(Self::Five),
                10 => Some(Self::Ten),
                15 => Some(Self::Fifteen),
                _ => None,
            };
        }
        if let Some(f) = value.as_f64() {
            if f.is_finite() && f >= 0.0 && (f - f.round()).abs() < f64::EPSILON {
                return Self::from_json_value(&json!(f.round() as u64));
            }
        }
        None
    }
}

/// Clamps `mux.screensaver.max_awake_minutes` to `[0, 1440]` (`0` = unlimited).
#[must_use]
pub const fn clamp_max_awake_minutes(minutes: u64) -> u64 {
    if minutes > MAX_AWAKE_MINUTES_LIMIT {
        MAX_AWAKE_MINUTES_LIMIT
    } else {
        minutes
    }
}

/// Parses `mux.screensaver.max_awake_minutes` from JSON integer or finite non-negative float.
#[must_use]
pub fn parse_max_awake_minutes(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(clamp_max_awake_minutes(n));
    }
    if let Some(f) = value.as_f64() {
        if f.is_finite() && f >= 0.0 {
            return Some(clamp_max_awake_minutes(f.round() as u64));
        }
    }
    None
}

/// Persisted Screensaver preferences hydrated from `owod` and `⌘,` Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreensaverConfig {
    pub enabled: bool,
    pub idle_minutes: IdleMinutes,
    pub power_mode: Mode,
    pub max_awake_minutes: u64,
}

impl Default for ScreensaverConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_minutes: IdleMinutes::Five,
            power_mode: Mode::Ac,
            max_awake_minutes: DEFAULT_MAX_AWAKE_MINUTES,
        }
    }
}

/// Deterministic Screensaver lifecycle phase (read-only seam consumed by `#404` Buddy roaming).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreensaverPhase {
    /// Normal interactive workspace; human-input idle timer is running.
    #[default]
    Inactive,
    /// Screensaver active; `PreventUserIdleDisplaySleep` requested per `power_mode`.
    Active,
    /// `max_awake_minutes` reached; display assertion released fail-closed until next human input
    /// or manual `screensaver_start` (prevents immediate auto-restart loop).
    AwakeCapReached,
    /// macOS screen locked or display sleeping; display assertion released immediately.
    ScreenLocked,
}

/// How the current Screensaver session was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreensaverTrigger {
    Manual,
    IdleTimeout,
}

/// Why the last Screensaver session stopped or released its display assertion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreensaverStopReason {
    Manual,
    HumanInput,
    MaxAwakeCap,
    ScreenLocked,
    Disabled,
}

/// Pure deterministic Screensaver state machine owned by `MuxRuntime`.
#[derive(Debug, Clone, PartialEq)]
pub struct ScreensaverState {
    pub config: ScreensaverConfig,
    phase: ScreensaverPhase,
    trigger: Option<ScreensaverTrigger>,
    last_stop_reason: Option<ScreensaverStopReason>,
    last_human_input_ms: u64,
    activated_at_ms: Option<u64>,
    screen_locked: bool,
    pointer_anchor: Option<(f64, f64)>,
}

impl ScreensaverState {
    /// Constructs an inactive Screensaver state anchored at monotonic `now_ms`.
    #[must_use]
    pub fn new(now_ms: u64) -> Self {
        Self {
            config: ScreensaverConfig::default(),
            phase: ScreensaverPhase::Inactive,
            trigger: None,
            last_stop_reason: None,
            last_human_input_ms: now_ms,
            activated_at_ms: None,
            screen_locked: false,
            pointer_anchor: None,
        }
    }

    /// Read-only lifecycle phase hook (consumed by `#404` Buddy roaming & biome poof).
    #[must_use]
    pub const fn phase(&self) -> ScreensaverPhase {
        self.phase
    }

    /// Returns `true` iff Screensaver is currently active.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self.phase, ScreensaverPhase::Active)
    }

    /// Returns `true` while macOS screen lock / display sleep is latched.
    #[must_use]
    pub const fn screen_locked(&self) -> bool {
        self.screen_locked
    }

    /// Returns how the active Screensaver run was started, if active.
    #[must_use]
    pub const fn trigger(&self) -> Option<ScreensaverTrigger> {
        self.trigger
    }

    /// Returns the reason for the most recent stop/release transition, if any.
    #[must_use]
    pub const fn last_stop_reason(&self) -> Option<ScreensaverStopReason> {
        self.last_stop_reason
    }

    /// Elapsed milliseconds since the last qualifying human keyboard/pointer input.
    #[must_use]
    pub const fn idle_elapsed_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.last_human_input_ms)
    }

    /// Elapsed milliseconds since the current Screensaver session activated.
    #[must_use]
    pub fn active_elapsed_ms(&self, now_ms: u64) -> Option<u64> {
        self.activated_at_ms
            .map(|started| now_ms.saturating_sub(started))
    }

    /// Returns `true` when `PreventUserIdleDisplaySleep` should be evaluated against `power_mode`.
    /// Independent of `Reduce Motion` and Boring/Fun display mode.
    #[must_use]
    pub const fn display_assertion_desired(&self) -> bool {
        matches!(self.phase, ScreensaverPhase::Active)
            && !self.screen_locked
            && !matches!(self.config.power_mode, Mode::Off)
    }

    /// Returns `true` when background 1s polling should evaluate idle timeout or `max_awake_minutes`.
    #[must_use]
    pub const fn needs_background_poll(&self) -> bool {
        if self.screen_locked {
            return false;
        }
        match self.phase {
            ScreensaverPhase::Active => true,
            ScreensaverPhase::Inactive => {
                self.config.enabled && self.config.idle_minutes.timeout_ms().is_some()
            }
            ScreensaverPhase::AwakeCapReached | ScreensaverPhase::ScreenLocked => false,
        }
    }

    /// Applies updated config and enforces immediate stop/cap transitions if needed.
    /// Returns `true` if `phase` changed.
    pub fn apply_config(&mut self, config: ScreensaverConfig, now_ms: u64) -> bool {
        let mut next = config;
        next.max_awake_minutes = clamp_max_awake_minutes(next.max_awake_minutes);
        self.config = next;
        if !self.config.enabled
            && self.phase == ScreensaverPhase::Active
            && self.trigger == Some(ScreensaverTrigger::IdleTimeout)
        {
            return self.stop(now_ms, ScreensaverStopReason::Disabled);
        }
        self.tick(now_ms)
    }

    /// Starts Screensaver (manual or idle-triggered). Idempotent if already active.
    /// Fail-closed while `screen_locked` is true. Returns `true` iff phase transitioned.
    pub fn start(&mut self, now_ms: u64, trigger: ScreensaverTrigger) -> bool {
        if self.screen_locked {
            self.phase = ScreensaverPhase::ScreenLocked;
            return false;
        }
        if self.phase == ScreensaverPhase::Active {
            return false;
        }
        self.phase = ScreensaverPhase::Active;
        self.trigger = Some(trigger);
        self.last_stop_reason = None;
        self.activated_at_ms = Some(now_ms);
        true
    }

    /// Stops Screensaver and resets the human-input idle timer. Returns `true` iff phase changed.
    pub fn stop(&mut self, now_ms: u64, reason: ScreensaverStopReason) -> bool {
        self.last_human_input_ms = now_ms;
        let was_changed = matches!(
            self.phase,
            ScreensaverPhase::Active | ScreensaverPhase::AwakeCapReached
        );
        if self.screen_locked {
            self.phase = ScreensaverPhase::ScreenLocked;
            self.activated_at_ms = None;
            self.trigger = None;
            self.last_stop_reason = Some(reason);
            return was_changed;
        }
        self.phase = ScreensaverPhase::Inactive;
        self.activated_at_ms = None;
        self.trigger = None;
        if was_changed {
            self.last_stop_reason = Some(reason);
        }
        was_changed
    }

    /// Immediately latches screen-lock / display-sleep state so display assertions drop fail-closed.
    pub fn on_screen_locked(&mut self, now_ms: u64) -> bool {
        self.screen_locked = true;
        self.last_human_input_ms = now_ms;
        let was_active = self.phase == ScreensaverPhase::Active;
        let changed = self.phase != ScreensaverPhase::ScreenLocked;
        self.phase = ScreensaverPhase::ScreenLocked;
        self.activated_at_ms = None;
        self.trigger = None;
        if was_active {
            self.last_stop_reason = Some(ScreensaverStopReason::ScreenLocked);
        }
        changed
    }

    /// Clears screen-lock / display-sleep latch and starts a fresh idle interval from `now_ms`.
    pub fn on_screen_unlocked(&mut self, now_ms: u64) -> bool {
        let was_locked = self.screen_locked || self.phase == ScreensaverPhase::ScreenLocked;
        self.screen_locked = false;
        self.last_human_input_ms = now_ms;
        if self.phase == ScreensaverPhase::ScreenLocked {
            self.phase = ScreensaverPhase::Inactive;
            return true;
        }
        was_locked
    }

    /// Records non-pointer human input (keyboard, click, scroll, drop).
    /// PTY output and background agent RPCs MUST NEVER call this.
    /// Returns `true` iff Screensaver woke / phase changed.
    pub fn record_human_non_pointer_input(&mut self, now_ms: u64) -> bool {
        self.last_human_input_ms = now_ms;
        match self.phase {
            ScreensaverPhase::Active => self.stop(now_ms, ScreensaverStopReason::HumanInput),
            ScreensaverPhase::AwakeCapReached => {
                self.phase = ScreensaverPhase::Inactive;
                true
            }
            ScreensaverPhase::Inactive | ScreensaverPhase::ScreenLocked => false,
        }
    }

    /// Records a discrete pointer action (click/down/up/hold/scroll/drop) and updates the jitter anchor.
    pub fn record_pointer_action(&mut self, x: f64, y: f64, now_ms: u64) -> bool {
        if x.is_finite() && y.is_finite() {
            self.pointer_anchor = Some((x, y));
        }
        self.record_human_non_pointer_input(now_ms)
    }

    /// Records pointer motion, ignoring `<= 2.0px` Euclidean jitter from the anchor point.
    /// Returns `true` iff a deliberate move (`> 2.0px`) woke Screensaver or changed phase.
    pub fn record_pointer_move(&mut self, x: f64, y: f64, now_ms: u64) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        let Some((ax, ay)) = self.pointer_anchor else {
            // Anchor first observed cursor position without false wake/reset on jitter.
            self.pointer_anchor = Some((x, y));
            return false;
        };
        let dx = x - ax;
        let dy = y - ay;
        let dist_sq = dx * dx + dy * dy;
        let threshold_sq = MOUSE_JITTER_THRESHOLD_PX * MOUSE_JITTER_THRESHOLD_PX;
        if dist_sq <= threshold_sq {
            return false;
        }
        self.pointer_anchor = Some((x, y));
        self.record_human_non_pointer_input(now_ms)
    }

    /// Advances pure idle-timeout and `max_awake_minutes` evaluation at monotonic `now_ms`.
    /// Returns `true` iff `phase` transitioned.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        if self.screen_locked {
            let changed = self.phase != ScreensaverPhase::ScreenLocked;
            self.phase = ScreensaverPhase::ScreenLocked;
            self.activated_at_ms = None;
            self.trigger = None;
            return changed;
        }
        match self.phase {
            ScreensaverPhase::Inactive => {
                if !self.config.enabled {
                    return false;
                }
                let Some(timeout_ms) = self.config.idle_minutes.timeout_ms() else {
                    return false;
                };
                if self.idle_elapsed_ms(now_ms) >= timeout_ms {
                    return self.start(now_ms, ScreensaverTrigger::IdleTimeout);
                }
                false
            }
            ScreensaverPhase::Active => {
                if self.config.max_awake_minutes == 0 {
                    return false;
                }
                let cap_ms = self
                    .config
                    .max_awake_minutes
                    .saturating_mul(MS_PER_MINUTE);
                if self.active_elapsed_ms(now_ms).unwrap_or(0) >= cap_ms {
                    self.phase = ScreensaverPhase::AwakeCapReached;
                    self.activated_at_ms = None;
                    self.trigger = None;
                    self.last_stop_reason = Some(ScreensaverStopReason::MaxAwakeCap);
                    return true;
                }
                false
            }
            ScreensaverPhase::AwakeCapReached | ScreensaverPhase::ScreenLocked => false,
        }
    }

    /// Serializes read-only status returned by `mux.screensaver_status` and `mux.status`.
    #[must_use]
    pub fn status_json(
        &self,
        now_ms: u64,
        display_awake_active: bool,
        display_error: Option<&str>,
        has_window: bool,
    ) -> Value {
        json!({
            "phase": self.phase,
            "active": self.is_active(),
            "trigger": self.trigger,
            "stop_reason": self.last_stop_reason,
            "display_awake_active": display_awake_active,
            "display_assertion_desired": self.display_assertion_desired(),
            "display_error": display_error,
            "window": has_window,
            "screen_locked": self.screen_locked,
            "idle_elapsed_ms": self.idle_elapsed_ms(now_ms),
            "active_elapsed_ms": self.active_elapsed_ms(now_ms),
            "config": {
                "enabled": self.config.enabled,
                "idle_minutes": self.config.idle_minutes,
                "power_mode": self.config.power_mode,
                "max_awake_minutes": self.config.max_awake_minutes,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_timeout_tracks_human_input_only_and_ignores_small_mouse_jitter() {
        let mut ss = ScreensaverState::new(1_000);
        assert_eq!(ss.phase(), ScreensaverPhase::Inactive);
        assert_eq!(ss.config.idle_minutes, IdleMinutes::Five);
        assert_eq!(ss.config.power_mode, Mode::Ac);
        assert_eq!(ss.config.max_awake_minutes, 60);

        // Anchor initial pointer at (100, 100) without waking.
        assert!(!ss.record_pointer_move(100.0, 100.0, 2_000));
        // 4m59s elapsed -> still inactive.
        assert!(!ss.tick(1_000 + 299_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Inactive);

        // <= 2px jitter does NOT reset idle timer!
        assert!(!ss.record_pointer_move(102.0, 100.0, 1_000 + 299_500));
        assert!(!ss.record_pointer_move(101.0, 101.0, 1_000 + 299_900));

        // At 5m00s, Screensaver auto-starts.
        assert!(ss.tick(1_000 + 300_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Active);
        assert_eq!(ss.trigger(), Some(ScreensaverTrigger::IdleTimeout));
        assert!(ss.display_assertion_desired());

        // <= 2px mouse jitter while Active does NOT wake Screensaver!
        assert!(!ss.record_pointer_move(101.4, 101.4, 1_000 + 310_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Active);

        // > 2px mouse movement immediately wakes Screensaver.
        assert!(ss.record_pointer_move(102.1, 100.0, 1_000 + 312_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Inactive);
        assert_eq!(ss.last_stop_reason(), Some(ScreensaverStopReason::HumanInput));
        assert!(!ss.display_assertion_desired());
    }

    #[test]
    fn max_awake_cap_releases_fail_closed_without_auto_restart_loop() {
        let mut ss = ScreensaverState::new(0);
        ss.config.max_awake_minutes = 60;
        assert!(ss.start(10_000, ScreensaverTrigger::Manual));
        assert!(ss.display_assertion_desired());

        // 59m59s still active.
        assert!(!ss.tick(10_000 + 59 * 60_000 + 59_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Active);

        // At 60m00s, cap fires and display assertion is no longer desired.
        assert!(ss.tick(10_000 + 60 * 60_000));
        assert_eq!(ss.phase(), ScreensaverPhase::AwakeCapReached);
        assert_eq!(
            ss.last_stop_reason(),
            Some(ScreensaverStopReason::MaxAwakeCap)
        );
        assert!(!ss.display_assertion_desired());

        // Subsequent ticks do NOT auto-restart while still idle!
        assert!(!ss.tick(10_000 + 70 * 60_000));
        assert_eq!(ss.phase(), ScreensaverPhase::AwakeCapReached);

        // Human input returns cleanly to Inactive with a fresh idle timer.
        assert!(ss.record_human_non_pointer_input(10_000 + 75 * 60_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Inactive);
    }

    #[test]
    fn max_awake_zero_means_unlimited() {
        let mut ss = ScreensaverState::new(0);
        ss.config.max_awake_minutes = 0;
        assert!(ss.start(1_000, ScreensaverTrigger::Manual));
        assert!(!ss.tick(1_000 + 24 * 60 * 60_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Active);
        assert!(ss.display_assertion_desired());
    }

    #[test]
    fn screen_lock_releases_immediately_and_blocks_start_until_unlock() {
        let mut ss = ScreensaverState::new(0);
        assert!(ss.start(5_000, ScreensaverTrigger::Manual));
        assert!(ss.on_screen_locked(6_000));
        assert_eq!(ss.phase(), ScreensaverPhase::ScreenLocked);
        assert_eq!(
            ss.last_stop_reason(),
            Some(ScreensaverStopReason::ScreenLocked)
        );
        assert!(!ss.display_assertion_desired());
        assert!(!ss.start(7_000, ScreensaverTrigger::Manual));
        assert!(ss.on_screen_unlocked(8_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Inactive);
        assert!(ss.start(9_000, ScreensaverTrigger::Manual));
        assert_eq!(ss.phase(), ScreensaverPhase::Active);
    }

    #[test]
    fn idle_minutes_parses_strings_and_numbers() {
        assert_eq!(IdleMinutes::from_json_value(&json!("Off")), Some(IdleMinutes::Off));
        assert_eq!(IdleMinutes::from_json_value(&json!(0)), Some(IdleMinutes::Off));
        assert_eq!(IdleMinutes::from_json_value(&json!("2")), Some(IdleMinutes::Two));
        assert_eq!(IdleMinutes::from_json_value(&json!(5)), Some(IdleMinutes::Five));
        assert_eq!(IdleMinutes::from_json_value(&json!("10")), Some(IdleMinutes::Ten));
        assert_eq!(IdleMinutes::from_json_value(&json!(15.0)), Some(IdleMinutes::Fifteen));
        assert_eq!(IdleMinutes::from_json_value(&json!(7)), None);
    }
}
