//! First-class debug-build timings and metrics aligned with [`crate::logging::OwoLogger`] and
//! `owod` `log.emit` / `owo-log.db`.
//!
//! Enabled automatically on debug builds (`cfg(debug_assertions)`) and opt-in on release profiling
//! builds via Cargo feature `debug-metrics`. In default release builds without `debug-metrics`,
//! every helper and [`MetricSpan`] compiles to a zero-sized no-op with zero runtime cost.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `true` when debug metrics are compiled in (`debug_assertions` or `feature = "debug-metrics"`).
pub const DEBUG_METRICS_ENABLED: bool = cfg!(any(debug_assertions, feature = "debug-metrics"));

/// Maximum allowed metric name length (ASCII `[A-Za-z0-9._-]`).
pub const MAX_METRIC_NAME_LEN: usize = 96;

/// Value kind carried by a [`MetricSample`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "metric_kind", rename_all = "snake_case")]
pub enum MetricValue {
    /// Monotonic elapsed duration in microseconds.
    TimingUs { duration_us: u64 },
    /// Monotonic counter increment.
    Counter { count: u64 },
    /// Instantaneous finite gauge reading.
    Gauge { value: f64 },
}

/// Structured debug metric sample formatted for both [`crate::logging::OwoLogger`] JSONL
/// and `owod` `log.emit` (`level: "debug"`, `kind: "event"`, `message: "metric.<name>"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricSample {
    pub service: String,
    pub name: String,
    pub value: MetricValue,
    pub ts_mono_ns: u64,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub fields: Map<String, Value>,
}

impl MetricSample {
    /// Canonical `log.emit` message / `OwoLogger` event name (`metric.<name>`).
    #[must_use]
    pub fn event_name(&self) -> String {
        format!("metric.{}", self.name)
    }

    /// Builds the structured payload object shared by `OwoLogger` fields and `log.emit` `payload`.
    #[must_use]
    pub fn to_payload_map(&self) -> Map<String, Value> {
        let mut payload = self.fields.clone();
        payload.insert("metric".to_owned(), Value::String(self.name.clone()));
        match self.value {
            MetricValue::TimingUs { duration_us } => {
                payload.insert("metric_kind".to_owned(), Value::String("timing_us".into()));
                payload.insert("duration_us".to_owned(), Value::from(duration_us));
            }
            MetricValue::Counter { count } => {
                payload.insert("metric_kind".to_owned(), Value::String("counter".into()));
                payload.insert("count".to_owned(), Value::from(count));
            }
            MetricValue::Gauge { value } => {
                payload.insert("metric_kind".to_owned(), Value::String("gauge".into()));
                if let Some(num) = serde_json::Number::from_f64(value) {
                    payload.insert("value".to_owned(), Value::Number(num));
                }
            }
        }
        payload.insert("ts_mono_ns".to_owned(), Value::from(self.ts_mono_ns));
        payload
    }

    /// Builds a canonical `owod` `log.emit` parameter map (`level: "debug"`, `kind: "event"`).
    #[must_use]
    pub fn to_log_emit_params(&self) -> Map<String, Value> {
        let mut params = Map::new();
        params.insert("level".to_owned(), Value::String("debug".into()));
        params.insert("kind".to_owned(), Value::String("event".into()));
        params.insert("service".to_owned(), Value::String(self.service.clone()));
        params.insert("ts_mono_ns".to_owned(), Value::from(self.ts_mono_ns));
        params.insert("message".to_owned(), Value::String(self.event_name()));
        params.insert("payload".to_owned(), Value::Object(self.to_payload_map()));
        params
    }
}

/// Optional process-wide sink receiving debug [`MetricSample`] records (e.g. `owod` `LogStore`
/// direct writer or a `notify("log.emit")` forwarder).
pub trait MetricSink: Send + Sync {
    fn record(&self, sample: &MetricSample);
}

