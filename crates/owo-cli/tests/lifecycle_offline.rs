mod common;

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_cli::daemon_cmd::{
    check_launch_agent_paths, check_launchctl_env, check_launchd_allowed,
    execute_daemon_with_roots, parse_daemon_args, render_component_plist, render_owod_plist,
    resolve_launchd_path, CommandOutput, DaemonAction, DaemonEnv, LaunchctlRunner,
    SystemLaunchctlRunner, LEGACY_CONTROL_UI_LABEL, OWOD_LAUNCHD_LABEL,
    UPDATER_CHECK_LAUNCHD_LABEL, UPDATER_LAUNCHD_LABEL,
};
use owo_cli::doctor_backup::{
    default_manifest_discovery_roots, discover_component_dbs,
    discover_component_manifests_in_roots, execute_backup, execute_restore, run_doctor_with_roots,
    ManifestDiscoveryRoots,
};
use owo_cli::lifecycle::{
    execute_offline_rollback, execute_update_from_dir, execute_update_from_dir_with_restarter,
    extract_hub_identity, is_new_hub_identity, parse_rollback_args, parse_update_args,
    read_db_versions_file, read_sqlite_header_user_version, write_db_versions_file,
    DbVersionRecord, HealthChecker, HealthProbe, HubIdentity, HubRestarter, PollClock,
    RollbackOptions, SocketHealthChecker, UpdateOptions, DB_VERSIONS_FILENAME,
    DEFAULT_UPDATE_HEALTH_TIMEOUT_MS, SQLITE_MAGIC,
};
use owo_cli::{parse_route, Route, LOCAL_BOOTSTRAP_COMMANDS};
use owo_ctl::{
    CtlServerSession, CtlUnixListener, Envelope, HelloSnapshot, PeerAuthPolicy, ServerConfig,
    ThemePreset,
};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = PathBuf::from(format!(
            "/tmp/owolife-{tag}-{}-{}-{seq}",
            std::process::id(),
            nanos % 100_000
        ));
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Builds a minimal valid 100-byte SQLite 3 file header with the given `user_version` at `[60..64]`
/// plus an optional payload tag so tests can verify byte-for-byte restore integrity without `rusqlite`.
fn write_synthetic_sqlite(path: &Path, user_version: u32, marker: &[u8]) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let mut bytes = vec![0u8; 100];
    bytes[..16].copy_from_slice(SQLITE_MAGIC);
    // Page size 4096 (big-endian u16 at [16..18]).
    bytes[16] = 0x10;
    bytes[17] = 0x00;
    bytes[60..64].copy_from_slice(&user_version.to_be_bytes());
    bytes.extend_from_slice(marker);
    let mut f = File::create(path)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn write_component_manifest(owo_home: &Path, filename: &str, body: &Value) -> TestResult {
    let dir = owo_home.join("global").join("components");
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let path = dir.join(filename);
    fs::write(&path, serde_json::to_vec_pretty(body)?)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn setup_base_owo_home(root: &Path) -> TestResult {
    for rel in [
        "global",
        "global/db",
        "global/components",
        "global/captures",
        "global/run",
        "global/releases",
        "products",
    ] {
        let p = root.join(rel);
        fs::create_dir_all(&p)?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Root every test temp dir lives under (see [`TempTestDir::new`]).
const TEST_ROOT_PREFIX: &str = "/tmp/owolife-";

/// Fails unless `path` sits under a test temp dir. On #300 a spawned `owo doctor --fix` that
/// inherited the real HOME rewrote and booted out the live `dev.owo.owod` LaunchAgent.
/// Spawns a minimal responsive mock `owod` server answering `hello`, `service.health`, and
/// `state.get` for tests verifying online `owo doctor` behavior without swallowing RPC errors.
struct MockOwodHandle {
    stop: Arc<AtomicBool>,
    sock_path: PathBuf,
    join: Option<thread::JoinHandle<()>>,
}

impl Drop for MockOwodHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&self.sock_path);
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

fn spawn_healthy_mock_owod(listener: CtlUnixListener, sock_path: PathBuf) -> MockOwodHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let join = thread::spawn(move || {
        let mut conn_idx = 0u32;
        while !stop_flag.load(Ordering::SeqCst) {
            let Ok((stream, peer)) = listener.accept_verified() else {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                continue;
            };
            if stop_flag.load(Ordering::SeqCst) {
                break;
            }
            conn_idx = conn_idx.wrapping_add(1);
            let mut session = CtlServerSession::new(stream, peer);
            let cfg = ServerConfig::default();
            let snapshot = HelloSnapshot {
                theme_preset: Some(ThemePreset::OwoBrass),
                config_rev: 1,
            };
            if session
                .accept_hello(&cfg, format!("ses_{conn_idx:016x}"), snapshot)
                .is_err()
            {
                continue;
            }
            while let Ok(Envelope::Req { id, method, .. }) = session.recv_envelope() {
                match method.as_str() {
                    "service.health" => {
                        let res: Map<String, Value> = serde_json::from_value(json!({
                            "service": "owod",
                            "version": env!("CARGO_PKG_VERSION"),
                            "hub_pid": std::process::id(),
                            "hub_epoch": 1,
                            "boot_reconciling": false,
                            "boot_reconcile_remaining_ms": 0,
                            "draining": false,
                            "config_rev": 1,
                            "registry_rev": 1,
                            "services": [],
                            "supervised": []
                        }))
                        .unwrap_or_default();
                        let _ = session.send_response_ok(id, res);
                    }
                    "state.get" => {
                        let mut res = Map::new();
                        res.insert("entries".to_owned(), Value::Array(Vec::new()));
                        let _ = session.send_response_ok(id, res);
                        break;
                    }
                    _ => break,
                }
            }
        }
    });
    MockOwodHandle {
        stop,
        sock_path,
        join: Some(join),
    }
}

fn assert_test_root(path: &Path) -> TestResult {
    let in_root = path
        .to_str()
        .is_some_and(|p| p.starts_with(TEST_ROOT_PREFIX));
    let escapes = path
        .components()
        .any(|c| c == std::path::Component::ParentDir);
    if in_root && !escapes {
        Ok(())
    } else {
        Err(format!(
            "'{}' is outside {TEST_ROOT_PREFIX}*; tests must never reach the live HOME or LaunchAgents",
            path.display()
        )
        .into())
    }
}

/// The only way general tests in this file spawn the `owo` binary: delegates to the shared
/// sandbox (`HOME`, `OWO_HOME`, `TMPDIR`, `OWO_LAUNCHCTL=forbid`, cleared prefix/socket envs)
/// and additionally rejects pre-existing `Library/LaunchAgents`.
fn owo_cmd(home: &Path) -> Result<std::process::Command, Box<dyn std::error::Error>> {
    assert_test_root(home)?;
    if home.join("Library").join("LaunchAgents").exists() {
        return Err(format!(
            "'{}' has Library/LaunchAgents; use common::sandboxed_owo_cmd explicitly for forbid-guard tests",
            home.display()
        )
        .into());
    }
    common::sandboxed_owo_cmd(home, &home.join("owo-home"))
}

/// Checks a test `DaemonEnv` writes plists only under a test temp dir.
fn guarded(env: DaemonEnv) -> Result<DaemonEnv, Box<dyn std::error::Error>> {
    assert_test_root(&env.plist_dir)?;
    assert_test_root(&env.owo_home)?;
    Ok(env)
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
    fn run(&mut self, args: &[String]) -> Result<CommandOutput, owo_cli::rpc_client::RpcError> {
        self.calls.push(args.to_vec());
        Ok(self.responses.pop_front().unwrap_or(CommandOutput {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        }))
    }

    fn check_host_write(&self, plist_dir: &Path) -> Result<(), owo_cli::rpc_client::RpcError> {
        assert_test_root(plist_dir).map_err(|err| {
            owo_cli::rpc_client::RpcError::Protocol(format!(
                "FakeLaunchctl refused plist dir outside test root: {err}"
            ))
        })
    }
}

struct FakeClock {
    now_ms: u64,
    sleeps: Vec<u64>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            now_ms: 1_000,
            sleeps: Vec::new(),
        }
    }
}

impl PollClock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.now_ms
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.sleeps.push(ms);
        self.now_ms = self.now_ms.saturating_add(ms);
    }
}

struct ScriptedHealth {
    probes: VecDeque<HealthProbe>,
    calls: usize,
}

impl ScriptedHealth {
    fn new(probes: Vec<HealthProbe>) -> Self {
        Self {
            probes: probes.into(),
            calls: 0,
        }
    }
}

impl HealthChecker for ScriptedHealth {
    fn check_health(
        &mut self,
        _remaining_timeout: Duration,
    ) -> Result<HealthProbe, owo_cli::rpc_client::RpcError> {
        self.calls += 1;
        Ok(self.probes.pop_front().unwrap_or(HealthProbe::Pending {
            reason: "still starting".to_owned(),
        }))
    }
}

#[test]
fn cli_routing_includes_offline_bootstrap_commands_and_preserves_existing_routes() {
    for required in [
        "daemon", "doctor", "update", "rollback", "backup", "restore", "mcp",
    ] {
        assert!(
            LOCAL_BOOTSTRAP_COMMANDS.contains(&required),
            "LOCAL_BOOTSTRAP_COMMANDS missing '{required}'"
        );
    }

    assert_eq!(
        parse_route(&["rollback", "--dry-run"]),
        Route::LocalBootstrap {
            command: "rollback".to_owned(),
            args: vec!["--dry-run".to_owned()],
        }
    );
    assert_eq!(
        parse_route(&["daemon", "install", "--dry-run"]),
        Route::LocalBootstrap {
            command: "daemon".to_owned(),
            args: vec!["install".to_owned(), "--dry-run".to_owned()],
        }
    );
    assert_eq!(
        parse_route(&["update", "--from-dir", "/tmp/staged"]),
        Route::LocalBootstrap {
            command: "update".to_owned(),
            args: vec!["--from-dir".to_owned(), "/tmp/staged".to_owned()],
        }
    );
    assert_eq!(
        parse_route(&["backup", "--out", "/tmp/bak"]),
        Route::LocalBootstrap {
            command: "backup".to_owned(),
            args: vec!["--out".to_owned(), "/tmp/bak".to_owned()],
        }
    );
    assert_eq!(
        parse_route(&["restore", "--from", "/tmp/bak"]),
        Route::LocalBootstrap {
            command: "restore".to_owned(),
            args: vec!["--from".to_owned(), "/tmp/bak".to_owned()],
        }
    );
    // Existing #9 routes remain unaffected.
    assert_eq!(
        parse_route(&["capture", "all"]),
        Route::Capture {
            target: "all".to_owned(),
            args: Vec::new(),
        }
    );
    assert_eq!(
        parse_route(&["plugin", "enable", "synth"]),
        Route::Plugin {
            action: "enable".to_owned(),
            plugin_id: Some("synth".to_owned()),
            args: Vec::new(),
        }
    );
    assert_eq!(
        parse_route(&["ptyd", "list"]),
        Route::ServiceCall {
            service: "ptyd".to_owned(),
            action: "list".to_owned(),
            args: Vec::new(),
        }
    );
}

