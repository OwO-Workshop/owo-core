use std::fs;
use std::sync::{Arc, Mutex};

use owo_ctl::logging::{LogLevel, LoggerConfig, OwoLogger};
use owo_ctl::metrics::{
    self, DEBUG_METRICS_ENABLED, MetricRollup, MetricSample, MetricSink, MetricSpan, MetricValue,
    is_valid_metric_name, parse_owo_metrics_env,
};
use serde_json::{Map, Value};

static TEST_LOCK: Mutex<()> = Mutex::new(());

struct CaptureSink {
    samples: Mutex<Vec<MetricSample>>,
}

impl CaptureSink {
    fn new() -> Self {
        Self {
            samples: Mutex::new(Vec::new()),
        }
    }

    fn take(&self) -> Vec<MetricSample> {
        self.samples
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

impl MetricSink for CaptureSink {
    fn record(&self, sample: &MetricSample) {
        if let Ok(mut g) = self.samples.lock() {
            g.push(sample.clone());
        }
    }
}

#[test]
fn env_parser_and_name_validator_behave_predictably() {
    assert!(parse_owo_metrics_env(None));
    assert!(parse_owo_metrics_env(Some("1")));
    assert!(parse_owo_metrics_env(Some("true")));
    assert!(!parse_owo_metrics_env(Some("0")));
    assert!(!parse_owo_metrics_env(Some("FALSE")));
    assert!(!parse_owo_metrics_env(Some(" off ")));
    assert!(!parse_owo_metrics_env(Some("no")));

    assert!(is_valid_metric_name("rpc.dispatch"));
    assert!(is_valid_metric_name("mux.build_scene.rollup"));
    assert!(!is_valid_metric_name(""));
    assert!(!is_valid_metric_name("bad name with spaces"));
    assert!(!is_valid_metric_name("bad\nnewline"));
    assert!(!is_valid_metric_name(&"a".repeat(97)));
}

#[test]
fn debug_spans_counters_gauges_rollups_and_log_emit_schema() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = TEST_LOCK.lock().map_err(|_| "test lock poisoned")?;
    const { assert!(DEBUG_METRICS_ENABLED) };
    metrics::set_runtime_enabled(true);
    let sink = Arc::new(CaptureSink::new());
    metrics::install_sink(Arc::clone(&sink) as Arc<dyn MetricSink>);

    // 1. Drop-timed span with structured fields.
    {
        let mut s = metrics::span("owod", "rpc.dispatch").with_field("method", "service.list");
        s.set_field("ok", true);
    }

    // 2. Counter, finite gauge, and non-finite gauge rejection (fail-closed).
    metrics::inc_counter("mux", "state.delta", 3, metrics::field("service_id", "buddy"));
    metrics::record_gauge("hw", "psram.used_bytes", 16_384.0, Map::new());
    metrics::record_gauge("hw", "bad.nan", f64::NAN, Map::new());
    metrics::record_gauge("hw", "bad.inf", f64::INFINITY, Map::new());
    metrics::inc_counter("bad service", "rpc.dispatch", 1, Map::new());
    metrics::inc_counter("owod", "bad metric!", 1, Map::new());

    // 3. Hot-loop MetricRollup emits 1 summary every 4 samples.
    let mut rollup = MetricRollup::new("mux", "frame.render", 4);
    for us in [100, 200, 300, 600] {
        rollup.record_us(us);
    }

    // 4. Runtime kill switch suppresses emission cleanly.
    metrics::set_runtime_enabled(false);
    let dropped_us = metrics::span("owod", "suppressed.span").finish();
    assert_eq!(dropped_us, 0);
    metrics::inc_counter("owod", "suppressed.counter", 1, Map::new());
    metrics::set_runtime_enabled(true);

    metrics::clear_sink();

    let samples = sink.take();
    assert_eq!(samples.len(), 4, "got unexpected samples: {samples:?}");

    // Verify span -> canonical log.emit params schema.
    let span_sample = &samples[0];
    assert_eq!(span_sample.service, "owod");
    assert_eq!(span_sample.name, "rpc.dispatch");
    assert!(matches!(span_sample.value, MetricValue::TimingUs { .. }));
    assert!(span_sample.ts_mono_ns > 0);
    let emit_params = span_sample.to_log_emit_params();
    assert_eq!(emit_params.get("level"), Some(&Value::String("debug".into())));
    assert_eq!(emit_params.get("kind"), Some(&Value::String("event".into())));
    assert_eq!(emit_params.get("service"), Some(&Value::String("owod".into())));
    assert_eq!(
        emit_params.get("message"),
        Some(&Value::String("metric.rpc.dispatch".into()))
    );
    let payload = emit_params
        .get("payload")
        .and_then(Value::as_object)
        .ok_or("missing payload object")?;
    assert_eq!(payload.get("metric"), Some(&Value::String("rpc.dispatch".into())));
    assert_eq!(payload.get("metric_kind"), Some(&Value::String("timing_us".into())));
    assert_eq!(payload.get("method"), Some(&Value::String("service.list".into())));
    assert_eq!(payload.get("ok"), Some(&Value::Bool(true)));
    assert!(payload.get("duration_us").and_then(Value::as_u64).is_some());

    // Verify counter & gauge.
    assert_eq!(samples[1].value, MetricValue::Counter { count: 3 });
    assert_eq!(samples[2].value, MetricValue::Gauge { value: 16_384.0 });

    // Verify hot-loop rollup (min=100, avg=300, max=600, samples=4).
    let rollup_sample = &samples[3];
    assert_eq!(rollup_sample.name, "frame.render.rollup");
    assert_eq!(rollup_sample.value, MetricValue::TimingUs { duration_us: 300 });
    assert_eq!(rollup_sample.fields.get("samples"), Some(&Value::from(4u64)));
    assert_eq!(rollup_sample.fields.get("min_us"), Some(&Value::from(100u64)));
    assert_eq!(rollup_sample.fields.get("avg_us"), Some(&Value::from(300u64)));
    assert_eq!(rollup_sample.fields.get("max_us"), Some(&Value::from(600u64)));
    Ok(())
}

#[test]
fn metrics_emit_into_global_owo_logger_jsonl() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = TEST_LOCK.lock().map_err(|_| "test lock poisoned")?;
    let dir = std::env::temp_dir().join(format!("owo-metrics-log-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;

    let mut cfg = LoggerConfig::for_service("owod");
    cfg.log_dir = Some(dir.clone());
    cfg.level = LogLevel::Debug;
    let logger = OwoLogger::init_global(cfg)?;
    logger.set_level(LogLevel::Debug);

    metrics::set_runtime_enabled(true);
    metrics::record_timing_us("owod", "logger.bridge", 42, metrics::field("op", "test"));

    let contents = fs::read_to_string(logger.log_path())?;
    assert!(
        contents.contains("\"event\":\"metric.logger.bridge\"")
            && contents.contains("\"duration_us\":42")
            && contents.contains("\"target\":\"metrics\""),
        "expected metric.logger.bridge in OwoLogger JSONL: {contents}"
    );
    let _ = fs::remove_dir_all(&dir);
    let _ = MetricSpan::start("owod", "smoke").finish();
    Ok(())
}
