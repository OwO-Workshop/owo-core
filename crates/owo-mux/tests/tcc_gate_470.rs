//! End-to-end integration & regression tests for OwO-Workshop/owo-core#470:
//! - Pure zero-I/O `TccProtectedFolder` + `TccScopeGate` circuit breaker
//! - `owo-authd` Files & Folders + Developer Tools catalog, nested `OwO Pty.app` &
//!   `releases/current/{bin,libexec}/owo-*` DR audit, `bare_daemon_warnings` / `latched_folders`
//!   in `permissions.local`, and zero-spawn `workspace_refresh` gating
//! - `owo-ptyd` `artifact_list` gating behind `TccScopeGate`, live `state.watch("auth:permissions.local")`
//!   sync, and `< 8,192 B` `service.register` budget
//! - `owo-mux` `run_owod_mux_loop` 10s workspace poller gating, DR-blocked unlock refusal,
//!   and full resume after verified DR + `UnlockFolderScope` + `RefreshPermissions` Re-check.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use common::{until_with, FixtureTempDir as ScratchDir, IsolatedHub, MuxControlFixture};
use owo_authd::{
    evaluate_dr_stability, AuthConfig, AuthDaemon, AuthError, AuthService, AuthStore,
    BundleAuditEntry, BundleAuditor, BundleSigningInspection, MemoryKeychainBackend,
    PermAuditRequest, PermGuideRequest, PermReportRequest, TccStatus,
};
use owo_ctl::{
    Envelope, RegisterParams, SummaryState, TccGateBlockReason, TccProtectedFolder,
    TccScopePermission, MAX_FRAME_BYTES,
};
use owo_ptyd::{build_ability_manifest, PtydConfig, PtydService, SERVICE_ID as PTYD_SERVICE_ID};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct ConfigurableDrAuditor {
    stable: Arc<AtomicBool>,
}

impl BundleAuditor for ConfigurableDrAuditor {
    fn audit_bundle(
        &self,
        bundle_path: &Path,
        expected_team_id: Option<&str>,
    ) -> Result<BundleAuditEntry, AuthError> {
        let file_name = bundle_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        let bundle_id = match file_name {
            "OwO Mux.app" => "dev.owo.mux",
            "OwO Pty.app" => "dev.owo.ptyd",
            "owo-authd" => "dev.owo.authd",
            "owod" => "dev.owo.owod",
            _ => "dev.owo.mux",
        };
        let is_stable = self.stable.load(Ordering::SeqCst);
        let inspection = if is_stable {
            BundleSigningInspection {
                bundle_id: bundle_id.to_owned(),
                signature_valid: true,
                validity_status: 0,
                is_adhoc: false,
                signing_identifier: Some(bundle_id.to_owned()),
                team_identifier: Some("TEAMOWO470".to_owned()),
                cdhash_bytes: Some(vec![0x11, 0x22, 0x33]),
                designated_requirement: Some(format!(
                    "identifier \"{bundle_id}\" and anchor apple generic and certificate leaf[subject.OU] = \"TEAMOWO470\""
                )),
            }
        } else {
            BundleSigningInspection {
                bundle_id: bundle_id.to_owned(),
                signature_valid: true,
                validity_status: 0,
                is_adhoc: true,
                signing_identifier: Some(bundle_id.to_owned()),
                team_identifier: None,
                cdhash_bytes: Some(vec![0xde, 0xad, 0xbe, 0xef]),
                designated_requirement: Some("cdhash H\"deadbeef\"".to_owned()),
            }
        };
        Ok(evaluate_dr_stability(
            bundle_path,
            &inspection,
            expected_team_id,
        ))
    }
}

fn until(timeout: Duration, mut pred: impl FnMut() -> bool) -> TestResult {
    until_with(timeout, || Ok(pred()))
}

