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
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static NEXT_MUX_CASE_ID: AtomicUsize = AtomicUsize::new(1);
static BUNDLE_DIRS_ENV_LOCK: Mutex<()> = Mutex::new(());

fn unique_mux_tmp_dir(tag: &str) -> std::path::PathBuf {
    let seq = NEXT_MUX_CASE_ID.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("{tag}-{}-{seq}", std::process::id()))
}

use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::monitor_wire::MuxTccProbeEntry;
use owo_mux::render_target::MetalOffscreenTarget;
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxRuntime};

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

fn read_permissions_state(observer: &mut RpcClient<UnixStream>) -> Result<Value> {
    read_auth_state(observer, STATE_KEY_PERMISSIONS_LOCAL)
}

fn read_auth_state(observer: &mut RpcClient<UnixStream>, key: &str) -> Result<Value> {
    let params = serde_json::from_value(json!({
        "service_id": "auth",
        "key": key
    }))?;
    let res = observer.call_raw("state.get", params)?;
    Ok(Value::Object(res)["entries"]
        .get(0)
        .cloned()
        .unwrap_or(Value::Null))
}

fn invoke_perm(entry: Option<Entry>, socket: &Path, verb: &str, input: Value) -> Result<Value> {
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

fn classify_invalid_rejection(val: &Value) -> Result<&'static str> {
    let msg = val.as_str().ok_or("expected error string on invalid input")?;
    if msg.contains("INVALID_PARAMS") || msg.contains("invalid") || msg.contains("unknown") {
        return Ok("INVALID_PARAMS");
    }
    Err(format!("expected INVALID_PARAMS rejection, got {msg}").into())
}

/// Runs an isolated `owod` + `AuthDaemon` scenario identically across direct `owod`, `owo` CLI,
/// and `owo mcp` (`owo_auth_perm_*`), asserting exact cross-entry equivalence.
fn run_parity_case(
    prefix: &str,
    mut exercise: impl FnMut(&Path, Option<Entry>, &Path, &mut RpcClient<UnixStream>) -> Result<Value>,
    mut setup: impl FnMut(&Path, &mut AuthService<MemoryKeychainBackend>) -> Result,
) -> Result<Value> {
    let mut traces = Vec::new();
    for (entry, label) in [
        (None, "owod"),
        (Some(Entry::Cli), "CLI"),
        (Some(Entry::Mcp), "MCP"),
    ] {
        let root = unique_mux_tmp_dir(&format!("{prefix}-{label}"));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = (|| -> Result<Value> {
            let socket = root.join("owod.sock");
            let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;
            let (store, _) = AuthStore::open(&root.join("authd.db"))?;
            let mut owner =
                AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
            owner.set_startup_perm_audit(false);
            setup(&root, &mut owner)?;
            let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
            let stop = Arc::new(AtomicBool::new(false));
            let signal = stop.clone();
            let worker = thread::spawn(move || daemon.run_until(&signal));
            let trace = (|| -> Result<Value> {
                let mut observer = RpcClient::connect(&socket, LIMIT)?;
                until(|| Ok(!read_permissions_state(&mut observer)?.is_null()))?;
                exercise(&root, entry, &socket, &mut observer)
            })();
            stop.store(true, Ordering::Release);
            worker.join().map_err(|_| "authd thread panicked")??;
            trace
        })();
        fs::remove_dir_all(&root)?;
        traces.push(res?);
    }
    assert_eq!(traces[0], traces[1], "{prefix}: owod vs CLI mismatch");
    assert_eq!(traces[1], traces[2], "{prefix}: CLI vs MCP mismatch");
    Ok(traces.remove(1))
}

