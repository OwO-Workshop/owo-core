//! Tier 5 Control parity for OwO-Workshop/owo-core#594:
//! contextual PTY ensure/list/input/promote/reset through Mux, `owo` CLI, and `owo mcp`
//! against an isolated hub and disposable sessions.

mod common;

use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use common::{
    invoke_cli_on_socket, until_with, FixtureTempDir, IsolatedHub, MuxControlFixture,
};
use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::RpcClient;
use owo_mux::print_view::PrintViewState;
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use serde_json::{json, Value};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
type ThreadResult<T = Value> = std::result::Result<T, String>;

const LIMIT: Duration = Duration::from_secs(8);

fn until(label: &str, ready: impl FnMut() -> TestResult<bool>) -> TestResult {
    until_with(LIMIT, ready).map_err(|_| format!("timed out waiting for: {label}").into())
}

fn call_cli(socket: &Path, service: &str, action: &str, input: Value) -> TestResult<Value> {
    let val = invoke_cli_on_socket(socket, service, action, input)?;
    if let Value::String(err) = val {
        return Err(err.into());
    }
    Ok(val)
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

fn config_get(hub: &IsolatedHub, key: &str) -> TestResult<Value> {
    let mut cli = hub.connect_client()?;
    Ok(Value::Object(cli.config_get(Some(key))?))
}

#[test]
fn ticket_594_control_parity_contextual_pty_cli_mcp_and_mux() -> TestResult {
    let root_guard = FixtureTempDir::new("owo-594-t5")?;
    let root = root_guard.path().to_path_buf();
    let hub_dir = root.join("hub");
    let ptyd_dir = root.join("ptyd");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;

    let hub = IsolatedHub::start_in_dir(&hub_dir)?;
    let socket = hub.socket().to_path_buf();
    let mut ptyd_cfg = PtydConfig::in_dir(&ptyd_dir);
    ptyd_cfg.artifact_home = root.clone();
    let mut ptyd = PtydDaemon::start(socket.clone(), PtydService::open(ptyd_cfg)?)?;
    until("ptyd connected", || Ok(ptyd.is_connected()))?;

    let fixture = MuxControlFixture::builder("owo-594-mux")
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(root.clone())
        .spawn()?;
    let mux_rt = Arc::clone(fixture.runtime());

    let outcome = (|| -> TestResult {
        until("mux connected to isolated owod", || {
            Ok(mux_rt
                .lock()
                .map_err(|_| "lock")?
                .is_session_control_connected())
        })?;

        // Configure agent/effort through CLI and MCP against the same owner.
        let _ = hub.config_set("context_agent.agent", json!("claude"))?;
        let _ = hub.invoke_mcp_config_set("context_agent.effort", json!("fast"))?;
        let agent_cfg = config_get(&hub, "context_agent.agent")?;
        let effort_cfg =
            call_mcp(&socket, "owo_config_get", json!({ "key": "context_agent.effort" }))?;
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
        }
        let _ = fixture.click_target("session_tile_print:h2c")?;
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
        let _ = fixture.click_target("ctx_agent_reset")?;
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
        let _ = fixture.click_target("ctx_agent_pop_out")?;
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

    let shutdown_res = fixture.shutdown();
    ptyd.stop();
    shutdown_res?;
    outcome
}

#[test]
fn ticket_683_print_contextual_pty_real_click_typing_live_render_and_no_eviction() -> TestResult {
    use owo_ctl::InjectEvent;
    use owo_mux::render_target::{DEFAULT_CAPTURE_HEIGHT, DEFAULT_CAPTURE_WIDTH};

    let root_guard = FixtureTempDir::new("owo-683-t5")?;
    let root = root_guard.path().to_path_buf();
    let hub_dir = root.join("hub");
    let ptyd_dir = root.join("ptyd");
    let empty_bin = root.join("empty-bin");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;
    fs::create_dir_all(&empty_bin)?;

    let hub = IsolatedHub::start_in_dir(&hub_dir)?;
    let socket = hub.socket().to_path_buf();
    let mut ptyd_cfg = PtydConfig::in_dir(&ptyd_dir);
    ptyd_cfg.artifact_home = root.clone();
    let mut svc = PtydService::open(ptyd_cfg)?;
    svc.set_helper_search_path(empty_bin.into_os_string());
    let mut ptyd = PtydDaemon::start(socket.clone(), svc)?;
    until("ptyd connected", || Ok(ptyd.is_connected()))?;

    let fixture = MuxControlFixture::builder("owo-683-mux")
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(root.clone())
        .spawn()?;
    let mux_rt = Arc::clone(fixture.runtime());

    let outcome = (|| -> TestResult {
        until("mux connected to isolated owod", || {
            Ok(mux_rt
                .lock()
                .map_err(|_| "lock")?
                .is_session_control_connected())
        })?;
        // Wait for initial primary PTY to be live on the rail so we can also test eviction & live_pty_session_id safety.
        until("initial primary PTY attached", || {
            let g = mux_rt.lock().map_err(|_| "lock")?;
            Ok(g.shell().terminal().is_attached() && !g.shell().left_rail().sessions().is_empty())
        })?;
        let primary_sid = mux_rt
            .lock()
            .map_err(|_| "lock")?
            .shell()
            .left_rail()
            .active_session_id()
            .to_owned();

        // Dock a print surface and switch to it via the left-rail tile.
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
        }
        let _ = fixture.click_target("session_tile_print:h2c")?;

        // Wait for contextual PTY to be created AND attached in Mux.
        let mut ctx_sid = String::new();
        until("mux creates and attaches contextual PTY for print:h2c", || {
            let g = mux_rt.lock().map_err(|_| "lock")?;
            let Some(sid) = g.shell().contextual_session_id_for_key("print:h2c") else {
                return Ok(false);
            };
            if g.shell()
                .terminal_for_session(sid)
                .is_some_and(|t| t.is_attached())
            {
                ctx_sid = sid.to_owned();
                return Ok(true);
            }
            Ok(false)
        })?;
        assert_ne!(ctx_sid, primary_sid);

        // Trigger a primary session creation + session_list refresh; contextual PTY must NOT be evicted!
        let extra_primary = call_cli(
            &socket,
            "ptyd",
            "session_create",
            json!({
                "title": "Extra Primary",
                "cwd": root.to_string_lossy(),
                "spawn_pty": true
            }),
        )?;
        let extra_sid = session_id_of(&extra_primary)
            .ok_or("missing extra primary session_id")?
            .to_owned();
        until("mux sees extra primary session while retaining contextual PTY", || {
            let g = mux_rt.lock().map_err(|_| "lock")?;
            let has_extra = g
                .shell()
                .left_rail()
                .sessions()
                .iter()
                .any(|s| s.id == extra_sid);
            let ctx_still_attached = g
                .shell()
                .terminal_for_session(&ctx_sid)
                .is_some_and(|t| t.is_attached());
            Ok(has_extra && ctx_still_attached)
        })?;

        // Build scene and locate real logical coordinates of `ctx_agent_terminal`.
        let (scene_before, hits_before) = mux_rt
            .lock()
            .map_err(|_| "lock")?
            .build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
        assert!(
            !hits_before
                .iter()
                .any(|h| matches!(h.id.as_str(), "terminal_pane" | "terminal_viewport" | "telemetry_bar")),
            "print surface with attached contextual PTY must not emit center chrome hit targets"
        );
        assert!(
            !scene_before
                .texts
                .iter()
                .any(|t| t.id == "ctx_agent_terminal_placeholder"),
            "attached contextual PTY must suppress placeholder text"
        );
        let ctx_rect = hits_before
            .iter()
            .find(|h| h.id == "ctx_agent_terminal")
            .ok_or("missing ctx_agent_terminal hit rect")?
            .clone();
        let click_x = ctx_rect.x + ctx_rect.width * 0.5;
        let click_y = ctx_rect.y + ctx_rect.height * 0.5;

        // Real coordinate click (target_id: None) + interactive typing + Enter via Mux UI (no target_id shortcut!).
        let inject_reply = fixture.inject_typed(&[
            InjectEvent::PointerDown {
                x: click_x,
                y: click_y,
                button: Some("left".into()),
                target_id: None,
            },
            InjectEvent::PointerUp {
                x: click_x,
                y: click_y,
                button: Some("left".into()),
            },
            InjectEvent::PointerClick {
                x: click_x,
                y: click_y,
                button: Some("left".into()),
                count: 1,
                meta: false,
                target_id: None,
            },
            InjectEvent::Text {
                text: "echo CTX683_UI_OK".into(),
            },
            InjectEvent::KeyTap {
                key: "enter".into(),
                modifiers: vec![],
                count: 1,
            },
        ])?;
        let actions: Vec<&str> = inject_reply["dispatched"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["action"].as_str())
            .collect();
        assert!(
            actions.contains(&"click:ctx_agent_terminal"),
            "coordinate click must hit ctx_agent_terminal, got {actions:?}"
        );
        assert!(
            actions.contains(&"text:ctx_agent_terminal"),
            "typing after coordinate click must route to ctx_agent_terminal, got {actions:?}"
        );

        // Owner parity: both CLI and MCP scrollback must observe CTX683_UI_OK and zero `/bin/sh` prose errors.
        until("ptyd CLI and MCP scrollback observe UI-typed CTX683_UI_OK", || {
            let mcp_scroll = call_mcp(
                &socket,
                "owo_ptyd_session_scrollback",
                json!({ "session_id": ctx_sid, "strip_ansi": true }),
            )?;
            Ok(mcp_scroll.to_string().contains("CTX683_UI_OK"))
        })?;
        let cli_scroll = call_cli(
            &socket,
            "ptyd",
            "session_scrollback",
            json!({ "session_id": ctx_sid, "strip_ansi": true }),
        )?;
        let scroll_str = cli_scroll.to_string();
        assert!(scroll_str.contains("CTX683_UI_OK"));
        assert!(
            !scroll_str.to_ascii_lowercase().contains("not found"),
            "shell fallback must not execute briefing prose as commands: {scroll_str}"
        );

        // Live wakeup & render: Mux `poll_terminal_result()` must count contextual output in `active_bytes`
        // and the rendered `RenderScene` must display `CTX683_UI_OK`.
        let mut saw_active_bytes = false;
        let mut saw_rendered_text = false;
        until("mux polls active_bytes and renders CTX683_UI_OK in scene", || {
            let mut g = mux_rt.lock().map_err(|_| "lock")?;
            let poll = g.poll_terminal_result()?;
            if poll.active_bytes > 0 {
                saw_active_bytes = true;
            }
            let (scene, _) =
                g.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
            if scene.texts.iter().any(|t| t.text.contains("CTX683_UI_OK")) {
                saw_rendered_text = true;
            }
            Ok(saw_rendered_text)
        })?;
        assert!(
            saw_rendered_text,
            "rendered Mux scene must display live contextual PTY output"
        );
        // Trigger a fresh echo and verify `poll_terminal_result()` explicitly delivers `active_bytes > 0`.
        let _ = fixture.inject_typed(&[
            InjectEvent::Text {
                text: "echo CTX683_WAKE".into(),
            },
            InjectEvent::KeyTap {
                key: "enter".into(),
                modifiers: vec![],
                count: 1,
            },
        ])?;
        until("mux poll_terminal_result delivers active_bytes > 0 for contextual echo", || {
            let mut g = mux_rt.lock().map_err(|_| "lock")?;
            let poll = g.poll_terminal_result()?;
            if poll.active_bytes > 0 {
                saw_active_bytes = true;
            }
            let (scene, _) =
                g.build_scene(DEFAULT_CAPTURE_WIDTH, DEFAULT_CAPTURE_HEIGHT, 1.0)?;
            Ok(saw_active_bytes && scene.texts.iter().any(|t| t.text.contains("CTX683_WAKE")))
        })?;
        assert!(
            saw_active_bytes,
            "visible contextual PTY output must wake UI via active_bytes > 0"
        );

        let _ = call_cli(
            &socket,
            "ptyd",
            "session_close",
            json!({ "session_id": extra_sid }),
        );
        let _ = call_cli(
            &socket,
            "ptyd",
            "session_close",
            json!({ "session_id": ctx_sid }),
        );
        Ok(())
    })();

    let shutdown_res = fixture.shutdown();
    ptyd.stop();
    shutdown_res?;
    outcome
}
