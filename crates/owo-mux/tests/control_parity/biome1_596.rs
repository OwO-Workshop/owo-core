//! Tier 5 Control Parity (`PROG-104`) for `#596`: Biome #1 (`minimal`), selectable color scheme
//! presets, fail-closed WCAG 2.1 AA custom color schemes, and live `268×92` System Metrics strip.
//!
//! Runs THREE independent isolated `owod` + connected `MuxRuntime` (`run_owod_mux_loop`) traces —
//! one per entry point (`Entry::Settings` Mux UI, `Entry::Cli`, `Entry::Mcp`) — proving identical
//! starting-state convergence, exact `config_rev` increments on valid writes, identical `mux.capture`
//! wire fields + rendered RGB tokens + live `SYSTEM METRICS` strip, and identical fail-closed
//! rejection (`0` `config_rev` bump) on low-contrast custom palettes.

use std::io::Cursor;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::RpcClient;
use owo_ctl::model::{CaptureRequest, InjectBatchParams};
use owo_ctl::sim::SimClock;
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxRuntime};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

use super::{until_with, Entry, Result, TempDirGuard, LIMIT};

fn call_mcp_tool(
    server: &mut McpServer<UnixStream>,
    id: u64,
    tool: &str,
    args: Value,
) -> Result<Value> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });
    let mut input = Cursor::new(format!("{req}\n").into_bytes());
    let mut output = Vec::new();
    server.serve_stdio(&mut input, &mut output)?;
    let line = String::from_utf8(output)?;
    let resp: Value = serde_json::from_str(line.trim())?;
    Ok(resp)
}

fn valid_custom_palette() -> Value {
    json!({
        "bg": "#0b1020",
        "surface": "#12182b",
        "chrome": "#182038",
        "term_bg": "#080c18",
        "border": "#2a3556",
        "text": "#f1f5f9",
        "muted": "#94a3b8",
        "accent": "#38bdf8",
        "accent2": "#a78bfa"
    })
}

fn invalid_low_contrast_palette() -> Value {
    json!({
        "bg": "#111111",
        "surface": "#151515",
        "chrome": "#191919",
        "term_bg": "#111111",
        "border": "#222222",
        "text": "#222222",
        "muted": "#333333",
        "accent": "#555555",
        "accent2": "#666666"
    })
}

fn read_display_config(cli: &mut RpcClient<UnixStream>) -> Result<(u64, Map<String, Value>)> {
    let mut params = Map::new();
    params.insert(
        "keys".into(),
        json!([
            "display.biome",
            "display.color_scheme",
            "display.custom_palette"
        ]),
    );
    let resp = cli.call_raw("config.get", params)?;
    let rev = resp.get("config_rev").and_then(Value::as_u64).unwrap_or(0);
    let cfg = resp
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .ok_or("config.get missing config object")?;
    Ok((rev, cfg))
}

fn click_batch(target_id: &str) -> Result<InjectBatchParams> {
    Ok(serde_json::from_value(json!({
        "surface": "mux",
        "events": [{
            "kind": "pointer_click",
            "x": 0.0,
            "y": 0.0,
            "button": "left",
            "count": 1,
            "target_id": target_id,
            "meta": false
        }]
    }))?)
}

fn capture_connected_mux(
    rt: &Arc<Mutex<MuxRuntime<SceneRasterTarget, ManualClock, MockAudioBackend>>>,
) -> Result<Value> {
    let mut guard = rt.lock().map_err(|_| "Mux lock poisoned")?;
    let req = CaptureRequest {
        surface: Some("mux".into()),
        out_path: None,
        width: Some(1440),
        height: Some(900),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    };
    let cap = guard.capture(&req)?;
    let (scene, _) = guard.shell_mut().build_scene(1440, 900, 1.0, 10_000)?;
    let has_metrics_header = scene.texts.iter().any(|t| t.text == "SYSTEM METRICS");
    let has_placeholder = scene.texts.iter().any(|t| {
        matches!(
            t.text.as_str(),
            "clean-studio" | "0.0% idle" | "0 MB" | "owo-buddy: paused"
        )
    });
    assert!(has_metrics_header, "Biome #1 must render SYSTEM METRICS");
    assert!(
        !has_placeholder,
        "Biome #1 must emit zero retired static placeholder strings"
    );
    let theme = guard.shell().resolved_theme();
    Ok(json!({
        "biome": guard.shell().active_biome_id(),
        "color_scheme": cap.color_scheme,
        "chrome_style": cap.chrome_style,
        "slot_mode": cap.slot_mode,
        "has_metrics_header": has_metrics_header,
        "has_placeholder": has_placeholder,
        "bg": [theme.tokens.bg.r, theme.tokens.bg.g, theme.tokens.bg.b],
        "accent": [theme.tokens.accent.r, theme.tokens.accent.g, theme.tokens.accent.b],
    }))
}

