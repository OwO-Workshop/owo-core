//! Pure `StatsEngine` state machine enforcing the strict `hw.display_active` zero-wakeup gate,
//! `1-2 Hz` (`500..=1000 ms`) cadence scheduling, Functional State Ownership projections
//! (`stats.card`), and `AbilityManifest` dispatch.

use std::time::Duration;

use owo_ctl::{
    AbilityManifest, CommandSpec, MAX_STATE_PAYLOAD_BYTES, RiskTier, StateDeltaParams, StateEntry,
    StatePublishParams, SummaryState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::card::{FALLBACK_TIER, StatsCardFrame};
use crate::error::StatsError;
use crate::metrics::{
    MetricsSampler, ProcessMemoryFootprint, SessionsSummary, StatsSnapshot, UsageMetrics,
    clamp_pct, current_memory_footprint, truncate_ascii,
};

/// Registered service identifier on `owod` (`CHARTER.md` §10.1: no `_`).
pub const SERVICE_ID: &str = "stats";

/// Upstream hardware broker `service_id`.
pub const HW_SERVICE_ID: &str = "hw";

/// Upstream PTY daemon `service_id`.
pub const PTYD_SERVICE_ID: &str = "ptyd";

/// Authoritative `StateTable` key published by `owo-hw-broker`.
pub const STATE_KEY_HW_DISPLAY_ACTIVE: &str = "hw.display_active";

/// Authoritative `StateTable` key published by `owo-ptyd`.
pub const STATE_KEY_PTYD_OVERVIEW: &str = "overview";

/// Authoritative `StateTable` usage summary key published by `owo-ptyd` (`ptyd.usage`).
pub const STATE_KEY_PTYD_USAGE: &str = "usage";

/// Retained `StateTable` key published by `owo-stats` (`stats.card`).
pub const STATE_KEY_STATS_CARD: &str = "card";

/// Fastest permitted Boring stats card cadence (`2 Hz` = `500 ms`).
pub const MIN_CADENCE_MS: u64 = 500;

/// Slowest permitted Boring stats card cadence (`1 Hz` = `1000 ms`).
pub const MAX_CADENCE_MS: u64 = 1_000;

/// Default Boring stats card cadence (`1 Hz` = `1000 ms`).
pub const DEFAULT_CADENCE_MS: u64 = 1_000;

/// Validated configuration for [`StatsEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsConfig {
    pub cadence_ms: u64,
}

impl Default for StatsConfig {
    fn default() -> Self {
        Self {
            cadence_ms: DEFAULT_CADENCE_MS,
        }
    }
}

impl StatsConfig {
    /// Validates `cadence_ms` strictly within `500..=1000 ms` (`1-2 Hz`).
    pub fn new(cadence_ms: u64) -> Result<Self, StatsError> {
        validate_cadence_ms(cadence_ms)?;
        Ok(Self { cadence_ms })
    }
}

/// Validates that `cadence_ms` lies strictly inside `500..=1000 ms` (`1-2 Hz`).
pub fn validate_cadence_ms(cadence_ms: u64) -> Result<(), StatsError> {
    if !(MIN_CADENCE_MS..=MAX_CADENCE_MS).contains(&cadence_ms) {
        return Err(StatsError::InvalidParams(format!(
            "cadence_ms {cadence_ms} outside supported 1-2 Hz range ({MIN_CADENCE_MS}..={MAX_CADENCE_MS})"
        )));
    }
    Ok(())
}

/// Current `hw.display_active` gate state parsed from `owod` `StateTable`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayGateState {
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tier: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tier_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_lease_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_owner_id: Option<String>,
}

impl DisplayGateState {
    /// Returns `true` ONLY when `hw.display_active == true` AND Tier 0 (`fallback`) is visible
    /// (not hidden/preempted by Tier 1 `ambient`, Tier 2 `interactive`, or Tier 3 `overlay`).
    #[must_use]
    pub const fn is_tier0_visible(&self) -> bool {
        self.active && matches!(self.active_tier, None | Some(FALLBACK_TIER))
    }

