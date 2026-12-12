//! Bounded declarative JSON FSM prop runtime (`owo.prop-pack.v1`, e.g. `temple-brazier`).
//!
//! Zero scripts, zero RCE: enforces `max_transitions_per_sec`, per-trigger `cooldown_ms`,
//! and deterministic `Clock`-driven `auto_next` timers.

use std::collections::{BTreeMap, VecDeque};

use owo_packs::{PropPack, PropTriggerEvent};
use serde::{Deserialize, Serialize};

use crate::error::BuddyError;

/// Default transition ceiling when a prop omits `max_transitions_per_sec`.
pub const DEFAULT_MAX_TRANSITIONS_PER_SEC: u32 = 10;

/// Snapshot of a prop FSM's current state (included in bounded `StateTable` projection).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropStateSnapshot {
    pub prop_id: String,
    pub state: String,
    pub animation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quip: Option<String>,
    pub transitions: u64,
}

/// Emitted whenever a declarative prop FSM changes state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropTransition {
    pub prop_id: String,
    pub from_state: String,
    pub to_state: String,
    pub animation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_cue: Option<String>,
    pub automatic: bool,
}

/// Runtime instance of one validated [`PropPack`] bounded FSM.
#[derive(Debug, Clone)]
pub struct PropFsm {
    pack: PropPack,
    current_state: String,
    state_entered_ms: u64,
    last_trigger_fired_ms: BTreeMap<usize, u64>,
    recent_transition_ms: VecDeque<u64>,
    total_transitions: u64,
}

impl PropFsm {
    /// Creates a new FSM initialized at `pack.initial_state` at monotonic `now_ms`.
    pub fn new(pack: PropPack, now_ms: u64) -> Result<Self, BuddyError> {
        if !pack.states.contains_key(&pack.initial_state) {
            return Err(BuddyError::PackValidation(format!(
                "prop '{}' initial_state '{}' missing from states",
                pack.id, pack.initial_state
            )));
        }
        let initial = pack.initial_state.clone();
        Ok(Self {
            pack,
            current_state: initial,
            state_entered_ms: now_ms,
            last_trigger_fired_ms: BTreeMap::new(),
            recent_transition_ms: VecDeque::new(),
            total_transitions: 0,
        })
    }

    #[must_use]
    pub const fn pack(&self) -> &PropPack {
        &self.pack
    }

    #[must_use]
    pub fn current_state(&self) -> &str {
        &self.current_state
    }

    #[must_use]
    pub fn snapshot(&self) -> PropStateSnapshot {
        let state_def = self.pack.states.get(&self.current_state);
        PropStateSnapshot {
            prop_id: self.pack.id.clone(),
            state: self.current_state.clone(),
            animation: state_def
                .map(|s| s.animation.clone())
                .unwrap_or_default(),
            quip: state_def.and_then(|s| s.quip.clone()),
            transitions: self.total_transitions,
        }
    }

    /// Evaluates a discrete trigger event (`tap`, `double_tap`, `build_green`, etc.) at `now_ms`.
    pub fn handle_event(
        &mut self,
        event: PropTriggerEvent,
        now_ms: u64,
    ) -> Option<PropTransition> {
        // Prefer exact-state trigger matches before wildcard `*` triggers.
        let matched_idx = self
            .pack
            .triggers
            .iter()
            .enumerate()
            .find(|(_, t)| t.event == event && t.from == self.current_state)
            .or_else(|| {
                self.pack
                    .triggers
                    .iter()
                    .enumerate()
                    .find(|(_, t)| t.event == event && t.from == "*")
            })
            .map(|(idx, _)| idx)?;

        let trigger = self.pack.triggers.get(matched_idx)?;
        let cooldown_ms = trigger.cooldown_ms;
        let target = trigger.to.clone();
        let trigger_audio = trigger.audio_cue.clone();

        if let Some(cd) = cooldown_ms {
            if let Some(&last_ms) = self.last_trigger_fired_ms.get(&matched_idx) {
                if now_ms.saturating_sub(last_ms) < cd {
                    return None;
                }
            }
        }
        if !self.check_rate_limit(now_ms) {
            return None;
        }

        let transition = self.apply_transition(&target, trigger_audio, now_ms, false)?;
        self.last_trigger_fired_ms.insert(matched_idx, now_ms);
        Some(transition)
    }

    /// Evaluates any pending `auto_next` timeout for the current state at monotonic `now_ms`.
    pub fn tick(&mut self, now_ms: u64) -> Option<PropTransition> {
        let (target, after_ms) = {
            let auto = self
                .pack
                .states
                .get(&self.current_state)
                .and_then(|s| s.auto_next.as_ref())?;
            (auto.to.clone(), auto.after_ms)
        };
        if now_ms.saturating_sub(self.state_entered_ms) < after_ms {
            return None;
        }
        if !self.check_rate_limit(now_ms) {
            return None;
        }
        self.apply_transition(&target, None, now_ms, true)
    }

    fn check_rate_limit(&mut self, now_ms: u64) -> bool {
        let max_rate = self
            .pack
            .max_transitions_per_sec
            .unwrap_or(DEFAULT_MAX_TRANSITIONS_PER_SEC)
            .clamp(1, 20) as usize;
        while let Some(&ts) = self.recent_transition_ms.front() {
            if now_ms.saturating_sub(ts) >= 1_000 {
                let _ = self.recent_transition_ms.pop_front();
            } else {
                break;
            }
        }
        self.recent_transition_ms.len() < max_rate
    }

    fn apply_transition(
        &mut self,
        target: &str,
        trigger_audio_cue: Option<String>,
        now_ms: u64,
        automatic: bool,
    ) -> Option<PropTransition> {
        let next_state_def = self.pack.states.get(target)?;
        let from_state = self.current_state.clone();
        let to_state = target.to_owned();
        let animation = next_state_def.animation.clone();
        let quip = next_state_def.quip.clone();
        let audio_cue = trigger_audio_cue.or_else(|| next_state_def.audio_cue.clone());

        self.current_state = to_state.clone();
        self.state_entered_ms = now_ms;
        self.recent_transition_ms.push_back(now_ms);
        self.total_transitions = self.total_transitions.saturating_add(1);

        Some(PropTransition {
            prop_id: self.pack.id.clone(),
            from_state,
            to_state,
            animation,
            quip,
            audio_cue,
            automatic,
        })
    }
}

/// Parses a snake_case `PropTriggerEvent` wire string.
pub fn parse_prop_trigger_event(raw: &str) -> Result<PropTriggerEvent, BuddyError> {
    match raw {
        "tap" => Ok(PropTriggerEvent::Tap),
        "double_tap" => Ok(PropTriggerEvent::DoubleTap),
        "hover" => Ok(PropTriggerEvent::Hover),
        "buddy_arrive" => Ok(PropTriggerEvent::BuddyArrive),
        "buddy_depart" => Ok(PropTriggerEvent::BuddyDepart),
        "timer" => Ok(PropTriggerEvent::Timer),
        "macro_fire" => Ok(PropTriggerEvent::MacroFire),
        "build_green" => Ok(PropTriggerEvent::BuildGreen),
        "build_fail" => Ok(PropTriggerEvent::BuildFail),
        other => Err(BuddyError::InvalidParams(format!(
            "unknown prop trigger event '{other}'"
        ))),
    }
}
