//! Tier 5 parity replay for `auth.resolve_ref` (#478) plus `auth.login`, `auth.list`, and
//! `auth.switch` across `owo` CLI and `owo mcp` on an isolated `owod` hub + `owo-authd`
//! backed by `MemoryKeychainBackend`. Verifies identical metadata-only traces, unchanged
//! `StateTable` state via an independent `RpcClient` observer, rejected `auth.resolve_ref`
//! parity, real fixture-level fault rejection, and zero raw credential bytes in CLI/MCP replies,
//! `StateTable`, `authd.db`, and `owo-log.db`.
use super::{
    assert_real_fault_rejected, invoke_frontend, Entry, FixtureTempDir, IsolatedHub, Result, LIMIT,
};
use owo_authd::{AuthConfig, AuthDaemon, AuthService, AuthStore, MemoryKeychainBackend};
use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};

fn synthetic_anthropic_api_key(tag: &str) -> String {
    let prefix = ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat();
    format!("{prefix}03-Parity{tag}0123456789abcdef")
}

fn synthetic_anthropic_oauth_token() -> String {
    let prefix = ["s", "k", "-", "a", "n", "t", "-", "o", "a", "t"].concat();
    format!("{prefix}01-ConsumerOAuthParity0123456789")
}

fn read_host_state(hub: &IsolatedHub) -> Result<Value> {
    let res = hub.state_get("auth", "host.local")?;
    Ok(res["entries"].get(0).cloned().unwrap_or(Value::Null))
}

