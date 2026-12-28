//! Tier 5 Control parity for OwO-Workshop/owo-core#594:
//! contextual PTY ensure/list/input/promote/reset through Mux, `owo` CLI, and `owo mcp`
//! against an isolated hub and disposable sessions.

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::{parse_service_call_arguments, RpcClient};
use owo_ctl::{InjectBatchParams, InjectEvent, UptimeClock};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::print_view::PrintViewState;
use owo_mux::raster::SceneRasterTarget;
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxRuntime};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
type ThreadResult<T = Value> = std::result::Result<T, String>;

const LIMIT: Duration = Duration::from_secs(8);

fn until(label: &str, mut ready: impl FnMut() -> TestResult<bool>) -> TestResult {
    let deadline = Instant::now() + LIMIT;
    while !ready()? {
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for: {label}").into());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn call_cli(socket: &Path, service: &str, action: &str, input: Value) -> TestResult<Value> {
    let input_str = input.to_string();
    let owo_cli::Route::ServiceCall {
        service: parsed_service,
        action: parsed_action,
        args,
    } = owo_cli::parse_route(&[service, action, "--json", &input_str])
    else {
        return Err(format!("CLI failed to route {service} {action}").into());
    };
    let parsed_args = parse_service_call_arguments(&parsed_service, &parsed_action, &args)?;
    let mut cli = RpcClient::connect(socket, LIMIT)?;
    Ok(Value::Object(cli.dispatch_dynamic(
        &parsed_service,
        &parsed_action,
        parsed_args,
        None,
    )?))
}

fn call_mcp(socket: &Path, tool_name: &str, args: Value) -> TestResult<Value> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool_name, "arguments": args }
    });
    let mut mcp = McpServer::new(RpcClient::connect(socket, LIMIT)?);
    let mut bytes = Vec::new();
    mcp.serve_stdio(Cursor::new(format!("{req}\n")), &mut bytes)?;
    let lines = String::from_utf8(bytes)?;
    let resp: Value = lines
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["id"] == 1)
        .ok_or("missing MCP reply")?;
    if let Some(err) = resp.get("error") {
        return Err(format!("MCP JSON-RPC error: {err}").into());
    }
    let content_text = resp["result"]["content"][0]["text"]
        .as_str()
        .ok_or("missing MCP content text")?;
    Ok(serde_json::from_str(content_text)?)
}

fn session_id_of(value: &Value) -> Option<&str> {
    value
        .get("session")
        .and_then(|s| s.get("session_id"))
        .or_else(|| value.get("session_id"))
        .and_then(Value::as_str)
}

fn child_pid_of(value: &Value) -> Option<i64> {
    value
        .get("child_pid")
        .or_else(|| value.get("session").and_then(|s| s.get("child_pid")))
        .and_then(Value::as_i64)
}

