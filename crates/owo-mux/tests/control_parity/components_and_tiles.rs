//! Tier 5 Control Parity for:
//! 1. `service.list` & `service.start` across Mux `⌘K×2` Helper, CLI (`owo service list|start`),
//!    and MCP (`owo_service_list`, `owo_service_start`).
//! 2. `buddy.ask` (registered in `CASES`) across Mux `⌘K×2` Buddy, CLI (`owo buddy ask`), and
//!    MCP (`owo_buddy_ask`) for `LaunchComponent`, `UpsertTile`, `SetDefaultTile`, and fail-closed
//!    rejections.
//! 3. `⌘K×2` Buddy tile create/edit + standalone default tile (`ptyd.preset` +
//!    `mux.default_session_preset`) across Mux `⌘K×2` Buddy, CLI, and MCP.
use super::{invoke_frontend, until, Entry, Result, RpcClient, LIMIT};
use owo_buddyd::{run_owod_service_loop as run_buddy_loop, BuddyService, BuddyServiceConfig};
use owo_cli::{
    execute_config_cmd, execute_service_cmd,
    mcp::McpServer,
    parse_route,
    rpc_client::default_hello_params,
    Route,
};
use owo_ctl::{Clock, CtlClient, InjectBatchParams, InjectEvent, PeerRole, UptimeClock};
use owo_mux::{
    audio_queue::MockAudioBackend,
    clock::UptimeClock as MuxUptimeClock,
    render_target::MetalOffscreenTarget,
    runtime_bridge::{run_owod_mux_loop, MuxRuntime},
};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use owod::{
    hub::{ComponentLauncher, HubConfig, HubServer, LaunchFailure, LaunchOutcome, MicrokernelHub},
    registry::ComponentLaunchSpec,
};
use serde_json::{json, Map, Value};
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

struct CountingLauncher {
    starts: Arc<Mutex<Vec<String>>>,
    attempts: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl ComponentLauncher for CountingLauncher {
    fn start_component(
        &self,
        service_id: &str,
        _spec: &ComponentLaunchSpec,
        socket_path: Option<&Path>,
    ) -> std::result::Result<LaunchOutcome, LaunchFailure> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.starts.lock() {
            guard.push(service_id.to_owned());
        }
        if let Some(sock) = socket_path.map(Path::to_path_buf) {
            let sid = service_id.to_owned();
            let stop = self.stop.clone();
            thread::spawn(move || {
                let Ok(mut client) = CtlClient::connect(&sock, LIMIT) else {
                    return;
                };
                let mut hello = default_hello_params();
                hello.role = PeerRole::Product;
                hello.client.service_id = Some(sid.clone());
                hello.client.instance_id = format!("{sid}-parity");
                if client.handshake(&hello).is_err() {
                    return;
                }
                let reg = json!({
                    "service_id": sid,
                    "version": "2.0.0",
                    "pid": std::process::id(),
                    "capabilities": ["commands"],
                    "abilities": {
                        "commands": [{
                            "name": format!("{sid}.status"),
                            "description": "Status",
                            "input_schema": {"type": "object"},
                            "output_schema": {"type": "object"},
                            "risk_tier": "read_only",
                            "requires_approval": false
                        }]
                    }
                });
                if let Ok(params) = serde_json::from_value(reg) {
                    let _ = client.call("service.register", params);
                }
                while !stop.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(15));
                }
            });
        }
        Ok(LaunchOutcome {
            pid: Some(42_424),
            method: "test-launcher".to_owned(),
            detail: Some(format!("launched {service_id}")),
        })
    }

    fn stop_component(
        &self,
        service_id: &str,
        _spec: Option<&ComponentLaunchSpec>,
        _running_pid: Option<i32>,
    ) -> std::result::Result<String, LaunchFailure> {
        Ok(format!("stopped {service_id}"))
    }
}

