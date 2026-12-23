//! Tier 5 parity replay for `auth.resolve_ref` (#478) plus `auth.login`, `auth.list`, and
//! `auth.switch` across `owo` CLI and `owo mcp` on an isolated `owod` hub + `owo-authd`
//! backed by `MemoryKeychainBackend`. Verifies identical metadata-only traces and zero raw
//! credential bytes in CLI/MCP replies, `authd.db`, and `owo-log.db`.
use super::{invoke_frontend, Entry, Result, LIMIT};
use owo_authd::{AuthConfig, AuthDaemon, AuthService, AuthStore, MemoryKeychainBackend};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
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

fn exercise(root: &Path, entry: Entry) -> Result<Value> {
    let socket = root.join("owod.sock");
    let hub_dir = root.join("hub");
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;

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

        // 3. auth.resolve_ref before switch resolves active anthropic profile ('work') + bedrock metadata.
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

        // 4. auth.switch anthropic -> backup and re-query auth.list + auth.resolve_ref.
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
        let ref_after = invoke_frontend(
            entry,
            &socket,
            "auth",
            "resolve_ref",
            json!({"host_id": "local", "provider": "anthropic"}),
        )?
        .ok_or("missing resolve_ref after switch")?;
        let listed = invoke_frontend(
            entry,
            &socket,
            "auth",
            "list",
            json!({"host_id": "local"}),
        )?
        .ok_or("missing auth.list reply")?;

        // Zero raw secret bytes in any wire reply!
        for wire in [
            &login_work,
            &login_backup,
            &login_bedrock,
            &ref_before,
            &ref_bedrock,
            &switched,
            &ref_after,
            &listed,
        ] {
            let s = serde_json::to_string(wire)?;
            for secret in [&work_secret, &backup_secret, &oauth_secret] {
                assert!(!s.contains(secret), "secret leaked in wire response");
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

        Ok(json!({
            "oauth_rejected_with_fix": oauth_has_three_part_fix,
            "ref_before": ref_before,
            "ref_after": ref_after,
            "ref_bedrock": ref_bedrock,
            "switch_applied": switched["applied"],
            "profiles": profiles_summary,
        }))
    })();

    stop.store(true, Ordering::SeqCst);
    auth.join().map_err(|_| "daemon panic")??;

    // Scan persisted authd.db and hub SQLite/log files on disk for zero raw secret bytes.
    for path in [
        db_path,
        hub_dir.join("owo-log.db"),
        hub_dir.join("owo.db"),
    ] {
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
    });

    for (entry, label) in [(Entry::Cli, "CLI"), (Entry::Mcp, "MCP")] {
        let root = std::env::temp_dir().join(format!("rr-{}-{label}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise(&root, entry);
        let _ = fs::remove_dir_all(&root);
        let trace = result?;
        println!(
            "{}",
            json!({"action":"auth.resolve_ref","entry":label,"trace":trace})
        );
        assert_eq!(trace, expected, "{label}");
        let mut divergent = trace;
        divergent["ref_after"]["profile"] = json!("work");
        assert_ne!(divergent, expected);
    }
    println!(
        "{}",
        json!({"action":"auth.resolve_ref","case":"Decoupled ModelApi + CloudAuth login/list/switch/resolve_ref + sk-ant-oat* rejection via CLI and MCP with zero secret leakage","status":"verified"})
    );
    Ok(())
}