    /// Parses a `hw.display_active` payload from `owod` `StateTable` (failing closed to inactive).
    #[must_use]
    pub fn from_payload(payload: &Map<String, Value>) -> Self {
        let active = payload
            .get("active")
            .and_then(Value::as_bool)
            .or_else(|| payload.get("display_active").and_then(Value::as_bool))
            .unwrap_or(false);
        let active_tier = payload
            .get("active_tier")
            .and_then(Value::as_u64)
            .and_then(|v| u8::try_from(v).ok());
        let active_tier_name = payload
            .get("active_tier_name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let active_lease_id = payload
            .get("active_lease_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let active_owner_id = payload
            .get("active_owner_id")
            .and_then(Value::as_str)
            .map(str::to_owned);

        Self {
            active,
            active_tier,
            active_tier_name,
            active_lease_id,
            active_owner_id,
        }
    }
}

/// Event-loop wait timeout computed by [`StatsEngine::next_wait_timeout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitTimeout {
    /// Display is inactive or Tier 0 is hidden: park indefinitely (`NULL` / `-1` timeout -> 0 timer wakeups).
    Indefinite,
    /// Display is active and Tier 0 is visible: wake at the next `1-2 Hz` deadline.
    After(Duration),
}

/// Sink receiving rendered Tier 0 `fallback` stats cards (`hw.show_card` -> `hw.lease_acquire` + `hw.draw`).
pub trait CardSink {
    fn show_card(
        &mut self,
        frame: &StatsCardFrame,
        gate: &DisplayGateState,
    ) -> Result<(), StatsError>;
}

/// Arguments for `stats.set_usage`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SetUsageParams {
    #[serde(default)]
    pub ctx_pct: Option<f32>,
    #[serde(default)]
    pub window_5h_pct: Option<f32>,
    #[serde(default)]
    pub window_7d_pct: Option<f32>,
    #[serde(default)]
    pub active_sessions: Option<u32>,
    #[serde(default)]
    pub total_sessions: Option<u32>,
    #[serde(default)]
    pub active_titles: Option<Vec<String>>,
}

/// Arguments for `stats.set_cadence`.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct SetCadenceParams {
    pub cadence_ms: u64,
}

/// Status snapshot returned by `stats.status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsStatusResult {
    pub service_id: String,
    pub version: String,
    pub display_active: bool,
    pub tier0_visible: bool,
    pub parked: bool,
    pub active_tier: Option<u8>,
    pub cadence_ms: u64,
    pub timer_wakeups: u64,
    pub samples_taken: u64,
    pub cards_pushed: u64,
    pub memory: ProcessMemoryFootprint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_snapshot: Option<StatsSnapshot>,
}

/// Outcome of dispatching a `service.call("stats", action, arguments)` request.
#[derive(Debug, Clone)]
pub struct ActionOutcome {
    pub result: Map<String, Value>,
    pub state_dirty: bool,
}

/// Builds the canonical `AbilityManifest` advertised by `owo-stats` (`service_id = "stats"`).
#[must_use]
pub fn build_ability_manifest() -> AbilityManifest {
    let empty_obj = || {
        let mut m = Map::new();
        m.insert("type".into(), Value::String("object".into()));
        m
    };
    let cmd = |action: &str, desc: &str, risk: RiskTier, idempotent: bool| CommandSpec {
        name: format!("{SERVICE_ID}.{action}"),
        description: desc.to_owned(),
        input_schema: empty_obj(),
        output_schema: empty_obj(),
        risk_tier: risk,
        requires_approval: false,
        async_job: false,
        idempotent,
        deprecated: false,
        since_version: Some("2.0.0".to_owned()),
        reversibility: None,
        extra: Map::new(),
    };

    AbilityManifest {
        commands: vec![
            cmd(
                "status",
                "Return hw.display_active gate state, park/wakeup counters, cadence, RSS footprint, and latest snapshot.",
                RiskTier::ReadOnly,
                true,
            ),
            cmd(
                "snapshot",
                "Return the most recently sampled Boring stats card snapshot (never triggers background sampling while parked).",
                RiskTier::ReadOnly,
                true,
            ),
            cmd(
                "set_usage",
                "Update CTX%, 5H, 7D usage percentages and optional active session summary for the Tier 0 stats card.",
                RiskTier::Write,
                true,
            ),
            cmd(
                "set_cadence",
                "Set the Tier 0 stats card update cadence in milliseconds (strictly 500..=1000 ms, 1-2 Hz).",
                RiskTier::Write,
                true,
            ),
            cmd(
                "sync_state",
                "Synchronize hw.display_active, ptyd.overview, and usage projections from owod StateTable.",
                RiskTier::Write,
                true,
            ),
        ],
        events: Vec::new(),
        surfaces: Vec::new(),
        macro_layers: Vec::new(),
        extra: Map::new(),
    }
}

