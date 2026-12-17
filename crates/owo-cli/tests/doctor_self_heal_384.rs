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
    render_component_plist, render_owod_plist, resolve_launchd_path,
    resolve_launchd_path_with_owo_home, CommandOutput, DaemonAction, DaemonEnv, LaunchctlRunner,
    BUDDY_BUNDLE_ID, LEGACY_CONTROL_UI_LABEL, MUX_BUNDLE_ID, OWOD_LAUNCHD_LABEL,
    PTYD_LAUNCHD_LABEL, UPDATER_ENV_FILENAME, UPDATER_LAUNCHD_LABEL,
};
use owo_cli::doctor_backup::{
    discover_component_manifests_in_roots, is_valid_settings_url, parse_codesign_output,
    run_command_probe_bounded, run_doctor_with_host, run_doctor_with_roots, CodesignInfo,
    CommandProbeOutput, DoctorCheckResult, DoctorHostContext, HostInspector,
    ManifestDiscoveryRoots, RunningProcess,
};
use owo_cli::rpc_client::RpcError;
use owo_ctl::{
    CtlServerSession, CtlUnixListener, Envelope, ErrorObject, HelloSnapshot, ServerConfig,
    ThemePreset,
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

    // 3. Persist signing/toolchain env in $OWO_HOME/global/updater-env.json.
    let updater_env_path = owo_home.join("global").join(UPDATER_ENV_FILENAME);
    write_json_0600(
        &updater_env_path,
        &json!({
            "OWO_CODESIGN_IDENTITY": "Developer ID Application: OwO Test (TEAM123456)",
            "OWO_TEAM_ID": "TEAM123456",
            "CARGO_HOME": "/tmp/owo384-cargo",
            "RUSTUP_HOME": "/tmp/owo384-rustup",
            "PATH": "/tmp/owo384-cargo/bin:/usr/bin"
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

    // 6. Security: symlinked updater-env.json fails closed.
    let target = tmp.path().join("elsewhere.json");
    fs::write(&target, r#"{"OWO_DEV_CERT":"bad"}"#)?;
    symlink(&target, &updater_env_path)?;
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
                args: vec!["serve".to_owned()],
            },
            RunningProcess {
                pid: 1002,
                executable: new_rel.join("libexec/owo-ptyd"),
                args: vec!["serve".to_owned()],
            },
            RunningProcess {
                pid: 1003,
                executable: old_rel.join("libexec/owo-authd"),
                args: vec!["--serve".to_owned()],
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

    // 3. Direct bounded runner checks: timeout + 64 KiB cap without deadlock.
    let slow_bin = prefix.join("libexec/slow-probe");
    write_exec_script(&slow_bin, "#!/bin/sh\nsleep 5\n")?;
    let timed = run_command_probe_bounded(
        &slow_bin,
        &[],
        &owo_home,
        &sock,
        Duration::from_millis(150),
        64 * 1024,
    )?;
    assert!(timed.timed_out);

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
        // Expect 2 doctor runs (non-fix, then --fix); each run makes 1 raw probe + 1 RPC session.
        let mut req_perm_calls = Vec::new();
        for run_idx in 0..2u32 {
            if let Ok((stream, _)) = listener.accept_verified() {
                drop(stream);
            }
            if let Ok((stream, peer)) = listener.accept_verified() {
                let mut session = CtlServerSession::new(stream, peer);
                let cfg = ServerConfig::default();
                let snap = HelloSnapshot {
                    theme_preset: Some(ThemePreset::OwoBrass),
                    config_rev: 1,
                };
                if session
                    .accept_hello(&cfg, format!("ses_000000000000002{run_idx}"), snap)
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
                            let svc = params
                                .get("service_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let m = params
                                .get("method")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            req_perm_calls.push(format!("{svc}:{m}"));
                            if svc == "hw" {
                                let res: Map<String, Value> = serde_json::from_value(json!({
                                    "result": {
                                        "status": "granted",
                                        "prompted": true,
                                        "opened_settings": false,
                                        "requires_restart": false
                                    }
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
            }
        }
        req_perm_calls
    });

    // Run 1: check-only reports TCC statuses without invoking request_permission or open_settings_url.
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
    assert!(ctx.inspector.open_settings_url("x-apple.systempreferences:noop").is_ok());
    inspector.opened_urls.clear();

    // Run 2: --fix sequentially invokes request_permission and falls back to validated settings_url.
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
        inspector.opened_urls,
        vec![
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
                .to_owned()
        ]
    );
    assert_eq!(
        calls,
        vec![
            "hw:hw.request_permission".to_owned(),
            "macros:macros.request_permission".to_owned(),
            "speak:speak.request_permission".to_owned(),
        ]
    );

    Ok(())
}
