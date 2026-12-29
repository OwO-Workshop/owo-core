//! `owo-stats` — Tiny (`< 1 MB` RSS target) Zone B1 zero-network daemon owning the Tier 0
//! `fallback` Boring stats card surface (`CPU%`, `RAM%`, `CTX%`, `5H`, `7D`, active sessions),
//! strictly gated on `hw.display_active == true` with **0** timer wakeups when parked.

pub mod card;
pub mod daemon;
pub mod error;
pub mod gate;
pub mod metrics;

pub use card::{
    build_boring_card_draw_cmds, build_stats_card_draw_cmds, format_cpu_cluster_text,
    format_pct_opt, rgb8_to_rgb565, StatsCardFrame, StatsCardPalette, CARD_HEIGHT, CARD_WIDTH,
    FALLBACK_TIER, FALLBACK_TIER_NAME,
};
pub use daemon::{create_wake_pair, Reactor, ReactorReady, StatsDaemon, WakeHandle, WakePair};
pub use error::StatsError;
pub use gate::{
    build_ability_manifest, validate_cadence_ms, ActionOutcome, CardSink, SetCadenceParams,
    SetUsageParams, StatsConfig, StatsEngine, StatsStatusResult, WaitTimeout, DEFAULT_CADENCE_MS,
    HW_SERVICE_ID, MAX_CADENCE_MS, MIN_CADENCE_MS, PTYD_SERVICE_ID, SERVICE_ID,
    STATE_KEY_HW_DISPLAY_ACTIVE, STATE_KEY_PTYD_OVERVIEW, STATE_KEY_PTYD_USAGE,
    STATE_KEY_STATS_CARD,
};
pub use metrics::{
    clamp_pct, compute_activity_monitor_ram_bytes, compute_cluster_cpu_pcts,
    compute_cpu_pct_from_ticks, compute_ram_pct, current_memory_footprint, host_cluster_topology,
    HostMetrics, MacosMetricsSampler, MetricsSampler, ProcessMemoryFootprint, SessionsSummary,
    StatsSnapshot, UsageMetrics,
};
pub use owo_ctl::DisplayGateState;
