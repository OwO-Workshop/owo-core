mod common;

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_cli::daemon_cmd::{
    check_launch_agents_full, derive_prefix_from_bin, execute_daemon_with_roots, parse_daemon_args,
    render_component_plist, render_owod_plist, render_updater_check_plist,
    resolve_canonical_owo_bin, resolve_launchd_path, resolve_launchd_path_with_owo_home,
    resolve_ptyd_helper_bundle_bin, CommandOutput, DaemonAction, DaemonEnv, LaunchctlRunner,
    BUDDY_BUNDLE_ID, LEGACY_CONTROL_UI_LABEL, MUX_APP_BUNDLE_NAME, MUX_BUNDLE_ID,
    OWOD_LAUNCHD_LABEL, PTYD_LAUNCHD_LABEL, PTY_HELPER_APP_NAME, PTY_HELPER_BUNDLE_ID,
    UPDATER_CHECK_LAUNCHD_LABEL, UPDATER_ENV_FILENAME, UPDATER_LAUNCHD_LABEL,
};
use owo_cli::doctor_backup::{
    check_app_launch_env, discover_component_manifests_in_roots, extract_dr_subject_ou,
    is_valid_settings_url, parse_codesign_output, parse_ps_output, resolve_live_pid_executable,
    run_command_probe_bounded, run_doctor_with_host, run_doctor_with_roots, CodesignInfo,
    CommandProbeOutput, DoctorCheckResult, DoctorHostContext, HostInspector, LiveExecutablePath,
    ManifestDiscoveryRoots, ProcessType, RunningProcess,
};
use owo_cli::rpc_client::RpcError;
use owo_ctl::{
    CtlServerSession, CtlUnixListener, Envelope, ErrorObject, HelloSnapshot, ServerConfig,
    ServiceCallParams, ThemePreset,
};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static SEQ: AtomicU64 = AtomicU64::new(1);

struct ScopedDir(PathBuf);

impl ScopedDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = PathBuf::from(format!(
            "/tmp/owo384-{tag}-{}-{}-{n}",
            std::process::id(),
            nanos % 100_000
        ));
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScopedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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

fn write_exec_script(path: &Path, body: &str) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn write_json_0600(path: &Path, val: &Value) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    fs::write(path, serde_json::to_vec_pretty(val)?)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

struct FakeLaunchctl {
    calls: Vec<Vec<String>>,
    responses: VecDeque<CommandOutput>,
}

impl FakeLaunchctl {
    fn new(responses: Vec<CommandOutput>) -> Self {
        Self {
            calls: Vec::new(),
            responses: responses.into(),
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

#[derive(Default)]
struct FakeHostInspector {
    codesign: BTreeMap<PathBuf, CodesignInfo>,
    default_codesign: Option<CodesignInfo>,
    processes: Vec<RunningProcess>,
    bundle_versions: BTreeMap<PathBuf, String>,
    opened_urls: Vec<String>,
    open_url_error: Option<String>,
    command_calls: Vec<(PathBuf, Vec<String>)>,
    command_responses: VecDeque<CommandProbeOutput>,
    use_real_command_runner: bool,
    owo_home: PathBuf,
    socket_path: PathBuf,
}

impl FakeHostInspector {
    fn valid_apple(id: &str, team: &str) -> CodesignInfo {
        CodesignInfo {
            valid: true,
            is_adhoc: false,
            identifier: Some(id.to_owned()),
            team_id: Some(team.to_owned()),
            hardened_runtime: true,
            designated_requirement: Some(format!(
                "identifier \"{id}\" and anchor apple generic and certificate leaf[subject.OU] = \"{team}\""
            )),
            detail: "valid".to_owned(),
        }
    }
}

impl HostInspector for FakeHostInspector {
    fn inspect_codesign(&mut self, target: &Path) -> Result<CodesignInfo, RpcError> {
        if let Some(info) = self.codesign.get(target) {
            return Ok(info.clone());
        }
        if let Some(ref def) = self.default_codesign {
            return Ok(def.clone());
        }
        Ok(Self::valid_apple("dev.owo.test", "TEAM123456"))
    }

    fn list_processes(&mut self) -> Result<Vec<RunningProcess>, RpcError> {
        Ok(self.processes.clone())
    }

    fn read_bundle_version(&mut self, app_bundle: &Path) -> Result<Option<String>, RpcError> {
        Ok(self.bundle_versions.get(app_bundle).cloned())
    }

    fn open_settings_url(&mut self, url: &str) -> Result<(), RpcError> {
        if let Some(ref err) = self.open_url_error {
            return Err(RpcError::Protocol(err.clone()));
        }
        self.opened_urls.push(url.to_owned());
        Ok(())
    }

    fn run_command_probe(
        &mut self,
        bin_path: &Path,
        args: &[String],
        timeout: Duration,
        max_output_bytes: usize,
    ) -> Result<CommandProbeOutput, RpcError> {
        self.command_calls
            .push((bin_path.to_path_buf(), args.to_vec()));
        if self.use_real_command_runner {
            return run_command_probe_bounded(
                bin_path,
                args,
                &self.owo_home,
                &self.socket_path,
                timeout,
                max_output_bytes,
            );
        }
        Ok(self
            .command_responses
            .pop_front()
            .unwrap_or(CommandProbeOutput {
                exit_code: Some(0),
                timed_out: false,
                stdout: String::new(),
                stderr: String::new(),
                truncated: false,
            }))
    }
}

fn find_check<'a>(checks: &'a [DoctorCheckResult], id: &str) -> Option<&'a DoctorCheckResult> {
    checks.iter().find(|c| c.id == id)
}

#[test]
fn launchd_plists_emit_associated_bundle_identifiers_and_preserve_updater_env() -> TestResult {
    let tmp = ScopedDir::new("assoc-updater")?;
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;
    let plist_dir = tmp.path().join("LaunchAgents");
    fs::create_dir_all(&plist_dir)?;
    let prefix = tmp.path().join("prefix");
    fs::create_dir_all(prefix.join("libexec"))?;
    fs::create_dir_all(prefix.join("share/owo/components"))?;

    let env = DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: plist_dir.clone(),
        uid: 501,
        owod_bin: owo_home.join("global/releases/current/bin/owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    };

    // 1. Hub plist emits AssociatedBundleIdentifiers with dev.owo.mux.
    let hub_xml = render_owod_plist(&env)?;
    assert!(
        hub_xml.contains("<key>AssociatedBundleIdentifiers</key>"),
        "hub plist missing AssociatedBundleIdentifiers:\n{hub_xml}"
    );
    assert!(
        hub_xml.contains(&format!("<string>{MUX_BUNDLE_ID}</string>")),
        "hub plist missing {MUX_BUNDLE_ID}:\n{hub_xml}"
    );

    // 2. buddyd emits both dev.owo.mux and dev.owo.buddy; ptyd emits dev.owo.mux.
    write_json_0600(
        &prefix.join("share/owo/components/buddy.json"),
        &json!({
            "schema_version": 2,
            "service_id": "buddy",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.buddyd",
                "bin_rel": "libexec/owo-buddyd",
                "associated_bundle_identifiers": ["dev.owo.mux", "dev.owo.buddy"]
            }
        }),
    )?;
    write_json_0600(
        &prefix.join("share/owo/components/ptyd.json"),
        &json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.ptyd",
                "bin_rel": "libexec/owo-ptyd"
            }
        }),
    )?;
    write_json_0600(
        &prefix.join("share/owo/components/updater.json"),
        &json!({
            "schema_version": 2,
            "service_id": "updater",
            "version": "2.0.0",
            "launch": {
                "label": UPDATER_LAUNCHD_LABEL,
                "bin_rel": "libexec/owo-updater"
            }
        }),
    )?;

    // 3. Persist signing/toolchain env (including >1024B PATH) in $OWO_HOME/global/updater-env.json.
    let long_path = (0..40)
        .map(|i| format!("/tmp/owo384-tool-dir-{i:02}/subdir/bin"))
        .collect::<Vec<_>>()
        .join(":");
    assert!(long_path.len() > 1024);
    let updater_env_path = owo_home.join("global").join(UPDATER_ENV_FILENAME);
    write_json_0600(
        &updater_env_path,
        &json!({
            "OWO_CODESIGN_IDENTITY": "Developer ID Application: OwO Test (TEAM123456)",
            "OWO_TEAM_ID": "TEAM123456",
            "CARGO_HOME": "/tmp/owo384-cargo",
            "RUSTUP_HOME": "/tmp/owo384-rustup",
            "PATH": format!("/tmp/owo384-cargo/bin:{long_path}:/usr/bin")
        }),
    )?;

    let roots = common::isolated_roots(&owo_home, Some(prefix.clone()));
    let manifests = discover_component_manifests_in_roots(&roots)?;
    let buddy = manifests
        .iter()
        .find(|m| m.service_id == "buddy")
        .ok_or("missing buddy manifest")?;
    let buddy_xml = render_component_plist(&env, buddy, &prefix.join("libexec/owo-buddyd"))?;
    assert!(buddy_xml.contains("<key>AssociatedBundleIdentifiers</key>"));
    assert!(buddy_xml.contains(&format!("<string>{MUX_BUNDLE_ID}</string>")));
    assert!(buddy_xml.contains(&format!("<string>{BUDDY_BUNDLE_ID}</string>")));

    let ptyd = manifests
        .iter()
        .find(|m| m.service_id == "ptyd")
        .ok_or("missing ptyd manifest")?;
    let ptyd_xml = render_component_plist(&env, ptyd, &prefix.join("libexec/owo-ptyd"))?;
    assert!(ptyd_xml.contains(&format!("<string>{MUX_BUNDLE_ID}</string>")));
    assert!(!ptyd_xml.contains(&format!("<string>{BUDDY_BUNDLE_ID}</string>")));

    let updater = manifests
        .iter()
        .find(|m| m.service_id == "updater")
        .ok_or("missing updater manifest")?;
    let updater_xml = render_component_plist(&env, updater, &prefix.join("libexec/owo-updater"))?;
    assert!(
        updater_xml.contains("Developer ID Application: OwO Test (TEAM123456)"),
        "updater plist lost OWO_CODESIGN_IDENTITY:\n{updater_xml}"
    );
    assert!(updater_xml.contains("<key>CARGO_HOME</key>\n    <string>/tmp/owo384-cargo</string>"));
    assert!(updater_xml.contains("<key>RUSTUP_HOME</key>\n    <string>/tmp/owo384-rustup</string>"));
    assert!(updater_xml.contains("/tmp/owo384-cargo/bin"));
    assert!(updater_xml.contains("<key>AbandonProcessGroup</key>\n  <true/>"));
    assert!(updater_xml.contains("<key>OWO_UPDATER_EXEC</key>"));

    // 4. Nested {"env": {...}} format in updater-env.json also works.
    write_json_0600(
        &updater_env_path,
        &json!({
            "env": {
                "OWO_DEV_CERT": "Apple Development: OwO (TEAM999999)",
                "CARGO_HOME": "/tmp/owo384-nested-cargo"
            }
        }),
    )?;
    let updater_nested =
        render_component_plist(&env, updater, &prefix.join("libexec/owo-updater"))?;
    assert!(updater_nested.contains("Apple Development: OwO (TEAM999999)"));
    assert!(updater_nested.contains("/tmp/owo384-nested-cargo"));

    // 5. Fallback: if updater-env.json is absent, existing dev.owo.updater.plist signing vars survive.
    fs::remove_file(&updater_env_path)?;
    fs::write(plist_dir.join("dev.owo.updater.plist"), &updater_nested)?;
    fs::set_permissions(
        plist_dir.join("dev.owo.updater.plist"),
        fs::Permissions::from_mode(0o600),
    )?;
    let preserved = render_component_plist(&env, updater, &prefix.join("libexec/owo-updater"))?;
    assert!(
        preserved.contains("Apple Development: OwO (TEAM999999)"),
        "fallback should preserve OWO_DEV_CERT from existing updater plist:\n{preserved}"
    );

    // 6. Security: symlinked updater-env.json and symlinked fallback dev.owo.updater.plist fail closed.
    let target = tmp.path().join("elsewhere.json");
    fs::write(&target, r#"{"OWO_DEV_CERT":"bad"}"#)?;
    symlink(&target, &updater_env_path)?;
    assert!(render_component_plist(&env, updater, &prefix.join("libexec/owo-updater")).is_err());
    fs::remove_file(&updater_env_path)?;
    fs::remove_file(plist_dir.join("dev.owo.updater.plist"))?;
    symlink(&target, plist_dir.join("dev.owo.updater.plist"))?;
    assert!(render_component_plist(&env, updater, &prefix.join("libexec/owo-updater")).is_err());

    Ok(())
}

