//! Tier 5 Control Parity (`PROG-104`) for `#603`: single-owner `DisplayPackStore` across
//! isolated `owod` hubs, exercising `display.biome` switching (Mux UI `mux.inject`, `owo` CLI,
//! `owo mcp`) and declarative `mux.skin` override + fail-closed fallback (`owo` CLI, `owo mcp` —
//! `mux.skin` has no standalone raw-JSON UI widget, documented explicitly).
//!
//! Verifies:
//! 1. Identical `mux.status`, `mux.capture` (`skin`, `chrome_style`, `slot_mode`, `layout_rects`),
//!    and exact `+1` `owod` `config_rev` per valid `display.biome` mutation across Mux UI, CLI, MCP.
//! 2. `0` `config_rev` mutation on type-rejected `display.biome` and zero biome mutation on
//!    path-traversal `display.biome`.
//! 3. Valid `mux.skin` (`z_index: 25`, `pointer_events: false` ornament) applies identically across
//!    CLI & MCP with `mux.status == mux.capture` and identical `layout_rects`.
//! 4. Invalid `mux.skin` (`pointer_events: true`) fails closed to minimal `clean-studio` with `0`
//!    ornaments, non-empty `skin_fallback_notice`, and zero `mux.status` vs `mux.capture` divergence.
//! 5. Synthetic divergent observation causes the parity comparator to fail.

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
use owo_mux::headless::DEFAULT_BORING_SKIN;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::render_target::ORNAMENT_PASSTHROUGH_KIND;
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

