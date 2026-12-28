//! Tier 5 OwO Control parity suite for terminal typography & zoom (`OwO-Workshop/owo-core#352`):
//! - `mux.font_size` across keyboard zoom (`⌘+` / `⌘-` / `⌘0`), `owo config set`, and `owo mcp`
//! - `mux.font_family` across Settings UI edit, `owo config set`, and `owo mcp`
//! - Live grid `(cols, rows)` recomputation and `ptyd.session_resize` `(xpixel, ypixel)` updates.

#![cfg(target_os = "macos")]

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_cli::execute_config_cmd;
use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::RpcClient;
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::runtime_bridge::{MuxRuntime, run_owod_mux_loop};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{Map, Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const CONTROL_LIMIT: Duration = Duration::from_secs(4);
const TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParityEntry {
    Ui,
    Cli,
    Mcp,
}

fn until<F: FnMut() -> TestResult<bool>>(mut predicate: F) -> TestResult {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if predicate()? {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(15));
    }
    Err("timed out waiting for typography Control parity convergence".into())
}

fn batch(events: Vec<InjectEvent>) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events,
        extra: Map::new(),
    }
}

fn run_font_size_parity_trace(entry: ParityEntry, root: &Path) -> TestResult<Value> {
    let socket = root.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(root))?;
    let _server = HubServer::bind(&socket, hub)?;

    let clock = ManualClock::new(50_000);
    let mut app = MuxRuntime::new(
        clock,
        SceneRasterTarget::new()?,
        MockAudioBackend::default(),
    )?;
    let host_wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&host_wakes);
    app.set_host_wake_callback(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    // Sync initial 1440x900 grid so we can verify cols/rows shrink cleanly when zooming in.
    app.shell_mut().sync_terminal_grid_for_viewport(1_440, 900);
    let initial_cols = app.shell().terminal().with_vt(|vt| vt.cols());
    let initial_rows = app.shell().terminal().with_vt(|vt| vt.rows());
    assert!((app.terminal_font_size() - 13.0).abs() < 1e-6);

    let rt = Arc::new(Mutex::new(app));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let runtime = Arc::clone(&rt);
        let path = socket.clone();
        let shutdown = Arc::clone(&stop);
        thread::spawn(move || run_owod_mux_loop(&path, runtime, shutdown))
    };

    let result = (|| -> TestResult<Value> {
        let mut observer = RpcClient::connect(&socket, CONTROL_LIMIT)?;
        until(|| {
            Ok(observer
                .dispatch_dynamic("mux", "status", Map::new(), None)
                .is_ok())
        })?;
        let wakes_before = host_wakes.load(Ordering::SeqCst);

        // Target: zoom from 13.0pt -> 15.0pt (+2 steps via Cmd+= twice, or direct CLI/MCP config.set).
        match entry {
            ParityEntry::Ui => {
                let mut guard = rt.lock().map_err(|_| "Mux lock")?;
                let _ = guard.inject_in_viewport(
                    &batch(vec![
                        InjectEvent::KeyTap {
                            key: "=".into(),
                            modifiers: vec!["cmd".into()],
                            count: 1,
                        },
                        InjectEvent::KeyTap {
                            key: "+".into(),
                            modifiers: vec!["cmd".into(), "shift".into()],
                            count: 1,
                        },
                    ]),
                    1_440,
                    900,
                )?;
            }
            ParityEntry::Cli => {
                let mut cli = RpcClient::connect(&socket, CONTROL_LIMIT)?;
                let mut out = Vec::new();
                execute_config_cmd(&mut cli, "set", &["mux.font_size=15".to_owned()], &mut out)?;
            }
            ParityEntry::Mcp => {
                let request = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "owo_config_set",
                        "arguments": {
                            "entries": [{"key": "mux.font_size", "value": 15.0}]
                        }
                    }
                });
                let mut mcp = McpServer::new(RpcClient::connect(&socket, CONTROL_LIMIT)?);
                let mut bytes = Vec::new();
                mcp.serve_stdio(Cursor::new(format!("{request}\n")), &mut bytes)?;
                let lines = String::from_utf8(bytes)?;
                let replies = lines
                    .lines()
                    .map(serde_json::from_str::<Value>)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let response = replies
                    .iter()
                    .find(|r| r["id"] == 1)
                    .ok_or("missing MCP owo_config_set response")?;
                assert!(
                    response.get("error").is_none(),
                    "MCP owo_config_set failed: {response}"
                );
            }
        }

        until(|| {
            let cfg = observer.call_raw("config.get", Map::new())?;
            let persisted_size = cfg["config"]["mux.font_size"].as_f64();
            let guard = rt.lock().map_err(|_| "Mux lock")?;
            let live_size = guard.terminal_font_size();
            let cols_shrunk = guard.shell().terminal().with_vt(|vt| vt.cols()) < initial_cols;
            let rows_shrunk = guard.shell().terminal().with_vt(|vt| vt.rows()) < initial_rows;
            Ok(persisted_size.is_some_and(|v| (v - 15.0).abs() < 1e-6)
                && (live_size - 15.0).abs() < 1e-6
                && cols_shrunk
                && rows_shrunk)
        })?;

        if !matches!(entry, ParityEntry::Ui) {
            assert!(
                host_wakes.load(Ordering::SeqCst) > wakes_before,
                "remote {entry:?} mux.font_size write must wake parked AppKit host"
            );
        }

        // Verify idempotent duplicate CLI write costs zero extra config_rev (including UI -> CLI whole-number parity).
        if matches!(entry, ParityEntry::Ui | ParityEntry::Cli) {
            let rev_before = observer.call_raw("config.get", Map::new())?["config_rev"]
                .as_u64()
                .unwrap_or(0);
            let mut cli = RpcClient::connect(&socket, CONTROL_LIMIT)?;
            let mut out = Vec::new();
            execute_config_cmd(&mut cli, "set", &["mux.font_size=15".to_owned()], &mut out)?;
            let rev_after = observer.call_raw("config.get", Map::new())?["config_rev"]
                .as_u64()
                .unwrap_or(0);
            assert_eq!(
                rev_after, rev_before,
                "idempotent duplicate mux.font_size write after {entry:?} must cost zero extra config revisions"
            );
        }

        let cfg = observer.call_raw("config.get", Map::new())?;
        let rpc_status = observer.dispatch_dynamic("mux", "status", Map::new(), None)?;
        let guard = rt.lock().map_err(|_| "Mux lock")?;
        let metrics = guard.shell().terminal_cell_metrics();
        Ok(json!({
            "persisted_size": cfg["config"]["mux.font_size"].as_f64(),
            "live_size": guard.terminal_font_size(),
            "status_size": rpc_status["font_size"].as_f64(),
            "status_cell_width": rpc_status["cell_width"].as_f64(),
            "status_line_height": rpc_status["line_height"].as_f64(),
            "cols": guard.shell().terminal().with_vt(|vt| vt.cols()),
            "rows": guard.shell().terminal().with_vt(|vt| vt.rows()),
            "cell_width": metrics.cell_width,
            "line_height": metrics.line_height,
        }))
    })();

    stop.store(true, Ordering::Release);
    worker.join().map_err(|_| "Mux worker join failed")??;
    result
}

