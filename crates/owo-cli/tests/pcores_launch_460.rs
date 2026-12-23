//! Integration tests for `#460`: `launch.process_type` fail-closed manifest parsing,
//! `Standard` / `Interactive` LaunchAgent plist rendering, and `ProcessType` drift detection
//! and remediation in `owo doctor [--fix]`.

mod common;

use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use owo_cli::daemon_cmd::{
    check_launch_agents_full, render_component_plist, render_owod_plist, CommandOutput, DaemonEnv,
    LaunchctlRunner, OWOD_LAUNCHD_LABEL, PTYD_LAUNCHD_LABEL,
};
use owo_cli::doctor_backup::{
    discover_component_manifests_in_roots, DoctorCheckResult, ProcessType,
};
use owo_cli::rpc_client::RpcError;
use serde_json::{json, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TMP_SEQ.fetch_add(1, Ordering::AcqRel);
        let path = PathBuf::from(format!("/tmp/owo-pcores460-{tag}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct FakeLaunchctl {
    responses: VecDeque<CommandOutput>,
    calls: Vec<Vec<String>>,
}

impl FakeLaunchctl {
    fn new(responses: Vec<CommandOutput>) -> Self {
        Self {
            responses: responses.into(),
            calls: Vec::new(),
        }
    }
}

impl LaunchctlRunner for FakeLaunchctl {
    fn run(&mut self, args: &[String]) -> Result<CommandOutput, RpcError> {
        self.calls.push(args.to_vec());
        Ok(self.responses.pop_front().unwrap_or(CommandOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        }))
    }

    fn check_host_write(&self, plist_dir: &Path) -> Result<(), RpcError> {
        common::assert_sandbox_root(plist_dir)
            .map_err(|err| RpcError::Protocol(format!("unsafe plist dir: {err}")))
    }
}

fn setup_owo_home(root: &Path) -> TestResult {
    for rel in [
        "global",
        "global/db",
        "global/components",
        "global/captures",
        "global/run",
        "global/releases",
        "products",
    ] {
        let dir = root.join(rel);
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn write_json_0600(path: &Path, val: &Value) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec_pretty(val)?)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn write_exec_stub(path: &Path) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, "#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn find_check<'a>(checks: &'a [DoctorCheckResult], id: &str) -> Option<&'a DoctorCheckResult> {
    checks.iter().find(|c| c.id == id)
}

#[test]
fn process_type_parses_all_valid_variants_and_defaults_to_background() -> TestResult {
    let tmp = TempDir::new("parse-valid")?;
    let owo_home = tmp.path().join("owo");
    let prefix = tmp.path().join("prefix");
    fs::create_dir_all(&owo_home)?;

    let cases = [
        ("svc-interactive", Some("Interactive"), ProcessType::Interactive),
        ("svc-standard", Some("Standard"), ProcessType::Standard),
        ("svc-adaptive", Some("Adaptive"), ProcessType::Adaptive),
        ("svc-background", Some("Background"), ProcessType::Background),
        ("svc-default", None, ProcessType::Background),
    ];

    for (svc_id, raw_pt, _) in &cases {
        let mut launch = json!({
            "label": format!("dev.owo.{svc_id}"),
            "bin_rel": format!("libexec/{svc_id}")
        });
        if let Some(pt) = raw_pt {
            if let Some(obj) = launch.as_object_mut() {
                obj.insert("process_type".to_owned(), json!(pt));
            }
        }
        write_json_0600(
            &prefix.join(format!("share/owo/components/{svc_id}.json")),
            &json!({
                "schema_version": 2,
                "service_id": svc_id,
                "version": "2.0.0",
                "launch": launch
            }),
        )?;
    }

    let roots = common::isolated_roots(&owo_home, Some(prefix.clone()));
    let manifests = discover_component_manifests_in_roots(&roots)?;
    let env = DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: tmp.path().join("LaunchAgents"),
        uid: 501,
        owod_bin: prefix.join("bin/owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    };

    for (svc_id, _, expected) in cases {
        let m = manifests
            .iter()
            .find(|m| m.service_id == svc_id)
            .ok_or_else(|| format!("missing discovered manifest for {svc_id}"))?;
        assert_eq!(m.launch_process_type, expected);
        let xml = render_component_plist(&env, m, &prefix.join(format!("libexec/{svc_id}")))?;
        let expected_tag = format!(
            "<key>ProcessType</key>\n  <string>{}</string>",
            expected.as_plist_str()
        );
        assert!(
            xml.contains(&expected_tag),
            "plist for {svc_id} missing expected ProcessType tag '{expected_tag}':\n{xml}"
        );
    }
    Ok(())
}

#[test]
fn process_type_fails_closed_on_invalid_values_and_types() -> TestResult {
    let invalid_values = [
        json!("interactive"),
        json!("Realtime"),
        json!(""),
        json!(null),
        json!(42),
        json!(true),
        json!(["Interactive"]),
    ];

    for (idx, bad_val) in invalid_values.iter().enumerate() {
        let tmp = TempDir::new(&format!("parse-invalid-{idx}"))?;
        let owo_home = tmp.path().join("owo");
        let prefix = tmp.path().join("prefix");
        fs::create_dir_all(&owo_home)?;
        write_json_0600(
            &prefix.join("share/owo/components/bad.json"),
            &json!({
                "schema_version": 2,
                "service_id": "bad",
                "version": "2.0.0",
                "launch": {
                    "label": "dev.owo.bad",
                    "bin_rel": "libexec/owo-bad",
                    "process_type": bad_val
                }
            }),
        )?;

        let roots = common::isolated_roots(&owo_home, Some(prefix));
        let res = discover_component_manifests_in_roots(&roots);
        match res {
            Err(RpcError::InvalidArgument(msg)) => {
                assert!(
                    msg.contains("launch.process_type"),
                    "expected error mentioning launch.process_type for {bad_val}, got: {msg}"
                );
            }
            other => {
                return Err(format!(
                    "expected InvalidArgument for invalid launch.process_type={bad_val}, got: {other:?}"
                )
                .into());
            }
        }
    }
    Ok(())
}

#[test]
fn owod_renders_standard_ptyd_renders_interactive_and_doctor_upgrades_legacy_background(
) -> TestResult {
    let tmp = TempDir::new("doctor-drift")?;
    let owo_home = tmp.path().join("owo");
    let plist_dir = tmp.path().join("LaunchAgents");
    let prefix = tmp.path().join("prefix");
    setup_owo_home(&owo_home)?;
    fs::create_dir_all(&plist_dir)?;
    write_exec_stub(&prefix.join("bin/owod"))?;
    write_exec_stub(&prefix.join("libexec/owo-ptyd"))?;

    // Copy the real workspace `crates/owo-ptyd/owo-component.json` manifest into the staged prefix.
    let workspace_ptyd_manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../owo-ptyd/owo-component.json");
    let raw_ptyd_manifest = fs::read_to_string(&workspace_ptyd_manifest)?;
    let staged_ptyd_manifest = prefix.join("share/owo/components/ptyd.json");
    if let Some(parent) = staged_ptyd_manifest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&staged_ptyd_manifest, raw_ptyd_manifest)?;
    fs::set_permissions(&staged_ptyd_manifest, fs::Permissions::from_mode(0o600))?;

    let env = DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: plist_dir.clone(),
        uid: 501,
        owod_bin: prefix.join("bin/owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    };
    let roots = common::isolated_roots(&owo_home, Some(prefix.clone()));
    let manifests = discover_component_manifests_in_roots(&roots)?;
    let ptyd_manifest = manifests
        .iter()
        .find(|m| m.service_id == "ptyd")
        .ok_or("missing staged ptyd manifest")?;
    assert_eq!(ptyd_manifest.launch_process_type, ProcessType::Interactive);

    let hub_xml = render_owod_plist(&env)?;
    assert!(
        hub_xml.contains("<key>ProcessType</key>\n  <string>Standard</string>"),
        "dev.owo.owod plist must use ProcessType=Standard:\n{hub_xml}"
    );
    assert!(!hub_xml.contains("<string>Background</string>"));

    let ptyd_xml = render_component_plist(&env, ptyd_manifest, &prefix.join("libexec/owo-ptyd"))?;
    assert!(
        ptyd_xml.contains("<key>ProcessType</key>\n  <string>Interactive</string>"),
        "dev.owo.ptyd plist must use ProcessType=Interactive:\n{ptyd_xml}"
    );
    assert!(!ptyd_xml.contains("<string>Background</string>"));

    // Plant legacy Background plists on disk at 0600 for both dev.owo.owod and dev.owo.ptyd.
    let legacy_hub = hub_xml.replace(
        "<key>ProcessType</key>\n  <string>Standard</string>",
        "<key>ProcessType</key>\n  <string>Background</string>",
    );
    let legacy_ptyd = ptyd_xml.replace(
        "<key>ProcessType</key>\n  <string>Interactive</string>",
        "<key>ProcessType</key>\n  <string>Background</string>",
    );
    let ptyd_plist_path = plist_dir.join(format!("{PTYD_LAUNCHD_LABEL}.plist"));
    fs::write(env.plist_path(), &legacy_hub)?;
    fs::set_permissions(env.plist_path(), fs::Permissions::from_mode(0o600))?;
    fs::write(&ptyd_plist_path, &legacy_ptyd)?;
    fs::set_permissions(&ptyd_plist_path, fs::Permissions::from_mode(0o600))?;

    // Check-only mode flags ProcessType drift on both plists without modifying disk.
    let mut check_runner = FakeLaunchctl::new(Vec::new());
    let checks = check_launch_agents_full(&env, &roots, false, &mut check_runner, false);
    let hub_check = find_check(&checks, "launchd.dev.owo.owod.plist")
        .ok_or("missing owod plist doctor check")?;
    assert_eq!(hub_check.status, "failed");
    assert!(
        hub_check.message.contains("ProcessType drifted"),
        "unexpected owod drift message: {}",
        hub_check.message
    );
    let ptyd_check = find_check(&checks, "launchd.dev.owo.ptyd.plist")
        .ok_or("missing ptyd plist doctor check")?;
    assert_eq!(ptyd_check.status, "failed");
    assert!(
        ptyd_check.message.contains("ProcessType drifted"),
        "unexpected ptyd drift message: {}",
        ptyd_check.message
    );

    // --fix upgrades dev.owo.owod (reloaded) and dev.owo.ptyd (disk-only at 0600, no bootout).
    let mut fix_runner = FakeLaunchctl::new(vec![
        CommandOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        },
        CommandOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        },
    ]);
    let fixed = check_launch_agents_full(&env, &roots, true, &mut fix_runner, false);
    assert_eq!(
        find_check(&fixed, "launchd.dev.owo.owod.plist").map(|c| c.status.as_str()),
        Some("fixed"),
        "unexpected owod fix check: {:?}",
        find_check(&fixed, "launchd.dev.owo.owod.plist")
    );
    assert_eq!(
        find_check(&fixed, "launchd.dev.owo.ptyd.plist").map(|c| c.status.as_str()),
        Some("fixed"),
        "unexpected ptyd fix check: {:?}",
        find_check(&fixed, "launchd.dev.owo.ptyd.plist")
    );
    assert!(
        fix_runner
            .calls
            .iter()
            .all(|call| !call.iter().any(|arg| arg.contains(PTYD_LAUNCHD_LABEL))),
        "ProcessType metadata repair on dev.owo.ptyd must not boot out live PTY sessions: {:?}",
        fix_runner.calls
    );

    let upgraded_hub = fs::read_to_string(env.plist_path())?;
    let upgraded_ptyd = fs::read_to_string(&ptyd_plist_path)?;
    assert!(upgraded_hub.contains("<key>ProcessType</key>\n  <string>Standard</string>"));
    assert!(upgraded_ptyd.contains("<key>ProcessType</key>\n  <string>Interactive</string>"));

    // Subsequent check-only pass reports both plists ok.
    let mut verify_runner = FakeLaunchctl::new(Vec::new());
    let rechecked = check_launch_agents_full(&env, &roots, false, &mut verify_runner, false);
    assert_eq!(
        find_check(&rechecked, "launchd.dev.owo.owod.plist").map(|c| c.status.as_str()),
        Some("ok")
    );
    assert_eq!(
        find_check(&rechecked, "launchd.dev.owo.ptyd.plist").map(|c| c.status.as_str()),
        Some("ok")
    );

    Ok(())
}
