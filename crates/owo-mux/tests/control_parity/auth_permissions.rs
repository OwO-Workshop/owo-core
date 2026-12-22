//! Tier 5 Control parity for `auth.perm_list`, `auth.perm_report`, `auth.perm_audit`,
//! and `auth.perm_guide` across `owod`, `owo auth ...` CLI, and `owo mcp` (`owo_auth_perm_*`).
use super::{invoke_frontend, until, Entry, Result, RpcClient, LIMIT};
use owo_authd::{
    evaluate_dr_stability, AuthConfig, AuthDaemon, AuthError, AuthService, AuthStore,
    BundleAuditEntry, BundleAuditor, BundleSigningInspection, MacOsSecurityAuditor,
    MemoryKeychainBackend, PermReportEntry, TccStatus, STATE_KEY_PERMISSIONS_LOCAL,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

struct CountingFixtureAuditor {
    calls: Arc<AtomicUsize>,
    team_bundle_path: String,
    fallback: MacOsSecurityAuditor,
}

impl BundleAuditor for CountingFixtureAuditor {
    fn audit_bundle(
        &self,
        bundle_path: &Path,
        expected_team_id: Option<&str>,
    ) -> std::result::Result<BundleAuditEntry, AuthError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        if bundle_path.to_string_lossy() == self.team_bundle_path {
            let inspection = BundleSigningInspection {
                bundle_id: "dev.owo.speak".to_owned(),
                signature_valid: true,
                validity_status: 0,
                is_adhoc: false,
                signing_identifier: Some("dev.owo.speak".to_owned()),
                team_identifier: Some("AB12CD34EF".to_owned()),
                cdhash_bytes: Some(vec![0x11, 0x22, 0x33, 0x44]),
                designated_requirement: Some(
                    "identifier \"dev.owo.speak\" and anchor apple generic and certificate leaf[subject.OU] = \"AB12CD34EF\""
                        .to_owned(),
                ),
                designated_requirement_bytes: Some(b"team-dr-speak".to_vec()),
            };
            return Ok(evaluate_dr_stability(
                bundle_path,
                &inspection,
                expected_team_id,
            ));
        }
        self.fallback.audit_bundle(bundle_path, expected_team_id)
    }
}

fn create_adhoc_signed_test_bundle(root: &Path, name: &str, bundle_id: &str) -> Result<String> {
    let app_dir = root.join(name);
    let macos_dir = app_dir.join("Contents").join("MacOS");
    fs::create_dir_all(&macos_dir)?;
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>{bundle_id}</string>
  <key>CFBundleExecutable</key><string>stub</string>
  <key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
"#
    );
    fs::write(app_dir.join("Contents").join("Info.plist"), plist)?;
    let bin = macos_dir.join("stub");
    fs::copy("/usr/bin/true", &bin)?;
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;
    let status = Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-", "--identifier", bundle_id, "--"])
        .arg(&app_dir)
        .status()?;
    if !status.success() {
        return Err(format!("codesign ad-hoc fixture failed: {status}").into());
    }
    Ok(app_dir.to_string_lossy().into_owned())
}

fn normalize_timestamps(val: &mut Value) {
    match val {
        Value::Object(map) => {
            if let Some(ts) = map.get_mut("updated_at_unix_ms") {
                if ts.as_u64().is_some_and(|v| v > 0) {
                    *ts = json!(0);
                }
            }
            for child in map.values_mut() {
                normalize_timestamps(child);
            }
        }
        Value::Array(arr) => {
            for child in arr.iter_mut() {
                normalize_timestamps(child);
            }
        }
        _ => {}
    }
}

fn read_permissions_state(observer: &mut RpcClient<std::os::unix::net::UnixStream>) -> Result<Value> {
    let params = serde_json::from_value(json!({
        "service_id": "auth",
        "key": STATE_KEY_PERMISSIONS_LOCAL
    }))?;
    let res = observer.call_raw("state.get", params)?;
    Ok(Value::Object(res)["entries"]
        .get(0)
        .cloned()
        .unwrap_or(Value::Null))
}