#[test]
fn resolve_launchd_path_always_merges_required_dirs_and_derive_prefix_handles_releases() {
    let home = Path::new("/tmp/owo-fake-home");
    let owo_home = Path::new("/tmp/owo-custom-root");
    let brew = concat!("/", "opt", "/homebrew");

    // Minimal non-login PATH (/usr/bin:/bin) MUST still include releases/current/bin,
    // $HOMEBREW_PREFIX/bin, /usr/local/bin, $HOME/.local/bin, and system dirs.
    let merged = resolve_launchd_path_with_owo_home(
        Some(OsStr::new("/usr/bin:/bin")),
        Some(OsStr::new(brew)),
        home,
        owo_home,
    );
    let parts: Vec<&str> = merged.split(':').collect();
    assert_eq!(parts[0], "/tmp/owo-custom-root/global/releases/current/bin");
    assert!(parts.contains(&"/usr/bin"));
    assert!(parts.contains(&"/bin"));
    assert!(parts.contains(&format!("{brew}/bin").as_str()));
    assert!(parts.contains(&"/usr/local/bin"));
    assert!(parts.contains(&"/tmp/owo-fake-home/.local/bin"));
    assert!(parts.contains(&"/usr/sbin"));
    assert!(parts.contains(&"/sbin"));

    // Default resolve_launchd_path uses $HOME/.owo/global/releases/current/bin.
    let default_merged = resolve_launchd_path(Some(OsStr::new("/usr/bin:/bin")), None, home);
    assert!(
        default_merged.starts_with("/tmp/owo-fake-home/.owo/global/releases/current/bin:"),
        "expected default owo bin dir first, got: {default_merged}"
    );
    assert!(default_merged.contains("/tmp/owo-fake-home/.local/bin"));
    assert!(default_merged.contains("/usr/local/bin"));

    // derive_prefix_from_bin supports releases/current/owod, releases/<rev>/owod, bin/, and libexec/.
    assert_eq!(
        derive_prefix_from_bin(Path::new("/tmp/x/global/releases/current/owod")),
        Some(PathBuf::from("/tmp/x/global/releases/current"))
    );
    assert_eq!(
        derive_prefix_from_bin(Path::new("/tmp/x/global/releases/rev-42/owod")),
        Some(PathBuf::from("/tmp/x/global/releases/rev-42"))
    );
    assert_eq!(
        derive_prefix_from_bin(Path::new("/tmp/x/global/releases/current/bin/owod")),
        Some(PathBuf::from("/tmp/x/global/releases/current"))
    );
    assert_eq!(
        derive_prefix_from_bin(Path::new("/tmp/x/prefix/libexec/owo-ptyd")),
        Some(PathBuf::from("/tmp/x/prefix"))
    );
}

