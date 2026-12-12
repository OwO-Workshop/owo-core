//! Functional State Ownership (`StateTable`), `(owner_pid, pidversion)`-stamped renewable
//! leases/layers driven by `CLOCK_UPTIME_RAW`, and `EventBus` with `hub_epoch`, monotonic
//! `seq`/`since_seq` replay rings, and drop-oldest subscriber rings (`event.lagged`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::{
    CtlError, ErrorCode, EventEmitParams, EventLaggedParams, EventSubscribeParams,
    EventSubscribeResult, MAX_STATE_KEYS_PER_SERVICE, PeerRole, RESERVED_HOST_ALL,
    RESERVED_HOST_LOCAL, StateDeltaParams, StateEntry, StateGetParams, StateGetResult,
    StatePublishParams, StateWatchParams, StateWatchResult, event_topic_matches_service,
    is_valid_service_id, is_valid_state_key, validate_peering_notification,
    validate_product_write_scope,
};
use serde::{Deserialize, Serialize};

use crate::registry::OwnerIdentity;

/// Default bounded replay ring capacity for `StateTable` deltas and `EventBus` events.
pub const DEFAULT_REPLAY_RING_CAPACITY: usize = 512;

/// Default per-subscriber drop-oldest ring buffer capacity (`v2-master.md` §2.1).
pub const DEFAULT_SUBSCRIBER_RING_CAPACITY: usize = 256;

/// Maximum lease TTL permitted (`60s` for overlay leases per `CHARTER.md` §6, extendable by callers).
pub const MAX_LEASE_TTL_MS: u64 = 300_000;

/// Authoritative retained `StateTable` record stamped with `(owner_pid, pidversion)` and optional
/// monotonic `CLOCK_UPTIME_RAW` TTL deadline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedStateRecord {
    pub entry: StateEntry,
    pub owner: OwnerIdentity,
    pub origin_client_id: Option<String>,
    pub seq: u64,
    pub ttl_expires_mono_ms: Option<u64>,
}

/// Renewable lease/layer record stamped with `(owner_pid, pidversion)` and monotonic
/// `CLOCK_UPTIME_RAW` expiration deadline (`CHARTER.md` §10.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRecord {
    pub namespace: String,
    pub key: String,
    pub owner: OwnerIdentity,
    pub tier: u8,
    pub acquired_mono_ms: u64,
    pub expires_mono_ms: u64,
}

/// Outcome of `state.watch` registration, supporting epoch-scoped `since_seq` incremental replay
/// or clean snapshot resync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateWatchOutcome {
    pub result: StateWatchResult,
    pub replayed_deltas: Vec<StateDeltaParams>,
    pub resync_required: bool,
}

/// Item delivered from a per-subscriber drop-oldest `StateTable` watcher queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateDelivery {
    Lagged(EventLaggedParams),
    Delta(StateDeltaParams),
}

/// Item delivered from a per-subscriber drop-oldest `EventBus` queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventDelivery {
    Lagged(EventLaggedParams),
    Event(EventEmitParams),
}

/// Outcome of `events.subscribe` registration with optional same-epoch `since_seq` replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventSubscribeOutcome {
    pub result: EventSubscribeResult,
    pub replayed_events: Vec<EventEmitParams>,
    pub resync_required: bool,
}

/// Summary returned when cleaning up a dead/evicted `(owner_pid, pidversion)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupSummary {
    pub removed_state_deltas: Vec<StateDeltaParams>,
    pub released_leases: usize,
}

struct StateWatcherRing {
    filter: StateWatchParams,
    capacity: usize,
    queue: VecDeque<StateDeltaParams>,
    dropped_count: u64,
    next_seq_hint: u64,
}

impl StateWatcherRing {
    fn matches(&self, delta: &StateDeltaParams) -> bool {
        if let Some(ref svc) = self.filter.service_id {
            if svc != &delta.service_id {
                return false;
            }
        }
        if let Some(ref key) = self.filter.key {
            if key != &delta.key {
                return false;
            }
        }
        if let Some(ref host) = self.filter.host_id {
            if host != RESERVED_HOST_ALL {
                let entry_host = delta.host_id.as_deref().unwrap_or(RESERVED_HOST_LOCAL);
                if host != entry_host {
                    return false;
                }
            }
        }
        true
    }