/// Pure, deterministic `owo-stats` engine implementing the strict `hw.display_active` gate,
/// `1-2 Hz` cadence scheduler, and Functional State Ownership projections.
#[derive(Debug, Clone)]
pub struct StatsEngine {
    cadence_ms: u64,
    gate: DisplayGateState,
    usage: UsageMetrics,
    ctx_from_ptyd: bool,
    window_5h_from_ptyd: bool,
    window_7d_from_ptyd: bool,
    sessions: SessionsSummary,
    sessions_from_ptyd: bool,
    next_tick_mono_ms: Option<u64>,
    timer_wakeups: u64,
    samples_taken: u64,
    cards_pushed: u64,
    last_snapshot: Option<StatsSnapshot>,
}

impl StatsEngine {
    /// Creates a new [`StatsEngine`] starting fail-closed in the **parked** state
    /// (`hw.display_active == false`, zero timers armed).
    #[must_use]
    pub fn new(config: StatsConfig) -> Self {
        Self {
            cadence_ms: config.cadence_ms,
            gate: DisplayGateState::default(),
            usage: UsageMetrics::default(),
            ctx_from_ptyd: false,
            window_5h_from_ptyd: false,
            window_7d_from_ptyd: false,
            sessions: SessionsSummary::default(),
            sessions_from_ptyd: false,
            next_tick_mono_ms: None,
            timer_wakeups: 0,
            samples_taken: 0,
            cards_pushed: 0,
            last_snapshot: None,
        }
    }

    #[must_use]
    pub const fn cadence_ms(&self) -> u64 {
        self.cadence_ms
    }

    #[must_use]
    pub const fn gate(&self) -> &DisplayGateState {
        &self.gate
    }

    #[must_use]
    pub const fn is_parked(&self) -> bool {
        !self.gate.is_tier0_visible()
    }

    #[must_use]
    pub const fn timer_wakeups(&self) -> u64 {
        self.timer_wakeups
    }

    #[must_use]
    pub const fn samples_taken(&self) -> u64 {
        self.samples_taken
    }

    #[must_use]
    pub const fn cards_pushed(&self) -> u64 {
        self.cards_pushed
    }

    #[must_use]
    pub const fn last_snapshot(&self) -> Option<&StatsSnapshot> {
        self.last_snapshot.as_ref()
    }

    /// Computes the exact reactor wait timeout at `now_mono_ms`.
    ///
    /// Guarantees [`WaitTimeout::Indefinite`] whenever `hw.display_active == false` or Tier 0 is
    /// hidden (`active_tier > Some(0)`), ensuring **0 timer wakeups** while parked.
    #[must_use]
    pub fn next_wait_timeout(&self, now_mono_ms: u64) -> WaitTimeout {
        if !self.gate.is_tier0_visible() {
            return WaitTimeout::Indefinite;
        }
        match self.next_tick_mono_ms {
            None => WaitTimeout::After(Duration::ZERO),
            Some(deadline) => WaitTimeout::After(Duration::from_millis(
                deadline.saturating_sub(now_mono_ms),
            )),
        }
    }

    /// Updates the authoritative `hw.display_active` gate state.
    ///
    /// Returns `true` if Tier 0 visibility changed. When Tier 0 becomes hidden/inactive,
    /// immediately disarms the tick deadline so the event loop parks indefinitely.
    pub fn apply_display_gate(&mut self, next: DisplayGateState) -> bool {
        let was_visible = self.gate.is_tier0_visible();
        let changed = self.gate != next;
        self.gate = next;
        let now_visible = self.gate.is_tier0_visible();

        if !now_visible {
            // Immediately disarm any pending timer so parked mode has strictly 0 timer wakeups.
            self.next_tick_mono_ms = None;
        } else if !was_visible {
            // Trigger an immediate first card push on transition Parked -> Tier 0 Active.
            self.next_tick_mono_ms = None;
        }

        changed || (was_visible != now_visible)
    }