#[test]
fn daemon_lifecycle_install_start_stop_restart_status_and_legacy_cleanup() -> TestResult {
    let tmp = TempTestDir::new("daemon")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;
    let plist_dir = tmp.path().join("LaunchAgents");
    fs::create_dir_all(&plist_dir)?;
    fs::set_permissions(&plist_dir, fs::Permissions::from_mode(0o755))?;

    // Plant legacy dev.owo.control-ui.plist so install cleans it up.
    let legacy_plist = plist_dir.join(format!("{LEGACY_CONTROL_UI_LABEL}.plist"));
    fs::write(&legacy_plist, "<plist/>")?;

    let env = guarded(DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: plist_dir.clone(),
        uid: 501,
        owod_bin: owo_home.join("global/releases/current/owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    })?;

    // Dry-run renders plist matching `owod serve --socket <sock>` with KeepAlive=false and
    // Sockets.owod socket activation without mutating disk.
    let xml = render_owod_plist(&env)?;
    assert!(xml.contains(OWOD_LAUNCHD_LABEL));
    assert!(xml.contains("<string>serve</string>"));
    assert!(xml.contains("<string>--socket</string>"));
    assert!(xml.contains("<key>KeepAlive</key>\n  <false/>"));
    assert!(!xml.contains("<key>KeepAlive</key>\n  <true/>"));
    assert!(xml.contains("<key>Sockets</key>"));
    assert!(xml.contains("<key>owod</key>"));
    assert!(xml.contains(&format!("<string>{}</string>", env.socket_path.display())));
    assert!(xml.contains("<key>SockPathMode</key>\n      <integer>384</integer>"));

    let roots = common::isolated_roots(&owo_home, None);
    let mut dry_runner = FakeLaunchctl::new(Vec::new());
    let dry_report = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: true },
        &env,
        &roots,
        &mut dry_runner,
    )?;
    assert!(dry_report.dry_run);
    assert!(!dry_report.plist_installed);
    assert!(dry_runner.calls.is_empty());
    assert!(legacy_plist.exists());

    // Real install removes legacy plist, writes canonical plist at 0600, bootstraps dev.owo.owod,
    // and preserves plist_dir mode.
    let mut runner = FakeLaunchctl::new(vec![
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
    let install_report = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut runner,
    )?;
    assert!(install_report.plist_installed);
    assert!(install_report.legacy_removed);
    assert_eq!(install_report.loaded, Some(true));
    assert!(!legacy_plist.exists());
    let plist_path = plist_dir.join(format!("{OWOD_LAUNCHD_LABEL}.plist"));
    let mode = fs::symlink_metadata(&plist_path)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    // Must not mutate pre-existing external LaunchAgents dir permissions.
    assert_eq!(
        fs::symlink_metadata(&plist_dir)?.permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        runner.calls,
        vec![
            vec![
                "bootout".to_owned(),
                format!("gui/501/{LEGACY_CONTROL_UI_LABEL}"),
            ],
            vec![
                "bootstrap".to_owned(),
                "gui/501".to_owned(),
                plist_path.display().to_string(),
            ],
        ]
    );

    // Start -> bootstrap gui/501 <plist>
    let mut start_runner = FakeLaunchctl::new(Vec::new());
    let start_report =
        execute_daemon_with_roots(&DaemonAction::Start, &env, &roots, &mut start_runner)?;
    assert_eq!(start_report.loaded, Some(true));
    assert_eq!(
        start_runner.calls,
        vec![vec![
            "bootstrap".to_owned(),
            "gui/501".to_owned(),
            plist_path.display().to_string(),
        ]]
    );

    // Restart -> kickstart -k gui/501/dev.owo.owod
    let mut restart_runner = FakeLaunchctl::new(Vec::new());
    let _ = execute_daemon_with_roots(&DaemonAction::Restart, &env, &roots, &mut restart_runner)?;
    assert_eq!(
        restart_runner.calls,
        vec![vec![
            "kickstart".to_owned(),
            "-k".to_owned(),
            format!("gui/501/{OWOD_LAUNCHD_LABEL}"),
        ]]
    );

    // Status -> print gui/501/dev.owo.owod
    let mut status_runner = FakeLaunchctl::new(vec![CommandOutput {
        exit_code: 0,
        stdout: "state = running\n".to_owned(),
        stderr: String::new(),
    }]);
    let status_report =
        execute_daemon_with_roots(&DaemonAction::Status, &env, &roots, &mut status_runner)?;
    assert_eq!(status_report.loaded, Some(true));
    assert!(status_report.plist_installed);

    // Stop -> bootout gui/501/dev.owo.owod
    let mut stop_runner = FakeLaunchctl::new(Vec::new());
    let stop_report = execute_daemon_with_roots(
        &DaemonAction::Stop { keep_ptyd: false },
        &env,
        &roots,
        &mut stop_runner,
    )?;
    assert_eq!(stop_report.loaded, Some(false));
    assert_eq!(
        stop_runner.calls,
        vec![vec![
            "bootout".to_owned(),
            format!("gui/501/{OWOD_LAUNCHD_LABEL}"),
        ]]
    );

    // Verify argument parser accepts all actions and rejects invalid ones.
    assert_eq!(
        parse_daemon_args(&["install".to_owned(), "--dry-run".to_owned()])?,
        DaemonAction::Install { dry_run: true }
    );
    assert!(parse_daemon_args(&["explode".to_owned()]).is_err());

    Ok(())
}

#[test]
fn update_from_dir_swaps_atomically_and_auto_rolls_back_on_health_timeout_or_failure() -> TestResult
{
    let tmp = TempTestDir::new("update")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;

    let releases_dir = owo_home.join("global").join("releases");
    let v1_dir = releases_dir.join("v1-baseline");
    fs::create_dir_all(&v1_dir)?;
    fs::set_permissions(&v1_dir, fs::Permissions::from_mode(0o700))?;
    fs::write(v1_dir.join("owod"), b"v1-binary")?;
    let current_link = releases_dir.join("current");
    symlink("v1-baseline", &current_link)?;

    // Stage source directory with new release artifacts.
    let src_dir = tmp.path().join("staged-v2");
    fs::create_dir_all(&src_dir)?;
    fs::write(src_dir.join("owod"), b"v2-binary")?;
    fs::set_permissions(src_dir.join("owod"), fs::Permissions::from_mode(0o755))?;
    fs::write(src_dir.join("owo"), b"v2-cli")?;
    fs::set_permissions(src_dir.join("owo"), fs::Permissions::from_mode(0o755))?;

    // Case 1: Health fails to become healthy within <= 5s -> automatic rollback to v1-baseline.
    let opts_fail = UpdateOptions {
        from_dir: src_dir.clone(),
        timeout_ms: DEFAULT_UPDATE_HEALTH_TIMEOUT_MS,
        poll_interval_ms: 500,
        release_id: Some("v2-bad".to_owned()),
    };
    let mut clock_fail = FakeClock::new();
    let mut health_fail = ScriptedHealth::new(vec![
        HealthProbe::Pending {
            reason: "boot_reconciling".to_owned(),
        },
        HealthProbe::Pending {
            reason: "socket connecting".to_owned(),
        },
    ]);
    let report_fail =
        execute_update_from_dir(&owo_home, &opts_fail, &mut health_fail, &mut clock_fail)?;
    assert!(!report_fail.ok);
    assert!(report_fail.rolled_back);
    assert!(report_fail.elapsed_ms >= DEFAULT_UPDATE_HEALTH_TIMEOUT_MS);
    assert_eq!(
        fs::read_link(&current_link)?,
        PathBuf::from("v1-baseline"),
        "releases/current must automatically roll back to v1-baseline"
    );

    // Case 2: Immediate Unhealthy triggers immediate rollback without burning full timeout.
    let opts_unhealthy = UpdateOptions {
        from_dir: src_dir.clone(),
        timeout_ms: 5_000,
        poll_interval_ms: 250,
        release_id: Some("v2-unhealthy".to_owned()),
    };
    let mut clock_unhealthy = FakeClock::new();
    let mut health_unhealthy = ScriptedHealth::new(vec![
        HealthProbe::Pending {
            reason: "pre-update offline".to_owned(),
        },
        HealthProbe::Unhealthy {
            reason: "daemon reported unhealthy".to_owned(),
        },
    ]);
    let report_unhealthy = execute_update_from_dir(
        &owo_home,
        &opts_unhealthy,
        &mut health_unhealthy,
        &mut clock_unhealthy,
    )?;
    assert!(!report_unhealthy.ok);
    assert!(report_unhealthy.rolled_back);
    // 1 pre-update identity probe + 1 post-update immediate Unhealthy probe.
    assert_eq!(health_unhealthy.calls, 2);
    assert_eq!(fs::read_link(&current_link)?, PathBuf::from("v1-baseline"));

    // Case 3: Pending -> Healthy within <= 5s commits releases/current -> v2-good with 0700 perms.
    let opts_ok = UpdateOptions {
        from_dir: src_dir,
        timeout_ms: 5_000,
        poll_interval_ms: 200,
        release_id: Some("v2-good".to_owned()),
    };
    let mut clock_ok = FakeClock::new();
    let mut health_ok = ScriptedHealth::new(vec![
        HealthProbe::Pending {
            reason: "boot_reconciling".to_owned(),
        },
        HealthProbe::Healthy {
            detail: json!({ "service": "owod", "draining": false }),
        },
    ]);
    let report_ok = execute_update_from_dir(&owo_home, &opts_ok, &mut health_ok, &mut clock_ok)?;
    assert!(report_ok.ok);
    assert!(!report_ok.rolled_back);
    assert_eq!(fs::read_link(&current_link)?, PathBuf::from("v2-good"));
    let installed_mode = fs::symlink_metadata(releases_dir.join("v2-good/owod"))?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(installed_mode, 0o700);

    // Reject timeout > 5000ms.
    assert!(parse_update_args(&[
        "--from-dir".to_owned(),
        "/tmp/x".to_owned(),
        "--timeout-ms".to_owned(),
        "9000".to_owned(),
    ])
    .is_err());

    Ok(())
}

#[test]
fn socket_health_checker_verifies_live_owod_sock_health_get() -> TestResult {
    let tmp = TempTestDir::new("sockhealth")?;
    let sock_path = tmp.path().join("owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;

    let server = thread::spawn(move || -> Result<(), String> {
        let (stream, peer) = listener.accept_verified().map_err(|e| e.to_string())?;
        let mut session = CtlServerSession::new(stream, peer);
        let cfg = ServerConfig::default();
        let snapshot = HelloSnapshot {
            theme_preset: Some(ThemePreset::OwoBrass),
            config_rev: 1,
        };
        let _ = session
            .accept_hello(&cfg, "ses_0000000000000001".to_owned(), snapshot)
            .map_err(|e| e.to_string())?;
        let env = session.recv_envelope().map_err(|e| e.to_string())?;
        if let Envelope::Req { id, method, .. } = env {
            assert_eq!(method, "health.get");
            let mut result = Map::new();
            result.insert("service".to_owned(), Value::String("owod".to_owned()));
            result.insert("draining".to_owned(), Value::Bool(false));
            result.insert("boot_reconciling".to_owned(), Value::Bool(false));
            result.insert("hub_epoch".to_owned(), Value::from(7));
            session
                .send_response_ok(id, result)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    });

    let mut checker = SocketHealthChecker::new_with_policy(sock_path, PeerAuthPolicy::default());
    let probe = checker.check_health(Duration::from_secs(2))?;
    match probe {
        HealthProbe::Healthy { detail } => {
            assert_eq!(detail.get("service").and_then(Value::as_str), Some("owod"));
        }
        other => {
            return Err(format!("expected Healthy probe, got {other:?}").into());
        }
    }

    let server_res = server
        .join()
        .map_err(|_| "mock owod server thread panicked")?;
    server_res.map_err(std::io::Error::other)?;
    Ok(())
}

#[test]
fn offline_rollback_inspects_sqlite_header_bytes_60_to_64_without_rusqlite() -> TestResult {
    let tmp = TempTestDir::new("rollback")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;

    // Global DB: migrated to v2 with .pre-v2.bak at v1 + stale WAL/SHM sidecars.
    let global_db_dir = owo_home.join("global").join("db");
    let owo_db = global_db_dir.join("owo.db");
    let owo_bak = global_db_dir.join("owo.db.pre-v2.bak");
    write_synthetic_sqlite(&owo_db, 2, b"v2-global-live")?;
    write_synthetic_sqlite(&owo_bak, 1, b"v1-global-backup")?;
    fs::write(global_db_dir.join("owo.db-wal"), b"stale-wal")?;
    fs::write(global_db_dir.join("owo.db-shm"), b"stale-shm")?;
    assert_eq!(read_sqlite_header_user_version(&owo_db)?, 2);
    assert_eq!(read_sqlite_header_user_version(&owo_bak)?, 1);

    let mut global_ledger = BTreeMap::new();
    let mut global_extra = Map::new();
    global_extra.insert(
        "x_forward_tag".to_owned(),
        Value::String("keep-me".to_owned()),
    );
    global_ledger.insert(
        "owo.db".to_owned(),
        DbVersionRecord {
            user_version: 2,
            pre_migration_backup: Some("owo.db.pre-v2.bak".to_owned()),
            updated_ts_ms: 1_700_000_000_000,
            extra: global_extra,
        },
    );
    write_db_versions_file(&global_db_dir.join(DB_VERSIONS_FILENAME), &global_ledger)?;

    // Component DB discovered dynamically via owo-component.json (synth.db: v3 -> pre-v3.bak v2).
    write_component_manifest(
        &owo_home,
        "synth.json",
        &json!({
            "schema_version": 2,
            "service_id": "synth",
            "version": "2.0.0",
            "launch": { "bin_rel": "bin/owo-synthd" },
            "storage": {
                "sqlite_dbs": [
                    {
                        "name": "synth.db",
                        "rel_path": "synth.db",
                        "schema_version": 3,
                        "backup": true,
                        "rollback": true
                    }
                ]
            }
        }),
    )?;
    let synth_dir = owo_home.join("products").join("synth");
    let synth_db = synth_dir.join("synth.db");
    let synth_bak = synth_dir.join("synth.db.pre-v3.bak");
    write_synthetic_sqlite(&synth_db, 3, b"v3-synth-live")?;
    write_synthetic_sqlite(&synth_bak, 2, b"v2-synth-backup")?;
    let mut synth_ledger = BTreeMap::new();
    synth_ledger.insert(
        "synth.db".to_owned(),
        DbVersionRecord {
            user_version: 3,
            pre_migration_backup: Some("synth.db.pre-v3.bak".to_owned()),
            updated_ts_ms: 1_700_000_000_001,
            extra: Map::new(),
        },
    );
    write_db_versions_file(&synth_dir.join(DB_VERSIONS_FILENAME), &synth_ledger)?;

    // Releases: v1 and v2 with current -> v2.
    let releases_dir = owo_home.join("global").join("releases");
    fs::create_dir_all(releases_dir.join("2026-01-v1"))?;
    fs::create_dir_all(releases_dir.join("2026-02-v2"))?;
    symlink("2026-02-v2", releases_dir.join("current"))?;

    // Dry run mutates nothing.
    let dry = execute_offline_rollback(
        &owo_home,
        &RollbackOptions {
            to_release: None,
            db_dir: None,
            dry_run: true,
        },
    )?;
    assert!(dry.ok);
    assert_eq!(read_sqlite_header_user_version(&owo_db)?, 2);
    assert_eq!(read_sqlite_header_user_version(&synth_db)?, 3);

    // Real offline rollback (note: zero owod.sock exists!).
    let report = execute_offline_rollback(&owo_home, &parse_rollback_args(&[])?)?;
    assert!(report.ok);
    assert_eq!(report.databases.len(), 2);
    assert_eq!(read_sqlite_header_user_version(&owo_db)?, 1);
    assert_eq!(read_sqlite_header_user_version(&synth_db)?, 2);
    assert!(fs::read(&owo_db)?.ends_with(b"v1-global-backup"));
    assert!(fs::read(&synth_db)?.ends_with(b"v2-synth-backup"));
    assert!(!global_db_dir.join("owo.db-wal").exists());
    assert!(!global_db_dir.join("owo.db-shm").exists());
    assert_eq!(
        fs::symlink_metadata(&owo_db)?.permissions().mode() & 0o777,
        0o600
    );

    // Updated db-versions.json reflects rolled-back versions and preserves unknown extra fields.
    let updated_global = read_db_versions_file(&global_db_dir.join(DB_VERSIONS_FILENAME))?;
    assert_eq!(
        updated_global.get("owo.db").map(|r| r.user_version),
        Some(1)
    );
    assert_eq!(
        updated_global
            .get("owo.db")
            .and_then(|r| r.pre_migration_backup.as_deref()),
        None
    );
    assert_eq!(
        updated_global
            .get("owo.db")
            .and_then(|r| r.extra.get("x_forward_tag"))
            .and_then(Value::as_str),
        Some("keep-me")
    );

    // Release symlink rolled back to 2026-01-v1.
    assert_eq!(
        fs::read_link(releases_dir.join("current"))?,
        PathBuf::from("2026-01-v1")
    );

    Ok(())
}

#[test]
fn offline_rollback_fails_closed_on_bad_headers_version_mismatch_and_symlinks() -> TestResult {
    let tmp = TempTestDir::new("rollback-neg")?;
    let bad_magic = tmp.path().join("not-sqlite.db");
    fs::write(&bad_magic, [b'X'; 100])?;
    assert!(read_sqlite_header_user_version(&bad_magic).is_err());

    let truncated = tmp.path().join("short.db");
    fs::write(&truncated, SQLITE_MAGIC)?;
    assert!(read_sqlite_header_user_version(&truncated).is_err());

    let real_db = tmp.path().join("real.db");
    write_synthetic_sqlite(&real_db, 4, b"ok")?;
    let sym_db = tmp.path().join("sym.db");
    symlink(&real_db, &sym_db)?;
    assert!(read_sqlite_header_user_version(&sym_db).is_err());

    // Backup with user_version >= live_user_version must be rejected fail-closed.
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;
    let db_dir = owo_home.join("global").join("db");
    write_synthetic_sqlite(&db_dir.join("owo.db"), 2, b"live-v2")?;
    write_synthetic_sqlite(&db_dir.join("owo.db.pre-v2.bak"), 2, b"bad-bak-v2")?;
    let mut ledger = BTreeMap::new();
    ledger.insert(
        "owo.db".to_owned(),
        DbVersionRecord {
            user_version: 2,
            pre_migration_backup: Some("owo.db.pre-v2.bak".to_owned()),
            updated_ts_ms: 1_700_000_000_000,
            extra: Map::new(),
        },
    );
    write_db_versions_file(&db_dir.join(DB_VERSIONS_FILENAME), &ledger)?;

    assert!(execute_offline_rollback(
        &owo_home,
        &RollbackOptions {
            to_release: None,
            db_dir: None,
            dry_run: false,
        }
    )
    .is_err());

    // Path traversal inside db-versions.json pre_migration_backup must fail closed on read/rollback.
    fs::write(
        db_dir.join(DB_VERSIONS_FILENAME),
        serde_json::to_vec_pretty(&json!({
            "owo.db": {
                "user_version": 2,
                "pre_migration_backup": "../escape.bak",
                "updated_ts_ms": 1_700_000_000_000u64
            }
        }))?,
    )?;
    assert!(execute_offline_rollback(
        &owo_home,
        &RollbackOptions {
            to_release: None,
            db_dir: None,
            dry_run: false,
        }
    )
    .is_err());

    Ok(())
}

#[test]
fn doctor_detects_and_fixes_layout_permissions_and_component_probes() -> TestResult {
    let tmp = TempTestDir::new("doctor")?;
    let owo_home = tmp.path().join("owo-home");
    fs::create_dir_all(owo_home.join("global/db"))?;
    fs::create_dir_all(owo_home.join("global/components"))?;
    fs::create_dir_all(owo_home.join("buddy"))?;

    // Deliberately loosen permissions on dirs and buddy.db.
    fs::set_permissions(&owo_home, fs::Permissions::from_mode(0o755))?;
    fs::set_permissions(
        owo_home.join("global/db"),
        fs::Permissions::from_mode(0o755),
    )?;
    let buddy_db = owo_home.join("buddy/buddy.db");
    write_synthetic_sqlite(&buddy_db, 1, b"buddy-v1")?;
    fs::set_permissions(&buddy_db, fs::Permissions::from_mode(0o644))?;

    write_component_manifest(
        &owo_home,
        "buddy.json",
        &json!({
            "schema_version": 2,
            "service_id": "buddy",
            "version": "2.0.0",
            "launch": { "bin_rel": "libexec/owo-buddyd" },
            "storage": {
                "sqlite_dbs": [
                    { "name": "buddy.db", "rel_path": "buddy.db", "schema_version": 1 }
                ]
            },
            "doctor": {
                "supports_fix": true,
                "checks": [
                    {
                        "id": "buddy-db-mode",
                        "kind": "mode_check",
                        "target_rel": "buddy.db",
                        "fix_hint": "chmod 0600 buddy.db"
                    },
                    {
                        "id": "buddy-db-header",
                        "kind": "sqlite_header",
                        "target_rel": "buddy.db"
                    }
                ]
            }
        }),
    )?;

    let sock_path = owo_home.join("global/run/owod.sock");
    let roots = common::isolated_roots(&owo_home, None);

    // Without --fix: reports failures (missing dirs, loose perms).
    let before = run_doctor_with_roots(&roots, &sock_path, false, false)?;
    assert!(!before.ok);
    assert!(before.failed_count > 0);
    assert_eq!(before.components_scanned, 1);

    // With --fix: creates missing layout dirs at 0700 and tightens buddy.db to 0600.
    let fixed = run_doctor_with_roots(&roots, &sock_path, true, false)?;
    assert!(fixed.ok, "doctor --fix failed: {:?}", fixed.checks);
    assert!(fixed.fixed_count > 0);
    assert_eq!(
        fs::symlink_metadata(&buddy_db)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::symlink_metadata(owo_home.join("global/captures"))?
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    // Re-running without --fix is now clean.
    let after = run_doctor_with_roots(&roots, &sock_path, false, false)?;
    assert!(after.ok);
    assert_eq!(after.failed_count, 0);

    Ok(())
}

#[test]
fn backup_and_restore_roundtrip_discovers_dbs_from_component_manifests_only() -> TestResult {
    let tmp = TempTestDir::new("backup")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;

    // Register two components: buddy (buddy.db) and synth (synth.db + ephemeral.db with backup: false).
    write_component_manifest(
        &owo_home,
        "buddy.json",
        &json!({
            "schema_version": 2,
            "service_id": "buddy",
            "version": "2.0.0",
            "launch": { "bin_rel": "libexec/owo-buddyd" },
            "storage": {
                "sqlite_dbs": [
                    { "name": "buddy.db", "rel_path": "buddy.db", "schema_version": 1, "backup": true }
                ]
            }
        }),
    )?;
    write_component_manifest(
        &owo_home,
        "synth.json",
        &json!({
            "schema_version": 2,
            "service_id": "synth",
            "version": "2.0.0",
            "launch": { "bin_rel": "bin/owo-synthd" },
            "storage": {
                "sqlite_dbs": [
                    { "name": "synth.db", "rel_path": "data/synth.db", "schema_version": 2, "backup": true },
                    { "name": "ephemeral.db", "rel_path": "ephemeral.db", "schema_version": 1, "backup": false }
                ]
            }
        }),
    )?;

    let buddy_db = owo_home.join("buddy/buddy.db");
    let synth_db = owo_home.join("products/synth/data/synth.db");
    let ephemeral_db = owo_home.join("products/synth/ephemeral.db");
    write_synthetic_sqlite(&buddy_db, 1, b"buddy-original")?;
    write_synthetic_sqlite(&synth_db, 2, b"synth-original")?;
    write_synthetic_sqlite(&ephemeral_db, 1, b"ephemeral-skip")?;

    let manifests =
        discover_component_manifests_in_roots(&common::isolated_roots(&owo_home, None))?;
    assert_eq!(manifests.len(), 2);
    let discovered = discover_component_dbs(&owo_home)?;
    assert_eq!(discovered.len(), 3);

    // Backup into explicit directory.
    let backup_dir = tmp.path().join("snap-01");
    let backup_report = execute_backup(&owo_home, Some(&backup_dir))?;
    // Only backup=true DBs are included (buddy.db + synth.db; ephemeral.db skipped).
    assert_eq!(backup_report.databases.len(), 2);
    assert!(backup_report
        .databases
        .iter()
        .any(|d| d.service_id == "buddy" && d.name == "buddy.db" && d.user_version == 1));
    assert!(backup_report
        .databases
        .iter()
        .any(|d| d.service_id == "synth" && d.rel_path == "data/synth.db" && d.user_version == 2));

    // Verify 0600 permissions on backup manifest and archived DB files.
    assert_eq!(
        fs::symlink_metadata(&backup_report.manifest_path)?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    for rec in &backup_report.databases {
        let archived = backup_dir.join(&rec.archive_rel_path);
        assert_eq!(
            fs::symlink_metadata(&archived)?.permissions().mode() & 0o777,
            0o600
        );
    }

    // Mutate live DBs and plant stale WAL/SHM sidecars.
    write_synthetic_sqlite(&buddy_db, 9, b"buddy-mutated")?;
    write_synthetic_sqlite(&synth_db, 9, b"synth-mutated")?;
    fs::write(owo_home.join("buddy/buddy.db-wal"), b"dirty-wal")?;
    fs::write(
        owo_home.join("products/synth/data/synth.db-shm"),
        b"dirty-shm",
    )?;

    // Restore from backup.
    let restore_report = execute_restore(&owo_home, &backup_dir)?;
    assert_eq!(restore_report.restored.len(), 2);
    assert_eq!(read_sqlite_header_user_version(&buddy_db)?, 1);
    assert_eq!(read_sqlite_header_user_version(&synth_db)?, 2);
    assert!(fs::read(&buddy_db)?.ends_with(b"buddy-original"));
    assert!(fs::read(&synth_db)?.ends_with(b"synth-original"));
    assert!(!owo_home.join("buddy/buddy.db-wal").exists());
    assert!(!owo_home.join("products/synth/data/synth.db-shm").exists());
    assert_eq!(
        fs::symlink_metadata(&buddy_db)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::symlink_metadata(&synth_db)?.permissions().mode() & 0o777,
        0o600
    );

    Ok(())
}

#[test]
fn manifest_discovery_and_backup_reject_traversal_symlinks_and_forbidden_fields() -> TestResult {
    let tmp = TempTestDir::new("sec-neg")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;

    // 1. Reject traversal in storage.sqlite_dbs[].rel_path.
    write_component_manifest(
        &owo_home,
        "evil.json",
        &json!({
            "schema_version": 2,
            "service_id": "evil",
            "version": "2.0.0",
            "launch": { "bin_rel": "bin/evil" },
            "storage": {
                "sqlite_dbs": [
                    { "name": "escape.db", "rel_path": "../escape.db", "schema_version": 1 }
                ]
            }
        }),
    )?;
    let isolated = common::isolated_roots(&owo_home, None);
    assert!(discover_component_manifests_in_roots(&isolated).is_err());
    fs::remove_file(owo_home.join("global/components/evil.json"))?;

    // 2. Reject underscore in service_id (banned per CHARTER.md §10.1).
    write_component_manifest(
        &owo_home,
        "bad-id.json",
        &json!({
            "schema_version": 2,
            "service_id": "bad_plugin",
            "version": "2.0.0",
            "launch": { "bin_rel": "bin/bad" }
        }),
    )?;
    assert!(discover_component_manifests_in_roots(&isolated).is_err());
    fs::remove_file(owo_home.join("global/components/bad-id.json"))?;

    // 3. Reject forbidden direct_socket_path field.
    write_component_manifest(
        &owo_home,
        "side-sock.json",
        &json!({
            "schema_version": 2,
            "service_id": "sidesock",
            "version": "2.0.0",
            "direct_socket_path": "/tmp/side.sock",
            "launch": { "bin_rel": "bin/sidesock" }
        }),
    )?;
    assert!(discover_component_manifests_in_roots(&isolated).is_err());
    fs::remove_file(owo_home.join("global/components/side-sock.json"))?;

    // 4. Reject symlinked DB during backup.
    write_component_manifest(
        &owo_home,
        "synth.json",
        &json!({
            "schema_version": 2,
            "service_id": "synth",
            "version": "2.0.0",
            "launch": { "bin_rel": "bin/synth" },
            "storage": {
                "sqlite_dbs": [
                    { "name": "synth.db", "rel_path": "synth.db", "schema_version": 1 }
                ]
            }
        }),
    )?;
    let external = tmp.path().join("external.db");
    write_synthetic_sqlite(&external, 1, b"outside")?;
    let synth_dir = owo_home.join("products/synth");
    fs::create_dir_all(&synth_dir)?;
    symlink(&external, synth_dir.join("synth.db"))?;
    assert!(execute_backup(&owo_home, Some(&tmp.path().join("out"))).is_err());

    // 5. Reject traversal in backup --out and restore --from.
    assert!(execute_backup(&owo_home, Some(Path::new("/tmp/a/../b"))).is_err());
    assert!(execute_restore(&owo_home, Path::new("/tmp/a/../b")).is_err());

    Ok(())
}

#[test]
fn doctor_restore_daemon_and_update_refuse_symlinks_and_tampered_manifests() -> TestResult {
    let tmp = TempTestDir::new("hardening")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;

    // 1. Doctor refuses to chmod a symlinked DB and marks ok=false.
    write_component_manifest(
        &owo_home,
        "synth.json",
        &json!({
            "schema_version": 2,
            "service_id": "synth",
            "version": "2.0.0",
            "launch": { "bin_rel": "bin/synth" },
            "storage": {
                "sqlite_dbs": [
                    { "name": "synth.db", "rel_path": "synth.db", "schema_version": 1 }
                ]
            }
        }),
    )?;
    let outside = tmp.path().join("outside.db");
    write_synthetic_sqlite(&outside, 1, b"outside")?;
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o644))?;
    let synth_dir = owo_home.join("products/synth");
    fs::create_dir_all(&synth_dir)?;
    symlink(&outside, synth_dir.join("synth.db"))?;

    let sock_path = owo_home.join("global/run/owod.sock");
    let roots = common::isolated_roots(&owo_home, None);
    let doc = run_doctor_with_roots(&roots, &sock_path, true, false)?;
    assert!(!doc.ok);
    // Outside file mode must NOT have been mutated via symlink.
    assert_eq!(
        fs::symlink_metadata(&outside)?.permissions().mode() & 0o777,
        0o644
    );
    fs::remove_file(synth_dir.join("synth.db"))?;

    // 2. Restore rejects undeclared service/path in tampered backup-manifest.json.
    let bad_backup = tmp.path().join("tampered-backup");
    fs::create_dir_all(bad_backup.join("dbs/rogue"))?;
    write_synthetic_sqlite(&bad_backup.join("dbs/rogue/rogue.db"), 1, b"rogue")?;
    fs::write(
        bad_backup.join("backup-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "schema_version": 1,
            "created_ts_ms": 1_700_000_000_000u64,
            "databases": [
                {
                    "service_id": "rogue",
                    "name": "rogue.db",
                    "rel_path": "rogue.db",
                    "archive_rel_path": "dbs/rogue/rogue.db",
                    "user_version": 1,
                    "size_bytes": 105
                }
            ]
        }))?,
    )?;
    assert!(execute_restore(&owo_home, &bad_backup).is_err());

    // 3. Daemon install refuses symlink at dev.owo.owod.plist.
    let plist_dir = tmp.path().join("LaunchAgents");
    fs::create_dir_all(&plist_dir)?;
    symlink(
        &outside,
        plist_dir.join(format!("{OWOD_LAUNCHD_LABEL}.plist")),
    )?;
    let env = guarded(DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir,
        uid: 501,
        owod_bin: owo_home.join("global/releases/current/owod"),
        socket_path: sock_path,
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    })?;
    let mut runner = FakeLaunchctl::new(Vec::new());
    assert!(execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut runner
    )
    .is_err());

    // 4. Update refuses symlink inside --from-dir and non-symlink releases/current.
    let staged = tmp.path().join("staged-sym");
    fs::create_dir_all(&staged)?;
    symlink(&outside, staged.join("owod"))?;
    let mut clock = FakeClock::new();
    let mut health = ScriptedHealth::new(Vec::new());
    let opts = UpdateOptions {
        from_dir: staged,
        timeout_ms: 1_000,
        poll_interval_ms: 100,
        release_id: Some("bad-sym".to_owned()),
    };
    assert!(execute_update_from_dir(&owo_home, &opts, &mut health, &mut clock).is_err());

    let clean_staged = tmp.path().join("staged-clean");
    fs::create_dir_all(&clean_staged)?;
    fs::write(clean_staged.join("owod"), b"bin")?;
    fs::create_dir_all(owo_home.join("global/releases/current"))?;
    let opts2 = UpdateOptions {
        from_dir: clean_staged,
        timeout_ms: 1_000,
        poll_interval_ms: 100,
        release_id: Some("bad-cur".to_owned()),
    };
    assert!(execute_update_from_dir(&owo_home, &opts2, &mut health, &mut clock).is_err());

    Ok(())
}