#[test]
fn daemon_stop_boots_out_all_dev_owo_agents_and_respects_keep_ptyd() -> TestResult {
    assert_eq!(
        parse_daemon_args(&["stop".to_owned()])?,
        DaemonAction::Stop { keep_ptyd: false }
    );
    assert_eq!(
        parse_daemon_args(&["stop".to_owned(), "--keep-ptyd".to_owned()])?,
        DaemonAction::Stop { keep_ptyd: true }
    );

    let tmp = ScopedDir::new("daemon-stop")?;
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;
    let plist_dir = tmp.path().join("LaunchAgents");
    fs::create_dir_all(&plist_dir)?;

    for label in [
        OWOD_LAUNCHD_LABEL,
        PTYD_LAUNCHD_LABEL,
        "dev.owo.authd",
        UPDATER_LAUNCHD_LABEL,
        "com.example.unrelated",
    ] {
        let p = plist_dir.join(format!("{label}.plist"));
        fs::write(
            &p,
            format!("<plist><dict><key>Label</key><string>{label}</string></dict></plist>"),
        )?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
    }

    let env = DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir,
        uid: 501,
        owod_bin: owo_home.join("global/releases/current/bin/owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    };
    let roots = common::isolated_roots(&owo_home, None);

    // Full stop boots out every dev.owo.* agent (owod last) and skips com.example.unrelated.
    let mut runner_all = FakeLaunchctl::new(Vec::new());
    let rep_all = execute_daemon_with_roots(
        &DaemonAction::Stop { keep_ptyd: false },
        &env,
        &roots,
        &mut runner_all,
    )?;
    assert_eq!(rep_all.loaded, Some(false));
    let targets_all: Vec<&str> = runner_all
        .calls
        .iter()
        .filter_map(|c| c.get(1).map(String::as_str))
        .collect();
    assert!(targets_all.contains(&"gui/501/dev.owo.authd"));
    assert!(targets_all.contains(&"gui/501/dev.owo.ptyd"));
    assert!(targets_all.contains(&"gui/501/dev.owo.updater"));
    assert_eq!(targets_all.last().copied(), Some("gui/501/dev.owo.owod"));
    assert!(!targets_all.iter().any(|t| t.contains("com.example.unrelated")));

    // --keep-ptyd skips dev.owo.ptyd while still booting out all other dev.owo.* agents.
    let mut runner_keep = FakeLaunchctl::new(Vec::new());
    let _rep_keep = execute_daemon_with_roots(
        &DaemonAction::Stop { keep_ptyd: true },
        &env,
        &roots,
        &mut runner_keep,
    )?;
    let targets_keep: Vec<&str> = runner_keep
        .calls
        .iter()
        .filter_map(|c| c.get(1).map(String::as_str))
        .collect();
    assert!(!targets_keep.contains(&"gui/501/dev.owo.ptyd"));
    assert!(targets_keep.contains(&"gui/501/dev.owo.authd"));
    assert!(targets_keep.contains(&"gui/501/dev.owo.updater"));
    assert_eq!(targets_keep.last().copied(), Some("gui/501/dev.owo.owod"));

    Ok(())
}

#[test]
fn doctor_path_owo_shim_checks_fixes_atomically_and_refuses_regular_file() -> TestResult {
    let tmp = ScopedDir::new("path-shim")?;
    let home = tmp.path().join("home");
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;
    fs::create_dir_all(&home)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;

    let rel_v1 = owo_home.join("global/releases/rev-1");
    write_exec_script(&rel_v1.join("bin/owo"), "#!/bin/sh\nexit 0\n")?;
    symlink("rev-1", owo_home.join("global/releases/current"))?;

    let roots = common::isolated_roots(&owo_home, Some(owo_home.join("global/releases/current")));
    let sock = owo_home.join("global/run/owod.sock");

    // 1. Missing shim -> failed.
    let mut inspector = FakeHostInspector::default();
    let mut ctx = DoctorHostContext {
        home: Some(home.clone()),
        homebrew_prefix: None,
        daemon_env: None,
        launchctl: None,
        check_launchd_loaded: false,
        inspect_live_processes: false,
        run_codesign: true,
        inspector: &mut inspector,
    };
    let before = run_doctor_with_host(&roots, &sock, false, false, &mut ctx)?;
    let shim_before = find_check(&before.checks, "path.owo_shim").ok_or("missing path.owo_shim")?;
    assert_eq!(shim_before.status, "failed");

    // 2. --fix atomically creates ~/.local/bin/owo -> releases/current/bin/owo.
    let fixed = run_doctor_with_host(&roots, &sock, true, false, &mut ctx)?;
    let shim_fixed = find_check(&fixed.checks, "path.owo_shim").ok_or("missing path.owo_shim")?;
    assert_eq!(shim_fixed.status, "fixed");
    let expected_shim = home.join(".local/bin/owo");
    assert_eq!(
        fs::read_link(&expected_shim)?,
        owo_home.join("global/releases/current/bin/owo")
    );

    // 3. Re-run -> ok.
    let after = run_doctor_with_host(&roots, &sock, false, false, &mut ctx)?;
    let shim_after = find_check(&after.checks, "path.owo_shim").ok_or("missing path.owo_shim")?;
    assert_eq!(shim_after.status, "ok");

    // 4. Non-symlink regular file at shim destination must NOT be overwritten by --fix.
    fs::remove_file(&expected_shim)?;
    fs::write(&expected_shim, b"custom-user-binary")?;
    let refused = run_doctor_with_host(&roots, &sock, true, false, &mut ctx)?;
    let shim_refused =
        find_check(&refused.checks, "path.owo_shim").ok_or("missing path.owo_shim")?;
    assert_eq!(shim_refused.status, "failed");
    assert_eq!(fs::read(&expected_shim)?, b"custom-user-binary");

    Ok(())
}

#[test]
fn doctor_codesign_and_team_alignment_detect_adhoc_cdhash_and_team_skew() -> TestResult {
    // Pure codesign output parser tests.
    let valid_dvv = "Identifier=dev.owo.mux\nFormat=app bundle with Mach-O thin (arm64)\nCodeDirectory v=20500 size=1000 flags=0x10000(runtime) hashes=10\nAuthority=Developer ID Application: OwO (TEAM123456)\nTeamIdentifier=TEAM123456\n";
    let valid_dr = "designated => identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"TEAM123456\"\n";
    let parsed_ok = parse_codesign_output(true, valid_dvv, valid_dr);
    assert!(parsed_ok.valid);
    assert!(!parsed_ok.is_adhoc);
    assert!(parsed_ok.hardened_runtime);
    assert_eq!(parsed_ok.team_id.as_deref(), Some("TEAM123456"));

    let adhoc_dvv = "Identifier=dev.owo.owod\nCodeDirectory v=20400 size=500 flags=0x2(adhoc) hashes=5\nSignature=adhoc\nTeamIdentifier=not set\n";
    let adhoc_dr = "designated => cdhash H\"0123456789abcdef\"\n";
    let parsed_adhoc = parse_codesign_output(true, adhoc_dvv, adhoc_dr);
    assert!(parsed_adhoc.is_adhoc);
    assert!(parsed_adhoc.team_id.is_none());
    assert!(!parsed_adhoc.hardened_runtime);

    // End-to-end doctor codesign + team_alignment check.
    let tmp = ScopedDir::new("codesign")?;
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;
    let prefix = tmp.path().join("prefix");
    let apps = tmp.path().join("Applications");
    fs::create_dir_all(&apps)?;
    fs::set_permissions(&apps, fs::Permissions::from_mode(0o755))?;

    let owod_bin = prefix.join("bin/owod");
    write_exec_script(&owod_bin, "#!/bin/sh\nexit 0\n")?;
    let mux_app = apps.join("OwO Mux.app");
    fs::create_dir_all(mux_app.join("Contents/MacOS"))?;
    fs::create_dir_all(mux_app.join("Contents/Resources"))?;
    write_exec_script(&mux_app.join("Contents/MacOS/owo-mux"), "#!/bin/sh\nexit 0\n")?;

    let roots = ManifestDiscoveryRoots {
        install_prefix: Some(prefix),
        owo_home: owo_home.clone(),
        app_bundle_dirs: vec![apps],
        legacy_toml_path: None,
    };
    let sock = owo_home.join("global/run/owod.sock");

    // Aligned Team ID -> ok.
    let mut inspector = FakeHostInspector::default();
    inspector.codesign.insert(
        owod_bin.clone(),
        FakeHostInspector::valid_apple("dev.owo.owod", "TEAM123456"),
    );
    inspector.codesign.insert(
        mux_app.clone(),
        FakeHostInspector::valid_apple("dev.owo.mux", "TEAM123456"),
    );
    let mut ctx = DoctorHostContext {
        home: None,
        homebrew_prefix: None,
        daemon_env: None,
        launchctl: None,
        check_launchd_loaded: false,
        inspect_live_processes: false,
        run_codesign: true,
        inspector: &mut inspector,
    };
    let ok_rep = run_doctor_with_host(&roots, &sock, false, false, &mut ctx)?;
    assert_eq!(
        find_check(&ok_rep.checks, "codesign.owod").map(|c| c.status.as_str()),
        Some("ok")
    );
    assert_eq!(
        find_check(&ok_rep.checks, "codesign.OwO_Mux.app").map(|c| c.status.as_str()),
        Some("ok")
    );
    assert_eq!(
        find_check(&ok_rep.checks, "codesign.team_alignment").map(|c| c.status.as_str()),
        Some("ok")
    );

    // Mismatched Team ID + ad-hoc DR -> failed.
    drop(ctx);
    inspector.codesign.insert(
        mux_app,
        CodesignInfo {
            valid: true,
            is_adhoc: false,
            identifier: Some("dev.owo.mux".to_owned()),
            team_id: Some("OTHER99999".to_owned()),
            hardened_runtime: true,
            designated_requirement: Some("cdhash H\"deadbeef\"".to_owned()),
            detail: "cdhash".to_owned(),
        },
    );
    let mut ctx_bad = DoctorHostContext {
        home: None,
        homebrew_prefix: None,
        daemon_env: None,
        launchctl: None,
        check_launchd_loaded: false,
        inspect_live_processes: false,
        run_codesign: true,
        inspector: &mut inspector,
    };
    let bad_rep = run_doctor_with_host(&roots, &sock, false, false, &mut ctx_bad)?;
    assert_eq!(
        find_check(&bad_rep.checks, "codesign.OwO_Mux.app").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert_eq!(
        find_check(&bad_rep.checks, "codesign.team_alignment").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert!(!bad_rep.ok);

    // Issue #444: DR subject.OU != TeamIdentifier MUST fail closed even if valid=true.
    assert_eq!(
        extract_dr_subject_ou(
            "identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"TEAM123456\""
        )
        .as_deref(),
        Some("TEAM123456")
    );
    assert_eq!(
        extract_dr_subject_ou(
            "identifier owod and anchor apple generic and certificate leaf[subject.OU] = TEAM123456"
        )
        .as_deref(),
        Some("TEAM123456")
    );
    assert_eq!(
        extract_dr_subject_ou(
            "certificate leaf[subject.OU] = \"TEAM123456\" or certificate leaf[subject.OU] = \"USER654321\""
        ),
        None
    );
    // Spoofed subject.OU inside string literals or comments, or malformed tokens, must fail closed.
    assert_eq!(
        extract_dr_subject_ou("identifier \"spoof[subject.OU] = TEAM123456\""),
        None
    );
    assert_eq!(
        extract_dr_subject_ou("identifier \"dev.owo.mux\" /* [subject.OU] = \"TEAM123456\" */"),
        None
    );
    assert_eq!(
        extract_dr_subject_ou("certificate leaf[subject.OU] = TEAM123456\""),
        None
    );
    assert_eq!(
        extract_dr_subject_ou("certificate leaf[subject.OU] = TEAM123456.evil"),
        None
    );
    assert_eq!(
        extract_dr_subject_ou(
            "certificate leaf[subject.OU] = \"TEAM123456\" or certificate leaf[subject.OU = \"OTHER99999\""
        ),
        None
    );

    drop(ctx_bad);
    let mux_app_path = roots.app_bundle_dirs[0].join("OwO Mux.app");
    inspector.codesign.insert(
        owod_bin,
        FakeHostInspector::valid_apple("dev.owo.owod", "TEAM123456"),
    );
    inspector.codesign.insert(
        mux_app_path,
        CodesignInfo {
            valid: true,
            is_adhoc: false,
            identifier: Some("dev.owo.mux".to_owned()),
            team_id: Some("TEAM123456".to_owned()),
            hardened_runtime: true,
            designated_requirement: Some(
                "identifier \"dev.owo.mux\" and anchor apple generic and certificate leaf[subject.OU] = \"USER654321\"".to_owned(),
            ),
            detail: "codesign --verify --deep --strict -v passed".to_owned(),
        },
    );
    let mut ctx_dr_mismatch = DoctorHostContext {
        home: None,
        homebrew_prefix: None,
        daemon_env: None,
        launchctl: None,
        check_launchd_loaded: false,
        inspect_live_processes: false,
        run_codesign: true,
        inspector: &mut inspector,
    };
    let dr_mismatch_rep = run_doctor_with_host(&roots, &sock, false, false, &mut ctx_dr_mismatch)?;
    let mux_check = find_check(&dr_mismatch_rep.checks, "codesign.OwO_Mux.app")
        .ok_or("missing codesign.OwO_Mux.app check")?;
    assert_eq!(mux_check.status, "failed");
    assert!(
        mux_check.message.contains("USER654321") && mux_check.message.contains("TEAM123456"),
        "expected DR OU vs TeamIdentifier mismatch detail, got: {}",
        mux_check.message
    );
    assert!(!dr_mismatch_rep.ok);

    Ok(())
}

#[test]
fn doctor_launchd_full_health_fixes_missing_mode_stale_unloaded_and_retired() -> TestResult {
    let tmp = ScopedDir::new("launchd-full")?;
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;
    let plist_dir = tmp.path().join("LaunchAgents");
    fs::create_dir_all(&plist_dir)?;
    let prefix = tmp.path().join("prefix");
    write_exec_script(&prefix.join("bin/owod"), "#!/bin/sh\nexit 0\n")?;
    write_exec_script(&prefix.join("libexec/owo-ptyd"), "#!/bin/sh\nexit 0\n")?;
    write_json_0600(
        &prefix.join("share/owo/components/ptyd.json"),
        &json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.0.0",
            "launch": {
                "label": PTYD_LAUNCHD_LABEL,
                "bin_rel": "libexec/owo-ptyd",
                "run_at_load": true
            }
        }),
    )?;

    let env = DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: plist_dir.clone(),
        uid: 501,
        owod_bin: prefix.join("bin/owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    };
    let roots = common::isolated_roots(&owo_home, Some(prefix));

    // Plant stale owod plist at 0644 (missing AssociatedBundleIdentifiers), missing ptyd plist,
    // and retired dev.owo.control-ui.plist.
    let stale_hub = render_owod_plist(&env)?
        .replace("<key>AssociatedBundleIdentifiers</key>", "<key>OldKey</key>");
    fs::write(env.plist_path(), stale_hub)?;
    fs::set_permissions(env.plist_path(), fs::Permissions::from_mode(0o644))?;
    let retired = plist_dir.join(format!("{LEGACY_CONTROL_UI_LABEL}.plist"));
    fs::write(&retired, "<plist/>")?;
    fs::set_permissions(&retired, fs::Permissions::from_mode(0o600))?;

    // Check-only run reports failures without modifying disk.
    let not_loaded = CommandOutput {
        exit_code: 113,
        stdout: String::new(),
        stderr: "Could not find service".to_owned(),
    };
    let mut check_runner = FakeLaunchctl::new(vec![not_loaded.clone()]);
    let checks = check_launch_agents_full(&env, &roots, false, &mut check_runner, true);
    assert_eq!(
        find_check(&checks, "launchd.dev.owo.owod.plist").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert_eq!(
        find_check(&checks, "launchd.dev.owo.ptyd.plist").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert_eq!(
        find_check(&checks, "launchd.retired.dev.owo.control-ui").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert!(retired.exists());

    // --fix repairs stale/missing plists at 0600, bootstraps, and sweeps retired plist.
    let mut fix_runner = FakeLaunchctl::new(vec![
        // owod reload bootstrap
        CommandOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        },
        // owod print -> loaded
        CommandOutput {
            exit_code: 0,
            stdout: "state = running".to_owned(),
            stderr: String::new(),
        },
        // ptyd install bootstrap
        CommandOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        },
        // ptyd print -> loaded
        CommandOutput {
            exit_code: 0,
            stdout: "state = running".to_owned(),
            stderr: String::new(),
        },
        // retired bootout
        CommandOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        },
    ]);
    let fixed = check_launch_agents_full(&env, &roots, true, &mut fix_runner, true);
    assert_eq!(
        find_check(&fixed, "launchd.dev.owo.owod.plist").map(|c| c.status.as_str()),
        Some("fixed")
    );
    assert_eq!(
        find_check(&fixed, "launchd.dev.owo.ptyd.plist").map(|c| c.status.as_str()),
        Some("fixed")
    );
    assert_eq!(
        find_check(&fixed, "launchd.retired.dev.owo.control-ui").map(|c| c.status.as_str()),
        Some("fixed")
    );
    assert!(!retired.exists());
    assert_eq!(
        fs::symlink_metadata(env.plist_path())?.permissions().mode() & 0o777,
        0o600
    );
    assert!(plist_dir.join("dev.owo.ptyd.plist").exists());

    Ok(())
}

#[test]
fn doctor_detects_duplicate_processes_stale_release_pids_and_dual_bundles() -> TestResult {
    let tmp = ScopedDir::new("dupes-skew")?;
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;

    let old_rel = owo_home.join("global/releases/rev-old");
    let new_rel = owo_home.join("global/releases/rev-new");
    fs::create_dir_all(&old_rel)?;
    fs::create_dir_all(&new_rel)?;
    symlink("rev-new", owo_home.join("global/releases/current"))?;

    let apps_a = tmp.path().join("AppsSystem");
    let apps_b = tmp.path().join("AppsUser");
    for d in [&apps_a, &apps_b] {
        fs::create_dir_all(d.join("OwO Mux.app/Contents/Resources"))?;
        fs::set_permissions(d, fs::Permissions::from_mode(0o755))?;
    }

    let roots = ManifestDiscoveryRoots {
        install_prefix: Some(owo_home.join("global/releases/current")),
        owo_home: owo_home.clone(),
        app_bundle_dirs: vec![apps_a, apps_b],
        legacy_toml_path: None,
    };
    let sock = owo_home.join("global/run/owod.sock");

    let mut inspector = FakeHostInspector {
        processes: vec![
            RunningProcess {
                pid: 1001,
                executable: new_rel.join("libexec/owo-ptyd"),
                ..Default::default()
            },
            RunningProcess {
                pid: 1002,
                executable: new_rel.join("libexec/owo-ptyd"),
                ..Default::default()
            },
            RunningProcess {
                pid: 1003,
                executable: old_rel.join("libexec/owo-authd"),
                ..Default::default()
            },
            RunningProcess {
                pid: 1004,
                executable: PathBuf::from("/Applications/OwO Frame.app/Contents/MacOS/owo-frame"),
                ..Default::default()
            },
            RunningProcess {
                pid: 1005,
                executable: PathBuf::from("/Applications/OwO Frame.app/Contents/MacOS/owo-frame"),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut ctx = DoctorHostContext {
        home: None,
        homebrew_prefix: None,
        daemon_env: None,
        launchctl: None,
        check_launchd_loaded: false,
        inspect_live_processes: true,
        run_codesign: false,
        inspector: &mut inspector,
    };

    let rep = run_doctor_with_host(&roots, &sock, false, false, &mut ctx)?;
    assert_eq!(
        find_check(&rep.checks, "process.duplicates.owo-ptyd").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert_eq!(
        find_check(&rep.checks, "process.duplicates.owo-frame").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert_eq!(
        find_check(&rep.checks, "version.alignment.stale_pid.owo-authd")
            .map(|c| c.status.as_str()),
        Some("failed")
    );
    assert_eq!(
        find_check(&rep.checks, "version.alignment.dual_bundle.OwO_Mux.app")
            .map(|c| c.status.as_str()),
        Some("failed")
    );
    assert!(!rep.ok);

    Ok(())
}

#[test]
fn doctor_never_swallows_rpc_handshake_or_health_failures() -> TestResult {
    let tmp = ScopedDir::new("rpc-noswallow")?;
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;
    let sock = owo_home.join("global/run/owod.sock");
    let roots = common::isolated_roots(&owo_home, None);

    // Case 1: Listening socket drops immediately without hello handshake -> rpc.owod.handshake failed.
    {
        let listener = UnixListener::bind(&sock)?;
        fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
        let srv = thread::spawn(move || {
            // Accept both check_or_fix_socket probe and RpcClient connect, closing immediately.
            for _ in 0..2 {
                if let Ok((stream, _)) = listener.accept() {
                    drop(stream);
                }
            }
        });
        let rep = run_doctor_with_roots(&roots, &sock, false, false)?;
        let _ = srv.join();
        assert_eq!(
            find_check(&rep.checks, "rpc.owod.handshake").map(|c| c.status.as_str()),
            Some("failed"),
            "handshake failure must never be swallowed: {:?}",
            rep.checks
        );
        assert!(!rep.ok);
        let _ = fs::remove_file(&sock);
    }

    // Case 2: Valid handshake, but service.health returns RPC error -> rpc.owod.health failed.
    {
        let listener = CtlUnixListener::bind(&sock)?;
        let srv = thread::spawn(move || {
            // Connection 1: raw socket probe from check_or_fix_socket.
            if let Ok((stream, _)) = listener.accept_verified() {
                drop(stream);
            }
            // Connection 2: RpcClient handshake + service.health error.
            if let Ok((stream, peer)) = listener.accept_verified() {
                let mut session = CtlServerSession::new(stream, peer);
                let cfg = ServerConfig::default();
                let snap = HelloSnapshot {
                    theme_preset: Some(ThemePreset::OwoBrass),
                    config_rev: 1,
                };
                if session
                    .accept_hello(&cfg, "ses_0000000000000010".to_owned(), snap)
                    .is_ok()
                {
                    if let Ok(Envelope::Req { id, .. }) = session.recv_envelope() {
                        let _ = session.send_response_err(
                            id,
                            ErrorObject::new(
                                owo_ctl::ErrorCode::Unavailable,
                                "simulated hub health failure",
                            ),
                        );
                    }
                }
            }
        });
        let rep = run_doctor_with_roots(&roots, &sock, false, false)?;
        let _ = srv.join();
        assert_eq!(
            find_check(&rep.checks, "rpc.owod.handshake").map(|c| c.status.as_str()),
            Some("ok")
        );
        assert_eq!(
            find_check(&rep.checks, "rpc.owod.health").map(|c| c.status.as_str()),
            Some("failed"),
            "service.health error must never be swallowed: {:?}",
            rep.checks
        );
        assert!(!rep.ok);
    }

    Ok(())
}

#[test]
fn doctor_executes_command_probes_safely_with_fix_nofollow_timeout_and_cap() -> TestResult {
    let tmp = ScopedDir::new("cmd-probe")?;
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;
    let prefix = tmp.path().join("prefix");
    let marker = tmp.path().join("repaired.flag");

    // 1. Real bounded probe script: fails until --fix creates marker, then passes idempotently.
    let probe_bin = prefix.join("libexec/check-demo");
    write_exec_script(
        &probe_bin,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--check\" ] && [ \"$2\" = \"--fix\" ]; then\n  touch \"{}\"\n  echo \"repaired\"\n  exit 0\nfi\nif [ -f \"{}\" ]; then\n  echo \"healthy\"\n  exit 0\nfi\necho \"needs repair\" >&2\nexit 1\n",
            marker.display(),
            marker.display()
        ),
    )?;
    write_json_0600(
        &prefix.join("share/owo/components/demo.json"),
        &json!({
            "schema_version": 2,
            "service_id": "demo",
            "version": "2.0.0",
            "launch": { "bin_rel": "libexec/check-demo" },
            "doctor": {
                "bin_rel": "libexec/check-demo",
                "args": ["--check"],
                "supports_fix": true,
                "checks": [{
                    "id": "demo-cmd",
                    "kind": "command",
                    "fix_hint": "Run owo doctor --fix"
                }]
            }
        }),
    )?;

    let roots = common::isolated_roots(&owo_home, Some(prefix.clone()));
    let sock = owo_home.join("global/run/owod.sock");

    // Check-only -> failed.
    let rep1 = run_doctor_with_roots(&roots, &sock, false, false)?;
    assert_eq!(
        find_check(&rep1.checks, "component.demo.probe.demo-cmd").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert!(!marker.exists());

    // --fix -> runs check, sees failure, runs with --fix -> fixed.
    let rep2 = run_doctor_with_roots(&roots, &sock, true, false)?;
    assert_eq!(
        find_check(&rep2.checks, "component.demo.probe.demo-cmd").map(|c| c.status.as_str()),
        Some("fixed")
    );
    assert!(marker.exists());

    // Second --fix -> idempotent ok.
    let rep3 = run_doctor_with_roots(&roots, &sock, true, false)?;
    assert_eq!(
        find_check(&rep3.checks, "component.demo.probe.demo-cmd").map(|c| c.status.as_str()),
        Some("ok")
    );

    // 2. Security: symlinked probe binary is refused (O_NOFOLLOW).
    let real_other = tmp.path().join("other-probe");
    write_exec_script(&real_other, "#!/bin/sh\nexit 0\n")?;
    fs::remove_file(&probe_bin)?;
    symlink(&real_other, &probe_bin)?;
    let rep_sym = run_doctor_with_roots(&roots, &sock, false, false)?;
    assert_eq!(
        find_check(&rep_sym.checks, "component.demo.probe.demo-cmd").map(|c| c.status.as_str()),
        Some("failed")
    );

    // 3. Direct bounded runner checks: grandchild timeout (<1s wall time) + 64 KiB cap without deadlock.
    let slow_bin = prefix.join("libexec/slow-probe");
    write_exec_script(&slow_bin, "#!/bin/sh\nsleep 30\necho done\n")?;
    let started = std::time::Instant::now();
    let timed = run_command_probe_bounded(
        &slow_bin,
        &[],
        &owo_home,
        &sock,
        Duration::from_millis(150),
        64 * 1024,
    )?;
    assert!(timed.timed_out);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "grandchild timeout hung for {:?}",
        started.elapsed()
    );

    // 4. Real `releases/current -> rev-1` symlink root executes command probe cleanly.
    let rel_v1 = owo_home.join("global/releases/rev-1");
    let rel_probe = rel_v1.join("libexec/check-rel");
    write_exec_script(&rel_probe, "#!/bin/sh\necho rel-ok\nexit 0\n")?;
    write_json_0600(
        &rel_v1.join("share/owo/components/relmod.json"),
        &json!({
            "schema_version": 2,
            "service_id": "relmod",
            "version": "2.0.0",
            "launch": { "bin_rel": "libexec/check-rel" },
            "doctor": {
                "bin_rel": "libexec/check-rel",
                "checks": [{
                    "id": "rel-cmd",
                    "kind": "command"
                }]
            }
        }),
    )?;
    symlink("rev-1", owo_home.join("global/releases/current"))?;
    let rel_roots = common::isolated_roots(&owo_home, Some(owo_home.join("global/releases/current")));
    let rel_rep = run_doctor_with_roots(&rel_roots, &sock, false, false)?;
    assert_eq!(
        find_check(&rel_rep.checks, "component.relmod.probe.rel-cmd").map(|c| c.status.as_str()),
        Some("ok"),
        "command probe under releases/current symlink must pass: {:?}",
        rel_rep.checks
    );

    let loud_bin = prefix.join("libexec/loud-probe");
    write_exec_script(
        &loud_bin,
        "#!/bin/sh\nhead -c 131072 /dev/zero | tr '\\0' 'A'\n",
    )?;
    let capped = run_command_probe_bounded(
        &loud_bin,
        &[],
        &owo_home,
        &sock,
        Duration::from_secs(5),
        64 * 1024,
    )?;
    assert!(!capped.timed_out);
    assert_eq!(capped.exit_code, Some(0));
    assert!(capped.truncated);
    assert!(capped.stdout.len() <= 64 * 1024);

    Ok(())
}

#[test]
fn doctor_decouples_app_bundle_checks_from_flat_manifest_dedup_for_buddy_app() -> TestResult {
    let tmp = ScopedDir::new("buddy-decouple")?;
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;
    let prefix = tmp.path().join("prefix");
    let apps = tmp.path().join("Applications");
    fs::create_dir_all(&apps)?;
    fs::set_permissions(&apps, fs::Permissions::from_mode(0o755))?;

    // Flat daemon manifest for service_id = "buddy".
    write_exec_script(&prefix.join("libexec/owo-buddyd"), "#!/bin/sh\nexit 0\n")?;
    write_json_0600(
        &prefix.join("share/owo/components/buddy.json"),
        &json!({
            "schema_version": 2,
            "service_id": "buddy",
            "version": "2.0.0",
            "launch": { "label": "dev.owo.buddyd", "bin_rel": "libexec/owo-buddyd" },
            "doctor": {
                "checks": [{
                    "id": "buddyd-bin",
                    "kind": "path_exists",
                    "target_rel": "libexec/owo-buddyd"
                }]
            }
        }),
    )?;

    // OwO Buddy.app bundle ALSO declares service_id = "buddy", but is missing its MacOS binary!
    let buddy_app = apps.join("OwO Buddy.app");
    fs::create_dir_all(buddy_app.join("Contents/Resources"))?;
    let bundle_manifest = buddy_app.join("Contents/Resources/owo-component.json");
    fs::write(
        &bundle_manifest,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 2,
            "service_id": "buddy",
            "version": "2.0.0",
            "bundle_name": "OwO Buddy.app",
            "launch": {
                "bin_rel": "Contents/MacOS/owo-buddy-app",
                "bundle_name": "OwO Buddy.app"
            },
            "doctor": {
                "checks": [{
                    "id": "buddy-app-bin",
                    "kind": "path_exists",
                    "target_rel": "Contents/MacOS/owo-buddy-app"
                }]
            }
        }))?,
    )?;
    fs::set_permissions(&bundle_manifest, fs::Permissions::from_mode(0o644))?;

    let roots = ManifestDiscoveryRoots {
        install_prefix: Some(prefix),
        owo_home: owo_home.clone(),
        app_bundle_dirs: vec![apps],
        legacy_toml_path: None,
    };
    let sock = owo_home.join("global/run/owod.sock");

    let rep = run_doctor_with_roots(&roots, &sock, false, false)?;
    assert_eq!(
        find_check(&rep.checks, "component.buddy.probe.buddyd-bin").map(|c| c.status.as_str()),
        Some("ok")
    );
    let app_probe = rep
        .checks
        .iter()
        .find(|c| c.id.ends_with(".probe.buddy-app-bin"))
        .ok_or("OwO Buddy.app probe was shadowed by flat buddy.json!")?;
    assert_eq!(app_probe.status, "failed");
    assert!(!rep.ok);

    Ok(())
}

#[test]
fn doctor_aggregates_tcc_permissions_and_remediates_sequentially_on_fix() -> TestResult {
    assert!(is_valid_settings_url(
        "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"
    ));
    assert!(!is_valid_settings_url("https://evil.example/phish"));
    assert!(!is_valid_settings_url("file:///bin/sh"));
    assert!(!is_valid_settings_url("x-apple.systempreferences://evil.example/x"));
    assert!(!is_valid_settings_url("x-apple.systempreferences:.."));
    assert!(!is_valid_settings_url("x-apple.systempreferences:foo%0a"));
    assert!(!is_valid_settings_url(
        "x-apple.systempreferences:bad\nnewline"
    ));

    let tmp = ScopedDir::new("tcc-agg")?;
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;
    let sock = owo_home.join("global/run/owod.sock");
    let roots = common::isolated_roots(&owo_home, None);

    let listener = CtlUnixListener::bind(&sock)?;
    let srv = thread::spawn(move || {
        // Expect 2 doctor runs:
        //   Run 1 (non-fix): 1 raw probe + 1 health/state.get RPC session
        //   Run 2 (--fix): 1 raw probe + 1 health/state.get RPC session + 1 dedicated TCC service.call session
        let mut req_perm_calls = Vec::new();
        let mut saw_tcc_session = false;
        for conn_idx in 0..8u32 {
            let Ok((stream, peer)) = listener.accept_verified() else {
                continue;
            };
            let mut session = CtlServerSession::new(stream, peer);
            let cfg = ServerConfig::default();
            let snap = HelloSnapshot {
                theme_preset: Some(ThemePreset::OwoBrass),
                config_rev: 1,
            };
            if session
                .accept_hello(&cfg, format!("ses_000000000000003{conn_idx}"), snap)
                .is_err()
            {
                continue;
            }
            while let Ok(env) = session.recv_envelope() {
                let Envelope::Req { id, method, params } = env else {
                    continue;
                };
                match method.as_str() {
                    "service.health" => {
                        let res: Map<String, Value> = serde_json::from_value(json!({
                            "service": "owod",
                            "version": env!("CARGO_PKG_VERSION"),
                            "build_commit": "abc1234",
                            "hub_pid": 42,
                            "hub_epoch": 1,
                            "boot_reconciling": false,
                            "boot_reconcile_remaining_ms": 0,
                            "draining": false,
                            "config_rev": 1,
                            "registry_rev": 1,
                            "services": [
                                {
                                    "service_id": "hw",
                                    "version": env!("CARGO_PKG_VERSION"),
                                    "build_commit": "abc1234",
                                    "online": true,
                                    "status": "healthy",
                                    "owner": { "pid": 43, "pidversion": 1 },
                                    "last_error": null
                                },
                                {
                                    "service_id": "speak",
                                    "version": "1.9.0",
                                    "build_commit": "separate-speak-repo-sha",
                                    "online": true,
                                    "status": "healthy",
                                    "owner": { "pid": 44, "pidversion": 1 },
                                    "last_error": null
                                },
                                {
                                    "service_id": "frame",
                                    "version": "0.1.0",
                                    "build_commit": "separate-frame-repo-sha",
                                    "online": true,
                                    "status": "healthy",
                                    "owner": { "pid": 45, "pidversion": 1 },
                                    "last_error": null
                                }
                            ],
                            "supervised": []
                        }))
                        .unwrap_or_default();
                        let _ = session.send_response_ok(id, res);
                    }
                    "state.get" => {
                        let res: Map<String, Value> = serde_json::from_value(json!({
                            "entries": [
                                {
                                    "service_id": "hw",
                                    "key": "permissions",
                                    "updated_at_unix_ms": 1700000000000u64,
                                    "payload": {
                                        "schema_version": 1,
                                        "service_id": "hw",
                                        "gui_capable": false,
                                        "items": [{
                                            "id": "input_monitoring",
                                            "label": "Input Monitoring",
                                            "required": true,
                                            "status": "denied",
                                            "can_prompt": true,
                                            "settings_url": "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent",
                                            "requires_restart": false,
                                            "watching": false,
                                            "affects": ["OwO Pad"],
                                            "checked_at_unix_ms": 1700000000000u64
                                        }]
                                    }
                                },
                                {
                                    "service_id": "macros",
                                    "key": "permissions",
                                    "updated_at_unix_ms": 1700000000000u64,
                                    "payload": {
                                        "schema_version": 1,
                                        "service_id": "macros",
                                        "gui_capable": true,
                                        "items": [{
                                            "id": "accessibility",
                                            "label": "Accessibility",
                                            "required": true,
                                            "status": "denied",
                                            "can_prompt": false,
                                            "settings_url": "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
                                            "requires_restart": false,
                                            "watching": false,
                                            "affects": ["Global hotkeys"],
                                            "checked_at_unix_ms": 1700000000000u64
                                        }]
                                    }
                                },
                                {
                                    "service_id": "speak",
                                    "key": "permissions",
                                    "updated_at_unix_ms": 1700000000000u64,
                                    "payload": {
                                        "schema_version": 1,
                                        "service_id": "speak",
                                        "gui_capable": true,
                                        "items": [
                                            {
                                                "id": "microphone",
                                                "label": "Microphone",
                                                "required": true,
                                                "status": "granted",
                                                "can_prompt": true,
                                                "settings_url": "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
                                                "requires_restart": false,
                                                "watching": false,
                                                "affects": ["Dictation"],
                                                "checked_at_unix_ms": 1700000000000u64
                                            },
                                            {
                                                "id": "bad_scheme",
                                                "label": "Malicious Link Test",
                                                "required": true,
                                                "status": "denied",
                                                "can_prompt": false,
                                                "settings_url": "https://evil.example/pwn",
                                                "requires_restart": false,
                                                "watching": false,
                                                "affects": ["None"],
                                                "checked_at_unix_ms": 1700000000000u64
                                            },
                                            {
                                                "id": "camera",
                                                "label": "Camera",
                                                "required": false,
                                                "status": "not_determined",
                                                "can_prompt": true,
                                                "settings_url": "x-apple.systempreferences:com.apple.preference.security?Privacy_Camera",
                                                "requires_restart": false,
                                                "watching": false,
                                                "affects": ["speak.camera_overlay"],
                                                "checked_at_unix_ms": 1700000000000u64
                                            },
                                            {
                                                "id": "camera_extension",
                                                "label": "Virtual Camera Extension",
                                                "required": false,
                                                "status": "restricted",
                                                "can_prompt": false,
                                                "settings_url": "x-apple.systempreferences:com.apple.LoginItems-Settings.extension",
                                                "requires_restart": false,
                                                "watching": false,
                                                "affects": ["speak.camera_overlay"],
                                                "checked_at_unix_ms": 1700000000000u64
                                            }
                                        ]
                                    }
                                }
                            ]
                        }))
                        .unwrap_or_default();
                        let _ = session.send_response_ok(id, res);
                    }
                    "service.call" => {
                        saw_tcc_session = true;
                        // Strictly validate against real `owo_ctl::ServiceCallParams` (`deny_unknown_fields`).
                        let parsed_call: Result<ServiceCallParams, _> =
                            serde_json::from_value(Value::Object(params));
                        let Ok(call) = parsed_call else {
                            let _ = session.send_response_err(
                                id,
                                ErrorObject::new(
                                    owo_ctl::ErrorCode::InvalidParams,
                                    "invalid ServiceCallParams",
                                ),
                            );
                            continue;
                        };
                        let perm_arg = call
                            .arguments
                            .get("permission")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        req_perm_calls.push(format!("{}:{}:{perm_arg}", call.service_id, call.action));
                        if call.service_id == "hw" {
                            // Canonical `#382` `RequestPermissionOutcome` payload.
                            let res: Map<String, Value> = serde_json::from_value(json!({
                                "permission": "input_monitoring",
                                "status": "granted",
                                "action_taken": "already_granted",
                                "watching": false,
                                "requires_restart": false,
                                "settings_url": "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"
                            }))
                            .unwrap_or_default();
                            let _ = session.send_response_ok(id, res);
                        } else {
                            let _ = session.send_response_err(
                                id,
                                ErrorObject::new(
                                    owo_ctl::ErrorCode::MethodNotFound,
                                    "request_permission not supported",
                                ),
                            );
                        }
                    }
                    _ => {
                        let _ = session.send_response_err(
                            id,
                            ErrorObject::new(
                                owo_ctl::ErrorCode::MethodNotFound,
                                "unexpected method",
                            ),
                        );
                    }
                }
            }
            if saw_tcc_session {
                break;
            }
        }
        req_perm_calls
    });

    // Run 1: check-only reports TCC statuses without invoking request_permission or open_settings_url.
    // Separate-repo companion `speak` with distinct version/commit must NOT fail `version.alignment`.
    let mut inspector = FakeHostInspector::default();
    let mut ctx = DoctorHostContext {
        home: None,
        homebrew_prefix: None,
        daemon_env: None,
        launchctl: None,
        check_launchd_loaded: false,
        inspect_live_processes: false,
        run_codesign: true,
        inspector: &mut inspector,
    };
    let check_rep = run_doctor_with_host(&roots, &sock, false, false, &mut ctx)?;
    assert_eq!(
        find_check(&check_rep.checks, "version.alignment").map(|c| c.status.as_str()),
        Some("ok"),
        "separate-repo companion speak must not false-fail core version.alignment: {:?}",
        check_rep.checks
    );
    assert_eq!(
        find_check(&check_rep.checks, "tcc.hw.input_monitoring").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert_eq!(
        find_check(&check_rep.checks, "tcc.macros.accessibility").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert_eq!(
        find_check(&check_rep.checks, "tcc.speak.microphone").map(|c| c.status.as_str()),
        Some("ok")
    );
    // Issue #444: Optional camera & CMIO camera_extension stay warn and do NOT recommend `owo doctor --fix`.
    let cam_check = find_check(&check_rep.checks, "tcc.speak.camera")
        .ok_or("missing tcc.speak.camera check")?;
    assert_eq!(cam_check.status, "warn");
    assert!(
        !cam_check
            .fix_hint
            .as_deref()
            .unwrap_or("")
            .contains("owo doctor --fix"),
        "optional camera check should not suggest owo doctor --fix: {:?}",
        cam_check.fix_hint
    );
    let cmio_check = find_check(&check_rep.checks, "tcc.speak.camera_extension")
        .ok_or("missing tcc.speak.camera_extension check")?;
    assert_eq!(cmio_check.status, "warn");
    assert!(inspector.opened_urls.is_empty());

    // Run 2: --fix sequentially invokes typed `service.call` (`action: "request_permission"`) for
    // REQUIRED permissions only, and falls back to validated settings_url. Optional Camera/CMIO
    // permissions MUST NOT be eagerly prompted or opened in System Settings.
    let mut ctx_fix = DoctorHostContext {
        home: None,
        homebrew_prefix: None,
        daemon_env: None,
        launchctl: None,
        check_launchd_loaded: false,
        inspect_live_processes: false,
        run_codesign: true,
        inspector: &mut inspector,
    };
    let fix_rep = run_doctor_with_host(&roots, &sock, true, false, &mut ctx_fix)?;
    let calls = srv.join().map_err(|_| "mock owod server panicked")?;

    assert_eq!(
        find_check(&fix_rep.checks, "tcc.hw.input_monitoring").map(|c| c.status.as_str()),
        Some("fixed")
    );
    assert_eq!(
        find_check(&fix_rep.checks, "tcc.macros.accessibility").map(|c| c.status.as_str()),
        Some("warn")
    );
    // Malicious https:// settings_url MUST be rejected and never opened!
    assert_eq!(
        find_check(&fix_rep.checks, "tcc.speak.bad_scheme").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert_eq!(
        find_check(&fix_rep.checks, "tcc.speak.camera").map(|c| c.status.as_str()),
        Some("warn")
    );
    assert_eq!(
        find_check(&fix_rep.checks, "tcc.speak.camera_extension").map(|c| c.status.as_str()),
        Some("warn")
    );
    assert_eq!(
        inspector.opened_urls,
        vec![
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
                .to_owned()
        ]
    );
    assert_eq!(
        calls,
        vec![
            "hw:request_permission:input_monitoring".to_owned(),
            "macros:request_permission:accessibility".to_owned(),
            "speak:request_permission:bad_scheme".to_owned(),
        ]
    );

    Ok(())
}

#[test]
fn review_ratchets_app_launch_ps_cellar_sandbox_and_ptyd_protection() -> TestResult {
    // 1. OWO_APP_LAUNCH fails closed on forbid and unrecognized values.
    assert!(check_app_launch_env(None).is_ok());
    assert!(check_app_launch_env(Some(OsStr::new(""))).is_ok());
    assert!(check_app_launch_env(Some(OsStr::new("forbid"))).is_err());
    assert!(check_app_launch_env(Some(OsStr::new("FORBID"))).is_err());
    assert!(check_app_launch_env(Some(OsStr::new("deny"))).is_err());

    // 2. parse_ps_output must not misclassify codesign inspecting an .app bundle as owo-mux.
    let ps = " 101 /usr/bin/codesign --verify -- /Applications/OwO Mux.app/Contents/MacOS/owo-mux\n 102 /Applications/OwO Mux.app/Contents/MacOS/owo-mux\n";
    let procs = parse_ps_output(ps);
    assert_eq!(procs.len(), 2);
    assert_eq!(procs[0].executable, PathBuf::from("/usr/bin/codesign"));
    assert_eq!(
        procs[1].executable,
        PathBuf::from("/Applications/OwO Mux.app/Contents/MacOS/owo-mux")
    );

    // 3. Homebrew Cellar symlink is never overwritten by path.owo_shim --fix; installs to ~/.local/bin instead.
    let tmp = ScopedDir::new("ratchets")?;
    let home = tmp.path().join("home");
    let brew = tmp.path().join("brew");
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;
    fs::create_dir_all(brew.join("bin"))?;
    fs::set_permissions(brew.join("bin"), fs::Permissions::from_mode(0o755))?;
    fs::create_dir_all(&home)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;

    let rel = owo_home.join("global/releases/rev-1");
    write_exec_script(&rel.join("bin/owo"), "#!/bin/sh\nexit 0\n")?;
    symlink("rev-1", owo_home.join("global/releases/current"))?;
    let cellar_link = brew.join("bin/owo");
    symlink("../Cellar/owo/2.0.0/bin/owo", &cellar_link)?;

    let roots = common::isolated_roots(&owo_home, Some(owo_home.join("global/releases/current")));
    let sock = owo_home.join("global/run/owod.sock");
    let mut inspector = FakeHostInspector::default();
    let mut ctx = DoctorHostContext {
        home: Some(home.clone()),
        homebrew_prefix: Some(brew.clone()),
        daemon_env: None,
        launchctl: None,
        check_launchd_loaded: false,
        inspect_live_processes: false,
        run_codesign: false,
        inspector: &mut inspector,
    };
    let rep = run_doctor_with_host(&roots, &sock, true, false, &mut ctx)?;
    assert_eq!(
        find_check(&rep.checks, "path.owo_shim").map(|c| c.status.as_str()),
        Some("fixed")
    );
    // Homebrew Cellar symlink stayed untouched!
    assert_eq!(
        fs::read_link(&cellar_link)?,
        PathBuf::from("../Cellar/owo/2.0.0/bin/owo")
    );
    assert_eq!(
        fs::read_link(home.join(".local/bin/owo"))?,
        owo_home.join("global/releases/current/bin/owo")
    );

    // 4. OWO_LAUNCHCTL=forbid CLI subprocess MUST NOT touch HOMEBREW_PREFIX outside HOME.
    let foreign_brew = tmp.path().join("foreign-brew");
    fs::create_dir_all(foreign_brew.join("bin"))?;
    fs::set_permissions(foreign_brew.join("bin"), fs::Permissions::from_mode(0o755))?;
    let cli_out = common::sandboxed_owo_cmd(&home, &owo_home)?
        .args(["doctor", "--fix"])
        .env("HOMEBREW_PREFIX", &foreign_brew)
        .output()?;
    assert!(
        cli_out.status.success(),
        "sandboxed doctor --fix failed: stdout={} stderr={}",
        String::from_utf8_lossy(&cli_out.stdout),
        String::from_utf8_lossy(&cli_out.stderr)
    );
    assert!(
        !foreign_brew.join("bin/owo").exists(),
        "OWO_LAUNCHCTL=forbid must never write into HOMEBREW_PREFIX outside HOME"
    );

    // 5. check_launch_agents_full rejects symlinked plist_dir AND never boots out live ptyd
    //    when only non-binary metadata changed.
    let real_plist_dir = tmp.path().join("real-agents");
    fs::create_dir_all(&real_plist_dir)?;
    let sym_plist_dir = tmp.path().join("sym-agents");
    symlink(&real_plist_dir, &sym_plist_dir)?;
    let env_sym = DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: sym_plist_dir,
        uid: 501,
        owod_bin: rel.join("bin/owod"),
        socket_path: sock.clone(),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    };
    let mut noop_runner = FakeLaunchctl::new(Vec::new());
    let sym_checks = check_launch_agents_full(&env_sym, &roots, false, &mut noop_runner, false);
    assert_eq!(
        find_check(&sym_checks, "launchd.dir").map(|c| c.status.as_str()),
        Some("failed")
    );

    // Protect live dev.owo.ptyd: missing AssociatedBundleIdentifiers with unchanged binary updates
    // disk at 0600 with ZERO launchctl bootout calls!
    write_exec_script(&rel.join("bin/owod"), "#!/bin/sh\nexit 0\n")?;
    write_exec_script(&rel.join("libexec/owo-ptyd"), "#!/bin/sh\nexit 0\n")?;
    write_json_0600(
        &rel.join("share/owo/components/ptyd.json"),
        &json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.0.0",
            "launch": {
                "label": PTYD_LAUNCHD_LABEL,
                "bin_rel": "libexec/owo-ptyd",
                "run_at_load": true
            }
        }),
    )?;
    let env_real = DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: real_plist_dir.clone(),
        uid: 501,
        owod_bin: owo_home.join("global/releases/current/bin/owod"),
        socket_path: sock,
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: format!(
            "{}:/usr/bin:/bin",
            owo_home.join("global/releases/current/bin").display()
        ),
    };
    let manifests = discover_component_manifests_in_roots(&roots)?;
    let ptyd_manifest = manifests
        .iter()
        .find(|m| m.service_id == "ptyd")
        .ok_or("missing ptyd")?;
    let hub_xml = render_owod_plist(&env_real)?;
    fs::write(env_real.plist_path(), &hub_xml)?;
    fs::set_permissions(env_real.plist_path(), fs::Permissions::from_mode(0o600))?;
    let ptyd_xml = render_component_plist(
        &env_real,
        ptyd_manifest,
        &owo_home.join("global/releases/current/libexec/owo-ptyd"),
    )?;
    let stale_ptyd = ptyd_xml.replace(
        "<key>AssociatedBundleIdentifiers</key>",
        "<key>LegacyKey</key>",
    );
    let ptyd_plist = real_plist_dir.join("dev.owo.ptyd.plist");
    fs::write(&ptyd_plist, &stale_ptyd)?;
    fs::set_permissions(&ptyd_plist, fs::Permissions::from_mode(0o600))?;

    let mut ptyd_runner = FakeLaunchctl::new(Vec::new());
    let ptyd_fix = check_launch_agents_full(&env_real, &roots, true, &mut ptyd_runner, false);
    assert_eq!(
        find_check(&ptyd_fix, "launchd.dev.owo.ptyd.plist").map(|c| c.status.as_str()),
        Some("fixed")
    );
    assert!(
        ptyd_runner.calls.is_empty(),
        "ptyd non-binary metadata repair must never boot out live terminal sessions: {:?}",
        ptyd_runner.calls
    );
    assert!(fs::read_to_string(&ptyd_plist)?.contains("<key>AssociatedBundleIdentifiers</key>"));

    Ok(())
}

#[test]
fn process_type_parses_valid_variants_and_fails_closed_on_invalid_inputs() -> TestResult {
    let tmp = ScopedDir::new("pcores-parse-valid")?;
    let owo_home = tmp.path().join("owo");
    let prefix = tmp.path().join("prefix");
    setup_owo_home(&owo_home)?;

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
        assert_eq!(m.launch_process_type(), expected);
        let xml = render_component_plist(&env, m, &prefix.join(format!("libexec/{svc_id}")))?;
        let expected_tag = format!(
            "<key>ProcessType</key>\n  <string>{}</string>",
            expected.as_plist_str()
        );
        assert!(
            xml.contains(&expected_tag),
            "plist for {svc_id} missing '{expected_tag}':\n{xml}"
        );
    }

    for (idx, bad_val) in [
        json!("interactive"),
        json!("Realtime"),
        json!(""),
        json!(null),
        json!(42),
        json!(true),
        json!(["Interactive"]),
    ]
    .iter()
    .enumerate()
    {
        let bad_tmp = ScopedDir::new(&format!("pcores-parse-bad-{idx}"))?;
        let bad_home = bad_tmp.path().join("owo");
        let bad_prefix = bad_tmp.path().join("prefix");
        setup_owo_home(&bad_home)?;
        write_json_0600(
            &bad_prefix.join("share/owo/components/bad.json"),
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
        let bad_roots = common::isolated_roots(&bad_home, Some(bad_prefix));
        match discover_component_manifests_in_roots(&bad_roots) {
            Err(RpcError::InvalidArgument(msg)) => {
                assert!(
                    msg.contains("launch.process_type"),
                    "expected launch.process_type error for {bad_val}, got: {msg}"
                );
            }
            other => {
                return Err(format!(
                    "expected InvalidArgument for launch.process_type={bad_val}, got: {other:?}"
                )
                .into());
            }
        }
    }

    Ok(())
}

#[test]
fn owod_standard_ptyd_interactive_and_doctor_detects_process_type_drift_edge_cases() -> TestResult {
    let tmp = ScopedDir::new("pcores-drift")?;
    let owo_home = tmp.path().join("owo");
    let plist_dir = tmp.path().join("LaunchAgents");
    let prefix = tmp.path().join("prefix");
    setup_owo_home(&owo_home)?;
    fs::create_dir_all(&plist_dir)?;
    write_exec_script(&prefix.join("bin/owod"), "#!/bin/sh\nexit 0\n")?;
    write_exec_script(&prefix.join("libexec/owo-ptyd"), "#!/bin/sh\nexit 0\n")?;

    // Copy the real workspace `crates/owo-ptyd/owo-component.json` manifest into the staged prefix.
    let workspace_ptyd_manifest =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../owo-ptyd/owo-component.json");
    let staged_ptyd_manifest = prefix.join("share/owo/components/ptyd.json");
    if let Some(parent) = staged_ptyd_manifest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&staged_ptyd_manifest, fs::read_to_string(&workspace_ptyd_manifest)?)?;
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
    assert_eq!(ptyd_manifest.launch_process_type(), ProcessType::Interactive);

    let hub_xml = render_owod_plist(&env)?;
    assert!(hub_xml.contains("<key>ProcessType</key>\n  <string>Standard</string>"));
    assert!(!hub_xml.contains("<string>Background</string>"));

    let ptyd_xml = render_component_plist(&env, ptyd_manifest, &prefix.join("libexec/owo-ptyd"))?;
    assert!(ptyd_xml.contains("<key>ProcessType</key>\n  <string>Interactive</string>"));
    assert!(!ptyd_xml.contains("<string>Background</string>"));

    let ptyd_plist_path = plist_dir.join(format!("{PTYD_LAUNCHD_LABEL}.plist"));

    // 1. Legacy Background plists trigger ProcessType drift on both owod and ptyd.
    let legacy_hub = hub_xml.replace(
        "<key>ProcessType</key>\n  <string>Standard</string>",
        "<key>ProcessType</key>\n  <string>Background</string>",
    );
    let legacy_ptyd = ptyd_xml.replace(
        "<key>ProcessType</key>\n  <string>Interactive</string>",
        "<key>ProcessType</key>\n  <string>Background</string>",
    );
    fs::write(env.plist_path(), &legacy_hub)?;
    fs::set_permissions(env.plist_path(), fs::Permissions::from_mode(0o600))?;
    fs::write(&ptyd_plist_path, &legacy_ptyd)?;
    fs::set_permissions(&ptyd_plist_path, fs::Permissions::from_mode(0o600))?;

    let mut check_runner = FakeLaunchctl::new(Vec::new());
    let checks = check_launch_agents_full(&env, &roots, false, &mut check_runner, false);
    assert!(find_check(&checks, "launchd.dev.owo.owod.plist")
        .is_some_and(|c| c.status == "failed" && c.message.contains("ProcessType drifted")));
    assert!(find_check(&checks, "launchd.dev.owo.ptyd.plist")
        .is_some_and(|c| c.status == "failed" && c.message.contains("ProcessType drifted")));

    // 2. Missing ProcessType, malformed <array><string>, padded whitespace, and nested
    //    EnvironmentVariables.ProcessType shadowing must all still be caught as drift.
    let shadowed_missing_hub = hub_xml
        .replace(
            "<key>OWO_HOME</key>",
            "<key>ProcessType</key>\n    <string>Standard</string>\n    <key>OWO_HOME</key>",
        )
        .replace("<key>ProcessType</key>\n  <string>Standard</string>", "");
    let malformed_ptyd = ptyd_xml.replace(
        "<key>ProcessType</key>\n  <string>Interactive</string>",
        "<key>ProcessType</key>\n  <array><string>Interactive</string></array>",
    );
    fs::write(env.plist_path(), &shadowed_missing_hub)?;
    fs::write(&ptyd_plist_path, &malformed_ptyd)?;
    let edge_checks = check_launch_agents_full(&env, &roots, false, &mut check_runner, false);
    assert!(find_check(&edge_checks, "launchd.dev.owo.owod.plist")
        .is_some_and(|c| c.status == "failed" && c.message.contains("found missing")));
    assert!(find_check(&edge_checks, "launchd.dev.owo.ptyd.plist")
        .is_some_and(|c| c.status == "failed" && c.message.contains("found missing")));

    let padded_hub = hub_xml.replace("<string>Standard</string>", "<string> Standard </string>");
    fs::write(env.plist_path(), &padded_hub)?;
    let padded_checks = check_launch_agents_full(&env, &roots, false, &mut check_runner, false);
    assert!(find_check(&padded_checks, "launchd.dev.owo.owod.plist")
        .is_some_and(|c| c.status == "failed" && c.message.contains("ProcessType drifted")));

    // 3. --fix repairs both legacy Background plists: reloads dev.owo.owod and updates
    //    dev.owo.ptyd on disk at 0600 without booting out live PTY sessions.
    fs::write(env.plist_path(), &legacy_hub)?;
    fs::write(&ptyd_plist_path, &legacy_ptyd)?;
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
        Some("fixed")
    );
    assert_eq!(
        find_check(&fixed, "launchd.dev.owo.ptyd.plist").map(|c| c.status.as_str()),
        Some("fixed")
    );
    assert!(
        fix_runner
            .calls
            .iter()
            .any(|call| call.iter().any(|arg| arg.contains(OWOD_LAUNCHD_LABEL))),
        "expected dev.owo.owod to be reloaded on ProcessType repair: {:?}",
        fix_runner.calls
    );
    assert!(
        fix_runner
            .calls
            .iter()
            .all(|call| !call.iter().any(|arg| arg.contains(PTYD_LAUNCHD_LABEL))),
        "dev.owo.ptyd metadata repair must never boot out live PTY sessions: {:?}",
        fix_runner.calls
    );
    assert!(fs::read_to_string(env.plist_path())?
        .contains("<key>ProcessType</key>\n  <string>Standard</string>"));
    assert!(fs::read_to_string(&ptyd_plist_path)?
        .contains("<key>ProcessType</key>\n  <string>Interactive</string>"));

    // 4. Subsequent check-only pass reports both plists ok.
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

fn create_fake_ptyd_helper_bundle(
    apps_dir: &Path,
    bundle_id: &str,
    exec_mode: u32,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let helper_app = apps_dir
        .join(MUX_APP_BUNDLE_NAME)
        .join("Contents/Helpers")
        .join(PTY_HELPER_APP_NAME);
    let macos_dir = helper_app.join("Contents/MacOS");
    fs::create_dir_all(&macos_dir)?;
    let info_plist = helper_app.join("Contents/Info.plist");
    fs::write(
        &info_plist,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>{bundle_id}</string>
</dict>
</plist>
"#
        ),
    )?;
    fs::set_permissions(&info_plist, fs::Permissions::from_mode(0o644))?;
    let exec_path = macos_dir.join("owo-ptyd");
    fs::write(&exec_path, "#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&exec_path, fs::Permissions::from_mode(exec_mode))?;
    Ok(exec_path)
}

#[test]
fn ptyd_launch_agent_uses_stable_nested_helper_bundle_and_fails_closed_on_tampering() -> TestResult
{
    let tmp = ScopedDir::new("tcc-ptyd-452")?;
    let owo_home = tmp.path().join("owo-home");
    let prefix = tmp.path().join("prefix");
    let plist_dir = tmp.path().join("LaunchAgents");
    let apps_dir = tmp.path().join("Applications");
    setup_owo_home(&owo_home)?;
    fs::create_dir_all(&plist_dir)?;
    fs::create_dir_all(&apps_dir)?;
    write_exec_script(&prefix.join("bin/owod"), "#!/bin/sh\nexit 0\n")?;
    write_exec_script(&prefix.join("libexec/owo-ptyd"), "#!/bin/sh\nexit 0\n")?;
    write_json_0600(
        &prefix.join("share/owo/components/ptyd.json"),
        &json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.0.0",
            "launch": {
                "label": PTYD_LAUNCHD_LABEL,
                "bin_rel": "libexec/owo-ptyd",
                "args": ["serve"],
                "run_at_load": true,
                "process_type": "Interactive",
                "associated_bundle_identifiers": ["dev.owo.mux"]
            }
        }),
    )?;

    let env = DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: plist_dir.clone(),
        uid: 501,
        owod_bin: prefix.join("bin/owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: format!(
            "{}:/usr/bin:/bin",
            owo_home.join("global/releases/current/bin").display()
        ),
    };

    // 1. Without OwO Pty.app installed, falls back cleanly to prefix/libexec/owo-ptyd.
    let mut roots = common::isolated_roots(&owo_home, Some(prefix.clone()));
    roots.app_bundle_dirs = vec![apps_dir.clone()];
    assert_eq!(resolve_ptyd_helper_bundle_bin(&roots), None);

    // 2. Install valid OwO Mux.app/Contents/Helpers/OwO Pty.app -> daemon install targets it
    //    while preserving ProcessType=Interactive and AssociatedBundleIdentifiers=[dev.owo.mux].
    let helper_exec = create_fake_ptyd_helper_bundle(&apps_dir, PTY_HELPER_BUNDLE_ID, 0o755)?;
    assert_eq!(
        resolve_ptyd_helper_bundle_bin(&roots).as_deref(),
        Some(helper_exec.as_path())
    );

    let mut install_runner = FakeLaunchctl::new(Vec::new());
    let report = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut install_runner,
    )?;
    assert!(report.plist_installed);
    let ptyd_plist_path = plist_dir.join(format!("{PTYD_LAUNCHD_LABEL}.plist"));
    let ptyd_xml = fs::read_to_string(&ptyd_plist_path)?;
    assert!(
        ptyd_xml.contains(&format!("<string>{}</string>", helper_exec.display())),
        "dev.owo.ptyd.plist must point at stable OwO Pty.app executable:\n{ptyd_xml}"
    );
    assert!(ptyd_xml.contains("<key>ProcessType</key>\n  <string>Interactive</string>"));
    assert!(ptyd_xml.contains(&format!("<string>{MUX_BUNDLE_ID}</string>")));

    // 3. Doctor detects legacy bare libexec/owo-ptyd drift and --fix migrates on disk at 0600
    //    WITHOUT booting out live dev.owo.ptyd sessions (protecting active terminals / doctor itself).
    let stale_bare_xml = ptyd_xml.replace(
        &helper_exec.display().to_string(),
        &prefix.join("libexec/owo-ptyd").display().to_string(),
    );
    fs::write(&ptyd_plist_path, &stale_bare_xml)?;
    fs::set_permissions(&ptyd_plist_path, fs::Permissions::from_mode(0o600))?;
    let mut check_runner = FakeLaunchctl::new(Vec::new());
    let checks = check_launch_agents_full(&env, &roots, false, &mut check_runner, false);
    assert!(
        find_check(&checks, "launchd.dev.owo.ptyd.plist")
            .is_some_and(|c| c.status == "failed" && c.message.contains("ProgramArguments binary differs")),
        "expected doctor to flag bare libexec/owo-ptyd drift: {checks:?}"
    );
    let mut fix_runner = FakeLaunchctl::new(Vec::new());
    let fixed = check_launch_agents_full(&env, &roots, true, &mut fix_runner, false);
    let fixed_ptyd = find_check(&fixed, "launchd.dev.owo.ptyd.plist")
        .ok_or("missing ptyd fix check")?;
    assert_eq!(fixed_ptyd.status, "fixed");
    assert!(fixed_ptyd.message.contains("kept live PTY sessions running"));
    assert!(
        fix_runner
            .calls
            .iter()
            .all(|call| !call.iter().any(|arg| arg.contains(PTYD_LAUNCHD_LABEL))),
        "doctor --fix must NEVER boot out live dev.owo.ptyd sessions during binary migration: {:?}",
        fix_runner.calls
    );
    assert!(fs::read_to_string(&ptyd_plist_path)?.contains(&helper_exec.display().to_string()));

    // 4. Fail-closed checks: wrong CFBundleIdentifier, group-writable exec/plist/intermediate dirs,
    //    setuid exec, non-exec, symlinked Info.plist, symlinked helper binary, relative/traversal
    //    app_bundle_dirs, and multi-root fallback ([bad, good]).
    let bad_id_apps = tmp.path().join("BadIdApps");
    create_fake_ptyd_helper_bundle(&bad_id_apps, "com.evil.ptyd", 0o755)?;
    roots.app_bundle_dirs = vec![bad_id_apps.clone()];
    assert_eq!(resolve_ptyd_helper_bundle_bin(&roots), None);

    let gw_apps = tmp.path().join("GroupWritableApps");
    create_fake_ptyd_helper_bundle(&gw_apps, PTY_HELPER_BUNDLE_ID, 0o775)?;
    roots.app_bundle_dirs = vec![gw_apps];
    assert_eq!(resolve_ptyd_helper_bundle_bin(&roots), None);

    let gw_plist_apps = tmp.path().join("GroupWritablePlistApps");
    create_fake_ptyd_helper_bundle(&gw_plist_apps, PTY_HELPER_BUNDLE_ID, 0o755)?;
    fs::set_permissions(
        gw_plist_apps
            .join(MUX_APP_BUNDLE_NAME)
            .join("Contents/Helpers")
            .join(PTY_HELPER_APP_NAME)
            .join("Contents/Info.plist"),
        fs::Permissions::from_mode(0o664),
    )?;
    roots.app_bundle_dirs = vec![gw_plist_apps];
    assert_eq!(resolve_ptyd_helper_bundle_bin(&roots), None);

    let gw_helpers_apps = tmp.path().join("GroupWritableHelpersDirApps");
    create_fake_ptyd_helper_bundle(&gw_helpers_apps, PTY_HELPER_BUNDLE_ID, 0o755)?;
    fs::set_permissions(
        gw_helpers_apps
            .join(MUX_APP_BUNDLE_NAME)
            .join("Contents/Helpers"),
        fs::Permissions::from_mode(0o775),
    )?;
    roots.app_bundle_dirs = vec![gw_helpers_apps];
    assert_eq!(resolve_ptyd_helper_bundle_bin(&roots), None);

    let gw_macos_apps = tmp.path().join("GroupWritableMacOSDirApps");
    create_fake_ptyd_helper_bundle(&gw_macos_apps, PTY_HELPER_BUNDLE_ID, 0o755)?;
    fs::set_permissions(
        gw_macos_apps
            .join(MUX_APP_BUNDLE_NAME)
            .join("Contents/Helpers")
            .join(PTY_HELPER_APP_NAME)
            .join("Contents/MacOS"),
        fs::Permissions::from_mode(0o775),
    )?;
    roots.app_bundle_dirs = vec![gw_macos_apps];
    assert_eq!(resolve_ptyd_helper_bundle_bin(&roots), None);

    let setuid_apps = tmp.path().join("SetuidApps");
    create_fake_ptyd_helper_bundle(&setuid_apps, PTY_HELPER_BUNDLE_ID, 0o4755)?;
    roots.app_bundle_dirs = vec![setuid_apps];
    assert_eq!(resolve_ptyd_helper_bundle_bin(&roots), None);

    let noexec_apps = tmp.path().join("NonExecApps");
    create_fake_ptyd_helper_bundle(&noexec_apps, PTY_HELPER_BUNDLE_ID, 0o644)?;
    roots.app_bundle_dirs = vec![noexec_apps];
    assert_eq!(resolve_ptyd_helper_bundle_bin(&roots), None);

    let sym_apps = tmp.path().join("SymApps");
    let sym_exec = create_fake_ptyd_helper_bundle(&sym_apps, PTY_HELPER_BUNDLE_ID, 0o755)?;
    let sym_plist = sym_apps
        .join(MUX_APP_BUNDLE_NAME)
        .join("Contents/Helpers")
        .join(PTY_HELPER_APP_NAME)
        .join("Contents/Info.plist");
    let decoy = tmp.path().join("decoy-info.plist");
    fs::copy(&sym_plist, &decoy)?;
    fs::remove_file(&sym_plist)?;
    symlink(&decoy, &sym_plist)?;
    roots.app_bundle_dirs = vec![sym_apps];
    assert_eq!(resolve_ptyd_helper_bundle_bin(&roots), None);

    let sym_bin_apps = tmp.path().join("SymBinApps");
    let sym_bin = create_fake_ptyd_helper_bundle(&sym_bin_apps, PTY_HELPER_BUNDLE_ID, 0o755)?;
    fs::remove_file(&sym_bin)?;
    symlink(&sym_exec, &sym_bin)?;
    roots.app_bundle_dirs = vec![sym_bin_apps];
    assert_eq!(resolve_ptyd_helper_bundle_bin(&roots), None);

    // Relative/traversal roots are skipped while a later valid root still succeeds.
    roots.app_bundle_dirs = vec![
        PathBuf::from("relative/Applications"),
        tmp.path().join("../traversal"),
        bad_id_apps,
        apps_dir,
    ];
    assert_eq!(
        resolve_ptyd_helper_bundle_bin(&roots).as_deref(),
        Some(helper_exec.as_path())
    );

    Ok(())
}

