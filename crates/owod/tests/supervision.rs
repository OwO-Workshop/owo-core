//! owod component supervision (#306): boot relaunch of missing components, crash relaunch with
//! backoff, crash-loop `Degraded`, and no relaunch after a clean `service.stop`.
//!
//! Safety: every hub uses `MockLauncher`, a temp root and a private socket. Manifests declare
//! no launchd `label`, so nothing here can reach `launchctl` or the real `~/.owo`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use owo_ctl::{
    AbilityManifest, ClientIdentity, CtlClient, HelloParams, PeerAuthPolicy, PeerRole,
    RegisterParams, FEATURE_RPC_CANCEL, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
    PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owod::hub::{
    ComponentLauncher, HubConfig, HubServer, LaunchFailure, LaunchOutcome, MicrokernelHub,
};
use owod::registry::{ComponentLaunchSpec, CRASH_LOOP_THRESHOLD};
use owod::supervisor::SupervisorConfig;
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Client = CtlClient<UnixStream>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        // Short /tmp path keeps the Unix socket under the 104-byte sun_path limit.
        let path = PathBuf::from(format!("/tmp/owosup-{}-{tag}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Records every launch and hands it to the test, which plays the component.
struct MockLauncher {
    launches: Sender<(String, Instant)>,
    stops: Mutex<Vec<String>>,
}

impl ComponentLauncher for MockLauncher {
    fn start_component(
        &self,
        service_id: &str,
        _spec: &ComponentLaunchSpec,
        _socket_path: Option<&Path>,
    ) -> Result<LaunchOutcome, LaunchFailure> {
        self.launches
            .send((service_id.to_owned(), Instant::now()))
            .map_err(|err| LaunchFailure {
                message: format!("test receiver gone: {err}"),
                stderr_tail: None,
                recovery_cmd: "none".to_owned(),
            })?;
        Ok(LaunchOutcome {
            pid: None,
            method: "mock".to_owned(),
            detail: None,
        })
    }

    fn stop_component(
        &self,
        service_id: &str,
        _spec: Option<&ComponentLaunchSpec>,
        _running_pid: Option<i32>,
    ) -> Result<String, LaunchFailure> {
        if let Ok(mut stops) = self.stops.lock() {
            stops.push(service_id.to_owned());
        }
        Ok(format!("mock stopped {service_id}"))
    }
}

fn mock_launcher() -> (Arc<MockLauncher>, Receiver<(String, Instant)>) {
    let (tx, rx) = mpsc::channel();
    let launcher = Arc::new(MockLauncher {
        launches: tx,
        stops: Mutex::new(Vec::new()),
    });
    (launcher, rx)
}

fn write_manifest(root: &Path, service_id: &str, launch: &Value) -> TestResult {
    let dir = root.join("components");
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    let path = dir.join(format!("{service_id}.json"));
    let manifest = json!({
        "schema_version": 2,
        "service_id": service_id,
        "display_name": service_id,
        "version": "2.0.0",
        "launch": launch,
    });
    fs::write(&path, serde_json::to_vec_pretty(&manifest)?)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn keep_alive(service_id: &str) -> Value {
    json!({ "bin_rel": format!("libexec/owo-test-{service_id}"), "keep_alive": true })
}

fn start_hub(
    root: &Path,
    launcher: Arc<MockLauncher>,
    supervisor: Option<SupervisorConfig>,
) -> Result<(HubServer, PathBuf), Box<dyn std::error::Error>> {
    let sock = root.join("owod.sock");
    let mut cfg = HubConfig::in_dir(root);
    cfg.boot_reconcile_window_ms = 0;
    cfg.supervisor = supervisor;
    let hub = MicrokernelHub::open(cfg)?.with_launcher(launcher);
    Ok((HubServer::bind(&sock, hub)?, sock))
}

fn connect(
    sock: &Path,
    role: PeerRole,
    service_id: Option<&str>,
) -> Result<Client, Box<dyn std::error::Error>> {
    let mut client =
        CtlClient::connect_with_policy(sock, Duration::from_secs(5), &PeerAuthPolicy::default())?;
    let _ = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role,
        client: ClientIdentity {
            service_id: service_id.map(str::to_owned),
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            instance_id: format!("sup-{}", service_id.unwrap_or("cli")),
        },
        capabilities: vec!["service.call".into()],
        features: vec![FEATURE_RPC_CANCEL.into()],
        required_features: Vec::new(),
    })?;
    Ok(client)
}

/// Plays the component: connects and registers `service_id`. Dropping the client is a crash.
fn register(sock: &Path, service_id: &str) -> Result<Client, Box<dyn std::error::Error>> {
    let mut client = connect(sock, PeerRole::Product, Some(service_id))?;
    let reg = RegisterParams {
        service_id: service_id.to_owned(),
        version: "2.0.0".to_owned(),
        pid: std::process::id().max(1),
        host_id: None,
        capabilities: vec!["service.call".into()],
        abilities: AbilityManifest::default(),
        extra: Map::new(),
    };
    let Value::Object(params) = serde_json::to_value(reg)? else {
        return Err("register params not an object".into());
    };
    let _ = client.call("service.register", params)?;
    Ok(client)
}

fn health(sock: &Path) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    let mut cli = connect(sock, PeerRole::Client, None)?;
    Ok(cli.call("service.health", Map::new())?)
}