fn invoke_perm(
    entry: Option<Entry>,
    socket: &Path,
    verb: &str,
    input: Value,
) -> Result<Value> {
    match entry {
        Some(e) => invoke_frontend(e, socket, "auth", verb, input)?
            .ok_or_else(|| format!("missing auth.{verb} reply").into()),
        None => {
            let mut client = RpcClient::connect(socket, LIMIT)?;
            let args = serde_json::from_value(input)?;
            Ok(match client.dispatch_dynamic("auth", verb, args, None) {
                Ok(map) => Value::Object(map),
                Err(err) => Value::String(err.format_three_part()),
            })
        }
    }
}

fn assert_invalid_rejection(val: &Value) -> Result {
    let msg = val.as_str().ok_or("expected error string on invalid input")?;
    if !(msg.contains("INVALID_PARAMS") || msg.contains("invalid") || msg.contains("unknown")) {
        return Err(format!("expected INVALID_PARAMS rejection, got {msg}").into());
    }
    Ok(())
}

pub(super) fn perm_list() -> Result {
    let run = |entry: Option<Entry>, label: &str| -> Result<Value> {
        let root = std::env::temp_dir().join(format!("ap-list-{}-{label}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = (|| -> Result<Value> {
            let socket = root.join("owod.sock");
            let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;
            let (mut store, _) = AuthStore::open(&root.join("authd.db"))?;
            store.upsert_host_permissions_batch(
                "local",
                "dev.owo.speak",
                &[
                    PermReportEntry {
                        permission: "microphone".into(),
                        status: TccStatus::Granted,
                    },
                    PermReportEntry {
                        permission: "accessibility".into(),
                        status: TccStatus::Denied,
                    },
                ],
            )?;
            let owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
            let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
            let stop = Arc::new(AtomicBool::new(false));
            let signal = stop.clone();
            let worker = thread::spawn(move || daemon.run_until(&signal));
            let trace = (|| -> Result<Value> {
                let mut observer = RpcClient::connect(&socket, LIMIT)?;
                until(|| Ok(!read_permissions_state(&mut observer)?.is_null()))?;
                let before_state = read_permissions_state(&mut observer)?;

                let bad = invoke_perm(entry, &socket, "perm_list", json!({"bundle_id": "bad"}))?;
                assert_invalid_rejection(&bad)?;

                let mut all = invoke_perm(entry, &socket, "perm_list", json!({"host_id": "local"}))?;
                let mut filtered = invoke_perm(
                    entry,
                    &socket,
                    "perm_list",
                    json!({"host_id": "local", "bundle_id": "dev.owo.speak"}),
                )?;
                let after_state = read_permissions_state(&mut observer)?;
                assert_eq!(before_state, after_state, "perm_list must be read-only");
                assert_eq!(after_state["summary_state"], "alert");
                assert!(serde_json::to_vec(&after_state["payload"])?.len() <= 4_096);

                normalize_timestamps(&mut all);
                normalize_timestamps(&mut filtered);
                Ok(json!({
                    "all": all,
                    "filtered": filtered,
                    "summary_state": after_state["summary_state"],
                    "invalid_rejected": true,
                }))
            })();
            stop.store(true, Ordering::Release);
            worker.join().map_err(|_| "authd thread panicked")??;
            trace
        })();
        fs::remove_dir_all(&root)?;
        res
    };

    let direct = run(None, "owod")?;
    let cli = run(Some(Entry::Cli), "CLI")?;
    let mcp = run(Some(Entry::Mcp), "MCP")?;
    assert_eq!(direct, cli);
    assert_eq!(cli, mcp);
    assert_eq!(cli["all"]["missing_count"], 1);
    assert_eq!(cli["all"]["items"].as_array().map(Vec::len), Some(2));
    let mut divergent = mcp.clone();
    divergent["all"]["missing_count"] = json!(0);
    assert_ne!(cli, divergent);
    println!(
        "{}",
        json!({
            "action": "auth.perm_list",
            "case": "Read-only list + bundle filter matches across owod, CLI, and MCP with zero mutation",
            "status": "verified",
            "duplicate_control": "detected"
        })
    );
    Ok(())
}