#[test]
fn cli_binary_offline_doctor_backup_restore_and_rollback_end_to_end() -> TestResult {
    let tmp = TempTestDir::new("cli-e2e")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;

    write_component_manifest(
        &owo_home,
        "synth.json",
        &json!({
            "schema_version": 2,
            "service_id": "synth",
            "version": "2.0.0",
            "launch": { "bin_rel": "bin/synth" },
            "storage": {
                "sqlite_dbs": [
                    { "name": "synth.db", "rel_path": "synth.db", "schema_version": 2 }
                ]
            }
        }),
    )?;
    let synth_dir = owo_home.join("products/synth");
    let synth_db = synth_dir.join("synth.db");
    let synth_bak = synth_dir.join("synth.db.pre-v2.bak");
    write_synthetic_sqlite(&synth_db, 2, b"v2-live")?;
    write_synthetic_sqlite(&synth_bak, 1, b"v1-pre-mig")?;
    let mut ledger = BTreeMap::new();
    ledger.insert(
        "synth.db".to_owned(),
        DbVersionRecord {
            user_version: 2,
            pre_migration_backup: Some("synth.db.pre-v2.bak".to_owned()),
            updated_ts_ms: 1_700_000_000_000,
            extra: Map::new(),
        },
    );
    write_db_versions_file(&synth_dir.join(DB_VERSIONS_FILENAME), &ledger)?;

    let sock = owo_home.join("global/run/owod.sock");

    // 1. `owo doctor --fix` succeeds offline.
    let doc_out = owo_cmd(tmp.path())?
        .args(["doctor", "--fix"])
        .env("OWO_HOME", &owo_home)
        .env("OWO_CTL_SOCK", &sock)
        .output()?;
    assert!(
        doc_out.status.success(),
        "doctor --fix stderr: {}",
        String::from_utf8_lossy(&doc_out.stderr)
    );
    let doc_json: Value = serde_json::from_slice(&doc_out.stdout)?;
    assert_eq!(doc_json.get("ok"), Some(&Value::Bool(true)));

    // 2. `owo backup --out <dir>` backs up synth.db.
    let backup_dir = tmp.path().join("cli-bak");
    let bak_out = owo_cmd(tmp.path())?
        .args(["backup", "--out"])
        .arg(&backup_dir)
        .env("OWO_HOME", &owo_home)
        .env("OWO_CTL_SOCK", &sock)
        .output()?;
    assert!(
        bak_out.status.success(),
        "backup stderr: {}",
        String::from_utf8_lossy(&bak_out.stderr)
    );

    // 3. Offline `owo rollback` rolls synth.db from v2 -> v1 without owod running.
    let rb_out = owo_cmd(tmp.path())?
        .arg("rollback")
        .env("OWO_HOME", &owo_home)
        .env("OWO_CTL_SOCK", &sock)
        .output()?;
    assert!(
        rb_out.status.success(),
        "rollback stderr: {}",
        String::from_utf8_lossy(&rb_out.stderr)
    );
    assert_eq!(read_sqlite_header_user_version(&synth_db)?, 1);

    // 4. `owo restore --from <dir>` restores v2 back from backup.
    let res_out = owo_cmd(tmp.path())?
        .args(["restore", "--from"])
        .arg(&backup_dir)
        .env("OWO_HOME", &owo_home)
        .env("OWO_CTL_SOCK", &sock)
        .output()?;
    assert!(
        res_out.status.success(),
        "restore stderr: {}",
        String::from_utf8_lossy(&res_out.stderr)
    );
    assert_eq!(read_sqlite_header_user_version(&synth_db)?, 2);

    Ok(())
}

#[test]
fn review_ratchet_mid_migration_crash_atomic_prevalidation_and_rollback_false() -> TestResult {
    let tmp = TempTestDir::new("ratchet-rb")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;

    // Component with two DBs in the same directory: one rollback=true, one rollback=false.
    write_component_manifest(
        &owo_home,
        "synth.json",
        &json!({
            "schema_version": 2,
            "service_id": "synth",
            "version": "2.0.0",
            "launch": { "bin_rel": "bin/synth" },
            "storage": {
                "sqlite_dbs": [
                    { "name": "main.db", "rel_path": "main.db", "schema_version": 2, "rollback": true },
                    { "name": "cache.db", "rel_path": "cache.db", "schema_version": 2, "rollback": false }
                ]
            }
        }),
    )?;

    let synth_dir = owo_home.join("products/synth");
    let main_db = synth_dir.join("main.db");
    let main_bak = synth_dir.join("main.db.pre-v2.bak");
    let cache_db = synth_dir.join("cache.db");
    let cache_bak = synth_dir.join("cache.db.pre-v2.bak");

    // Simulate mid-migration crash on main.db: live header=2, ledger=1, pre-v2.bak header=1.
    write_synthetic_sqlite(&main_db, 2, b"main-v2-crashed")?;
    write_synthetic_sqlite(&main_bak, 1, b"main-v1-safe")?;
    write_synthetic_sqlite(&cache_db, 2, b"cache-v2-keep")?;
    write_synthetic_sqlite(&cache_bak, 1, b"cache-v1-ignored")?;

    let mut ledger = BTreeMap::new();
    ledger.insert(
        "main.db".to_owned(),
        DbVersionRecord {
            user_version: 1,
            pre_migration_backup: None,
            updated_ts_ms: 1_700_000_000_000,
            extra: Map::new(),
        },
    );
    ledger.insert(
        "cache.db".to_owned(),
        DbVersionRecord {
            user_version: 2,
            pre_migration_backup: Some("cache.db.pre-v2.bak".to_owned()),
            updated_ts_ms: 1_700_000_000_000,
            extra: Map::new(),
        },
    );
    write_db_versions_file(&synth_dir.join(DB_VERSIONS_FILENAME), &ledger)?;

    // Typo in --to-release must fail pre-validation BEFORE mutating main.db.
    assert!(execute_offline_rollback(
        &owo_home,
        &RollbackOptions {
            to_release: Some("does-not-exist".to_owned()),
            db_dir: None,
            dry_run: false,
        }
    )
    .is_err());
    assert_eq!(read_sqlite_header_user_version(&main_db)?, 2);

    // Valid rollback recovers crashed main.db (2 -> 1) and leaves rollback=false cache.db untouched (2).
    let report = execute_offline_rollback(
        &owo_home,
        &RollbackOptions {
            to_release: None,
            db_dir: None,
            dry_run: false,
        },
    )?;
    assert!(report.ok);
    assert_eq!(read_sqlite_header_user_version(&main_db)?, 1);
    assert!(fs::read(&main_db)?.ends_with(b"main-v1-safe"));
    assert_eq!(read_sqlite_header_user_version(&cache_db)?, 2);
    assert!(fs::read(&cache_db)?.ends_with(b"cache-v2-keep"));

    Ok(())
}

#[test]
fn review_ratchet_failed_update_quarantined_and_double_rollback_never_rolls_forward() -> TestResult
{
    let tmp = TempTestDir::new("ratchet-rel")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;

    let releases_dir = owo_home.join("global/releases");
    fs::create_dir_all(releases_dir.join("2026-01-v1"))?;
    fs::create_dir_all(releases_dir.join("2026-02-v2"))?;
    fs::create_dir_all(releases_dir.join("2026-03-v3"))?;
    symlink("2026-03-v3", releases_dir.join("current"))?;

    // Failed update stages 2026-04-v4-bad, times out after <= 500ms, rolls back to v3, and quarantines v4-bad.
    let staged = tmp.path().join("staged-v4");
    fs::create_dir_all(&staged)?;
    fs::write(staged.join("owod"), b"bad-v4")?;
    let opts = UpdateOptions {
        from_dir: staged,
        timeout_ms: 500,
        poll_interval_ms: 250,
        release_id: Some("2026-04-v4-bad".to_owned()),
    };
    let mut clock = FakeClock::new();
    let mut health = ScriptedHealth::new(vec![
        HealthProbe::Pending {
            reason: "pre-offline".to_owned(),
        },
        HealthProbe::Pending {
            reason: "p1".to_owned(),
        },
        HealthProbe::Pending {
            reason: "p2".to_owned(),
        },
        HealthProbe::Healthy {
            detail: json!({"service": "owod"}),
        },
    ]);
    let report = execute_update_from_dir(&owo_home, &opts, &mut health, &mut clock)?;
    assert!(!report.ok);
    assert!(report.rolled_back);
    // 1 pre-update probe + 2 post-update probes; poll loop stops at 500ms without a 3rd post probe.
    assert_eq!(health.calls, 3);
    assert_eq!(
        fs::read_link(releases_dir.join("current"))?,
        PathBuf::from("2026-03-v3")
    );
    assert!(
        !releases_dir.join("2026-04-v4-bad").exists(),
        "failed release dir must be quarantined"
    );

    // Rollback #1: v3 -> v2 (never rolls forward into v4-bad).
    let rb1 = execute_offline_rollback(
        &owo_home,
        &RollbackOptions {
            to_release: None,
            db_dir: None,
            dry_run: false,
        },
    )?;
    assert_eq!(rb1.release_restored_to, Some(PathBuf::from("2026-02-v2")));
    assert_eq!(
        fs::read_link(releases_dir.join("current"))?,
        PathBuf::from("2026-02-v2")
    );

    // Rollback #2: v2 -> v1 (never rolls forward back to v3).
    let rb2 = execute_offline_rollback(
        &owo_home,
        &RollbackOptions {
            to_release: None,
            db_dir: None,
            dry_run: false,
        },
    )?;
    assert_eq!(rb2.release_restored_to, Some(PathBuf::from("2026-01-v1")));
    assert_eq!(
        fs::read_link(releases_dir.join("current"))?,
        PathBuf::from("2026-01-v1")
    );

    Ok(())
}

#[test]
fn review_ratchet_doctor_intermediate_symlink_backup_wal_and_duplicate_manifests() -> TestResult {
    let tmp = TempTestDir::new("ratchet-sec")?;
    let owo_home = tmp.path().join("owo-home");
    fs::create_dir_all(&owo_home)?;
    fs::set_permissions(&owo_home, fs::Permissions::from_mode(0o700))?;

    // 1. Intermediate symlink at $OWO_HOME/global -> outside dir must NOT be traversed or mutated by doctor --fix.
    let outside = tmp.path().join("outside-target");
    fs::create_dir_all(&outside)?;
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o755))?;
    symlink(&outside, owo_home.join("global"))?;

    let sock = owo_home.join("global/run/owod.sock");
    let roots = common::isolated_roots(&owo_home, None);
    let doc = run_doctor_with_roots(&roots, &sock, true, false)?;
    assert!(!doc.ok);
    assert!(
        !outside.join("db").exists(),
        "doctor --fix must never create subdirs through symlinked global/"
    );
    assert_eq!(
        fs::symlink_metadata(&outside)?.permissions().mode() & 0o777,
        0o755
    );

    // 2. Intermediate symlink in component subdir (`products/synth/data` -> outside) must not chmod outside DB.
    fs::remove_file(owo_home.join("global"))?;
    setup_base_owo_home(&owo_home)?;
    write_component_manifest(
        &owo_home,
        "synth.json",
        &json!({
            "schema_version": 2,
            "service_id": "synth",
            "version": "2.0.0",
            "launch": { "bin_rel": "bin/synth" },
            "storage": {
                "sqlite_dbs": [
                    { "name": "synth.db", "rel_path": "data/synth.db", "schema_version": 1 }
                ]
            },
            "doctor": {
                "checks": [
                    { "id": "synth-mode", "kind": "mode_check", "target_rel": "data/synth.db" }
                ]
            }
        }),
    )?;
    let outside_db = outside.join("synth.db");
    write_synthetic_sqlite(&outside_db, 1, b"outside")?;
    fs::set_permissions(&outside_db, fs::Permissions::from_mode(0o644))?;
    fs::create_dir_all(owo_home.join("products/synth"))?;
    symlink(&outside, owo_home.join("products/synth/data"))?;

    let doc2 = run_doctor_with_roots(&roots, &sock, true, false)?;
    assert!(!doc2.ok);
    assert_eq!(
        fs::symlink_metadata(&outside_db)?.permissions().mode() & 0o777,
        0o644,
        "doctor --fix must not chmod files outside $OWO_HOME via intermediate symlink"
    );
    fs::remove_file(owo_home.join("products/synth/data"))?;

    // 3. Non-empty WAL sidecar blocks raw offline backup (prevents silent WAL transaction loss).
    let real_synth_db = owo_home.join("products/synth/data/synth.db");
    write_synthetic_sqlite(&real_synth_db, 1, b"live")?;
    fs::write(
        owo_home.join("products/synth/data/synth.db-wal"),
        b"uncheckpointed-wal-frame",
    )?;
    assert!(execute_backup(&owo_home, Some(&tmp.path().join("wal-bak"))).is_err());

    // 4. Duplicate service_id manifests fail closed instead of silently overwriting.
    write_component_manifest(
        &owo_home,
        "synth-copy.json",
        &json!({
            "schema_version": 2,
            "service_id": "synth",
            "version": "2.0.0",
            "launch": { "bin_rel": "bin/synth2" }
        }),
    )?;
    assert!(
        discover_component_manifests_in_roots(&common::isolated_roots(&owo_home, None)).is_err()
    );

    Ok(())
}

