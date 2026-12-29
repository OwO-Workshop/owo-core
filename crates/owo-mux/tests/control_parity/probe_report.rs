//! Replay `auth.probe_report` (#301) from the terminal probe, CLI and MCP against a fresh owner
//! holding a credential-less `gh/default` placeholder.
use super::{
    assert_real_fault_rejected, invoke_frontend, Entry, FixtureTempDir, IsolatedHub, Result, LIMIT,
};
use owo_authd::probe::{submit_probe_reports_to_owod, ProbeObservation};
use owo_authd::{
    AuthConfig, AuthDaemon, AuthProvider, AuthService, AuthStore, HelperProbeRunner,
    MemoryKeychainBackend, ProfileStatus, UpsertProfileInput,
};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};

fn synthetic_anthropic_key() -> String {
    let prefix = ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat();
    format!("{prefix}03-ProbeParity0123456789abcdef")
}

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

fn exercise(root: &Path, entry: Option<Entry>, inject_fault_report: bool) -> Result<Value> {
    let hub = IsolatedHub::start_in_dir(root)?;
    let socket = hub.socket().to_path_buf();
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
        let mut observer = hub.connect_client()?;
        // Register a decoupled `ModelApi` (`anthropic`) profile with an in-memory Keychain secret.
        let _ = observer.dispatch_dynamic(
            "auth",
            "login",
            serde_json::from_value(json!({
                "host_id": "local",
                "provider": "anthropic",
                "profile": "work",
                "credential": synthetic_anthropic_key()
            }))?,
            None,
        )?;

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
        let model_api_updated = report(
            entry,
            &socket,
            json!({"provider":"anthropic","profile":"work","status":"expiring"}),
        )?;
        if inject_fault_report {
            // REAL fixture-level extraneous `auth.probe_report` bounce (`fresh` -> `expiring`)
            // through `owod`: ALL final observable profiles (`gh` + `anthropic`) stay IDENTICAL
            // while `owod`'s RPC journal records 8 real `auth.probe_report` calls instead of 6!
            let _ = report(
                entry,
                &socket,
                json!({"provider":"anthropic","profile":"work","status":"fresh"}),
            )?;
            let _ = report(
                entry,
                &socket,
                json!({"provider":"anthropic","profile":"work","status":"expiring"}),
            )?;
        }
        let model_api_rejected = report(
            entry,
            &socket,
            json!({"provider":"anthropic","profile":"ghost","status":"fresh"}),
        )?;
        let rejected = report(
            entry,
            &socket,
            json!({"provider":"claude","profile":"ghost","status":"fresh"}),
        )?;
        let list = observer.dispatch_dynamic(
            "auth",
            "list",
            serde_json::from_value(json!({"host_id":"local"}))?,
            None,
        )?;
        let profiles = list
            .get("profiles")
            .and_then(Value::as_array)
            .ok_or("profiles array")?;
        let gh: Vec<Value> = profiles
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
        let anthropic: Vec<Value> = profiles
            .iter()
            .filter(|p| p["provider"] == "anthropic")
            .map(|p| {
                json!([
                    p["profile"],
                    p["provider_kind"],
                    p["status"],
                    p["is_active"],
                    p["has_credential"]
                ])
            })
            .collect();
        let probe_report_calls = hub.count_service_calls_where(
            "auth",
            "probe_report",
            if inject_fault_report { 8 } else { 6 },
            |_| true,
        )?;
        Ok(json!({
            "accepted_error": accepted,
            "switched_error": switched,
            "single_fail_error": single_fail,
            "model_api_update_error": model_api_updated,
            "model_api_rejected_not_found": model_api_rejected.is_some_and(|e| e.to_lowercase().contains("not found")),
            "rejected_not_found": rejected.is_some_and(|e| e.to_lowercase().contains("not found")),
            "gh": gh,
            "anthropic": anthropic,
            "probe_report_calls": probe_report_calls,
        }))
    })();
    stop.store(true, Ordering::SeqCst);
    auth.join().map_err(|_| "daemon panic")??;
    result
}