fn run_font_family_parity_trace(entry: ParityEntry, root: &Path) -> TestResult<Value> {
    let socket = root.join("owod.sock");
    let hub = MicrokernelHub::open(HubConfig::in_dir(root))?;
    let _server = HubServer::bind(&socket, hub)?;

    let clock = ManualClock::new(60_000);
    let mut app = MuxRuntime::new(
        clock,
        SceneRasterTarget::new()?,
        MockAudioBackend::default(),
    )?;
    let host_wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&host_wakes);
    app.set_host_wake_callback(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    app.shell_mut().sync_terminal_grid_for_viewport(1_440, 900);
    assert_eq!(app.terminal_font_family(), "0xProto");

    let rt = Arc::new(Mutex::new(app));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let runtime = Arc::clone(&rt);
        let path = socket.clone();
        let shutdown = Arc::clone(&stop);
        thread::spawn(move || run_owod_mux_loop(&path, runtime, shutdown))
    };

    let result = (|| -> TestResult<Value> {
        let mut observer = RpcClient::connect(&socket, CONTROL_LIMIT)?;
        until(|| {
            Ok(observer
                .dispatch_dynamic("mux", "status", Map::new(), None)
                .is_ok())
        })?;
        let wakes_before = host_wakes.load(Ordering::SeqCst);

        match entry {
            ParityEntry::Ui => {
                let mut guard = rt.lock().map_err(|_| "Mux lock")?;
                // Open Settings UI, search mux.font_family, begin inline edit, type "Menlo", commit Enter.
                let _ = guard.inject_in_viewport(
                    &batch(vec![InjectEvent::KeyTap {
                        key: ",".into(),
                        modifiers: vec!["cmd".into()],
                        count: 1,
                    }]),
                    1_440,
                    900,
                )?;
                guard
                    .shell_mut()
                    .settings_mut()
                    .set_search_query("mux.font_family");
                let _ = guard.inject_in_viewport(
                    &batch(vec![InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some("settings_edit_mux.font_family".into()),
                        meta: false,
                    }]),
                    1_440,
                    900,
                )?;
                // Clear existing "0xProto" draft and type "Menlo" + Enter through real settings edit flow.
                for _ in 0..16 {
                    let _ = guard.inject_in_viewport(
                        &batch(vec![InjectEvent::KeyTap {
                            key: "Backspace".into(),
                            modifiers: Vec::new(),
                            count: 1,
                        }]),
                        1_440,
                        900,
                    )?;
                }
                let _ = guard.inject_in_viewport(
                    &batch(vec![
                        InjectEvent::Text {
                            text: "Menlo".into(),
                        },
                        InjectEvent::KeyTap {
                            key: "Enter".into(),
                            modifiers: Vec::new(),
                            count: 1,
                        },
                    ]),
                    1_440,
                    900,
                )?;
            }
            ParityEntry::Cli => {
                let mut cli = RpcClient::connect(&socket, CONTROL_LIMIT)?;
                let mut out = Vec::new();
                execute_config_cmd(
                    &mut cli,
                    "set",
                    &["mux.font_family=Menlo".to_owned()],
                    &mut out,
                )?;
            }
            ParityEntry::Mcp => {
                let request = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {
                        "name": "owo_config_set",
                        "arguments": {
                            "entries": [{"key": "mux.font_family", "value": "Menlo"}]
                        }
                    }
                });
                let mut mcp = McpServer::new(RpcClient::connect(&socket, CONTROL_LIMIT)?);
                let mut bytes = Vec::new();
                mcp.serve_stdio(Cursor::new(format!("{request}\n")), &mut bytes)?;
                let lines = String::from_utf8(bytes)?;
                let replies = lines
                    .lines()
                    .map(serde_json::from_str::<Value>)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let response = replies
                    .iter()
                    .find(|r| r["id"] == 1)
                    .ok_or("missing MCP owo_config_set response")?;
                assert!(
                    response.get("error").is_none(),
                    "MCP owo_config_set failed: {response}"
                );
            }
        }

        until(|| {
            let cfg = observer.call_raw("config.get", Map::new())?;
            let persisted = cfg["config"]["mux.font_family"] == json!("Menlo");
            let guard = rt.lock().map_err(|_| "Mux lock")?;
            Ok(persisted && guard.terminal_font_family() == "Menlo")
        })?;

        if !matches!(entry, ParityEntry::Ui) {
            assert!(
                host_wakes.load(Ordering::SeqCst) > wakes_before,
                "remote {entry:?} mux.font_family write must wake parked AppKit host"
            );
        }

        let cfg = observer.call_raw("config.get", Map::new())?;
        let rpc_status = observer.dispatch_dynamic("mux", "status", Map::new(), None)?;
        let guard = rt.lock().map_err(|_| "Mux lock")?;
        Ok(json!({
            "persisted_family": cfg["config"]["mux.font_family"],
            "live_family": guard.terminal_font_family(),
            "status_family": rpc_status["font_family"],
            "cols": guard.shell().terminal().with_vt(|vt| vt.cols()),
            "rows": guard.shell().terminal().with_vt(|vt| vt.rows()),
        }))
    })();

    stop.store(true, Ordering::Release);
    worker.join().map_err(|_| "Mux worker join failed")??;
    result
}