pub(super) fn perm_list() -> Result {
    let cli = run_parity_case(
        "ap-list",
        |_root, entry, socket, observer| {
            let before_state = read_permissions_state(observer)?;
            let rejection = classify_invalid_rejection(&invoke_perm(
                entry,
                socket,
                "perm_list",
                json!({"bundle_id": "bad"}),
            )?)?;

            let mut all = invoke_perm(entry, socket, "perm_list", json!({"host_id": "local"}))?;
            let mut filtered = invoke_perm(
                entry,
                socket,
                "perm_list",
                json!({"host_id": "local", "bundle_id": "dev.owo.speak"}),
            )?;
            let mut print_alias = invoke_perm(
                entry,
                socket,
                "perm_list",
                json!({"host_id": "local", "bundle_id": "dev.owo.printd"}),
            )?;
            let after_state = read_permissions_state(observer)?;
            until(|| Ok(!read_auth_state(observer, "fleet.health")?.is_null()))?;
            let mut fleet = read_auth_state(observer, "fleet.health")?;
            assert_eq!(before_state, after_state, "perm_list must be read-only");
            assert_eq!(after_state["summary_state"], "alert");
            assert!(serde_json::to_vec(&after_state["payload"])?.len() <= 4_096);
            assert!(
                fleet["payload"]["permissions_needing_action"]
                    .as_u64()
                    .unwrap_or(0)
                    >= 1
            );

            normalize_timestamps(&mut all);
            normalize_timestamps(&mut filtered);
            normalize_timestamps(&mut print_alias);
            normalize_timestamps(&mut fleet);
            Ok(json!({
                "all": all,
                "filtered": filtered,
                "print_alias": print_alias,
                "fleet_health": fleet["payload"],
                "summary_state": after_state["summary_state"],
                "rejection": rejection,
            }))
        },
        |_root, owner| {
            owner.perm_report(owo_authd::PermReportRequest {
                host_id: Some("local".into()),
                bundle_id: "dev.owo.speak".into(),
                permission: None,
                status: None,
                permissions: Some(vec![
                    PermReportEntry {
                        permission: "microphone".into(),
                        status: TccStatus::Granted,
                    },
                    PermReportEntry {
                        permission: "accessibility".into(),
                        status: TccStatus::Denied,
                    },
                ]),
            })?;
            owner.perm_report(owo_authd::PermReportRequest {
                host_id: Some("local".into()),
                bundle_id: "dev.owo.printd".into(),
                permission: Some("local_network".into()),
                status: Some(TccStatus::Denied),
                permissions: None,
            })?;
            Ok(())
        },
    )?;

    assert_eq!(cli["all"]["missing_count"], 2);
    assert_eq!(cli["all"]["items"].as_array().map(Vec::len), Some(3));
    assert!(cli["print_alias"]["items"]
        .as_array()
        .is_some_and(|items| {
            !items.is_empty()
                && items
                    .iter()
                    .all(|item| item["bundle_id"] == "dev.owo.print")
                && items.iter().any(|item| item["permission"] == "local_network")
        }));
    let mut divergent = cli.clone();
    divergent["all"]["missing_count"] = json!(0);
    assert_ne!(cli, divergent);

    // Production Mux UI replay: Settings -> Auth Refresh (`settings_perm_refresh`) invokes
    // `auth.perm_list` through `owod` with zero mutation and hydrates matching rows.
    let mux_root = unique_mux_tmp_dir("ap-list-mux");
    let _ = fs::remove_dir_all(&mux_root);
    fs::DirBuilder::new().mode(0o700).create(&mux_root)?;
    let mux_list_res = (|| -> Result {
        let socket = mux_root.join("owod.sock");
        let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&mux_root))?)?;
        let (store, _) = AuthStore::open(&mux_root.join("authd.db"))?;
        let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
        owner.set_startup_perm_audit(false);
        owner.perm_report(owo_authd::PermReportRequest {
            host_id: Some("local".into()),
            bundle_id: "dev.owo.speak".into(),
            permission: None,
            status: None,
            permissions: Some(vec![
                PermReportEntry {
                    permission: "microphone".into(),
                    status: TccStatus::Granted,
                },
                PermReportEntry {
                    permission: "accessibility".into(),
                    status: TccStatus::Denied,
                },
            ]),
        })?;
        let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
        let auth_stop = Arc::new(AtomicBool::new(false));
        let auth_sig = Arc::clone(&auth_stop);
        let auth_h = thread::spawn(move || daemon.run_until(&auth_sig));

        let mut rt = MuxRuntime::new_live(
            ManualClock::new(10_000),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::default(),
            Some(mux_root.clone()),
        )?;
        rt.set_mux_tcc_probe_override(Vec::new());
        rt.set_auto_perm_audit_fallback(false);
        let shared = Arc::new(Mutex::new(rt));
        let mux_stop = Arc::new(AtomicBool::new(false));
        let mux_sig = Arc::clone(&mux_stop);
        let mux_sock = socket.clone();
        let mux_rt = Arc::clone(&shared);
        let mux_h = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_sig));

        let res = (|| -> Result {
            let mut observer = RpcClient::connect(&socket, LIMIT)?;
            until(|| Ok(!read_permissions_state(&mut observer)?.is_null()))?;
            let before_state = read_permissions_state(&mut observer)?;
            {
                let mut g = shared.lock().map_err(|_| "mux rt poisoned")?;
                g.shell_mut().settings_mut().is_open = true;
                g.shell_mut().settings_mut().select_category("auth");
                let (_, rects) = g.shell_mut().build_scene(1440, 900, 1.0, 10_100)?;
                assert!(rects.iter().any(|r| r.id == "settings_perm_refresh"));
                let _ = g.inject(&InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some("settings_perm_refresh".into()),
                        meta: false,
                    }],
                    extra: serde_json::Map::new(),
                })?;
            }
            until(|| {
                Ok(shared.lock().ok().is_some_and(|g| {
                    let rows = g.shell().settings().mac_permissions();
                    rows.len() == 2
                        && rows.iter().any(|r| r.id == "microphone" && r.status == "granted")
                        && rows.iter().any(|r| r.id == "accessibility" && r.status == "denied")
                }))
            })?;
            assert_eq!(before_state, read_permissions_state(&mut observer)?);
            Ok(())
        })();
        mux_stop.store(true, Ordering::Release);
        auth_stop.store(true, Ordering::Release);
        let _ = mux_h.join();
        auth_h.join().map_err(|_| "authd thread panicked")??;
        res
    })();
    let _ = fs::remove_dir_all(&mux_root);
    mux_list_res?;

    println!(
        "{}",
        json!({
            "action": "auth.perm_list",
            "case": "Read-only list + bundle filter matches across Mux UI, owod, CLI, and MCP with zero mutation",
            "status": "verified",
            "duplicate_control": "detected"
        })
    );
    Ok(())
}