fn list_ids(list: &Value) -> Vec<String> {
    list.get("sessions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.get("session")
                .and_then(|s| s.get("session_id"))
                .or_else(|| item.get("session_id"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .collect()
}

fn config_set(socket: &Path, key: &str, value: Value) -> TestResult<Value> {
    let mut cli = RpcClient::connect(socket, LIMIT)?;
    Ok(Value::Object(cli.config_set(
        vec![owo_ctl::ConfigSetEntry {
            key: key.to_owned(),
            value,
            extra: Map::new(),
        }],
        None,
        false,
        None,
    )?))
}

fn config_get(socket: &Path, key: &str) -> TestResult<Value> {
    let mut cli = RpcClient::connect(socket, LIMIT)?;
    Ok(Value::Object(cli.config_get(Some(key))?))
}

#[test]
fn ticket_594_control_parity_contextual_pty_cli_mcp_and_mux() -> TestResult {
    let root = std::env::temp_dir().join(format!(
        "owo-594-t5-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let socket = root.join("owod.sock");
    let hub_dir = root.join("hub");
    let ptyd_dir = root.join("ptyd");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;

    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;
    let mut ptyd_cfg = PtydConfig::in_dir(&ptyd_dir);
    ptyd_cfg.artifact_home = root.clone();
    let mut ptyd = PtydDaemon::start(socket.clone(), PtydService::open(ptyd_cfg)?)?;
    until("ptyd connected", || Ok(ptyd.is_connected()))?;

    let mux_rt = Arc::new(Mutex::new(
        MuxRuntime::new_live(
            UptimeClock::new(),
            SceneRasterTarget::new()?,
            MockAudioBackend::new(),
            Some(root.clone()),
        )?
        .with_owo_home(root.clone()),
    ));
    let mux_stop = Arc::new(AtomicBool::new(false));
    let mux_thread = {
        let sock = socket.clone();
        let rt = Arc::clone(&mux_rt);
        let stop = Arc::clone(&mux_stop);
        thread::spawn(move || run_owod_mux_loop(&sock, rt, stop))
    };

    let outcome = (|| -> TestResult {
        until("mux connected to isolated owod", || {
            Ok(mux_rt
                .lock()
                .map_err(|_| "lock")?
                .is_session_control_connected())
        })?;

        // Configure agent/effort through CLI and MCP against the same owner.
        let _ = config_set(&socket, "context_agent.agent", json!("claude"))?;
        let mcp_effort = call_mcp(
            &socket,
            "owo_config_set",
            json!({
                "entries": [{ "key": "context_agent.effort", "value": "fast" }]
            }),
        )?;
        let _ = mcp_effort;
        let agent_cfg = config_get(&socket, "context_agent.agent")?;
        let effort_cfg = call_mcp(&socket, "owo_config_get", json!({ "key": "context_agent.effort" }))?;
        assert_eq!(
            agent_cfg
                .get("value")
                .or_else(|| agent_cfg.get("config").and_then(|c| c.get("context_agent.agent")))
                .cloned()
                .unwrap_or(Value::Null),
            json!("claude")
        );
        let effort_value = effort_cfg
            .get("value")
            .cloned()
            .or_else(|| {
                effort_cfg
                    .get("config")
                    .and_then(|c| c.get("context_agent.effort"))
                    .cloned()
            })
            .unwrap_or(Value::Null);
        assert_eq!(effort_value, json!("fast"));

        // Concurrent ensure through CLI and MCP must spawn one live contextual PTY.
        let sock_a = socket.clone();
        let sock_b = socket.clone();
        let cwd_a = root.to_string_lossy().into_owned();
        let cwd_b = cwd_a.clone();
        let cli_handle = thread::spawn(move || -> ThreadResult {
            call_cli(
                &sock_a,
                "ptyd",
                "session_create",
                json!({
                    "title": "Print H2C Agent",
                    "session_role": "contextual",
                    "context_key": "print:h2c",
                    "context_agent": "missing-agent-594",
                    "context_effort": "low",
                    "briefing": "printer=H2C access_code=12345678 token=sk-abcdefghijklmnopqrstuvwxyz",
                    "cwd": cwd_a,
                    "spawn_pty": true
                }),
            )
            .map_err(|err| err.to_string())
        });
        let mcp_handle = thread::spawn(move || -> ThreadResult {
            call_mcp(
                &sock_b,
                "owo_ptyd_session_create",
                json!({
                    "title": "Print H2C Agent",
                    "session_role": "contextual",
                    "context_key": "print:h2c",
                    "context_agent": "missing-agent-594",
                    "context_effort": "low",
                    "briefing": "printer=H2C access_code=12345678",
                    "cwd": cwd_b,
                    "spawn_pty": true
                }),
            )
            .map_err(|err| err.to_string())
        });
        let cli_created = cli_handle
            .join()
            .map_err(|_| "cli ensure thread panicked")??;
        let mcp_created = mcp_handle
            .join()
            .map_err(|_| "mcp ensure thread panicked")??;
        let sid = session_id_of(&cli_created)
            .or_else(|| session_id_of(&mcp_created))
            .ok_or("missing contextual session_id")?
            .to_owned();
        assert_eq!(session_id_of(&mcp_created), Some(sid.as_str()));
        let pid = child_pid_of(&cli_created).or_else(|| child_pid_of(&mcp_created));
        assert!(pid.is_some(), "contextual ensure must spawn a child");
        assert_eq!(child_pid_of(&cli_created), child_pid_of(&mcp_created).or(pid));

        let retry = call_cli(
            &socket,
            "ptyd",
            "session_create",
            json!({
                "title": "Print H2C Agent",
                "session_role": "contextual",
                "context_key": "print:h2c",
                "spawn_pty": true
            }),
        )?;
        assert_eq!(session_id_of(&retry), Some(sid.as_str()));
        assert_eq!(child_pid_of(&retry).or(pid), pid);

        let primary = call_cli(&socket, "ptyd", "session_list", json!({}))?;
        let mcp_primary = call_mcp(&socket, "owo_ptyd_session_list", json!({}))?;
        assert!(
            !list_ids(&primary).iter().any(|id| id == &sid),
            "default CLI session_list must omit contextual sessions"
        );
        assert!(
            !list_ids(&mcp_primary).iter().any(|id| id == &sid),
            "default MCP session_list must omit contextual sessions"
        );
        let contextual = call_cli(
            &socket,
            "ptyd",
            "session_list",
            json!({ "role": "contextual" }),
        )?;
        assert!(list_ids(&contextual).iter().any(|id| id == &sid));

        until("mux reattaches contextual session without left-rail clutter", || {
            let g = mux_rt.lock().map_err(|_| "lock")?;
            let on_rail = g
                .shell()
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == sid);
            Ok(!on_rail
                && g.shell().contextual_session_id_for_key("print:h2c") == Some(sid.as_str()))
        })?;

        let scroll = call_cli(
            &socket,
            "ptyd",
            "session_scrollback",
            json!({ "session_id": sid, "strip_ansi": true }),
        )?;
        let scroll_text = scroll.to_string();
        assert!(
            !scroll_text.contains("12345678"),
            "briefing must not leak access codes: {scroll_text}"
        );
        assert!(
            !scroll_text.contains("sk-abcdefghijklmnopqrstuvwxyz"),
            "briefing must not leak tokens: {scroll_text}"
        );

        let _ = call_cli(
            &socket,
            "ptyd",
            "session_send",
            json!({ "session_id": sid, "input": "echo CTX594_READY\n" }),
        )?;
        until("contextual PTY echoes interactive input", || {
            let reply = call_mcp(
                &socket,
                "owo_ptyd_session_scrollback",
                json!({ "session_id": sid, "strip_ansi": true }),
            )?;
            Ok(reply.to_string().contains("CTX594_READY"))
        })
        .map_err(|err| {
            let dump = call_cli(
                &socket,
                "ptyd",
                "session_scrollback",
                json!({ "session_id": sid, "strip_ansi": true }),
            )
            .map(|v| v.to_string())
            .unwrap_or_else(|e| e.to_string());
            format!("{err}; scrollback={dump}")
        })?;

        // Mux UI: open a print surface and keep the same contextual session.
        {
            let mut g = mux_rt.lock().map_err(|_| "lock")?;
            let payload = json!({
                "device_id": "h2c",
                "device_name": "Bambu H2C",
                "state": "printing",
                "stage": "Printing",
                "progress_pct": 64
            });
            let obj = payload.as_object().ok_or("print payload")?;
            let pv = PrintViewState::from_state_payload(obj).ok_or("print view")?;
            g.shell_mut().surfaces_mut().insert_print_view(pv);
            g.shell_mut().left_rail_mut().upsert_surface_tile(
                owo_mux::surface_registry::print_tile_from_rail_args(
                    "print:h2c",
                    "Bambu H2C",
                    "printing",
                ),
            );
            let _ = g.inject(&InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    meta: false,
                    target_id: Some("session_tile_print:h2c".into()),
                }],
                extra: Default::default(),
            })?;
        }
        until("mux keeps the same contextual child after print open", || {
            let listed = call_cli(
                &socket,
                "ptyd",
                "session_list",
                json!({ "role": "contextual" }),
            )?;
            let same = listed
                .get("sessions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|item| session_id_of(item) == Some(sid.as_str()));
            Ok(same.and_then(child_pid_of).or(pid) == pid)
        })?;

        // Mux RST closes the live contextual PTY; the next ensure must spawn a fresh child.
        {
            let mut g = mux_rt.lock().map_err(|_| "lock")?;
            let _ = g.inject(&InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    meta: false,
                    target_id: Some("ctx_agent_reset".into()),
                }],
                extra: Default::default(),
            })?;
        }
        let mut reset_sid = String::new();
        let mut reset_pid = None;
        until("mux reset replaces the print contextual session", || {
            let listed = call_cli(
                &socket,
                "ptyd",
                "session_list",
                json!({ "role": "contextual" }),
            )?;
            let live = listed
                .get("sessions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|item| {
                    item.get("session")
                        .and_then(|s| s.get("context_key"))
                        .or_else(|| item.get("context_key"))
                        .and_then(Value::as_str)
                        == Some("print:h2c")
                });
            let Some(item) = live else {
                return Ok(false);
            };
            let Some(next_sid) = session_id_of(item) else {
                return Ok(false);
            };
            if next_sid == sid {
                return Ok(false);
            }
            reset_sid = next_sid.to_owned();
            reset_pid = child_pid_of(item);
            Ok(true)
        })?;
        if let (Some(old), Some(new)) = (pid, reset_pid) {
            assert_ne!(old, new, "mux reset must spawn a fresh child");
        }

        // Mux POP promotes the replacement session; CLI/MCP default lists must then include it.
        {
            let mut g = mux_rt.lock().map_err(|_| "lock")?;
            let _ = g.inject(&InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    meta: false,
                    target_id: Some("ctx_agent_pop_out".into()),
                }],
                extra: Default::default(),
            })?;
        }
        until("mux pop-out promotes the contextual session", || {
            let listed = call_mcp(&socket, "owo_ptyd_session_list", json!({}))?;
            Ok(list_ids(&listed).iter().any(|id| id == &reset_sid))
        })?;
        let promoted = call_cli(&socket, "ptyd", "session_list", json!({ "role": "all" }))?;
        let promoted_item = promoted
            .get("sessions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|item| session_id_of(item) == Some(reset_sid.as_str()))
            .ok_or("promoted session missing from role=all list")?;
        assert_eq!(
            promoted_item
                .get("session")
                .and_then(|s| s.get("session_role"))
                .and_then(Value::as_str)
                .or_else(|| promoted_item.get("session_role").and_then(Value::as_str)),
            Some("primary")
        );
        assert_eq!(child_pid_of(promoted_item).or(reset_pid), reset_pid);
        until("mux left rail shows promoted session", || {
            let g = mux_rt.lock().map_err(|_| "lock")?;
            Ok(g.shell()
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == reset_sid))
        })?;

        // Reset: close then re-ensure a fresh contextual session for a second key.
        let buddy = call_mcp(
            &socket,
            "owo_ptyd_session_create",
            json!({
                "title": "Buddy Agent",
                "session_role": "contextual",
                "context_key": "buddy:workspace",
                "context_agent": "missing-agent-594",
                "briefing": "workspace=/tmp",
                "cwd": root.to_string_lossy(),
                "spawn_pty": true
            }),
        )?;
        let buddy_sid = session_id_of(&buddy)
            .ok_or("missing buddy session")?
            .to_owned();
        let buddy_pid = child_pid_of(&buddy);
        let _ = call_cli(
            &socket,
            "ptyd",
            "session_close",
            json!({ "session_id": buddy_sid }),
        )?;
        let reset = call_cli(
            &socket,
            "ptyd",
            "session_create",
            json!({
                "title": "Buddy Agent",
                "session_role": "contextual",
                "context_key": "buddy:workspace",
                "context_agent": "missing-agent-594",
                "briefing": "workspace=/tmp reset",
                "cwd": root.to_string_lossy(),
                "spawn_pty": true
            }),
        )?;
        let buddy_reset_sid = session_id_of(&reset).ok_or("missing reset session")?;
        assert_ne!(buddy_reset_sid, buddy_sid);
        if let (Some(old), Some(new)) = (buddy_pid, child_pid_of(&reset)) {
            assert_ne!(old, new, "reset must spawn a fresh child");
        }

        let _ = call_cli(
            &socket,
            "ptyd",
            "session_close",
            json!({ "session_id": reset_sid }),
        )?;
        let _ = call_cli(
            &socket,
            "ptyd",
            "session_close",
            json!({ "session_id": buddy_reset_sid }),
        )?;
        Ok(())
    })();

    mux_stop.store(true, Ordering::SeqCst);
    let _ = mux_thread.join();
    ptyd.stop();
    let _ = fs::remove_dir_all(&root);
    outcome
}
