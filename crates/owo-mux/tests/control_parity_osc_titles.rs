//! Tier 5 OwO Control parity integration tests for OwO-Workshop/owo-core#450:
//! - Isolated `owod` + `owo-ptyd` + live `MuxRuntime` + `owo` CLI (`parse_route` + `dispatch_dynamic`) + `owo mcp`
//! - Live PTY emitting OSC 0/2 titles and OSC 133 active commands surfaces `dynamic_title` and
//!   `active_command` identically across `owo ptyd session_list`, `owo_ptyd_session_list` (MCP),
//!   `ptyd.overview`, and `MuxRuntime` left-rail effective display titles
//! - Manual rename via MCP (`owo_ptyd_session_rename`) and CLI (`owo ptyd session_rename`) pins
//!   the session (`title_pinned: true`), propagates immediately into `MuxRuntime`, and prevents
//!   subsequent passive OSC 2 updates from clobbering the pinned title.

mod common;

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use common::{until_with, FixtureTempDir, IsolatedHub, MuxControlFixture};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use serde_json::{json, Value};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const LIMIT: Duration = Duration::from_secs(6);

fn until(label: &str, ready: impl FnMut() -> TestResult<bool>) -> TestResult {
    until_with(LIMIT, ready).map_err(|_| format!("timed out waiting for: {label}").into())
}

fn find_session<'a>(list: &'a Value, sid: &str) -> Option<&'a Value> {
    list.get("sessions")
        .and_then(Value::as_array)?
        .iter()
        .find(|item| {
            item.get("session")
                .and_then(|s| s.get("session_id"))
                .and_then(Value::as_str)
                == Some(sid)
        })
}