pub(super) fn perm_report() -> Result {
    let cli = run_parity_case(
        "ap-report",
        |_root, entry, socket, observer| {
            until(|| Ok(read_permissions_state(observer)?["summary_state"] == "idle"))?;
            let initial_state = read_permissions_state(observer)?;

            let mut rejections = Vec::new();
            for bad_args in [
                json!({"bundle_id": "dev.owo.mux", "permission": "code_signing", "status": "granted"}),
                json!({"bundle_id": "dev.owo.mux", "permission": "bogus", "status": "granted"}),
                json!({"bundle_id": "dev.owo.mux", "permission": "microphone", "status": "granted", "extra": 1}),
            ] {
                rejections.push(classify_invalid_rejection(&invoke_perm(
                    entry,
                    socket,
                    "perm_report",
                    bad_args,
                )?)?);
            }
            assert_eq!(read_permissions_state(observer)?, initial_state);

            let mut denied = invoke_perm(
                entry,
                socket,
                "perm_report",
                json!({"host_id": "local", "bundle_id": "dev.owo.speak", "permission": "microphone", "status": "denied"}),
            )?;
            until(|| Ok(read_permissions_state(observer)?["summary_state"] == "alert"))?;
            let mut alert_state = read_permissions_state(observer)?;

            let mut print_alias = invoke_perm(
                entry,
                socket,
                "perm_report",
                json!({
                    "host_id": "local",
                    "bundle_id": "dev.owo.printd",
                    "permission": "local_network",
                    "status": "granted"
                }),
            )?;
            let mut granted = invoke_perm(
                entry,
                socket,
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
            until(|| Ok(read_permissions_state(observer)?["summary_state"] == "happy"))?;
            let mut happy_state = read_permissions_state(observer)?;

            assert!(serde_json::to_vec(&happy_state["payload"])?.len() <= 4_096);
            normalize_timestamps(&mut denied);
            normalize_timestamps(&mut print_alias);
            normalize_timestamps(&mut granted);
            normalize_timestamps(&mut alert_state);
            normalize_timestamps(&mut happy_state);
            Ok(json!({
                "rejections": rejections,
                "denied": denied,
                "print_alias": print_alias,
                "granted": granted,
                "alert_payload": alert_state["payload"],
                "happy_payload": happy_state["payload"],
                "happy_summary": happy_state["summary_state"],
            }))
        },
        |_root, _owner| Ok(()),
    )?;

    assert_eq!(cli["granted"]["reported_count"], 2);
    assert_eq!(cli["print_alias"]["bundle_id"], "dev.owo.print");
    assert_eq!(cli["happy_summary"], "happy");
    let mut divergent = cli.clone();
    divergent["granted"]["reported_count"] = json!(3);
    assert_ne!(cli, divergent);

    // Production Mux self-report replay: `MuxRuntime` startup self-reports `dev.owo.mux` TCC
    // entries through `owod` `auth.perm_report`, driving `auth:permissions.local` Idle -> Happy.
    let mux_root = unique_mux_tmp_dir("ap-report-mux");
    let _ = fs::remove_dir_all(&mux_root);
    fs::DirBuilder::new().mode(0o700).create(&mux_root)?;
    let mux_report_res = (|| -> Result {
        let socket = mux_root.join("owod.sock");
        let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&mux_root))?)?;
        let (store, _) = AuthStore::open(&mux_root.join("authd.db"))?;
        let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
        owner.set_startup_perm_audit(false);
        let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
        let auth_stop = Arc::new(AtomicBool::new(false));
        let auth_sig = Arc::clone(&auth_stop);
        let auth_h = thread::spawn(move || daemon.run_until(&auth_sig));

        let mut rt = MuxRuntime::new_live(
            ManualClock::new(20_000),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::default(),
            Some(mux_root.clone()),
        )?;
        rt.set_mux_tcc_probe_override(vec![MuxTccProbeEntry {
            permission: "notifications".into(),
            status: "granted".into(),
        }]);
        rt.set_auto_perm_audit_fallback(false);
        let shared = Arc::new(Mutex::new(rt));
        let mux_stop = Arc::new(AtomicBool::new(false));
        let mux_sig = Arc::clone(&mux_stop);
        let mux_sock = socket.clone();
        let mux_rt = Arc::clone(&shared);
        let mux_h = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_sig));

        let res = (|| -> Result {
            let mut observer = RpcClient::connect(&socket, LIMIT)?;
            until(|| {
                let st = read_permissions_state(&mut observer)?;
                Ok(st["summary_state"] == "happy"
                    && st["payload"]["items"]
                        .as_array()
                        .is_some_and(|arr| arr.iter().any(|i| i["id"] == "notifications")))
            })?;
            Ok(())
        })();
        mux_stop.store(true, Ordering::Release);
        auth_stop.store(true, Ordering::Release);
        let _ = mux_h.join();
        auth_h.join().map_err(|_| "authd thread panicked")??;
        res
    })();
    let _ = fs::remove_dir_all(&mux_root);
    mux_report_res?;

    println!(
        "{}",
        json!({
            "action": "auth.perm_report",
            "case": "App self-report via Mux UI, owod, CLI, and MCP drives Idle -> Alert -> Happy on auth:permissions.local",
            "status": "verified",
            "duplicate_control": "detected"
        })
    );
    Ok(())
}