fn write_speak_component_manifest(root: &Path) -> Result {
    let comp_dir = root.join("global/components");
    let bin_dir = root.join("bin");
    fs::create_dir_all(&comp_dir)?;
    fs::create_dir_all(&bin_dir)?;
    let bin_path = bin_dir.join("owo-speak");
    fs::write(&bin_path, "#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o700))?;
    let manifest = json!({
        "schema_version": 2,
        "service_id": "speak",
        "name": "OwO Speak",
        "version": "2.0.0",
        "kind": "app",
        "launch": {
            "bin_rel": "bin/owo-speak",
            "args": ["--daemon"],
            "cold_start": true
        }
    });
    fs::write(
        comp_dir.join("speak.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(())
}

fn submit_helper_text(text: &str) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::Text { text: text.into() },
            InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: vec![],
                count: 1,
            },
        ],
        extra: Map::new(),
    }
}

fn open_double_k() -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![InjectEvent::KeyTap {
            key: "k".into(),
            modifiers: vec!["cmd".into()],
            count: 2,
        }],
        extra: Map::new(),
    }
}

fn mcp_call(socket: &Path, name: &str, args: Value) -> Result<Value> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name, "arguments": args }
    });
    let mut mcp = McpServer::new(RpcClient::connect(socket, LIMIT)?);
    let mut bytes = Vec::new();
    mcp.serve_stdio(Cursor::new(format!("{req}\n")), &mut bytes)?;
    let lines = String::from_utf8(bytes)?;
    let reply: Value = serde_json::from_str(lines.lines().next().ok_or("missing MCP reply")?)?;
    Ok(reply)
}

fn strip_volatile_service_fields(mut v: Value) -> Value {
    if let Some(obj) = v.as_object_mut() {
        obj.remove("pid");
        obj.remove("manifest_path");
    }
    if let Some(arr) = v.get_mut("components").and_then(Value::as_array_mut) {
        for item in arr {
            if let Some(obj) = item.as_object_mut() {
                obj.remove("manifest_path");
                obj.remove("pid");
            }
        }
    }
    v
}

