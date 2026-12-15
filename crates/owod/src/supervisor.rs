//! Pure, deterministic component supervision state machine for `owod` (#306).
//!
//! Tracks launchable components declaring `keep_alive` or `run_at_load`, scheduling boot-grace
//! launches, exponential backoff relaunches on unexpected exits, and crash-loop degradation
//! without performing any I/O or wall-clock reads.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::registry::{CRASH_LOOP_THRESHOLD, CRASH_LOOP_WINDOW_MS};

/// Default boot grace period before launching missing supervised components (`5s`).
pub const DEFAULT_SUPERVISOR_BOOT_GRACE_MS: u64 = 5_000;

/// Default initial relaunch backoff delay after a crash (`1s`).
pub const DEFAULT_SUPERVISOR_BASE_BACKOFF_MS: u64 = 1_000;

/// Default maximum exponential relaunch backoff delay (`30s`).
pub const DEFAULT_SUPERVISOR_MAX_BACKOFF_MS: u64 = 30_000;

/// Tuning parameters for [`Supervisor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisorConfig {
    pub boot_grace_ms: u64,
    pub base_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub crash_loop_threshold: usize,
    pub crash_loop_window_ms: u64,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            boot_grace_ms: DEFAULT_SUPERVISOR_BOOT_GRACE_MS,
            base_backoff_ms: DEFAULT_SUPERVISOR_BASE_BACKOFF_MS,
            max_backoff_ms: DEFAULT_SUPERVISOR_MAX_BACKOFF_MS,
            crash_loop_threshold: CRASH_LOOP_THRESHOLD,
            crash_loop_window_ms: CRASH_LOOP_WINDOW_MS,
        }
    }
}

/// Wire status reported for a supervised component in `service.health`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisedStatus {
    Online,
    Pending,
    Missing,
    Stopped,
    Degraded,
}

/// Per-component supervision health snapshot returned in `service.health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisedComponentHealth {
    pub service_id: String,
    pub status: SupervisedStatus,
    pub recent_launches: usize,
}

/// Action produced by [`Supervisor`] transitions for the hub reactor to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorAction {
    /// Launch `service_id` via the hub's cold-start launcher.
    Launch { service_id: String, attempt: usize },
    /// Component reached `crash_loop_threshold` launches within the window and will not be
    /// relaunched until explicitly started (`service.start` / `owo doctor --fix`).
    Degraded {
        service_id: String,
        recent_launches: usize,
    },
}

/// Supervision activation policy for a launchable component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisionMode {
    /// Launch after `boot_grace_ms` if offline at boot, and relaunch on unexpected disconnect.
    Eager,
    /// Stay lazy until the component registers online or is explicitly started; once active,
    /// relaunch on unexpected disconnect until cleanly stopped.
    OnDemand,
}

#[derive(Debug, Clone, Default)]
struct ComponentEntry {
    on_demand: bool,
    active: bool,
    next_due_ms: Option<u64>,
    recent_launches_ms: VecDeque<u64>,
    stopped: bool,
    degraded: bool,
}

/// Pure, clock-injected supervisor state machine for `keep_alive` / `run_at_load` components.
#[derive(Debug, Clone)]
pub struct Supervisor {
    config: SupervisorConfig,
    entries: BTreeMap<String, ComponentEntry>,
}

impl Supervisor {
    /// Creates an empty supervisor with the given configuration.
    #[must_use]
    pub fn new(config: SupervisorConfig) -> Self {
        Self {
            config,
            entries: BTreeMap::new(),
        }
    }

    /// Returns the active [`SupervisorConfig`].
    #[must_use]
    pub const fn config(&self) -> SupervisorConfig {
        self.config
    }

    /// Returns `true` when `service_id` is currently tracked as a supervised component.
    #[must_use]
    pub fn is_supervised(&self, service_id: &str) -> bool {
        self.entries.contains_key(service_id)
    }

    /// Reconciles the tracked eager supervised set against discovered manifests, removing retired
    /// components and arming newly discovered offline components at `now_ms + boot_grace_ms`.
    pub fn sync_supervised<I, F>(&mut self, supervised_ids: I, is_online: F, now_ms: u64)
    where
        I: IntoIterator<Item = String>,
        F: Fn(&str) -> bool,
    {
        self.sync_components(
            supervised_ids
                .into_iter()
                .map(|id| (id, SupervisionMode::Eager)),
            is_online,
            now_ms,
        );
    }

