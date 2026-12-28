//! Tier 5 Control parity replays for `mux.screensaver_start`, `mux.screensaver_stop`, and
//! `mux.screensaver_status` across human UI (`⌘K` Command Palette -> `owod`), CLI, and MCP.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use owo_cli::rpc_client::RpcClient;
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::{
    audio_queue::MockAudioBackend,
    caffeine::Power,
    clock::ManualClock,
    render_target::MetalOffscreenTarget,
    runtime_bridge::{run_owod_mux_loop, MuxRuntime},
    screensaver::ScreensaverTrigger,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

use super::{invoke_frontend, until, Entry, Result, LIMIT};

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

fn invoke_command_palette(
    rt: &Arc<Mutex<MuxRuntime<MetalOffscreenTarget, ManualClock, MockAudioBackend>>>,
    query: &str,
) -> Result {
    let mut guard = rt.lock().map_err(|_| "Mux lock poisoned")?;
    let batch = InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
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
        ],
        extra: Map::new(),
    };
    let outcome = guard.inject_in_viewport(&batch, 1440, 900)?;
    if !outcome.dispatched.iter().any(|d| d.action.contains(query)) {
        return Err(format!(
            "Command Palette did not invoke '{query}': {:?}",
            outcome.dispatched
        )
        .into());
    }
    Ok(())
}

