//! Pure deterministic Screensaver lifecycle and human-input-only idle state machine (`#403`).
//!
//! Tracks human keyboard/pointer activity only (PTY/agent output never resets idle and `<= 2px`
//! mouse jitter is ignored), enforces configurable AC/battery policy + `max_awake_minutes` cap,
//! and exposes read-only phase/transition hooks for `#404` Buddy roaming and biome poof FX.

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

/// Parses `mux.screensaver.max_awake_minutes` from JSON integer or finite non-negative float.
#[must_use]
pub fn parse_max_awake_minutes(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n.min(MAX_AWAKE_MINUTES_LIMIT));
    }
    if let Some(f) = value.as_f64() {
        if f.is_finite() && f >= 0.0 {
            return Some((f.round() as u64).min(MAX_AWAKE_MINUTES_LIMIT));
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
    #[default]
    Inactive,
    Active,
    /// `max_awake_minutes` reached; suppresses auto-restart until human input or manual start.
    AwakeCapReached,
    /// macOS screen locked or display/system asleep; display assertion released immediately.
    ScreenLocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreensaverTrigger {
    Manual,
    IdleTimeout,
}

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
    phase_revision: u64,
    last_transition_ms: u64,
    trigger: Option<ScreensaverTrigger>,
    last_stop_reason: Option<ScreensaverStopReason>,
    last_human_input_ms: u64,
    activated_at_ms: Option<u64>,
    /// Set only by `com.apple.screenIsLocked`; cleared only by `com.apple.screenIsUnlocked`.
    session_locked: bool,
    /// Set by `NSWorkspaceScreensDidSleep`/`WillSleep`; cleared by display/system wake or unlock.
    display_sleeping: bool,
    pointer_anchor: Option<(f64, f64)>,
}

impl ScreensaverState {
    #[must_use]
    pub fn new(now_ms: u64) -> Self {
        Self {
            config: ScreensaverConfig::default(),
            phase: ScreensaverPhase::Inactive,
            phase_revision: 0,
            last_transition_ms: now_ms,
            trigger: None,
            last_stop_reason: None,
            last_human_input_ms: now_ms,
            activated_at_ms: None,
            session_locked: false,
            display_sleeping: false,
            pointer_anchor: None,
        }
    }

    fn set_phase(&mut self, next: ScreensaverPhase, now_ms: u64) -> bool {
        if self.phase != next {
            self.phase = next;
            self.phase_revision = self.phase_revision.saturating_add(1);
            self.last_transition_ms = now_ms;
            true
        } else {
            false
        }
    }

    #[must_use]
    const fn is_blocked(&self) -> bool {
        self.session_locked || self.display_sleeping
    }

    /// Returns `true` while macOS screen lock or display/system sleep holds the display off.
    #[must_use]
    pub const fn is_display_blocked(&self) -> bool {
        self.is_blocked()
    }

    #[must_use]
    pub const fn phase(&self) -> ScreensaverPhase {
        self.phase
    }

    #[must_use]
    pub const fn phase_revision(&self) -> u64 {
        self.phase_revision
    }

    #[must_use]
    pub const fn last_transition_ms(&self) -> u64 {
        self.last_transition_ms
    }

    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self.phase, ScreensaverPhase::Active)
    }

    #[must_use]
    pub const fn trigger(&self) -> Option<ScreensaverTrigger> {
        self.trigger
    }

    #[must_use]
    pub const fn last_stop_reason(&self) -> Option<ScreensaverStopReason> {
        self.last_stop_reason
    }

    #[must_use]
    pub const fn idle_elapsed_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.last_human_input_ms)
    }

    #[must_use]
    pub fn active_elapsed_ms(&self, now_ms: u64) -> Option<u64> {
        self.activated_at_ms
            .map(|started| now_ms.saturating_sub(started))
    }

    /// True when `PreventUserIdleDisplaySleep` should be evaluated against `power_mode`.
    /// Independent of `Reduce Motion` and Boring/Fun display mode.
    #[must_use]
    pub const fn display_assertion_desired(&self) -> bool {
        matches!(self.phase, ScreensaverPhase::Active)
            && !self.is_blocked()
            && !matches!(self.config.power_mode, Mode::Off)
    }

    /// Updates config without advancing idle auto-start (used before explicit manual start).
    pub fn set_config(&mut self, mut config: ScreensaverConfig) {
        config.max_awake_minutes = config.max_awake_minutes.min(MAX_AWAKE_MINUTES_LIMIT);
        self.config = config;
    }

    /// Applies updated config and enforces immediate stop/cap transitions if needed.
    pub fn apply_config(&mut self, config: ScreensaverConfig, now_ms: u64) -> bool {
        self.set_config(config);
        if !self.config.enabled
            && self.phase == ScreensaverPhase::Active
            && self.trigger == Some(ScreensaverTrigger::IdleTimeout)
        {
            return self.stop(now_ms, ScreensaverStopReason::Disabled);
        }
        self.tick(now_ms)
    }

    /// Starts Screensaver (manual or idle-triggered). Idempotent if already active; fail-closed
    /// while screen is locked or sleeping.
    pub fn start(&mut self, now_ms: u64, trigger: ScreensaverTrigger) -> bool {
        if self.is_blocked() {
            let _ = self.set_phase(ScreensaverPhase::ScreenLocked, now_ms);
            return false;
        }
        if self.phase == ScreensaverPhase::Active {
            return false;
        }
        self.trigger = Some(trigger);
        self.last_stop_reason = None;
        self.activated_at_ms = Some(now_ms);
        self.set_phase(ScreensaverPhase::Active, now_ms)
    }

    /// Stops Screensaver and resets the human-input idle timer.
    pub fn stop(&mut self, now_ms: u64, reason: ScreensaverStopReason) -> bool {
        self.last_human_input_ms = now_ms;
        if self.is_blocked() {
            return false;
        }
        let was_changed = matches!(
            self.phase,
            ScreensaverPhase::Active | ScreensaverPhase::AwakeCapReached
        );
        self.activated_at_ms = None;
        self.trigger = None;
        if was_changed {
            self.last_stop_reason = Some(reason);
        }
        self.set_phase(ScreensaverPhase::Inactive, now_ms)
    }

    fn latch_blocked(&mut self, now_ms: u64) -> bool {
        self.last_human_input_ms = now_ms;
        let was_active = self.phase == ScreensaverPhase::Active;
        self.activated_at_ms = None;
        self.trigger = None;
        if was_active {
            self.last_stop_reason = Some(ScreensaverStopReason::ScreenLocked);
        }
        self.set_phase(ScreensaverPhase::ScreenLocked, now_ms)
    }

    /// Latches `com.apple.screenIsLocked` (cleared only by `on_screen_unlocked`).
    pub fn on_screen_locked(&mut self, now_ms: u64) -> bool {
        self.session_locked = true;
        self.latch_blocked(now_ms)
    }

    /// Clears `com.apple.screenIsLocked` (and any display-sleep latch) and starts a fresh idle window.
    pub fn on_screen_unlocked(&mut self, now_ms: u64) -> bool {
        self.session_locked = false;
        self.display_sleeping = false;
        self.last_human_input_ms = now_ms;
        if self.phase == ScreensaverPhase::ScreenLocked {
            return self.set_phase(ScreensaverPhase::Inactive, now_ms);
        }
        false
    }

    /// Latches macOS display/system sleep (`NSWorkspaceScreensDidSleep`/`WillSleep`).
    pub fn on_display_slept(&mut self, now_ms: u64) -> bool {
        self.display_sleeping = true;
        self.latch_blocked(now_ms)
    }

    /// Clears display/system sleep latch. Keeps `ScreenLocked` intact if `session_locked` is still set.
    pub fn on_display_woke(&mut self, now_ms: u64) -> bool {
        self.display_sleeping = false;
        self.last_human_input_ms = now_ms;
        if !self.session_locked && self.phase == ScreensaverPhase::ScreenLocked {
            return self.set_phase(ScreensaverPhase::Inactive, now_ms);
        }
        false
    }

    /// Records non-pointer human input (press/intent events only; PTY output never calls this).
    pub fn record_human_non_pointer_input(&mut self, now_ms: u64) -> bool {
        self.last_human_input_ms = now_ms;
        match self.phase {
            ScreensaverPhase::Active => self.stop(now_ms, ScreensaverStopReason::HumanInput),
            ScreensaverPhase::AwakeCapReached => {
                self.set_phase(ScreensaverPhase::Inactive, now_ms)
            }
            ScreensaverPhase::Inactive | ScreensaverPhase::ScreenLocked => false,
        }
    }

    /// Updates pointer jitter anchor without waking an active Screensaver (used for `PointerUp`).
    pub fn update_pointer_anchor(&mut self, x: f64, y: f64) {
        if x.is_finite() && y.is_finite() {
            self.pointer_anchor = Some((x, y));
        }
    }

    /// Records a discrete pointer press/scroll/drop action and updates the jitter anchor.
    pub fn record_pointer_action(&mut self, x: f64, y: f64, now_ms: u64) -> bool {
        self.update_pointer_anchor(x, y);
        self.record_human_non_pointer_input(now_ms)
    }

    /// Records pointer motion, ignoring `<= 2.0px` Euclidean jitter from the anchor point.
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

    /// Advances idle-timeout and `max_awake_minutes` evaluation at monotonic `now_ms`.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        if self.is_blocked() {
            self.activated_at_ms = None;
            self.trigger = None;
            return self.set_phase(ScreensaverPhase::ScreenLocked, now_ms);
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
                let cap_ms = self.config.max_awake_minutes.saturating_mul(MS_PER_MINUTE);
                if self.active_elapsed_ms(now_ms).unwrap_or(0) >= cap_ms {
                    self.activated_at_ms = None;
                    self.trigger = None;
                    self.last_stop_reason = Some(ScreensaverStopReason::MaxAwakeCap);
                    return self.set_phase(ScreensaverPhase::AwakeCapReached, now_ms);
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
            "phase_revision": self.phase_revision,
            "active": self.is_active(),
            "trigger": self.trigger,
            "stop_reason": self.last_stop_reason,
            "display_awake_active": display_awake_active,
            "display_assertion_desired": self.display_assertion_desired(),
            "display_error": display_error,
            "window": has_window,
            "screen_locked": self.is_blocked(),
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

        assert!(!ss.record_pointer_move(100.0, 100.0, 2_000));
        assert!(!ss.tick(1_000 + 299_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Inactive);

        assert!(!ss.record_pointer_move(102.0, 100.0, 1_000 + 299_500));
        assert!(!ss.record_pointer_move(101.0, 101.0, 1_000 + 299_900));

        assert!(ss.tick(1_000 + 300_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Active);
        assert_eq!(ss.phase_revision(), 1);
        assert_eq!(ss.trigger(), Some(ScreensaverTrigger::IdleTimeout));
        assert!(ss.display_assertion_desired());

        assert!(!ss.record_pointer_move(101.4, 101.4, 1_000 + 310_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Active);

        assert!(ss.record_pointer_move(102.1, 100.0, 1_000 + 312_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Inactive);
        assert_eq!(ss.phase_revision(), 2);
        assert_eq!(ss.last_stop_reason(), Some(ScreensaverStopReason::HumanInput));
        assert!(!ss.display_assertion_desired());
    }

    #[test]
    fn max_awake_cap_releases_fail_closed_without_auto_restart_loop() {
        let mut ss = ScreensaverState::new(0);
        ss.config.max_awake_minutes = 60;
        assert!(ss.start(10_000, ScreensaverTrigger::Manual));
        assert!(ss.display_assertion_desired());

        assert!(!ss.tick(10_000 + 59 * 60_000 + 59_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Active);

        assert!(ss.tick(10_000 + 60 * 60_000));
        assert_eq!(ss.phase(), ScreensaverPhase::AwakeCapReached);
        assert_eq!(
            ss.last_stop_reason(),
            Some(ScreensaverStopReason::MaxAwakeCap)
        );
        assert!(!ss.display_assertion_desired());

        assert!(!ss.tick(10_000 + 70 * 60_000));
        assert_eq!(ss.phase(), ScreensaverPhase::AwakeCapReached);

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
    fn lock_survives_display_wake_until_explicit_unlock_and_stop_preserves_reason() {
        let mut ss = ScreensaverState::new(0);
        assert!(ss.start(5_000, ScreensaverTrigger::Manual));
        assert!(ss.on_screen_locked(6_000));
        assert_eq!(ss.phase(), ScreensaverPhase::ScreenLocked);
        assert_eq!(
            ss.last_stop_reason(),
            Some(ScreensaverStopReason::ScreenLocked)
        );
        assert!(!ss.display_assertion_desired());

        assert!(!ss.on_display_slept(7_000));
        assert!(!ss.on_display_woke(8_000));
        assert_eq!(ss.phase(), ScreensaverPhase::ScreenLocked);
        assert!(!ss.start(9_000, ScreensaverTrigger::Manual));
        assert!(!ss.stop(9_500, ScreensaverStopReason::Manual));
        assert_eq!(
            ss.last_stop_reason(),
            Some(ScreensaverStopReason::ScreenLocked)
        );

        assert!(ss.on_screen_unlocked(10_000));
        assert_eq!(ss.phase(), ScreensaverPhase::Inactive);
        assert!(ss.start(11_000, ScreensaverTrigger::Manual));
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