#[test]
fn updater_check_plist_repairs_legacy_current_owo_and_stamps_associated_bundle_ids() -> TestResult {
    let tmp = ScopedDir::new("updater-check-452")?;
    let owo_home = tmp.path().join("owo-home");
    let plist_dir = tmp.path().join("LaunchAgents");
    setup_owo_home(&owo_home)?;
    fs::create_dir_all(&plist_dir)?;

    let rel = owo_home.join("global/releases/20261223T000000Z-0001-abcdef123456");
    write_exec_script(&rel.join("bin/owod"), "#!/bin/sh\nexit 0\n")?;
    write_exec_script(&rel.join("bin/owo"), "#!/bin/sh\nexit 0\n")?;
    symlink(
        "20261223T000000Z-0001-abcdef123456",
        owo_home.join("global/releases/current"),
    )?;

    let canon_owo = resolve_canonical_owo_bin(&owo_home);
    assert!(canon_owo.ends_with("global/releases/current/bin/owo"));

    let env = DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: plist_dir.clone(),
        uid: 501,
        owod_bin: owo_home.join("global/releases/current/bin/owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: format!(
            "{}:/usr/bin:/bin",
            owo_home.join("global/releases/current/bin").display()
        ),
    };
    let roots = common::isolated_roots(&owo_home, Some(owo_home.join("global/releases/current")));

    // Plant current hub plist + stale dev.owo.updater.check.plist pointing at legacy `current/owo`
    // and omitting AssociatedBundleIdentifiers.
    let hub_xml = render_owod_plist(&env)?;
    fs::write(env.plist_path(), &hub_xml)?;
    fs::set_permissions(env.plist_path(), fs::Permissions::from_mode(0o600))?;

    let (rendered_bin, canonical_check_xml) = render_updater_check_plist(&env)?;
    assert_eq!(rendered_bin, canon_owo);
    assert!(canonical_check_xml.contains("<key>AssociatedBundleIdentifiers</key>"));
    assert!(canonical_check_xml.contains(&format!("<string>{MUX_BUNDLE_ID}</string>")));
    assert!(canonical_check_xml.contains(&format!("<string>{}</string>", canon_owo.display())));
    assert!(canonical_check_xml.contains("<key>StartCalendarInterval</key>"));

    let legacy_owo = owo_home.join("global/releases/current/owo");
    let stale_check = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{UPDATER_CHECK_LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
    <string>updater</string>
    <string>check</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>OWO_HOME</key>
    <string>{}</string>
    <key>OWO_CTL_SOCK</key>
    <string>{}</string>
    <key>PATH</key>
    <string>{}</string>
  </dict>
  <key>StartCalendarInterval</key>
  <dict>
    <key>Minute</key>
    <integer>0</integer>
  </dict>
  <key>ProcessType</key>
  <string>Background</string>
</dict>
</plist>
"#,
        legacy_owo.display(),
        env.owo_home.display(),
        env.socket_path.display(),
        env.path
    );
    let check_plist_path = plist_dir.join(format!("{UPDATER_CHECK_LAUNCHD_LABEL}.plist"));
    fs::write(&check_plist_path, &stale_check)?;
    fs::set_permissions(&check_plist_path, fs::Permissions::from_mode(0o644))?;

    // 1. Doctor check-only flags legacy `current/owo`, missing AssociatedBundleIdentifiers, and mode.
    let mut check_runner = FakeLaunchctl::new(Vec::new());
    let checks = check_launch_agents_full(&env, &roots, false, &mut check_runner, false);
    let chk = find_check(&checks, "launchd.dev.owo.updater.check.plist")
        .ok_or("missing updater.check doctor check")?;
    assert_eq!(chk.status, "failed");
    assert!(chk.message.contains("ProgramArguments binary differs"));
    assert!(chk.message.contains("AssociatedBundleIdentifiers"));

    // 2. Doctor --fix repairs to `current/bin/owo`, stamps AssociatedBundleIdentifiers, and tightens 0600.
    let mut fix_runner = FakeLaunchctl::new(Vec::new());
    let fixed = check_launch_agents_full(&env, &roots, true, &mut fix_runner, false);
    assert_eq!(
        find_check(&fixed, "launchd.dev.owo.updater.check.plist").map(|c| c.status.as_str()),
        Some("fixed")
    );
    let repaired = fs::read_to_string(&check_plist_path)?;
    assert!(repaired.contains(&format!("<string>{}</string>", canon_owo.display())));
    assert!(!repaired.contains(&format!("<string>{}</string>", legacy_owo.display())));
    assert!(repaired.contains("<key>AssociatedBundleIdentifiers</key>"));
    assert_eq!(
        fs::symlink_metadata(&check_plist_path)?.permissions().mode() & 0o777,
        0o600
    );

    // 3. Re-check passes cleanly.
    let mut ok_runner = FakeLaunchctl::new(Vec::new());
    let rechecked = check_launch_agents_full(&env, &roots, false, &mut ok_runner, false);
    assert_eq!(
        find_check(&rechecked, "launchd.dev.owo.updater.check.plist").map(|c| c.status.as_str()),
        Some("ok")
    );

    // 4. ProgramArguments args drift and missing StartCalendarInterval are caught by doctor.
    let bad_args_check = canonical_check_xml.replace("<string>check</string>", "<string>status</string>");
    fs::write(&check_plist_path, &bad_args_check)?;
    let args_checks = check_launch_agents_full(&env, &roots, false, &mut ok_runner, false);
    assert!(find_check(&args_checks, "launchd.dev.owo.updater.check.plist")
        .is_some_and(|c| c.status == "failed" && c.message.contains("ProgramArguments drifted")));

    let no_cal_check = canonical_check_xml.replace("<key>StartCalendarInterval</key>", "<key>OldInterval</key>");
    fs::write(&check_plist_path, &no_cal_check)?;
    let cal_checks = check_launch_agents_full(&env, &roots, false, &mut ok_runner, false);
    assert!(find_check(&cal_checks, "launchd.dev.owo.updater.check.plist")
        .is_some_and(|c| c.status == "failed" && c.message.contains("StartCalendarInterval")));

    // 5. DaemonAction::Install re-renders stale dev.owo.updater.check.plist (merging updater-env.json
    //    while dropping OWO_UPDATER_EXEC and preserving signing vars).
    write_json_0600(
        &owo_home.join("global").join(UPDATER_ENV_FILENAME),
        &json!({
            "OWO_CODESIGN_IDENTITY": "Developer ID Application: OwO Test (TEAM999999)",
            "OWO_UPDATER_EXEC": "/tmp/should-be-dropped",
            "PATH": "/tmp/custom-cargo/bin:/usr/bin"
        }),
    )?;
    fs::write(&check_plist_path, &stale_check)?;
    let mut install_runner = FakeLaunchctl::new(Vec::new());
    let _ = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut install_runner,
    )?;
    let installed_check = fs::read_to_string(&check_plist_path)?;
    assert!(installed_check.contains(&format!("<string>{}</string>", canon_owo.display())));
    assert!(installed_check.contains("Developer ID Application: OwO Test (TEAM999999)"));
    assert!(!installed_check.contains("OWO_UPDATER_EXEC"));
    assert!(installed_check.contains("/tmp/custom-cargo/bin"));

    // 6. Legacy flat release (only releases/current/owo, no bin/owo) falls back to current/owo.
    let flat_home = tmp.path().join("flat-home");
    setup_owo_home(&flat_home)?;
    let flat_rel = flat_home.join("global/releases/legacy-rev");
    write_exec_script(&flat_rel.join("owo"), "#!/bin/sh\nexit 0\n")?;
    symlink("legacy-rev", flat_home.join("global/releases/current"))?;
    assert_eq!(
        resolve_canonical_owo_bin(&flat_home),
        flat_home.join("global/releases/current/owo")
    );

    // 7. Symlinked dev.owo.updater.check.plist fails closed in both doctor and daemon install.
    let decoy = tmp.path().join("decoy-check.plist");
    fs::write(&decoy, &canonical_check_xml)?;
    fs::remove_file(&check_plist_path)?;
    symlink(&decoy, &check_plist_path)?;
    let sym_checks = check_launch_agents_full(&env, &roots, false, &mut ok_runner, false);
    assert_eq!(
        find_check(&sym_checks, "launchd.dev.owo.updater.check.plist").map(|c| c.status.as_str()),
        Some("failed")
    );
    assert!(execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: true },
        &env,
        &roots,
        &mut ok_runner,
    )
    .is_err());

    Ok(())
}