    /// Reconciles both eager and on-demand supervisable components against discovered manifests.
    ///
    /// Eager components missing at boot are armed at `now_ms + boot_grace_ms`. On-demand
    /// components stay lazy (`active = false`, `next_due_ms = None`) unless already online, and
    /// become crash-supervised once they register online or are explicitly started.
    pub fn sync_components<I, F>(&mut self, components: I, is_online: F, now_ms: u64)
    where
        I: IntoIterator<Item = (String, SupervisionMode)>,
        F: Fn(&str) -> bool,
    {
        let desired: BTreeMap<String, SupervisionMode> = components.into_iter().collect();
        self.entries.retain(|id, _| desired.contains_key(id));
        let boot_due = now_ms.saturating_add(self.config.boot_grace_ms);
        for (id, mode) in desired {
            let on_demand = mode == SupervisionMode::OnDemand;
            match self.entries.get_mut(&id) {
                Some(entry) => {
                    entry.on_demand = on_demand;
                    if !on_demand && !entry.active {
                        entry.active = true;
                        if !entry.stopped && !entry.degraded && !is_online(&id) {
                            entry.next_due_ms = Some(boot_due);
                        }
                    } else if on_demand && !entry.active && is_online(&id) {
                        entry.active = true;
                    }
                }
                None => {
                    let online = is_online(&id);
                    let active = !on_demand || online;
                    let next_due_ms = (!on_demand && !online).then_some(boot_due);
                    self.entries.insert(
                        id,
                        ComponentEntry {
                            on_demand,
                            active,
                            next_due_ms,
                            recent_launches_ms: VecDeque::new(),
                            stopped: false,
                            degraded: false,
                        },
                    );
                }
            }
        }
    }

    /// Computes exponential backoff (`base * 2^prior_launches`), capped at `max_backoff_ms`.
    #[must_use]
    pub fn backoff_ms(&self, prior_launches: usize) -> u64 {
        if self.config.base_backoff_ms == 0 || self.config.max_backoff_ms == 0 {
            return 0;
        }
        let shift = u32::try_from(prior_launches).unwrap_or(u32::MAX).min(63);
        let factor = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
        self.config
            .base_backoff_ms
            .saturating_mul(factor)
            .min(self.config.max_backoff_ms)
    }

    /// Records that `service_id` registered online, activating crash supervision for on-demand
    /// components, cancelling any pending launch timer, and clearing stopped/degraded flags.
    pub fn on_online(&mut self, service_id: &str) {
        let Some(entry) = self.entries.get_mut(service_id) else {
            return;
        };
        entry.active = true;
        entry.next_due_ms = None;
        entry.stopped = false;
        entry.degraded = false;
    }

    /// Records an intentional `service.stop` on a supervised component so it will not be
    /// relaunched until explicitly started again. Ignored for unsupervised services.
    pub fn on_stop(&mut self, service_id: &str) {
        let Some(entry) = self.entries.get_mut(service_id) else {
            return;
        };
        entry.stopped = true;
        entry.degraded = false;
        entry.next_due_ms = None;
    }

    /// Records an explicit `service.start` on a supervised component, activating on-demand
    /// supervision and clearing stopped/degraded state and the prior launch window while arming
    /// a re-check at `now_ms + boot_grace_ms` so a failed manual start does not silently end
    /// supervision.
    pub fn on_start(&mut self, service_id: &str, now_ms: u64) {
        let Some(entry) = self.entries.get_mut(service_id) else {
            return;
        };
        entry.active = true;
        entry.stopped = false;
        entry.degraded = false;
        entry.recent_launches_ms.clear();
        entry.next_due_ms = Some(now_ms.saturating_add(self.config.boot_grace_ms));
    }

    /// Records an unexpected disconnect, exit, or hung eviction of `service_id`.
    ///
    /// Schedules a backoff relaunch unless the component is unsupervised, inactive (never-started
    /// on-demand), intentionally stopped, already degraded, or has reached `crash_loop_threshold`
    /// launches within the window (in which case it transitions to `Degraded` and returns
    /// [`SupervisorAction::Degraded`]).
    pub fn on_crash(&mut self, service_id: &str, now_ms: u64) -> Option<SupervisorAction> {
        let window_ms = self.config.crash_loop_window_ms;
        let threshold = self.config.crash_loop_threshold;
        let prior_launches = {
            let entry = self.entries.get_mut(service_id)?;
            if !entry.active || entry.stopped || entry.degraded {
                return None;
            }
            prune_old_launches(&mut entry.recent_launches_ms, now_ms, window_ms);
            if entry.recent_launches_ms.len() >= threshold {
                entry.degraded = true;
                entry.next_due_ms = None;
                return Some(SupervisorAction::Degraded {
                    service_id: service_id.to_owned(),
                    recent_launches: entry.recent_launches_ms.len(),
                });
            }
            entry.recent_launches_ms.len()
        };
        let delay = self.backoff_ms(prior_launches);
        if let Some(entry) = self.entries.get_mut(service_id) {
            entry.next_due_ms = Some(now_ms.saturating_add(delay));
        }
        None
    }