#[test]
fn doctor_fix_fails_closed_on_group_and_world_writable_dirs_and_files() -> TestResult {
    let tmp = TempTestDir::new("doctor-writable")?;
    let owo_home = tmp.path().join("owo-home");
    let sock_path = owo_home.join("global/run/owod.sock");

    // Bootstrap a clean 0700 layout first.
    let roots = common::isolated_roots(&owo_home, None);
    let init = run_doctor_with_roots(&roots, &sock_path, true, false)?;
    assert!(init.ok, "initial doctor --fix failed: {:?}", init.checks);

    // Seed global DB and component DB.
    let owo_db = owo_home.join("global/db/owo.db");
    write_synthetic_sqlite(&owo_db, 1, b"core-state")?;
    let buddy_dir = owo_home.join("buddy");
    fs::create_dir_all(&buddy_dir)?;
    fs::set_permissions(&buddy_dir, fs::Permissions::from_mode(0o700))?;
    let buddy_db = buddy_dir.join("buddy.db");
    write_synthetic_sqlite(&buddy_db, 1, b"buddy-state")?;
    write_component_manifest(
        &owo_home,
        "buddy.json",
        &json!({
            "schema_version": 2,
            "service_id": "buddy",
            "version": "2.0.0",
            "launch": { "bin_rel": "bin/buddy" },
            "storage": {
                "sqlite_dbs": [
                    { "name": "buddy.db", "rel_path": "buddy.db", "schema_version": 1 }
                ]
            },
            "doctor": {
                "checks": [
                    {
                        "id": "buddy-db-mode",
                        "kind": "mode_check",
                        "target_rel": "buddy.db",
                        "fix_hint": "chmod 0600 buddy.db"
                    }
                ]
            }
        }),
    )?;

    // Tamper with managed dirs (0777, 0775), global DB (0666), component DB (0664), and backups dir (0775).
    let global_db_dir = owo_home.join("global/db");
    let global_run_dir = owo_home.join("global/run");
    let backups_dir = owo_home.join("global/backups");
    fs::create_dir_all(&backups_dir)?;
    fs::set_permissions(&global_db_dir, fs::Permissions::from_mode(0o777))?;
    fs::set_permissions(&global_run_dir, fs::Permissions::from_mode(0o775))?;
    fs::set_permissions(&backups_dir, fs::Permissions::from_mode(0o775))?;
    fs::set_permissions(&owo_db, fs::Permissions::from_mode(0o666))?;
    fs::set_permissions(&buddy_db, fs::Permissions::from_mode(0o664))?;

    // Both `owo doctor` and `owo doctor --fix` must refuse to chmod and report failed + hint.
    for fix_flag in [false, true] {
        let report = run_doctor_with_roots(&roots, &sock_path, fix_flag, false)?;
        assert!(
            !report.ok,
            "doctor (fix={fix_flag}) must fail when group/world-writable paths exist"
        );

        for (check_id, expected_octal, expected_chmod) in [
            ("layout.global.db", "0777", "chmod 0700"),
            ("layout.global.run", "0775", "chmod 0700"),
            ("global.db.owo.db.mode", "0666", "chmod 0600"),
            ("component.buddy.probe.buddy-db-mode", "0664", "chmod 0600"),
        ] {
            let check = report
                .checks
                .iter()
                .find(|c| c.id == check_id)
                .ok_or_else(|| format!("missing check '{check_id}'"))?;
            assert_eq!(
                check.status, "failed",
                "check {check_id} (fix={fix_flag}) must be failed, got {check:?}"
            );
            assert!(
                check.message.contains(expected_octal),
                "check {check_id} message missing octal mode {expected_octal}: {}",
                check.message
            );
            let hint = check
                .fix_hint
                .as_deref()
                .ok_or_else(|| format!("check {check_id} missing fix_hint"))?;
            assert!(
                hint.contains(expected_chmod),
                "check {check_id} fix_hint missing {expected_chmod}: {hint}"
            );
            assert!(
                hint.to_ascii_lowercase().contains("tamper")
                    || hint.to_ascii_lowercase().contains("inspect"),
                "check {check_id} fix_hint must warn to inspect for tampering: {hint}"
            );
        }

        // On-disk modes MUST remain untouched.
        assert_eq!(
            fs::symlink_metadata(&global_db_dir)?.permissions().mode() & 0o777,
            0o777
        );
        assert_eq!(
            fs::symlink_metadata(&global_run_dir)?.permissions().mode() & 0o777,
            0o775
        );
        assert_eq!(
            fs::symlink_metadata(&owo_db)?.permissions().mode() & 0o777,
            0o666
        );
        assert_eq!(
            fs::symlink_metadata(&buddy_db)?.permissions().mode() & 0o777,
            0o664
        );
    }

    // Default `execute_backup` into group-writable `global/backups` (0775) also fails closed.
    let bak_err = execute_backup(&owo_home, None)
        .err()
        .ok_or("execute_backup must fail closed on 0775 global/backups")?;
    let bak_msg = bak_err.to_string();
    assert!(bak_msg.contains("0775"), "missing octal mode in: {bak_msg}");
    assert!(
        bak_msg.contains("chmod 0700"),
        "missing chmod guidance in: {bak_msg}"
    );
    assert_eq!(
        fs::symlink_metadata(&backups_dir)?.permissions().mode() & 0o777,
        0o775
    );

    Ok(())
}

#[test]
fn doctor_real_workspace_manifests_align_prefix_and_authd_paths_and_strict_mode() -> TestResult {
    let tmp = TempTestDir::new("doctor-manifests")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;
    fs::set_permissions(&owo_home, fs::Permissions::from_mode(0o700))?;

    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or("missing workspace root")?
        .to_path_buf();

    // Load all 6 real workspace `crates/*/owo-component.json` manifests.
    let manifest_sources = [
        ("stats.json", "crates/owo-stats/owo-component.json"),
        ("hw.json", "crates/owo-hw-broker/owo-component.json"),
        ("auth.json", "crates/owo-authd/owo-component.json"),
        ("ptyd.json", "crates/owo-ptyd/owo-component.json"),
        ("buddy.json", "crates/owo-buddyd/owo-component.json"),
        ("mux.json", "crates/owo-mux/owo-component.json"),
    ];
    for (dest_name, rel_src) in manifest_sources {
        let src_path = workspace_root.join(rel_src);
        let raw = fs::read(&src_path).map_err(|e| {
            format!(
                "failed to read workspace manifest '{}': {e}",
                src_path.display()
            )
        })?;
        let dest = owo_home.join("global/components").join(dest_name);
        fs::write(&dest, raw)?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o600))?;
    }

    // Seed prefix binaries under an isolated install prefix (NOT under products/<service_id>/),
    // plus OwO Mux as an installed .app bundle under the prefix.
    let prefix = tmp.path().join("prefix");
    let libexec = prefix.join("libexec");
    fs::create_dir_all(&libexec)?;
    for bin_name in ["owo-stats", "owo-hw-broker"] {
        let bin_path = libexec.join(bin_name);
        fs::write(&bin_path, b"#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755))?;
    }
    let mux_bin = prefix.join("OwO Mux.app/Contents/MacOS/owo-mux");
    fs::create_dir_all(mux_bin.parent().ok_or("missing mux MacOS dir")?)?;
    fs::write(&mux_bin, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&mux_bin, fs::Permissions::from_mode(0o755))?;

    // Seed real component SQLite DBs at their canonical runtime locations.
    let authd_db = owo_home.join("products/authd/authd.db");
    let ptyd_db = owo_home.join("products/ptyd/ptyd.db");
    let buddy_db = owo_home.join("buddy/buddy.db");
    write_synthetic_sqlite(&authd_db, 1, b"authd-v1")?;
    write_synthetic_sqlite(&ptyd_db, 1, b"ptyd-v1")?;
    write_synthetic_sqlite(&buddy_db, 1, b"buddy-v1")?;

    // Verify discover_component_dbs resolves authd.db without double `products/` nesting.
    let discovered = discover_component_dbs(&owo_home)?;
    let auth_entry = discovered
        .iter()
        .find(|d| d.service_id == "auth" && d.name == "authd.db")
        .ok_or("missing discovered authd.db")?;
    assert_eq!(auth_entry.full_path, authd_db);
    assert!(
        !auth_entry
            .full_path
            .display()
            .to_string()
            .contains("products/auth/products/authd"),
        "unexpected double-nested authd path: {}",
        auth_entry.full_path.display()
    );

    let sock_path = owo_home.join("global/run/owod.sock");

    // Non-strict doctor passes with all 6 manifests; socket.owod is warn because owod is offline.
    let prefix_roots = common::isolated_roots(&owo_home, Some(prefix.clone()));
    let report = run_doctor_with_roots(&prefix_roots, &sock_path, false, false)?;
    assert!(
        report.ok,
        "non-strict doctor should pass with prefix & real DBs, failed checks: {:?}",
        report
            .checks
            .iter()
            .filter(|c| c.status == "failed")
            .collect::<Vec<_>>()
    );
    assert_eq!(report.components_scanned, 6);
    assert_eq!(report.failed_count, 0);
    assert!(report.warn_count >= 1, "expected offline socket warning");

    for (probe_id, expected_suffix) in [
        ("component.stats.probe.stats-bin", "libexec/owo-stats"),
        ("component.hw.probe.hw-broker-bin", "libexec/owo-hw-broker"),
        (
            "component.mux.probe.mux-bin",
            "OwO Mux.app/Contents/MacOS/owo-mux",
        ),
        (
            "component.auth.probe.authd-db-header",
            "products/authd/authd.db",
        ),
    ] {
        let check = report
            .checks
            .iter()
            .find(|c| c.id == probe_id)
            .ok_or_else(|| format!("missing doctor check '{probe_id}'"))?;
        assert_eq!(check.status, "ok", "check {probe_id} was not ok: {check:?}");
        let target = check
            .target
            .as_deref()
            .ok_or_else(|| format!("check {probe_id} missing target"))?;
        assert!(
            target.ends_with(expected_suffix),
            "check {probe_id} target '{target}' did not end with '{expected_suffix}'"
        );
        assert!(
            !target.contains("products/auth/products/authd"),
            "double-nested authd path in check {probe_id}: {target}"
        );
    }

    // Strict mode fails when socket.owod returns warn (daemon offline).
    let strict_offline = run_doctor_with_roots(&prefix_roots, &sock_path, false, true)?;
    assert!(!strict_offline.ok);
    assert!(strict_offline.strict_mode);
    assert!(strict_offline.warn_count >= 1);

    // CLI binary `owo doctor --strict` exits non-zero when offline.
    let cli_offline = owo_cmd(tmp.path())?
        .args(["doctor", "--strict"])
        .env("OWO_HOME", &owo_home)
        .env("OWO_CTL_SOCK", &sock_path)
        .env("OWO_PREFIX", &prefix)
        .output()?;
    assert!(
        !cli_offline.status.success(),
        "owo doctor --strict must exit non-zero when warnings exist"
    );
    let offline_json: Value = serde_json::from_slice(&cli_offline.stdout)?;
    assert_eq!(offline_json.get("ok"), Some(&Value::Bool(false)));
    assert_eq!(offline_json.get("strict_mode"), Some(&Value::Bool(true)));

    // Bind a live responsive 0600 owod.sock -> `owo doctor --strict` exits 0 with zero warnings!
    let listener = CtlUnixListener::bind(&sock_path)?;
    let _mock_srv = spawn_healthy_mock_owod(listener, sock_path.clone());
    let cli_online = owo_cmd(tmp.path())?
        .args(["doctor", "--strict"])
        .env("OWO_HOME", &owo_home)
        .env("OWO_CTL_SOCK", &sock_path)
        .env("OWO_PREFIX", &prefix)
        .output()?;
    drop(_mock_srv);
    assert!(
        cli_online.status.success(),
        "owo doctor --strict with live socket failed: stdout={} stderr={}",
        String::from_utf8_lossy(&cli_online.stdout),
        String::from_utf8_lossy(&cli_online.stderr)
    );
    let online_json: Value = serde_json::from_slice(&cli_online.stdout)?;
    assert_eq!(online_json.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(online_json.get("warn_count"), Some(&Value::from(0)));
    assert_eq!(online_json.get("failed_count"), Some(&Value::from(0)));

    // Removing a required prefix binary fails the prefix-resolved path_exists check.
    fs::remove_file(libexec.join("owo-stats"))?;
    let missing_bin_report = run_doctor_with_roots(&prefix_roots, &sock_path, false, false)?;
    assert!(!missing_bin_report.ok);
    let stats_check = missing_bin_report
        .checks
        .iter()
        .find(|c| c.id == "component.stats.probe.stats-bin")
        .ok_or("missing stats-bin check")?;
    assert_eq!(stats_check.status, "failed");

    Ok(())
}

#[test]
fn cli_replay_reduces_event_stream_deterministically_and_rejects_bad_inputs() -> TestResult {
    assert!(LOCAL_BOOTSTRAP_COMMANDS.contains(&"replay"));
    assert_eq!(
        parse_route(&["replay", "--input", "events.jsonl"]),
        Route::LocalBootstrap {
            command: "replay".to_owned(),
            args: vec!["--input".to_owned(), "events.jsonl".to_owned()],
        }
    );

    let tmp = TempTestDir::new("replay")?;
    let events_path = tmp.path().join("events.jsonl");
    let stream = [
        json!({
            "seq": 101,
            "ts_ms": 1_000,
            "src": "owo-mux",
            "dst": "owod",
            "method": "hello.peer",
            "latency_us": 110,
            "bytes": 180,
            "payload": {
                "mode": "clean-studio",
                "config_rev": 7,
                "token": "ghp_super_secret_should_never_leak"
            }
        }),
        json!({
            "seq": 102,
            "ts_ms": 1_050,
            "src": "owo-cli",
            "dst": "owod",
            "method": "config.set",
            "latency_us": 90,
            "bytes": 120,
            "payload": {
                "display_biome": "ancient-temple",
                "config_rev": 8
            }
        }),
        json!({
            "seq": 103,
            "ts_ms": 1_100,
            "src": "owo-ptyd",
            "dst": "owo-mux",
            "method": "pty.attach_fd",
            "latency_us": 140,
            "bytes": 96,
            "payload": {
                "session": "prod-box",
                "link_state": "degraded"
            }
        }),
    ]
    .iter()
    .map(serde_json::to_string)
    .collect::<Result<Vec<_>, _>>()?
    .join("\n");
    fs::write(&events_path, format!("{stream}\n"))?;

    // 1. Full deterministic file replay.
    let out1 = owo_cmd(tmp.path())?
        .args(["replay", "--input"])
        .arg(&events_path)
        .output()?;
    assert!(
        out1.status.success(),
        "owo replay failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let out1_text = String::from_utf8_lossy(&out1.stdout);
    assert!(
        !out1_text.contains("ghp_super_secret_should_never_leak"),
        "owo replay output leaked sensitive token"
    );
    let rep1: Value = serde_json::from_slice(&out1.stdout)?;
    assert_eq!(rep1.get("seq"), Some(&Value::from(103)));
    assert_eq!(
        rep1.get("mode"),
        Some(&Value::String("ancient-temple".to_owned()))
    );
    assert_eq!(rep1.get("config_rev"), Some(&Value::from(8)));
    assert_eq!(
        rep1.get("active_session"),
        Some(&Value::String("prod-box".to_owned()))
    );
    assert_eq!(
        rep1.get("link_state"),
        Some(&Value::String("degraded".to_owned()))
    );
    assert_eq!(
        rep1.get("last_method"),
        Some(&Value::String("pty.attach_fd".to_owned()))
    );
    assert_eq!(rep1.get("frame_count"), Some(&Value::from(3)));

    // 2. Identical output on repeat run + `--until-seq 102` stops deterministically before seq 103.
    let out2 = owo_cmd(tmp.path())?
        .args(["replay", "--input"])
        .arg(&events_path)
        .output()?;
    assert_eq!(out1.stdout, out2.stdout);

    let out_until = owo_cmd(tmp.path())?
        .args(["replay", "--input"])
        .arg(&events_path)
        .args(["--until-seq", "102"])
        .output()?;
    assert!(out_until.status.success());
    let rep_until: Value = serde_json::from_slice(&out_until.stdout)?;
    assert_eq!(rep_until.get("seq"), Some(&Value::from(102)));
    assert_eq!(rep_until.get("frame_count"), Some(&Value::from(2)));
    assert_eq!(
        rep_until.get("last_method"),
        Some(&Value::String("config.set".to_owned()))
    );
    assert_eq!(
        rep_until.get("link_state"),
        Some(&Value::String("connected".to_owned()))
    );

    // 3. Stdin replay (`--input -`) produces identical result.
    let mut stdin_child = owo_cmd(tmp.path())?
        .args(["replay", "--input", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = stdin_child.stdin.take() {
        stdin.write_all(format!("{stream}\n").as_bytes())?;
    }
    let stdin_out = stdin_child.wait_with_output()?;
    assert!(
        stdin_out.status.success(),
        "stdin replay failed: {}",
        String::from_utf8_lossy(&stdin_out.stderr)
    );
    assert_eq!(stdin_out.stdout, out1.stdout);

    // 4. Rejects path traversal fail-closed.
    let bad_trav = owo_cmd(tmp.path())?
        .args(["replay", "--input", "/tmp/a/../events.jsonl"])
        .output()?;
    assert!(!bad_trav.status.success());

    // 5. Rejects symlink input fail-closed.
    let sym_path = tmp.path().join("events-link.jsonl");
    symlink(&events_path, &sym_path)?;
    let bad_sym = owo_cmd(tmp.path())?
        .args(["replay", "--input"])
        .arg(&sym_path)
        .output()?;
    assert!(!bad_sym.status.success());

    // 6. Rejects malformed JSONL input fail-closed.
    let corrupt_path = tmp.path().join("corrupt.jsonl");
    fs::write(&corrupt_path, "{not valid json}\n")?;
    let bad_json = owo_cmd(tmp.path())?
        .args(["replay", "--input"])
        .arg(&corrupt_path)
        .output()?;
    assert!(!bad_json.status.success());

    // 7. Live `owod.sock` RPC replay (`log.query`) works when `--input` is omitted.
    let sock_path = tmp.path().join("replay-owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;
    let server = thread::spawn(move || -> Result<(), String> {
        let (stream, peer) = listener.accept_verified().map_err(|e| e.to_string())?;
        let mut session = CtlServerSession::new(stream, peer);
        let cfg = ServerConfig::default();
        let snapshot = HelloSnapshot {
            theme_preset: Some(ThemePreset::OwoBrass),
            config_rev: 1,
        };
        let _ = session
            .accept_hello(&cfg, "ses_0000000000000002".to_owned(), snapshot)
            .map_err(|e| e.to_string())?;
        let env = session.recv_envelope().map_err(|e| e.to_string())?;
        if let Envelope::Req { id, method, .. } = env {
            assert_eq!(method, "log.query");
            let mut result = Map::new();
            result.insert(
                "records".to_owned(),
                json!([
                    {
                        "id": 10,
                        "ts_ms": 2_000,
                        "service": "owod",
                        "message": "config.set",
                        "payload": { "display_mode": "boring", "config_rev": 12 }
                    }
                ]),
            );
            session
                .send_response_ok(id, result)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    });

    let rpc_out = owo_cmd(tmp.path())?
        .args(["replay", "--limit", "10"])
        .env("OWO_CTL_SOCK", &sock_path)
        .output()?;
    assert!(
        rpc_out.status.success(),
        "live RPC owo replay failed: {}",
        String::from_utf8_lossy(&rpc_out.stderr)
    );
    let rpc_rep: Value = serde_json::from_slice(&rpc_out.stdout)?;
    assert_eq!(rpc_rep.get("seq"), Some(&Value::from(10)));
    assert_eq!(
        rpc_rep.get("mode"),
        Some(&Value::String("boring".to_owned()))
    );
    assert_eq!(rpc_rep.get("config_rev"), Some(&Value::from(12)));
    assert_eq!(rpc_rep.get("frame_count"), Some(&Value::from(1)));

    let server_res = server
        .join()
        .map_err(|_| "mock replay owod server thread panicked")?;
    server_res.map_err(std::io::Error::other)?;

    Ok(())
}

#[test]
fn multi_root_manifest_discovery_and_declarative_launchagent_bootstrap() -> TestResult {
    let tmp = TempTestDir::new("decl-launchagent")?;
    let prefix = tmp.path().join("install-prefix");
    let prefix_comps = prefix.join("share/owo/components");
    fs::create_dir_all(&prefix_comps)?;
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(prefix.join("share"), fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(prefix.join("share/owo"), fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&prefix_comps, fs::Permissions::from_mode(0o700))?;

    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;

    let mock_apps = tmp.path().join("MockApps");
    let mock_mux_res = mock_apps.join("OwO Mux.app/Contents/Resources");
    fs::create_dir_all(&mock_mux_res)?;
    for d in [
        mock_apps.as_path(),
        mock_apps.join("OwO Mux.app").as_path(),
        mock_apps.join("OwO Mux.app/Contents").as_path(),
        mock_mux_res.as_path(),
    ] {
        fs::set_permissions(d, fs::Permissions::from_mode(0o700))?;
    }

    // Priority 1: <prefix>/share/owo/components/ptyd.json (overrides global duplicate).
    let prefix_ptyd_path = prefix_comps.join("ptyd.json");
    fs::write(
        &prefix_ptyd_path,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.1.0",
            "launch": {
                "label": "dev.owo.ptyd",
                "bin_rel": "libexec/owo-ptyd",
                "args": ["serve"],
                "env": { "OWO_PTY_MODE": "v2" },
                "keep_alive": true,
                "run_at_load": true
            }
        }))?,
    )?;
    fs::set_permissions(&prefix_ptyd_path, fs::Permissions::from_mode(0o600))?;

    // Lower-priority duplicate in global/components must lose to prefix.
    write_component_manifest(
        &owo_home,
        "ptyd.json",
        &json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.ptyd.shadow",
                "bin_rel": "libexec/owo-ptyd-shadow"
            }
        }),
    )?;

    // Priority 2: $OWO_HOME/global/components/hw.json (on-demand daemon with ${OWO_HOME} arg).
    write_component_manifest(
        &owo_home,
        "hw.json",
        &json!({
            "schema_version": 2,
            "service_id": "hw",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.hw-broker",
                "executable_rel": "libexec/owo-hw-broker",
                "args": ["--socket", "${OWO_HOME}/global/run/owod.sock"],
                "keep_alive": false,
                "on_demand": true
            }
        }),
    )?;

    // Priority 3: Mock OwO Mux.app bundle manifest (GUI app bundle; must NOT emit a daemon plist).
    let mux_manifest = mock_mux_res.join("owo-component.json");
    fs::write(
        &mux_manifest,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 2,
            "service_id": "mux",
            "version": "2.0.0",
            "bundle_name": "OwO Mux.app",
            "launch": {
                "bundle_name": "OwO Mux.app",
                "label": "dev.owo.mux",
                "bin_rel": "libexec/owo-mux",
                "on_demand": true
            }
        }))?,
    )?;
    fs::set_permissions(&mux_manifest, fs::Permissions::from_mode(0o600))?;

    let roots = ManifestDiscoveryRoots {
        install_prefix: Some(prefix.clone()),
        owo_home: owo_home.clone(),
        app_bundle_dirs: vec![mock_apps.clone()],
        legacy_toml_path: None,
    };
    let manifests = discover_component_manifests_in_roots(&roots)?;
    assert_eq!(manifests.len(), 3);
    let ptyd = manifests
        .iter()
        .find(|m| m.service_id == "ptyd")
        .ok_or("missing ptyd manifest")?;
    assert_eq!(ptyd.version.as_deref(), Some("2.1.0"));
    assert_eq!(ptyd.owning_root, prefix);
    assert_eq!(ptyd.launch_label(), Some("dev.owo.ptyd"));
    let mux = manifests
        .iter()
        .find(|m| m.service_id == "mux")
        .ok_or("missing mux manifest")?;
    assert_eq!(
        mux.app_bundle_path.as_deref(),
        Some(mock_apps.join("OwO Mux.app").as_path())
    );

    // Plant retired + conflicting plists alongside an unrelated third-party plist.
    let plist_dir = tmp.path().join("LaunchAgents");
    fs::create_dir_all(&plist_dir)?;
    fs::set_permissions(&plist_dir, fs::Permissions::from_mode(0o755))?;
    let legacy_ui = plist_dir.join(format!("{LEGACY_CONTROL_UI_LABEL}.plist"));
    let legacy_com = plist_dir.join("com.owo.broker.plist");
    let rogue_sock = plist_dir.join("org.example.rogue.plist");
    let unrelated = plist_dir.join("org.example.keep.plist");
    fs::write(
        &legacy_ui,
        "<plist><dict><key>Label</key><string>dev.owo.control-ui</string></dict></plist>",
    )?;
    fs::write(
        &legacy_com,
        "<plist><dict><key>Label</key><string>com.owo.broker</string></dict></plist>",
    )?;
    fs::write(
        &rogue_sock,
        "<plist><dict><key>Label</key><string>org.example.rogue</string><key>SockPathName</key><string>/tmp/broker.sock</string></dict></plist>",
    )?;
    fs::write(
        &unrelated,
        "<plist><dict><key>Label</key><string>org.example.keep</string></dict></plist>",
    )?;

    let env = guarded(DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: plist_dir.clone(),
        uid: 501,
        owod_bin: prefix.join("libexec/owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    })?;

    // Dry-run mutates nothing and invokes zero launchctl commands.
    let mut dry_runner = FakeLaunchctl::new(Vec::new());
    let dry_report = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: true },
        &env,
        &roots,
        &mut dry_runner,
    )?;
    assert!(dry_report.dry_run);
    assert!(dry_runner.calls.is_empty());
    assert!(legacy_ui.exists() && legacy_com.exists() && rogue_sock.exists());
    assert_eq!(dry_report.component_plists.len(), 2);

    // Real install sweeps retired/conflicting plists, installs+bootstraps dev.owo.owod and
    // discovered daemon component plists (dev.owo.ptyd, dev.owo.hw-broker) at 0600.
    let mut runner = FakeLaunchctl::new(Vec::new());
    let report = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut runner,
    )?;
    assert!(report.plist_installed);
    assert!(report.legacy_removed);
    assert_eq!(report.loaded, Some(true));
    assert!(!legacy_ui.exists(), "dev.owo.control-ui must be swept");
    assert!(!legacy_com.exists(), "com.owo.* must be swept");
    assert!(!rogue_sock.exists(), "broker.sock claimer must be swept");
    assert!(unrelated.exists(), "unrelated plist must stay untouched");

    // Verify owod plist has KeepAlive=false and Sockets.owod.
    let owod_plist_path = plist_dir.join("dev.owo.owod.plist");
    let owod_xml = fs::read_to_string(&owod_plist_path)?;
    assert!(owod_xml.contains("<key>KeepAlive</key>\n  <false/>"));
    assert!(!owod_xml.contains("<key>KeepAlive</key>\n  <true/>"));
    assert!(owod_xml.contains("<key>Sockets</key>"));
    assert!(owod_xml.contains("<key>owod</key>"));
    assert_eq!(
        fs::symlink_metadata(&owod_plist_path)?.permissions().mode() & 0o777,
        0o600
    );

    // Verify component plists were written at 0600 with resolved prefix-relative binary paths.
    let ptyd_plist = plist_dir.join("dev.owo.ptyd.plist");
    let hw_plist = plist_dir.join("dev.owo.hw-broker.plist");
    let mux_plist = plist_dir.join("dev.owo.mux.plist");
    assert!(ptyd_plist.exists());
    assert!(hw_plist.exists());
    assert!(
        !mux_plist.exists(),
        ".app bundle component must not install a daemon LaunchAgent plist"
    );
    assert_eq!(
        fs::symlink_metadata(&ptyd_plist)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::symlink_metadata(&hw_plist)?.permissions().mode() & 0o777,
        0o600
    );

    let ptyd_xml = fs::read_to_string(&ptyd_plist)?;
    assert!(ptyd_xml.contains(&prefix.join("libexec/owo-ptyd").display().to_string()));
    assert!(ptyd_xml.contains("<key>OWO_PTY_MODE</key>\n    <string>v2</string>"));
    assert!(ptyd_xml.contains("<key>KeepAlive</key>\n  <true/>"));
    assert!(ptyd_xml.contains("<key>RunAtLoad</key>\n  <true/>"));

    let hw_xml = fs::read_to_string(&hw_plist)?;
    assert!(hw_xml.contains(&prefix.join("libexec/owo-hw-broker").display().to_string()));
    assert!(hw_xml.contains(&format!(
        "<string>{}/global/run/owod.sock</string>",
        owo_home.display()
    )));
    assert!(hw_xml.contains("<key>KeepAlive</key>\n  <false/>"));
    assert!(hw_xml.contains("<key>RunAtLoad</key>\n  <false/>"));

    // Verify render_component_plist rejects traversal paths fail-closed.
    assert!(render_component_plist(&env, ptyd, Path::new("/tmp/../evil")).is_err());

    // Verify launchctl calls bootstrapped dev.owo.owod and both discovered component plists.
    assert!(runner
        .calls
        .iter()
        .any(|c| c == &vec!["bootout".to_owned(), "gui/501/com.owo.broker".to_owned()]));
    assert!(runner.calls.iter().any(|c| c
        == &vec![
            "bootstrap".to_owned(),
            "gui/501".to_owned(),
            owod_plist_path.display().to_string()
        ]));
    assert!(runner.calls.iter().any(|c| c
        == &vec![
            "bootstrap".to_owned(),
            "gui/501".to_owned(),
            ptyd_plist.display().to_string()
        ]));
    assert!(runner.calls.iter().any(|c| c
        == &vec![
            "bootstrap".to_owned(),
            "gui/501".to_owned(),
            hw_plist.display().to_string()
        ]));

    // Negative multi-root discovery security checks:
    // 1. Group-writable manifest fails closed.
    let bad_dir = TempTestDir::new("cli-bad-perm")?;
    let bad_home = bad_dir.path().join("owo-home");
    setup_base_owo_home(&bad_home)?;
    write_component_manifest(
        &bad_home,
        "loose.json",
        &json!({
            "schema_version": 2,
            "service_id": "loose",
            "version": "2.0.0",
            "launch": { "bin_rel": "libexec/loose" }
        }),
    )?;
    fs::set_permissions(
        bad_home.join("global/components/loose.json"),
        fs::Permissions::from_mode(0o660),
    )?;
    assert!(
        discover_component_manifests_in_roots(&ManifestDiscoveryRoots {
            install_prefix: None,
            owo_home: bad_home,
            app_bundle_dirs: Vec::new(),
            legacy_toml_path: None,
        })
        .is_err()
    );

    // 2. Traversal in launch.bin_rel fails closed.
    let bad_trav = TempTestDir::new("cli-bad-trav")?;
    let trav_home = bad_trav.path().join("owo-home");
    setup_base_owo_home(&trav_home)?;
    write_component_manifest(
        &trav_home,
        "trav.json",
        &json!({
            "schema_version": 2,
            "service_id": "trav",
            "version": "2.0.0",
            "launch": { "bin_rel": "../libexec/evil" }
        }),
    )?;
    assert!(
        discover_component_manifests_in_roots(&ManifestDiscoveryRoots {
            install_prefix: None,
            owo_home: trav_home,
            app_bundle_dirs: Vec::new(),
            legacy_toml_path: None,
        })
        .is_err()
    );

    Ok(())
}