    fn push(&mut self, delta: StateDeltaParams) {
        if !self.matches(&delta) {
            return;
        }
        if self.queue.len() >= self.capacity {
            if let Some(evicted) = self.queue.pop_front() {
                self.dropped_count = self.dropped_count.saturating_add(1);
                self.next_seq_hint = evicted.seq.unwrap_or(0).saturating_add(1);
            }
        }
        self.queue.push_back(delta);
    }

    fn drain(&mut self, hub_epoch: u64, seq_gen: &AtomicU64) -> Vec<StateDelivery> {
        let mut out = Vec::new();
        if self.dropped_count > 0 {
            let next_seq = self
                .queue
                .front()
                .and_then(|d| d.seq)
                .unwrap_or(self.next_seq_hint);
            let lag_seq = next_monotonic_seq(seq_gen);
            out.push(StateDelivery::Lagged(EventLaggedParams {
                dropped_count: self.dropped_count,
                next_seq,
                hub_epoch: Some(hub_epoch),
                seq: Some(lag_seq),
            }));
            self.dropped_count = 0;
            self.next_seq_hint = 0;
        }
        while let Some(delta) = self.queue.pop_front() {
            out.push(StateDelivery::Delta(delta));
        }
        out
    }
}

/// Functional State Ownership table (`state.publish` / `state.get` / `state.watch`) plus
/// `(owner_pid, pidversion)`-stamped renewable leases driven by `CLOCK_UPTIME_RAW`.
pub struct StateTable {
    hub_epoch: u64,
    seq: Arc<AtomicU64>,
    entries: BTreeMap<(String, String), OwnedStateRecord>,
    leases: BTreeMap<(String, String), LeaseRecord>,
    replay_ring: VecDeque<StateDeltaParams>,
    replay_capacity: usize,
    watchers: HashMap<u64, StateWatcherRing>,
}

impl StateTable {
    /// Creates a new [`StateTable`] bound to `hub_epoch` (`>= 1`) and a shared monotonic sequence counter.
    #[must_use]
    pub fn new(hub_epoch: u64, seq: Arc<AtomicU64>) -> Self {
        Self::with_replay_capacity(hub_epoch, seq, DEFAULT_REPLAY_RING_CAPACITY)
    }

    /// Creates a [`StateTable`] with an explicit bounded replay ring capacity.
    #[must_use]
    pub fn with_replay_capacity(
        hub_epoch: u64,
        seq: Arc<AtomicU64>,
        replay_capacity: usize,
    ) -> Self {
        Self {
            hub_epoch: hub_epoch.max(1),
            seq,
            entries: BTreeMap::new(),
            leases: BTreeMap::new(),
            replay_ring: VecDeque::with_capacity(replay_capacity.max(1)),
            replay_capacity: replay_capacity.max(1),
            watchers: HashMap::new(),
        }
    }

    /// Returns the authoritative `hub_epoch` stamped onto all state deltas.
    #[must_use]
    pub const fn hub_epoch(&self) -> u64 {
        self.hub_epoch
    }