pub(super) fn perm_audit() -> Result {
    let calls_slot = Arc::new(AtomicUsize::new(0));
    let cli = run_parity_case(
        "ap-audit",
        |root, entry, socket, observer| {
            until(|| Ok(read_permissions_state(observer)?["summary_state"] == "idle"))?;
            let adhoc_bundle = root.join("OwO Mux.app").to_string_lossy().into_owned();
            let team_bundle = root.join("OwO Speak.app").to_string_lossy().into_owned();

            let rejection = classify_invalid_rejection(&invoke_perm(
                entry,
                socket,
                "perm_audit",
                json!({"host_id": "box-remote", "bundle_paths": [&adhoc_bundle]}),
            )?)?;
            assert_eq!(calls_slot.load(Ordering::Acquire), 0);

            let mut stable = invoke_perm(
                entry,
                socket,
                "perm_audit",
                json!({"bundle_paths": [&team_bundle], "expected_team_id": "AB12CD34EF"}),
            )?;
            assert_eq!(stable["stable_count"], 1);
            assert_eq!(stable["unstable_count"], 0);
            assert_eq!(stable["bundles"][0]["dr_stable"], true);
            until(|| Ok(read_permissions_state(observer)?["summary_state"] == "happy"))?;

            let mut unstable = invoke_perm(
                entry,
                socket,
                "perm_audit",
                json!({"bundle_paths": [&adhoc_bundle]}),
            )?;
            assert_eq!(unstable["stable_count"], 0);
            assert_eq!(unstable["unstable_count"], 1);
            assert_eq!(unstable["bundles"][0]["dr_stable"], false);
            assert_eq!(unstable["bundles"][0]["is_adhoc"], true);
            assert!(unstable["bundles"][0]["cdhash"]
                .as_str()
                .is_some_and(|s| !s.is_empty()));
            until(|| Ok(read_permissions_state(observer)?["summary_state"] == "alert"))?;
            let state = read_permissions_state(observer)?;
            assert!(serde_json::to_vec(&state["payload"])?.len() <= 4_096);

            stable["bundles"][0]["bundle_path"] = json!("<team_bundle>");
            unstable["bundles"][0]["bundle_path"] = json!("<adhoc_bundle>");
            unstable["bundles"][0]["cdhash"] = json!("<cdhash>");
            unstable["bundles"][0]["dr_fingerprint"] = json!("<dr_fp>");
            unstable["bundles"][0]["designated_requirement"] = json!("<dr>");
            for item in unstable["items"].as_array_mut().into_iter().flatten() {
                item["dr_fingerprint"] = json!("<dr_fp>");
            }
            normalize_timestamps(&mut stable);
            normalize_timestamps(&mut unstable);
            Ok(json!({
                "rejection": rejection,
                "stable": stable,
                "unstable": unstable,
                "final_summary": state["summary_state"],
                "auditor_calls": calls_slot.load(Ordering::Acquire),
            }))
        },
        |root, owner| {
            calls_slot.store(0, Ordering::Release);
            let _ = create_adhoc_signed_test_bundle(root, "OwO Mux.app", "dev.owo.mux")?;
            let team_bundle = root.join("OwO Speak.app").to_string_lossy().into_owned();
            owner.set_bundle_auditor(Box::new(CountingFixtureAuditor {
                calls: Arc::clone(&calls_slot),
                team_bundle_path: team_bundle,
                fallback: MacOsSecurityAuditor,
            }));
            Ok(())
        },
    )?;

    assert_eq!(cli["auditor_calls"], 2);
    let mut divergent = cli.clone();
    divergent["auditor_calls"] = json!(3);
    assert_ne!(cli, divergent);

    // Production Mux UI replay: clicking `settings_perm_audit` in `MuxRuntime` triggers
    // `auth.perm_audit` through `owod`, auditing an ad-hoc fixture `.app` and surfacing Alert.
    let _env_guard = BUNDLE_DIRS_ENV_LOCK
        .lock()
        .map_err(|_| "bundle dirs env lock poisoned")?;
    let mux_root = unique_mux_tmp_dir("ap-audit-mux");
    let _ = fs::remove_dir_all(&mux_root);
    fs::DirBuilder::new().mode(0o700).create(&mux_root)?;
    let prev_bundle_dirs = std::env::var_os("OWO_APP_BUNDLE_DIRS");
    let mux_audit_res = (|| -> Result {
        let apps_dir = mux_root.join("Apps");
        fs::create_dir_all(&apps_dir)?;
        let _ = create_adhoc_signed_test_bundle(&apps_dir, "OwO Mux.app", "dev.owo.mux")?;
        std::env::set_var("OWO_APP_BUNDLE_DIRS", &apps_dir);

        let socket = mux_root.join("owod.sock");
        let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&mux_root))?)?;
        let (store, _) = AuthStore::open(&mux_root.join("authd.db"))?;
        let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
        owner.set_startup_perm_audit(false);
        let mux_audit_calls = Arc::new(AtomicUsize::new(0));
        owner.set_bundle_auditor(Box::new(CountingFixtureAuditor {
            calls: Arc::clone(&mux_audit_calls),
            team_bundle_path: String::new(),
            fallback: MacOsSecurityAuditor,
        }));
        let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
        let auth_stop = Arc::new(AtomicBool::new(false));
        let auth_sig = Arc::clone(&auth_stop);
        let auth_h = thread::spawn(move || daemon.run_until(&auth_sig));

        let mut rt = MuxRuntime::new_live(
            ManualClock::new(30_000),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::default(),
            Some(mux_root.clone()),
        )?;
        rt.set_mux_tcc_probe_override(Vec::new());
        rt.set_auto_perm_audit_fallback(false);
        let shared = Arc::new(Mutex::new(rt));
        let mux_stop = Arc::new(AtomicBool::new(false));
        let mux_sig = Arc::clone(&mux_stop);
        let mux_sock = socket.clone();
        let mux_rt = Arc::clone(&shared);
        let mux_h = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_sig));

        let res = (|| -> Result {
            let mut observer = RpcClient::connect(&socket, LIMIT)?;
            until(|| Ok(read_permissions_state(&mut observer)?["summary_state"] == "idle"))?;
            {
                let mut g = shared.lock().map_err(|_| "mux rt poisoned")?;
                g.shell_mut().settings_mut().is_open = true;
                g.shell_mut().settings_mut().select_category("auth");
                let (_, rects) = g.shell_mut().build_scene(1440, 900, 1.0, 30_100)?;
                assert!(rects.iter().any(|r| r.id == "settings_perm_audit"));
                let _ = g.inject(&InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some("settings_perm_audit".into()),
                        meta: false,
                    }],
                    extra: serde_json::Map::new(),
                })?;
            }
            until(|| Ok(read_permissions_state(&mut observer)?["summary_state"] == "alert"))?;
            until(|| {
                Ok(shared.lock().ok().is_some_and(|g| {
                    g.shell().monitor_wire().snapshot().unstable_dr_bundle_count() == 1
                }))
            })?;
            assert_eq!(mux_audit_calls.load(Ordering::Acquire), 1);

            // Right Panel inline `Re-Audit DR` CTA (`right_tickets_empty_audit`) must route
            // through the exact same `owod` `auth.perm_audit` owner action (1 additional audit).
            {
                let mut g = shared.lock().map_err(|_| "mux rt poisoned")?;
                g.shell_mut().settings_mut().is_open = false;
                g.shell_mut().right_panel_mut().tcc_card =
                    Some(owo_mux::right_panel::RightPanelTccCard {
                        folder: owo_ctl::TccProtectedFolder::Documents,
                        reason: owo_ctl::TccGateBlockReason::DrUnstable,
                        unstable_bundles: vec!["OwO Mux".to_owned()],
                    });
                let (_, rects) = g.shell_mut().build_scene(1440, 900, 1.0, 30_200)?;
                assert!(rects.iter().any(|r| r.id == "right_tickets_empty_audit"));
                let _ = g.inject(&InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some("right_tickets_empty_audit".into()),
                        meta: false,
                    }],
                    extra: serde_json::Map::new(),
                })?;
            }
            until(|| Ok(mux_audit_calls.load(Ordering::Acquire) == 2))?;
            Ok(())
        })();
        mux_stop.store(true, Ordering::Release);
        auth_stop.store(true, Ordering::Release);
        let _ = mux_h.join();
        auth_h.join().map_err(|_| "authd thread panicked")??;
        res
    })();
    if let Some(val) = prev_bundle_dirs {
        std::env::set_var("OWO_APP_BUNDLE_DIRS", val);
    } else {
        std::env::remove_var("OWO_APP_BUNDLE_DIRS");
    }
    let _ = fs::remove_dir_all(&mux_root);
    mux_audit_res?;

    println!(
        "{}",
        json!({
            "action": "auth.perm_audit",
            "case": "Valid Team-ID DR -> Happy, real Security.framework ad-hoc .app -> Alert across Mux UI, owod, CLI, and MCP",
            "status": "verified",
            "duplicate_control": "detected",
            "auditor_calls": cli["auditor_calls"]
        })
    );
    Ok(())
}

