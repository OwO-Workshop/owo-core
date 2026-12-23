//! Integration tests for OwO-Workshop/owo-core#451:
//! Unified OwO Mac Permissions checklist, DR & bare-daemon warnings, latched folder-scope
//! `Unlock <Folder> Access`, guided approval walkthroughs, and `items[]` parsing in `OwO Mux`.

use std::error::Error;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_authd::{
    evaluate_dr_stability, AuthConfig, AuthDaemon, AuthError, AuthService, AuthStore,
    BundleAuditEntry, BundleAuditor, BundleSigningInspection, TccStatus,
};
use owo_ctl::{InjectBatchParams, InjectEvent};
use owo_mux::audio_queue::MockAudioBackend;
use owo_mux::clock::ManualClock;
use owo_mux::live_data::{
    classify_mux_tcc_preflight, merge_permission_health_rows, parse_auth_permissions_local,
    parse_permissions_state_entry, validate_system_settings_url,
};
use owo_mux::monitor_wire::{FleetAttention, MonitorAction, MuxTccProbeEntry};
use owo_mux::render_target::MetalOffscreenTarget;
use owo_mux::runtime_bridge::{run_owod_mux_loop, MuxRuntime};
use owo_mux::MonitorOverlay;
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct ControlledAuditor {
    calls: Arc<AtomicUsize>,
    stable: Arc<AtomicBool>,
}