    /// Returns the latest allocated sequence number (`0` before any delta has been emitted).
    #[must_use]
    pub fn latest_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire).saturating_sub(1)
    }

    /// Publishes an immutable state projection under strict Functional State Ownership.
    ///
    /// - Only `PeerRole::Product` owning `caller_service_id == Some(&params.service_id)` may
    ///   publish; all other roles and cross-owner writes fail closed with [`ErrorCode::Forbidden`].
    /// - Rejects overwrite of an active unexpired entry owned by a different `(owner_pid, pidversion)`
    ///   with [`ErrorCode::Forbidden`].
    /// - Enforces `<= MAX_STATE_KEYS_PER_SERVICE` (`256`) keys per service and `<= 4_096` B payloads.
    #[allow(clippy::too_many_arguments)]
    pub fn publish(
        &mut self,
        caller_role: PeerRole,
        caller_service_id: Option<&str>,
        owner: OwnerIdentity,
        origin_client_id: Option<String>,
        params: StatePublishParams,
        ttl_ms: Option<u64>,
        now_unix_ms: u64,
        now_mono_ms: u64,
    ) -> Result<StateDeltaParams, CtlError> {
        params.validate()?;

        if caller_role != PeerRole::Product {
            return Err(CtlError::stream(
                ErrorCode::Forbidden,
                format!(
                    "role '{caller_role:?}' is read-only and cannot publish state for '{}'",
                    params.service_id
                ),
            ));
        }
        if caller_service_id != Some(params.service_id.as_str()) {
            return Err(CtlError::stream(
                ErrorCode::Forbidden,
                format!(
                    "cross-owner state.publish denied: caller {:?} cannot write namespace '{}'",
                    caller_service_id, params.service_id
                ),
            ));
        }
        validate_product_write_scope(
            caller_role,
            caller_service_id,
            Some(&params.service_id),
            None,
        )?;

        if ttl_ms == Some(0) {
            return Err(CtlError::InvalidParams("state ttl_ms must be >= 1".into()));
        }

        let composite_key = (params.service_id.clone(), params.key.clone());
        if let Some(existing) = self.entries.get(&composite_key) {
            let expired = existing
                .ttl_expires_mono_ms
                .is_some_and(|exp| now_mono_ms >= exp);
            if !expired && existing.owner != owner {
                return Err(CtlError::stream(
                    ErrorCode::Forbidden,
                    format!(
                        "state key '{}.{}' is owned by live pid {} (pidversion {}), not pid {} (pidversion {})",
                        params.service_id,
                        params.key,
                        existing.owner.pid,
                        existing.owner.pidversion,
                        owner.pid,
                        owner.pidversion
                    ),
                ));
            }
        } else {
            let current_count = self
                .entries
                .keys()
                .filter(|(svc, _)| svc == &params.service_id)
                .count();
            if current_count >= MAX_STATE_KEYS_PER_SERVICE {
                return Err(CtlError::stream(
                    ErrorCode::TooManyInflight,
                    format!(
                        "service '{}' exceeded max state keys ({MAX_STATE_KEYS_PER_SERVICE})",
                        params.service_id
                    ),
                ));
            }
        }

        let seq = next_monotonic_seq(&self.seq);
        let ttl_expires_mono_ms = ttl_ms.map(|ttl| now_mono_ms.saturating_add(ttl));

        let entry = StateEntry {
            service_id: params.service_id.clone(),
            key: params.key.clone(),
            summary_state: params.summary_state,
            payload: params.payload.clone(),
            updated_at_unix_ms: now_unix_ms,
            host_id: params.host_id.clone(),
        };
        entry.validate()?;

        let delta = StateDeltaParams {
            service_id: params.service_id,
            key: params.key,
            removed: false,
            summary_state: params.summary_state,
            payload: Some(params.payload),
            updated_at_unix_ms: now_unix_ms,
            host_id: params.host_id,
            hub_epoch: Some(self.hub_epoch),
            seq: Some(seq),
            origin_client_id: origin_client_id.clone(),
            origin_host: None,
            hop_count: None,
        };
        delta.validate()?;

        self.entries.insert(
            composite_key,
            OwnedStateRecord {
                entry,
                owner,
                origin_client_id,
                seq,
                ttl_expires_mono_ms,
            },
        );
        self.record_and_fanout_delta(delta.clone());
        Ok(delta)
    }

    /// Read-only `state.get` projection available to every authenticated peer.
    ///
    /// Automatically filters out entries whose `CLOCK_UPTIME_RAW` TTL has elapsed.
    pub fn get(
        &self,
        params: &StateGetParams,
        now_mono_ms: u64,
    ) -> Result<StateGetResult, CtlError> {
        params.validate()?;
        let entries = self.snapshot_matching(
            params.service_id.as_deref(),
            params.key.as_deref(),
            params.host_id.as_deref(),
            now_mono_ms,
        );
        let result = StateGetResult { entries };
        result.validate()?;
        Ok(result)
    }

    /// Returns the internal [`OwnedStateRecord`] (including `(owner_pid, pidversion)` stamp)
    /// for inspection/diagnostics if live and unexpired.
    #[must_use]
    pub fn inspect_record(
        &self,
        service_id: &str,
        key: &str,
        now_mono_ms: u64,
    ) -> Option<&OwnedStateRecord> {
        self.entries
            .get(&(service_id.to_owned(), key.to_owned()))
            .filter(|rec| !rec.ttl_expires_mono_ms.is_some_and(|exp| now_mono_ms >= exp))
    }

    /// Registers a read-only `state.watch` subscriber with optional `{ hub_epoch, since_seq }`
    /// incremental replay or snapshot resync.
    pub fn watch(
        &mut self,
        subscriber_id: u64,
        params: StateWatchParams,
        ring_capacity: usize,
        now_mono_ms: u64,
    ) -> Result<StateWatchOutcome, CtlError> {
        params.validate()?;
        let current_seq = self.latest_seq();
        let (replayed_deltas, resync_required) = match (params.hub_epoch, params.since_seq) {
            (Some(epoch), Some(since_seq)) if epoch == self.hub_epoch => {
                let oldest_seq = self.replay_ring.front().and_then(|d| d.seq);
                let in_window = match oldest_seq {
                    Some(oldest) => since_seq.saturating_add(1) >= oldest,
                    None => since_seq == current_seq,
                };
                if in_window && since_seq <= current_seq {
                    let replayed = self
                        .replay_ring
                        .iter()
                        .filter(|d| d.seq.is_some_and(|s| s > since_seq))
                        .filter(|d| state_delta_matches(&params, d))
                        .cloned()
                        .collect();
                    (replayed, false)
                } else {
                    (Vec::new(), true)
                }
            }
            (Some(_), _) => (Vec::new(), true),
            (None, _) => (Vec::new(), false),
        };

        let snapshot = self.snapshot_matching(
            params.service_id.as_deref(),
            params.key.as_deref(),
            params.host_id.as_deref(),
            now_mono_ms,
        );
        let result = StateWatchResult {
            subscribed: true,
            snapshot,
            hub_epoch: Some(self.hub_epoch),
            seq: Some(current_seq),
        };
        result.validate()?;

        self.watchers.insert(
            subscriber_id,
            StateWatcherRing {
                filter: params,
                capacity: ring_capacity.max(1),
                queue: VecDeque::new(),
                dropped_count: 0,
                next_seq_hint: 0,
            },
        );

        Ok(StateWatchOutcome {
            result,
            replayed_deltas,
            resync_required,
        })
    }

    /// Removes a `state.watch` subscriber (e.g., on disconnect).
    pub fn unwatch(&mut self, subscriber_id: u64) {
        self.watchers.remove(&subscriber_id);
    }

    /// Drains queued deltas (and any `event.lagged`-shaped lag notices) for `subscriber_id`.
    pub fn drain_watcher(&mut self, subscriber_id: u64) -> Vec<StateDelivery> {
        let Some(ring) = self.watchers.get_mut(&subscriber_id) else {
            return Vec::new();
        };
        ring.drain(self.hub_epoch, &self.seq)
    }

    /// Acquires or renews a `(owner_pid, pidversion)`-stamped lease/layer with a `CLOCK_UPTIME_RAW` TTL.
    ///
    /// Fails closed with [`ErrorCode::Conflict`] when an unexpired lease at equal or higher `tier`
    /// is held by a different `(owner_pid, pidversion)` (defeating PID-reuse aliasing).
    pub fn acquire_or_renew_lease(
        &mut self,
        namespace: &str,
        key: &str,
        owner: OwnerIdentity,
        tier: u8,
        ttl_ms: u64,
        now_mono_ms: u64,
    ) -> Result<LeaseRecord, CtlError> {
        if !is_valid_service_id(namespace) {
            return Err(CtlError::InvalidParams(format!(
                "invalid lease namespace '{namespace}'"
            )));
        }
        if !is_valid_state_key(key) {
            return Err(CtlError::InvalidParams(format!("invalid lease key '{key}'")));
        }
        if ttl_ms == 0 || ttl_ms > MAX_LEASE_TTL_MS {
            return Err(CtlError::InvalidParams(format!(
                "lease ttl_ms {ttl_ms} outside 1..={MAX_LEASE_TTL_MS}"
            )));
        }

        let composite = (namespace.to_owned(), key.to_owned());
        if let Some(existing) = self.leases.get(&composite) {
            if now_mono_ms < existing.expires_mono_ms
                && existing.owner != owner
                && tier <= existing.tier
            {
                return Err(CtlError::stream(
                    ErrorCode::Conflict,
                    format!(
                        "lease '{namespace}.{key}' is held by pid {} (pidversion {}) at tier {}",
                        existing.owner.pid, existing.owner.pidversion, existing.tier
                    ),
                ));
            }
        }

        let record = LeaseRecord {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
            owner,
            tier,
            acquired_mono_ms: now_mono_ms,
            expires_mono_ms: now_mono_ms.saturating_add(ttl_ms),
        };
        self.leases.insert(composite, record.clone());
        Ok(record)
    }

    /// Releases a lease only if the caller's exact `(owner_pid, pidversion)` matches the stamp.
    ///
    /// Fails closed with [`ErrorCode::Forbidden`] on `(pid, pidversion)` mismatch (PID-reuse immunity).
    pub fn release_lease(
        &mut self,
        namespace: &str,
        key: &str,
        owner: OwnerIdentity,
    ) -> Result<bool, CtlError> {
        let composite = (namespace.to_owned(), key.to_owned());
        let Some(existing) = self.leases.get(&composite) else {
            return Ok(false);
        };
        if existing.owner != owner {
            return Err(CtlError::stream(
                ErrorCode::Forbidden,
                format!(
                    "cannot release lease '{namespace}.{key}': owned by ({}, {}), caller is ({}, {})",
                    existing.owner.pid, existing.owner.pidversion, owner.pid, owner.pidversion
                ),
            ));
        }
        self.leases.remove(&composite);
        Ok(true)
    }

    /// Returns an active (non-expired on `CLOCK_UPTIME_RAW`) lease, if any.
    #[must_use]
    pub fn active_lease(
        &self,
        namespace: &str,
        key: &str,
        now_mono_ms: u64,
    ) -> Option<&LeaseRecord> {
        self.leases
            .get(&(namespace.to_owned(), key.to_owned()))
            .filter(|lease| now_mono_ms < lease.expires_mono_ms)
    }

    /// Sweeps all expired `CLOCK_UPTIME_RAW` state entries and leases, emitting
    /// `state.delta { removed: true }` for every expired state entry.
    pub fn sweep_expired(&mut self, now_mono_ms: u64, now_unix_ms: u64) -> CleanupSummary {
        let expired_state_keys: Vec<(String, String)> = self
            .entries
            .iter()
            .filter_map(|(k, rec)| {
                rec.ttl_expires_mono_ms
                    .filter(|&exp| now_mono_ms >= exp)
                    .map(|_| k.clone())
            })
            .collect();

        let mut removed_state_deltas = Vec::with_capacity(expired_state_keys.len());
        for key in expired_state_keys {
            if let Some(removed) = self.entries.remove(&key) {
                let delta = self.build_removal_delta(&removed, now_unix_ms);
                self.record_and_fanout_delta(delta.clone());
                removed_state_deltas.push(delta);
            }
        }

        let before_leases = self.leases.len();
        self.leases
            .retain(|_, lease| now_mono_ms < lease.expires_mono_ms);
        let released_leases = before_leases.saturating_sub(self.leases.len());

        CleanupSummary {
            removed_state_deltas,
            released_leases,
        }
    }

    /// Removes all state entries and leases owned by exact `(owner.pid, owner.pidversion)`,
    /// leaving entries belonging to any new process that reused the same PID untouched.
    pub fn cleanup_owner(&mut self, owner: OwnerIdentity, now_unix_ms: u64) -> CleanupSummary {
        let matching_keys: Vec<(String, String)> = self
            .entries
            .iter()
            .filter(|&(_, rec)| rec.owner == owner)
            .map(|(k, _)| k.clone())
            .collect();

        let mut removed_state_deltas = Vec::with_capacity(matching_keys.len());
        for key in matching_keys {
            if let Some(removed) = self.entries.remove(&key) {
                let delta = self.build_removal_delta(&removed, now_unix_ms);
                self.record_and_fanout_delta(delta.clone());
                removed_state_deltas.push(delta);
            }
        }

        let before_leases = self.leases.len();
        self.leases.retain(|_, lease| lease.owner != owner);
        let released_leases = before_leases.saturating_sub(self.leases.len());

        CleanupSummary {
            removed_state_deltas,
            released_leases,
        }
    }

    fn build_removal_delta(
        &self,
        removed: &OwnedStateRecord,
        now_unix_ms: u64,
    ) -> StateDeltaParams {
        let seq = next_monotonic_seq(&self.seq);
        StateDeltaParams {
            service_id: removed.entry.service_id.clone(),
            key: removed.entry.key.clone(),
            removed: true,
            summary_state: None,
            payload: None,
            updated_at_unix_ms: now_unix_ms,
            host_id: removed.entry.host_id.clone(),
            hub_epoch: Some(self.hub_epoch),
            seq: Some(seq),
            origin_client_id: removed.origin_client_id.clone(),
            origin_host: None,
            hop_count: None,
        }
    }

    fn record_and_fanout_delta(&mut self, delta: StateDeltaParams) {
        if self.replay_ring.len() >= self.replay_capacity {
            self.replay_ring.pop_front();
        }
        self.replay_ring.push_back(delta.clone());
        for watcher in self.watchers.values_mut() {
            watcher.push(delta.clone());
        }
    }

    fn snapshot_matching(
        &self,
        service_id: Option<&str>,
        key: Option<&str>,
        host_id: Option<&str>,
        now_mono_ms: u64,
    ) -> Vec<StateEntry> {
        let mut out = Vec::new();
        for rec in self.entries.values() {
            if rec
                .ttl_expires_mono_ms
                .is_some_and(|exp| now_mono_ms >= exp)
            {
                continue;
            }
            if let Some(svc) = service_id {
                if rec.entry.service_id != svc {
                    continue;
                }
            }
            if let Some(k) = key {
                if rec.entry.key != k {
                    continue;
                }
            }
            if let Some(host) = host_id {
                if host != RESERVED_HOST_ALL {
                    let entry_host = rec.entry.host_id.as_deref().unwrap_or(RESERVED_HOST_LOCAL);
                    if host != entry_host {
                        continue;
                    }
                }
            }
            out.push(rec.entry.clone());
        }
        out
    }
}