pub(super) fn perm_report() -> Result {
    let run = |entry: Option<Entry>, label: &str| -> Result<Value> {
        let root = std::env::temp_dir().join(format!("ap-report-{}-{label}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = (|| -> Result<Value> {
            let socket = root.join("owod.sock");
            let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;
            let (store, _) = AuthStore::open(&root.join("authd.db"))?;
            let owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
            let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
            let stop = Arc::new(AtomicBool::new(false));
            let signal = stop.clone();
            let worker = thread::spawn(move || daemon.run_until(&signal));
            let trace = (|| -> Result<Value> {
                let mut observer = RpcClient::connect(&socket, LIMIT)?;
                until(|| Ok(read_permissions_state(&mut observer)?["summary_state"] == "idle"))?;
                let initial_state = read_permissions_state(&mut observer)?;

                for bad_args in [
                    json!({"bundle_id": "dev.owo.mux", "permission": "code_signing", "status": "granted"}),
                    json!({"bundle_id": "dev.owo.mux", "permission": "bogus", "status": "granted"}),
                    json!({"bundle_id": "dev.owo.mux", "permission": "microphone", "status": "granted", "extra": 1}),
                ] {
                    let rej = invoke_perm(entry, &socket, "perm_report", bad_args)?;
                    assert_invalid_rejection(&rej)?;
                }
                assert_eq!(read_permissions_state(&mut observer)?, initial_state);

                let mut denied = invoke_perm(
                    entry,
                    &socket,
                    "perm_report",
                    json!({"host_id": "local", "bundle_id": "dev.owo.speak", "permission": "microphone", "status": "denied"}),
                )?;
                until(|| Ok(read_permissions_state(&mut observer)?["summary_state"] == "alert"))?;
                let mut alert_state = read_permissions_state(&mut observer)?;

                let mut granted = invoke_perm(
                    entry,
                    &socket,
                    "perm_report",
                    json!({
                        "host_id": "local",
                        "bundle_id": "dev.owo.speak",
                        "permissions": [
                            {"permission": "microphone", "status": "granted"},
                            {"permission": "speech_recognition", "status": "granted"}
                        ]
                    }),
                )?;
                until(|| Ok(read_permissions_state(&mut observer)?["summary_state"] == "happy"))?;
                let mut happy_state = read_permissions_state(&mut observer)?;

                assert!(serde_json::to_vec(&happy_state["payload"])?.len() <= 4_096);
                normalize_timestamps(&mut denied);
                normalize_timestamps(&mut granted);
                normalize_timestamps(&mut alert_state);
                normalize_timestamps(&mut happy_state);
                Ok(json!({
                    "denied": denied,
                    "granted": granted,
                    "alert_payload": alert_state["payload"],
                    "happy_payload": happy_state["payload"],
                    "happy_summary": happy_state["summary_state"],
                }))
            })();
            stop.store(true, Ordering::Release);
            worker.join().map_err(|_| "authd thread panicked")??;
            trace
        })();
        fs::remove_dir_all(&root)?;
        res
    };

    let direct = run(None, "owod")?;
    let cli = run(Some(Entry::Cli), "CLI")?;
    let mcp = run(Some(Entry::Mcp), "MCP")?;
    assert_eq!(direct, cli);
    assert_eq!(cli, mcp);
    assert_eq!(cli["granted"]["reported_count"], 2);
    assert_eq!(cli["happy_summary"], "happy");
    let mut divergent = mcp.clone();
    divergent["granted"]["reported_count"] = json!(3);
    assert_ne!(cli, divergent);
    println!(
        "{}",
        json!({
            "action": "auth.perm_report",
            "case": "App self-report via owod, CLI, and MCP drives Idle -> Alert -> Happy on auth:permissions.local",
            "status": "verified",
            "duplicate_control": "detected"
        })
    );
    Ok(())
}