/// `#525`: When a flat manifest in `$OWO_HOME/global/components/owo-print.json` shadows an
/// installed `OwO Print.app` bundle, `kind: "command"` doctor probes must resolve
/// `Contents/MacOS/owo-printd` via `bundle_name` across `app_bundle_dirs` fail-closed
/// (`O_NOFOLLOW`, non-symlink chain, UID/mode `0o022`) instead of failing with `ENOENT`.
#[test]
fn doctor_command_probe_resolves_shadowed_owo_print_app_bundle_fail_closed() -> TestResult {
    let tmp = ScopedDir::new("shadowed-print-cmd")?;
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;
    let prefix = tmp.path().join("prefix");
    fs::create_dir_all(&prefix)?;
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700))?;

    let apps_dir = tmp.path().join("Applications");
    let print_app = apps_dir.join("OwO Print.app");
    let macos_dir = print_app.join("Contents/MacOS");
    let resources_dir = print_app.join("Contents/Resources");
    fs::create_dir_all(&macos_dir)?;
    fs::create_dir_all(&resources_dir)?;
    for dir in [
        &apps_dir,
        &print_app,
        &print_app.join("Contents"),
        &macos_dir,
        &resources_dir,
    ] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    }

    let printd_bin = macos_dir.join("owo-printd");
    write_exec_script(
        &printd_bin,
        "#!/bin/sh\nif [ \"$1\" = \"doctor\" ]; then\n  echo \"print-doctor-ok\"\n  exit 0\nfi\nexit 2\n",
    )?;

    let print_manifest_json = json!({
        "schema_version": 2,
        "service_id": "print",
        "version": "2.0.0",
        "bundle_name": "OwO Print.app",
        "executable_rel": "Contents/MacOS/owo-printd",
        "launch": {
            "bin_rel": "Contents/MacOS/owo-printd",
            "bundle_name": "OwO Print.app",
            "on_demand": true
        },
        "doctor": {
            "bin_rel": "Contents/MacOS/owo-printd",
            "args": ["doctor"],
            "supports_fix": false,
            "checks": [
                {
                    "id": "print-bin",
                    "kind": "path_exists",
                    "target_rel": "Contents/MacOS/owo-printd"
                },
                {
                    "id": "print-doctor-command",
                    "kind": "command",
                    "fix_hint": "Reinstall OwO Print.app"
                }
            ]
        }
    });

    // Install both the bundle manifest and the shadowing flat `$OWO_HOME/global/components/owo-print.json`.
    write_json_0600(
        &resources_dir.join("owo-component.json"),
        &print_manifest_json,
    )?;
    write_json_0600(
        &owo_home.join("global/components/owo-print.json"),
        &print_manifest_json,
    )?;

    let roots = ManifestDiscoveryRoots {
        install_prefix: Some(prefix.clone()),
        owo_home: owo_home.clone(),
        app_bundle_dirs: vec![apps_dir.clone()],
        legacy_toml_path: None,
    };
    let sock = owo_home.join("global/run/owod.sock");

    // 1. Happy path: flat-shadowed `component.print.probe.print-doctor-command` resolves
    //    `<apps>/OwO Print.app/Contents/MacOS/owo-printd` and runs cleanly.
    let rep_ok = run_doctor_with_roots(&roots, &sock, false, false)?;
    let cmd_check = find_check(&rep_ok.checks, "component.print.probe.print-doctor-command")
        .ok_or("missing component.print.probe.print-doctor-command")?;
    assert_eq!(
        cmd_check.status, "ok",
        "expected shadowed OwO Print.app command probe to pass, got: {cmd_check:?}"
    );
    assert_eq!(
        cmd_check.target.as_deref(),
        Some(printd_bin.to_string_lossy().as_ref())
    );
    assert!(
        cmd_check.message.contains("print-doctor-ok"),
        "expected stdout from owo-printd doctor, got: {:?}",
        cmd_check.message
    );

    // 2. Fail-closed on group-writable binary (0o775).
    fs::set_permissions(&printd_bin, fs::Permissions::from_mode(0o775))?;
    let rep_mode = run_doctor_with_roots(&roots, &sock, false, false)?;
    let mode_check = find_check(&rep_mode.checks, "component.print.probe.print-doctor-command")
        .ok_or("missing print-doctor-command on 0775 binary")?;
    assert_eq!(
        mode_check.status, "failed",
        "0o775 binary must fail closed: {mode_check:?}"
    );
    fs::set_permissions(&printd_bin, fs::Permissions::from_mode(0o755))?;

    // 3. Fail-closed on group-writable bundle directory (0o775 on Contents/MacOS).
    fs::set_permissions(&macos_dir, fs::Permissions::from_mode(0o775))?;
    let rep_dir_mode = run_doctor_with_roots(&roots, &sock, false, false)?;
    let dir_mode_check =
        find_check(&rep_dir_mode.checks, "component.print.probe.print-doctor-command")
            .ok_or("missing print-doctor-command on 0775 MacOS dir")?;
    assert_eq!(
        dir_mode_check.status, "failed",
        "0o775 bundle MacOS dir must fail closed: {dir_mode_check:?}"
    );
    fs::set_permissions(&macos_dir, fs::Permissions::from_mode(0o755))?;

    // 4. Fail-closed on symlinked binary (O_NOFOLLOW).
    let decoy_bin = tmp.path().join("decoy-printd");
    write_exec_script(&decoy_bin, "#!/bin/sh\necho decoy\nexit 0\n")?;
    fs::remove_file(&printd_bin)?;
    symlink(&decoy_bin, &printd_bin)?;
    let rep_sym = run_doctor_with_roots(&roots, &sock, false, false)?;
    let sym_check = find_check(&rep_sym.checks, "component.print.probe.print-doctor-command")
        .ok_or("missing print-doctor-command on symlink binary")?;
    assert_eq!(
        sym_check.status, "failed",
        "symlinked binary must fail closed (O_NOFOLLOW): {sym_check:?}"
    );
    assert_eq!(
        sym_check.target.as_deref(),
        Some(printd_bin.to_string_lossy().as_ref()),
        "error target should identify the offending symlinked bundle binary"
    );

    // 5. Fail-closed on symlinked Contents/MacOS bundle ancestor directory.
    let real_macos = tmp.path().join("real-macos");
    fs::create_dir_all(&real_macos)?;
    fs::set_permissions(&real_macos, fs::Permissions::from_mode(0o755))?;
    write_exec_script(&real_macos.join("owo-printd"), "#!/bin/sh\nexit 0\n")?;
    fs::remove_dir_all(&macos_dir)?;
    symlink(&real_macos, &macos_dir)?;
    let rep_sym_dir = run_doctor_with_roots(&roots, &sock, false, false)?;
    let sym_dir_check =
        find_check(&rep_sym_dir.checks, "component.print.probe.print-doctor-command")
            .ok_or("missing print-doctor-command on symlinked Contents/MacOS")?;
    assert_eq!(
        sym_dir_check.status, "failed",
        "symlinked Contents/MacOS dir must fail closed: {sym_dir_check:?}"
    );

    Ok(())
}