struct EventSubscriberRing {
    topics: Vec<String>,
    capacity: usize,
    queue: VecDeque<EventEmitParams>,
    dropped_count: u64,
    next_seq_hint: u64,
}

impl EventSubscriberRing {
    fn matches(&self, topic: &str) -> bool {
        self.topics.iter().any(|pat| topic_matches(pat, topic))
    }

    fn push(&mut self, event: EventEmitParams) {
        if !self.matches(&event.topic) {
            return;
        }
        if self.queue.len() >= self.capacity {
            if let Some(evicted) = self.queue.pop_front() {
                self.dropped_count = self.dropped_count.saturating_add(1);
                self.next_seq_hint = evicted.seq.unwrap_or(0).saturating_add(1);
            }
        }
        self.queue.push_back(event);
    }

    fn drain(&mut self, hub_epoch: u64, seq_gen: &AtomicU64) -> Vec<EventDelivery> {
        let mut out = Vec::new();
        if self.dropped_count > 0 {
            let next_seq = self
                .queue
                .front()
                .and_then(|e| e.seq)
                .unwrap_or(self.next_seq_hint);
            let lag_seq = next_monotonic_seq(seq_gen);
            out.push(EventDelivery::Lagged(EventLaggedParams {
                dropped_count: self.dropped_count,
                next_seq,
                hub_epoch: Some(hub_epoch),
                seq: Some(lag_seq),
            }));
            self.dropped_count = 0;
            self.next_seq_hint = 0;
        }
        while let Some(ev) = self.queue.pop_front() {
            out.push(EventDelivery::Event(ev));
        }
        out
    }
}