pub(super) fn perm_audit() -> Result {
    let run = |entry: Option<Entry>, label: &str| -> Result<Value> {
        let root = std::env::temp_dir().join(format!("ap-audit-{}-{label}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = (|| -> Result<Value> {
            let socket = root.join("owod.sock");
            let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;
            let adhoc_bundle =
                create_adhoc_signed_test_bundle(&root, "OwO Mux.app", "dev.owo.mux")?;
            let team_bundle = root.join("OwO Speak.app").to_string_lossy().into_owned();
            let calls = Arc::new(AtomicUsize::new(0));

            let (store, _) = AuthStore::open(&root.join("authd.db"))?;
            let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
            owner.set_bundle_auditor(Box::new(CountingFixtureAuditor {
                calls: Arc::clone(&calls),
                team_bundle_path: team_bundle.clone(),
                fallback: MacOsSecurityAuditor,
            }));
            let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
            let stop = Arc::new(AtomicBool::new(false));
            let signal = stop.clone();
            let worker = thread::spawn(move || daemon.run_until(&signal));
            let trace = (|| -> Result<Value> {
                let mut observer = RpcClient::connect(&socket, LIMIT)?;
                until(|| Ok(read_permissions_state(&mut observer)?["summary_state"] == "idle"))?;

                let bad_host = invoke_perm(
                    entry,
                    &socket,
                    "perm_audit",
                    json!({"host_id": "box-remote", "bundle_paths": [&adhoc_bundle]}),
                )?;
                assert_invalid_rejection(&bad_host)?;
                assert_eq!(calls.load(Ordering::Acquire), 0);

                // 1. Audit valid Team-ID DR bundle -> Happy.
                let mut stable = invoke_perm(
                    entry,
                    &socket,
                    "perm_audit",
                    json!({"bundle_paths": [&team_bundle], "expected_team_id": "AB12CD34EF"}),
                )?;
                assert_eq!(stable["stable_count"], 1);
                assert_eq!(stable["unstable_count"], 0);
                assert_eq!(stable["bundles"][0]["dr_stable"], true);
                until(|| Ok(read_permissions_state(&mut observer)?["summary_state"] == "happy"))?;

                // 2. Audit real ad-hoc signed .app via local Security.framework FFI -> Alert.
                let mut unstable = invoke_perm(
                    entry,
                    &socket,
                    "perm_audit",
                    json!({"bundle_paths": [&adhoc_bundle]}),
                )?;
                assert_eq!(unstable["stable_count"], 0);
                assert_eq!(unstable["unstable_count"], 1);
                assert_eq!(unstable["bundles"][0]["dr_stable"], false);
                assert_eq!(unstable["bundles"][0]["is_adhoc"], true);
                assert!(unstable["bundles"][0]["cdhash"].as_str().is_some_and(|s| !s.is_empty()));
                until(|| Ok(read_permissions_state(&mut observer)?["summary_state"] == "alert"))?;
                let state = read_permissions_state(&mut observer)?;
                assert!(serde_json::to_vec(&state["payload"])?.len() <= 4_096);

                // Normalize temp paths and timestamps for cross-entry determinism.
                stable["bundles"][0]["bundle_path"] = json!("<team_bundle>");
                unstable["bundles"][0]["bundle_path"] = json!("<adhoc_bundle>");
                unstable["bundles"][0]["cdhash"] = json!("<cdhash>");
                unstable["bundles"][0]["dr_fingerprint"] = json!("<dr_fp>");
                unstable["bundles"][0]["designated_requirement"] = json!("<dr>");
                for item in unstable["items"]
                    .as_array_mut()
                    .into_iter()
                    .flatten()
                {
                    item["dr_fingerprint"] = json!("<dr_fp>");
                }
                normalize_timestamps(&mut stable);
                normalize_timestamps(&mut unstable);
                Ok(json!({
                    "stable": stable,
                    "unstable": unstable,
                    "final_summary": state["summary_state"],
                    "auditor_calls": calls.load(Ordering::Acquire),
                }))
            })();
            stop.store(true, Ordering::Release);
            worker.join().map_err(|_| "authd thread panicked")??;
            trace
        })();
        fs::remove_dir_all(&root)?;
        res
    };

    let direct = run(None, "owod")?;
    let cli = run(Some(Entry::Cli), "CLI")?;
    let mcp = run(Some(Entry::Mcp), "MCP")?;
    assert_eq!(direct, cli);
    assert_eq!(cli, mcp);
    assert_eq!(cli["auditor_calls"], 2);
    let mut divergent = mcp.clone();
    divergent["auditor_calls"] = json!(3);
    assert_ne!(cli, divergent);
    println!(
        "{}",
        json!({
            "action": "auth.perm_audit",
            "case": "Valid Team-ID DR -> Happy, real Security.framework ad-hoc .app -> Alert across owod, CLI, and MCP",
            "status": "verified",
            "duplicate_control": "detected",
            "auditor_calls": cli["auditor_calls"]
        })
    );
    Ok(())
}