#[test]
fn authd_files_and_folders_catalog_bare_daemon_dr_and_workspace_tcc_gate() -> TestResult {
    let tmp = ScratchDir::new("authd-e2e")?;
    let fake_home = tmp.path().join("home");
    let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
    fs::create_dir_all(&docs_repo)?;

    let apps_dir = tmp.path().join("Applications");
    let mux_app = apps_dir.join("OwO Mux.app");
    let pty_helper = mux_app.join("Contents/Helpers/OwO Pty.app");
    let bare_authd = tmp.path().join("releases/current/libexec/owo-authd");
    fs::create_dir_all(&pty_helper)?;
    if let Some(parent) = bare_authd.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&bare_authd, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&bare_authd, fs::Permissions::from_mode(0o700))?;

    let calls_file = tmp.path().join("calls");
    let helper = tmp.path().join("probe");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\necho called >> '{}'\necho '{{\"issues\":[{{\"number\":470,\"title\":\"TCC Gate OK\",\"state\":\"OPEN\"}}],\"profiles\":[],\"quota\":null}}'\n",
            calls_file.display()
        ),
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;

    let (store, _) = AuthStore::open(&tmp.path().join("auth.db"))?;
    let mut svc = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    svc.set_workspace_helper(helper, Duration::from_secs(2));
    svc.set_workspace_tcc_home_override(Some(fake_home));

    let dr_stable_flag = Arc::new(AtomicBool::new(false));
    svc.set_bundle_auditor(Box::new(ConfigurableDrAuditor {
        stable: Arc::clone(&dr_stable_flag),
    }));

    let audit = svc.perm_audit(&PermAuditRequest {
        host_id: None,
        bundle_paths: Some(vec![
            mux_app.to_string_lossy().into_owned(),
            pty_helper.to_string_lossy().into_owned(),
            bare_authd.to_string_lossy().into_owned(),
        ]),
        expected_team_id: None,
    })?;
    assert_eq!(audit.audited_count, 3);
    assert_eq!(audit.unstable_count, 3);
    assert!(audit
        .bundles
        .iter()
        .any(|b| b.bundle_id == "dev.owo.authd" && b.is_bare_daemon));
    assert!(audit
        .bundles
        .iter()
        .any(|b| b.bundle_id == "dev.owo.ptyd" && !b.is_bare_daemon));

    let (paused_reply, mutated) =
        svc.dispatch_action("workspace_refresh", json!({"cwd": docs_repo}))?;
    assert!(mutated, "latching a folder must signal permissions.local republish");
    assert_eq!(paused_reply.get("tcc_paused"), Some(&Value::Bool(true)));
    assert_eq!(
        paused_reply.get("tcc_reason"),
        Some(&Value::String("dr_unstable".into()))
    );
    assert!(!calls_file.exists());

    // Exact bare_daemon_warnings: only bare `dev.owo.authd` (NOT packaged `OwO Pty.app`).
    let pubs = svc.build_state_publications()?;
    let perm_pub = pubs
        .iter()
        .find(|p| p.key == "permissions.local")
        .ok_or("missing permissions.local publication")?;
    assert_eq!(perm_pub.summary_state, Some(SummaryState::Alert));
    let bare_warns = perm_pub
        .payload
        .get("bare_daemon_warnings")
        .and_then(Value::as_array)
        .ok_or("missing bare_daemon_warnings")?;
    assert_eq!(bare_warns, &vec![json!("dev.owo.authd")]);
    let latched = perm_pub
        .payload
        .get("latched_folders")
        .and_then(Value::as_array)
        .ok_or("missing latched_folders")?;
    assert_eq!(latched, &vec![json!("documents_folder")]);

    for (perm, suffix) in [
        ("documents_folder", "Privacy_FilesAndFolders"),
        ("downloads_folder", "Privacy_FilesAndFolders"),
        ("desktop_folder", "Privacy_FilesAndFolders"),
        ("removable_volumes", "Privacy_FilesAndFolders"),
        ("network_volumes", "Privacy_FilesAndFolders"),
        ("developer_tools", "Privacy_DevTools"),
    ] {
        let guide = svc.perm_guide(&PermGuideRequest {
            host_id: None,
            bundle_id: "dev.owo.ptyd".to_owned(),
            permission: perm.to_owned(),
        })?;
        assert_eq!(guide.app_name, "OwO Pty");
        assert!(guide.settings_url.ends_with(suffix));
    }

    // Re-audit with stable DR; still blocked while documents_folder is not_determined/denied.
    dr_stable_flag.store(true, Ordering::SeqCst);
    let stable_audit = svc.perm_audit(&PermAuditRequest {
        host_id: None,
        bundle_paths: Some(vec![
            mux_app.to_string_lossy().into_owned(),
            pty_helper.to_string_lossy().into_owned(),
            bare_authd.to_string_lossy().into_owned(),
        ]),
        expected_team_id: Some("TEAMOWO470".to_owned()),
    })?;
    assert_eq!(stable_audit.stable_count, 3);

    let _ = svc.perm_report(PermReportRequest {
        host_id: None,
        bundle_id: "dev.owo.authd".to_owned(),
        permission: Some("documents_folder".to_owned()),
        status: Some(TccStatus::NotDetermined),
        permissions: None,
    })?;
    let (nd_reply, _) = svc.dispatch_action("workspace_refresh", json!({"cwd": docs_repo}))?;
    assert_eq!(nd_reply.get("tcc_paused"), Some(&Value::Bool(true)));
    assert_eq!(
        nd_reply.get("tcc_reason"),
        Some(&Value::String("not_determined".into()))
    );
    assert!(!calls_file.exists());

    // Grant documents_folder -> unlocks workspace_refresh AND clears permissions.local alerts.
    let _ = svc.perm_report(PermReportRequest {
        host_id: None,
        bundle_id: "dev.owo.authd".to_owned(),
        permission: Some("documents_folder".to_owned()),
        status: Some(TccStatus::Granted),
        permissions: None,
    })?;

    let (ok_reply, _) = svc.dispatch_action("workspace_refresh", json!({"cwd": docs_repo}))?;
    assert_eq!(ok_reply.get("refreshing"), Some(&Value::Bool(true)));
    until(Duration::from_secs(3), || {
        fs::read_to_string(&calls_file)
            .ok()
            .is_some_and(|s| s.lines().count() == 1)
    })?;

    let pubs_after = svc.build_state_publications()?;
    let perm_pub_after = pubs_after
        .iter()
        .find(|p| p.key == "permissions.local")
        .ok_or("missing permissions.local after grant")?;
    assert_eq!(perm_pub_after.summary_state, Some(SummaryState::Happy));
    assert!(perm_pub_after.payload.get("bare_daemon_warnings").is_none());
    assert!(perm_pub_after.payload.get("latched_folders").is_none());
    Ok(())
}

