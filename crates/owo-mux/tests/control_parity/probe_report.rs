//! Replay `auth.probe_report` (#301) from the terminal probe, CLI and MCP against a fresh owner
//! holding a credential-less `gh/default` placeholder.
use super::{invoke_frontend, Entry, Result, RpcClient, LIMIT};
use owo_authd::probe::{submit_probe_reports_to_owod, ProbeObservation};
use owo_authd::{
    AuthConfig, AuthDaemon, AuthProvider, AuthService, AuthStore, HelperProbeRunner,
    MemoryKeychainBackend, ProfileStatus, UpsertProfileInput,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};

/// `None` is the terminal entry: `owo-auth-probe` submitting through `submit_probe_reports_to_owod`.
fn report(entry: Option<Entry>, socket: &Path, args: Value) -> Result<Option<String>> {
    let Some(entry) = entry else {
        let obs: ProbeObservation = serde_json::from_value(args)?;
        let outcome = submit_probe_reports_to_owod(socket, LIMIT, "local", &[obs])?;
        return Ok(outcome.failures.first().cloned());
    };
    let mut args = args;
    args["host_id"] = json!("local");
    match invoke_frontend(entry, socket, "auth", "probe_report", args)? {
        Some(Value::String(err)) => Ok(Some(err)),
        Some(_) => Ok(None),
        None => Err("no response".into()),
    }
}

fn exercise(root: &Path, entry: Option<Entry>) -> Result<Value> {
    let socket = root.join("owod.sock");
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let (store, _) = AuthStore::open(&root.join("auth.db"))?;
    let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    owner.upsert_profile(&UpsertProfileInput {
        host_id: "local".into(),
        provider: AuthProvider::Gh,
        profile: "default".into(),
        account_label: "gh-default".into(),
        status: ProfileStatus::NeedsLogin,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: true,
    })?;
    let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    let auth = thread::spawn(move || daemon.run_until(&signal));
    let result = (|| -> Result<Value> {
        let accepted = report(
            entry,
            &socket,
            json!({"provider":"gh","profile":"octocat","status":"fresh","is_active":true}),
        )?;
        let switched = report(
            entry,
            &socket,
            json!({"provider":"gh","profile":"hubot","status":"fresh","is_active":true}),
        )?;
        let single_fail = report(
            entry,
            &socket,
            json!({"provider":"gh","profile":"hubot","status":"needs_login","is_active":true}),
        )?;
        let rejected = report(
            entry,
            &socket,
            json!({"provider":"claude","profile":"ghost","status":"fresh"}),
        )?;
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        let list = observer.dispatch_dynamic(
            "auth",
            "list",
            serde_json::from_value(json!({"host_id":"local"}))?,
            None,
        )?;
        let gh: Vec<Value> = list
            .get("profiles")
            .and_then(Value::as_array)
            .ok_or("profiles array")?
            .iter()
            .filter(|p| p["provider"] == "gh")
            .map(|p| {
                json!([
                    p["profile"],
                    p["status"],
                    p["is_active"],
                    p["has_credential"]
                ])
            })
            .collect();
        Ok(json!({
            "accepted_error": accepted,
            "switched_error": switched,
            "single_fail_error": single_fail,
            "rejected_not_found": rejected.is_some_and(|e| e.to_lowercase().contains("not found")),
            "gh": gh,
        }))
    })();
    stop.store(true, Ordering::SeqCst);
    auth.join().map_err(|_| "daemon panic")??;
    result
}

fn exercise_auth_probe(root: &Path, entry: Entry) -> Result<Value> {
    let socket = root.join("owod.sock");
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let helper = root.join("probe-helper");
    fs::write(
        &helper,
        "#!/bin/sh\nprintf '[{\"host_id\":\"local\",\"provider\":\"gh\",\"profile\":\"octocat\",\"status\":\"fresh\",\"is_active\":true}]\n'\n",
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;

    let (store, _) = AuthStore::open(&root.join("auth.db"))?;
    let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    owner.upsert_profile(&UpsertProfileInput {
        host_id: "local".into(),
        provider: AuthProvider::Gh,
        profile: "default".into(),
        account_label: "gh-default".into(),
        status: ProfileStatus::NeedsLogin,
        expires_at_unix_ms: None,
        config_dir: None,
        keychain_ref: None,
        metadata: None,
        set_active: true,
    })?;
    owner.set_probe_runner(Box::new(HelperProbeRunner::with_helper(helper, LIMIT)));
    let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    let auth = thread::spawn(move || daemon.run_until(&signal));
    let result = (|| -> Result<Value> {
        let reply = invoke_frontend(
            entry,
            &socket,
            "auth",
            "probe",
            json!({"host_id":"local","provider":"gh"}),
        )?
        .ok_or("missing auth.probe reply")?;
        let mut observer = RpcClient::connect(&socket, LIMIT)?;
        let list = observer.dispatch_dynamic(
            "auth",
            "list",
            serde_json::from_value(json!({"host_id":"local"}))?,
            None,
        )?;
        let gh: Vec<Value> = list
            .get("profiles")
            .and_then(Value::as_array)
            .ok_or("profiles array")?
            .iter()
            .filter(|p| p["provider"] == "gh")
            .map(|p| json!([p["profile"], p["status"], p["is_active"]]))
            .collect();
        Ok(json!({
            "probed_count": reply["probed_count"],
            "gh": gh,
        }))
    })();
    stop.store(true, Ordering::SeqCst);
    auth.join().map_err(|_| "daemon panic")??;
    result
}

pub(super) fn replay() -> Result {
    let expected = json!({
        "accepted_error": null,
        "switched_error": null,
        "single_fail_error": null,
        "rejected_not_found": true,
        "gh": [
            ["hubot", "needs_login", true, false],
            ["octocat", "fresh", false, false]
        ],
    });
    for (entry, label) in [
        (None, "owo-auth-probe"),
        (Some(Entry::Cli), "CLI"),
        (Some(Entry::Mcp), "MCP"),
    ] {
        let root = std::env::temp_dir().join(format!("pr-{}-{label}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise(&root, entry);
        fs::remove_dir_all(&root)?;
        let trace = result?;
        println!(
            "{}",
            json!({"action":"auth.probe_report","entry":label,"trace":trace})
        );
        assert_eq!(trace, expected, "{label}");
        let mut divergent = trace;
        divergent["gh"][0][2] = json!(false);
        assert_ne!(divergent, expected);
    }
    println!(
        "{}",
        json!({"action":"auth.probe_report","case":"Tier 1 discovery, outside active switch, and isolated per-account failure; Tier 2 unknown profile rejected","status":"verified"})
    );

    let expected_probe = json!({
        "probed_count": 1,
        "gh": [["octocat", "fresh", true]],
    });
    for (entry, label) in [(Entry::Cli, "CLI"), (Entry::Mcp, "MCP")] {
        let root = std::env::temp_dir().join(format!("ap-{}-{label}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise_auth_probe(&root, entry);
        fs::remove_dir_all(&root)?;
        let trace = result?;
        println!(
            "{}",
            json!({"action":"auth.probe","entry":label,"trace":trace})
        );
        assert_eq!(trace, expected_probe, "{label}");
        let mut divergent = trace;
        divergent["gh"][0][1] = json!("needs_login");
        assert_ne!(divergent, expected_probe);
    }
    println!(
        "{}",
        json!({"action":"auth.probe","case":"Tier 1 helper probe replaces placeholder and reports fresh CLI state via CLI and MCP","status":"verified"})
    );
    Ok(())
}