pub(super) fn perm_guide() -> Result {
    let run = |entry: Option<Entry>, label: &str| -> Result<Value> {
        let root = std::env::temp_dir().join(format!("ap-guide-{}-{label}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = (|| -> Result<Value> {
            let socket = root.join("owod.sock");
            let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;
            let (mut store, _) = AuthStore::open(&root.join("authd.db"))?;
            store.upsert_host_permissions_batch(
                "local",
                "dev.owo.mux",
                &[PermReportEntry {
                    permission: "screen_recording".into(),
                    status: TccStatus::Denied,
                }],
            )?;
            store.apply_bundle_dr_audit("local", "dev.owo.mux", false, "cdhash:deadbeef")?;
            let owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
            let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
            let stop = Arc::new(AtomicBool::new(false));
            let signal = stop.clone();
            let worker = thread::spawn(move || daemon.run_until(&signal));
            let trace = (|| -> Result<Value> {
                let mut observer = RpcClient::connect(&socket, LIMIT)?;
                until(|| Ok(!read_permissions_state(&mut observer)?.is_null()))?;
                let before_state = read_permissions_state(&mut observer)?;

                let bad = invoke_perm(
                    entry,
                    &socket,
                    "perm_guide",
                    json!({"bundle_id": "dev.owo.mux", "permission": "bogus"}),
                )?;
                assert_invalid_rejection(&bad)?;

                let screen = invoke_perm(
                    entry,
                    &socket,
                    "perm_guide",
                    json!({"bundle_id": "dev.owo.mux", "permission": "screen_recording"}),
                )?;
                let notif = invoke_perm(
                    entry,
                    &socket,
                    "perm_guide",
                    json!({"bundle_id": "dev.owo.mux", "permission": "notifications"}),
                )?;
                let after_state = read_permissions_state(&mut observer)?;
                assert_eq!(before_state, after_state, "perm_guide must be read-only");
                assert_eq!(
                    screen["settings_url"],
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
                );
                assert_eq!(
                    notif["settings_url"],
                    "x-apple.systempreferences:com.apple.Notifications-Settings.extension"
                );
                assert_eq!(screen["dr_stable"], false);
                assert_eq!(screen["requires_app_restart"], true);

                Ok(json!({
                    "screen": screen,
                    "notif": notif,
                    "invalid_rejected": true,
                }))
            })();
            stop.store(true, Ordering::Release);
            worker.join().map_err(|_| "authd thread panicked")??;
            trace
        })();
        fs::remove_dir_all(&root)?;
        res
    };

    let direct = run(None, "owod")?;
    let cli = run(Some(Entry::Cli), "CLI")?;
    let mcp = run(Some(Entry::Mcp), "MCP")?;
    assert_eq!(direct, cli);
    assert_eq!(cli, mcp);
    let mut divergent = mcp.clone();
    divergent["screen"]["requires_app_restart"] = json!(false);
    assert_ne!(cli, divergent);
    println!(
        "{}",
        json!({
            "action": "auth.perm_guide",
            "case": "Display-blind System Settings deep link + steps match across owod, CLI, and MCP with zero mutation",
            "status": "verified",
            "duplicate_control": "detected"
        })
    );
    Ok(())
}