#[test]
fn ptyd_artifact_list_gates_protected_cwd_syncs_permissions_local_and_preserves_frame_budget()
-> TestResult {
    let tmp = ScratchDir::new("ptyd-tcc")?;
    let fake_home = tmp.path().join("home");
    let owo_home = fake_home.join(".owo");
    let docs_ws = fake_home.join("Documents").join("workspace").join("repo");
    fs::create_dir_all(owo_home.join("artifacts"))?;
    fs::create_dir_all(docs_ws.join("artifacts"))?;
    fs::write(owo_home.join("artifacts/global.md"), "# Global")?;
    fs::write(docs_ws.join("artifacts/secret-doc.md"), "# Docs")?;

    let mut cfg = PtydConfig::in_dir(&owo_home);
    cfg.artifact_home = owo_home.clone();
    let mut svc = PtydService::open(cfg)?;
    svc.tcc_gate_mut().set_home_override(Some(fake_home));

    let created = svc.dispatch_action(
        "session_create",
        serde_json::from_value(json!({
            "session_id": "tcc-sess-1",
            "title": "Docs",
            "program": "/bin/sh",
            "args": ["-c", "sleep 5"],
            "cwd": docs_ws,
        }))?,
    )?;
    assert_eq!(
        created
            .get("session")
            .and_then(|s| s.get("session_id"))
            .and_then(Value::as_str),
        Some("tcc-sess-1")
    );

    // Sessionless artifact_list on unprotected ~/.owo/artifacts still works under dr_stable == false.
    let global_only = svc.dispatch_action("artifact_list", Map::new())?;
    assert!(global_only.get("tcc_paused").is_none());

    let paused = svc.dispatch_action(
        "artifact_list",
        serde_json::from_value(json!({"session_id": "tcc-sess-1"}))?,
    )?;
    assert_eq!(paused.get("tcc_paused"), Some(&Value::Bool(true)));
    assert_eq!(
        paused.get("tcc_folder"),
        Some(&Value::String("documents_folder".into()))
    );
    assert_eq!(
        paused.get("tcc_reason"),
        Some(&Value::String("dr_unaudited".into()))
    );
    svc.tcc_gate_mut().set_dr_state(owo_ctl::TccDrState::Unstable);
    let paused_unstable = svc.dispatch_action(
        "artifact_list",
        serde_json::from_value(json!({"session_id": "tcc-sess-1"}))?,
    )?;
    assert_eq!(
        paused_unstable.get("tcc_reason"),
        Some(&Value::String("dr_unstable".into()))
    );
    let titles: Vec<String> = paused["files"]
        .as_array()
        .ok_or("files array")?
        .iter()
        .filter_map(|v| v.get("title").and_then(Value::as_str).map(str::to_owned))
        .collect();
    assert_eq!(titles, vec!["global.md"]);

    // Sync via production `permissions.local` payload (including EPERM latch -> explicit grant).
    svc.tcc_gate_mut().set_dr_state(owo_ctl::TccDrState::Stable);
    svc.tcc_gate_mut().latch_eperm(TccProtectedFolder::Documents);
    let eperm_paused = svc.dispatch_action(
        "artifact_list",
        serde_json::from_value(json!({"session_id": "tcc-sess-1"}))?,
    )?;
    assert_eq!(
        eperm_paused.get("tcc_reason"),
        Some(&Value::String("eperm_latched".into()))
    );

    let perm_payload = json!({
        "schema_version": 1,
        "host_id": "local",
        "items": [
            { "bundle_id": "dev.owo.ptyd", "id": "code_signing", "status": "granted", "dr_stable": true },
            { "bundle_id": "dev.owo.mux", "id": "documents_folder", "status": "granted", "dr_stable": true }
        ]
    });
    svc.sync_tcc_from_permissions_payload(perm_payload.as_object().ok_or("obj")?);

    let unlocked = svc.dispatch_action(
        "artifact_list",
        serde_json::from_value(json!({"session_id": "tcc-sess-1"}))?,
    )?;
    assert!(unlocked.get("tcc_paused").is_none());
    let titles_after: Vec<String> = unlocked["files"]
        .as_array()
        .ok_or("files array")?
        .iter()
        .filter_map(|v| v.get("title").and_then(Value::as_str).map(str::to_owned))
        .collect();
    assert!(titles_after.iter().any(|t| t == "secret-doc.md"));
    assert!(titles_after.iter().any(|t| t == "global.md"));

    // Verify owo-ptyd service.register wire frame remains strictly < 8,192 B.
    let reg = RegisterParams {
        service_id: PTYD_SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: 4242,
        host_id: None,
        capabilities: vec!["state".to_owned(), "streams".to_owned()],
        abilities: build_ability_manifest(),
        extra: Map::new(),
    };
    let Value::Object(params) = serde_json::to_value(&reg)? else {
        return Err("expected object".into());
    };
    let env = Envelope::Req {
        id: 1,
        method: "service.register".to_owned(),
        params,
    };
    let wire_len = serde_json::to_vec(&env)?.len() + 4;
    assert!(
        wire_len < 8_192,
        "ptyd service.register ({wire_len} B) must stay < 8,192 B"
    );
    assert!(wire_len <= MAX_FRAME_BYTES);
    let _ = TccScopePermission::Granted;
    Ok(())
}