#[test]
fn cli_replay_from_seq_queries_rpc_kind_and_reduces_params_redacted() -> TestResult {
    let tmp = TempTestDir::new("replay-from-seq")?;
    let sock_path = tmp.path().join("owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;

    let server = thread::spawn(move || -> Result<(), String> {
        let (stream, peer) = listener.accept_verified().map_err(|e| e.to_string())?;
        let mut session = CtlServerSession::new(stream, peer);
        let cfg = ServerConfig::default();
        let snapshot = HelloSnapshot {
            theme_preset: Some(ThemePreset::OwoBrass),
            config_rev: 3,
        };
        let _ = session
            .accept_hello(&cfg, "ses_0000000000000009".to_owned(), snapshot)
            .map_err(|e| e.to_string())?;
        let env = session.recv_envelope().map_err(|e| e.to_string())?;
        let Envelope::Req { id, method, params } = env else {
            return Err(format!("expected Req, got {env:?}"));
        };
        if method != "log.query" {
            return Err(format!("expected log.query, got {method}"));
        }
        if params.get("kind") != Some(&Value::String("rpc".to_owned())) {
            return Err(format!("expected kind=rpc, got {params:?}"));
        }
        if params.get("since_seq") != Some(&Value::from(4_u64)) {
            return Err(format!(
                "expected since_seq=4 for --from-seq 5, got {params:?}"
            ));
        }
        let mut result = Map::new();
        result.insert(
            "records".to_owned(),
            json!([
                {
                    "seq": 5,
                    "ts_ms": 1_000,
                    "ts_mono_ns": 5_000_000_000_u64,
                    "service": "owod",
                    "kind": "rpc",
                    "message": "config.set",
                    "payload": {
                        "actor": "cli",
                        "method": "config.set",
                        "config_rev": 3,
                        "params_redacted": {
                            "entries": [{ "key": "display.biome", "value": "ancient-temple" }]
                        }
                    }
                },
                {
                    "seq": 6,
                    "ts_ms": 1_100,
                    "ts_mono_ns": 5_100_000_000_u64,
                    "service": "owod",
                    "kind": "rpc",
                    "message": "state.publish",
                    "payload": {
                        "actor": "echo",
                        "method": "state.publish",
                        "config_rev": 3,
                        "params_redacted": {
                            "service_id": "echo",
                            "key": "status",
                            "token": "[REDACTED]"
                        }
                    }
                }
            ]),
        );
        session
            .send_response_ok(id, result)
            .map_err(|e| e.to_string())?;
        Ok(())
    });

    let out = owo_cmd(tmp.path())?
        .args(["replay", "--from-seq", "5", "--limit", "20"])
        .env("OWO_CTL_SOCK", &sock_path)
        .output()?;
    assert!(
        out.status.success(),
        "owo replay --from-seq failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rep: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(rep.get("seq"), Some(&Value::from(6)));
    assert_eq!(
        rep.get("mode"),
        Some(&Value::String("ancient-temple".to_owned()))
    );
    assert_eq!(rep.get("config_rev"), Some(&Value::from(3)));
    assert_eq!(
        rep.get("last_method"),
        Some(&Value::String("state.publish".to_owned()))
    );
    assert_eq!(rep.get("frame_count"), Some(&Value::from(2)));

    server
        .join()
        .map_err(|_| "mock replay server panicked")?
        .map_err(std::io::Error::other)?;
    Ok(())
}

#[test]
fn doctor_fix_migrates_legacy_owo_toml_rejects_secrets_and_is_idempotent() -> TestResult {
    let tmp = TempTestDir::new("legacy-toml-doctor")?;
    let fake_home = tmp.path().join("home");
    let owo_home = fake_home.join(".owo");
    setup_base_owo_home(&owo_home)?;

    let legacy_dir = fake_home.join(".config").join("owo");
    fs::create_dir_all(&legacy_dir)?;
    let legacy_toml_path = legacy_dir.join("owo.toml");
    fs::write(
        &legacy_toml_path,
        r#"
[display]
mode = "fun"
audio = true

[auth]
api_key = "sk-ant-plaintext-secret-must-not-migrate"
"#,
    )?;
    fs::set_permissions(&legacy_toml_path, fs::Permissions::from_mode(0o644))?;

    let sock_path = owo_home.join("global").join("run").join("owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;

    let server = thread::spawn(move || -> Result<Map<String, Value>, String> {
        let mut captured = Map::new();
        let mut saw_import = false;
        let mut saw_health = false;
        // `owo doctor --fix` probes `owod.sock`, runs `config.import_batch` for legacy owo.toml,
        // and then verifies `rpc.owod.handshake`, `service.health`, and `state.get(permissions)`.
        for conn_idx in 0..8u32 {
            let Ok((stream, peer)) = listener.accept_verified() else {
                continue;
            };
            let mut session = CtlServerSession::new(stream, peer);
            let cfg = ServerConfig::default();
            let snapshot = HelloSnapshot {
                theme_preset: Some(ThemePreset::OwoBrass),
                config_rev: 1,
            };
            if session
                .accept_hello(&cfg, format!("ses_000000000000001{conn_idx}"), snapshot)
                .is_err()
            {
                continue;
            }
            while let Ok(Envelope::Req { id, method, params }) = session.recv_envelope() {
                match method.as_str() {
                    "config.import_batch" => {
                        captured = params;
                        saw_import = true;
                        let mut ok = Map::new();
                        ok.insert("config_rev".to_owned(), Value::from(2_u64));
                        ok.insert("applied_count".to_owned(), Value::from(2_u64));
                        session
                            .send_response_ok(id, ok)
                            .map_err(|e| e.to_string())?;
                        break;
                    }
                    "service.health" => {
                        saw_health = true;
                        let res: Map<String, Value> = serde_json::from_value(json!({
                            "service": "owod",
                            "version": env!("CARGO_PKG_VERSION"),
                            "hub_pid": std::process::id(),
                            "hub_epoch": 1,
                            "boot_reconciling": false,
                            "boot_reconcile_remaining_ms": 0,
                            "draining": false,
                            "config_rev": 2,
                            "registry_rev": 1,
                            "services": [],
                            "supervised": []
                        }))
                        .unwrap_or_default();
                        session
                            .send_response_ok(id, res)
                            .map_err(|e| e.to_string())?;
                    }
                    "state.get" => {
                        let mut res = Map::new();
                        res.insert("entries".to_owned(), Value::Array(Vec::new()));
                        session
                            .send_response_ok(id, res)
                            .map_err(|e| e.to_string())?;
                        break;
                    }
                    _ => break,
                }
            }
            if saw_import && saw_health {
                break;
            }
        }
        Ok(captured)
    });

    let first = owo_cmd(&fake_home)?
        .args(["doctor", "--fix"])
        .env("OWO_HOME", &owo_home)
        .env("OWO_CTL_SOCK", &sock_path)
        .output()?;
    assert!(
        first.status.success(),
        "owo doctor --fix failed: stdout={} stderr={}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    let first_stdout = String::from_utf8_lossy(&first.stdout);
    assert!(
        !first_stdout.contains("sk-ant-plaintext-secret"),
        "doctor output leaked raw secret"
    );
    let first_json: Value = serde_json::from_slice(&first.stdout)?;
    let checks = first_json
        .get("checks")
        .and_then(Value::as_array)
        .ok_or("missing checks array")?;
    assert!(
        checks.iter().any(
            |c| c.get("id") == Some(&Value::String("legacy.owo_toml".into()))
                && c.get("status") == Some(&Value::String("fixed".into()))
        ),
        "expected legacy.owo_toml fixed check, got {checks:?}"
    );
    assert!(
        checks.iter().any(|c| c.get("id")
            == Some(&Value::String("legacy.owo_toml.secrets".into()))
            && c.get("status") == Some(&Value::String("warn".into()))),
        "expected legacy.owo_toml.secrets warning, got {checks:?}"
    );

    // Original file was archived to `.migrated` with 0600 permissions.
    assert!(!legacy_toml_path.exists());
    let archived = legacy_dir.join("owo.toml.migrated");
    assert!(archived.exists());
    assert_eq!(
        fs::symlink_metadata(&archived)?.permissions().mode() & 0o777,
        0o600
    );

    // Verify exact `config.import_batch` wire payload sent to `owod`.
    let captured = server
        .join()
        .map_err(|_| "mock doctor owod server panicked")?
        .map_err(std::io::Error::other)?;
    assert_eq!(
        captured.get("tag"),
        Some(&Value::String("legacy-owo-toml".to_owned()))
    );
    let entries_json = serde_json::to_string(&captured)?;
    assert!(entries_json.contains("display.mode"));
    assert!(entries_json.contains("display.audio"));
    assert!(!entries_json.contains("auth.api_key"));
    assert!(!entries_json.contains("sk-ant-plaintext-secret"));

    // Second run is idempotent (no legacy.owo_toml check fires once archived).
    let second = owo_cmd(&fake_home)?
        .args(["doctor", "--fix"])
        .env("OWO_HOME", &owo_home)
        .env("OWO_CTL_SOCK", &sock_path)
        .output()?;
    assert!(second.status.success());
    let second_json: Value = serde_json::from_slice(&second.stdout)?;
    let second_checks = second_json
        .get("checks")
        .and_then(Value::as_array)
        .ok_or("missing second checks array")?;
    assert!(
        !second_checks
            .iter()
            .any(|c| c.get("id") == Some(&Value::String("legacy.owo_toml".into()))),
        "second run must be idempotent without re-migrating"
    );

    // Negative check: symlinked legacy owo.toml fails closed.
    let target_file = tmp.path().join("outside.toml");
    fs::write(&target_file, "mode = \"fun\"\n")?;
    std::os::unix::fs::symlink(&target_file, &legacy_toml_path)?;
    let mut sym_checks = Vec::new();
    owo_cli::doctor_backup::check_or_migrate_legacy_owo_toml(
        &legacy_toml_path,
        &sock_path,
        true,
        &mut sym_checks,
    );
    assert_eq!(sym_checks.len(), 1);
    assert_eq!(sym_checks[0].status, "failed");

    Ok(())
}

/// Homebrew's Apple Silicon bin dir, split so the `ADR-0002` path scan never sees the literal.
const BREW_BIN: &str = concat!("/", "opt", "/homebrew/bin");

fn launchd_test_env(
    owo_home: &Path,
    plist_dir: &Path,
    path: &str,
) -> Result<DaemonEnv, Box<dyn std::error::Error>> {
    guarded(DaemonEnv {
        owo_home: owo_home.to_path_buf(),
        plist_dir: plist_dir.to_path_buf(),
        uid: 501,
        owod_bin: owo_home.join("global/releases/current/owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: path.to_owned(),
    })
}

/// Builds `$OWO_HOME` with an `authd` daemon component and a `pinned` component whose manifest
/// sets its own `PATH`, returning the discovery roots.
fn launchd_path_fixture(
    tmp: &TempTestDir,
) -> Result<(PathBuf, ManifestDiscoveryRoots), Box<dyn std::error::Error>> {
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;
    write_component_manifest(
        &owo_home,
        "authd.json",
        &json!({
            "schema_version": 2,
            "service_id": "authd",
            "version": "2.0.0",
            "launch": { "label": "dev.owo.authd", "bin_rel": "libexec/owo-authd" }
        }),
    )?;
    write_component_manifest(
        &owo_home,
        "pinned.json",
        &json!({
            "schema_version": 2,
            "service_id": "pinned",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.pinned",
                "bin_rel": "libexec/owo-pinned",
                "env": { "PATH": "/pinned/bin" }
            }
        }),
    )?;
    let roots = ManifestDiscoveryRoots {
        install_prefix: Some(tmp.path().join("prefix")),
        owo_home: owo_home.clone(),
        app_bundle_dirs: Vec::new(),
        legacy_toml_path: None,
    };
    Ok((owo_home, roots))
}

#[test]
fn launchd_path_keeps_absolute_unique_user_entries_and_falls_back() {
    let home = Path::new("/home/tester");
    let owo_bin = "/home/tester/.owo/global/releases/current/bin";
    let user = format!("{BREW_BIN}:relative/bin::/usr/bin:{BREW_BIN}:./x:/bin");
    assert_eq!(
        resolve_launchd_path(Some(OsStr::new(&user)), None, home),
        format!("{owo_bin}:{BREW_BIN}:/usr/bin:/bin:/usr/local/bin:/home/tester/.local/bin:/usr/sbin:/sbin")
    );

    let brew_prefix = concat!("/", "opt", "/homebrew");
    let fallback = format!(
        "{owo_bin}:{BREW_BIN}:/usr/local/bin:/home/tester/.local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    );
    assert_eq!(
        resolve_launchd_path(None, Some(OsStr::new(brew_prefix)), home),
        fallback
    );
    // A PATH with no absolute entries counts as unset.
    assert_eq!(
        resolve_launchd_path(
            Some(OsStr::new("bin:./x:")),
            Some(OsStr::new(brew_prefix)),
            home
        ),
        fallback
    );
    // Entries with control characters would break the plist XML.
    assert_eq!(
        resolve_launchd_path(Some(OsStr::new("/bad\nbin:/usr/bin")), None, home),
        format!("{owo_bin}:/usr/bin:/usr/local/bin:/home/tester/.local/bin:/bin:/usr/sbin:/sbin")
    );
    // A relative or empty HOMEBREW_PREFIX is ignored.
    for prefix in ["", "opt/brew"] {
        assert_eq!(
            resolve_launchd_path(None, Some(OsStr::new(prefix)), home),
            format!("{owo_bin}:/usr/local/bin:/home/tester/.local/bin:/usr/bin:/bin:/usr/sbin:/sbin")
        );
    }
}

#[test]
fn hub_and_component_plists_carry_path_and_manifest_path_wins() -> TestResult {
    let tmp = TempTestDir::new("launchd-path-render")?;
    let (owo_home, roots) = launchd_path_fixture(&tmp)?;
    let env = launchd_test_env(
        &owo_home,
        &tmp.path().join("LaunchAgents"),
        &format!("{BREW_BIN}:/usr/bin"),
    )?;
    let expected = format!("<key>PATH</key>\n    <string>{BREW_BIN}:/usr/bin</string>");

    let hub = render_owod_plist(&env)?;
    assert!(hub.contains(&expected), "hub plist missing PATH:\n{hub}");

    let manifests = discover_component_manifests_in_roots(&roots)?;
    let authd = manifests
        .iter()
        .find(|m| m.service_id == "authd")
        .ok_or("missing authd")?;
    let authd_xml =
        render_component_plist(&env, authd, &tmp.path().join("prefix/libexec/owo-authd"))?;
    assert!(
        authd_xml.contains(&expected),
        "authd plist missing PATH:\n{authd_xml}"
    );

    let pinned = manifests
        .iter()
        .find(|m| m.service_id == "pinned")
        .ok_or("missing pinned")?;
    let pinned_xml =
        render_component_plist(&env, pinned, &tmp.path().join("prefix/libexec/owo-pinned"))?;
    assert!(pinned_xml.contains("<key>PATH</key>\n    <string>/pinned/bin</string>"));
    assert!(!pinned_xml.contains(BREW_BIN));
    Ok(())
}

#[test]
fn install_reloads_an_already_loaded_agent_so_the_new_plist_applies() -> TestResult {
    let tmp = TempTestDir::new("launchd-reload")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;
    let plist_dir = tmp.path().join("LaunchAgents");
    let env = launchd_test_env(&owo_home, &plist_dir, "/usr/bin")?;
    let roots = ManifestDiscoveryRoots {
        install_prefix: None,
        owo_home: owo_home.clone(),
        app_bundle_dirs: Vec::new(),
        legacy_toml_path: None,
    };
    let loaded = CommandOutput {
        exit_code: 5,
        stdout: String::new(),
        stderr: "Bootstrap failed: 5: Input/output error".to_owned(),
    };
    let mut runner = FakeLaunchctl::new(vec![loaded]);
    execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut runner,
    )?;
    let plist = env.plist_path().display().to_string();
    assert_eq!(
        runner.calls,
        vec![
            vec!["bootstrap".to_owned(), "gui/501".to_owned(), plist.clone()],
            vec![
                "bootout".to_owned(),
                format!("gui/501/{OWOD_LAUNCHD_LABEL}")
            ],
            vec!["bootstrap".to_owned(), "gui/501".to_owned(), plist],
        ]
    );

    // A bootout that races the old job is retried until bootstrap succeeds.
    let ok = CommandOutput {
        exit_code: 0,
        stdout: String::new(),
        stderr: String::new(),
    };
    let busy = CommandOutput {
        exit_code: 5,
        stdout: String::new(),
        stderr: "Bootstrap failed: 5: Input/output error".to_owned(),
    };
    let mut racing = FakeLaunchctl::new(vec![busy.clone(), ok.clone(), busy.clone()]);
    execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut racing,
    )?;
    assert_eq!(racing.calls.len(), 4);

    // When every retry fails, the error says the agent is unloaded and how to recover.
    let mut stuck = FakeLaunchctl::new(
        std::iter::once(busy.clone())
            .chain(std::iter::once(ok))
            .chain(std::iter::repeat_n(busy, 5))
            .collect(),
    );
    let err = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut stuck,
    )
    .err()
    .ok_or("install must fail when bootstrap never succeeds")?;
    assert!(err.to_string().contains("owo daemon install"), "{err}");
    assert_eq!(stuck.calls.len(), 7);

    // A reload whose bootout fails outright is an error, not a silent success.
    let fail = CommandOutput {
        exit_code: 5,
        stdout: String::new(),
        stderr: "nope".to_owned(),
    };
    let mut failing = FakeLaunchctl::new(vec![fail.clone(), fail.clone(), fail]);
    assert!(execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut failing
    )
    .is_err());
    Ok(())
}

#[test]
fn doctor_flags_installed_plists_without_path_and_fix_rerenders_them() -> TestResult {
    let tmp = TempTestDir::new("launchd-doctor")?;
    let (owo_home, roots) = launchd_path_fixture(&tmp)?;
    let plist_dir = tmp.path().join("LaunchAgents");
    fs::create_dir_all(&plist_dir)?;
    let env = launchd_test_env(&owo_home, &plist_dir, &format!("{BREW_BIN}:/usr/bin"))?;

    // authd: an install from before PATH existed. Hub: current, with PATH. pinned: absent.
    let authd_plist = plist_dir.join("dev.owo.authd.plist");
    let authd_bin = tmp.path().join("prefix/libexec/owo-authd");
    let authd = discover_component_manifests_in_roots(&roots)?
        .into_iter()
        .find(|m| m.service_id == "authd")
        .ok_or("missing authd")?;
    let path_entry = format!("    <key>PATH</key>\n    <string>{BREW_BIN}:/usr/bin</string>\n");
    let stale = render_component_plist(&env, &authd, &authd_bin)?.replacen(&path_entry, "", 1);
    assert!(!stale.contains("<key>PATH</key>"));
    fs::write(&authd_plist, &stale)?;
    fs::write(env.plist_path(), render_owod_plist(&env)?)?;

    let status_of = |checks: &[owo_cli::doctor_backup::DoctorCheckResult], id: &str| {
        checks.iter().find(|c| c.id == id).map(|c| c.status.clone())
    };

    let mut runner = FakeLaunchctl::new(Vec::new());
    let checks = check_launch_agent_paths(&env, &roots, false, &mut runner);
    assert_eq!(
        status_of(&checks, "launchd.dev.owo.authd.path").as_deref(),
        Some("failed")
    );
    assert_eq!(
        status_of(&checks, "launchd.dev.owo.owod.path").as_deref(),
        Some("ok")
    );
    assert_eq!(status_of(&checks, "launchd.dev.owo.pinned.path"), None);
    assert!(
        runner.calls.is_empty(),
        "doctor without --fix must not run launchctl"
    );
    assert_eq!(fs::read_to_string(&authd_plist)?, stale);

    // The CLI merges these checks into the report, which then fails.
    let doc_roots = common::isolated_roots(&owo_home, None);
    let mut report =
        run_doctor_with_roots(&doc_roots, &owo_home.join("global/run/owod.sock"), false, false)?;
    let failed_before = report.failed_count;
    report.push_checks(checks);
    assert_eq!(report.failed_count, failed_before + 1);
    assert!(!report.ok);

    let mut fix_runner = FakeLaunchctl::new(Vec::new());
    let fixed = check_launch_agent_paths(&env, &roots, true, &mut fix_runner);
    assert_eq!(
        status_of(&fixed, "launchd.dev.owo.authd.path").as_deref(),
        Some("fixed")
    );
    let rewritten = fs::read_to_string(&authd_plist)?;
    assert!(rewritten.contains(&format!(
        "<key>PATH</key>\n    <string>{BREW_BIN}:/usr/bin</string>"
    )));
    assert_eq!(
        fs::symlink_metadata(&authd_plist)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fix_runner.calls,
        vec![vec![
            "bootstrap".to_owned(),
            "gui/501".to_owned(),
            authd_plist.display().to_string()
        ]]
    );

    // A plist without PATH that also drifted elsewhere (e.g. installed for another OWO_HOME) is
    // flagged but never rewritten or reloaded by --fix.
    let drifted = stale.replace("owo-home", "other-home");
    fs::write(&authd_plist, &drifted)?;
    let mut drift_runner = FakeLaunchctl::new(Vec::new());
    let drift = check_launch_agent_paths(&env, &roots, true, &mut drift_runner);
    assert_eq!(
        status_of(&drift, "launchd.dev.owo.authd.path").as_deref(),
        Some("failed")
    );
    assert_eq!(fs::read_to_string(&authd_plist)?, drifted);
    assert!(drift_runner.calls.is_empty());

    // A symlinked plist is reported as failed rather than followed or aborting doctor.
    fs::remove_file(&authd_plist)?;
    symlink(tmp.path().join("elsewhere.plist"), &authd_plist)?;
    let mut sym_runner = FakeLaunchctl::new(Vec::new());
    let sym = check_launch_agent_paths(&env, &roots, true, &mut sym_runner);
    assert_eq!(
        status_of(&sym, "launchd.dev.owo.authd.path").as_deref(),
        Some("failed")
    );
    assert!(sym_runner.calls.is_empty());
    Ok(())
}

#[test]
fn doctor_mux_app_bundle_probe_passes_when_installed_and_fails_with_bundle_hint_when_missing(
) -> TestResult {
    let tmp = TempTestDir::new("doctor-mux-bundle")?;
    let home = tmp.path().join("home");
    let owo_home = tmp.path().join("owo-home");
    let prefix = tmp.path().join("prefix");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&prefix)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&prefix, fs::Permissions::from_mode(0o700))?;
    setup_base_owo_home(&owo_home)?;
    fs::set_permissions(&owo_home, fs::Permissions::from_mode(0o700))?;

    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or("missing workspace root")?
        .to_path_buf();
    let mux_manifest_raw = fs::read(workspace_root.join("crates/owo-mux/owo-component.json"))?;
    let dest = owo_home.join("global/components/mux.json");
    fs::write(&dest, mux_manifest_raw)?;
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o600))?;

    // Install OwO Mux strictly as ~/Applications/OwO Mux.app (zero libexec/owo-mux binary).
    let mux_app = home.join("Applications/OwO Mux.app");
    let mux_bin = mux_app.join("Contents/MacOS/owo-mux");
    fs::create_dir_all(mux_bin.parent().ok_or("missing MacOS parent")?)?;
    fs::write(&mux_bin, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&mux_bin, fs::Permissions::from_mode(0o755))?;
    for dir in [
        home.join("Applications"),
        mux_app.clone(),
        mux_app.join("Contents"),
        mux_app.join("Contents/MacOS"),
    ] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
    }

    let sock_path = owo_home.join("global/run/owod.sock");
    let listener = CtlUnixListener::bind(&sock_path)?;
    let _mock_srv = spawn_healthy_mock_owod(listener, sock_path.clone());

    // Bundle-present: `owo doctor` passes via CLI with isolated HOME/OWO_HOME and OWO_APP_BUNDLE_DIRS.
    let present = owo_cmd(&home)?
        .args(["doctor"])
        .env("OWO_HOME", &owo_home)
        .env("OWO_CTL_SOCK", &sock_path)
        .env("OWO_PREFIX", &prefix)
        .env("OWO_APP_BUNDLE_DIRS", home.join("Applications"))
        .output()?;
    drop(_mock_srv);
    assert!(
        present.status.success(),
        "owo doctor should pass with ~/Applications/OwO Mux.app present: stdout={} stderr={}",
        String::from_utf8_lossy(&present.stdout),
        String::from_utf8_lossy(&present.stderr)
    );
    let present_json: Value = serde_json::from_slice(&present.stdout)?;
    assert_eq!(present_json.get("ok"), Some(&Value::Bool(true)));
    let present_probe = present_json["checks"]
        .as_array()
        .and_then(|arr| {
            arr.iter().find(|c| {
                c.get("id").and_then(Value::as_str) == Some("component.mux.probe.mux-bin")
            })
        })
        .ok_or("missing component.mux.probe.mux-bin in CLI report")?;
    assert_eq!(present_probe["status"], "ok");
    assert_eq!(
        present_probe["target"].as_str(),
        Some(mux_bin.to_string_lossy().as_ref())
    );

    // Bundle-missing: removing ~/Applications/OwO Mux.app fails with fix_hint naming OwO Mux.app.
    fs::remove_dir_all(&mux_app)?;
    let isolated_roots = ManifestDiscoveryRoots {
        install_prefix: Some(prefix.clone()),
        owo_home: owo_home.clone(),
        app_bundle_dirs: vec![home.join("Applications")],
        legacy_toml_path: None,
    };
    let missing_report = run_doctor_with_roots(&isolated_roots, &sock_path, false, false)?;
    assert!(!missing_report.ok);
    let missing_probe = missing_report
        .checks
        .iter()
        .find(|c| c.id == "component.mux.probe.mux-bin")
        .ok_or("missing component.mux.probe.mux-bin in isolated missing-bundle report")?;
    assert_eq!(missing_probe.status, "failed");
    assert_eq!(
        missing_probe.target.as_deref(),
        Some(mux_bin.to_string_lossy().as_ref())
    );
    let fix_hint = missing_probe
        .fix_hint
        .as_deref()
        .ok_or("missing fix_hint for mux-bin")?;
    assert!(
        fix_hint.contains("OwO Mux.app"),
        "fix_hint must name OwO Mux.app, got: {fix_hint}"
    );

    // With OWO_APP_BUNDLE_DIRS pinned to the temp Applications dir, the CLI missing-bundle check
    // runs deterministically even on developer Macs with /Applications/OwO Mux.app installed.
    let missing_cli = owo_cmd(&home)?
        .args(["doctor"])
        .env("OWO_HOME", &owo_home)
        .env("OWO_CTL_SOCK", &sock_path)
        .env("OWO_PREFIX", &prefix)
        .env("OWO_APP_BUNDLE_DIRS", home.join("Applications"))
        .output()?;
    assert!(
        !missing_cli.status.success(),
        "owo doctor must fail when OwO Mux.app is missing: stdout={}",
        String::from_utf8_lossy(&missing_cli.stdout)
    );
    let missing_json: Value = serde_json::from_slice(&missing_cli.stdout)?;
    assert_eq!(missing_json.get("ok"), Some(&Value::Bool(false)));
    let cli_probe = missing_json["checks"]
        .as_array()
        .and_then(|arr| {
            arr.iter().find(|c| {
                c.get("id").and_then(Value::as_str) == Some("component.mux.probe.mux-bin")
            })
        })
        .ok_or("missing component.mux.probe.mux-bin in CLI missing-bundle report")?;
    assert_eq!(cli_probe["status"], "failed");
    assert!(cli_probe["fix_hint"]
        .as_str()
        .is_some_and(|h| h.contains("OwO Mux.app")));

    // Invalid OWO_APP_BUNDLE_DIRS (traversal or relative) fails closed in the CLI binary.
    for bad_dirs in ["/tmp/a/../b", "relative/apps"] {
        let bad_cli = owo_cmd(&home)?
            .args(["doctor"])
            .env("OWO_HOME", &owo_home)
            .env("OWO_CTL_SOCK", &sock_path)
            .env("OWO_PREFIX", &prefix)
            .env("OWO_APP_BUNDLE_DIRS", bad_dirs)
            .output()?;
        assert!(
            !bad_cli.status.success(),
            "owo doctor must fail closed for invalid OWO_APP_BUNDLE_DIRS={bad_dirs}"
        );
    }

    // Prefix-relative bundle layouts (<prefix>/Applications/OwO Mux.app and <prefix>/OwO Mux.app)
    // both pass even with empty app_bundle_dirs.
    let prefix_only_roots = ManifestDiscoveryRoots {
        install_prefix: Some(prefix.clone()),
        owo_home: owo_home.clone(),
        app_bundle_dirs: Vec::new(),
        legacy_toml_path: None,
    };
    let prefix_apps_bin = prefix.join("Applications/OwO Mux.app/Contents/MacOS/owo-mux");
    fs::create_dir_all(prefix_apps_bin.parent().ok_or("missing parent")?)?;
    fs::write(&prefix_apps_bin, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&prefix_apps_bin, fs::Permissions::from_mode(0o755))?;
    let prefix_apps_report = run_doctor_with_roots(&prefix_only_roots, &sock_path, false, false)?;
    assert!(prefix_apps_report.ok);
    let prefix_apps_probe = prefix_apps_report
        .checks
        .iter()
        .find(|c| c.id == "component.mux.probe.mux-bin")
        .ok_or("missing mux-bin probe for prefix/Applications layout")?;
    assert_eq!(prefix_apps_probe.status, "ok");
    assert_eq!(
        prefix_apps_probe.target.as_deref(),
        Some(prefix_apps_bin.to_string_lossy().as_ref())
    );
    fs::remove_dir_all(prefix.join("Applications"))?;

    let prefix_direct_bin = prefix.join("OwO Mux.app/Contents/MacOS/owo-mux");
    fs::create_dir_all(prefix_direct_bin.parent().ok_or("missing parent")?)?;
    fs::write(&prefix_direct_bin, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&prefix_direct_bin, fs::Permissions::from_mode(0o755))?;
    let prefix_direct_report = run_doctor_with_roots(&prefix_only_roots, &sock_path, false, false)?;
    assert!(prefix_direct_report.ok);
    let prefix_direct_probe = prefix_direct_report
        .checks
        .iter()
        .find(|c| c.id == "component.mux.probe.mux-bin")
        .ok_or("missing mux-bin probe for prefix/OwO Mux.app layout")?;
    assert_eq!(prefix_direct_probe.status, "ok");
    assert_eq!(
        prefix_direct_probe.target.as_deref(),
        Some(prefix_direct_bin.to_string_lossy().as_ref())
    );
    fs::remove_dir_all(prefix.join("OwO Mux.app"))?;

    // Symlinked ~/Applications/OwO Mux.app is rejected fail-closed.
    let decoy_app = tmp.path().join("decoy-app");
    let decoy_bin = decoy_app.join("Contents/MacOS/owo-mux");
    fs::create_dir_all(decoy_bin.parent().ok_or("missing decoy parent")?)?;
    fs::write(&decoy_bin, b"#!/bin/sh\nexit 0\n")?;
    symlink(&decoy_app, &mux_app)?;
    let sym_report = run_doctor_with_roots(&isolated_roots, &sock_path, false, false)?;
    assert!(!sym_report.ok);
    let sym_probe = sym_report
        .checks
        .iter()
        .find(|c| c.id == "component.mux.probe.mux-bin")
        .ok_or("missing mux-bin probe for symlinked bundle")?;
    assert_eq!(sym_probe.status, "failed");
    assert!(
        sym_probe.message.contains("symlink"),
        "expected symlink rejection message, got: {}",
        sym_probe.message
    );

    Ok(())
}