    /// Applies an initial `StateTable` snapshot (`state.watch` / `state.get` entries).
    ///
    /// If `hw.display_active` is absent from `entries`, resets the gate fail-closed to inactive.
    pub fn apply_state_snapshot(&mut self, entries: &[StateEntry]) -> bool {
        let mut saw_hw_display = false;
        let mut saw_ptyd_overview = false;
        let mut saw_ptyd_usage = false;
        let mut changed = false;

        for entry in entries {
            if is_hw_display_key(&entry.service_id, &entry.key) {
                saw_hw_display = true;
                if self.apply_display_gate(DisplayGateState::from_payload(&entry.payload)) {
                    changed = true;
                }
            } else {
                if entry.service_id == PTYD_SERVICE_ID && entry.key == STATE_KEY_PTYD_OVERVIEW {
                    saw_ptyd_overview = true;
                }
                if entry.service_id == PTYD_SERVICE_ID && entry.key == STATE_KEY_PTYD_USAGE {
                    saw_ptyd_usage = true;
                }
                if self.apply_aux_payload(&entry.service_id, &entry.key, &entry.payload) {
                    changed = true;
                }
            }
        }

        if !saw_hw_display && self.apply_display_gate(DisplayGateState::default()) {
            changed = true;
        }
        if !saw_ptyd_overview && self.sessions_from_ptyd {
            self.sessions_from_ptyd = false;
            let empty = SessionsSummary::default();
            if self.sessions != empty {
                self.sessions = empty;
                changed = true;
            }
        }
        if !saw_ptyd_usage && self.clear_ptyd_owned_usage() {
            changed = true;
        }

        changed
    }

    /// Applies one incremental `state.delta` notification from `owod`.
    pub fn apply_state_delta(&mut self, delta: &StateDeltaParams) -> bool {
        if is_hw_display_key(&delta.service_id, &delta.key) {
            let next_gate = if delta.removed {
                DisplayGateState::default()
            } else {
                delta
                    .payload
                    .as_ref()
                    .map_or_else(DisplayGateState::default, DisplayGateState::from_payload)
            };
            return self.apply_display_gate(next_gate);
        }

        if delta.removed {
            if delta.service_id == PTYD_SERVICE_ID && delta.key == STATE_KEY_PTYD_OVERVIEW {
                self.sessions_from_ptyd = false;
                let empty = SessionsSummary::default();
                if self.sessions != empty {
                    self.sessions = empty;
                    return true;
                }
            }
            if delta.service_id == PTYD_SERVICE_ID && delta.key == STATE_KEY_PTYD_USAGE {
                return self.clear_ptyd_owned_usage();
            }
            return false;
        }

        if let Some(ref payload) = delta.payload {
            return self.apply_aux_payload(&delta.service_id, &delta.key, payload);
        }
        false
    }

    fn clear_ptyd_owned_usage(&mut self) -> bool {
        let prev = self.usage;
        if self.ctx_from_ptyd {
            self.usage.ctx_pct = None;
            self.ctx_from_ptyd = false;
        }
        if self.window_5h_from_ptyd {
            self.usage.window_5h_pct = None;
            self.window_5h_from_ptyd = false;
        }
        if self.window_7d_from_ptyd {
            self.usage.window_7d_pct = None;
            self.window_7d_from_ptyd = false;
        }
        self.usage != prev
    }