/// Epoch-scoped `EventBus` (`events.emit` / `events.subscribe` / `events.unsubscribe`) with
/// monotonic `seq` replay and per-subscriber drop-oldest rings emitting `event.lagged`.
pub struct EventBus {
    hub_epoch: u64,
    local_host_id: Option<String>,
    seq: Arc<AtomicU64>,
    replay_ring: VecDeque<EventEmitParams>,
    replay_capacity: usize,
    subscribers: HashMap<u64, EventSubscriberRing>,
}

impl EventBus {
    /// Creates a new [`EventBus`] sharing the hub's `hub_epoch` and monotonic sequence counter.
    #[must_use]
    pub fn new(hub_epoch: u64, seq: Arc<AtomicU64>, local_host_id: Option<String>) -> Self {
        Self::with_replay_capacity(hub_epoch, seq, local_host_id, DEFAULT_REPLAY_RING_CAPACITY)
    }

    /// Creates an [`EventBus`] with an explicit replay ring capacity.
    #[must_use]
    pub fn with_replay_capacity(
        hub_epoch: u64,
        seq: Arc<AtomicU64>,
        local_host_id: Option<String>,
        replay_capacity: usize,
    ) -> Self {
        Self {
            hub_epoch: hub_epoch.max(1),
            local_host_id,
            seq,
            replay_ring: VecDeque::with_capacity(replay_capacity.max(1)),
            replay_capacity: replay_capacity.max(1),
            subscribers: HashMap::new(),
        }
    }

