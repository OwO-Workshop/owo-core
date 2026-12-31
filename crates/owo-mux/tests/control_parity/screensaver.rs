//! Tier 5 Control parity replays for `mux.screensaver_start`, `mux.screensaver_stop`, and
//! `mux.screensaver_status` across human UI (`⌘K` Command Palette -> `owod`), CLI, and MCP.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use owo_ctl::InjectEvent;
use owo_mux::{caffeine::Power, screensaver::ScreensaverTrigger};
use serde_json::{json, Value};

use super::{
    assert_parity_traces_match, assert_real_fault_rejected, invoke_frontend, until, Entry,
    MuxControlFixture, Result,
};

#[derive(Default)]
struct DisplayPowerProbe {
    on_ac: AtomicBool,
    system_acquired: AtomicUsize,
    system_released: AtomicUsize,
    display_acquired: AtomicUsize,
    display_released: AtomicUsize,
}

struct Probe(Arc<DisplayPowerProbe>);

impl Power for Probe {
    fn on_ac(&self) -> std::result::Result<bool, String> {
        Ok(self.0.on_ac.load(Ordering::SeqCst))
    }
    fn acquire(&self) -> std::result::Result<u32, String> {
        self.0.system_acquired.fetch_add(1, Ordering::SeqCst);
        Ok(11)
    }
    fn acquire_display(&self) -> std::result::Result<u32, String> {
        self.0.display_acquired.fetch_add(1, Ordering::SeqCst);
        Ok(22)
    }
    fn release(&self, id: u32) -> std::result::Result<(), String> {
        match id {
            11 => {
                self.0.system_released.fetch_add(1, Ordering::SeqCst);
            }
            22 => {
                self.0.display_released.fetch_add(1, Ordering::SeqCst);
            }
            other => return Err(format!("unexpected assertion id {other}")),
        }
        Ok(())
    }
}

fn invoke_command_palette(fixture: &MuxControlFixture, query: &str) -> Result {
    let outcome = fixture.inject_typed(&[
        InjectEvent::KeyTap {
            key: "k".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        },
        InjectEvent::Text {
            text: query.into(),
        },
        InjectEvent::KeyTap {
            key: "enter".into(),
            modifiers: Vec::new(),
            count: 1,
        },
    ])?;
    let dispatched_count = outcome
        .get("dispatched_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if dispatched_count < 3 {
        return Err(format!("Command Palette did not invoke '{query}': {outcome}").into());
    }
    Ok(())
}

fn spawn_screensaver_fixture(
    tag: &str,
    on_ac: bool,
    prestart: bool,
) -> Result<(MuxControlFixture, Arc<DisplayPowerProbe>)> {
    let probe = Arc::new(DisplayPowerProbe::default());
    probe.on_ac.store(on_ac, Ordering::SeqCst);
    let fixture = MuxControlFixture::builder(format!("ss-{tag}"))
        .clock_ms(10_000)
        .caffeine_power(Box::new(Probe(Arc::clone(&probe))))
        .with_runtime_setup(move |app| {
            if prestart {
                app.start_screensaver(ScreensaverTrigger::Manual);
            }
            Ok(())
        })
        .spawn()?;
    Ok((fixture, probe))
}

fn screensaver_durable_state(mut status: Value) -> Value {
    if let Some(obj) = status.as_object_mut() {
        obj.remove("idle_elapsed_ms");
        obj.remove("active_elapsed_ms");
    }
    status
}

fn read_screensaver_via_mux_status(fixture: &MuxControlFixture) -> Result<Value> {
    Ok(fixture
        .status()?
        .get("screensaver")
        .cloned()
        .ok_or("missing screensaver payload")?)
}

fn owner_rpc_count(fixture: &MuxControlFixture) -> Result<u64> {
    Ok(fixture
        .controller()
        .lock()
        .map_err(|_| "Mux lock poisoned")?
        .runtime()
        .screensaver_rpc_count())
}

fn has_display_awake_quad(fixture: &MuxControlFixture) -> Result<bool> {
    let mut ctrl = fixture.controller().lock().map_err(|_| "Mux lock poisoned")?;
    let (scene, _) = ctrl.runtime_mut().build_scene(1440, 900, 1.0)?;
    Ok(scene
        .quads
        .iter()
        .any(|q| q.id == "top_bar_display_awake" && q.kind == "decoration"))
}