#[test]
fn typography_and_zoom_tier5_control_parity_across_ui_cli_and_mcp() -> TestResult {
    let mut size_traces = Vec::new();
    for (idx, entry) in [ParityEntry::Ui, ParityEntry::Cli, ParityEntry::Mcp]
        .into_iter()
        .enumerate()
    {
        let root = std::env::temp_dir().join(format!("tz-sz-{}-{idx}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = run_font_size_parity_trace(entry, &root);
        let _ = fs::remove_dir_all(&root);
        let trace = res?;
        println!("mux.font_size {entry:?} {trace}");
        size_traces.push(trace);
    }
    assert!(
        size_traces.windows(2).all(|w| w[0] == w[1]),
        "mux.font_size traces diverged across UI/CLI/MCP: {size_traces:?}"
    );
    let mut mutated_size = size_traces.clone();
    mutated_size[0]["live_size"] = json!(13.0);
    assert!(
        !mutated_size.windows(2).all(|w| w[0] == w[1]),
        "parity comparator must detect synthetic font_size divergence"
    );

    let mut family_traces = Vec::new();
    for (idx, entry) in [ParityEntry::Ui, ParityEntry::Cli, ParityEntry::Mcp]
        .into_iter()
        .enumerate()
    {
        let root = std::env::temp_dir().join(format!("tz-fm-{}-{idx}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = run_font_family_parity_trace(entry, &root);
        let _ = fs::remove_dir_all(&root);
        let trace = res?;
        println!("mux.font_family {entry:?} {trace}");
        family_traces.push(trace);
    }
    assert!(
        family_traces.windows(2).all(|w| w[0] == w[1]),
        "mux.font_family traces diverged across UI/CLI/MCP: {family_traces:?}"
    );
    let mut mutated_fam = family_traces.clone();
    mutated_fam[0]["live_family"] = json!("0xProto");
    assert!(
        !mutated_fam.windows(2).all(|w| w[0] == w[1]),
        "parity comparator must detect synthetic font_family divergence"
    );

    println!(
        "{}",
        json!({
            "action": "config.set(mux.font_family, mux.font_size) + Cmd+/-/0 zoom",
            "entries": ["Ui", "Cli", "Mcp"],
            "duplicate_control": "detected",
            "status": "verified"
        })
    );
    Ok(())
}

#[test]
fn cmd_zoom_shortcuts_recompute_grid_and_reset_to_default() -> TestResult {
    use owo_mux::shell::BoringShell;

    let mut shell = BoringShell::new();
    let clock = ManualClock::new(100);
    shell.sync_terminal_grid_for_viewport(1_440, 900);
    let base_cols = shell.terminal().with_vt(|vt| vt.cols());
    let base_rows = shell.terminal().with_vt(|vt| vt.rows());
    let base_size = shell.terminal_font_size();
    assert!((base_size - 13.0).abs() < 1e-6);

    // Zoom in twice (Cmd+= and Cmd+Shift++): font grows 13 -> 15, cols/rows shrink, PTY resize queued.
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![
            InjectEvent::KeyTap {
                key: "=".into(),
                modifiers: vec!["cmd".into()],
                count: 1,
            },
            InjectEvent::KeyTap {
                key: "+".into(),
                modifiers: vec!["cmd".into(), "shift".into()],
                count: 1,
            },
        ]),
        &clock,
        1_440,
        900,
    );
    assert!((shell.terminal_font_size() - 15.0).abs() < 1e-6);
    assert!(shell.terminal().with_vt(|vt| vt.cols()) < base_cols);
    assert!(shell.terminal().with_vt(|vt| vt.rows()) < base_rows);
    let actions = shell.take_pty_actions();
    let resize_dims = actions.iter().rev().find_map(|a| match a {
        owo_mux::shell::PtyShellAction::ResizeSession { cols, rows, .. } => Some((*cols, *rows)),
        _ => None,
    });
    assert_eq!(
        resize_dims,
        Some((
            shell.terminal().with_vt(|vt| vt.cols()),
            shell.terminal().with_vt(|vt| vt.rows())
        )),
        "zoom must queue PtyShellAction::ResizeSession matching zoomed (cols, rows)"
    );
    let zoomed_metrics = shell.terminal_cell_metrics();
    let (xp, yp) = owo_mux::raster::terminal_pixel_dims_with_metrics(
        shell.terminal().with_vt(|vt| vt.cols()),
        shell.terminal().with_vt(|vt| vt.rows()),
        zoomed_metrics,
    );
    assert!(xp > 0 && yp > 0);
    assert!(
        zoomed_metrics.cell_width > 8.0 && zoomed_metrics.line_height > 21.0,
        "15pt metrics must exceed 13pt default metrics: {zoomed_metrics:?}"
    );

    // Zoom out once (Cmd+-): 15 -> 14.
    clock.advance_ms(100);
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::KeyTap {
            key: "-".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }]),
        &clock,
        1_440,
        900,
    );
    assert!((shell.terminal_font_size() - 14.0).abs() < 1e-6);

    // Reset (Cmd+0): returns to 13.0 and exact base grid (cols, rows).
    clock.advance_ms(100);
    let _ = shell.inject_batch_in_viewport(
        &batch(vec![InjectEvent::KeyTap {
            key: "0".into(),
            modifiers: vec!["cmd".into()],
            count: 1,
        }]),
        &clock,
        1_440,
        900,
    );
    assert!((shell.terminal_font_size() - 13.0).abs() < 1e-6);
    assert_eq!(shell.terminal().with_vt(|vt| vt.cols()), base_cols);
    assert_eq!(shell.terminal().with_vt(|vt| vt.rows()), base_rows);
    Ok(())
}

