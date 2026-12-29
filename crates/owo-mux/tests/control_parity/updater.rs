//! The human terminal and the hourly LaunchAgent both run the dynamic CLI.
use super::{
    assert_real_fault_rejected, invoke_frontend, until, Entry, FixtureTempDir, IsolatedHub, Result,
};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, thread};

fn exercise(entry: Entry, verb: &str, root: &Path, inject_duplicate_leaf: bool) -> Result<Value> {
    let hub = IsolatedHub::start_in_dir(root)?;
    let socket = hub.socket().to_path_buf();
    let worker = root.join("worker");
    let starts = root.join("starts");
    fs::write(
        &worker,
        r#"#!/bin/sh
cd "$(dirname "$0")" || exit 3
[ "$OWO_UPDATE_MANAGED" = 1 ] || exit 4
echo start >>starts
n=0
while [ ! -f finish ]; do
   n=$((n+1))
   [ "$n" -lt 500 ] || exit 5
   sleep 0.01
done
echo retry >&2
exit 7
"#,
    )?;
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700))?;
    let mut owner = owo_updater::Updater::new(worker);
    let path = socket.clone();
    let service = thread::spawn(move || owner.serve(&path).map_err(|e| e.to_string()));
    let state = || -> Result<Value> {
        let reply = hub.state_get("updater", "status")?;
        Ok(reply["entries"]
            .get(0)
            .map(|entry| entry["payload"].clone())
            .unwrap_or_default())
    };
    until(|| Ok(!state()?.is_null()))?;
    let call = |action| -> Result<Value> {
        invoke_frontend(entry, &socket, "updater", action, json!({}))?
            .ok_or_else(|| "no response".into())
    };
    let initial = state()?;
    assert_eq!(initial["cutting-edge"], false);
    let before = initial["config_rev"].as_u64().ok_or("no revision")?;
    if verb == "disable" || verb == "check" {
        assert!(call("check")?.is_string());
        assert_eq!(state()?, initial);
        assert_eq!(call("enable")?["cutting-edge"], true);
    }
    let snapshot = state()?;
    for malformed in [
        json!({"url":"example"}),
        json!({"branch":3}),
        json!({"force":true}),
    ] {
        let response = invoke_frontend(entry, &socket, "updater", verb, malformed)?
            .ok_or("missing rejection")?;
        assert!(response.is_string(), "{response}");
        assert_eq!(state()?, snapshot);
    }
    let result: Value = call(verb)?;
    assert_eq!(result, state()?);
    let changes = match verb {
        "disable" => 2,
        "status" => 0,
        _ => 1,
    };
    assert_eq!(result["config_rev"], before + changes);
    if verb == "check" {
        assert_eq!(result["running"], true);
        assert!(call("check")?.is_string());
        fs::write(root.join("finish"), "")?;
        until(|| Ok(state()?["running"] == false))?;
        assert_eq!(state()?["last"]["success"], false);
        assert_eq!(state()?["last"]["output"], "retry");
        assert_eq!(fs::read_to_string(&starts)?, "start\n");
    } else {
        assert_eq!(call(verb)?, result);
        assert!(!starts.try_exists()?);
    }
    if inject_duplicate_leaf {
        // REAL fixture-level config bounce through `owod`: final enabled/running/worker_starts
        // state matches identically while `revision` advances by +2.
        let current_enabled = state()?["cutting-edge"].as_bool().unwrap_or(false);
        let bounce = if current_enabled { "disable" } else { "enable" };
        let restore = if current_enabled { "enable" } else { "disable" };
        let _ = call(bounce)?;
        let _ = call(restore)?;
        until(|| Ok(state()?["cutting-edge"] == json!(current_enabled)))?;
    }
    let final_state = state()?;
    drop(hub);
    let _disconnected = service.join().map_err(|_| "updater thread failed")?;
    Ok(json!({
        "enabled": final_state["cutting-edge"],
        "running": final_state["running"],
        "revision": final_state["config_rev"],
        "config_changes_including_setup": changes,
        "worker_starts": u8::from(starts.try_exists()?)
    }))
}

fn replay(verb: &str) -> Result {
    let run = |entry, fault| -> Result<Value> {
        let root = FixtureTempDir::new(&format!("up-{verb}-{entry:?}"))?;
        exercise(entry, verb, root.path(), fault)
    };
    let cli = run(Entry::Cli, false)?;
    let mcp = run(Entry::Mcp, false)?;
    assert_eq!(cli, mcp);
    let fault = run(Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &cli,
        &fault,
        &["enabled", "running", "worker_starts"],
        &format!("updater.{verb}"),
    )?;
    println!(
        "{}",
        json!({"action":format!("updater.{verb}"),"status":"verified","duplicate_control":"detected","cli":cli,"mcp":mcp})
    );
    Ok(())
}

pub fn check() -> Result {
    replay("check")
}
pub fn enable() -> Result {
    replay("enable")
}
pub fn disable() -> Result {
    replay("disable")
}
pub fn status() -> Result {
    replay("status")
}