fn exercise(root: &Path, entry: Entry, inject_fault_switch: bool) -> Result<Value> {
    let hub_dir = root.join("hub");
    fs::create_dir_all(&hub_dir)?;
    let hub = IsolatedHub::start_in_dir(&hub_dir)?;
    let socket = hub.socket().to_path_buf();

    let db_path = root.join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let owner = AuthService::new(
        store,
        MemoryKeychainBackend::new(),
        AuthConfig {
            switch_confirm: false,
            ..AuthConfig::default()
        },
    );
    let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    let auth = thread::spawn(move || daemon.run_until(&signal));

    let work_secret = synthetic_anthropic_api_key("Work");
    let backup_secret = synthetic_anthropic_api_key("Backup");
    let oauth_secret = synthetic_anthropic_oauth_token();

    let result = (|| -> Result<Value> {
        // 1. Fail-closed sk-ant-oat* rejection via auth.login for anthropic.
        let oauth_reply = invoke_frontend(
            entry,
            &socket,
            "auth",
            "login",
            json!({
                "host_id": "local",
                "provider": "anthropic",
                "profile": "consumer",
                "credential": oauth_secret,
            }),
        )?;
        let oauth_err = oauth_reply
            .as_ref()
            .and_then(Value::as_str)
            .ok_or("expected error string for sk-ant-oat* login")?;
        assert!(!oauth_err.contains(&oauth_secret), "raw oauth token leaked");
        let oauth_has_three_part_fix = oauth_err.contains("sk-ant-api*")
            && oauth_err.contains("bedrock")
            && oauth_err.contains("vertex");

        // 2. Login two anthropic ModelApi profiles and one bedrock CloudAuth profile with metadata.
        let login_work = invoke_frontend(
            entry,
            &socket,
            "auth",
            "login",
            json!({
                "host_id": "local",
                "provider": "anthropic",
                "profile": "work",
                "credential": work_secret,
            }),
        )?
        .ok_or("missing anthropic work login reply")?;
        let login_backup = invoke_frontend(
            entry,
            &socket,
            "auth",
            "login",
            json!({
                "host_id": "local",
                "provider": "anthropic",
                "profile": "backup",
                "set_active": false,
                "credential": backup_secret,
            }),
        )?
        .ok_or("missing anthropic backup login reply")?;
        let login_bedrock = invoke_frontend(
            entry,
            &socket,
            "auth",
            "login",
            json!({
                "host_id": "local",
                "provider": "bedrock",
                "profile": "prod",
                "metadata": {
                    "AWS_PROFILE": "prod-sso",
                    "AWS_REGION": "us-east-1"
                }
            }),
        )?
        .ok_or("missing bedrock login reply")?;

        // 3. Read retained StateTable via independent observer BEFORE read-only auth.resolve_ref.
        let state_before_ref = read_host_state(&hub)?;
        let ref_before = invoke_frontend(
            entry,
            &socket,
            "auth",
            "resolve_ref",
            json!({"host_id": "local", "provider": "anthropic"}),
        )?
        .ok_or("missing resolve_ref before switch")?;
        let ref_bedrock = invoke_frontend(
            entry,
            &socket,
            "auth",
            "resolve_ref",
            json!({"host_id": "local", "provider": "bedrock"}),
        )?
        .ok_or("missing bedrock resolve_ref")?;

        // 4. Rejected auth.resolve_ref inputs (wildcard host_id = 'all' and missing profile)
        // must fail closed identically across CLI and MCP with zero StateTable mutation.
        let rejected_wildcard = invoke_frontend(
            entry,
            &socket,
            "auth",
            "resolve_ref",
            json!({"host_id": "all", "provider": "anthropic"}),
        )?;
        let wildcard_rejected = rejected_wildcard
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(|e| e.to_lowercase().contains("all"));
        let rejected_missing = invoke_frontend(
            entry,
            &socket,
            "auth",
            "resolve_ref",
            json!({"host_id": "local", "provider": "anthropic", "profile": "ghost"}),
        )?;
        let missing_rejected = rejected_missing
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(|e| e.to_lowercase().contains("not found"));

        let state_after_ref = read_host_state(&hub)?;
        assert_eq!(
            state_before_ref, state_after_ref,
            "read-only auth.resolve_ref mutated StateTable"
        );

        // 5. auth.switch anthropic -> backup and re-query auth.list + auth.resolve_ref.
        let switched = invoke_frontend(
            entry,
            &socket,
            "auth",
            "switch",
            json!({
                "host_id": "local",
                "provider": "anthropic",
                "profile": "backup"
            }),
        )?
        .ok_or("missing auth.switch reply")?;
        if inject_fault_switch {
            // REAL fixture-level extraneous `auth.switch` bounce (`work` -> `backup`) through
            // `owod`: ALL final observable fields (`ref_after`, `profiles`, etc.) stay IDENTICAL
            // while `owod`'s RPC journal records 3 real `auth.switch` calls instead of 1!
            let _ = invoke_frontend(
                entry,
                &socket,
                "auth",
                "switch",
                json!({
                    "host_id": "local",
                    "provider": "anthropic",
                    "profile": "work"
                }),
            )?;
            let _ = invoke_frontend(
                entry,
                &socket,
                "auth",
                "switch",
                json!({
                    "host_id": "local",
                    "provider": "anthropic",
                    "profile": "backup"
                }),
            )?;
        }
        let state_before_ref2 = read_host_state(&hub)?;
        let ref_after = invoke_frontend(
            entry,
            &socket,
            "auth",
            "resolve_ref",
            json!({"host_id": "local", "provider": "anthropic"}),
        )?
        .ok_or("missing resolve_ref after switch")?;
        let state_after_ref2 = read_host_state(&hub)?;
        assert_eq!(
            state_before_ref2, state_after_ref2,
            "read-only auth.resolve_ref mutated StateTable after switch"
        );
        let listed = invoke_frontend(
            entry,
            &socket,
            "auth",
            "list",
            json!({"host_id": "local"}),
        )?
        .ok_or("missing auth.list reply")?;

        // Zero raw secret bytes in any wire reply or retained StateTable entry!
        for wire in [
            &login_work,
            &login_backup,
            &login_bedrock,
            &ref_before,
            &ref_bedrock,
            &switched,
            &ref_after,
            &listed,
            &state_after_ref,
            &state_after_ref2,
        ] {
            let s = serde_json::to_string(wire)?;
            for secret in [&work_secret, &backup_secret, &oauth_secret] {
                assert!(!s.contains(secret), "secret leaked in wire/state response");
            }
        }

        let profiles_summary: Vec<Value> = listed["profiles"]
            .as_array()
            .ok_or("profiles array")?
            .iter()
            .map(|p| {
                json!([
                    p["provider"],
                    p["provider_kind"],
                    p["profile"],
                    p["status"],
                    p["is_active"],
                    p["has_credential"],
                ])
            })
            .collect();

        let switch_calls = hub.count_service_calls_where(
            "auth",
            "switch",
            if inject_fault_switch { 3 } else { 1 },
            |_| true,
        )?;

        Ok(json!({
            "oauth_rejected_with_fix": oauth_has_three_part_fix,
            "wildcard_rejected": wildcard_rejected,
            "missing_rejected": missing_rejected,
            "readonly_state_unchanged": state_before_ref == state_after_ref && state_before_ref2 == state_after_ref2,
            "ref_before": ref_before,
            "ref_after": ref_after,
            "ref_bedrock": ref_bedrock,
            "switch_applied": switched["applied"],
            "profiles": profiles_summary,
            "switch_calls": switch_calls,
        }))
    })();

    stop.store(true, Ordering::SeqCst);
    auth.join().map_err(|_| "daemon panic")??;

    // Scan persisted authd.db and hub SQLite/log files on disk for zero raw secret bytes.
    for path in [db_path, hub_dir.join("owo-log.db"), hub_dir.join("owo.db")] {
        if path.exists() {
            let bytes = fs::read(&path)?;
            for secret in [&work_secret, &backup_secret, &oauth_secret] {
                assert!(
                    !bytes
                        .windows(secret.len())
                        .any(|w| w == secret.as_bytes()),
                    "raw credential leaked into {}",
                    path.display()
                );
            }
        }
    }

    result
}