fn run_entry_trace(entry: Entry, root: &Path) -> Result<Value> {
    let sock_path = root.join("owod.sock");
    let hub_cfg = HubConfig::in_dir(root);
    let hub = MicrokernelHub::open_with_clock(hub_cfg, Arc::new(SimClock::new(100_000)))?;
    let mut server = HubServer::bind(&sock_path, hub)?;
    until_with(LIMIT, || Ok(sock_path.exists()))?;

    let rt = Arc::new(Mutex::new(
        MuxRuntime::new_demo(
            ManualClock::new(10_000),
            SceneRasterTarget::new()?,
            MockAudioBackend::new(),
        )?
        .with_owo_home(root.to_path_buf()),
    ));
    let stop = Arc::new(AtomicBool::new(false));
    let worker = {
        let runtime = Arc::clone(&rt);
        let path = sock_path.clone();
        let shutdown = Arc::clone(&stop);
        thread::spawn(move || run_owod_mux_loop(&path, runtime, shutdown))
    };

    let trace_res = (|| -> Result<Value> {
        let mut observer = RpcClient::connect(&sock_path, LIMIT)?;
        until_with(LIMIT, || {
            Ok(observer
                .dispatch_dynamic("mux", "status", Map::new(), None)
                .is_ok())
        })?;

        let (rev_initial, _) = read_display_config(&mut observer)?;

        // Phase 1: Select Biome #1 + `nord-clean` preset through the entry point.
        match entry {
            Entry::Settings => {
                let mut guard = rt.lock().map_err(|_| "Mux lock")?;
                let _ = guard.inject(&click_batch("top_bar_palette_picker")?)?;
                let _ = guard.inject(&click_batch("palette_scheme_nord-clean")?)?;
            }
            Entry::Cli => {
                let mut cli = RpcClient::connect(&sock_path, LIMIT)?;
                let mut params = Map::new();
                params.insert(
                    "entries".into(),
                    json!([
                        { "key": "display.biome", "value": "minimal" },
                        { "key": "display.color_scheme", "value": "nord-clean" }
                    ]),
                );
                let _ = cli.call_raw("config.set", params)?;
            }
            Entry::Mcp => {
                let mut mcp = McpServer::new(RpcClient::connect(&sock_path, LIMIT)?);
                let resp = call_mcp_tool(
                    &mut mcp,
                    1,
                    "owo_config_set",
                    json!({
                        "entries": [
                            { "key": "display.biome", "value": "minimal" },
                            { "key": "display.color_scheme", "value": "nord-clean" }
                        ]
                    }),
                )?;
                assert_eq!(
                    resp["result"]["isError"],
                    Value::Bool(false),
                    "unexpected MCP preset error: {resp}"
                );
            }
            other => return Err(format!("unsupported entry {other:?}").into()),
        }

        until_with(LIMIT, || {
            let (rev, cfg) = read_display_config(&mut observer)?;
            let mux_synced = rt
                .lock()
                .map_err(|_| "Mux lock")?
                .shell()
                .active_color_scheme()
                == "nord-clean";
            Ok(rev == rev_initial + 1
                && cfg.get("display.biome") == Some(&json!("minimal"))
                && cfg.get("display.color_scheme") == Some(&json!("nord-clean"))
                && mux_synced)
        })?;
        let (rev_after_preset, _) = read_display_config(&mut observer)?;
        assert_eq!(
            rev_after_preset,
            rev_initial + 1,
            "{entry:?}: preset switch must increment owod config_rev by exactly +1"
        );
        let preset_view = capture_connected_mux(&rt)?;

        // Phase 2: Apply valid custom WCAG-AA palette through the entry point.
        let custom = valid_custom_palette();
        match entry {
            Entry::Settings => {
                let mut guard = rt.lock().map_err(|_| "Mux lock")?;
                let _ = guard.inject(&click_batch("top_bar_palette_picker")?)?;
                let _ = guard.inject(&click_batch("palette_scheme_customize")?)?;
                for (k, v) in custom.as_object().ok_or("custom obj")? {
                    if let Some(hex) = v.as_str() {
                        guard
                            .shell_mut()
                            .settings_mut()
                            .set_custom_palette_draft_token(k, hex);
                    }
                }
                let _ = guard.inject(&click_batch("settings_custom_palette_apply")?)?;
                let _ = guard.inject(&click_batch("settings_close")?)?;
            }
            Entry::Cli => {
                let mut cli = RpcClient::connect(&sock_path, LIMIT)?;
                let mut params = Map::new();
                params.insert(
                    "entries".into(),
                    json!([
                        { "key": "display.biome", "value": "minimal" },
                        { "key": "display.color_scheme", "value": "custom" },
                        { "key": "display.custom_palette", "value": custom.clone() }
                    ]),
                );
                let _ = cli.call_raw("config.set", params)?;
            }
            Entry::Mcp => {
                let mut mcp = McpServer::new(RpcClient::connect(&sock_path, LIMIT)?);
                let resp = call_mcp_tool(
                    &mut mcp,
                    2,
                    "owo_config_set",
                    json!({
                        "entries": [
                            { "key": "display.biome", "value": "minimal" },
                            { "key": "display.color_scheme", "value": "custom" },
                            { "key": "display.custom_palette", "value": custom.clone() }
                        ]
                    }),
                )?;
                assert_eq!(
                    resp["result"]["isError"],
                    Value::Bool(false),
                    "unexpected MCP custom error: {resp}"
                );
            }
            other => return Err(format!("unsupported entry {other:?}").into()),
        }

        until_with(LIMIT, || {
            let (rev, cfg) = read_display_config(&mut observer)?;
            let guard = rt.lock().map_err(|_| "Mux lock")?;
            let theme = guard.shell().resolved_theme();
            Ok(rev == rev_after_preset + 1
                && cfg.get("display.color_scheme") == Some(&json!("custom"))
                && cfg.get("display.custom_palette") == Some(&custom)
                && theme.tokens.bg.r == 0x0b
                && theme.tokens.accent.r == 0x38)
        })?;
        let (rev_after_custom, _) = read_display_config(&mut observer)?;
        assert_eq!(
            rev_after_custom,
            rev_after_preset + 1,
            "{entry:?}: valid custom palette must increment owod config_rev by exactly +1"
        );
        let custom_view = capture_connected_mux(&rt)?;

        // Phase 3: Negative parity — low-contrast custom palette MUST fail closed with 0 rev bump.
        let bad = invalid_low_contrast_palette();
        let rejected = match entry {
            Entry::Settings => {
                let mut guard = rt.lock().map_err(|_| "Mux lock")?;
                let ui_rev_before = guard.shell().settings().config_rev();
                guard
                    .shell_mut()
                    .settings_mut()
                    .set_custom_palette_draft_token("bg", "#111111");
                guard
                    .shell_mut()
                    .settings_mut()
                    .set_custom_palette_draft_token("text", "#222222");
                let res = guard
                    .shell_mut()
                    .settings_mut()
                    .apply_custom_palette_draft(20_200);
                res.is_err() && guard.shell().settings().config_rev() == ui_rev_before
            }
            Entry::Cli => {
                let mut cli = RpcClient::connect(&sock_path, LIMIT)?;
                let mut params = Map::new();
                params.insert(
                    "entries".into(),
                    json!([{ "key": "display.custom_palette", "value": bad }]),
                );
                cli.call_raw("config.set", params).is_err()
            }
            Entry::Mcp => {
                let mut mcp = McpServer::new(RpcClient::connect(&sock_path, LIMIT)?);
                let resp = call_mcp_tool(
                    &mut mcp,
                    3,
                    "owo_config_set",
                    json!({ "entries": [{ "key": "display.custom_palette", "value": bad }] }),
                )?;
                resp["result"]["isError"] == Value::Bool(true)
            }
            other => return Err(format!("unsupported entry {other:?}").into()),
        };
        assert!(
            rejected,
            "{entry:?}: low-contrast custom palette must fail closed"
        );

        let (rev_after_bad, cfg_after_bad) = read_display_config(&mut observer)?;
        assert_eq!(
            rev_after_bad, rev_after_custom,
            "{entry:?}: rejected low-contrast palette must produce 0 owod config_rev mutations"
        );
        assert_eq!(cfg_after_bad.get("display.custom_palette"), Some(&custom));

        Ok(json!({
            "preset_rev_delta": rev_after_preset - rev_initial,
            "preset_view": preset_view,
            "custom_rev_delta": rev_after_custom - rev_after_preset,
            "custom_view": custom_view,
            "bad_rejected": rejected,
            "bad_rev_delta": rev_after_bad - rev_after_custom,
        }))
    })();

    stop.store(true, Ordering::SeqCst);
    server.stop();
    let _ = worker.join();
    trace_res
}

pub fn biome1_color_scheme_and_wcag_parity() -> Result {
    let entries = [Entry::Settings, Entry::Cli, Entry::Mcp];
    let mut traces = Vec::with_capacity(entries.len());
    for entry in entries {
        let tmp = TempDirGuard::new(&format!("parity-596-{entry:?}"))?;
        let trace = run_entry_trace(entry, tmp.path())?;
        println!("display.biome1_custom_palette {entry:?} {trace}");
        traces.push(trace);
    }
    assert!(
        traces.windows(2).all(|w| w[0] == w[1]),
        "Tier 5 Biome #1 parity mismatch across UI / CLI / MCP: {traces:?}"
    );
    println!(
        "{}",
        json!({
            "action": "display.biome1_custom_palette",
            "entries": ["mux_ui", "owo_cli", "owo_mcp"],
            "valid_parity": "identical_isolated_traces",
            "low_contrast_reject": "fail_closed_zero_rev_bump",
            "status": "verified"
        })
    );
    Ok(())
}