fn run_start_trace(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let (fixture, probe) = spawn_screensaver_fixture(&format!("start-{entry:?}"), true, false)?;
    assert_eq!(probe.display_acquired.load(Ordering::SeqCst), 0);
    let rpc_before = owner_rpc_count(&fixture)?;
    match entry {
        Entry::Keyboard => invoke_command_palette(&fixture, "screensaver_start")?,
        Entry::Cli | Entry::Mcp => {
            let reply =
                invoke_frontend(entry, fixture.socket(), "mux", "screensaver_start", json!({}))?
                    .ok_or("missing screensaver_start reply")?;
            assert_eq!(reply["screensaver"]["phase"], "active", "{reply}");
            assert_eq!(reply["screensaver"]["display_awake_active"], true, "{reply}");
            let rejected = invoke_frontend(
                entry,
                fixture.socket(),
                "mux",
                "screensaver_start",
                json!({"unexpected": true}),
            )?
            .ok_or("missing invalid-arg rejection")?;
            assert!(rejected.is_string(), "expected error string, got {rejected}");
        }
        _ => return Err("unsupported entry".into()),
    }
    until(|| {
        let st = read_screensaver_via_mux_status(&fixture)?;
        Ok(st["phase"] == "active"
            && st["display_awake_active"] == true
            && owner_rpc_count(&fixture)? == rpc_before + 1)
    })?;
    if inject_duplicate_leaf {
        let _ = invoke_frontend(
            Entry::Cli,
            fixture.socket(),
            "mux",
            "screensaver_start",
            json!({}),
        )?;
        until(|| Ok(owner_rpc_count(&fixture)? == rpc_before + 2))?;
    }
    let final_status = read_screensaver_via_mux_status(&fixture)?;
    let indicator = has_display_awake_quad(&fixture)?;
    assert!(indicator, "top_bar_display_awake decoration must render while active");
    assert_eq!(probe.display_acquired.load(Ordering::SeqCst), 1);
    assert_eq!(probe.display_released.load(Ordering::SeqCst), 0);
    let trace = json!({
        "phase": final_status["phase"],
        "active": final_status["active"],
        "trigger": final_status["trigger"],
        "display_awake_active": final_status["display_awake_active"],
        "indicator": indicator,
        "owner_rpcs": owner_rpc_count(&fixture)? - rpc_before,
        "display_acquired": probe.display_acquired.load(Ordering::SeqCst),
        "display_released": probe.display_released.load(Ordering::SeqCst),
    });
    fixture.shutdown()?;
    Ok(trace)
}

fn run_stop_trace(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let (fixture, probe) = spawn_screensaver_fixture(&format!("stop-{entry:?}"), true, true)?;
    assert_eq!(probe.display_acquired.load(Ordering::SeqCst), 1);
    assert_eq!(probe.display_released.load(Ordering::SeqCst), 0);
    let rpc_before = owner_rpc_count(&fixture)?;
    match entry {
        Entry::Keyboard => invoke_command_palette(&fixture, "screensaver_stop")?,
        Entry::Cli | Entry::Mcp => {
            let reply =
                invoke_frontend(entry, fixture.socket(), "mux", "screensaver_stop", json!({}))?
                    .ok_or("missing screensaver_stop reply")?;
            assert_eq!(reply["screensaver"]["phase"], "inactive", "{reply}");
            assert_eq!(reply["screensaver"]["stop_reason"], "manual", "{reply}");
            assert_eq!(reply["screensaver"]["display_awake_active"], false, "{reply}");
            let rejected = invoke_frontend(
                entry,
                fixture.socket(),
                "mux",
                "screensaver_stop",
                json!({"unexpected": 1}),
            )?
            .ok_or("missing invalid-arg rejection")?;
            assert!(rejected.is_string(), "expected error string, got {rejected}");
        }
        _ => return Err("unsupported entry".into()),
    }
    until(|| {
        let st = read_screensaver_via_mux_status(&fixture)?;
        Ok(st["phase"] == "inactive"
            && st["stop_reason"] == "manual"
            && st["display_awake_active"] == false
            && owner_rpc_count(&fixture)? == rpc_before + 1)
    })?;
    if inject_duplicate_leaf {
        let _ = invoke_frontend(
            Entry::Cli,
            fixture.socket(),
            "mux",
            "screensaver_stop",
            json!({}),
        )?;
        until(|| Ok(owner_rpc_count(&fixture)? == rpc_before + 2))?;
    }
    let final_status = read_screensaver_via_mux_status(&fixture)?;
    let indicator = has_display_awake_quad(&fixture)?;
    assert!(!indicator, "top_bar_display_awake must clear when stopped");
    assert_eq!(probe.display_acquired.load(Ordering::SeqCst), 1);
    assert_eq!(probe.display_released.load(Ordering::SeqCst), 1);
    let trace = json!({
        "phase": final_status["phase"],
        "active": final_status["active"],
        "stop_reason": final_status["stop_reason"],
        "display_awake_active": final_status["display_awake_active"],
        "indicator": indicator,
        "owner_rpcs": owner_rpc_count(&fixture)? - rpc_before,
        "display_acquired": probe.display_acquired.load(Ordering::SeqCst),
        "display_released": probe.display_released.load(Ordering::SeqCst),
    });
    fixture.shutdown()?;
    Ok(trace)
}

