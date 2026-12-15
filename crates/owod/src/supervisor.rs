//! Component supervision: relaunch crashed or missing `keep_alive` / `run_at_load` components
//! with exponential backoff, giving up at [`CRASH_LOOP_THRESHOLD`] launches per crash window.
//!
//! Pure state machine driven by an injected monotonic `now_ms`; the reactor performs launches.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::registry::{CRASH_LOOP_THRESHOLD, CRASH_LOOP_WINDOW_MS};

/// Default wait for a component to register on its own before owod launches it.
pub const DEFAULT_SUPERVISE_GRACE_MS: u64 = 5_000;
/// Default first relaunch delay; doubles per recent launch.
pub const DEFAULT_RELAUNCH_BACKOFF_BASE_MS: u64 = 1_000;
/// Upper bound on a single relaunch delay.
pub const MAX_RELAUNCH_BACKOFF_MS: u64 = 30_000;

/// Supervisor timing knobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisorConfig {
    pub grace_ms: u64,
    pub backoff_base_ms: u64,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            grace_ms: DEFAULT_SUPERVISE_GRACE_MS,
            backoff_base_ms: DEFAULT_RELAUNCH_BACKOFF_BASE_MS,
        }
    }
}

/// Supervision state reported in `service.health` `supervised[]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisionStatus {
    /// Registered and online.
    Running,
    /// Offline with a launch or registration check scheduled.
    Pending,
    /// Offline with nothing scheduled (owod has not seen it yet or it exited before boot arm).
    Missing,
    /// Stopped on purpose via `service.stop`; never relaunched.
    Stopped,
    /// Gave up after a crash loop; needs `service.start` or `owo doctor --fix`.
    Degraded,
}

/// One supervised component's status in `service.health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisedComponentStatus {
    pub service_id: String,
    pub status: SupervisionStatus,
    pub recent_launches: usize,
}

#[derive(Debug, Default)]
struct Entry {
    due_ms: Option<u64>,
    launches: VecDeque<u64>,
    stopped: bool,
    degraded: bool,
}

/// Outcome of [`Supervisor::take_due`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DueActions {
    /// Components to launch now.
    pub launch: Vec<String>,
    /// Components that just crossed the crash-loop threshold.
    pub degraded: Vec<String>,
}

/// Deterministic supervisor state machine.
#[derive(Debug)]
pub struct Supervisor {
    config: SupervisorConfig,
    entries: BTreeMap<String, Entry>,
}

impl Supervisor {
    #[must_use]
    pub const fn new(config: SupervisorConfig) -> Self {
        Self {
            config,
            entries: BTreeMap::new(),
        }
    }

    /// Schedules a registration check `grace_ms` after boot for each supervised component.
    pub fn arm_boot<I: IntoIterator<Item = String>>(&mut self, service_ids: I, now_ms: u64) {
        let due = now_ms.saturating_add(self.config.grace_ms);
        for id in service_ids {
            let entry = self.entries.entry(id).or_default();
            if !entry.stopped && !entry.degraded {
                entry.due_ms = Some(due);
            }
        }
    }

    /// Records an unclean exit of a supervised component and schedules a backoff relaunch.
    pub fn on_crash(&mut self, service_id: &str, now_ms: u64) {
        let base = self.config.backoff_base_ms;
        let entry = self.entries.entry(service_id.to_owned()).or_default();
        if entry.stopped || entry.degraded {
            return;
        }
        prune(&mut entry.launches, now_ms);
        entry.due_ms = Some(now_ms.saturating_add(backoff_ms(base, entry.launches.len())));
    }

    /// Marks a component stopped on purpose (`service.stop`); it is not relaunched.
    pub fn on_stop(&mut self, service_id: &str) {
        let entry = self.entries.entry(service_id.to_owned()).or_default();
        entry.stopped = true;
        entry.due_ms = None;
    }

    /// Clears stopped/degraded state after an explicit `service.start`.
    pub fn on_start(&mut self, service_id: &str) {
        if let Some(entry) = self.entries.get_mut(service_id) {
            *entry = Entry::default();
        }
    }

    /// Earliest scheduled check, if any.
    #[must_use]
    pub fn next_due_ms(&self) -> Option<u64> {
        self.entries.values().filter_map(|e| e.due_ms).min()
    }

    /// Resolves every check due at `now_ms`. `is_online` reports live registration and
    /// `registry_degraded` reports the registry's own crash-loop verdict.
    pub fn take_due(
        &mut self,
        now_ms: u64,
        is_online: impl Fn(&str) -> bool,
        registry_degraded: impl Fn(&str) -> bool,
    ) -> DueActions {
        let config = self.config;
        let mut out = DueActions::default();
        for (id, entry) in &mut self.entries {
            if !entry.due_ms.is_some_and(|due| due <= now_ms) {
                continue;
            }
            entry.due_ms = None;
            if entry.stopped || entry.degraded || is_online(id) {
                continue;
            }
            prune(&mut entry.launches, now_ms);
            if entry.launches.len() >= CRASH_LOOP_THRESHOLD || registry_degraded(id) {
                entry.degraded = true;
                out.degraded.push(id.clone());
                continue;
            }
            let backoff = backoff_ms(config.backoff_base_ms, entry.launches.len());
            entry.launches.push_back(now_ms);
            // Re-check after the launch: a component that never registers is retried.
            entry.due_ms = Some(
                now_ms
                    .saturating_add(config.grace_ms)
                    .saturating_add(backoff),
            );
            out.launch.push(id.clone());
        }
        out
    }