#[test]
fn settings_ui_font_size_stepper_bounds_and_null_reset() -> TestResult {
    use owo_mux::shell::BoringShell;

    let mut shell = BoringShell::new();
    let clock = ManualClock::new(200);
    shell.sync_terminal_grid_for_viewport(1_440, 900);

    // 1. Settings UI `+` / `-` stepper must move mux.font_size cleanly by 1pt (not stick at 13.0).
    let settings = shell.settings_mut();
    assert!(settings.apply_click("settings_inc_mux.font_size", 200));
    assert!((settings.terminal_font_size() - 14.0).abs() < 1e-6);
    assert!(settings.apply_click("settings_dec_mux.font_size", 210));
    assert!((settings.terminal_font_size() - 13.0).abs() < 1e-6);

    // 2. Minimum/maximum schema bounds (8.0..=36.0) must reject out-of-range values.
    assert!(
        settings
            .set_value("mux.font_size", json!(4.0), 220)
            .is_err(),
        "mux.font_size below 8.0 must be rejected by schema bounds"
    );
    assert!(
        settings
            .set_value("mux.font_size", json!(99.0), 230)
            .is_err(),
        "mux.font_size above 36.0 must be rejected by schema bounds"
    );
    assert!(
        settings
            .set_value("mux.font_family", json!("  Menlo  "), 240)
            .is_ok()
    );
    assert_eq!(settings.terminal_font_family(), "Menlo");

    // 3. Explicit Value::Null in owod config.get map resets both keys cleanly to defaults.
    let mut cfg = Map::new();
    cfg.insert("mux.font_family".into(), Value::Null);
    cfg.insert("mux.font_size".into(), Value::Null);
    let _ = settings.sync_from_config_map(&cfg, Some(10));
    assert_eq!(settings.terminal_font_family(), "0xProto");
    assert!((settings.terminal_font_size() - 13.0).abs() < 1e-6);
    let _ = clock;
    Ok(())
}