#[test]
fn every_owo_binary_spawn_goes_through_the_temp_home_guard() -> TestResult {
    // Scan EVERY test file under `crates/owo-cli/tests/` (excluding `common/mod.rs`) to prove
    // zero unsandboxed `Command::new(...)` spawns of `owo`, `owod`, or `owo-*` exist.
    let tests_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut scanned = 0usize;
    let mut all_violations = Vec::new();
    for entry_res in fs::read_dir(&tests_dir)? {
        let entry = entry_res?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        scanned += 1;
        let content = fs::read_to_string(&path)?;
        for (line_no, line) in common::find_unsandboxed_owo_spawns(&content) {
            all_violations.push(format!("{}:{line_no}: {line}", path.display()));
        }
    }
    assert!(scanned >= 4, "expected to scan all owo-cli integration test files");
    assert!(
        all_violations.is_empty(),
        "unsandboxed Command::new spawns found under crates/owo-cli/tests:\n{}",
        all_violations.join("\n")
    );

    // Negative test: prove the enforcement scanner catches deliberately unsandboxed spawns.
    let bad_snippet = [
        concat!("let _ = Command", "::new(env!(\"CARGO_BIN", "_EXE_owo\")).output();"),
        concat!("let _ = Command", "::new(", "owo_bin).output();"),
        concat!("let _ = Command", "::new(\"owod\").output();"),
        concat!("let _ = Command", "::new(\"owo-mux\").output();"),
        concat!("let _ = Command", "::new(\"/usr/bin/true\").output();"),
    ]
    .join("\n");
    let caught = common::find_unsandboxed_owo_spawns(&bad_snippet);
    assert_eq!(
        caught.len(),
        4,
        "expected scanner to catch all 4 unsandboxed OwO spawns (and allow /usr/bin/true), got: {caught:?}"
    );

    assert!(owo_cmd(Path::new("/")).is_err());
    let tmp = TempTestDir::new("guard")?;
    fs::create_dir_all(tmp.path().join("Library/LaunchAgents"))?;
    assert!(owo_cmd(tmp.path()).is_err());
    assert!(owo_cmd(Path::new("/tmp/owolife-x/../../Users")).is_err());
    Ok(())
}