impl BundleAuditor for ControlledAuditor {
    fn audit_bundle(
        &self,
        bundle_path: &Path,
        expected_team_id: Option<&str>,
    ) -> Result<BundleAuditEntry, AuthError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        let is_stable = self.stable.load(Ordering::Acquire);
        let inspection = if is_stable {
            BundleSigningInspection {
                bundle_id: "dev.owo.mux".to_owned(),
                signature_valid: true,
                validity_status: 0,
                is_adhoc: false,
                signing_identifier: Some("dev.owo.mux".to_owned()),
                team_identifier: Some("AB12CD34EF".to_owned()),
                cdhash_bytes: Some(vec![0x11, 0x22, 0x33, 0x44]),
                designated_requirement: Some(
                    "identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"AB12CD34EF\""
                        .to_owned(),
                ),
            }
        } else {
            BundleSigningInspection {
                bundle_id: "dev.owo.mux".to_owned(),
                signature_valid: true,
                validity_status: 0,
                is_adhoc: true,
                signing_identifier: Some("dev.owo.mux".to_owned()),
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

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let dl = Instant::now() + timeout;
    while Instant::now() < dl {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    pred()
}

#[test]
fn items_schema_merge_dr_banners_latched_folders_and_why_copy() -> TestResult {
    // 1. Validate strict System Settings deep-link boundary (positive + negative cases).
    assert!(validate_system_settings_url(
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
    )
    .is_ok());
    assert!(validate_system_settings_url("https://evil.example/phish").is_err());
    assert!(validate_system_settings_url("file:///etc/passwd").is_err());
    assert!(validate_system_settings_url("x-apple.systempreferences:").is_err());
    assert!(validate_system_settings_url(
        "x-apple.systempreferences:com.apple.preference.security?Privacy\nopen"
    )
    .is_err());

    // 2. Non-prompting Mux TCC preflight classifier never fabricates false-positive missing alerts.
    assert!(classify_mux_tcc_preflight(2, false, false).is_empty());
    let observed = classify_mux_tcc_preflight(0, true, false);
    assert_eq!(observed.len(), 2);
    assert_eq!(observed[0].permission, "input_monitoring");
    assert_eq!(observed[0].status, "granted");
    assert_eq!(observed[1].permission, "accessibility");
    assert_eq!(observed[1].status, "granted");

    // 3. Unify `auth:permissions.local` (`items[]`, DR drift, bare-daemon warning, latched folder)
    //    with `hw:permissions` (`items[]`) without duplicating `input_monitoring`.
    let hw_payload = json!({
        "schema_version": 1,
        "items": [
            {
                "id": "input_monitoring",
                "label": "Input Monitoring",
                "required": true,
                "status": "denied",
                "requires_restart": true
            }
        ]
    });
    let auth_payload = json!({
        "schema_version": 1,
        "host_id": "local",
        "items": [
            {
                "bundle_id": "dev.owo.hw-broker",
                "id": "input_monitoring",
                "status": "denied",
                "dr_stable": true
            },
            {
                "bundle_id": "dev.owo.speak",
                "id": "microphone",
                "status": "granted",
                "dr_stable": true
            },
            {
                "bundle_id": "dev.owo.mux",
                "id": "code_signing",
                "status": "denied",
                "dr_stable": false,
                "dr_fingerprint": "cdhash:deadbeef"
            },
            {
                "bundle_id": "dev.owo.ptyd",
                "id": "code_signing",
                "status": "denied",
                "dr_stable": false,
                "dr_fingerprint": "cdhash:feedface",
                "target_kind": "daemon"
            },
            {
                "bundle_id": "dev.owo.mux",
                "id": "documents_folder",
                "status": "paused",
                "latched": true,
                "dr_stable": true
            }
        ]
    });

    let hw_rows = parse_permissions_state_entry(
        "hw",
        hw_payload.as_object().ok_or("hw payload object")?,
    );
    let auth_rows = parse_auth_permissions_local(
        auth_payload.as_object().ok_or("auth payload object")?,
    );
    let merged = merge_permission_health_rows(&auth_rows, &hw_rows);
    assert_eq!(
        merged.len(),
        5,
        "hw:permissions and auth:permissions.local must deduplicate input_monitoring"
    );
    let hw_merged = merged
        .iter()
        .find(|r| r.bundle_id == "dev.owo.hw-broker" && r.id == "input_monitoring")
        .ok_or("missing merged hw input_monitoring row")?;
    assert!(hw_merged.from_service_permissions);
    assert!(hw_merged.from_auth_registry);
    assert!(hw_merged.requires_restart);

    // 4. Apply live StateTable deltas to MuxRuntime and inspect BOTH ⌘M Health and Settings -> Auth.
    let mut rt = MuxRuntime::new(
        ManualClock::new(10_000),
        MetalOffscreenTarget::new()?,
        MockAudioBackend::default(),
        false,
    )?;
    rt.apply_state_delta(Some("hw"), "permissions", false, hw_payload.as_object());
    rt.apply_state_delta(
        Some("auth"),
        "permissions.local",
        false,
        auth_payload.as_object(),
    );
    assert_eq!(
        rt.shell().monitor_wire().snapshot().fleet_attention(),
        FleetAttention::Critical
    );
    assert_eq!(
        rt.shell()
            .monitor_wire()
            .snapshot()
            .bare_daemon_dr_warning_names(),
        vec!["owo-ptyd".to_owned()]
    );
    assert_eq!(
        rt.shell()
            .monitor_wire()
            .snapshot()
            .app_bundle_dr_warning_names(),
        vec!["OwO Mux".to_owned()]
    );

    // Render ⌘M System Health scrolled to the bottom so the Mac Permissions section is visible.
    let _ = rt.shell_mut().monitor_wire_mut().on_cmd_m(false);
    assert_eq!(rt.shell().monitor_wire().mode(), MonitorOverlay::Monitor);
    let _ = rt.shell_mut().build_scene(1440, 900, 1.0, 10_100)?;
    let max_off = rt.shell().monitor_wire().max_monitor_scroll_offset();
    let _ = rt.shell_mut().monitor_wire_mut().scroll_monitor_by(max_off);
    let (mon_scene, mon_rects) = rt.shell_mut().build_scene(1440, 900, 1.0, 10_200)?;

    assert!(mon_scene
        .quads
        .iter()
        .any(|q| q.id == "monitor_perm_dr_banner"));
    assert!(mon_scene
        .quads
        .iter()
        .any(|q| q.id == "monitor_perm_latch_banner"));
    assert!(mon_scene
        .texts
        .iter()
        .any(|t| t.text.contains("BARE-DAEMON DR WARNING") && t.text.contains("owo-ptyd")));
    assert!(mon_scene
        .texts
        .iter()
        .any(|t| t.text.contains("Lets OwO Speak capture voice dictation")));
    assert!(mon_rects
        .iter()
        .any(|r| r.id == "monitor_perm_unlock_dev.owo.mux:documents_folder"));
    assert!(mon_rects.iter().any(|r| r.id == "monitor_perm_audit"));
    assert!(mon_rects.iter().any(|r| r.id == "monitor_perm_refresh"));

    // Render Settings -> Auth (`auth.mac_permissions` checklist card).
    rt.shell_mut().monitor_wire_mut().close();
    rt.shell_mut().settings_mut().is_open = true;
    rt.shell_mut().settings_mut().select_category("auth");
    let (set_scene, set_rects) = rt.shell_mut().build_scene(1440, 900, 1.0, 10_300)?;
    assert!(set_scene
        .quads
        .iter()
        .any(|q| q.id == "settings_perm_dr_banner"));
    assert!(set_scene
        .quads
        .iter()
        .any(|q| q.id == "settings_perm_latch_banner"));
    assert!(set_rects
        .iter()
        .any(|r| r.id == "settings_perm_unlock_dev.owo.mux:documents_folder"));
    assert!(set_rects.iter().any(|r| r.id == "settings_perm_audit"));
    assert!(set_rects.iter().any(|r| r.id == "settings_perm_refresh"));
    assert!(set_scene
        .texts
        .iter()
        .any(|t| t.text.contains("Lets OwO Macros and OwO Hardware read global hotkeys")));

    // Click Settings Audit DR + Unlock Documents Access and verify exact MonitorActions queued.
    let _ = rt.inject(&InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("settings_perm_audit".into()),
                meta: false,
            },
            InjectEvent::PointerClick {
                x: 0.0,
                y: 0.0,
                button: Some("left".into()),
                count: 1,
                target_id: Some("settings_perm_unlock_dev.owo.mux:documents_folder".into()),
                meta: false,
            },
        ],
        extra: Map::new(),
    })?;
    let queued = rt.shell_mut().take_monitor_actions();
    assert_eq!(
        queued,
        vec![
            MonitorAction::AuditPermissions,
            MonitorAction::UnlockFolderScope {
                bundle_id: "dev.owo.mux".into(),
                permission: "documents_folder".into(),
                folder_label: "Documents".into(),
            },
        ]
    );
    Ok(())
}