    /// Evaluates all supervised components whose deadline has expired at `now_ms`.
    pub fn poll_due<F>(&mut self, now_ms: u64, is_online: F) -> Vec<SupervisorAction>
    where
        F: Fn(&str) -> bool,
    {
        let window_ms = self.config.crash_loop_window_ms;
        let threshold = self.config.crash_loop_threshold;
        let boot_grace_ms = self.config.boot_grace_ms;
        let mut actions = Vec::new();
        let due_ids: Vec<String> = self
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                let due = entry.next_due_ms?;
                (now_ms >= due).then(|| id.clone())
            })
            .collect();

        for service_id in due_ids {
            if is_online(&service_id) {
                if let Some(entry) = self.entries.get_mut(&service_id) {
                    entry.next_due_ms = None;
                }
                continue;
            }
            let next_attempt = {
                let Some(entry) = self.entries.get_mut(&service_id) else {
                    continue;
                };
                if !entry.active || entry.stopped || entry.degraded {
                    entry.next_due_ms = None;
                    continue;
                }
                prune_old_launches(&mut entry.recent_launches_ms, now_ms, window_ms);
                if entry.recent_launches_ms.len() >= threshold {
                    entry.degraded = true;
                    entry.next_due_ms = None;
                    actions.push(SupervisorAction::Degraded {
                        service_id: service_id.clone(),
                        recent_launches: entry.recent_launches_ms.len(),
                    });
                    continue;
                }
                entry.recent_launches_ms.push_back(now_ms);
                entry.recent_launches_ms.len()
            };
            let retry_delay = boot_grace_ms.saturating_add(self.backoff_ms(next_attempt));
            if let Some(entry) = self.entries.get_mut(&service_id) {
                entry.next_due_ms = Some(now_ms.saturating_add(retry_delay));
            }
            actions.push(SupervisorAction::Launch {
                service_id,
                attempt: next_attempt,
            });
        }

        actions
    }

    /// Returns the earliest pending supervision deadline, or `None` when idle.
    #[must_use]
    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.entries
            .values()
            .filter(|entry| entry.active && !entry.stopped && !entry.degraded)
            .filter_map(|entry| entry.next_due_ms)
            .min()
    }

    /// Returns sorted supervision health snapshots for `service.health`.
    ///
    /// Never-started on-demand components remain lazy and are omitted until active.
    #[must_use]
    pub fn snapshot<F>(&self, now_ms: u64, is_online: F) -> Vec<SupervisedComponentHealth>
    where
        F: Fn(&str) -> bool,
    {
        let window_ms = self.config.crash_loop_window_ms;
        self.entries
            .iter()
            .filter(|(_, entry)| !entry.on_demand || entry.active)
            .map(|(service_id, entry)| {
                let recent_launches = entry
                    .recent_launches_ms
                    .iter()
                    .filter(|&&ts| now_ms.saturating_sub(ts) <= window_ms)
                    .count();
                let status = if is_online(service_id) {
                    SupervisedStatus::Online
                } else if entry.stopped {
                    SupervisedStatus::Stopped
                } else if entry.degraded {
                    SupervisedStatus::Degraded
                } else if entry.next_due_ms.is_some() {
                    SupervisedStatus::Pending
                } else {
                    SupervisedStatus::Missing
                };
                SupervisedComponentHealth {
                    service_id: service_id.clone(),
                    status,
                    recent_launches,
                }
            })
            .collect()
    }
}