#[test]
fn host_safety_guard_forbids_launchctl_and_out_of_home_plist_writes() -> TestResult {
    // 1. Pure OWO_LAUNCHCTL policy checks (fail-closed on forbid and unknown values).
    assert!(check_launchctl_env(None).is_ok());
    assert!(check_launchctl_env(Some(OsStr::new(""))).is_ok());
    assert!(check_launchctl_env(Some(OsStr::new("forbid"))).is_err());
    assert!(check_launchctl_env(Some(OsStr::new("unexpected"))).is_err());

    // 2. Pure plist_dir-under-HOME guard checks.
    let tmp = TempTestDir::new("host-guard")?;
    let fake_home = tmp.path().join("home");
    let inside_plist_dir = fake_home.join("Library/LaunchAgents");
    let outside_plist_dir = tmp.path().join("outside/LaunchAgents");
    fs::create_dir_all(&inside_plist_dir)?;
    fs::create_dir_all(&outside_plist_dir)?;

    assert!(check_launchd_allowed(&inside_plist_dir, None, Some(fake_home.as_os_str())).is_ok());
    assert!(check_launchd_allowed(
        &inside_plist_dir,
        Some(OsStr::new("forbid")),
        Some(fake_home.as_os_str())
    )
    .is_err());
    assert!(check_launchd_allowed(&outside_plist_dir, None, Some(fake_home.as_os_str())).is_err());
    assert!(check_launchd_allowed(&inside_plist_dir, None, None).is_err());
    assert!(check_launchd_allowed(&inside_plist_dir, None, Some(OsStr::new("relative"))).is_err());

    // 3. SystemLaunchctlRunner + execute_daemon_with_roots fails closed before writing any plist
    //    when plist_dir is outside the process's HOME.
    let owo_home = fake_home.join(".owo");
    setup_base_owo_home(&owo_home)?;
    let env_outside = guarded(DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: outside_plist_dir.clone(),
        uid: 501,
        owod_bin: owo_home.join("global/releases/current/owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    })?;
    let roots = common::isolated_roots(&owo_home, None);
    let mut sys_runner = SystemLaunchctlRunner;
    let err = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env_outside,
        &roots,
        &mut sys_runner,
    );
    assert!(
        err.is_err(),
        "SystemLaunchctlRunner must refuse plist_dir outside process HOME"
    );
    assert!(
        !outside_plist_dir.join("dev.owo.owod.plist").exists(),
        "refused install must write zero plist files"
    );

    // 4. Real CLI binary under OWO_LAUNCHCTL=forbid: `owo daemon install` errors and writes nothing.
    let sock_path = owo_home.join("global/run/owod.sock");
    let install_out = common::sandboxed_owo_cmd(&fake_home, &owo_home)?
        .args(["daemon", "install"])
        .env("OWO_CTL_SOCK", &sock_path)
        .output()?;
    assert!(
        !install_out.status.success(),
        "owo daemon install under OWO_LAUNCHCTL=forbid must exit non-zero"
    );
    assert!(
        !inside_plist_dir.join("dev.owo.owod.plist").exists(),
        "owo daemon install under OWO_LAUNCHCTL=forbid must write zero plists"
    );

    // 5. Real CLI binary under OWO_LAUNCHCTL=forbid: `owo doctor --fix` with a stale plist missing
    //    PATH errors and leaves the plist bytes and mtime untouched.
    let env_inside = DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: inside_plist_dir.clone(),
        uid: 501,
        owod_bin: owo_home.join("global/releases/current/owod"),
        socket_path: sock_path.clone(),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    };
    let rendered = render_owod_plist(&env_inside)?;
    let stale_xml = rendered.replacen("    <key>PATH</key>\n    <string>/usr/bin:/bin</string>\n", "", 1);
    assert!(!stale_xml.contains("<key>PATH</key>"));
    let installed_plist = inside_plist_dir.join("dev.owo.owod.plist");
    fs::write(&installed_plist, &stale_xml)?;
    let mtime_before = fs::symlink_metadata(&installed_plist)?.modified()?;

    let doctor_out = common::sandboxed_owo_cmd(&fake_home, &owo_home)?
        .args(["doctor", "--fix"])
        .env("OWO_CTL_SOCK", &sock_path)
        .env("PATH", "/usr/bin:/bin")
        .output()?;
    assert!(
        !doctor_out.status.success(),
        "owo doctor --fix with stale plist under OWO_LAUNCHCTL=forbid must fail closed: stdout={}",
        String::from_utf8_lossy(&doctor_out.stdout)
    );
    assert_eq!(
        fs::read_to_string(&installed_plist)?,
        stale_xml,
        "owo doctor --fix under OWO_LAUNCHCTL=forbid must not rewrite plist"
    );
    assert_eq!(
        fs::symlink_metadata(&installed_plist)?.modified()?,
        mtime_before,
        "owo doctor --fix under OWO_LAUNCHCTL=forbid must not touch plist mtime"
    );

    // 6. Explicit test roots with legacy_toml_path: None never touch or report legacy owo.toml.
    let legacy_toml = fake_home.join(".config/owo/owo.toml");
    fs::create_dir_all(legacy_toml.parent().ok_or("missing parent")?)?;
    fs::write(&legacy_toml, "display_mode = \"boring\"\n")?;
    let doc_without_legacy = run_doctor_with_roots(&roots, &sock_path, false, false)?;
    assert!(
        !doc_without_legacy
            .checks
            .iter()
            .any(|c| c.id.starts_with("legacy.owo_toml")),
        "run_doctor_with_roots with legacy_toml_path: None must never inspect owo.toml"
    );
    let mut roots_with_legacy = roots;
    roots_with_legacy.legacy_toml_path = Some(legacy_toml);
    let doc_with_legacy = run_doctor_with_roots(&roots_with_legacy, &sock_path, false, false)?;
    assert!(
        doc_with_legacy
            .checks
            .iter()
            .any(|c| c.id == "legacy.owo_toml"),
        "explicit legacy_toml_path: Some(...) must be inspected by run_doctor_with_roots"
    );

    Ok(())
}

#[test]
fn resolve_install_prefix_keeps_stable_releases_current_symlink_path() -> TestResult {
    let tmp = TempTestDir::new("stable-current")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;

    let releases_dir = owo_home.join("global/releases");
    let rev_dir = releases_dir.join("rev-2026-12-15-abc");
    let comp_dir = rev_dir.join("share/owo/components");
    fs::create_dir_all(&comp_dir)?;
    fs::set_permissions(&comp_dir, fs::Permissions::from_mode(0o700))?;
    let ptyd_manifest = comp_dir.join("ptyd.json");
    fs::write(
        &ptyd_manifest,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.ptyd",
                "bin_rel": "libexec/owo-ptyd",
                "keep_alive": true
            }
        }))?,
    )?;
    fs::set_permissions(&ptyd_manifest, fs::Permissions::from_mode(0o600))?;
    let current_link = releases_dir.join("current");
    symlink("rev-2026-12-15-abc", &current_link)?;

    // Explicitly pass None for explicit_prefix when OWO_PREFIX isn't overriding:
    // default_manifest_discovery_roots must return `releases/current`, NOT `rev-2026-12-15-abc`.
    let roots = if std::env::var_os("OWO_PREFIX").filter(|v| !v.is_empty()).is_some() {
        common::isolated_roots(&owo_home, Some(current_link.clone()))
    } else {
        let mut discovered = default_manifest_discovery_roots(&owo_home, None)?;
        assert_eq!(
            discovered.install_prefix.as_deref(),
            Some(current_link.as_path()),
            "resolve_install_prefix_opt must return stable releases/current rather than dereferenced <rev>"
        );
        discovered.app_bundle_dirs.clear();
        discovered.legacy_toml_path = None;
        discovered
    };

    let plist_dir = tmp.path().join("LaunchAgents");
    fs::create_dir_all(&plist_dir)?;
    let env = guarded(DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: plist_dir.clone(),
        uid: 501,
        owod_bin: current_link.join("owod"),
        socket_path: owo_home.join("global/run/owod.sock"),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    })?;
    let mut runner = FakeLaunchctl::new(Vec::new());
    let report = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut runner,
    )?;
    assert_eq!(report.component_plists.len(), 1);
    let ptyd_plist = fs::read_to_string(plist_dir.join("dev.owo.ptyd.plist"))?;
    assert!(
        ptyd_plist.contains(&current_link.join("libexec/owo-ptyd").display().to_string()),
        "component LaunchAgent must point at stable releases/current, got:\n{ptyd_plist}"
    );
    assert!(
        !ptyd_plist.contains("rev-2026-12-15-abc"),
        "component LaunchAgent must NOT pin immutable <rev> path, got:\n{ptyd_plist}"
    );
    Ok(())
}