pub(super) fn perm_guide() -> Result {
    let cli = run_parity_case(
        "ap-guide",
        |_root, entry, socket, observer| {
            let before_state = read_permissions_state(observer)?;
            let rejection = classify_invalid_rejection(&invoke_perm(
                entry,
                socket,
                "perm_guide",
                json!({"bundle_id": "dev.owo.mux", "permission": "bogus"}),
            )?)?;

            let screen = invoke_perm(
                entry,
                socket,
                "perm_guide",
                json!({"bundle_id": "dev.owo.mux", "permission": "screen_recording"}),
            )?;
            let notif = invoke_perm(
                entry,
                socket,
                "perm_guide",
                json!({"bundle_id": "dev.owo.mux", "permission": "notifications"}),
            )?;
            let camera = invoke_perm(
                entry,
                socket,
                "perm_guide",
                json!({"bundle_id": "dev.owo.speak", "permission": "camera"}),
            )?;
            let after_state = read_permissions_state(observer)?;
            assert_eq!(before_state, after_state, "perm_guide must be read-only");
            let why = camera["why_copy"].as_str().unwrap_or("");
            assert!(why.contains("OwO Speak"), "{why}");
            assert!(!why.contains("OwO Frame"), "{why}");
            assert_eq!(
                screen["settings_url"],
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            );
            assert_eq!(
                notif["settings_url"],
                "x-apple.systempreferences:com.apple.Notifications-Settings.extension"
            );
            assert_eq!(screen["dr_stable"], false);
            assert_eq!(notif["dr_stable"], false);
            assert_eq!(screen["requires_app_restart"], true);

            Ok(json!({
                "rejection": rejection,
                "screen": screen,
                "notif": notif,
                "camera": camera,
            }))
        },
        |root, owner| {
            let adhoc_bundle = create_adhoc_signed_test_bundle(root, "OwO Mux.app", "dev.owo.mux")?;
            owner.perm_report(owo_authd::PermReportRequest {
                host_id: Some("local".into()),
                bundle_id: "dev.owo.mux".into(),
                permission: Some("screen_recording".into()),
                status: Some(TccStatus::Denied),
                permissions: None,
            })?;
            owner.perm_audit(&owo_authd::PermAuditRequest {
                host_id: Some("local".into()),
                bundle_paths: Some(vec![adhoc_bundle]),
                expected_team_id: None,
            })?;
            Ok(())
        },
    )?;

    let mut divergent = cli.clone();
    divergent["screen"]["requires_app_restart"] = json!(false);
    assert_ne!(cli, divergent);

    // Production Mux UI human-entry replay: clicking `settings_perm_guide_dev.owo.mux:screen_recording`
    // in `MuxRuntime` through `owod` must produce the exact same System Settings URL, steps, DR flag,
    // and zero StateTable mutation as CLI and MCP.
    let mux_root = unique_mux_tmp_dir("ap-guide-mux");
    let _ = fs::remove_dir_all(&mux_root);
    fs::DirBuilder::new().mode(0o700).create(&mux_root)?;
    let mux_res = (|| -> Result<Value> {
        let socket = mux_root.join("owod.sock");
        let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&mux_root))?)?;
        let (store, _) = AuthStore::open(&mux_root.join("authd.db"))?;
        let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
        owner.set_startup_perm_audit(false);
        let adhoc_bundle =
            create_adhoc_signed_test_bundle(&mux_root, "OwO Mux.app", "dev.owo.mux")?;
        owner.perm_report(owo_authd::PermReportRequest {
            host_id: Some("local".into()),
            bundle_id: "dev.owo.mux".into(),
            permission: Some("screen_recording".into()),
            status: Some(TccStatus::Denied),
            permissions: None,
        })?;
        owner.perm_audit(&owo_authd::PermAuditRequest {
            host_id: Some("local".into()),
            bundle_paths: Some(vec![adhoc_bundle]),
            expected_team_id: None,
        })?;
        let mut daemon = AuthDaemon::connect(&socket, LIMIT, owner)?;
        let auth_stop = Arc::new(AtomicBool::new(false));
        let auth_sig = Arc::clone(&auth_stop);
        let auth_h = thread::spawn(move || daemon.run_until(&auth_sig));

        let opened: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let opened_cap = Arc::clone(&opened);
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(40_000),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::default(),
            Some(mux_root.clone()),
        )?;
        rt.set_permission_url_opener(Arc::new(move |url| {
            if let Ok(mut g) = opened_cap.lock() {
                g.push(url.to_owned());
            }
            Ok(())
        }));
        rt.set_mux_tcc_probe_override(Vec::new());
        rt.set_auto_perm_audit_fallback(false);
        let shared = Arc::new(Mutex::new(rt));
        let mux_stop = Arc::new(AtomicBool::new(false));
        let mux_sig = Arc::clone(&mux_stop);
        let mux_sock = socket.clone();
        let mux_rt = Arc::clone(&shared);
        let mux_h = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_sig));

        let trace = (|| -> Result<Value> {
            let mut observer = RpcClient::connect(&socket, LIMIT)?;
            until(|| Ok(!read_permissions_state(&mut observer)?.is_null()))?;
            until(|| {
                Ok(shared.lock().ok().is_some_and(|g| {
                    g.shell()
                        .settings()
                        .mac_permissions()
                        .iter()
                        .any(|p| p.bundle_id == "dev.owo.mux" && p.id == "screen_recording")
                }))
            })?;
            let before_state = read_permissions_state(&mut observer)?;
            {
                let mut g = shared.lock().map_err(|_| "mux rt poisoned")?;
                g.shell_mut().settings_mut().is_open = true;
                g.shell_mut().settings_mut().select_category("auth");
                let (_, rects) = g.shell_mut().build_scene(1440, 900, 1.0, 40_100)?;
                assert!(
                    rects
                        .iter()
                        .any(|r| r.id == "settings_perm_guide_dev.owo.mux:screen_recording"),
                    "Settings must render settings_perm_guide_dev.owo.mux:screen_recording before click"
                );
                let _ = g.inject(&InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![InjectEvent::PointerClick {
                        x: 0.0,
                        y: 0.0,
                        button: Some("left".into()),
                        count: 1,
                        target_id: Some(
                            "settings_perm_guide_dev.owo.mux:screen_recording".into(),
                        ),
                        meta: false,
                    }],
                    extra: serde_json::Map::new(),
                })?;
            }
            let dl = Instant::now() + Duration::from_secs(4);
            let guide = loop {
                if let Ok(g) = shared.lock() {
                    if let Some(guide) = g.shell().settings().active_permission_guide().cloned() {
                        break guide;
                    }
                }
                if Instant::now() >= dl {
                    return Err("timed out waiting for Mux auth.perm_guide reply".into());
                }
                thread::sleep(Duration::from_millis(15));
            };
            let after_state = read_permissions_state(&mut observer)?;
            assert_eq!(before_state, after_state, "Mux perm_guide must be read-only");
            // Because dev.owo.mux has dr_stable == false in this fixture, Mux does NOT auto-open
            // System Settings until DR is fixed; steps/URL/DR/restart metadata match CLI & MCP!
            let urls = opened.lock().map_err(|_| "opened lock poisoned")?.clone();
            assert!(
                urls.is_empty(),
                "Mux perm_guide must not auto-open System Settings while dr_stable == false"
            );
            Ok(json!({
                "bundle_id": guide.bundle_id,
                "permission": guide.permission,
                "settings_url": guide.settings_url,
                "dr_stable": guide.dr_stable,
                "requires_app_restart": guide.requires_app_restart,
                "steps": guide.steps,
            }))
        })();
        mux_stop.store(true, Ordering::Release);
        auth_stop.store(true, Ordering::Release);
        let _ = mux_h.join();
        auth_h.join().map_err(|_| "authd thread panicked")??;
        trace
    })();
    let _ = fs::remove_dir_all(&mux_root);
    let mux_trace = mux_res?;
    assert_eq!(mux_trace["settings_url"], cli["screen"]["settings_url"]);
    assert_eq!(mux_trace["dr_stable"], cli["screen"]["dr_stable"]);
    assert_eq!(
        mux_trace["requires_app_restart"],
        cli["screen"]["requires_app_restart"]
    );
    assert_eq!(mux_trace["steps"], cli["screen"]["steps"]);

    println!(
        "{}",
        json!({
            "action": "auth.perm_guide",
            "case": "Display-blind System Settings deep link + steps match across Mux UI, owod, CLI, and MCP with zero mutation",
            "status": "verified",
            "duplicate_control": "detected"
        })
    );
    Ok(())
}