fn run_status_trace(entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    let (fixture, probe) = spawn_screensaver_fixture(&format!("status-{entry:?}"), true, true)?;
    let before = read_screensaver_via_mux_status(&fixture)?;
    let rpc_before = owner_rpc_count(&fixture)?;
    match entry {
        Entry::Keyboard => {
            invoke_command_palette(&fixture, "screensaver_status")?;
            let ctrl = fixture.controller().lock().map_err(|_| "Mux lock poisoned")?;
            let guard = ctrl.runtime();
            assert!(
                guard.shell().settings().is_open,
                "⌘K screensaver_status must open Settings status view for human feedback"
            );
            assert!(
                guard
                    .shell()
                    .settings()
                    .visible_entries()
                    .iter()
                    .any(|e| e.key == "mux.screensaver.power_mode"),
                "⌘K screensaver_status must filter Settings to mux.screensaver entries"
            );
        }
        Entry::Cli | Entry::Mcp => {
            let reply = invoke_frontend(
                entry,
                fixture.socket(),
                "mux",
                "screensaver_status",
                json!({}),
            )?
            .ok_or("missing screensaver_status reply")?;
            assert_eq!(
                screensaver_durable_state(reply["screensaver"].clone()),
                screensaver_durable_state(before.clone()),
                "{reply}"
            );
            let rejected = invoke_frontend(
                entry,
                fixture.socket(),
                "mux",
                "screensaver_status",
                json!({"extra": "no"}),
            )?
            .ok_or("missing invalid-arg rejection")?;
            assert!(rejected.is_string(), "expected error string, got {rejected}");
        }
        _ => return Err("unsupported entry".into()),
    }
    until(|| Ok(owner_rpc_count(&fixture)? == rpc_before + 1))?;
    if inject_duplicate_leaf {
        let _ = invoke_frontend(
            Entry::Cli,
            fixture.socket(),
            "mux",
            "screensaver_status",
            json!({}),
        )?;
        until(|| Ok(owner_rpc_count(&fixture)? == rpc_before + 2))?;
    }
    let after = read_screensaver_via_mux_status(&fixture)?;
    assert_eq!(
        screensaver_durable_state(after.clone()),
        screensaver_durable_state(before),
        "read-only screensaver_status must not mutate state"
    );
    assert_eq!(probe.display_acquired.load(Ordering::SeqCst), 1);
    assert_eq!(probe.display_released.load(Ordering::SeqCst), 0);
    let trace = json!({
        "phase": after["phase"],
        "display_awake_active": after["display_awake_active"],
        "config": after["config"],
        "owner_rpcs": owner_rpc_count(&fixture)? - rpc_before,
        "display_acquired": probe.display_acquired.load(Ordering::SeqCst),
        "display_released": probe.display_released.load(Ordering::SeqCst),
    });
    fixture.shutdown()?;
    Ok(trace)
}

fn replay(action: &str, case: &str, run: fn(Entry, bool) -> Result<Value>) -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let trace = run(entry, false)?;
        println!("{action} {entry:?} {trace}");
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, action)?;
    // REAL fixture-level duplicate RPC through `owod`: final screensaver phase & display_awake
    // state match identically while `owner_rpcs` increments 1 -> 2 and the comparator rejects it.
    let fault = run(Entry::Mcp, true)?;
    assert_real_fault_rejected(&traces[0], &fault, &["phase", "display_awake_active"], action)?;
    println!(
        "{}",
        json!({"action": action, "case": case, "divergence_check": "detected", "status": "verified"})
    );
    Ok(())
}

pub fn start() -> Result {
    replay(
        "mux.screensaver_start",
        "Start Screensaver on AC acquires PreventUserIdleDisplaySleep once and renders chrome indicator",
        run_start_trace,
    )
}

pub fn stop() -> Result {
    replay(
        "mux.screensaver_stop",
        "Stop Screensaver routes via owod with stop_reason=manual, releases PreventUserIdleDisplaySleep once, and clears chrome indicator",
        run_stop_trace,
    )
}

pub fn status() -> Result {
    replay(
        "mux.screensaver_status",
        "Read-only status hits owner once across ⌘K UI, CLI, and MCP with zero mutations",
        run_status_trace,
    )
}