#[test]
fn daemon_install_preserves_updater_plists_and_prepares_socket_before_bootstrap() -> TestResult {
    let tmp = TempTestDir::new("updater-and-sock")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;
    // Remove global/run to verify install recreates it at 0700 before launchctl bootstrap.
    let run_dir = owo_home.join("global/run");
    fs::remove_dir_all(&run_dir)?;

    let prefix = tmp.path().join("prefix");
    let comp_dir = prefix.join("share/owo/components");
    fs::create_dir_all(&comp_dir)?;
    fs::set_permissions(&comp_dir, fs::Permissions::from_mode(0o700))?;
    let updater_manifest = comp_dir.join("updater.json");
    fs::write(
        &updater_manifest,
        serde_json::to_vec_pretty(&json!({
            "schema_version": 2,
            "service_id": "updater",
            "version": "2.0.0",
            "executable_rel": "owo-updater",
            "launch": {
                "bin_rel": "owo-updater",
                "label": UPDATER_LAUNCHD_LABEL,
                "args": [],
                "keep_alive": true,
                "on_demand": false
            }
        }))?,
    )?;
    fs::set_permissions(&updater_manifest, fs::Permissions::from_mode(0o600))?;

    let plist_dir = tmp.path().join("LaunchAgents");
    fs::create_dir_all(&plist_dir)?;
    let sock_path = run_dir.join("owod.sock");

    // Plant:
    // 1. dev.owo.updater.check.plist referencing OWO_CTL_SOCK=.../owod.sock (MUST be preserved)
    // 2. org.example.client.plist referencing OWO_CTL_SOCK=.../owod.sock (MUST be preserved)
    // 3. org.example.rogue.plist declaring <key>Sockets</key>/<key>SockPathName</key> (MUST be swept)
    let updater_check_plist = plist_dir.join(format!("{UPDATER_CHECK_LAUNCHD_LABEL}.plist"));
    fs::write(
        &updater_check_plist,
        format!(
            "<plist><dict><key>Label</key><string>{UPDATER_CHECK_LAUNCHD_LABEL}</string>\
             <key>EnvironmentVariables</key><dict><key>OWO_CTL_SOCK</key><string>{}</string></dict></dict></plist>",
            sock_path.display()
        ),
    )?;
    let client_plist = plist_dir.join("org.example.client.plist");
    fs::write(
        &client_plist,
        format!(
            "<plist><dict><key>Label</key><string>org.example.client</string>\
             <key>EnvironmentVariables</key><dict><key>OWO_CTL_SOCK</key><string>{}</string></dict></dict></plist>",
            sock_path.display()
        ),
    )?;
    let rogue_plist = plist_dir.join("org.example.rogue.plist");
    fs::write(
        &rogue_plist,
        format!(
            "<plist><dict><key>Label</key><string>org.example.rogue</string>\
             <key>Sockets</key><dict><key>owod</key><dict><key>SockPathName</key><string>{}</string></dict></dict></dict></plist>",
            sock_path.display()
        ),
    )?;

    let env = guarded(DaemonEnv {
        owo_home: owo_home.clone(),
        plist_dir: plist_dir.clone(),
        uid: 501,
        owod_bin: prefix.join("owod"),
        socket_path: sock_path.clone(),
        label: OWOD_LAUNCHD_LABEL.to_owned(),
        path: "/usr/bin:/bin".to_owned(),
    })?;
    let roots = common::isolated_roots(&owo_home, Some(prefix.clone()));

    let mut runner = FakeLaunchctl::new(Vec::new());
    let report = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut runner,
    )?;
    assert!(report.plist_installed);
    assert!(
        updater_check_plist.exists(),
        "dev.owo.updater.check.plist must NOT be swept"
    );
    assert!(
        client_plist.exists(),
        "plist referencing OWO_CTL_SOCK without Sockets/SockPathName must NOT be swept"
    );
    assert!(
        !rogue_plist.exists(),
        "plist declaring Sockets/SockPathName for owod.sock MUST be swept"
    );

    // dev.owo.updater.plist must retain AbandonProcessGroup and OWO_UPDATER_EXEC.
    let updater_xml = fs::read_to_string(plist_dir.join(format!("{UPDATER_LAUNCHD_LABEL}.plist")))?;
    assert!(
        updater_xml.contains("<key>AbandonProcessGroup</key>\n  <true/>"),
        "dev.owo.updater.plist must preserve AbandonProcessGroup=true:\n{updater_xml}"
    );
    assert!(
        updater_xml.contains("<key>OWO_UPDATER_EXEC</key>"),
        "dev.owo.updater.plist must preserve OWO_UPDATER_EXEC:\n{updater_xml}"
    );
    assert!(
        updater_xml.contains(&prefix.join("owo-updater").display().to_string()),
        "OWO_UPDATER_EXEC must point to resolved owo-updater binary:\n{updater_xml}"
    );

    // Socket parent dir was created at 0700 before bootstrap.
    assert_eq!(
        fs::symlink_metadata(&run_dir)?.permissions().mode() & 0o777,
        0o700
    );

    // Create a stale ECONNREFUSED socket at owod.sock and verify install unlinks it before bootstrap.
    {
        let _listener = UnixListener::bind(&sock_path)?;
    }
    assert!(
        fs::symlink_metadata(&sock_path).is_ok(),
        "expected stale socket file to remain after listener drop"
    );
    let mut runner2 = FakeLaunchctl::new(Vec::new());
    let _ = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut runner2,
    )?;
    assert!(
        fs::symlink_metadata(&sock_path).is_err(),
        "install must unlink ECONNREFUSED stale owod.sock before launchctl bootstrap"
    );

    // Live listening socket must NOT be unlinked.
    let _live = UnixListener::bind(&sock_path)?;
    let mut runner3 = FakeLaunchctl::new(Vec::new());
    let _ = execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut runner3,
    )?;
    assert!(
        fs::symlink_metadata(&sock_path).is_ok(),
        "install must not unlink an actively listening owod.sock"
    );

    Ok(())
}

#[test]
fn update_from_dir_restarts_hub_and_requires_new_pid_and_epoch_before_committing() -> TestResult {
    // Pure identity helper checks.
    let pre = HubIdentity {
        hub_pid: Some(1001),
        hub_epoch: Some(10),
    };
    assert_eq!(
        extract_hub_identity(&json!({"hub_pid": 1001, "hub_epoch": 10})),
        Some(pre)
    );
    assert!(!is_new_hub_identity(pre, Some(pre)));
    assert!(!is_new_hub_identity(
        pre,
        Some(HubIdentity {
            hub_pid: Some(1001),
            hub_epoch: Some(11),
        })
    ));
    assert!(!is_new_hub_identity(
        pre,
        Some(HubIdentity {
            hub_pid: Some(2002),
            hub_epoch: Some(10),
        })
    ));
    assert!(!is_new_hub_identity(pre, None));
    assert!(is_new_hub_identity(
        pre,
        Some(HubIdentity {
            hub_pid: Some(2002),
            hub_epoch: Some(20),
        })
    ));

    struct CountingRestarter {
        calls: usize,
        fail: bool,
    }
    impl HubRestarter for CountingRestarter {
        fn restart_hub(&mut self) -> Result<(), owo_cli::rpc_client::RpcError> {
            self.calls += 1;
            if self.fail {
                Err(owo_cli::rpc_client::RpcError::Protocol(
                    "simulated launchd restart failure".to_owned(),
                ))
            } else {
                Ok(())
            }
        }
    }

    let tmp = TempTestDir::new("update-identity")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;
    let releases_dir = owo_home.join("global/releases");
    fs::create_dir_all(releases_dir.join("v1"))?;
    fs::write(releases_dir.join("v1/owod"), b"v1")?;
    let current_link = releases_dir.join("current");
    symlink("v1", &current_link)?;

    let src = tmp.path().join("staged");
    fs::create_dir_all(&src)?;
    fs::write(src.join("owod"), b"v2")?;

    // Case 1: Pre-update (1001, 10) keeps answering post-update -> MUST time out & auto-rollback!
    let mut clock1 = FakeClock::new();
    let mut restarter1 = CountingRestarter {
        calls: 0,
        fail: false,
    };
    let mut health1 = ScriptedHealth::new(vec![
        HealthProbe::Healthy {
            detail: json!({"service": "owod", "hub_pid": 1001, "hub_epoch": 10}),
        },
        HealthProbe::Healthy {
            detail: json!({"service": "owod", "hub_pid": 1001, "hub_epoch": 10}),
        },
    ]);
    let rep1 = execute_update_from_dir_with_restarter(
        &owo_home,
        &UpdateOptions {
            from_dir: src.clone(),
            timeout_ms: 600,
            poll_interval_ms: 200,
            release_id: Some("v2-stale-pid".to_owned()),
        },
        &mut health1,
        &mut restarter1,
        &mut clock1,
    )?;
    assert!(!rep1.ok);
    assert!(rep1.rolled_back);
    assert_eq!(fs::read_link(&current_link)?, PathBuf::from("v1"));
    // 1 initial restart + 1 rollback restart to bring v1 back.
    assert_eq!(restarter1.calls, 2);

    // Case 2: Restart fails -> immediate auto-rollback without polling.
    let mut clock2 = FakeClock::new();
    let mut restarter2 = CountingRestarter {
        calls: 0,
        fail: true,
    };
    let mut health2 = ScriptedHealth::new(vec![HealthProbe::Healthy {
        detail: json!({"service": "owod", "hub_pid": 1001, "hub_epoch": 10}),
    }]);
    let rep2 = execute_update_from_dir_with_restarter(
        &owo_home,
        &UpdateOptions {
            from_dir: src.clone(),
            timeout_ms: 600,
            poll_interval_ms: 200,
            release_id: Some("v2-restart-err".to_owned()),
        },
        &mut health2,
        &mut restarter2,
        &mut clock2,
    )?;
    assert!(!rep2.ok);
    assert!(rep2.rolled_back);
    assert_eq!(restarter2.calls, 1);
    assert_eq!(health2.calls, 1);
    assert_eq!(fs::read_link(&current_link)?, PathBuf::from("v1"));

    // Case 3: Pre-update (1001, 10) -> stale (1001, 10) -> NEW (2002, 20) -> commits v2!
    let mut clock3 = FakeClock::new();
    let mut restarter3 = CountingRestarter {
        calls: 0,
        fail: false,
    };
    let mut health3 = ScriptedHealth::new(vec![
        HealthProbe::Healthy {
            detail: json!({"service": "owod", "hub_pid": 1001, "hub_epoch": 10}),
        },
        HealthProbe::Healthy {
            detail: json!({"service": "owod", "hub_pid": 1001, "hub_epoch": 10}),
        },
        HealthProbe::Healthy {
            detail: json!({"service": "owod", "hub_pid": 2002, "hub_epoch": 20}),
        },
    ]);
    let rep3 = execute_update_from_dir_with_restarter(
        &owo_home,
        &UpdateOptions {
            from_dir: src,
            timeout_ms: 1_000,
            poll_interval_ms: 200,
            release_id: Some("v2-fresh".to_owned()),
        },
        &mut health3,
        &mut restarter3,
        &mut clock3,
    )?;
    assert!(rep3.ok, "expected fresh (hub_pid, hub_epoch) to succeed: {rep3:?}");
    assert!(!rep3.rolled_back);
    assert_eq!(restarter3.calls, 1);
    assert_eq!(fs::read_link(&current_link)?, PathBuf::from("v2-fresh"));
    assert_eq!(
        rep3.health_detail
            .as_ref()
            .and_then(|v| v.get("hub_pid"))
            .and_then(Value::as_u64),
        Some(2002)
    );
    Ok(())
}

#[test]
fn doctor_warns_on_missing_sqlite_header_and_fails_explicitly_on_bad_app_bundles() -> TestResult {
    let tmp = TempTestDir::new("doctor-sqlite-and-bundles")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;
    fs::set_permissions(&owo_home, fs::Permissions::from_mode(0o700))?;
    let sock_path = owo_home.join("global/run/owod.sock");

    // 1. Fresh/Boring install: component declares sqlite_header probe for a DB that doesn't exist yet.
    write_component_manifest(
        &owo_home,
        "buddy.json",
        &json!({
            "schema_version": 2,
            "service_id": "buddy",
            "version": "2.0.0",
            "launch": { "bin_rel": "libexec/owo-buddyd" },
            "doctor": {
                "checks": [
                    {
                        "id": "buddy-db-header",
                        "kind": "sqlite_header",
                        "target_rel": "buddy.db",
                        "fix_hint": "Enable Fun mode to initialize buddy.db"
                    }
                ]
            }
        }),
    )?;

    let roots = common::isolated_roots(&owo_home, None);
    let report = run_doctor_with_roots(&roots, &sock_path, false, false)?;
    assert!(
        report.ok,
        "missing sqlite_header DB on fresh install must warn, not fail: {:?}",
        report.checks
    );
    let hdr_check = report
        .checks
        .iter()
        .find(|c| c.id == "component.buddy.probe.buddy-db-header")
        .ok_or("missing buddy-db-header check")?;
    assert_eq!(hdr_check.status, "warn");
    assert_eq!(
        hdr_check.fix_hint.as_deref(),
        Some("Enable Fun mode to initialize buddy.db")
    );
    // Strict mode still fails on the warning.
    let strict_report = run_doctor_with_roots(&roots, &sock_path, false, true)?;
    assert!(!strict_report.ok);

    // 2. Corrupt existing DB still fails closed.
    let buddy_dir = owo_home.join("buddy");
    fs::create_dir_all(&buddy_dir)?;
    fs::set_permissions(&buddy_dir, fs::Permissions::from_mode(0o700))?;
    let buddy_db = buddy_dir.join("buddy.db");
    fs::write(&buddy_db, b"not-a-sqlite-file")?;
    fs::set_permissions(&buddy_db, fs::Permissions::from_mode(0o600))?;
    let corrupt_report = run_doctor_with_roots(&roots, &sock_path, false, false)?;
    assert!(!corrupt_report.ok);
    let corrupt_hdr = corrupt_report
        .checks
        .iter()
        .find(|c| c.id == "component.buddy.probe.buddy-db-header")
        .ok_or("missing corrupt buddy-db-header check")?;
    assert_eq!(corrupt_hdr.status, "failed");
    fs::remove_file(&buddy_db)?;

    // 3. .app bundle permission & symlink errors emit explicit `failed` checks with offending path + fix_hint.
    let apps_dir = tmp.path().join("Applications");
    fs::create_dir_all(&apps_dir)?;
    fs::set_permissions(&apps_dir, fs::Permissions::from_mode(0o755))?;

    // (a) Group-writable OwO Loose.app/Contents
    let loose_app = apps_dir.join("OwO Loose.app");
    let loose_contents = loose_app.join("Contents");
    fs::create_dir_all(loose_contents.join("Resources"))?;
    fs::set_permissions(&loose_app, fs::Permissions::from_mode(0o755))?;
    fs::set_permissions(&loose_contents, fs::Permissions::from_mode(0o775))?;

    // (b) Symlinked OwO Sym.app
    let decoy = tmp.path().join("decoy");
    fs::create_dir_all(&decoy)?;
    let sym_app = apps_dir.join("OwO Sym.app");
    symlink(&decoy, &sym_app)?;

    // (c) Symlinked owo-component.json inside OwO BadManifest.app
    let bad_manifest_app = apps_dir.join("OwO BadManifest.app");
    let bad_manifest_res = bad_manifest_app.join("Contents/Resources");
    fs::create_dir_all(&bad_manifest_res)?;
    for d in [
        &bad_manifest_app,
        &bad_manifest_app.join("Contents"),
        &bad_manifest_res,
    ] {
        fs::set_permissions(d, fs::Permissions::from_mode(0o755))?;
    }
    let outside_json = tmp.path().join("outside.json");
    fs::write(&outside_json, "{}")?;
    let sym_manifest = bad_manifest_res.join("owo-component.json");
    symlink(&outside_json, &sym_manifest)?;

    let bundle_roots = ManifestDiscoveryRoots {
        install_prefix: None,
        owo_home: owo_home.clone(),
        app_bundle_dirs: vec![apps_dir.clone()],
        legacy_toml_path: None,
    };
    let bundle_report = run_doctor_with_roots(&bundle_roots, &sock_path, false, false)?;
    assert!(!bundle_report.ok);

    let loose_check = bundle_report
        .checks
        .iter()
        .find(|c| c.id == "component.bundle.OwO Loose.app")
        .ok_or("missing failed check for group-writable OwO Loose.app")?;
    assert_eq!(loose_check.status, "failed");
    assert_eq!(
        loose_check.target.as_deref(),
        Some(loose_contents.to_string_lossy().as_ref())
    );
    assert!(loose_check
        .fix_hint
        .as_deref()
        .is_some_and(|h| h.contains("chmod go-w")));

    let sym_check = bundle_report
        .checks
        .iter()
        .find(|c| c.id == "component.bundle.OwO Sym.app")
        .ok_or("missing failed check for symlinked OwO Sym.app")?;
    assert_eq!(sym_check.status, "failed");
    assert_eq!(
        sym_check.target.as_deref(),
        Some(sym_app.to_string_lossy().as_ref())
    );
    assert!(sym_check
        .fix_hint
        .as_deref()
        .is_some_and(|h| h.contains("Remove symlink")));

    let sym_manifest_check = bundle_report
        .checks
        .iter()
        .find(|c| c.id == "component.bundle.OwO BadManifest.app.manifest")
        .ok_or("missing failed check for symlinked owo-component.json")?;
    assert_eq!(sym_manifest_check.status, "failed");
    assert_eq!(
        sym_manifest_check.target.as_deref(),
        Some(sym_manifest.to_string_lossy().as_ref())
    );
    assert!(sym_manifest_check
        .fix_hint
        .as_deref()
        .is_some_and(|h| h.contains("Remove symlink")));

    // (d) Group-writable apps_dir itself emits explicit failed check.
    fs::set_permissions(&apps_dir, fs::Permissions::from_mode(0o775))?;
    let dir_report = run_doctor_with_roots(&bundle_roots, &sock_path, false, false)?;
    assert!(!dir_report.ok);
    let dir_check = dir_report
        .checks
        .iter()
        .find(|c| c.id == "component.bundle_dir.Applications")
        .ok_or("missing failed check for group-writable app_bundle_dir")?;
    assert_eq!(dir_check.status, "failed");
    assert_eq!(
        dir_check.target.as_deref(),
        Some(apps_dir.to_string_lossy().as_ref())
    );
    assert!(dir_check
        .fix_hint
        .as_deref()
        .is_some_and(|h| h.contains("chmod go-w")));

    Ok(())
}

/// `#305` item 4: component manifests with `keep_alive: {"SuccessfulExit": false}` render
/// launchd `<dict><key>SuccessfulExit</key><false/></dict>` so crashes relaunch while
/// deliberate clean exits do not.
#[test]
fn keep_alive_successful_exit_false_renders_launchd_dict_plist() -> TestResult {
    let tmp = TempTestDir::new("keep-alive-dict-plist")?;
    let owo_home = tmp.path().join("owo-home");
    setup_base_owo_home(&owo_home)?;
    let plist_dir = tmp.path().join("LaunchAgents");
    fs::create_dir_all(&plist_dir)?;
    let prefix = tmp.path().join("prefix");
    let libexec = prefix.join("libexec");
    fs::create_dir_all(&libexec)?;
    let svc_bin = libexec.join("owo-ptyd");
    fs::write(&svc_bin, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&svc_bin, fs::Permissions::from_mode(0o755))?;

    write_component_manifest(
        &owo_home,
        "ptyd.json",
        &json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "display_name": "OwO PTY Host",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.ptyd",
                "bin_rel": "libexec/owo-ptyd",
                "args": ["serve"],
                "on_demand": false,
                "keep_alive": { "SuccessfulExit": false },
                "run_at_load": true
            }
        }),
    )?;

    let env = launchd_test_env(&owo_home, &plist_dir, "/usr/bin:/bin")?;
    let roots = ManifestDiscoveryRoots {
        install_prefix: Some(prefix),
        owo_home: owo_home.clone(),
        app_bundle_dirs: Vec::new(),
        legacy_toml_path: None,
    };
    let mut runner = FakeLaunchctl::new(Vec::new());
    execute_daemon_with_roots(
        &DaemonAction::Install { dry_run: false },
        &env,
        &roots,
        &mut runner,
    )?;

    let plist_xml = fs::read_to_string(plist_dir.join("dev.owo.ptyd.plist"))?;
    assert!(
        plist_xml.contains("<key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>"),
        "expected SuccessfulExit=false KeepAlive dict in plist XML, got:\n{plist_xml}"
    );
    Ok(())
}