    /// Returns the latest allocated sequence number.
    #[must_use]
    pub fn latest_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire).saturating_sub(1)
    }

    /// Validates, stamps (`hub_epoch`, `seq`), buffers, and fans out an event.
    ///
    /// Enforces topic namespace ownership (`event_topic_matches_service`) and peering loop guards.
    pub fn emit(
        &mut self,
        caller_service_id: Option<&str>,
        mut params: EventEmitParams,
    ) -> Result<EventEmitParams, CtlError> {
        params.validate()?;
        validate_peering_notification(
            params.origin_host.as_deref(),
            params.hop_count,
            self.local_host_id.as_deref(),
        )?;

        if let Some(caller_svc) = caller_service_id {
            if caller_svc != params.source_service {
                return Err(CtlError::stream(
                    ErrorCode::Forbidden,
                    format!(
                        "caller service '{caller_svc}' cannot emit events as '{}'",
                        params.source_service
                    ),
                ));
            }
            if !event_topic_matches_service(&params.topic, caller_svc) {
                return Err(CtlError::stream(
                    ErrorCode::Forbidden,
                    format!(
                        "service '{caller_svc}' cannot emit event on topic '{}'",
                        params.topic
                    ),
                ));
            }
        }

        let seq = next_monotonic_seq(&self.seq);
        params.hub_epoch = Some(self.hub_epoch);
        params.seq = Some(seq);

        if self.replay_ring.len() >= self.replay_capacity {
            self.replay_ring.pop_front();
        }
        self.replay_ring.push_back(params.clone());

        for sub in self.subscribers.values_mut() {
            sub.push(params.clone());
        }
        Ok(params)
    }

    /// Subscribes `subscriber_id` to `params.topics`, replaying missed events when `(hub_epoch, since_seq)`
    /// matches the current epoch and falls inside the bounded replay ring.
    pub fn subscribe(
        &mut self,
        subscriber_id: u64,
        params: EventSubscribeParams,
        ring_capacity: usize,
    ) -> Result<EventSubscribeOutcome, CtlError> {
        params.validate()?;
        let current_seq = self.latest_seq();
        let (replayed_events, resync_required) = match (params.hub_epoch, params.since_seq) {
            (Some(epoch), Some(since_seq)) if epoch == self.hub_epoch => {
                let oldest_seq = self.replay_ring.front().and_then(|e| e.seq);
                let in_window = match oldest_seq {
                    Some(oldest) => since_seq.saturating_add(1) >= oldest,
                    None => since_seq == current_seq,
                };
                if in_window && since_seq <= current_seq {
                    let replayed = self
                        .replay_ring
                        .iter()
                        .filter(|e| e.seq.is_some_and(|s| s > since_seq))
                        .filter(|e| params.topics.iter().any(|p| topic_matches(p, &e.topic)))
                        .cloned()
                        .collect();
                    (replayed, false)
                } else {
                    (Vec::new(), true)
                }
            }
            (Some(_), _) => (Vec::new(), true),
            (None, _) => (Vec::new(), false),
        };

        let subscribed = params.topics.clone();
        self.subscribers.insert(
            subscriber_id,
            EventSubscriberRing {
                topics: params.topics,
                capacity: ring_capacity.max(1),
                queue: VecDeque::new(),
                dropped_count: 0,
                next_seq_hint: 0,
            },
        );

        let result = EventSubscribeResult {
            subscribed,
            hub_epoch: Some(self.hub_epoch),
            seq: Some(current_seq),
        };
        result.validate()?;

        Ok(EventSubscribeOutcome {
            result,
            replayed_events,
            resync_required,
        })
    }

    /// Unsubscribes specific topic patterns for `subscriber_id` and returns remaining topics.
    pub fn unsubscribe(
        &mut self,
        subscriber_id: u64,
        topics: &[String],
    ) -> Result<EventSubscribeResult, CtlError> {
        let remaining = if let Some(sub) = self.subscribers.get_mut(&subscriber_id) {
            sub.topics.retain(|t| !topics.contains(t));
            let rem = sub.topics.clone();
            if rem.is_empty() {
                self.subscribers.remove(&subscriber_id);
            }
            rem
        } else {
            Vec::new()
        };
        let result = EventSubscribeResult {
            subscribed: remaining,
            hub_epoch: Some(self.hub_epoch),
            seq: Some(self.latest_seq()),
        };
        result.validate()?;
        Ok(result)
    }

    /// Removes all subscriptions for `subscriber_id` on disconnect.
    pub fn remove_subscriber(&mut self, subscriber_id: u64) {
        self.subscribers.remove(&subscriber_id);
    }

    /// Drains queued events (and any `event.lagged` notices ahead of retained records) for `subscriber_id`.
    pub fn drain_subscriber(&mut self, subscriber_id: u64) -> Vec<EventDelivery> {
        let Some(sub) = self.subscribers.get_mut(&subscriber_id) else {
            return Vec::new();
        };
        sub.drain(self.hub_epoch, &self.seq)
    }
}

/// Allocates the next strictly monotonic 1-based sequence number (`1, 2, 3, ...`).
#[must_use]
pub fn next_monotonic_seq(counter: &AtomicU64) -> u64 {
    let prev = counter.fetch_add(1, Ordering::AcqRel);
    if prev == 0 {
        counter.fetch_add(1, Ordering::AcqRel)
    } else {
        prev
    }
}

fn state_delta_matches(filter: &StateWatchParams, delta: &StateDeltaParams) -> bool {
    if let Some(ref svc) = filter.service_id {
        if svc != &delta.service_id {
            return false;
        }
    }
    if let Some(ref key) = filter.key {
        if key != &delta.key {
            return false;
        }
    }
    if let Some(ref host) = filter.host_id {
        if host != RESERVED_HOST_ALL {
            let entry_host = delta.host_id.as_deref().unwrap_or(RESERVED_HOST_LOCAL);
            if host != entry_host {
                return false;
            }
        }
    }
    true
}

/// Matches a validated `owo-ctl` topic pattern (`*`, `prefix.*`, or exact topic).
#[must_use]
pub fn topic_matches(pattern: &str, topic: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix(".*") {
        topic
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'))
    } else {
        pattern == topic
    }
}