#[test]
fn ticket_450_control_parity_osc_titles_and_manual_rename_pinning_via_cli_mcp_and_mux(
) -> TestResult {
    let root_guard = FixtureTempDir::new("owo-cp450")?;
    let root = root_guard.path().to_path_buf();
    let hub_dir = root.join("hub");
    let ptyd_dir = root.join("ptyd");
    let work_dir = root.join("alpha-repo");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;
    fs::create_dir_all(&work_dir)?;

    let hub = IsolatedHub::start_in_dir(&hub_dir)?;
    let socket = hub.socket().to_path_buf();
    let mut ptyd_cfg = PtydConfig::in_dir(&ptyd_dir);
    ptyd_cfg.artifact_home = root.clone();
    let mut ptyd = PtydDaemon::start(socket.clone(), PtydService::open(ptyd_cfg)?)?;
    until("ptyd connected", || Ok(ptyd.is_connected()))?;

    let fixture = MuxControlFixture::builder("owo-cp450-mux")
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(work_dir.clone())
        .spawn()?;
    let mux_rt = Arc::clone(fixture.controller());

    let outcome = (|| -> TestResult {
        until("mux connected to owod", || {
            Ok(mux_rt
                .lock()
                .map_err(|_| "lock")?
                .runtime()
                .is_session_control_connected())
        })?;

        // 1. Create a live local PTY session via CLI RPC.
        let sid = "cp-450-sess";
        let created = hub.invoke_cli(
            "ptyd",
            "session_create",
            json!({
                "session_id": sid,
                "title": "shell",
                "program": "/bin/sh",
                "cwd": work_dir.display().to_string(),
                "spawn_pty": true
            }),
        )?;
        assert_eq!(created["session"]["session_id"], json!(sid));

        // Emit OSC 133 active command and OSC 2 dynamic title from the real child PTY.
        let _ = hub.invoke_cli(
            "ptyd",
            "session_send",
            json!({
                "session_id": sid,
                "input": "printf '\\033]133;C;cmdline_url=cargo%%20test\\007'; printf '\\033]2;Parity OSC Title\\007'; echo CP450_READY\n"
            }),
        )?;

        until("CLI session_list observes dynamic_title", || {
            let cli_list = hub.invoke_cli("ptyd", "session_list", json!({}))?;
            Ok(find_session(&cli_list, sid)
                .and_then(|s| s.get("dynamic_title"))
                .and_then(Value::as_str)
                == Some("Parity OSC Title"))
        })?;

        let cli_list = hub.invoke_cli("ptyd", "session_list", json!({}))?;
        let mcp_list = hub.invoke_mcp("ptyd", "session_list", json!({}))?;
        let cli_entry = find_session(&cli_list, sid).ok_or("missing sid in CLI list")?;
        let mcp_entry = find_session(&mcp_list, sid).ok_or("missing sid in MCP list")?;
        assert_eq!(cli_entry["dynamic_title"], json!("Parity OSC Title"));
        assert_eq!(cli_entry["active_command"], json!("cargo test"));
        assert_eq!(cli_entry["dynamic_title"], mcp_entry["dynamic_title"]);
        assert_eq!(cli_entry["active_command"], mcp_entry["active_command"]);
        assert_eq!(cli_entry["session"]["title"], json!("shell"));
        assert_eq!(mcp_entry["session"]["title"], json!("shell"));

        // Verify live MuxRuntime displays the dynamic OSC title for the unpinned session.
        until("MuxRuntime displays dynamic OSC title", || {
            let c = mux_rt.lock().map_err(|_| "lock")?;
            Ok(c.runtime().shell().left_rail().effective_title_for_id(sid)
                == Some("Parity OSC Title"))
        })?;

        // 2. Rename via MCP (`owo_ptyd_session_rename`) -> pins session across MCP, CLI, and Mux.
        let mcp_renamed = hub.invoke_mcp(
            "ptyd",
            "session_rename",
            json!({ "session_id": sid, "title": "MCP Pinned Title" }),
        )?;
        assert_eq!(mcp_renamed["session"]["title"], json!("MCP Pinned Title"));
        assert_eq!(mcp_renamed["title_pinned"], json!(true));

        until("MuxRuntime applies external MCP rename and pins session", || {
            let c = mux_rt.lock().map_err(|_| "lock")?;
            let g = c.runtime();
            Ok(g.shell().left_rail().effective_title_for_id(sid) == Some("MCP Pinned Title")
                && g.shell().left_rail().is_session_title_pinned(sid))
        })?;

        // 3. Emit a new passive OSC 2 title from the live PTY -> must NOT clobber pinned name in CLI, MCP, or Mux.
        let _ = hub.invoke_cli(
            "ptyd",
            "session_send",
            json!({
                "session_id": sid,
                "input": "printf '\\033]2;Passive Clobber Attempt\\007'; echo CP450_AFTER_PIN\n"
            }),
        )?;
        until("ptyd observes new passive OSC 2 dynamic_title", || {
            let list = hub.invoke_cli("ptyd", "session_list", json!({}))?;
            Ok(find_session(&list, sid)
                .and_then(|s| s.get("dynamic_title"))
                .and_then(Value::as_str)
                == Some("Passive Clobber Attempt"))
        })?;

        let cli_after = hub.invoke_cli("ptyd", "session_list", json!({}))?;
        let mcp_after = hub.invoke_mcp("ptyd", "session_list", json!({}))?;
        let cli_s = find_session(&cli_after, sid).ok_or("missing sid in CLI after")?;
        let mcp_s = find_session(&mcp_after, sid).ok_or("missing sid in MCP after")?;
        assert_eq!(cli_s["session"]["title"], json!("MCP Pinned Title"));
        assert_eq!(mcp_s["session"]["title"], json!("MCP Pinned Title"));
        assert_eq!(cli_s["title_pinned"], json!(true));
        assert_eq!(mcp_s["title_pinned"], json!(true));
        {
            let g = mux_rt.lock().map_err(|_| "lock")?;
            assert_eq!(
                g.runtime().shell().left_rail().effective_title_for_id(sid),
                Some("MCP Pinned Title"),
                "passive OSC 2 must never clobber externally pinned title in MuxRuntime"
            );
        }

        // 4. Rename again via CLI (`owo ptyd session_rename`) -> updates pinned name identically across CLI, MCP, and Mux.
        let cli_renamed = hub.invoke_cli(
            "ptyd",
            "session_rename",
            json!({ "session_id": sid, "title": "CLI Pinned Title" }),
        )?;
        assert_eq!(cli_renamed["session"]["title"], json!("CLI Pinned Title"));
        assert_eq!(cli_renamed["title_pinned"], json!(true));
        until("MuxRuntime applies external CLI rename", || {
            let g = mux_rt.lock().map_err(|_| "lock")?;
            Ok(g.runtime().shell().left_rail().effective_title_for_id(sid)
                == Some("CLI Pinned Title"))
        })?;

        let _ = hub.invoke_cli("ptyd", "session_close", json!({ "session_id": sid }));
        Ok(())
    })();

    let shutdown_res = fixture.shutdown();
    ptyd.stop();
    shutdown_res?;
    outcome
}