/// Validates a metric or service name (non-empty, `<= 96` ASCII `[A-Za-z0-9._-]`).
#[must_use]
pub fn is_valid_metric_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_METRIC_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Parses `OWO_METRICS` runtime toggle (`0 | false | off | no` disables; empty/other enables).
#[must_use]
pub fn parse_owo_metrics_env(raw: Option<&str>) -> bool {
    let Some(val) = raw.map(str::trim) else {
        return true;
    };
    !matches!(
        val.to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
}

#[cfg(any(debug_assertions, feature = "debug-metrics"))]
mod imp {
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::{Arc, OnceLock, RwLock};
    use std::time::Instant;

    use serde_json::{Map, Value};

    use crate::clock::UptimeClock;
    use crate::logging::{LogLevel, OwoLogger};

    use super::{MetricSample, MetricSink, MetricValue, is_valid_metric_name, parse_owo_metrics_env};

    const STATE_UNINIT: u8 = 0;
    const STATE_DISABLED: u8 = 1;
    const STATE_ENABLED: u8 = 2;

    static RUNTIME_ENABLED: AtomicU8 = AtomicU8::new(STATE_UNINIT);
    static GLOBAL_SINK: OnceLock<RwLock<Option<Arc<dyn MetricSink>>>> = OnceLock::new();

    fn sink_cell() -> &'static RwLock<Option<Arc<dyn MetricSink>>> {
        GLOBAL_SINK.get_or_init(|| RwLock::new(None))
    }

    #[must_use]
    pub fn is_enabled() -> bool {
        match RUNTIME_ENABLED.load(Ordering::Relaxed) {
            STATE_ENABLED => true,
            STATE_DISABLED => false,
            _ => {
                let raw = std::env::var("OWO_METRICS").ok();
                let enabled = parse_owo_metrics_env(raw.as_deref());
                let state = if enabled { STATE_ENABLED } else { STATE_DISABLED };
                let _ = RUNTIME_ENABLED.compare_exchange(
                    STATE_UNINIT,
                    state,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
                enabled
            }
        }
    }

    pub fn set_runtime_enabled(enabled: bool) {
        RUNTIME_ENABLED.store(
            if enabled { STATE_ENABLED } else { STATE_DISABLED },
            Ordering::Relaxed,
        );
    }

    pub fn install_sink(sink: Arc<dyn MetricSink>) {
        if let Ok(mut guard) = sink_cell().write() {
            *guard = Some(sink);
        }
    }

    pub fn clear_sink() {
        if let Ok(mut guard) = sink_cell().write() {
            *guard = None;
        }
    }

    pub fn emit_sample(service: &str, name: &str, value: MetricValue, fields: Map<String, Value>) {
        if !is_enabled() || !is_valid_metric_name(service) || !is_valid_metric_name(name) {
            return;
        }
        if let MetricValue::Gauge { value: g } = value
            && !g.is_finite()
        {
            return;
        }
        let sample = MetricSample {
            service: service.to_owned(),
            name: name.to_owned(),
            value,
            ts_mono_ns: UptimeClock::read_ns().unwrap_or(0),
            fields,
        };
        if let Some(logger) = OwoLogger::global()
            && logger.is_enabled(LogLevel::Debug)
        {
            let _ = logger.log(
                LogLevel::Debug,
                "metrics",
                &sample.event_name(),
                sample.to_payload_map(),
            );
        }
        let sink_clone = sink_cell().read().ok().and_then(|g| g.clone());
        if let Some(sink) = sink_clone {
            sink.record(&sample);
        }
    }

    struct ActiveSpan {
        service: &'static str,
        name: &'static str,
        started: Instant,
        fields: Map<String, Value>,
    }

    /// RAII timing span that records elapsed microseconds on [`Drop`] (or [`Self::finish`]).
    pub struct MetricSpan {
        active: Option<ActiveSpan>,
    }

    impl MetricSpan {
        #[must_use]
        pub fn start(service: &'static str, name: &'static str) -> Self {
            if !is_enabled() {
                return Self { active: None };
            }
            Self {
                active: Some(ActiveSpan {
                    service,
                    name,
                    started: Instant::now(),
                    fields: Map::new(),
                }),
            }
        }

        /// Attaches a structured metadata field to the emitted span record.
        #[must_use]
        pub fn with_field(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
            if let Some(ref mut active) = self.active {
                active.fields.insert(key.into(), value.into());
            }
            self
        }

        /// Mutably attaches a structured metadata field while the span is in flight.
        pub fn set_field(&mut self, key: impl Into<String>, value: impl Into<Value>) {
            if let Some(ref mut active) = self.active {
                active.fields.insert(key.into(), value.into());
            }
        }

        /// Finishes the span immediately and returns elapsed microseconds (`0` when disabled).
        pub fn finish(mut self) -> u64 {
            self.finish_inner()
        }

        fn finish_inner(&mut self) -> u64 {
            let Some(active) = self.active.take() else {
                return 0;
            };
            let elapsed_us = u64::try_from(active.started.elapsed().as_micros()).unwrap_or(u64::MAX);
            emit_sample(
                active.service,
                active.name,
                MetricValue::TimingUs {
                    duration_us: elapsed_us,
                },
                active.fields,
            );
            elapsed_us
        }
    }

    impl Drop for MetricSpan {
        fn drop(&mut self) {
            let _ = self.finish_inner();
        }
    }

    /// Periodic rollup accumulator for high-frequency loops (e.g. 60–120 Hz frames) so hot paths
    /// emit one `metric.<name>.rollup` summary every `flush_every` samples instead of flooding logs.
    #[derive(Debug, Clone)]
    pub struct MetricRollup {
        service: &'static str,
        name: &'static str,
        flush_every: u64,
        count: u64,
        min_us: u64,
        max_us: u64,
        sum_us: u128,
    }

    impl MetricRollup {
        #[must_use]
        pub const fn new(service: &'static str, name: &'static str, flush_every: u64) -> Self {
            let window = if flush_every == 0 { 1 } else { flush_every };
            Self {
                service,
                name,
                flush_every: window,
                count: 0,
                min_us: u64::MAX,
                max_us: 0,
                sum_us: 0,
            }
        }

        /// Records one timing sample and flushes a rollup record whenever `count == flush_every`.
        pub fn record_us(&mut self, duration_us: u64) {
            if !is_enabled() {
                return;
            }
            self.count = self.count.saturating_add(1);
            self.min_us = self.min_us.min(duration_us);
            self.max_us = self.max_us.max(duration_us);
            self.sum_us = self.sum_us.saturating_add(u128::from(duration_us));
            if self.count >= self.flush_every {
                self.flush();
            }
        }

        /// Emits any accumulated samples and resets the window.
        pub fn flush(&mut self) {
            if self.count == 0 {
                return;
            }
            let avg_us = u64::try_from(self.sum_us / u128::from(self.count)).unwrap_or(u64::MAX);
            let mut fields = Map::new();
            fields.insert("samples".to_owned(), Value::from(self.count));
            fields.insert("min_us".to_owned(), Value::from(self.min_us));
            fields.insert("avg_us".to_owned(), Value::from(avg_us));
            fields.insert("max_us".to_owned(), Value::from(self.max_us));
            let rollup_name = format!("{}.rollup", self.name);
            emit_sample(
                self.service,
                &rollup_name,
                MetricValue::TimingUs {
                    duration_us: avg_us,
                },
                fields,
            );
            self.count = 0;
            self.min_us = u64::MAX;
            self.max_us = 0;
            self.sum_us = 0;
        }
    }
}

#[cfg(not(any(debug_assertions, feature = "debug-metrics")))]
mod imp {
    use std::sync::Arc;

    use serde_json::{Map, Value};

    use super::{MetricSink, MetricValue};

    #[inline(always)]
    #[must_use]
    pub const fn is_enabled() -> bool {
        false
    }

    #[inline(always)]
    pub const fn set_runtime_enabled(_enabled: bool) {}

    #[inline(always)]
    pub fn install_sink(_sink: Arc<dyn MetricSink>) {}

    #[inline(always)]
    pub fn clear_sink() {}

    #[inline(always)]
    pub fn emit_sample(_service: &str, _name: &str, _value: MetricValue, _fields: Map<String, Value>) {}

    /// Zero-sized release no-op span (`size_of::<MetricSpan>() == 0`).
    #[derive(Debug, Default)]
    pub struct MetricSpan;

    const _: () = assert!(std::mem::size_of::<MetricSpan>() == 0);

    impl MetricSpan {
        #[inline(always)]
        #[must_use]
        pub const fn start(_service: &'static str, _name: &'static str) -> Self {
            Self
        }

        #[inline(always)]
        #[must_use]
        pub fn with_field(self, _key: impl Into<String>, _value: impl Into<Value>) -> Self {
            self
        }

        #[inline(always)]
        pub fn set_field(&mut self, _key: impl Into<String>, _value: impl Into<Value>) {}

        #[inline(always)]
        pub const fn finish(self) -> u64 {
            0
        }
    }

    /// Zero-sized release no-op rollup accumulator (`size_of::<MetricRollup>() == 0`).
    #[derive(Debug, Clone, Copy, Default)]
    pub struct MetricRollup;

    const _: () = assert!(std::mem::size_of::<MetricRollup>() == 0);

    impl MetricRollup {
        #[inline(always)]
        #[must_use]
        pub const fn new(_service: &'static str, _name: &'static str, _flush_every: u64) -> Self {
            Self
        }

        #[inline(always)]
        pub const fn record_us(&mut self, _duration_us: u64) {}

        #[inline(always)]
        pub const fn flush(&mut self) {}
    }
}

pub use imp::{MetricRollup, MetricSpan, clear_sink, install_sink, is_enabled, set_runtime_enabled};

/// Starts a debug-build timing span (`MetricSpan`) that emits `metric.<name>` on drop.
#[inline(always)]
#[must_use]
pub fn span(service: &'static str, name: &'static str) -> MetricSpan {
    MetricSpan::start(service, name)
}

/// Records an explicit microsecond timing sample (`metric.<name>`).
#[inline(always)]
pub fn record_timing_us(
    service: &str,
    name: &str,
    duration_us: u64,
    fields: Map<String, Value>,
) {
    imp::emit_sample(service, name, MetricValue::TimingUs { duration_us }, fields);
}

/// Increments a named debug counter (`metric.<name>`).
#[inline(always)]
pub fn inc_counter(service: &str, name: &str, delta: u64, fields: Map<String, Value>) {
    imp::emit_sample(service, name, MetricValue::Counter { count: delta }, fields);
}

/// Records a finite debug gauge value (`metric.<name>`); non-finite values fail closed.
#[inline(always)]
pub fn record_gauge(service: &str, name: &str, value: f64, fields: Map<String, Value>) {
    imp::emit_sample(service, name, MetricValue::Gauge { value }, fields);
}

/// Convenience helper for building a single-entry metadata field map.
#[inline(always)]
#[must_use]
pub fn field(key: impl Into<String>, value: impl Into<Value>) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(key.into(), value.into());
    map
}

/// Re-export [`Arc`] sink installer signature cleanly.
pub fn install_sink_fn<F>(f: F)
where
    F: Fn(&MetricSample) + Send + Sync + 'static,
{
    struct FnSink<F>(F);
    impl<F: Fn(&MetricSample) + Send + Sync> MetricSink for FnSink<F> {
        fn record(&self, sample: &MetricSample) {
            (self.0)(sample);
        }
    }
    install_sink(Arc::new(FnSink(f)));
}