pub(super) fn replay() -> Result {
    let expected = json!({
        "oauth_rejected_with_fix": true,
        "wildcard_rejected": true,
        "missing_rejected": true,
        "readonly_state_unchanged": true,
        "ref_before": {
            "host_id": "local",
            "provider": "anthropic",
            "profile": "work",
            "provider_kind": "model_api",
            "env_var": "ANTHROPIC_API_KEY",
            "keychain_ref": "keychain://dev.owo.authd.local.anthropic/work",
            "non_secret_env": {},
        },
        "ref_after": {
            "host_id": "local",
            "provider": "anthropic",
            "profile": "backup",
            "provider_kind": "model_api",
            "env_var": "ANTHROPIC_API_KEY",
            "keychain_ref": "keychain://dev.owo.authd.local.anthropic/backup",
            "non_secret_env": {},
        },
        "ref_bedrock": {
            "host_id": "local",
            "provider": "bedrock",
            "profile": "prod",
            "provider_kind": "cloud_auth",
            "env_var": "AWS_PROFILE",
            "non_secret_env": {
                "AWS_PROFILE": "prod-sso",
                "AWS_REGION": "us-east-1",
            },
        },
        "switch_applied": true,
        "profiles": [
            ["anthropic", "model_api", "backup", "fresh", true, true],
            ["anthropic", "model_api", "work", "fresh", false, true],
            ["bedrock", "cloud_auth", "prod", "fresh", true, false],
        ],
        "switch_calls": 1,
    });

    for (entry, label) in [(Entry::Cli, "CLI"), (Entry::Mcp, "MCP")] {
        let root = FixtureTempDir::new(&format!("rr-{label}"))?;
        let trace = exercise(root.path(), entry, false)?;
        println!(
            "{}",
            json!({"action":"auth.resolve_ref","entry":label,"trace":trace})
        );
        assert_eq!(trace, expected, "{label}");
    }
    let fault_root = FixtureTempDir::new("rr-fault")?;
    let fault = exercise(fault_root.path(), Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &expected,
        &fault,
        &[
            "oauth_rejected_with_fix",
            "wildcard_rejected",
            "missing_rejected",
            "readonly_state_unchanged",
            "ref_before",
            "ref_after",
            "ref_bedrock",
            "switch_applied",
            "profiles",
        ],
        "auth.resolve_ref",
    )?;
    println!(
        "{}",
        json!({"action":"auth.resolve_ref","case":"Decoupled ModelApi + CloudAuth login/list/switch/resolve_ref + sk-ant-oat* & invalid-resolve_ref rejection + unchanged StateTable via CLI and MCP","duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}