#[test]
fn mux_bridge_unlock_flow_blocks_unstable_dr_then_resumes_after_verified_dr_and_recheck()
-> TestResult {
    let hub = IsolatedHub::start("tcc470-mux-e2e")?;
    let fake_home = hub.root().join("home");
    let docs_repo = fake_home.join("Documents").join("workspace").join("repo");
    fs::create_dir_all(docs_repo.join(".git"))?;

    let apps_dir = hub.root().join("Applications");
    let mux_app = apps_dir.join("OwO Mux.app");
    let bare_authd = hub.root().join("releases/current/libexec/owo-authd");
    fs::create_dir_all(&mux_app)?;
    if let Some(parent) = bare_authd.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&bare_authd, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&bare_authd, fs::Permissions::from_mode(0o700))?;

    let calls_file = hub.root().join("calls");
    let helper = hub.root().join("probe");
    fs::write(
        &helper,
        format!(
            "#!/bin/sh\necho called >> '{}'\necho '{{\"issues\":[{{\"number\":470,\"title\":\"Mux Unlocked\",\"state\":\"OPEN\"}}],\"profiles\":[],\"quota\":null}}'\n",
            calls_file.display()
        ),
    )?;
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700))?;

    let dr_stable_flag = Arc::new(AtomicBool::new(false));
    let (store, _) = AuthStore::open(&hub.root().join("auth.db"))?;
    let mut owner = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    owner.set_startup_perm_audit(false);
    owner.set_workspace_helper(helper, Duration::from_secs(2));
    owner.set_workspace_tcc_home_override(Some(fake_home.clone()));
    owner.set_bundle_auditor(Box::new(ConfigurableDrAuditor {
        stable: Arc::clone(&dr_stable_flag),
    }));
    // Seed initial unstable DR audit for Mux + authd.
    let _ = owner.perm_audit(&PermAuditRequest {
        host_id: None,
        bundle_paths: Some(vec![
            mux_app.to_string_lossy().into_owned(),
            bare_authd.to_string_lossy().into_owned(),
        ]),
        expected_team_id: None,
    })?;
    let mut daemon = AuthDaemon::connect(hub.socket(), Duration::from_secs(5), owner)?;

    let auth_stop = Arc::new(AtomicBool::new(false));
    let auth_sig = Arc::clone(&auth_stop);
    let auth_handle = thread::spawn(move || daemon.run_until(&auth_sig));

    let opened_urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let urls_sink = Arc::clone(&opened_urls);

    let fixture = MuxControlFixture::builder("tcc470-mux-rt")
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(docs_repo.clone())
        .with_runtime_setup(move |rt| {
            rt.set_tcc_home_override(Some(fake_home));
            rt.set_mux_tcc_probe_override(Vec::new());
            rt.set_auto_perm_audit_fallback(false);
            rt.set_permission_url_opener(Arc::new(move |url: &str| {
                if let Ok(mut list) = urls_sink.lock() {
                    list.push(url.to_owned());
                }
                Ok(())
            }));
            Ok(())
        })
        .spawn()?;
    let mux = Arc::clone(fixture.controller());

    let test_res = (|| -> TestResult {
        // 1. Pauses immediately with 0 probe spawns and surfaces latched Documents row for #451 UI.
        until(Duration::from_secs(5), || {
            let Ok(guard) = mux.lock() else {
                return false;
            };
            let guard = guard.runtime();
            let has_paused_msg = guard
                .shell()
                .right_panel()
                .tickets_empty_reason
                .as_deref()
                .is_some_and(|s| s.contains("Documents access paused"));
            let has_latched_row = guard
                .shell()
                .monitor_wire()
                .snapshot()
                .permissions
                .iter()
                .any(|r| r.id == "documents_folder" && r.is_latched_folder());
            has_paused_msg && has_latched_row
        })?;
        assert!(!calls_file.exists());
        {
            let guard = mux.lock().map_err(|_| "mux lock")?;
            assert_eq!(
                guard.runtime().tcc_gate().check_path(&docs_repo).paused_info(),
                Some((
                    TccProtectedFolder::Documents,
                    TccGateBlockReason::DrUnstable
                ))
            );
        }

        // 2. Clicking Unlock Documents Access in Settings -> Auth while DR is unstable stays
        //    DR-blocked (0 spawns, 0 System Settings opens).
        fixture.open_settings_category("auth")?;
        fixture.scroll(720.0, 500.0, 0.0, -300.0)?;
        fixture.click_target("settings_perm_unlock_dev.owo.mux:documents_folder")?;
        until(Duration::from_secs(5), || {
            mux.lock().ok().is_some_and(|g| {
                g.runtime()
                    .shell()
                    .monitor_wire()
                    .snapshot()
                    .active_permission_guide
                    .as_ref()
                    .is_some_and(|guide| guide.dr_blocked)
            })
        })?;
        assert!(!calls_file.exists());
        assert!(opened_urls.lock().map_err(|_| "urls")?.is_empty());

        // 3. Flip DR stable via direct auth.perm_audit over owod.sock, then run Unlock + Re-check:
        dr_stable_flag.store(true, Ordering::SeqCst);
        let audit_args: Map<String, Value> = serde_json::from_value(json!({
            "host_id": "local",
            "bundle_paths": [
                mux_app.to_string_lossy(),
                bare_authd.to_string_lossy()
            ]
        }))?;
        let _ = hub.dispatch_dynamic("auth", "perm_audit", audit_args)?;

        // Wait for permissions.local DR reconciliation to clear dr_blocked on the active guide.
        until(Duration::from_secs(5), || {
            mux.lock().ok().is_some_and(|g| {
                let g = g.runtime();
                g.tcc_gate().dr_stable()
                    && g.shell()
                        .monitor_wire()
                        .snapshot()
                        .active_permission_guide
                        .as_ref()
                        .is_some_and(|guide| !guide.dr_blocked)
            })
        })?;
        assert!(!calls_file.exists());

        // Trigger Re-check (`settings_perm_refresh`) -> unlocks Mux, probes readable docs_repo once,
        // reports `documents_folder: granted` to `owo-authd`, and auto-primes workspace tickets!
        fixture.scroll(720.0, 500.0, 0.0, 300.0)?;
        fixture.click_target("settings_perm_refresh")?;

        until(Duration::from_secs(5), || {
            mux.lock().ok().is_some_and(|g| {
                let g = g.runtime();
                g.shell()
                    .right_panel()
                    .tickets
                    .first()
                    .is_some_and(|t| t.title == "Mux Unlocked")
                    && !g
                        .shell()
                        .monitor_wire()
                        .snapshot()
                        .permissions
                        .iter()
                        .any(|r| r.id == "documents_folder" && r.is_latched_folder())
            })
        })?;
        assert_eq!(fs::read_to_string(&calls_file)?.lines().count(), 1);
        Ok(())
    })();

    fixture.shutdown()?;
    auth_stop.store(true, Ordering::SeqCst);
    auth_handle.join().map_err(|_| "auth panic")??;
    test_res
}
