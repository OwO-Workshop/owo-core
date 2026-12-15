//! End-to-end multi-daemon reconnect integration test (`#305`).
//!
//! Spawns a real temporary `owod` plus all 5 core component daemons (`owo-ptyd`, `owo-buddyd`,
//! `owo-hw-broker`, `owo-stats`, `owo-authd`) against an isolated temp `OWO_HOME`, kills `owod`,
//! verifies every daemon stays alive and `owo-ptyd --health` reports `disconnected`, restarts
//! `owod`, and verifies every component re-registers within 10 seconds, keeps its original PID,
//! still answers an RPC, and `owo-ptyd --health` reports `connected`.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    ClientIdentity, CtlClient, HelloParams, PeerAuthPolicy, PeerRole, ServiceCallParams,
    FEATURE_RPC_CANCEL, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    PROTOCOL_VERSION_STR,
};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempOwoHome {
    root: PathBuf,
}

impl TempOwoHome {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from("/tmp").join(format!("owo-{tag}-{}-{seq}", std::process::id()));
        if root.exists() {
            fs::remove_dir_all(&root)?;
        }
        fs::create_dir_all(root.join("global/run"))?;
        fs::create_dir_all(root.join("global/logs"))?;
        fs::create_dir_all(root.join("products/ptyd"))?;
        fs::create_dir_all(root.join("products/buddy"))?;
        fs::create_dir_all(root.join("products/authd"))?;
        for rel in [
            "",
            "global",
            "global/run",
            "global/logs",
            "products",
            "products/ptyd",
            "products/buddy",
            "products/authd",
        ] {
            let p = if rel.is_empty() {
                root.clone()
            } else {
                root.join(rel)
            };
            fs::set_permissions(&p, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { root })
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn socket_path(&self) -> PathBuf {
        self.root.join("global/run/owod.sock")
    }
}

impl Drop for TempOwoHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct ChildGuard {
    name: &'static str,
    child: Option<Child>,
}

impl ChildGuard {
    fn new(name: &'static str, child: Child) -> Self {
        Self {
            name,
            child: Some(child),
        }
    }

    fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn assert_alive(&mut self) -> TestResult {
        let Some(child) = self.child.as_mut() else {
            return Err(format!("{} already reaped", self.name).into());
        };
        if let Some(status) = child.try_wait()? {
            return Err(format!("{} exited unexpectedly with {status}", self.name).into());
        }
        Ok(())
    }

    fn kill_hard(&mut self) -> TestResult {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok(())
    }

    fn terminate_gracefully(&mut self, timeout: Duration) -> Result<Option<i32>, Box<dyn std::error::Error>> {
        let Some(mut child) = self.child.take() else {
            return Ok(None);
        };
        let pid = child.id() as libc::pid_t;
        // SAFETY: sending SIGTERM to our own spawned child process.
        unsafe {
            let _ = libc::kill(pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                return Ok(status.code());
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let status = child.wait()?;
        Ok(status.code())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let pid = child.id() as libc::pid_t;
            // SAFETY: best-effort SIGTERM then SIGKILL cleanup of test child.
            unsafe {
                let _ = libc::kill(pid, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn ensure_workspace_bins(owod_bin: &Path, names: &[&str]) -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let bin_dir = owod_bin
        .parent()
        .ok_or("CARGO_BIN_EXE_owod has no parent directory")?;
    let missing: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| !bin_dir.join(name).is_file())
        .collect();
    if !missing.is_empty() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir
            .parent()
            .and_then(Path::parent)
            .ok_or("failed to locate workspace root")?;
        let mut cmd = Command::new(env!("CARGO"));
        cmd.current_dir(workspace_root)
            .arg("build")
            .arg("--locked")
            .arg("--bins");
        if bin_dir.file_name().and_then(|n| n.to_str()) == Some("release") {
            cmd.arg("--release");
        }
        for pkg in [
            "owo-ptyd",
            "owo-buddyd",
            "owo-hw-broker",
            "owo-stats",
            "owo-authd",
        ] {
            cmd.arg("-p").arg(pkg);
        }
        let status = cmd.status()?;
        if !status.success() {
            return Err(format!("cargo build for sibling daemons failed: {status}").into());
        }
    }
    let mut paths = Vec::with_capacity(names.len());
    for name in names {
        let p = bin_dir.join(name);
        if !p.is_file() {
            return Err(format!("expected workspace binary at {}", p.display()).into());
        }
        paths.push(p);
    }
    Ok(paths)
}

fn to_map(val: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match val {
        Value::Object(map) => Ok(map),
        other => Err(format!("expected JSON object, got {other}").into()),
    }
}

fn connect_cli_client(
    socket_path: &Path,
) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    let mut client = CtlClient::connect_with_policy(
        socket_path,
        Duration::from_secs(5),
        &PeerAuthPolicy::default(),
    )?;
    let _ = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            instance_id: "reconnect-test-cli".to_owned(),
        },
        capabilities: vec!["service.call".into()],
        features: vec![FEATURE_RPC_CANCEL.into()],
        required_features: Vec::new(),
    })?;
    Ok(client)
}

