//! Tier 5 Control Parity (`PROG-104`) for `#596`: Biome #1 (`minimal`), selectable color scheme
//! presets, fail-closed WCAG 2.1 AA custom color schemes, and live `268×92` System Metrics strip.
//!
//! Proves Mux UI (`BoringShell`/`MuxRuntime`), `owo` CLI (`RpcClient` -> `config.set`/`config.get`),
//! and `owo mcp` (`McpServer` -> `owo_config_set`/`owo_config_get`) converge identically on an
//! isolated `owod` Control Plane — including identical fail-closed rejection (0 `config_rev` bump)
//! on low-contrast custom palettes.

use std::io::Cursor;
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::RpcClient;
use owo_ctl::model::CaptureRequest;
use owo_ctl::sim::SimClock;
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::runtime_bridge::MuxRuntime;
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

use super::{until_with, Result, TempDirGuard, LIMIT};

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
    let rev = resp
        .get("config_rev")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cfg = resp
        .get("config")
        .and_then(Value::as_object)
        .cloned()
        .ok_or("config.get missing config object")?;
    Ok((rev, cfg))
}

pub fn biome1_color_scheme_and_wcag_parity() -> Result {
    let tmp = TempDirGuard::new("parity-596-biome1")?;
    let sock_path = tmp.path().join("owod.sock");

    let hub_cfg = HubConfig::in_dir(tmp.path());
    let hub = MicrokernelHub::open_with_clock(hub_cfg, Arc::new(SimClock::new(100_000)))?;
    let mut server = HubServer::bind(&sock_path, hub)?;
    until_with(LIMIT, || Ok(sock_path.exists()))?;

    let mut cli = RpcClient::connect(&sock_path, LIMIT)?;
    let mut mcp = McpServer::new(RpcClient::connect(&sock_path, LIMIT)?);

    // Helper: hydrate a fresh MuxRuntime from isolated owod and capture scene metadata.
    let capture_from_owod =
        |cli: &mut RpcClient<UnixStream>, owo_home: &std::path::Path| -> Result<Value> {
            let (_, cfg) = read_display_config(cli)?;
            let mut rt = MuxRuntime::new_demo(
                ManualClock::new(10_000),
                SceneRasterTarget::new()?,
                MockAudioBackend::new(),
            )?
            .with_owo_home(owo_home.to_path_buf());
            let _ = rt.apply_config_map(&cfg)?;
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
            let cap = rt.capture(&req)?;
            let (scene, _) = rt.shell_mut().build_scene(1440, 900, 1.0, 10_000)?;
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
            Ok(json!({
                "biome": rt.shell().active_biome_id(),
                "color_scheme": cap.color_scheme,
                "chrome_style": cap.chrome_style,
                "slot_mode": cap.slot_mode,
                "bg": [
                    rt.shell().resolved_theme().tokens.bg.r,
                    rt.shell().resolved_theme().tokens.bg.g,
                    rt.shell().resolved_theme().tokens.bg.b
                ],
                "accent": [
                    rt.shell().resolved_theme().tokens.accent.r,
                    rt.shell().resolved_theme().tokens.accent.g,
                    rt.shell().resolved_theme().tokens.accent.b
                ],
            }))
        };

    // 1. CLI sets Biome #1 + `nord-clean` preset.
    let mut cli_preset_params = Map::new();
    cli_preset_params.insert(
        "entries".into(),
        json!([
            { "key": "display.biome", "value": "minimal" },
            { "key": "display.color_scheme", "value": "nord-clean" },
            { "key": "display.custom_palette", "value": Value::Null }
        ]),
    );
    let _ = cli.call_raw("config.set", cli_preset_params)?;
    let cli_preset_view = capture_from_owod(&mut cli, tmp.path())?;
    assert_eq!(cli_preset_view["biome"], json!("minimal"));
    assert_eq!(cli_preset_view["color_scheme"], json!("nord-clean"));
    assert_eq!(cli_preset_view["chrome_style"], json!("minimal"));
    assert_eq!(cli_preset_view["slot_mode"], json!("metrics"));

    // 2. MCP sets identical preset -> must produce identical rendered view.
    let mcp_preset = call_mcp_tool(
        &mut mcp,
        1,
        "owo_config_set",
        json!({ "entries": [{ "key": "display.color_scheme", "value": "nord-clean" }] }),
    )?;
    assert_eq!(
        mcp_preset["result"]["isError"],
        Value::Bool(false),
        "unexpected MCP preset error: {mcp_preset}"
    );
    let mcp_preset_view = capture_from_owod(&mut cli, tmp.path())?;
    assert_eq!(cli_preset_view, mcp_preset_view);

    // 3. Valid custom WCAG-AA color scheme via CLI vs MCP vs Mux UI -> identical rendered output.
    let custom = valid_custom_palette();
    let mut cli_custom_params = Map::new();
    cli_custom_params.insert(
        "entries".into(),
        json!([
            { "key": "display.biome", "value": "minimal" },
            { "key": "display.color_scheme", "value": "custom" },
            { "key": "display.custom_palette", "value": custom.clone() }
        ]),
    );
    let _ = cli.call_raw("config.set", cli_custom_params)?;
    let cli_custom_view = capture_from_owod(&mut cli, tmp.path())?;
    assert_eq!(cli_custom_view["color_scheme"], json!("custom"));
    assert_eq!(cli_custom_view["bg"], json!([0x0b, 0x10, 0x20]));
    assert_eq!(cli_custom_view["accent"], json!([0x38, 0xbd, 0xf8]));

    let mcp_custom = call_mcp_tool(
        &mut mcp,
        2,
        "owo_config_set",
        json!({ "entries": [{ "key": "display.custom_palette", "value": custom.clone() }] }),
    )?;
    assert_eq!(
        mcp_custom["result"]["isError"],
        Value::Bool(false),
        "unexpected MCP custom error: {mcp_custom}"
    );
    let mcp_custom_view = capture_from_owod(&mut cli, tmp.path())?;
    assert_eq!(cli_custom_view, mcp_custom_view);

    // Mux UI Build-Your-Own path produces the exact same rendered tokens.
    let mut ui_rt = MuxRuntime::new_demo(
        ManualClock::new(20_000),
        SceneRasterTarget::new()?,
        MockAudioBackend::new(),
    )?
    .with_owo_home(tmp.path().to_path_buf());
    for (k, v) in custom.as_object().ok_or("custom obj")? {
        if let Some(hex) = v.as_str() {
            ui_rt
                .shell_mut()
                .settings_mut()
                .set_custom_palette_draft_token(k, hex);
        }
    }
    assert!(ui_rt
        .shell_mut()
        .settings_mut()
        .apply_custom_palette_draft(20_100)
        .is_ok());
    ui_rt.shell_mut().sync_shell_from_settings();
    assert_eq!(
        json!([
            ui_rt.shell().resolved_theme().tokens.bg.r,
            ui_rt.shell().resolved_theme().tokens.bg.g,
            ui_rt.shell().resolved_theme().tokens.bg.b
        ]),
        cli_custom_view["bg"]
    );
    assert_eq!(
        json!([
            ui_rt.shell().resolved_theme().tokens.accent.r,
            ui_rt.shell().resolved_theme().tokens.accent.g,
            ui_rt.shell().resolved_theme().tokens.accent.b
        ]),
        cli_custom_view["accent"]
    );

    // 4. Negative parity: low-contrast custom palette MUST fail closed across CLI, MCP, and Mux UI
    //    with zero `config_rev` mutation!
    let (rev_before_bad, _) = read_display_config(&mut cli)?;
    let bad = invalid_low_contrast_palette();

    // (a) CLI path
    let mut cli_bad_params = Map::new();
    cli_bad_params.insert(
        "entries".into(),
        json!([{ "key": "display.custom_palette", "value": bad.clone() }]),
    );
    let cli_bad_res = cli.call_raw("config.set", cli_bad_params);
    assert!(
        cli_bad_res.is_err(),
        "CLI config.set must fail closed on low-contrast display.custom_palette"
    );

    // (b) MCP path
    let mcp_bad_res = call_mcp_tool(
        &mut mcp,
        3,
        "owo_config_set",
        json!({ "entries": [{ "key": "display.custom_palette", "value": bad.clone() }] }),
    )?;
    assert_eq!(
        mcp_bad_res["result"]["isError"],
        Value::Bool(true),
        "MCP owo_config_set must fail closed on low-contrast display.custom_palette: {mcp_bad_res}"
    );

    // (c) Mux UI Build-Your-Own path
    let ui_rev_before = ui_rt.shell().settings().config_rev();
    ui_rt
        .shell_mut()
        .settings_mut()
        .set_custom_palette_draft_token("bg", "#111111");
    ui_rt
        .shell_mut()
        .settings_mut()
        .set_custom_palette_draft_token("text", "#222222");
    assert!(ui_rt
        .shell_mut()
        .settings_mut()
        .apply_custom_palette_draft(20_200)
        .is_err());
    assert_eq!(ui_rt.shell().settings().config_rev(), ui_rev_before);

    // Verify owod config_rev did NOT advance and valid custom palette remained intact.
    let (rev_after_bad, cfg_after_bad) = read_display_config(&mut cli)?;
    assert_eq!(
        rev_after_bad, rev_before_bad,
        "rejected low-contrast custom palette must produce 0 owod config_rev mutations"
    );
    assert_eq!(cfg_after_bad.get("display.custom_palette"), Some(&custom));

    println!(
        "{}",
        json!({
            "action": "display.biome1_custom_palette",
            "entries": ["mux_ui", "owo_cli", "owo_mcp"],
            "valid_parity": "identical",
            "low_contrast_reject": "fail_closed_zero_rev_bump",
            "status": "verified"
        })
    );
    server.stop();
    Ok(())
}