fn exercise_service_entry(entry: Entry, root: &Path) -> Result<(Value, Option<(Value, Value)>)> {
    write_speak_component_manifest(root)?;
    let socket = root.join("owod.sock");
    let starts = Arc::new(Mutex::new(Vec::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    let launcher_stop = Arc::new(AtomicBool::new(false));
    let launcher = Arc::new(CountingLauncher {
        starts: starts.clone(),
        attempts: attempts.clone(),
        stop: launcher_stop.clone(),
    });
    let mut cfg = HubConfig::in_dir(root);
    cfg.boot_reconcile_window_ms = 0;
    cfg.install_prefix = Some(root.to_owned());
    cfg.component_dirs = vec![root.join("global/components")];
    let hub = MicrokernelHub::open(cfg)?.with_launcher(launcher);
    let _server = HubServer::bind(&socket, hub)?;

    let res = match entry {
        Entry::Keyboard => {
            let mux = Arc::new(Mutex::new(
                MuxRuntime::new_live(
                    MuxUptimeClock::new(),
                    MetalOffscreenTarget::new()?,
                    MockAudioBackend::new(),
                    false,
                    Some(root.to_owned()),
                )?
                .with_owo_home(root.to_owned()),
            ));
            let stop = Arc::new(AtomicBool::new(false));
            let worker = {
                let signal = stop.clone();
                let path = socket.clone();
                let runtime = mux.clone();
                thread::spawn(move || run_owod_mux_loop(&path, runtime, signal))
            };
            let outcome = (|| -> Result<(Value, Option<(Value, Value)>)> {
                until(|| {
                    Ok(mux
                        .lock()
                        .map_err(|_| "mux lock")?
                        .shell()
                        .live_plugin_slots()
                        .iter()
                        .any(|s| s.service_id == "speak"))
                })?;
                assert_eq!(attempts.load(Ordering::SeqCst), 0);
                {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
                    let open = rt.inject(&open_double_k())?;
                    assert!(open.helper_modal_open);
                    // Unknown component fails closed with zero launcher attempts.
                    rt.inject(&submit_helper_text("/launch owo-missing"))?;
                    rt.inject(&submit_helper_text("launch owo-speak"))?;
                }
                until(|| Ok(attempts.load(Ordering::SeqCst) == 1))?;
                thread::sleep(Duration::from_millis(80));
                assert_eq!(attempts.load(Ordering::SeqCst), 1);
                let launched = starts.lock().map_err(|_| "starts lock")?.clone();
                Ok((
                    json!({
                        "discovered_speak": true,
                        "launched": launched,
                        "attempts": attempts.load(Ordering::SeqCst),
                    }),
                    None,
                ))
            })();
            stop.store(true, Ordering::Release);
            let _ = worker.join();
            outcome
        }
        Entry::Cli => {
            let mut rpc = RpcClient::connect(&socket, LIMIT)?;
            let Route::Service { action, args } = parse_route(&["service", "list"]) else {
                return Err("CLI no longer routes `owo service list`".into());
            };
            let mut list_out = Vec::new();
            execute_service_cmd(&mut rpc, &action, &args, &mut list_out)?;
            let listed: Value = serde_json::from_slice(&list_out)?;
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                0,
                "read-only service list must not start components"
            );
            let has_speak = listed["components"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|c| c["service_id"] == "speak"));
            assert!(has_speak, "CLI service list missing speak: {listed}");

            // Uninstalled component fails closed with zero launcher attempts.
            let Route::Service {
                action: bad_act,
                args: bad_args,
            } = parse_route(&["service", "start", "owo-missing"])
            else {
                return Err("CLI no longer routes `owo service start`".into());
            };
            let mut bad_out = Vec::new();
            assert!(execute_service_cmd(&mut rpc, &bad_act, &bad_args, &mut bad_out).is_err());
            assert_eq!(attempts.load(Ordering::SeqCst), 0);

            let Route::Service {
                action: start_act,
                args: start_args,
            } = parse_route(&["service", "start", "speak"])
            else {
                return Err("CLI no longer routes `owo service start speak`".into());
            };
            let mut start_out = Vec::new();
            execute_service_cmd(&mut rpc, &start_act, &start_args, &mut start_out)?;
            let started: Value = serde_json::from_slice(&start_out)?;
            assert_eq!(started["started"], json!(true));
            assert_eq!(started["service_id"], json!("speak"));
            let launched = starts.lock().map_err(|_| "starts lock")?.clone();
            Ok((
                json!({
                    "discovered_speak": has_speak,
                    "launched": launched,
                    "attempts": attempts.load(Ordering::SeqCst),
                }),
                Some((
                    strip_volatile_service_fields(listed),
                    strip_volatile_service_fields(started),
                )),
            ))
        }
        Entry::Mcp => {
            let listed_reply = mcp_call(&socket, "owo_service_list", json!({}))?;
            assert_eq!(listed_reply["result"]["isError"], json!(false), "{listed_reply}");
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                0,
                "read-only owo_service_list must not start components"
            );
            let listed = listed_reply["result"]["structuredContent"].clone();
            let listed_legacy: Value = serde_json::from_str(
                listed_reply["result"]["content"][0]["text"]
                    .as_str()
                    .ok_or("missing MCP list text")?,
            )?;
            assert_eq!(listed, listed_legacy);
            let has_speak = listed["components"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|c| c["service_id"] == "speak"));
            assert!(has_speak, "MCP owo_service_list missing speak: {listed}");

            // Disabled third-party plugin fails closed (-32001) with zero launcher attempts.
            let blocked_reply = mcp_call(
                &socket,
                "owo_service_start",
                json!({"service_id": "synth-plugin"}),
            )?;
            assert_eq!(blocked_reply["error"]["code"], json!(-32001), "{blocked_reply}");
            assert_eq!(attempts.load(Ordering::SeqCst), 0);

            // Unknown first-party component returns isError=true with zero launcher attempts.
            let missing_reply = mcp_call(
                &socket,
                "owo_service_start",
                json!({"service_id": "owo-missing"}),
            )?;
            assert_eq!(missing_reply["result"]["isError"], json!(true), "{missing_reply}");
            assert_eq!(attempts.load(Ordering::SeqCst), 0);

            let start_reply = mcp_call(&socket, "owo_service_start", json!({"service_id": "speak"}))?;
            assert_eq!(start_reply["result"]["isError"], json!(false), "{start_reply}");
            let started = start_reply["result"]["structuredContent"].clone();
            let started_legacy: Value = serde_json::from_str(
                start_reply["result"]["content"][0]["text"]
                    .as_str()
                    .ok_or("missing MCP start text")?,
            )?;
            assert_eq!(started, started_legacy);
            assert_eq!(started["started"], json!(true));
            assert_eq!(started["service_id"], json!("speak"));
            let launched = starts.lock().map_err(|_| "starts lock")?.clone();
            Ok((
                json!({
                    "discovered_speak": has_speak,
                    "launched": launched,
                    "attempts": attempts.load(Ordering::SeqCst),
                }),
                Some((
                    strip_volatile_service_fields(listed),
                    strip_volatile_service_fields(started),
                )),
            ))
        }
        _ => Err("unsupported entry point".into()),
    };
    launcher_stop.store(true, Ordering::Release);
    res
}