    /// Status of every tracked component.
    #[must_use]
    pub fn statuses(&self, is_online: impl Fn(&str) -> bool) -> Vec<SupervisedComponentStatus> {
        self.entries
            .iter()
            .map(|(id, e)| SupervisedComponentStatus {
                service_id: id.clone(),
                status: if is_online(id) {
                    SupervisionStatus::Running
                } else if e.stopped {
                    SupervisionStatus::Stopped
                } else if e.degraded {
                    SupervisionStatus::Degraded
                } else if e.due_ms.is_some() {
                    SupervisionStatus::Pending
                } else {
                    SupervisionStatus::Missing
                },
                recent_launches: e.launches.len(),
            })
            .collect()
    }
}

fn prune(launches: &mut VecDeque<u64>, now_ms: u64) {
    while launches
        .front()
        .is_some_and(|&t| now_ms.saturating_sub(t) > CRASH_LOOP_WINDOW_MS)
    {
        launches.pop_front();
    }
}

fn backoff_ms(base_ms: u64, recent_launches: usize) -> u64 {
    let shift = u32::try_from(recent_launches.min(16)).unwrap_or(16);
    base_ms
        .saturating_mul(1u64 << shift)
        .min(MAX_RELAUNCH_BACKOFF_MS.max(base_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CFG: SupervisorConfig = SupervisorConfig {
        grace_ms: 100,
        backoff_base_ms: 10,
    };

    fn offline(_: &str) -> bool {
        false
    }

    #[test]
    fn boot_launches_missing_component_after_grace_only() {
        let mut sup = Supervisor::new(CFG);
        sup.arm_boot(["auth".to_owned()], 0);
        assert!(sup.take_due(99, offline, offline).launch.is_empty());
        assert_eq!(sup.take_due(100, offline, offline).launch, vec!["auth"]);
    }

    #[test]
    fn boot_skips_component_that_registered_within_grace() {
        let mut sup = Supervisor::new(CFG);
        sup.arm_boot(["auth".to_owned()], 0);
        assert_eq!(sup.take_due(100, |_| true, offline), DueActions::default());
        assert_eq!(sup.next_due_ms(), None);
    }

    #[test]
    fn crash_relaunch_backoff_doubles_then_gives_up_at_threshold() {
        let mut sup = Supervisor::new(CFG);
        let mut now = 0;
        let mut delays = Vec::new();
        for _ in 0..CRASH_LOOP_THRESHOLD {
            sup.on_crash("auth", now);
            let due = sup.next_due_ms().unwrap_or(u64::MAX);
            delays.push(due - now);
            now = due;
            assert_eq!(sup.take_due(now, offline, offline).launch, vec!["auth"]);
        }
        assert_eq!(delays, vec![10, 20, 40, 80, 160]);
        sup.on_crash("auth", now);
        let due = sup.next_due_ms().unwrap_or(u64::MAX);
        let acts = sup.take_due(due, offline, offline);
        assert!(acts.launch.is_empty());
        assert_eq!(acts.degraded, vec!["auth"]);
        sup.on_crash("auth", due);
        assert_eq!(
            sup.next_due_ms(),
            None,
            "degraded component is never rescheduled"
        );
        assert_eq!(sup.statuses(offline)[0].status, SupervisionStatus::Degraded);
    }

    #[test]
    fn registry_degraded_verdict_stops_relaunch() {
        let mut sup = Supervisor::new(CFG);
        sup.on_crash("auth", 0);
        let acts = sup.take_due(10, offline, |_| true);
        assert_eq!(acts.degraded, vec!["auth"]);
    }

    #[test]
    fn launch_that_never_registers_is_retried_and_bounded() {
        let mut sup = Supervisor::new(CFG);
        sup.arm_boot(["auth".to_owned()], 0);
        let mut launches = 0;
        let mut degraded = Vec::new();
        while let Some(due) = sup.next_due_ms() {
            let acts = sup.take_due(due, offline, offline);
            launches += acts.launch.len();
            degraded.extend(acts.degraded);
        }
        assert_eq!(launches, CRASH_LOOP_THRESHOLD);
        assert_eq!(degraded, vec!["auth"]);
    }

    #[test]
    fn stop_suppresses_and_start_clears() {
        let mut sup = Supervisor::new(CFG);
        sup.on_crash("auth", 0);
        sup.on_stop("auth");
        sup.on_crash("auth", 1);
        assert_eq!(sup.next_due_ms(), None);
        assert_eq!(sup.statuses(offline)[0].status, SupervisionStatus::Stopped);
        sup.on_start("auth");
        sup.on_crash("auth", 2);
        assert_eq!(sup.next_due_ms(), Some(12));
    }

    #[test]
    fn launches_outside_crash_window_are_forgotten() {
        let mut sup = Supervisor::new(CFG);
        sup.on_crash("auth", 0);
        let _ = sup.take_due(10, offline, offline);
        sup.on_crash("auth", 10 + CRASH_LOOP_WINDOW_MS + 1);
        assert_eq!(sup.next_due_ms(), Some(10 + CRASH_LOOP_WINDOW_MS + 1 + 10));
    }
}