fn exercise_auth_probe(root: &Path, entry: Entry, inject_duplicate_probe: bool) -> Result<Value> {
    let hub = IsolatedHub::start_in_dir(root)?;
    let socket = hub.socket().to_path_buf();
    let helper = root.join("probe-helper");
    let calls_file = root.join("probe-calls");
    fs::write(&calls_file, "")?;
    fs::write(
        &helper,
        "#!/bin/sh\nDIR=$(dirname \"$0\")\necho called >> \"$DIR/probe-calls\"\nprintf '[{\"host_id\":\"local\",\"provider\":\"gh\",\"profile\":\"octocat\",\"status\":\"fresh\",\"is_active\":true}]\\n'\n",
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
        let mut observer = hub.connect_client()?;
        // Register two `ModelApi` profiles: one with a Keychain credential (`anthropic/work`,
        // unknown -> fresh) and one without (`openai/empty`, unknown -> needs_login) to prove
        // in-daemon Keychain probing never spawns the external Tier 1 helper.
        let _ = observer.dispatch_dynamic(
            "auth",
            "login",
            serde_json::from_value(json!({
                "host_id": "local",
                "provider": "anthropic",
                "profile": "work",
                "status": "unknown",
                "credential": synthetic_anthropic_key()
            }))?,
            None,
        )?;
        let _ = observer.dispatch_dynamic(
            "auth",
            "profile_upsert",
            serde_json::from_value(json!({
                "host_id": "local",
                "provider": "openai",
                "profile": "empty",
                "account_label": "openai-empty",
                "status": "unknown",
                "set_active": true
            }))?,
            None,
        )?;
        let model_reply = invoke_frontend(
            entry,
            &socket,
            "auth",
            "probe",
            json!({"host_id":"local","provider":"anthropic"}),
        )?
        .ok_or("missing anthropic auth.probe reply")?;
        let missing_cred_reply = invoke_frontend(
            entry,
            &socket,
            "auth",
            "probe",
            json!({"host_id":"local","provider":"openai"}),
        )?
        .ok_or("missing openai auth.probe reply")?;
        let helper_calls_after_model_api = fs::read_to_string(&calls_file)?.lines().count();

        let reply = invoke_frontend(
            entry,
            &socket,
            "auth",
            "probe",
            json!({"host_id":"local","provider":"gh"}),
        )?
        .ok_or("missing auth.probe reply")?;
        if inject_duplicate_probe {
            // REAL fixture-level duplicate `auth.probe` for `gh` through `owod`: final profiles
            // match identically while real helper spawn count increments 1 -> 2.
            let _ = invoke_frontend(
                entry,
                &socket,
                "auth",
                "probe",
                json!({"host_id":"local","provider":"gh"}),
            )?;
        }
        let helper_calls_after_gh = fs::read_to_string(&calls_file)?.lines().count();

        let list = observer.dispatch_dynamic(
            "auth",
            "list",
            serde_json::from_value(json!({"host_id":"local"}))?,
            None,
        )?;
        let profiles = list
            .get("profiles")
            .and_then(Value::as_array)
            .ok_or("profiles array")?;
        let gh: Vec<Value> = profiles
            .iter()
            .filter(|p| p["provider"] == "gh")
            .map(|p| json!([p["profile"], p["status"], p["is_active"]]))
            .collect();
        let anthropic: Vec<Value> = profiles
            .iter()
            .filter(|p| p["provider"] == "anthropic")
            .map(|p| {
                json!([
                    p["profile"],
                    p["provider_kind"],
                    p["status"],
                    p["has_credential"]
                ])
            })
            .collect();
        let openai: Vec<Value> = profiles
            .iter()
            .filter(|p| p["provider"] == "openai")
            .map(|p| {
                json!([
                    p["profile"],
                    p["provider_kind"],
                    p["status"],
                    p["has_credential"]
                ])
            })
            .collect();
        Ok(json!({
            "model_probed_count": model_reply["probed_count"],
            "missing_cred_probed_count": missing_cred_reply["probed_count"],
            "helper_calls_after_model_api": helper_calls_after_model_api,
            "probed_count": reply["probed_count"],
            "helper_calls_after_gh": helper_calls_after_gh,
            "gh": gh,
            "anthropic": anthropic,
            "openai": openai,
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
        "model_api_update_error": null,
        "model_api_rejected_not_found": true,
        "rejected_not_found": true,
        "gh": [
            ["hubot", "needs_login", true, false],
            ["octocat", "fresh", false, false]
        ],
        "anthropic": [
            ["work", "model_api", "expiring", true, true]
        ],
        "probe_report_calls": 6,
    });
    for (entry, label) in [
        (None, "owo-auth-probe"),
        (Some(Entry::Cli), "CLI"),
        (Some(Entry::Mcp), "MCP"),
    ] {
        let root = FixtureTempDir::new(&format!("pr-{label}"))?;
        let trace = exercise(root.path(), entry, false)?;
        println!(
            "{}",
            json!({"action":"auth.probe_report","entry":label,"trace":trace})
        );
        assert_eq!(trace, expected, "{label}");
    }
    let fault_root = FixtureTempDir::new("pr-fault")?;
    let fault = exercise(fault_root.path(), Some(Entry::Mcp), true)?;
    assert_real_fault_rejected(
        &expected,
        &fault,
        &[
            "accepted_error",
            "switched_error",
            "single_fail_error",
            "model_api_update_error",
            "model_api_rejected_not_found",
            "rejected_not_found",
            "gh",
            "anthropic",
        ],
        "auth.probe_report",
    )?;
    println!(
        "{}",
        json!({"action":"auth.probe_report","case":"Tier 1 gh discovery/switch/fail + decoupled ModelApi anthropic update & unknown rejection + legacy claude rejection","duplicate_control":"detected","status":"verified"})
    );

    let expected_probe = json!({
        "model_probed_count": 1,
        "missing_cred_probed_count": 1,
        "helper_calls_after_model_api": 0,
        "probed_count": 1,
        "helper_calls_after_gh": 1,
        "gh": [["octocat", "fresh", true]],
        "anthropic": [["work", "model_api", "fresh", true]],
        "openai": [["empty", "model_api", "needs_login", false]],
    });
    for (entry, label) in [(Entry::Cli, "CLI"), (Entry::Mcp, "MCP")] {
        let root = FixtureTempDir::new(&format!("ap-{label}"))?;
        let trace = exercise_auth_probe(root.path(), entry, false)?;
        println!(
            "{}",
            json!({"action":"auth.probe","entry":label,"trace":trace})
        );
        assert_eq!(trace, expected_probe, "{label}");
    }
    let probe_fault_root = FixtureTempDir::new("ap-fault")?;
    let probe_fault = exercise_auth_probe(probe_fault_root.path(), Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &expected_probe,
        &probe_fault,
        &["gh", "anthropic", "openai", "helper_calls_after_model_api"],
        "auth.probe",
    )?;
    println!(
        "{}",
        json!({"action":"auth.probe","case":"Decoupled ModelApi in-daemon Keychain probe (fresh + needs_login, 0 helper calls) + Tier 1 gh helper probe via CLI and MCP","duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}
