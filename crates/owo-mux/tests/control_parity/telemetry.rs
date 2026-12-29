//! Tier 5 Control Plane parity for `ptyd.session_telemetry` (direct `service.call`, `owo` CLI,
//! and `owo mcp` `owo_ptyd_session_telemetry`) plus Tier 2 isolated `owod` + `owo-ptyd` +
//! `owo-stats` integration proving explicit `SessionTelemetry` feeds `StatsSnapshot.ctx_pct`
//! with zero legacy scraping.

use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use owo_cli::rpc_client::RpcClient;
use owo_ctl::UptimeClock;
use owo_hw_broker::{
    run_owod_service_loop, AdapterMode, HwBroker, VirtualPadTransport, VirtualTerminalTransport,
    DEFAULT_PSRAM_BUDGET_BYTES,
};
use owo_ptyd::{
    PtydConfig, PtydDaemon, PtydService, STATE_KEY_OVERVIEW, STATE_KEY_TELEMETRY, STATE_KEY_USAGE,
};
use owo_stats::{HostMetrics, MetricsSampler, StatsConfig, StatsDaemon, StatsError};
use serde_json::{json, Map, Value};

use super::{
    assert_parity_traces_match, assert_real_fault_rejected, invoke_frontend, until, Entry,
    IsolatedHub, Result, LIMIT,
};

#[derive(Clone, Copy, Debug)]
enum TelemetryEntry {
    DirectServiceCall,
    Cli,
    Mcp,
}

impl TelemetryEntry {
    const fn label(self) -> &'static str {
        match self {
            Self::DirectServiceCall => "service.call",
            Self::Cli => "CLI",
            Self::Mcp => "MCP",
        }
    }
}

fn invoke_telemetry(entry: TelemetryEntry, socket: &Path, input: Value) -> Result<Value> {
    match entry {
        TelemetryEntry::DirectServiceCall => {
            let mut client = RpcClient::connect(socket, LIMIT)?;
            let args = match input {
                Value::Object(m) => m,
                _ => return Err("expected JSON object arguments".into()),
            };
            let mut params = Map::new();
            params.insert("service_id".into(), Value::String("ptyd".to_owned()));
            params.insert(
                "action".into(),
                Value::String("session_telemetry".to_owned()),
            );
            params.insert("arguments".into(), Value::Object(args));
            Ok(match client.call_raw("service.call", params) {
                Ok(reply) => Value::Object(reply),
                Err(e) => Value::String(e.format_three_part()),
            })
        }
        TelemetryEntry::Cli => invoke_frontend(Entry::Cli, socket, "ptyd", "session_telemetry", input)?
            .ok_or_else(|| "missing CLI reply".into()),
        TelemetryEntry::Mcp => invoke_frontend(Entry::Mcp, socket, "ptyd", "session_telemetry", input)?
            .ok_or_else(|| "missing MCP reply".into()),
    }
}