fn with_isolated_mux<F>(tag: &str, on_ac: bool, prestart: bool, f: F) -> Result<Value>
where
    F: FnOnce(
        &Path,
        &Arc<Mutex<MuxRuntime<MetalOffscreenTarget, ManualClock, MockAudioBackend>>>,
        &Arc<DisplayPowerProbe>,
    ) -> Result<Value>,
{
    let root = std::env::temp_dir().join(format!("ss-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let socket = root.join("owod.sock");
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;

    let probe = Arc::new(DisplayPowerProbe::default());
    probe.on_ac.store(on_ac, Ordering::SeqCst);

    let mut app = MuxRuntime::new_live(
        ManualClock::new(10_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::new(),
        Some(root.clone()),
    )?;
    let changes = app.install_caffeine(Box::new(Probe(Arc::clone(&probe))));
    if prestart {
        app.start_screensaver(ScreensaverTrigger::Manual);
    }
    let rt = Arc::new(Mutex::new(app));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let runtime = Arc::clone(&rt);
        let path = socket.clone();
        let shutdown = Arc::clone(&stop);
        thread::spawn(move || run_owod_mux_loop(&path, runtime, shutdown))
    };
    let client = {
        let runtime = Arc::clone(&rt);
        let path = socket.clone();
        let shutdown = Arc::clone(&stop);
        thread::spawn(move || MuxRuntime::run_caffeine(runtime, Some(path), changes, shutdown))
    };

    let result = (|| -> Result<Value> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        until(|| {
            Ok(observer
                .dispatch_dynamic("mux", "status", Map::new(), None)
                .is_ok())
        })?;
        f(&socket, &rt, &probe)
    })();

    stop.store(true, Ordering::Release);
    let client_join = client.join().map_err(|_| "Caffeine worker panicked");
    let worker_join = worker.join().map_err(|_| "Mux worker panicked");
    let _ = fs::remove_dir_all(&root);
    client_join?;
    worker_join??;
    result
}

fn screensaver_durable_state(mut status: Value) -> Value {
    if let Some(obj) = status.as_object_mut() {
        obj.remove("idle_elapsed_ms");
        obj.remove("active_elapsed_ms");
    }
    status
}

fn read_screensaver_via_mux_status(socket: &Path) -> Result<Value> {
    let mut observer = RpcClient::connect(socket, LIMIT)?;
    Ok(observer
        .dispatch_dynamic("mux", "status", Map::new(), None)?
        .get("screensaver")
        .cloned()
        .ok_or("missing screensaver payload")?)
}

fn owner_rpc_count(
    rt: &Arc<Mutex<MuxRuntime<MetalOffscreenTarget, ManualClock, MockAudioBackend>>>,
) -> Result<u64> {
    Ok(rt
        .lock()
        .map_err(|_| "Mux lock poisoned")?
        .screensaver_rpc_count())
}

fn has_display_awake_quad(
    rt: &Arc<Mutex<MuxRuntime<MetalOffscreenTarget, ManualClock, MockAudioBackend>>>,
) -> Result<bool> {
    let mut guard = rt.lock().map_err(|_| "Mux lock poisoned")?;
    let (scene, _) = guard.build_scene(1440, 900, 1.0)?;
    Ok(scene
        .quads
        .iter()
        .any(|q| q.id == "top_bar_display_awake" && q.kind == "decoration"))
}

fn run_start_trace(entry: Entry) -> Result<Value> {
    with_isolated_mux(&format!("start-{entry:?}"), true, false, |socket, rt, probe| {
        assert_eq!(probe.display_acquired.load(Ordering::SeqCst), 0);
        let rpc_before = owner_rpc_count(rt)?;
        match entry {
            Entry::Keyboard => invoke_command_palette(rt, "screensaver_start")?,
            Entry::Cli | Entry::Mcp => {
                let reply = invoke_frontend(entry, socket, "mux", "screensaver_start", json!({}))?
                    .ok_or("missing screensaver_start reply")?;
                assert_eq!(reply["screensaver"]["phase"], "active", "{reply}");
                assert_eq!(reply["screensaver"]["display_awake_active"], true, "{reply}");
                let rejected = invoke_frontend(
                    entry,
                    socket,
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
            let st = read_screensaver_via_mux_status(socket)?;
            Ok(st["phase"] == "active"
                && st["display_awake_active"] == true
                && owner_rpc_count(rt)? == rpc_before + 1)
        })?;
        thread::sleep(Duration::from_millis(50));
        let final_status = read_screensaver_via_mux_status(socket)?;
        let indicator = has_display_awake_quad(rt)?;
        assert!(indicator, "top_bar_display_awake decoration must render while active");
        assert_eq!(probe.display_acquired.load(Ordering::SeqCst), 1);
        assert_eq!(probe.display_released.load(Ordering::SeqCst), 0);
        Ok(json!({
            "phase": final_status["phase"],
            "active": final_status["active"],
            "trigger": final_status["trigger"],
            "display_awake_active": final_status["display_awake_active"],
            "indicator": indicator,
            "owner_rpcs": owner_rpc_count(rt)? - rpc_before,
            "display_acquired": probe.display_acquired.load(Ordering::SeqCst),
            "display_released": probe.display_released.load(Ordering::SeqCst),
        }))
    })
}

fn run_stop_trace(entry: Entry) -> Result<Value> {
    with_isolated_mux(&format!("stop-{entry:?}"), true, true, |socket, rt, probe| {
        assert_eq!(probe.display_acquired.load(Ordering::SeqCst), 1);
        assert_eq!(probe.display_released.load(Ordering::SeqCst), 0);
        let rpc_before = owner_rpc_count(rt)?;
        match entry {
            Entry::Keyboard => invoke_command_palette(rt, "screensaver_stop")?,
            Entry::Cli | Entry::Mcp => {
                let reply = invoke_frontend(entry, socket, "mux", "screensaver_stop", json!({}))?
                    .ok_or("missing screensaver_stop reply")?;
                assert_eq!(reply["screensaver"]["phase"], "inactive", "{reply}");
                assert_eq!(reply["screensaver"]["stop_reason"], "manual", "{reply}");
                assert_eq!(reply["screensaver"]["display_awake_active"], false, "{reply}");
                let rejected = invoke_frontend(
                    entry,
                    socket,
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
            let st = read_screensaver_via_mux_status(socket)?;
            Ok(st["phase"] == "inactive"
                && st["stop_reason"] == "manual"
                && st["display_awake_active"] == false
                && owner_rpc_count(rt)? == rpc_before + 1)
        })?;
        thread::sleep(Duration::from_millis(50));
        let final_status = read_screensaver_via_mux_status(socket)?;
        let indicator = has_display_awake_quad(rt)?;
        assert!(!indicator, "top_bar_display_awake must clear when stopped");
        assert_eq!(probe.display_acquired.load(Ordering::SeqCst), 1);
        assert_eq!(probe.display_released.load(Ordering::SeqCst), 1);
        Ok(json!({
            "phase": final_status["phase"],
            "active": final_status["active"],
            "stop_reason": final_status["stop_reason"],
            "display_awake_active": final_status["display_awake_active"],
            "indicator": indicator,
            "owner_rpcs": owner_rpc_count(rt)? - rpc_before,
            "display_acquired": probe.display_acquired.load(Ordering::SeqCst),
            "display_released": probe.display_released.load(Ordering::SeqCst),
        }))
    })
}

fn run_status_trace(entry: Entry) -> Result<Value> {
    with_isolated_mux(&format!("status-{entry:?}"), true, true, |socket, rt, probe| {
        let before = read_screensaver_via_mux_status(socket)?;
        let rpc_before = owner_rpc_count(rt)?;
        match entry {
            Entry::Keyboard => {
                invoke_command_palette(rt, "screensaver_status")?;
                let guard = rt.lock().map_err(|_| "Mux lock poisoned")?;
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
                let reply =
                    invoke_frontend(entry, socket, "mux", "screensaver_status", json!({}))?
                        .ok_or("missing screensaver_status reply")?;
                assert_eq!(
                    screensaver_durable_state(reply["screensaver"].clone()),
                    screensaver_durable_state(before.clone()),
                    "{reply}"
                );
                let rejected = invoke_frontend(
                    entry,
                    socket,
                    "mux",
                    "screensaver_status",
                    json!({"extra": "no"}),
                )?
                .ok_or("missing invalid-arg rejection")?;
                assert!(rejected.is_string(), "expected error string, got {rejected}");
            }
            _ => return Err("unsupported entry".into()),
        }
        until(|| Ok(owner_rpc_count(rt)? == rpc_before + 1))?;
        let after = read_screensaver_via_mux_status(socket)?;
        assert_eq!(
            screensaver_durable_state(after.clone()),
            screensaver_durable_state(before),
            "read-only screensaver_status must not mutate state"
        );
        assert_eq!(probe.display_acquired.load(Ordering::SeqCst), 1);
        assert_eq!(probe.display_released.load(Ordering::SeqCst), 0);
        Ok(json!({
            "phase": after["phase"],
            "display_awake_active": after["display_awake_active"],
            "config": after["config"],
            "owner_rpcs": owner_rpc_count(rt)? - rpc_before,
            "display_acquired": probe.display_acquired.load(Ordering::SeqCst),
            "display_released": probe.display_released.load(Ordering::SeqCst),
        }))
    })
}

fn replay(action: &str, case: &str, run: fn(Entry) -> Result<Value>) -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let trace = run(entry)?;
        println!("{action} {entry:?} {trace}");
        traces.push(trace);
    }
    let equal = |items: &[Value]| items.windows(2).all(|pair| pair[0] == pair[1]);
    if !equal(&traces) {
        return Err(format!("{action} traces diverged: {traces:?}").into());
    }
    // Deliberately divergent observation must be caught by the comparator.
    traces[0]["display_acquired"] = json!(99);
    assert!(!equal(&traces));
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