    fn apply_aux_payload(
        &mut self,
        service_id: &str,
        key: &str,
        payload: &Map<String, Value>,
    ) -> bool {
        if service_id == SERVICE_ID {
            return false;
        }
        if service_id == PTYD_SERVICE_ID && key == STATE_KEY_PTYD_OVERVIEW {
            self.sessions_from_ptyd = true;
            let next = SessionsSummary::from_ptyd_overview(payload);
            if next != self.sessions {
                self.sessions = next;
                return true;
            }
            return false;
        }
        if service_id == PTYD_SERVICE_ID && key == STATE_KEY_PTYD_USAGE {
            let prev = self.usage;
            let explicit_clear = payload
                .get("clear")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if explicit_clear {
                let _ = self.clear_ptyd_owned_usage();
                return self.usage != prev;
            }
            apply_ptyd_usage_field(
                payload,
                &["ctx_pct", "context_pct", "ctx"],
                &mut self.usage.ctx_pct,
                &mut self.ctx_from_ptyd,
                true,
            );
            apply_ptyd_usage_field(
                payload,
                &["window_5h_pct", "usage_5h_pct", "5h_pct", "5h"],
                &mut self.usage.window_5h_pct,
                &mut self.window_5h_from_ptyd,
                false,
            );
            apply_ptyd_usage_field(
                payload,
                &["window_7d_pct", "usage_7d_pct", "7d_pct", "7d"],
                &mut self.usage.window_7d_pct,
                &mut self.window_7d_from_ptyd,
                false,
            );
            return self.usage != prev;
        }
        if matches!(key, "usage" | "quota" | "metrics" | "context") {
            let parsed_ctx = extract_opt_pct_field(payload, &["ctx_pct", "context_pct", "ctx"]);
            let parsed_5h = extract_opt_pct_field(
                payload,
                &["window_5h_pct", "usage_5h_pct", "5h_pct", "5h"],
            );
            let parsed_7d = extract_opt_pct_field(
                payload,
                &["window_7d_pct", "usage_7d_pct", "7d_pct", "7d"],
            );
            if let Some(next_usage) = self.usage.merge_from_map(payload) {
                if parsed_ctx.is_some() {
                    self.ctx_from_ptyd = false;
                }
                if parsed_5h.is_some() {
                    self.window_5h_from_ptyd = false;
                }
                if parsed_7d.is_some() {
                    self.window_7d_from_ptyd = false;
                }
                if next_usage != self.usage {
                    self.usage = next_usage;
                    return true;
                }
            }
        }
        false
    }

    /// Runs a tick at `now_mono_ms` ONLY when `hw.display_active == true` and Tier 0 is visible.
    ///
    /// - When parked: returns `Ok(false)` immediately with **0** timer wakeups, **0** sampler
    ///   calls, and **0** `CardSink::show_card` calls.
    /// - When active and due: samples host metrics, renders the Boring Tier 0 card, pushes via
    ///   `sink.show_card`, and schedules the next deadline at `now_mono_ms + cadence_ms`.
    pub fn tick_if_due<M: MetricsSampler, S: CardSink>(
        &mut self,
        now_mono_ms: u64,
        sampler: &mut M,
        sink: &mut S,
    ) -> Result<bool, StatsError> {
        if !self.gate.is_tier0_visible() {
            self.next_tick_mono_ms = None;
            return Ok(false);
        }

        let is_scheduled_wakeup = match self.next_tick_mono_ms {
            None => false,
            Some(deadline) => {
                if now_mono_ms < deadline {
                    return Ok(false);
                }
                true
            }
        };

        if is_scheduled_wakeup {
            self.timer_wakeups = self.timer_wakeups.saturating_add(1);
        }

        let host = sampler.sample()?;
        self.samples_taken = self.samples_taken.saturating_add(1);

        let snapshot = StatsSnapshot::compose(now_mono_ms, host, self.usage, &self.sessions);
        let next_seq = self.cards_pushed.saturating_add(1);
        let frame = StatsCardFrame::from_snapshot(next_seq, snapshot.clone());
        sink.show_card(&frame, &self.gate)?;

        self.cards_pushed = next_seq;
        self.last_snapshot = Some(snapshot);
        self.next_tick_mono_ms = Some(now_mono_ms.saturating_add(self.cadence_ms));
        Ok(true)
    }