#[test]
fn live_owod_authd_mux_perm_report_list_audit_guide_and_deep_link() -> TestResult {
    let root = std::env::temp_dir().join(format!("owo-mux-451-live-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let res = (|| -> TestResult {
        let socket = root.join("owod.sock");
        let mut server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;

        let (store, _) = AuthStore::open(&root.join("authd.db"))?;
        let mut owner = AuthService::new(store, owo_authd::MemoryKeychainBackend::new(), AuthConfig::default());
        owner.perm_report(owo_authd::PermReportRequest {
            host_id: Some("local".into()),
            bundle_id: "dev.owo.speak".into(),
            permission: Some("microphone".into()),
            status: Some(TccStatus::Denied),
            permissions: None,
        })?;
        let audit_calls = Arc::new(AtomicUsize::new(0));
        let audit_stable = Arc::new(AtomicBool::new(false));
        owner.set_bundle_auditor(Box::new(ControlledAuditor {
            calls: Arc::clone(&audit_calls),
            stable: Arc::clone(&audit_stable),
        }));
        let mut daemon = AuthDaemon::connect(&socket, Duration::from_secs(2), owner)?;
        let auth_stop = Arc::new(AtomicBool::new(false));
        let auth_sig = Arc::clone(&auth_stop);
        let auth_h = thread::spawn(move || daemon.run_until(&auth_sig));

        let opened_urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let opened_cap = Arc::clone(&opened_urls);
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(20_000),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::default(),
            false,
            Some(root.clone()),
        )?;
        rt.set_permission_url_opener(Arc::new(move |url| {
            if let Ok(mut guard) = opened_cap.lock() {
                guard.push(url.to_owned());
            }
            Ok(())
        }));
        rt.set_mux_tcc_probe_override(vec![MuxTccProbeEntry {
            permission: "notifications".into(),
            status: "granted".into(),
        }]);
        let shared_rt = Arc::new(Mutex::new(rt));
        let mux_stop = Arc::new(AtomicBool::new(false));
        let mux_sig = Arc::clone(&mux_stop);
        let mux_sock = socket.clone();
        let mux_rt = Arc::clone(&shared_rt);
        let mux_h = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_sig));

        // 1. Wait for startup `auth.perm_report` (dev.owo.mux:notifications) AND `auth:permissions.local`
        //    to hydrate both `dev.owo.speak:microphone` and `dev.owo.mux:notifications`.
        let hydrated = wait_until(Duration::from_secs(5), || {
            shared_rt.lock().ok().is_some_and(|g| {
                let perms = &g.shell().monitor_wire().snapshot().permissions;
                perms
                    .iter()
                    .any(|p| p.bundle_id == "dev.owo.speak" && p.id == "microphone" && p.status == "denied")
                    && perms
                        .iter()
                        .any(|p| p.bundle_id == "dev.owo.mux" && p.id == "notifications" && p.status == "granted")
            })
        });
        assert!(
            hydrated,
            "expected Mux startup auth.perm_report + auth:permissions.local hydration"
        );

        // 2. Click "Open Settings" on OwO Speak Microphone from Settings -> Auth.
        {
            let mut g = shared_rt.lock().map_err(|_| "rt poisoned")?;
            g.shell_mut().settings_mut().is_open = true;
            g.shell_mut().settings_mut().select_category("auth");
            let _ = g.inject(&InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("settings_perm_guide_dev.owo.speak:microphone".into()),
                    meta: false,
                }],
                extra: Map::new(),
            })?;
        }

        // Verify `auth.perm_guide` opened the exact System Settings deep link and populated walkthrough.
        let guide_ready = wait_until(Duration::from_secs(4), || {
            shared_rt.lock().ok().is_some_and(|g| {
                g.shell()
                    .settings()
                    .active_permission_guide()
                    .is_some_and(|guide| {
                        guide.bundle_id == "dev.owo.speak"
                            && guide.permission == "microphone"
                            && !guide.steps.is_empty()
                    })
            })
        });
        assert!(guide_ready, "expected auth.perm_guide walkthrough in Settings");
        let urls = opened_urls.lock().map_err(|_| "urls poisoned")?.clone();
        assert_eq!(
            urls,
            vec![
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
                    .to_owned()
            ]
        );

        // Verify walkthrough panel renders in Settings scene.
        {
            let mut g = shared_rt.lock().map_err(|_| "rt poisoned")?;
            let (scene, rects) = g.shell_mut().build_scene(1440, 900, 1.0, 20_500)?;
            assert!(scene
                .quads
                .iter()
                .any(|q| q.id == "settings_perm_guide_panel"));
            assert!(rects.iter().any(|r| r.id == "settings_perm_open_url"));
            assert!(rects.iter().any(|r| r.id == "settings_perm_guide_close"));
        }

        // 3. Grant Speak Microphone via owod `auth.perm_report` and verify live update clears alert
        //    and flips walkthrough status_note to granted!
        let mut cli = owo_cli::rpc_client::RpcClient::connect(&socket, Duration::from_secs(2))?;
        let grant_args: Map<String, Value> = serde_json::from_value(json!({
            "host_id": "local",
            "bundle_id": "dev.owo.speak",
            "permission": "microphone",
            "status": "granted"
        }))?;
        let _ = cli.dispatch_dynamic("auth", "perm_report", grant_args, None)?;

        let granted_live = wait_until(Duration::from_secs(4), || {
            shared_rt.lock().ok().is_some_and(|g| {
                let perms = &g.shell().monitor_wire().snapshot().permissions;
                let mic_ok = perms.iter().any(|p| {
                    p.bundle_id == "dev.owo.speak"
                        && p.id == "microphone"
                        && p.status == "granted"
                });
                let note_ok = g
                    .shell()
                    .monitor_wire()
                    .snapshot()
                    .active_permission_guide
                    .as_ref()
                    .and_then(|guide| guide.status_note.as_deref())
                    .is_some_and(|n| n.contains("granted"));
                mic_ok && note_ok
            })
        });
        assert!(
            granted_live,
            "expected live permissions.local update to flip microphone row + walkthrough to granted"
        );

        mux_stop.store(true, Ordering::Release);
        auth_stop.store(true, Ordering::Release);
        let _ = mux_h.join();
        let _ = auth_h.join();
        server.stop();
        Ok(())
    })();
    let _ = fs::remove_dir_all(&root);
    res
}