fn strip_volatile_timestamps(val: &mut Value) {
    match val {
        Value::Object(map) => {
            if let Some(ts) = map.get_mut("updated_unix_ms") {
                if ts.as_u64().is_some_and(|v| v > 0) {
                    *ts = json!("<ts>");
                }
            }
            for child in map.values_mut() {
                strip_volatile_timestamps(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_volatile_timestamps(item);
            }
        }
        _ => {}
    }
}

fn read_state_entry(observer: &mut RpcClient<UnixStream>, service_id: &str, key: &str) -> Result<Value> {
    let params = serde_json::from_value(json!({ "service_id": service_id, "key": key }))?;
    let res = observer.call_raw("state.get", params)?;
    Ok(Value::Object(res)["entries"][0].clone())
}

fn read_state(observer: &mut RpcClient<UnixStream>, service_id: &str, key: &str) -> Result<Value> {
    Ok(read_state_entry(observer, service_id, key)?["payload"].clone())
}

fn exercise(entry: TelemetryEntry, inject_duplicate_leaf: bool) -> Result<Value> {
    let hub = IsolatedHub::start(&format!("t5-telemetry-{}", entry.label().replace('.', "_")))?;
    let socket = hub.socket().to_path_buf();
    let data = hub.root().join("ptyd");
    fs::create_dir(&data)?;
    let mut daemon = PtydDaemon::start(
        socket.clone(),
        PtydService::open(PtydConfig::in_dir(&data))?,
    )?;
    until(|| Ok(daemon.is_connected()))?;

    let result = (|| -> Result<Value> {
        let mut observer = hub.connect_client()?;
        let _ = observer.dispatch_dynamic(
            "ptyd",
            "session_create",
            serde_json::from_value(json!({
                "session_id": "t5-sess",
                "title": "Telemetry Parity",
                "program": "/bin/sh",
                "spawn_pty": false
            }))?,
            None,
        )?;

        // 1. Valid partial PATCH #1 (agent, provider, model, tokens deriving ctx_pct=42, cost, status).
        let mut patch1 = invoke_telemetry(
            entry,
            &socket,
            json!({
                "session_id": "t5-sess",
                "agent": "pi",
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "tokens": { "input": 1000, "output": 200, "context_used": 4200, "context_window": 10000 },
                "cost_usd": 0.12,
                "status": "blocked",
                "attention_kind": "permission",
                "attention_message": "Approve edit?",
                "resume_id": "pi_res_t5",
                "quota": { "provider": "anthropic", "five_h_pct": 28, "seven_d_pct": 11 }
            }),
        )?;
        assert_eq!(patch1["cleared"], json!(false), "{patch1}");
        assert_eq!(patch1["telemetry"]["ctx_pct"], json!(42), "{patch1}");

        until(|| {
            let usage = read_state(&mut observer, "ptyd", STATE_KEY_USAGE)?;
            Ok(usage["ctx_pct"] == json!(42))
        })?;
        let mut overview_after_patch = read_state(&mut observer, "ptyd", STATE_KEY_OVERVIEW)?;
        let mut telemetry_after_patch = read_state(&mut observer, "ptyd", STATE_KEY_TELEMETRY)?;
        let mut usage_after_patch = read_state(&mut observer, "ptyd", STATE_KEY_USAGE)?;

        // 2. Invalid params must fail closed with ZERO StateTable mutation.
        let bad_ctx = invoke_telemetry(
            entry,
            &socket,
            json!({ "session_id": "t5-sess", "ctx_pct": 101 }),
        )?;
        assert!(bad_ctx.is_string(), "expected ctx_pct > 100 rejection: {bad_ctx}");

        let bad_cost = invoke_telemetry(
            entry,
            &socket,
            json!({ "session_id": "t5-sess", "cost_usd": -0.5 }),
        )?;
        assert!(bad_cost.is_string(), "expected negative cost_usd rejection: {bad_cost}");

        let bad_sid = invoke_telemetry(
            entry,
            &socket,
            json!({ "session_id": "missing-session", "ctx_pct": 10 }),
        )?;
        assert!(
            bad_sid
                .as_str()
                .is_some_and(|s| s.to_ascii_lowercase().contains("not found")),
            "expected NotFound rejection: {bad_sid}"
        );

        let telemetry_after_invalid = read_state(&mut observer, "ptyd", STATE_KEY_TELEMETRY)?;
        let usage_after_invalid = read_state(&mut observer, "ptyd", STATE_KEY_USAGE)?;
        assert_eq!(telemetry_after_invalid, telemetry_after_patch);
        assert_eq!(usage_after_invalid, usage_after_patch);

        // 3. Explicit clear resets `ptyd.telemetry` and sets `ptyd.usage.ctx_pct = null`.
        let mut cleared = invoke_telemetry(
            entry,
            &socket,
            json!({ "session_id": "t5-sess", "clear": true }),
        )?;
        assert_eq!(cleared["cleared"], json!(true), "{cleared}");
        until(|| {
            let usage = read_state(&mut observer, "ptyd", STATE_KEY_USAGE)?;
            Ok(usage["clear"] == json!(true) && usage["ctx_pct"].is_null())
        })?;

        if inject_duplicate_leaf {
            // REAL fixture-level duplicate patch+clear bounce through `owod`: final cleared state
            // stays identical while `owod`'s RPC journal records 4 valid `ptyd.session_telemetry`
            // calls instead of 2.
            let _ = invoke_telemetry(
                entry,
                &socket,
                json!({ "session_id": "t5-sess", "ctx_pct": 77 }),
            )?;
            until(|| {
                let usage = read_state(&mut observer, "ptyd", STATE_KEY_USAGE)?;
                Ok(usage["ctx_pct"] == json!(77))
            })?;
            let _ = invoke_telemetry(
                entry,
                &socket,
                json!({ "session_id": "t5-sess", "clear": true }),
            )?;
            until(|| {
                let usage = read_state(&mut observer, "ptyd", STATE_KEY_USAGE)?;
                Ok(usage["clear"] == json!(true) && usage["ctx_pct"].is_null())
            })?;
        }

        let valid_telemetry_calls = hub.count_service_calls_where(
            "ptyd",
            "session_telemetry",
            if inject_duplicate_leaf { 4 } else { 2 },
            |args| {
                args.get("session_id") == Some(&json!("t5-sess"))
                    && args
                        .get("ctx_pct")
                        .and_then(Value::as_u64)
                        .is_none_or(|v| v <= 100)
                    && args
                        .get("cost_usd")
                        .and_then(Value::as_f64)
                        .is_none_or(|v| v >= 0.0)
            },
        )?;
        let mut telemetry_after_clear = read_state(&mut observer, "ptyd", STATE_KEY_TELEMETRY)?;
        let mut usage_after_clear = read_state(&mut observer, "ptyd", STATE_KEY_USAGE)?;

        strip_volatile_timestamps(&mut patch1);
        strip_volatile_timestamps(&mut cleared);
        strip_volatile_timestamps(&mut overview_after_patch);
        strip_volatile_timestamps(&mut telemetry_after_patch);
        strip_volatile_timestamps(&mut usage_after_patch);
        strip_volatile_timestamps(&mut telemetry_after_clear);
        strip_volatile_timestamps(&mut usage_after_clear);

        Ok(json!({
            "patch1": patch1,
            "overview": overview_after_patch,
            "telemetry": telemetry_after_patch,
            "usage": usage_after_patch,
            "bad_ctx_rejected": bad_ctx.as_str().is_some_and(|s| s.contains("ctx_pct")),
            "bad_cost_rejected": bad_cost.as_str().is_some_and(|s| s.contains("cost_usd")),
            "bad_sid_rejected": bad_sid.as_str().is_some_and(|s| s.to_ascii_lowercase().contains("not found")),
            "cleared": cleared,
            "telemetry_after_clear": telemetry_after_clear,
            "usage_after_clear": usage_after_clear,
            "valid_telemetry_calls": valid_telemetry_calls,
        }))
    })();

    daemon.stop();
    result
}

pub(super) fn replay() -> Result {
    let mut traces = Vec::new();
    for entry in [
        TelemetryEntry::DirectServiceCall,
        TelemetryEntry::Cli,
        TelemetryEntry::Mcp,
    ] {
        let trace = exercise(entry, false)?;
        println!(
            "{}",
            json!({"action": "ptyd.session_telemetry", "entry": entry.label(), "trace": trace})
        );
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "ptyd.session_telemetry")?;
    // Real fixture-level duplicate patch+clear bounce: final cleared telemetry & usage payloads
    // match identically while StateTable `usage_rev` advances and comparator rejects it.
    let fault = exercise(TelemetryEntry::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["telemetry_after_clear", "usage_after_clear"],
        "ptyd.session_telemetry",
    )?;
    println!(
        "{}",
        json!({
            "action": "ptyd.session_telemetry",
            "case": "partial patch, invalid fail-closed, clear, and StateTable projection parity",
            "duplicate_control": "detected",
            "status": "verified"
        })
    );
    Ok(())
}

struct FixedSampler;

impl MetricsSampler for FixedSampler {
    fn sample(&mut self) -> std::result::Result<HostMetrics, StatsError> {
        Ok(HostMetrics {
            cpu_pct: 12.5,
            p_cpu_pct: None,
            e_cpu_pct: None,
            ram_pct: 48.0,
            ram_used_bytes: 8 * 1024 * 1024 * 1024,
            ram_total_bytes: 16 * 1024 * 1024 * 1024,
        })
    }
}

pub(super) fn ptyd_session_telemetry_feeds_owo_stats_snapshot_without_legacy_scraping() -> Result {
    let hub = IsolatedHub::start("t2-telemetry-stats")?;
    let socket = hub.socket().to_path_buf();
    let ptyd_dir = hub.root().join("ptyd");
    fs::create_dir(&ptyd_dir)?;

    let mut ptyd = PtydDaemon::start(
        socket.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    until(|| Ok(ptyd.is_connected()))?;

    let clock: Arc<dyn owo_ctl::Clock + Send + Sync> = Arc::new(UptimeClock::new());
    let broker = Arc::new(Mutex::new(HwBroker::with_transports(
        AdapterMode::HeadlessVirtual,
        Arc::clone(&clock),
        Box::new(VirtualPadTransport::new("t2-pad")),
        Box::new(VirtualTerminalTransport::new("t2-term")),
        Some(hub.root().to_path_buf()),
        DEFAULT_PSRAM_BUDGET_BYTES,
        false,
        60_000,
    )?));
    let hw_stop = Arc::new(AtomicBool::new(false));
    let hw_thread = {
        let stop = Arc::clone(&hw_stop);
        let svc = Arc::clone(&broker);
        let path = socket.clone();
        thread::spawn(move || run_owod_service_loop(&path, svc, stop))
    };

    let (mut stats_daemon, stats_wake) = StatsDaemon::connect(
        &socket,
        LIMIT,
        StatsConfig::new(500)?,
        FixedSampler,
        Arc::clone(&clock),
    )?;
    let stats_thread = thread::spawn(move || stats_daemon.run());

    let outcome = (|| -> Result {
        let mut rpc = RpcClient::connect(&socket, LIMIT)?;
        until(|| {
            let state = read_state(&mut rpc, "hw", "hw.display_active")?;
            Ok(state.is_object())
        })?;
        // Wake display so `owo-stats` actively samples `StatsSnapshot` at 2 Hz (500ms).
        let _ = rpc.dispatch_dynamic("hw", "wake", Map::new(), None)?;
        until(|| {
            let card = read_state(&mut rpc, "stats", "card")?;
            Ok(card["active"] == json!(true))
        })?;

        // Create a generic `/bin/sh` session (`GenericShellProfile`, zero legacy scraping).
        let _ = rpc.dispatch_dynamic(
            "ptyd",
            "session_create",
            serde_json::from_value(json!({
                "session_id": "pi-shell",
                "title": "Pi Shell",
                "program": "/bin/sh",
                "spawn_pty": false
            }))?,
            None,
        )?;

        // Patch explicit telemetry via `ptyd.session_telemetry`.
        let _ = rpc.dispatch_dynamic(
            "ptyd",
            "session_telemetry",
            serde_json::from_value(json!({
                "session_id": "pi-shell",
                "agent": "pi",
                "provider": "anthropic",
                "model": "claude-sonnet-4-6",
                "ctx_pct": 68,
                "status": "blocked",
                "attention_kind": "permission",
                "quota": { "provider": "anthropic", "five_h_pct": 33, "seven_d_pct": 12 }
            }))?,
            None,
        )?;

        // Verify `ptyd.overview`, `ptyd.telemetry`, `ptyd.usage`, `stats.card`, and `StatsSnapshot.ctx_pct`.
        until(|| {
            let overview = read_state(&mut rpc, "ptyd", STATE_KEY_OVERVIEW)?;
            let telemetry = read_state(&mut rpc, "ptyd", STATE_KEY_TELEMETRY)?;
            let usage = read_state(&mut rpc, "ptyd", STATE_KEY_USAGE)?;
            let card = read_state(&mut rpc, "stats", "card")?;
            let snap = rpc.dispatch_dynamic("stats", "snapshot", Map::new(), None)?;
            Ok(overview["sessions"][0]["telemetry_source"] == json!("explicit")
                && overview["sessions"][0]["agent"] == json!("pi")
                && overview["sessions"][0]["ctx_pct"] == json!(68)
                && overview["sessions"][0]["attention_kind"] == json!("permission")
                && telemetry["sessions"]["pi-shell"]["ctx_pct"] == json!(68)
                && usage["ctx_pct"] == json!(68)
                && card["ctx_pct"] == json!(68.0)
                && snap.get("snapshot").and_then(|s| s.get("ctx_pct")) == Some(&json!(68.0)))
        })?;

        // Clearing `ctx_pct: null` must clear stale `StatsSnapshot.ctx_pct` cleanly.
        let _ = rpc.dispatch_dynamic(
            "ptyd",
            "session_telemetry",
            serde_json::from_value(json!({ "session_id": "pi-shell", "ctx_pct": null }))?,
            None,
        )?;
        until(|| {
            let card = read_state(&mut rpc, "stats", "card")?;
            let snap = rpc.dispatch_dynamic("stats", "snapshot", Map::new(), None)?;
            Ok(card.get("ctx_pct").is_none()
                && snap
                    .get("snapshot")
                    .is_some_and(|s| s.is_object() && s.get("ctx_pct").is_none()))
        })?;

        // Re-set and verify `clear: true` also clears `ptyd.telemetry`, `ptyd.usage`, and `StatsSnapshot.ctx_pct`.
        let _ = rpc.dispatch_dynamic(
            "ptyd",
            "session_telemetry",
            serde_json::from_value(json!({ "session_id": "pi-shell", "ctx_pct": 55 }))?,
            None,
        )?;
        until(|| {
            let snap = rpc.dispatch_dynamic("stats", "snapshot", Map::new(), None)?;
            Ok(snap.get("snapshot").and_then(|s| s.get("ctx_pct")) == Some(&json!(55.0)))
        })?;

        let _ = rpc.dispatch_dynamic(
            "ptyd",
            "session_telemetry",
            serde_json::from_value(json!({ "session_id": "pi-shell", "clear": true }))?,
            None,
        )?;
        until(|| {
            let telemetry = read_state(&mut rpc, "ptyd", STATE_KEY_TELEMETRY)?;
            let card = read_state(&mut rpc, "stats", "card")?;
            let snap = rpc.dispatch_dynamic("stats", "snapshot", Map::new(), None)?;
            Ok(telemetry["session_count"] == json!(0)
                && card.get("ctx_pct").is_none()
                && snap
                    .get("snapshot")
                    .is_some_and(|s| s.is_object() && s.get("ctx_pct").is_none()))
        })?;

        Ok(())
    })();

    stats_wake.wake();
    let stats_join = stats_thread.join();
    hw_stop.store(true, Ordering::SeqCst);
    let hw_join = hw_thread.join();
    ptyd.stop();
    outcome?;
    stats_join.map_err(|_| "stats thread panicked")??;
    hw_join.map_err(|_| "hw broker thread panicked")??;
    Ok(())
}