    /// Updates `CTX%`, `5H`, `7D` usage metrics and optional active session summary.
    pub fn set_usage(&mut self, params: SetUsageParams) {
        if let Some(v) = params.ctx_pct {
            self.usage.ctx_pct = Some(clamp_pct(v));
            self.ctx_from_ptyd = false;
        }
        if let Some(v) = params.window_5h_pct {
            self.usage.window_5h_pct = Some(clamp_pct(v));
            self.window_5h_from_ptyd = false;
        }
        if let Some(v) = params.window_7d_pct {
            self.usage.window_7d_pct = Some(clamp_pct(v));
            self.window_7d_from_ptyd = false;
        }
        if let Some(active) = params.active_sessions {
            self.sessions_from_ptyd = false;
            self.sessions.active_sessions = active;
            if self.sessions.total_sessions < active {
                self.sessions.total_sessions = active;
            }
        }
        if let Some(total) = params.total_sessions {
            self.sessions_from_ptyd = false;
            self.sessions.total_sessions = total.max(self.sessions.active_sessions);
        }
        if let Some(titles) = params.active_titles {
            self.sessions_from_ptyd = false;
            self.sessions.active_titles = titles
                .into_iter()
                .take(SessionsSummary::MAX_TITLES)
                .map(|t| truncate_ascii(t.trim(), 16))
                .filter(|t| !t.trim().is_empty())
                .collect();
        }
    }

    /// Sets the active render cadence (`500..=1000 ms`, `1-2 Hz`), failing closed out of range.
    pub fn set_cadence_ms(&mut self, cadence_ms: u64, now_mono_ms: u64) -> Result<(), StatsError> {
        validate_cadence_ms(cadence_ms)?;
        self.cadence_ms = cadence_ms;
        if self.gate.is_tier0_visible() && self.next_tick_mono_ms.is_some() {
            self.next_tick_mono_ms = Some(now_mono_ms.saturating_add(cadence_ms));
        }
        Ok(())
    }

    /// Builds the `stats.status` result snapshot.
    #[must_use]
    pub fn status(&self) -> StatsStatusResult {
        StatsStatusResult {
            service_id: SERVICE_ID.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            display_active: self.gate.active,
            tier0_visible: self.gate.is_tier0_visible(),
            parked: self.is_parked(),
            active_tier: self.gate.active_tier,
            cadence_ms: self.cadence_ms,
            timer_wakeups: self.timer_wakeups,
            samples_taken: self.samples_taken,
            cards_pushed: self.cards_pushed,
            memory: current_memory_footprint(),
            last_snapshot: self.last_snapshot.clone(),
        }
    }

    /// Builds the bounded (`<= 4_096` B) read-only `stats.card` `StateTable` projection.
    pub fn build_state_publication(&self) -> Result<StatePublishParams, StatsError> {
        let summary_state = if self.gate.is_tier0_visible() {
            SummaryState::Working
        } else {
            SummaryState::Idle
        };

        let mut payload = Map::new();
        payload.insert("active".into(), Value::Bool(self.gate.is_tier0_visible()));
        payload.insert("parked".into(), Value::Bool(self.is_parked()));
        payload.insert("cadence_ms".into(), Value::from(self.cadence_ms));
        payload.insert("timer_wakeups".into(), Value::from(self.timer_wakeups));
        payload.insert("samples_taken".into(), Value::from(self.samples_taken));
        payload.insert("cards_pushed".into(), Value::from(self.cards_pushed));
        payload.insert(
            "active_sessions".into(),
            Value::from(self.sessions.active_sessions),
        );
        payload.insert(
            "total_sessions".into(),
            Value::from(self.sessions.total_sessions),
        );

        if let Some(ref snap) = self.last_snapshot {
            payload.insert("cpu_pct".into(), json!(snap.cpu_pct));
            payload.insert("ram_pct".into(), json!(snap.ram_pct));
        }
        if let Some(ctx) = self.usage.ctx_pct {
            payload.insert("ctx_pct".into(), json!(clamp_pct(ctx)));
        }
        if let Some(w5) = self.usage.window_5h_pct {
            payload.insert("window_5h_pct".into(), json!(clamp_pct(w5)));
        }
        if let Some(w7) = self.usage.window_7d_pct {
            payload.insert("window_7d_pct".into(), json!(clamp_pct(w7)));
        }

        let encoded_len = serde_json::to_vec(&payload).map_or(usize::MAX, |v| v.len());
        if encoded_len > MAX_STATE_PAYLOAD_BYTES {
            return Err(StatsError::InvalidParams(format!(
                "stats.card payload ({encoded_len} B) exceeds MAX_STATE_PAYLOAD_BYTES ({MAX_STATE_PAYLOAD_BYTES})"
            )));
        }

        let params = StatePublishParams {
            service_id: SERVICE_ID.to_owned(),
            key: STATE_KEY_STATS_CARD.to_owned(),
            summary_state: Some(summary_state),
            payload,
            host_id: None,
        };
        params.validate()?;
        Ok(params)
    }