fn read_config(cli: &mut RpcClient<UnixStream>) -> Result<(u64, Map<String, Value>)> {
    let mut params = Map::new();
    params.insert("keys".into(), json!(["display.biome", "mux.skin"]));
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

fn stage_ancient_temple(owo_home: &Path) -> Result {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/packs/biomes/ancient-temple");
    let dst = owo_home.join("packs/biomes/ancient-temple");
    copy_dir_recursive(&src, &dst)?;
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let s = entry.path();
        let d = dst.join(entry.file_name());
        if s.is_dir() {
            copy_dir_recursive(&s, &d)?;
        } else {
            std::fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

fn valid_skin_json() -> String {
    json!({
        "schema": "owo.skin-pack.v1",
        "id": "parity-temple-skin",
        "label": "Parity Temple",
        "chrome_style": "pixel",
        "palette_id": "ancient-temple",
        "tokens": { "bg": "#110918", "accent": "#38bdf8" },
        "chrome": { "border_px": 2, "corner_radius_px": 0, "shadow_alpha": 140, "pixel_snapped": true },
        "ornaments": [{
            "id": "parity_vine",
            "x": 16.0,
            "y": 48.0,
            "width": 12.0,
            "height": 10.0,
            "color": "#84cc16",
            "z_index": 25,
            "pointer_events": false
        }]
    })
    .to_string()
}

fn invalid_skin_json() -> String {
    json!({
        "schema": "owo.skin-pack.v1",
        "id": "evil-pointer-skin",
        "chrome_style": "pixel",
        "palette_id": "ancient-temple",
        "ornaments": [{
            "id": "evil_hit",
            "x": 10.0,
            "y": 10.0,
            "width": 20.0,
            "height": 20.0,
            "color": "#ff0000",
            "z_index": 25,
            "pointer_events": true
        }]
    })
    .to_string()
}

fn observe_mux(
    rt: &Arc<Mutex<MuxRuntime<SceneRasterTarget, ManualClock, MockAudioBackend>>>,
) -> Result<(Value, Vec<owo_ctl::LayoutRect>)> {
    let mut guard = rt.lock().map_err(|_| "Mux lock poisoned")?;
    let cap = guard.capture(&CaptureRequest {
        surface: Some("mux".into()),
        out_path: None,
        width: Some(1440),
        height: Some(900),
        scale: Some(1.0),
        include_layout_rects: true,
        host_id: None,
        extra: Map::new(),
    })?;
    let (scene, _) = guard.build_scene(1440, 900, 1.0)?;
    let resolved_palette_id = guard.shell().resolved_theme().palette_id;
    let status = guard.status();
    let ornaments = scene
        .quads
        .iter()
        .filter(|q| q.kind == ORNAMENT_PASSTHROUGH_KIND)
        .count();
    let rects = cap.layout_rects.ok_or("missing layout_rects")?;
    let obs = json!({
        "status_biome": status.get("biome"),
        "resolved_palette_id": resolved_palette_id,
        "status_skin": status.get("skin"),
        "status_chrome_style": status.get("chrome_style"),
        "status_has_fallback_notice": status
            .get("skin_fallback_notice")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()),
        "capture_skin": cap.skin,
        "capture_chrome_style": cap.chrome_style,
        "capture_slot_mode": cap.slot_mode,
        "scene_skin": scene.skin,
        "ornament_count": ornaments,
    });
    assert_eq!(
        obs["status_biome"], obs["resolved_palette_id"],
        "mux.status.biome must match resolved theme palette_id"
    );
    assert_eq!(
        obs["status_skin"], obs["capture_skin"],
        "mux.status.skin must match mux.capture.skin"
    );
    assert_eq!(
        obs["status_chrome_style"], obs["capture_chrome_style"],
        "mux.status.chrome_style must match mux.capture.chrome_style"
    );
    Ok((obs, rects))
}

struct ParityHarness {
    sock_path: std::path::PathBuf,
    rt: Arc<Mutex<MuxRuntime<SceneRasterTarget, ManualClock, MockAudioBackend>>>,
    stop: Arc<AtomicBool>,
    server: Option<HubServer>,
    worker: Option<thread::JoinHandle<()>>,
}

impl ParityHarness {
    fn start(root: &Path) -> Result<Self> {
        stage_ancient_temple(root)?;
        let sock_path = root.join("owod.sock");
        let hub_cfg = HubConfig::in_dir(root);
        let hub = MicrokernelHub::open_with_clock(hub_cfg, Arc::new(SimClock::new(100_000)))?;
        let server = HubServer::bind(&sock_path, hub)?;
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
            thread::spawn(move || {
                let _ = run_owod_mux_loop(&path, runtime, shutdown);
            })
        };
        let mut observer = RpcClient::connect(&sock_path, LIMIT)?;
        until_with(LIMIT, || {
            Ok(observer
                .dispatch_dynamic("mux", "status", Map::new(), None)
                .is_ok())
        })?;
        Ok(Self {
            sock_path,
            rt,
            stop,
            server: Some(server),
            worker: Some(worker),
        })
    }
}

impl Drop for ParityHarness {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(mut server) = self.server.take() {
            server.stop();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_biome_trace(entry: Entry, root: &Path) -> Result<Value> {
    let harness = ParityHarness::start(root)?;
    let mut observer = RpcClient::connect(&harness.sock_path, LIMIT)?;
    let (rev0, _) = read_config(&mut observer)?;
    let (_, base_rects) = observe_mux(&harness.rt)?;

    // Phase 1: Switch `display.biome` -> `"ancient-temple"` via entry point.
    match entry {
        Entry::Settings => {
            let mut guard = harness.rt.lock().map_err(|_| "Mux lock")?;
            let _ = guard.inject(&click_batch("top_bar_palette_picker")?)?;
            let _ = guard.inject(&click_batch("palette_opt_ancient-temple")?)?;
        }
        Entry::Cli => {
            let mut cli = RpcClient::connect(&harness.sock_path, LIMIT)?;
            let mut params = Map::new();
            params.insert(
                "entries".into(),
                json!([{ "key": "display.biome", "value": "ancient-temple" }]),
            );
            let _ = cli.call_raw("config.set", params)?;
        }
        Entry::Mcp => {
            let mut mcp = McpServer::new(RpcClient::connect(&harness.sock_path, LIMIT)?);
            let resp = call_mcp_tool(
                &mut mcp,
                1,
                "owo_config_set",
                json!({ "entries": [{ "key": "display.biome", "value": "ancient-temple" }] }),
            )?;
            assert_eq!(resp["result"]["isError"], Value::Bool(false), "{resp}");
        }
        other => return Err(format!("unsupported entry {other:?}").into()),
    }

    until_with(LIMIT, || {
        let (rev, cfg) = read_config(&mut observer)?;
        let synced = harness
            .rt
            .lock()
            .map_err(|_| "Mux lock")?
            .active_biome_id()
            == "ancient-temple";
        Ok(rev == rev0 + 1
            && cfg.get("display.biome") == Some(&json!("ancient-temple"))
            && synced)
    })?;
    let (rev1, _) = read_config(&mut observer)?;
    assert_eq!(rev1, rev0 + 1, "{entry:?}: expected +1 config_rev");
    let (biome_obs, biome_rects) = observe_mux(&harness.rt)?;
    assert_eq!(base_rects, biome_rects, "{entry:?}: layout invariant drifted");

    // Phase 2: Invalid biome input must fail closed with 0 `config_rev` bumps and 0 active biome change.
    let rejected_bad_biome = match entry {
        Entry::Settings => {
            let mut guard = harness.rt.lock().map_err(|_| "Mux lock")?;
            let _ = guard.inject(&click_batch("top_bar_palette_picker")?)?;
            let res = guard.inject(&click_batch("palette_opt_../../etc/passwd")?);
            let unchanged = guard.active_biome_id() == "ancient-temple";
            res.is_err() && unchanged
        }
        Entry::Cli => {
            let mut cli = RpcClient::connect(&harness.sock_path, LIMIT)?;
            let mut params = Map::new();
            params.insert(
                "entries".into(),
                json!([{ "key": "display.biome", "value": 999 }]),
            );
            cli.call_raw("config.set", params).is_err()
        }
        Entry::Mcp => {
            let mut mcp = McpServer::new(RpcClient::connect(&harness.sock_path, LIMIT)?);
            let resp = call_mcp_tool(
                &mut mcp,
                2,
                "owo_config_set",
                json!({ "entries": [{ "key": "display.biome", "value": 999 }] }),
            )?;
            resp["result"]["isError"] == Value::Bool(true)
        }
        other => return Err(format!("unsupported entry {other:?}").into()),
    };
    assert!(rejected_bad_biome, "{entry:?}: bad biome must fail closed");
    let (rev_after_bad, _) = read_config(&mut observer)?;
    assert_eq!(
        rev_after_bad, rev1,
        "{entry:?}: rejected biome must produce 0 rev bumps"
    );

    Ok(json!({
        "biome_rev_delta": rev1 - rev0,
        "biome_obs": biome_obs,
        "bad_biome_rejected": rejected_bad_biome,
        "bad_rev_delta": rev_after_bad - rev1,
    }))
}

fn run_skin_trace(entry: Entry, root: &Path) -> Result<Value> {
    let harness = ParityHarness::start(root)?;
    let mut observer = RpcClient::connect(&harness.sock_path, LIMIT)?;
    let (_, base_rects) = observe_mux(&harness.rt)?;

    let set_key = |key: &str, val: &str, req_id: u64| -> Result {
        match entry {
            Entry::Cli => {
                let mut cli = RpcClient::connect(&harness.sock_path, LIMIT)?;
                let mut params = Map::new();
                params.insert("entries".into(), json!([{ "key": key, "value": val }]));
                let _ = cli.call_raw("config.set", params)?;
                Ok(())
            }
            Entry::Mcp => {
                let mut mcp = McpServer::new(RpcClient::connect(&harness.sock_path, LIMIT)?);
                let resp = call_mcp_tool(
                    &mut mcp,
                    req_id,
                    "owo_config_set",
                    json!({ "entries": [{ "key": key, "value": val }] }),
                )?;
                assert_eq!(resp["result"]["isError"], Value::Bool(false), "{resp}");
                Ok(())
            }
            other => Err(format!("unsupported skin entry {other:?}").into()),
        }
    };

    // 0. Activate pixel biome `ancient-temple` first so fail-closed fallback visibly transitions
    //    from Pixel -> Minimal `clean-studio` / `slate-dark` (AC 3).
    let (rev0, _) = read_config(&mut observer)?;
    set_key("display.biome", "ancient-temple", 9)?;
    until_with(LIMIT, || {
        let (rev, _) = read_config(&mut observer)?;
        let synced = harness
            .rt
            .lock()
            .map_err(|_| "Mux lock")?
            .active_biome_id()
            == "ancient-temple";
        Ok(rev == rev0 + 1 && synced)
    })?;

    // 1. Valid `mux.skin` with z_index=25, pointer_events=false ornament.
    set_key("mux.skin", &valid_skin_json(), 10)?;
    until_with(LIMIT, || {
        let (rev, _) = read_config(&mut observer)?;
        let skin_active = harness
            .rt
            .lock()
            .map_err(|_| "Mux lock")?
            .status()
            .get("skin")
            .and_then(Value::as_str)
            == Some("parity-temple-skin");
        Ok(rev == rev0 + 2 && skin_active)
    })?;
    let (valid_obs, valid_rects) = observe_mux(&harness.rt)?;
    assert_eq!(
        base_rects, valid_rects,
        "valid mux.skin must preserve layout_rects"
    );
    assert_eq!(valid_obs["ornament_count"], json!(1));
    assert_eq!(valid_obs["status_biome"], json!("ancient-temple"));

    // 2. Invalid `mux.skin` (`pointer_events: true`) fails closed to minimal `clean-studio` /
    //    `slate-dark` with 0 ornaments and non-empty fallback notice across status + capture.
    set_key("mux.skin", &invalid_skin_json(), 11)?;
    until_with(LIMIT, || {
        let (rev, _) = read_config(&mut observer)?;
        let fell_back = harness
            .rt
            .lock()
            .map_err(|_| "Mux lock")?
            .status()
            .get("skin")
            .and_then(Value::as_str)
            == Some(DEFAULT_BORING_SKIN);
        Ok(rev == rev0 + 3 && fell_back)
    })?;
    let (invalid_obs, invalid_rects) = observe_mux(&harness.rt)?;
    assert_eq!(
        base_rects, invalid_rects,
        "fallback skin must preserve layout_rects"
    );
    assert_eq!(invalid_obs["ornament_count"], json!(0));
    assert_eq!(invalid_obs["status_biome"], json!("minimal"));
    assert_eq!(invalid_obs["status_chrome_style"], json!("minimal"));
    assert_eq!(invalid_obs["status_has_fallback_notice"], json!(true));

    // 3. Clearing `mux.skin` via `""` cleanly exits fail-closed fallback and restores `ancient-temple`.
    set_key("mux.skin", "", 12)?;
    until_with(LIMIT, || {
        let (rev, _) = read_config(&mut observer)?;
        let restored = harness
            .rt
            .lock()
            .map_err(|_| "Mux lock")?
            .status()
            .get("chrome_style")
            .and_then(Value::as_str)
            == Some("pixel");
        Ok(rev == rev0 + 4 && restored)
    })?;
    let (cleared_obs, cleared_rects) = observe_mux(&harness.rt)?;
    assert_eq!(
        base_rects, cleared_rects,
        "clearing mux.skin must preserve layout_rects"
    );
    assert_eq!(cleared_obs["status_biome"], json!("ancient-temple"));
    assert_eq!(cleared_obs["status_chrome_style"], json!("pixel"));
    assert_eq!(cleared_obs["status_has_fallback_notice"], json!(false));

    Ok(json!({
        "valid_skin_obs": valid_obs,
        "invalid_skin_obs": invalid_obs,
        "cleared_skin_obs": cleared_obs,
    }))
}

pub fn display_pack_store_biome_and_skin_parity() -> Result {
    // 1. `display.biome` parity across Mux UI (`mux.inject`), CLI (`config.set`), MCP (`owo_config_set`).
    let mut biome_traces = Vec::new();
    for entry in [Entry::Settings, Entry::Cli, Entry::Mcp] {
        let tmp = TempDirGuard::new(&format!("parity-603-biome-{entry:?}"))?;
        let trace = run_biome_trace(entry, tmp.path())?;
        println!("display.biome#603 {entry:?} {trace}");
        biome_traces.push(trace);
    }
    let all_equal = |items: &[Value]| items.windows(2).all(|w| w[0] == w[1]);
    assert!(
        all_equal(&biome_traces),
        "Tier 5 display.biome parity mismatch across UI / CLI / MCP: {biome_traces:?}"
    );
    // Divergent observation negative check (`PROG-104`) on biome traces.
    let mut divergent_biome = biome_traces.clone();
    divergent_biome[0]["biome_obs"]["status_skin"] = json!("divergent-stale-mirror");
    assert!(
        !all_equal(&divergent_biome),
        "parity comparator must detect a divergent status_skin observation"
    );

    // 2. `mux.skin` valid + fail-closed + clear parity across CLI & MCP (no raw-JSON UI widget exists).
    let mut skin_traces = Vec::new();
    for entry in [Entry::Cli, Entry::Mcp] {
        let tmp = TempDirGuard::new(&format!("parity-603-skin-{entry:?}"))?;
        let trace = run_skin_trace(entry, tmp.path())?;
        println!("mux.skin#603 {entry:?} {trace}");
        skin_traces.push(trace);
    }
    assert!(
        all_equal(&skin_traces),
        "Tier 5 mux.skin parity mismatch across CLI / MCP: {skin_traces:?}"
    );
    // Divergent observation negative check (`PROG-104`) on skin traces.
    let mut divergent_skin = skin_traces.clone();
    divergent_skin[0]["invalid_skin_obs"]["status_biome"] = json!("ancient-temple");
    assert!(
        !all_equal(&divergent_skin),
        "parity comparator must detect a divergent status_biome observation on skin fallback"
    );

    println!(
        "{}",
        json!({
            "action": "display.pack_store_603",
            "biome_entries": ["mux_ui", "owo_cli", "owo_mcp"],
            "skin_entries": ["owo_cli", "owo_mcp"],
            "skin_ui_note": "mux.skin is a declarative JSON config key with no standalone raw-JSON UI widget",
            "divergent_observation": "detected",
            "status": "verified"
        })
    );
    Ok(())
}