#[test]
fn unlock_folder_scope_verifies_dr_first_then_guides_and_clears_latch_on_grant() -> TestResult {
    let root = std::env::temp_dir().join(format!("owo-mux-451-unlock-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let res = (|| -> TestResult {
        let socket = root.join("owod.sock");
        let mut server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;

        let (store, _) = AuthStore::open(&root.join("authd.db"))?;
        let mut owner = AuthService::new(store, owo_authd::MemoryKeychainBackend::new(), AuthConfig::default());
        let audit_calls = Arc::new(AtomicUsize::new(0));
        let audit_stable = Arc::new(AtomicBool::new(false));
        owner.set_bundle_auditor(Box::new(ControlledAuditor {
            calls: Arc::clone(&audit_calls),
            stable: Arc::clone(&audit_stable),
        }));
        let mut daemon = AuthDaemon::connect(&socket, Duration::from_secs(2), owner)?;
        let auth_stop = Arc::new(AtomicBool::new(false));
        let auth_sig = Arc::clone(&auth_stop);
        let auth_h = thread::spawn(move || daemon.run_until(&auth_sig));

        let opened_urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let opened_cap = Arc::clone(&opened_urls);
        let mut rt = MuxRuntime::new_live(
            ManualClock::new(30_000),
            MetalOffscreenTarget::new()?,
            MockAudioBackend::default(),
            false,
            Some(root.clone()),
        )?;
        rt.set_permission_url_opener(Arc::new(move |url| {
            if let Ok(mut guard) = opened_cap.lock() {
                guard.push(url.to_owned());
            }
            Ok(())
        }));
        rt.set_mux_tcc_probe_override(Vec::new());
        let shared_rt = Arc::new(Mutex::new(rt));
        let mux_stop = Arc::new(AtomicBool::new(false));
        let mux_sig = Arc::clone(&mux_stop);
        let mux_sock = socket.clone();
        let mux_rt = Arc::clone(&shared_rt);
        let mux_h = thread::spawn(move || run_owod_mux_loop(&mux_sock, mux_rt, mux_sig));

        // Wait for authd to be seen online by Mux.
        let ready = wait_until(Duration::from_secs(4), || {
            shared_rt.lock().ok().is_some_and(|g| {
                g.shell()
                    .monitor_wire()
                    .snapshot()
                    .daemons
                    .iter()
                    .any(|d| d.name == "owo-authd" && d.online)
            })
        });
        assert!(ready, "expected owo-authd online in Mux");

        // Case A: Latched Documents folder + unstable DR -> clicking Unlock MUST block on DR
        //         and open ZERO System Settings URLs!
        let unstable_latched = json!({
            "schema_version": 1,
            "host_id": "local",
            "items": [
                {
                    "bundle_id": "dev.owo.mux",
                    "id": "code_signing",
                    "status": "denied",
                    "dr_stable": false,
                    "dr_fingerprint": "cdhash:deadbeef"
                },
                {
                    "bundle_id": "dev.owo.mux",
                    "id": "documents_folder",
                    "status": "paused",
                    "latched": true,
                    "dr_stable": false
                }
            ]
        });
        {
            let mut g = shared_rt.lock().map_err(|_| "rt poisoned")?;
            g.apply_state_delta(
                Some("auth"),
                "permissions.local",
                false,
                unstable_latched.as_object(),
            );
            g.shell_mut().settings_mut().is_open = true;
            g.shell_mut().settings_mut().select_category("auth");
            let _ = g.inject(&InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("settings_perm_unlock_dev.owo.mux:documents_folder".into()),
                    meta: false,
                }],
                extra: Map::new(),
            })?;
        }
        let dr_blocked = wait_until(Duration::from_secs(4), || {
            shared_rt.lock().ok().is_some_and(|g| {
                g.shell()
                    .monitor_wire()
                    .snapshot()
                    .active_permission_guide
                    .as_ref()
                    .is_some_and(|guide| {
                        guide.dr_blocked && guide.unlock_folder.as_deref() == Some("Documents")
                    })
            })
        });
        assert!(dr_blocked, "unlock must fail closed when DR is unstable");
        assert!(
            opened_urls.lock().map_err(|_| "urls poisoned")?.is_empty(),
            "unstable DR must never open System Settings URL"
        );

        // Case B: Healthy DR + latched Documents folder -> clicking Unlock verifies DR via
        //         `auth.perm_audit`, opens verified Privacy_FilesAndFolders deep link, and clears
        //         the latch once `documents_folder` transitions to `granted`!
        audit_stable.store(true, Ordering::Release);
        let healthy_latched = json!({
            "schema_version": 1,
            "host_id": "local",
            "items": [
                {
                    "bundle_id": "dev.owo.mux",
                    "id": "code_signing",
                    "status": "granted",
                    "dr_stable": true,
                    "dr_fingerprint": "sha256:stable"
                },
                {
                    "bundle_id": "dev.owo.mux",
                    "id": "documents_folder",
                    "status": "paused",
                    "latched": true,
                    "dr_stable": true
                }
            ]
        });
        {
            let mut g = shared_rt.lock().map_err(|_| "rt poisoned")?;
            g.apply_state_delta(
                Some("auth"),
                "permissions.local",
                false,
                healthy_latched.as_object(),
            );
            let _ = g.inject(&InjectBatchParams {
                surface: Some("mux".into()),
                events: vec![InjectEvent::PointerClick {
                    x: 0.0,
                    y: 0.0,
                    button: Some("left".into()),
                    count: 1,
                    target_id: Some("settings_perm_unlock_dev.owo.mux:documents_folder".into()),
                    meta: false,
                }],
                extra: Map::new(),
            })?;
        }
        let unlocked_guide = wait_until(Duration::from_secs(4), || {
            shared_rt.lock().ok().is_some_and(|g| {
                g.shell()
                    .monitor_wire()
                    .snapshot()
                    .active_permission_guide
                    .as_ref()
                    .is_some_and(|guide| {
                        !guide.dr_blocked
                            && guide.unlock_folder.as_deref() == Some("Documents")
                            && guide.settings_url.contains("Privacy_FilesAndFolders")
                    })
            })
        });
        assert!(
            unlocked_guide,
            "expected healthy DR unlock to open Files & Folders guided walkthrough"
        );
        let urls = opened_urls.lock().map_err(|_| "urls poisoned")?.clone();
        assert_eq!(
            urls,
            vec![
                "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders"
                    .to_owned()
            ]
        );

        // Once granted in `permissions.local`, the latch clears and walkthrough confirms resume.
        let granted_folder = json!({
            "schema_version": 1,
            "host_id": "local",
            "items": [
                {
                    "bundle_id": "dev.owo.mux",
                    "id": "code_signing",
                    "status": "granted",
                    "dr_stable": true,
                    "dr_fingerprint": "sha256:stable"
                },
                {
                    "bundle_id": "dev.owo.mux",
                    "id": "documents_folder",
                    "status": "granted",
                    "latched": false,
                    "dr_stable": true
                }
            ]
        });
        {
            let mut g = shared_rt.lock().map_err(|_| "rt poisoned")?;
            g.apply_state_delta(
                Some("auth"),
                "permissions.local",
                false,
                granted_folder.as_object(),
            );
            assert!(
                g.shell()
                    .monitor_wire()
                    .snapshot()
                    .latched_folder_rows()
                    .is_empty(),
                "latched folder must clear once granted"
            );
            let note = g
                .shell()
                .monitor_wire()
                .snapshot()
                .active_permission_guide
                .as_ref()
                .and_then(|guide| guide.status_note.as_deref())
                .unwrap_or("");
            assert!(
                note.contains("latch cleared"),
                "walkthrough status note should confirm latch cleared; got '{note}'"
            );
        }

        mux_stop.store(true, Ordering::Release);
        auth_stop.store(true, Ordering::Release);
        let _ = mux_h.join();
        let _ = auth_h.join();
        server.stop();
        Ok(())
    })();
    let _ = fs::remove_dir_all(&root);
    res
}