fn rpc_call(
    client: &mut CtlClient<UnixStream>,
    _id: u64,
    method: &str,
    params: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let result = client.call(method, to_map(params)?)?;
    Ok(Value::Object(result))
}

fn wait_for_owod_ready(
    socket_path: &Path,
    timeout: Duration,
) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::from("not attempted");
    while Instant::now() < deadline {
        if socket_path.exists() {
            match connect_cli_client(socket_path) {
                Ok(mut client) => match rpc_call(&mut client, 2, "health.get", json!({})) {
                    Ok(_) => return Ok(client),
                    Err(err) => last_err = err.to_string(),
                },
                Err(err) => last_err = err.to_string(),
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(format!("owod did not become ready within {timeout:?}: {last_err}").into())
}

fn wait_for_all_services_online(
    client: &mut CtlClient<UnixStream>,
    expected: &[&str],
    timeout: Duration,
) -> TestResult {
    let deadline = Instant::now() + timeout;
    let mut req_id = 100u64;
    let mut last_online = BTreeSet::new();
    while Instant::now() < deadline {
        req_id += 1;
        if let Ok(result) = rpc_call(client, req_id, "service.discover", json!({})) {
            let mut online = BTreeSet::new();
            if let Some(services) = result.get("products").and_then(Value::as_array) {
                for svc in services {
                    if svc.get("online").and_then(Value::as_bool) == Some(true) {
                        if let Some(id) = svc.get("service_id").and_then(Value::as_str) {
                            online.insert(id.to_owned());
                        }
                    }
                }
            }
            if expected.iter().all(|id| online.contains(*id)) {
                return Ok(());
            }
            last_online = online;
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(format!(
        "timed out waiting for services {expected:?} to register (online: {last_online:?})"
    )
    .into())
}

fn verify_all_component_rpcs(client: &mut CtlClient<UnixStream>, base_id: u64) -> TestResult {
    let calls: &[(&str, &str, Value)] = &[
        ("ptyd", "session_list", json!({})),
        ("buddy", "status", json!({})),
        ("hw", "status", json!({})),
        ("stats", "status", json!({})),
        ("auth", "list", json!({ "host_id": "local" })),
    ];
    for (idx, (service_id, action, arguments)) in calls.iter().enumerate() {
        let params = serde_json::to_value(ServiceCallParams {
            service_id: (*service_id).to_owned(),
            action: (*action).to_owned(),
            arguments: to_map(arguments.clone())?,
            timeout_ms: Some(4_000),
            idempotency_key: None,
            call_stack: Vec::new(),
            deadline_unix_ms: None,
            target_host: None,
            approval_token: None,
        })?;
        let res = rpc_call(client, base_id + idx as u64, "service.call", params)?;
        assert!(
            res.is_object(),
            "{service_id}.{action} should return a JSON object"
        );
    }
    Ok(())
}

fn run_ptyd_health(ptyd_bin: &Path, owo_home: &Path, socket_path: &Path) -> Result<Value, Box<dyn std::error::Error>> {
    let output = Command::new(ptyd_bin)
        .arg("--health")
        .arg("--socket")
        .arg(socket_path)
        .env("OWO_HOME", owo_home)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "owo-ptyd --health failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let parsed: Value = serde_json::from_slice(&output.stdout)?;
    Ok(parsed)
}

fn spawn_owod(owod_bin: &Path, owo_home: &Path, socket_path: &Path) -> Result<ChildGuard, Box<dyn std::error::Error>> {
    let child = Command::new(owod_bin)
        .arg("serve")
        .arg("--socket")
        .arg(socket_path)
        .arg("--data-dir")
        .arg(owo_home.join("global"))
        .env("OWO_HOME", owo_home)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(ChildGuard::new("owod", child))
}

#[test]
fn all_core_daemons_survive_owod_kill_and_reregister_within_10s() -> TestResult {
    let owod_bin = Path::new(env!("CARGO_BIN_EXE_owod"));
    let bin_paths = ensure_workspace_bins(
        owod_bin,
        &[
            "owo-ptyd",
            "owo-buddyd",
            "owo-hw-broker",
            "owo-stats",
            "owo-authd",
        ],
    )?;
    let ptyd_bin = &bin_paths[0];
    let buddyd_bin = &bin_paths[1];
    let hw_bin = &bin_paths[2];
    let stats_bin = &bin_paths[3];
    let authd_bin = &bin_paths[4];

    let home = TempOwoHome::new("r305")?;
    let sock = home.socket_path();

    // 1. Start initial owod and set display.mode = "fun" so owo-buddyd stays online.
    let mut owod_proc = spawn_owod(owod_bin, home.root(), &sock)?;
    let mut cli = wait_for_owod_ready(&sock, Duration::from_secs(10))?;
    let _ = rpc_call(
        &mut cli,
        10,
        "config.set",
        json!({
            "entries": [{ "key": "display.mode", "value": "fun" }]
        }),
    )?;

    // 2. Spawn all 5 core component daemons against this isolated OWO_HOME.
    let mut ptyd = ChildGuard::new(
        "owo-ptyd",
        Command::new(ptyd_bin)
            .arg("serve")
            .arg("--socket")
            .arg(&sock)
            .arg("--data-dir")
            .arg(home.root().join("products/ptyd"))
            .env("OWO_HOME", home.root())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let mut buddyd = ChildGuard::new(
        "owo-buddyd",
        Command::new(buddyd_bin)
            .arg("--socket")
            .arg(&sock)
            .arg("--display-mode")
            .arg("fun")
            .arg("--buddy-root")
            .arg(home.root().join("products/buddy"))
            .env("OWO_HOME", home.root())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let mut hw = ChildGuard::new(
        "owo-hw-broker",
        Command::new(hw_bin)
            .arg("--socket")
            .arg(&sock)
            .arg("--owo-home")
            .arg(home.root())
            .env("OWO_HOME", home.root())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let mut stats = ChildGuard::new(
        "owo-stats",
        Command::new(stats_bin)
            .arg("--socket")
            .arg(&sock)
            .env("OWO_HOME", home.root())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let mut authd = ChildGuard::new(
        "owo-authd",
        Command::new(authd_bin)
            .arg("--serve")
            .arg("--socket")
            .arg(&sock)
            .arg("--db")
            .arg(home.root().join("products/authd/authd.db"))
            .env("OWO_HOME", home.root())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );

    let expected_services = ["ptyd", "buddy", "hw", "stats", "auth"];
    wait_for_all_services_online(&mut cli, &expected_services, Duration::from_secs(10))?;
    verify_all_component_rpcs(&mut cli, 500)?;

    let health_before = run_ptyd_health(ptyd_bin, home.root(), &sock)?;
    assert_eq!(
        health_before.get("link_state").and_then(Value::as_str),
        Some("connected"),
        "owo-ptyd --health should report connected while owod is live"
    );

    let original_pids = [ptyd.pid(), buddyd.pid(), hw.pid(), stats.pid(), authd.pid()];
    drop(cli);

    // 3. Hard-kill owod (simulating an unexpected hub crash/restart).
    owod_proc.kill_hard()?;
    thread::sleep(Duration::from_millis(350));

    // Every component daemon must remain alive across hub EOF — zero exits!
    ptyd.assert_alive()?;
    buddyd.assert_alive()?;
    hw.assert_alive()?;
    stats.assert_alive()?;
    authd.assert_alive()?;

    // owo-ptyd --health must honestly report disconnected while owod is down.
    let health_down = run_ptyd_health(ptyd_bin, home.root(), &sock)?;
    assert_eq!(
        health_down.get("link_state").and_then(Value::as_str),
        Some("disconnected"),
        "owo-ptyd --health must report disconnected when owod is down"
    );

    // 4. Restart owod on the same OWO_HOME and socket.
    let mut owod_restarted = spawn_owod(owod_bin, home.root(), &sock)?;
    let mut cli_after = wait_for_owod_ready(&sock, Duration::from_secs(10))?;

    // Every single component must re-register within 10s and answer RPCs.
    wait_for_all_services_online(&mut cli_after, &expected_services, Duration::from_secs(10))?;
    verify_all_component_rpcs(&mut cli_after, 900)?;

    // Verify zero process restarts occurred (same PIDs survived the hub crash).
    assert_eq!(
        [ptyd.pid(), buddyd.pid(), hw.pid(), stats.pid(), authd.pid()],
        original_pids
    );
    ptyd.assert_alive()?;
    buddyd.assert_alive()?;
    hw.assert_alive()?;
    stats.assert_alive()?;
    authd.assert_alive()?;

    let health_after = run_ptyd_health(ptyd_bin, home.root(), &sock)?;
    assert_eq!(
        health_after.get("link_state").and_then(Value::as_str),
        Some("connected"),
        "owo-ptyd --health must report connected again after owod restarts"
    );

    // 5. Explicit SIGTERM produces clean exit 0 (respecting SuccessfulExit: false semantics).
    drop(cli_after);
    for daemon in [&mut ptyd, &mut buddyd, &mut hw, &mut stats, &mut authd] {
        let code = daemon.terminate_gracefully(Duration::from_secs(5))?;
        assert_eq!(
            code,
            Some(0),
            "{} should exit cleanly (code 0) on SIGTERM",
            daemon.name
        );
    }
    let owod_code = owod_restarted.terminate_gracefully(Duration::from_secs(5))?;
    assert_eq!(owod_code, Some(0), "owod should exit cleanly on SIGTERM");
    Ok(())
}