fn supervised_status(health: &Map<String, Value>, service_id: &str) -> Option<String> {
    health
        .get("supervised")?
        .as_array()?
        .iter()
        .find(|e| e.get("service_id").and_then(Value::as_str) == Some(service_id))?
        .get("status")?
        .as_str()
        .map(str::to_owned)
}

fn expect_launch(
    rx: &Receiver<(String, Instant)>,
    within: Duration,
) -> Result<(String, Instant), Box<dyn std::error::Error>> {
    Ok(rx.recv_timeout(within)?)
}

fn expect_no_launch(rx: &Receiver<(String, Instant)>, quiet: Duration) -> TestResult {
    match rx.recv_timeout(quiet) {
        Ok((id, _)) => Err(format!("unexpected launch of '{id}'").into()),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

const BASE_MS: u64 = 40;
const FAST: SupervisorConfig = SupervisorConfig {
    grace_ms: 100,
    backoff_base_ms: BASE_MS,
};

#[test]
fn crashed_component_is_relaunched_with_backoff_until_degraded() -> TestResult {
    let tmp = TempDir::new("crash")?;
    write_manifest(&tmp.0, "alpha", &keep_alive("alpha"))?;
    let (launcher, rx) = mock_launcher();
    let (mut server, sock) = start_hub(&tmp.0, launcher, Some(FAST))?;

    // Boot launch, then each crash (dropped client) must lead to a relaunch with a growing delay.
    let (id, _) = expect_launch(&rx, Duration::from_secs(3))?;
    assert_eq!(id, "alpha");
    let mut delays = Vec::new();
    for crash in 1..CRASH_LOOP_THRESHOLD {
        let component = register(&sock, "alpha")?;
        drop(component);
        let crashed_at = Instant::now();
        let (id, launched_at) = expect_launch(&rx, Duration::from_secs(5))?;
        assert_eq!(id, "alpha", "relaunch after crash {crash}");
        delays.push(launched_at.duration_since(crashed_at));
    }
    for (n, delay) in delays.iter().enumerate() {
        // After launch n+1 the backoff is base * 2^(n+1); allow 10 ms for clock granularity.
        let floor = Duration::from_millis((BASE_MS << (n + 1)).saturating_sub(10));
        assert!(
            *delay >= floor,
            "relaunch {n} came after {delay:?}, below backoff {floor:?}"
        );
    }

    // The 5th crash crosses CRASH_LOOP_THRESHOLD: Degraded, and no more launches.
    let component = register(&sock, "alpha")?;
    drop(component);
    expect_no_launch(&rx, Duration::from_millis(BASE_MS * 32 + 500))?;
    let snap = health(&sock)?;
    assert_eq!(
        supervised_status(&snap, "alpha").as_deref(),
        Some("degraded")
    );
    let registry_status = snap
        .get("services")
        .and_then(Value::as_array)
        .and_then(|s| {
            s.iter()
                .find(|e| e.get("service_id") == Some(&json!("alpha")))
        })
        .and_then(|e| e.get("status"))
        .cloned();
    assert_eq!(registry_status, Some(json!("degraded")));

    // An explicit service.start (what `owo doctor --fix` sends) re-arms supervision.
    let start_sock = sock.clone();
    let starter = std::thread::spawn(move || -> Result<Map<String, Value>, String> {
        let mut cli = connect(&start_sock, PeerRole::Client, None).map_err(|e| e.to_string())?;
        let params =
            serde_json::from_value(json!({ "service_id": "alpha" })).map_err(|e| e.to_string())?;
        cli.call("service.start", params).map_err(|e| e.to_string())
    });
    let (id, _) = expect_launch(&rx, Duration::from_secs(3))?;
    assert_eq!(id, "alpha");
    let _alpha = register(&sock, "alpha")?;
    let started = starter
        .join()
        .map_err(|_| "service.start thread panicked")?
        .map_err(std::io::Error::other)?;
    assert_eq!(started.get("started"), Some(&Value::Bool(true)));

    server.stop();
    Ok(())
}

#[test]
fn clean_service_stop_is_never_relaunched() -> TestResult {
    let tmp = TempDir::new("stop")?;
    write_manifest(&tmp.0, "alpha", &keep_alive("alpha"))?;
    let (launcher, rx) = mock_launcher();
    let (mut server, sock) = start_hub(&tmp.0, Arc::clone(&launcher), Some(FAST))?;

    let component = register(&sock, "alpha")?;
    let mut cli = connect(&sock, PeerRole::Client, None)?;
    let stopped = cli.call(
        "service.stop",
        serde_json::from_value(json!({ "service_id": "alpha" }))?,
    )?;
    assert_eq!(stopped.get("stopped"), Some(&Value::Bool(true)));
    drop(component);

    // Past the boot grace and several backoff periods: nothing launches.
    expect_no_launch(
        &rx,
        Duration::from_millis(FAST.grace_ms + BASE_MS * 8 + 300),
    )?;
    assert_eq!(
        supervised_status(&health(&sock)?, "alpha").as_deref(),
        Some("stopped")
    );
    assert_eq!(
        launcher.stops.lock().map_err(|_| "poisoned")?.as_slice(),
        ["alpha"]
    );

    server.stop();
    Ok(())
}

#[test]
fn owod_restart_relaunches_enabled_but_missing_components_only() -> TestResult {
    let tmp = TempDir::new("restart")?;
    write_manifest(&tmp.0, "alpha", &keep_alive("alpha"))?;
    write_manifest(
        &tmp.0,
        "beta",
        &json!({ "bin_rel": "libexec/owo-test-beta", "run_at_load": true }),
    )?;
    write_manifest(
        &tmp.0,
        "gamma",
        &json!({ "bin_rel": "libexec/owo-test-gamma", "on_demand": true }),
    )?;
    let slow_grace = SupervisorConfig {
        grace_ms: 600,
        backoff_base_ms: BASE_MS,
    };

    // First owod: everything is running, then owod goes away.
    let (launcher, rx) = mock_launcher();
    let (mut first, sock) = start_hub(&tmp.0, launcher, Some(slow_grace))?;
    let alpha = register(&sock, "alpha")?;
    let beta = register(&sock, "beta")?;
    first.stop();
    drop((alpha, beta));
    drop(first);
    assert!(
        rx.try_iter().next().is_none(),
        "first owod launched nothing"
    );

    // Restarted owod: beta comes back by itself within the grace period, alpha does not.
    let (launcher, rx) = mock_launcher();
    let (mut second, sock) = start_hub(&tmp.0, launcher, Some(slow_grace))?;
    let _beta = register(&sock, "beta")?;
    let (id, _) = expect_launch(&rx, Duration::from_secs(3))?;
    assert_eq!(
        id, "alpha",
        "only the missing supervised component is launched"
    );
    // gamma is on-demand only, so it is never launched by the supervisor.
    expect_no_launch(&rx, Duration::from_millis(300))?;
    let snap = health(&sock)?;
    assert_eq!(supervised_status(&snap, "beta").as_deref(), Some("running"));
    assert_eq!(supervised_status(&snap, "gamma"), None);

    second.stop();
    Ok(())
}

#[test]
fn supervision_is_off_unless_configured() -> TestResult {
    let tmp = TempDir::new("off")?;
    write_manifest(&tmp.0, "alpha", &keep_alive("alpha"))?;
    let (launcher, rx) = mock_launcher();
    let (mut server, sock) = start_hub(&tmp.0, launcher, None)?;
    drop(register(&sock, "alpha")?);
    expect_no_launch(&rx, Duration::from_millis(400))?;
    let snap = health(&sock)?;
    assert_eq!(snap.get("supervised"), Some(&json!([])));
    server.stop();
    Ok(())
}