fn prune_old_launches(launches: &mut VecDeque<u64>, now_ms: u64, window_ms: u64) {
    while let Some(&front) = launches.front() {
        if now_ms.saturating_sub(front) > window_ms {
            launches.pop_front();
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> SupervisorConfig {
        SupervisorConfig {
            boot_grace_ms: 5_000,
            base_backoff_ms: 1_000,
            max_backoff_ms: 30_000,
            crash_loop_threshold: 5,
            crash_loop_window_ms: 60_000,
        }
    }

    #[test]
    fn backoff_doubles_and_caps_at_max() {
        let sup = Supervisor::new(test_config());
        assert_eq!(sup.backoff_ms(0), 1_000);
        assert_eq!(sup.backoff_ms(1), 2_000);
        assert_eq!(sup.backoff_ms(2), 4_000);
        assert_eq!(sup.backoff_ms(3), 8_000);
        assert_eq!(sup.backoff_ms(4), 16_000);
        assert_eq!(sup.backoff_ms(5), 30_000);
        assert_eq!(sup.backoff_ms(20), 30_000);
        assert_eq!(sup.backoff_ms(usize::MAX), 30_000);
    }

    #[test]
    fn boot_grace_launches_missing_and_online_cancels_due() {
        let mut sup = Supervisor::new(test_config());
        sup.sync_supervised(
            vec!["alpha".into(), "beta".into()],
            |id| id == "beta",
            1_000,
        );

        assert_eq!(sup.next_deadline_ms(), Some(6_000));
        assert!(sup.poll_due(5_999, |id| id == "beta").is_empty());

        // Online cancels boot-grace launch for alpha.
        sup.on_online("alpha");
        assert_eq!(sup.next_deadline_ms(), None);
        assert!(sup.poll_due(6_000, |_| true).is_empty());

        // Fresh component missing past grace launches once and schedules re-check.
        sup.sync_supervised(
            vec!["alpha".into(), "beta".into(), "gamma".into()],
            |id| id != "gamma",
            10_000,
        );
        assert_eq!(sup.next_deadline_ms(), Some(15_000));
        let actions = sup.poll_due(15_000, |id| id != "gamma");
        assert_eq!(
            actions,
            vec![SupervisorAction::Launch {
                service_id: "gamma".into(),
                attempt: 1,
            }]
        );
        // Re-check scheduled at 15_000 + boot_grace (5_000) + backoff(1) (2_000) = 22_000.
        assert_eq!(sup.next_deadline_ms(), Some(22_000));
    }

    #[test]
    fn crash_loop_gives_up_at_threshold_with_backoff() {
        let mut sup = Supervisor::new(test_config());
        sup.sync_supervised(vec!["svc".into()], |_| true, 0);
        assert_eq!(sup.next_deadline_ms(), None);

        let expected_delays = [1_000u64, 2_000, 4_000, 8_000, 16_000];
        let mut now = 1_000u64;
        for (idx, delay) in expected_delays.into_iter().enumerate() {
            assert_eq!(sup.on_crash("svc", now), None);
            assert_eq!(sup.next_deadline_ms(), Some(now + delay));
            assert!(sup.poll_due(now + delay - 1, |_| false).is_empty());
            now += delay;
            let actions = sup.poll_due(now, |_| false);
            assert_eq!(
                actions,
                vec![SupervisorAction::Launch {
                    service_id: "svc".into(),
                    attempt: idx + 1,
                }]
            );
            sup.on_online("svc");
            now += 100;
        }

        // Next crash after 5 launches within 60s degrades immediately and stops retrying.
        let degraded = sup.on_crash("svc", now);
        assert_eq!(
            degraded,
            Some(SupervisorAction::Degraded {
                service_id: "svc".into(),
                recent_launches: 5,
            })
        );
        assert_eq!(sup.next_deadline_ms(), None);
        assert!(sup.poll_due(now + 100_000, |_| false).is_empty());

        let snap = sup.snapshot(now, |_| false);
        assert_eq!(
            snap,
            vec![SupervisedComponentHealth {
                service_id: "svc".into(),
                status: SupervisedStatus::Degraded,
                recent_launches: 5,
            }]
        );
    }

    #[test]
    fn stop_suppresses_and_start_clears() {
        let mut sup = Supervisor::new(test_config());
        sup.sync_supervised(vec!["svc".into()], |_| true, 0);

        // Unsupervised stop/start must not add entries.
        sup.on_stop("unsupervised");
        sup.on_start("unsupervised", 100);
        assert!(!sup.is_supervised("unsupervised"));

        // Clean stop suppresses relaunch on subsequent crash.
        sup.on_stop("svc");
        assert_eq!(sup.next_deadline_ms(), None);
        assert_eq!(sup.on_crash("svc", 500), None);
        assert_eq!(sup.next_deadline_ms(), None);
        assert_eq!(
            sup.snapshot(500, |_| false),
            vec![SupervisedComponentHealth {
                service_id: "svc".into(),
                status: SupervisedStatus::Stopped,
                recent_launches: 0,
            }]
        );

        // Manual start clears stopped/degraded AND schedules re-check at now + grace
        // so a failed manual start does not silently end supervision.
        sup.on_start("svc", 1_000);
        assert_eq!(sup.next_deadline_ms(), Some(6_000));
        assert_eq!(
            sup.snapshot(1_000, |_| false),
            vec![SupervisedComponentHealth {
                service_id: "svc".into(),
                status: SupervisedStatus::Pending,
                recent_launches: 0,
            }]
        );
        let actions = sup.poll_due(6_000, |_| false);
        assert_eq!(
            actions,
            vec![SupervisorAction::Launch {
                service_id: "svc".into(),
                attempt: 1,
            }]
        );

        // Degrading then starting resets launch window so doctor --fix is not one-shot.
        for i in 0..4 {
            let t = 6_500 + i * 500;
            let _ = sup.on_crash("svc", t);
            let due = sup.next_deadline_ms().unwrap_or(t);
            let _ = sup.poll_due(due, |_| false);
        }
        assert!(matches!(
            sup.on_crash("svc", 30_000),
            Some(SupervisorAction::Degraded { .. })
        ));
        sup.on_start("svc", 31_000);
        assert_eq!(sup.next_deadline_ms(), Some(36_000));
        assert_eq!(
            sup.snapshot(31_000, |_| false),
            vec![SupervisedComponentHealth {
                service_id: "svc".into(),
                status: SupervisedStatus::Pending,
                recent_launches: 0,
            }]
        );
    }

    #[test]
    fn launches_older_than_window_expire() {
        let mut sup = Supervisor::new(test_config());
        sup.sync_supervised(vec!["svc".into()], |_| false, 0);

        // 5 launches spread beyond the 60s window never degrade.
        let mut now = 5_000u64;
        for _ in 0..5 {
            let actions = sup.poll_due(now, |_| false);
            assert!(matches!(
                actions.as_slice(),
                [SupervisorAction::Launch { .. }]
            ));
            sup.on_online("svc");
            now += 70_000;
            assert_eq!(sup.on_crash("svc", now), None);
            now = sup.next_deadline_ms().unwrap_or(now);
        }
        let actions = sup.poll_due(now, |_| false);
        assert_eq!(
            actions,
            vec![SupervisorAction::Launch {
                service_id: "svc".into(),
                attempt: 1,
            }]
        );
    }

    #[test]
    fn on_demand_stays_lazy_until_online_then_relaunches_on_crash_and_respects_stop() {
        let mut sup = Supervisor::new(test_config());
        sup.sync_components(
            vec![
                ("buddy".into(), SupervisionMode::OnDemand),
                ("never-run".into(), SupervisionMode::OnDemand),
            ],
            |_| false,
            1_000,
        );

        // Neither on-demand component is boot-launched or reported Missing while lazy.
        assert_eq!(sup.next_deadline_ms(), None);
        assert!(sup.poll_due(100_000, |_| false).is_empty());
        assert!(sup.snapshot(100_000, |_| false).is_empty());
        assert_eq!(sup.on_crash("never-run", 100_000), None);
        assert_eq!(sup.next_deadline_ms(), None);

        // Once `buddy` registers online, an unclean disconnect triggers backoff relaunch.
        sup.on_online("buddy");
        assert_eq!(
            sup.snapshot(100_000, |id| id == "buddy"),
            vec![SupervisedComponentHealth {
                service_id: "buddy".into(),
                status: SupervisedStatus::Online,
                recent_launches: 0,
            }]
        );
        assert_eq!(sup.on_crash("buddy", 101_000), None);
        assert_eq!(sup.next_deadline_ms(), Some(102_000));
        let actions = sup.poll_due(102_000, |_| false);
        assert_eq!(
            actions,
            vec![SupervisorAction::Launch {
                service_id: "buddy".into(),
                attempt: 1,
            }]
        );
        // `never-run` remains completely lazy.
        assert!(sup
            .snapshot(102_000, |_| false)
            .iter()
            .all(|s| s.service_id != "never-run"));

        // Clean stop (e.g. Boring-mode exit) suppresses relaunch and does not count as crash.
        sup.on_online("buddy");
        sup.on_stop("buddy");
        assert_eq!(sup.on_crash("buddy", 103_000), None);
        assert_eq!(sup.next_deadline_ms(), None);
        assert!(sup.poll_due(200_000, |_| false).is_empty());
        assert_eq!(
            sup.snapshot(103_000, |_| false),
            vec![SupervisedComponentHealth {
                service_id: "buddy".into(),
                status: SupervisedStatus::Stopped,
                recent_launches: 1,
            }]
        );
    }
}