#[test]
fn doctor_detects_unlinked_archived_and_symlink_stale_daemons_via_live_pidpath() -> TestResult {
    let tmp = ScopedDir::new("pidpath-563")?;
    let owo_home = tmp.path().join("owo-home");
    setup_owo_home(&owo_home)?;

    let old_rel = owo_home.join("global/releases/rev-old");
    let active_rel = owo_home.join("global/releases/rev-active");
    fs::create_dir_all(old_rel.join("libexec"))?;
    fs::create_dir_all(active_rel.join("apps-archive/OwO Mux.archive"))?;
    symlink("rev-active", owo_home.join("global/releases/current"))?;

    let roots = ManifestDiscoveryRoots {
        install_prefix: Some(owo_home.join("global/releases/current")),
        owo_home: owo_home.clone(),
        app_bundle_dirs: Vec::new(),
        legacy_toml_path: None,
    };
    let sock = owo_home.join("global/run/owod.sock");

    // 1. Unlinked owo-ptyd (proc_pidpath returned ENOENT) -> failed with TCC/Sandbox detail + launchctl hint.
    {
        let mut inspector = FakeHostInspector {
            processes: vec![RunningProcess {
                pid: 2001,
                executable: PathBuf::from(
                    "/Applications/OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd",
                ),
                live_executable: None,
                executable_unlinked: true,
            }],
            ..Default::default()
        };
        let mut ctx = DoctorHostContext {
            home: None,
            homebrew_prefix: None,
            daemon_env: None,
            launchctl: None,
            check_launchd_loaded: false,
            inspect_live_processes: true,
            run_codesign: false,
            inspector: &mut inspector,
        };
        let rep = run_doctor_with_host(&roots, &sock, false, false, &mut ctx)?;
        let check = find_check(&rep.checks, "version.alignment.stale_pid.owo-ptyd")
            .ok_or("missing version.alignment.stale_pid.owo-ptyd for unlinked ptyd")?;
        assert_eq!(check.status, "failed");
        assert!(
            check.message.contains("unlinked") && check.message.contains("TCC/Sandbox"),
            "expected unlinked TCC/Sandbox explanation, got: {}",
            check.message
        );
        let hint = check.fix_hint.as_deref().unwrap_or("");
        assert!(
            hint.contains("launchctl kickstart -k gui/$UID/dev.owo.ptyd"),
            "expected dev.owo.ptyd kickstart hint, got: {hint}"
        );
        assert!(
            !hint.contains("owo daemon restart"),
            "fix_hint must never mislead with owo daemon restart for owo-ptyd: {hint}"
        );
        assert!(!rep.ok);
    }

    // 2. Archived OwO Mux.archive/.../owo-ptyd inside active_rev + stale releases/current/...-launched owo-authd.
    {
        let archived_ptyd = active_rel.join(
            "apps-archive/OwO Mux.archive/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd",
        );
        let current_authd_comm = owo_home.join("global/releases/current/libexec/owo-authd");
        let stale_authd_live = old_rel.join("libexec/owo-authd");
        let mut inspector = FakeHostInspector {
            processes: vec![
                RunningProcess {
                    pid: 2002,
                    executable: PathBuf::from(
                        "/Applications/OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd",
                    ),
                    live_executable: Some(archived_ptyd.clone()),
                    executable_unlinked: false,
                },
                RunningProcess {
                    pid: 2003,
                    executable: current_authd_comm,
                    live_executable: Some(stale_authd_live.clone()),
                    executable_unlinked: false,
                },
            ],
            ..Default::default()
        };
        let mut ctx = DoctorHostContext {
            home: None,
            homebrew_prefix: None,
            daemon_env: None,
            launchctl: None,
            check_launchd_loaded: false,
            inspect_live_processes: true,
            run_codesign: false,
            inspector: &mut inspector,
        };
        let rep = run_doctor_with_host(&roots, &sock, false, false, &mut ctx)?;

        let ptyd_check = find_check(&rep.checks, "version.alignment.stale_pid.owo-ptyd")
            .ok_or("missing version.alignment.stale_pid.owo-ptyd for archived active_rev ptyd")?;
        assert_eq!(ptyd_check.status, "failed");
        assert!(
            ptyd_check.message.contains("apps-archive"),
            "expected apps-archive message, got: {}",
            ptyd_check.message
        );
        assert_eq!(
            ptyd_check.target.as_deref(),
            Some(archived_ptyd.to_string_lossy().as_ref())
        );
        let ptyd_hint = ptyd_check.fix_hint.as_deref().unwrap_or("");
        assert!(ptyd_hint.contains("launchctl kickstart -k gui/$UID/dev.owo.ptyd"));
        assert!(!ptyd_hint.contains("owo daemon restart"));

        let authd_check = find_check(&rep.checks, "version.alignment.stale_pid.owo-authd")
            .ok_or("missing version.alignment.stale_pid.owo-authd for stale current symlink daemon")?;
        assert_eq!(authd_check.status, "failed");
        assert!(
            authd_check.message.contains("rev-old") && authd_check.message.contains("rev-active"),
            "expected stale release mismatch detail, got: {}",
            authd_check.message
        );
        assert_eq!(
            authd_check.target.as_deref(),
            Some(stale_authd_live.to_string_lossy().as_ref())
        );
        let authd_hint = authd_check.fix_hint.as_deref().unwrap_or("");
        assert!(
            authd_hint.contains("owo daemon install")
                && authd_hint.contains("launchctl kickstart -k"),
            "expected daemon install / kickstart hint, got: {authd_hint}"
        );
        assert!(
            !authd_hint.contains("owo daemon restart"),
            "fix_hint must never suggest owo daemon restart for owo-authd: {authd_hint}"
        );
        assert!(!rep.ok);

        // Even under `--fix`, doctor must report stale_pid.owo-ptyd without running launchctl bootout/kickstart.
        let mut no_launchctl = FakeLaunchctl::new(Vec::new());
        let mut ctx_fix = DoctorHostContext {
            home: None,
            homebrew_prefix: None,
            daemon_env: None,
            launchctl: Some(&mut no_launchctl),
            check_launchd_loaded: false,
            inspect_live_processes: true,
            run_codesign: false,
            inspector: &mut inspector,
        };
        let fix_rep = run_doctor_with_host(&roots, &sock, true, false, &mut ctx_fix)?;
        assert_eq!(
            find_check(&fix_rep.checks, "version.alignment.stale_pid.owo-ptyd")
                .map(|c| c.status.as_str()),
            Some("failed")
        );
        assert!(
            no_launchctl.calls.is_empty(),
            "owo doctor --fix must never forcibly boot out or kickstart live dev.owo.ptyd"
        );
    }

    // 3. Healthy active_rev processes (including releases/current -> rev-active) pass version.alignment.
    {
        let mut inspector = FakeHostInspector {
            processes: vec![
                RunningProcess {
                    pid: 2004,
                    executable: owo_home.join("global/releases/current/libexec/owo-authd"),
                    live_executable: Some(active_rel.join("libexec/owo-authd")),
                    executable_unlinked: false,
                },
                RunningProcess {
                    pid: 2005,
                    executable: PathBuf::from(
                        "/Applications/OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd",
                    ),
                    live_executable: Some(PathBuf::from(
                        "/Applications/OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd",
                    )),
                    executable_unlinked: false,
                },
            ],
            ..Default::default()
        };
        let mut ctx = DoctorHostContext {
            home: None,
            homebrew_prefix: None,
            daemon_env: None,
            launchctl: None,
            check_launchd_loaded: false,
            inspect_live_processes: true,
            run_codesign: false,
            inspector: &mut inspector,
        };
        let rep = run_doctor_with_host(&roots, &sock, false, false, &mut ctx)?;
        assert_eq!(
            find_check(&rep.checks, "version.alignment").map(|c| c.status.as_str()),
            Some("ok")
        );
        assert!(find_check(&rep.checks, "version.alignment.stale_pid.owo-authd").is_none());
        assert!(find_check(&rep.checks, "version.alignment.stale_pid.owo-ptyd").is_none());
    }

    // 4. Direct proc_pidpath sanity check: macOS resolves self + ESRCH -> Unavailable; non-macOS -> Unavailable.
    #[cfg(target_os = "macos")]
    {
        match resolve_live_pid_executable(std::process::id()) {
            LiveExecutablePath::Path(p) => assert!(p.is_absolute(), "expected absolute path: {p:?}"),
            other => return Err(format!("expected Path for current pid, got {other:?}").into()),
        }
        assert_eq!(
            resolve_live_pid_executable(2_147_483_647),
            LiveExecutablePath::Unavailable,
            "ESRCH must map to Unavailable, never Unlinked"
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(
            resolve_live_pid_executable(std::process::id()),
            LiveExecutablePath::Unavailable
        );
    }

    Ok(())
}