    /// Dispatches local `service.call("stats", action, arguments)` actions (`status`, `snapshot`,
    /// `set_usage`, `set_cadence`). (`sync_state` is handled by the daemon over `owod.sock`.)
    pub fn dispatch_action(
        &mut self,
        action: &str,
        arguments: &Map<String, Value>,
        now_mono_ms: u64,
    ) -> Result<ActionOutcome, StatsError> {
        let normalized = action.strip_prefix("stats.").unwrap_or(action);
        match normalized {
            "status" => Ok(ActionOutcome {
                result: to_json_map(&self.status())?,
                state_dirty: false,
            }),
            "snapshot" => {
                let mut res = Map::new();
                res.insert("parked".into(), Value::Bool(self.is_parked()));
                res.insert(
                    "snapshot".into(),
                    match &self.last_snapshot {
                        Some(snap) => serde_json::to_value(snap)
                            .map_err(|e| StatsError::InvalidParams(e.to_string()))?,
                        None => Value::Null,
                    },
                );
                Ok(ActionOutcome {
                    result: res,
                    state_dirty: false,
                })
            }
            "set_usage" => {
                let params: SetUsageParams = from_json_map(arguments, "stats.set_usage")?;
                self.set_usage(params);
                Ok(ActionOutcome {
                    result: to_json_map(&self.status())?,
                    state_dirty: true,
                })
            }
            "set_cadence" => {
                let params: SetCadenceParams = from_json_map(arguments, "stats.set_cadence")?;
                self.set_cadence_ms(params.cadence_ms, now_mono_ms)?;
                Ok(ActionOutcome {
                    result: to_json_map(&self.status())?,
                    state_dirty: true,
                })
            }
            other => Err(StatsError::MethodNotFound(format!(
                "unknown stats action '{other}'"
            ))),
        }
    }
}

fn is_hw_display_key(service_id: &str, key: &str) -> bool {
    service_id == HW_SERVICE_ID && matches!(key, STATE_KEY_HW_DISPLAY_ACTIVE | "display_active")
}

fn extract_opt_pct_field(map: &Map<String, Value>, keys: &[&str]) -> Option<Option<f32>> {
    for &key in keys {
        if let Some(val) = map.get(key) {
            if val.is_null() {
                return Some(None);
            }
            if let Some(num) = val.as_f64() {
                return Some(Some(clamp_pct(num as f32)));
            }
        }
    }
    None
}

fn apply_ptyd_usage_field(
    payload: &Map<String, Value>,
    keys: &[&str],
    slot: &mut Option<f32>,
    owned_by_ptyd: &mut bool,
    null_clears_unowned: bool,
) {
    match extract_opt_pct_field(payload, keys) {
        Some(Some(val)) => {
            *slot = Some(val);
            *owned_by_ptyd = true;
        }
        Some(None) => {
            if *owned_by_ptyd || null_clears_unowned {
                *slot = None;
                *owned_by_ptyd = false;
            }
        }
        None => {
            if *owned_by_ptyd {
                *slot = None;
                *owned_by_ptyd = false;
            }
        }
    }
}

pub(crate) fn to_json_map<T: Serialize>(value: &T) -> Result<Map<String, Value>, StatsError> {
    let val = serde_json::to_value(value)
        .map_err(|err| StatsError::InvalidParams(format!("serialize json object: {err}")))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(StatsError::InvalidParams(
            "serialized payload must be a JSON object".into(),
        )),
    }
}

pub(crate) fn from_json_map<T: for<'de> Deserialize<'de>>(
    map: &Map<String, Value>,
    label: &str,
) -> Result<T, StatsError> {
    serde_json::from_value(Value::Object(map.clone()))
        .map_err(|err| StatsError::InvalidParams(format!("invalid {label} params: {err}")))
}