pub(super) fn service_list_and_start_parity() -> Result {
    let mut traces = Vec::new();
    let mut payloads = Vec::new();
    for entry in [Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let root = std::env::temp_dir().join(format!("t5-svc-{}-{entry:?}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = exercise_service_entry(entry, &root);
        let _ = fs::remove_dir_all(&root);
        let (trace, payload) = res?;
        println!("service.start {entry:?} {trace}");
        assert_eq!(trace["attempts"], json!(1));
        assert_eq!(trace["launched"], json!(["speak"]));
        traces.push(trace);
        if let Some(p) = payload {
            payloads.push(p);
        }
    }
    assert!(traces.windows(2).all(|pair| pair[0] == pair[1]));
    assert_eq!(payloads.len(), 2);
    assert_eq!(payloads[0].0, payloads[1].0, "CLI vs MCP service.list mismatch");
    assert_eq!(payloads[0].1, payloads[1].1, "CLI vs MCP service.start mismatch");
    let mut divergent = traces[0].clone();
    divergent["attempts"] = json!(2);
    assert_ne!(traces[0], divergent);
    println!(
        "{}",
        json!({"action":"service.list","case":"discover speak component via CLI / MCP / Mux","status":"verified"})
    );
    println!(
        "{}",
        json!({"action":"service.start","case":"launch owo-speak via Mux ⌘K×2 / CLI / MCP","duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}

/// Registered Tier 5 `CASES` replay for `buddy.ask` covering component launch, tile upsert,
/// default tile selection, and fail-closed rejections across Mux `⌘K×2` Buddy, CLI, and MCP.
pub(super) fn buddy_ask_parity() -> Result {
    let root = std::env::temp_dir().join(format!("t5-buddy-ask-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let res = (|| -> Result {
        write_speak_component_manifest(&root)?;
        let socket = root.join("owod.sock");
        let buddy_root = root.join("buddy");
        fs::create_dir_all(&buddy_root)?;

        let starts = Arc::new(Mutex::new(Vec::new()));
        let attempts = Arc::new(AtomicUsize::new(0));
        let launcher_stop = Arc::new(AtomicBool::new(false));
        let launcher = Arc::new(CountingLauncher {
            starts: starts.clone(),
            attempts: attempts.clone(),
            stop: launcher_stop.clone(),
        });
        let mut cfg = HubConfig::in_dir(&root);
        cfg.boot_reconcile_window_ms = 0;
        cfg.install_prefix = Some(root.to_owned());
        cfg.component_dirs = vec![root.join("global/components")];
        let hub = MicrokernelHub::open(cfg)?.with_launcher(launcher);
        let _server = HubServer::bind(&socket, hub)?;

        let buddy_clock: Arc<dyn Clock + Send + Sync> = Arc::new(UptimeClock::new());
        let (buddy_svc, _) =
            BuddyService::new_manual(BuddyServiceConfig::new(buddy_root), buddy_clock)?;
        let buddy_shared = Arc::new(Mutex::new(buddy_svc));
        let buddy_stop = Arc::new(AtomicBool::new(false));
        let buddy_thread = {
            let sock = socket.clone();
            let svc = buddy_shared.clone();
            let stop = buddy_stop.clone();
            thread::spawn(move || run_buddy_loop(&sock, svc, stop))
        };

        let inner = (|| -> Result {
            let mut observer = RpcClient::connect(&socket, LIMIT)?;
            until(|| {
                let disc = observer.service_discover(Some("buddy"), false)?;
                Ok(disc
                    .products
                    .iter()
                    .any(|p| p.service_id == "buddy" && p.online))
            })?;

            let ws_ctx = json!({
                "components": [{"service_id": "speak", "display_name": "OwO Speak", "running": false}],
                "tiles": [{"id": "deploy", "name": "Deploy", "command": "./deploy.sh", "icon": "gear", "default": false}],
                "default_tile": "shell"
            });

            // 1. CLI vs MCP parity on `buddy.ask` for LaunchComponent, UpsertTile, SetDefaultTile, and fail-closed unknown app.
            let prompts = [
                (
                    "hey buddy please launch owo-speak",
                    json!({"type": "launch_component", "service_id": "speak"}),
                ),
                (
                    "create tile Build with script make release --env=staging icon hardware and set as default",
                    json!({
                        "type": "upsert_tile",
                        "name": "Build",
                        "command": "make release --env=staging",
                        "icon": "hardware",
                        "set_as_default": true
                    }),
                ),
                (
                    "set default tile to Deploy",
                    json!({"type": "set_default_tile", "tile_id": "deploy"}),
                ),
                ("hey buddy launch nonexistent-app", Value::Null),
            ];
            for (prompt, expected_action) in prompts {
                let req = json!({"prompt": prompt, "workspace_context": ws_ctx});
                let mut cli_res = invoke_frontend(Entry::Cli, &socket, "buddy", "ask", req.clone())?
                    .ok_or("missing CLI buddy.ask reply")?;
                let mut mcp_res = invoke_frontend(Entry::Mcp, &socket, "buddy", "ask", req)?
                    .ok_or("missing MCP buddy.ask reply")?;
                if let Some(obj) = cli_res.as_object_mut() {
                    obj.remove("latency_ms");
                }
                if let Some(obj) = mcp_res.as_object_mut() {
                    obj.remove("latency_ms");
                }
                assert_eq!(cli_res["action"], expected_action, "CLI mismatch for {prompt}");
                assert_eq!(mcp_res["action"], expected_action, "MCP mismatch for {prompt}");
                assert_eq!(cli_res, mcp_res, "CLI vs MCP buddy.ask mismatch for {prompt}");
            }

            // 2. Live Mux ⌘K×2 Buddy conversational launch (`buddy.ask` -> LaunchComponent -> `service.start`).
            let mux = Arc::new(Mutex::new(
                MuxRuntime::new_live(
                    MuxUptimeClock::new(),
                    MetalOffscreenTarget::new()?,
                    MockAudioBackend::new(),
                    true,
                    Some(root.to_owned()),
                )?
                .with_owo_home(root.to_owned()),
            ));
            let mux_stop = Arc::new(AtomicBool::new(false));
            let mux_worker = {
                let signal = mux_stop.clone();
                let sock = socket.clone();
                let runtime = mux.clone();
                thread::spawn(move || run_owod_mux_loop(&sock, runtime, signal))
            };
            let mux_res = (|| -> Result {
                until(|| {
                    Ok(mux
                        .lock()
                        .map_err(|_| "mux lock")?
                        .shell()
                        .live_plugin_slots()
                        .iter()
                        .any(|s| s.service_id == "speak"))
                })?;
                {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
                    rt.apply_config_map(&serde_json::from_value(json!({
                        "display.mode": "fun",
                        "buddy.enabled": true,
                        "helper.agent": "buddy"
                    }))?)?;
                    let open = rt.inject(&open_double_k())?;
                    assert!(open.helper_modal_open);
                    // Conversational prompt bypasses direct `parse_helper_intent` and routes via `buddy.ask`.
                    rt.inject(&submit_helper_text("hey buddy please launch owo-speak"))?;
                }
                until(|| Ok(attempts.load(Ordering::SeqCst) == 1))?;
                thread::sleep(Duration::from_millis(80));
                assert_eq!(attempts.load(Ordering::SeqCst), 1);
                let launched = starts.lock().map_err(|_| "starts lock")?.clone();
                assert_eq!(launched, vec!["speak"]);
                Ok(())
            })();
            mux_stop.store(true, Ordering::Release);
            let _ = mux_worker.join();
            mux_res?;

            let observed = json!({"attempts": attempts.load(Ordering::SeqCst), "launched": ["speak"]});
            let divergent = json!({"attempts": 2, "launched": ["speak"]});
            assert_ne!(observed, divergent);
            println!(
                "{}",
                json!({"action":"buddy.ask","case":"LaunchComponent, UpsertTile, SetDefaultTile & fail-closed across Mux/CLI/MCP","duplicate_control":"detected","status":"verified"})
            );
            Ok(())
        })();

        buddy_stop.store(true, Ordering::Release);
        launcher_stop.store(true, Ordering::Release);
        let _ = buddy_thread.join();
        inner
    })();
    let _ = fs::remove_dir_all(&root);
    res
}

fn exercise_double_k_tile_entry(entry: Entry, root: &Path) -> Result<Value> {
    let socket = root.join("owod.sock");
    let data = root.join("ptyd");
    let buddy_root = root.join("buddy");
    fs::create_dir_all(&data)?;
    fs::create_dir_all(&buddy_root)?;
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;

    let ptyd_svc = PtydService::open(PtydConfig::in_dir(&data))?;
    let mut ptyd_daemon = PtydDaemon::start(socket.clone(), ptyd_svc)?;
    until(|| Ok(ptyd_daemon.is_connected()))?;

    let buddy_clock: Arc<dyn Clock + Send + Sync> = Arc::new(UptimeClock::new());
    let (buddy_svc, _) = BuddyService::new_manual(BuddyServiceConfig::new(buddy_root), buddy_clock)?;
    let buddy_shared = Arc::new(Mutex::new(buddy_svc));
    let buddy_stop = Arc::new(AtomicBool::new(false));
    let buddy_thread = {
        let sock = socket.clone();
        let svc = buddy_shared.clone();
        let stop = buddy_stop.clone();
        thread::spawn(move || run_buddy_loop(&sock, svc, stop))
    };

    let result = (|| -> Result<Value> {
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        until(|| {
            let disc = observer.service_discover(Some("buddy"), false)?;
            Ok(disc.products.iter().any(|p| p.service_id == "buddy" && p.online))
        })?;

        match entry {
            Entry::Keyboard => {
                let mux = Arc::new(Mutex::new(
                    MuxRuntime::new_live(
                        MuxUptimeClock::new(),
                        MetalOffscreenTarget::new()?,
                        MockAudioBackend::new(),
                        true,
                        Some(root.to_owned()),
                    )?
                    .with_owo_home(root.to_owned()),
                ));
                let stop = Arc::new(AtomicBool::new(false));
                let mux_worker = {
                    let signal = stop.clone();
                    let sock = socket.clone();
                    let runtime = mux.clone();
                    thread::spawn(move || run_owod_mux_loop(&sock, runtime, signal))
                };
                let ui_res = (|| -> Result<()> {
                    {
                        let mut rt = mux.lock().map_err(|_| "mux lock")?;
                        rt.apply_config_map(&serde_json::from_value(json!({
                            "display.mode": "fun",
                            "buddy.enabled": true,
                            "helper.agent": "buddy"
                        }))?)?;
                        let open = rt.inject(&open_double_k())?;
                        assert!(open.helper_modal_open);
                        // Also verifies `icon buddy` is never hijacked by `HelperIntent::Buddy`.
                        rt.inject(&submit_helper_text(
                            "create tile Deploy with script ./deploy.sh icon buddy and set as default",
                        ))?;
                    }
                    until(|| {
                        let listed = observer.dispatch_dynamic(
                            "ptyd",
                            "preset",
                            serde_json::from_value(json!({"op":"list"}))?,
                            None,
                        )?;
                        let cfg = observer.config_get(Some("mux.default_session_preset"))?;
                        Ok(listed["presets"]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|p| p["id"] == "deploy" && p["icon"] == "buddy"))
                            && cfg["value"] == json!("deploy"))
                    })?;
                    // Edit the existing tile's script and icon via double-K Buddy.
                    {
                        let mut rt = mux.lock().map_err(|_| "mux lock")?;
                        rt.inject(&submit_helper_text(
                            "edit tile Deploy script ./deploy-prod.sh icon plug",
                        ))?;
                    }
                    until(|| {
                        let listed = observer.dispatch_dynamic(
                            "ptyd",
                            "preset",
                            serde_json::from_value(json!({"op":"list"}))?,
                            None,
                        )?;
                        Ok(listed["presets"].as_array().is_some_and(|a| {
                            a.iter().any(|p| {
                                p["id"] == "deploy"
                                    && p["command"] == "./deploy-prod.sh"
                                    && p["icon"] == "plug"
                            })
                        }))
                    })?;
                    // Standalone SetDefaultTile back to shell, then back to deploy.
                    {
                        let mut rt = mux.lock().map_err(|_| "mux lock")?;
                        rt.inject(&submit_helper_text("set default tile to shell"))?;
                    }
                    until(|| {
                        let cfg = observer.config_get(Some("mux.default_session_preset"))?;
                        Ok(cfg["value"] == json!("shell"))
                    })?;
                    {
                        let mut rt = mux.lock().map_err(|_| "mux lock")?;
                        rt.inject(&submit_helper_text("make Deploy the default tile"))?;
                    }
                    until(|| {
                        let cfg = observer.config_get(Some("mux.default_session_preset"))?;
                        Ok(cfg["value"] == json!("deploy"))
                    })?;
                    Ok(())
                })();
                stop.store(true, Ordering::Release);
                let _ = mux_worker.join();
                ui_res?;
            }
            Entry::Cli => {
                let mut rpc = RpcClient::connect(&socket, LIMIT)?;
                let created = invoke_frontend(
                    Entry::Cli,
                    &socket,
                    "ptyd",
                    "preset",
                    json!({
                        "op": "upsert",
                        "preset": {
                            "id": "deploy",
                            "name": "Deploy",
                            "agent_kind": "shell",
                            "icon": "buddy",
                            "workspace_mode": "current",
                            "command": "./deploy.sh"
                        }
                    }),
                )?
                .ok_or("missing CLI preset create reply")?;
                assert!(created["presets"].is_array());
                let mut cfg_out = Vec::new();
                execute_config_cmd(
                    &mut rpc,
                    "set",
                    &["mux.default_session_preset=deploy".to_owned()],
                    &mut cfg_out,
                )?;
                let edited = invoke_frontend(
                    Entry::Cli,
                    &socket,
                    "ptyd",
                    "preset",
                    json!({
                        "op": "upsert",
                        "preset": {
                            "id": "deploy",
                            "name": "Deploy",
                            "agent_kind": "shell",
                            "icon": "plug",
                            "workspace_mode": "current",
                            "command": "./deploy-prod.sh"
                        }
                    }),
                )?
                .ok_or("missing CLI preset edit reply")?;
                assert!(edited["presets"].is_array());
                let mut reset_out = Vec::new();
                execute_config_cmd(
                    &mut rpc,
                    "set",
                    &["mux.default_session_preset=shell".to_owned()],
                    &mut reset_out,
                )?;
                let mut back_out = Vec::new();
                execute_config_cmd(
                    &mut rpc,
                    "set",
                    &["mux.default_session_preset=deploy".to_owned()],
                    &mut back_out,
                )?;
            }
            Entry::Mcp => {
                let _ = invoke_frontend(
                    Entry::Mcp,
                    &socket,
                    "ptyd",
                    "preset",
                    json!({
                        "op": "upsert",
                        "preset": {
                            "id": "deploy",
                            "name": "Deploy",
                            "agent_kind": "shell",
                            "icon": "buddy",
                            "workspace_mode": "current",
                            "command": "./deploy.sh"
                        }
                    }),
                )?;
                let cfg_reply = mcp_call(
                    &socket,
                    "owo_config_set",
                    json!({"entries": [{"key": "mux.default_session_preset", "value": "deploy"}]}),
                )?;
                assert_eq!(cfg_reply["result"]["isError"], json!(false), "{cfg_reply}");
                let _ = invoke_frontend(
                    Entry::Mcp,
                    &socket,
                    "ptyd",
                    "preset",
                    json!({
                        "op": "upsert",
                        "preset": {
                            "id": "deploy",
                            "name": "Deploy",
                            "agent_kind": "shell",
                            "icon": "plug",
                            "workspace_mode": "current",
                            "command": "./deploy-prod.sh"
                        }
                    }),
                )?;
                let reset_reply = mcp_call(
                    &socket,
                    "owo_config_set",
                    json!({"entries": [{"key": "mux.default_session_preset", "value": "shell"}]}),
                )?;
                assert_eq!(reset_reply["result"]["isError"], json!(false), "{reset_reply}");
                let back_reply = mcp_call(
                    &socket,
                    "owo_config_set",
                    json!({"entries": [{"key": "mux.default_session_preset", "value": "deploy"}]}),
                )?;
                assert_eq!(back_reply["result"]["isError"], json!(false), "{back_reply}");
            }
            _ => return Err("unsupported entry point".into()),
        }

        let listed = observer.dispatch_dynamic(
            "ptyd",
            "preset",
            serde_json::from_value(json!({"op":"list"}))?,
            None,
        )?;
        let cfg = observer.config_get(Some("mux.default_session_preset"))?;
        Ok(json!({
            "presets": listed["presets"],
            "default_session_preset": cfg["value"],
        }))
    })();

    buddy_stop.store(true, Ordering::Release);
    let _ = buddy_thread.join();
    ptyd_daemon.stop();
    result
}

pub(super) fn double_k_buddy_tile_crud_and_default_parity() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let root = std::env::temp_dir().join(format!("t5-tile-{}-{entry:?}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = exercise_double_k_tile_entry(entry, &root);
        let _ = fs::remove_dir_all(&root);
        let trace = res?;
        println!("double_k_tile {entry:?} {trace}");
        assert_eq!(trace["default_session_preset"], json!("deploy"));
        assert_eq!(trace["presets"][0]["id"], json!("deploy"));
        assert_eq!(trace["presets"][0]["command"], json!("./deploy-prod.sh"));
        assert_eq!(trace["presets"][0]["icon"], json!("plug"));
        traces.push(trace);
    }
    assert!(traces.windows(2).all(|pair| pair[0] == pair[1]));
    let mut divergent = traces[0].clone();
    divergent["default_session_preset"] = json!("shell");
    assert_ne!(traces[0], divergent);
    println!(
        "{}",
        json!({"action":"ptyd.preset","case":"double-K Buddy create/edit tile + standalone SetDefaultTile parity","duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}
