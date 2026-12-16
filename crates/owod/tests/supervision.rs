//! Integration tests for `owod` component supervision (#306).
//!
//! Uses `MockLauncher` and isolated temporary directories; never invokes
//! `SystemComponentLauncher` or touches `~/Library/LaunchAgents`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    AbilityManifest, ClientIdentity, CtlClient, HelloParams, HubDrainingReason, PeerAuthPolicy,
    PeerRole, RegisterParams, FEATURE_RPC_CANCEL, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION,
    PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owod::hub::{
    ComponentLauncher, HubConfig, HubHealthSnapshot, HubServer, LaunchFailure, LaunchOutcome,
    MicrokernelHub,
};
use owod::registry::ComponentLaunchSpec;
use owod::supervisor::{SupervisedStatus, SupervisorConfig};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type StartCallback = dyn Fn(&str, &ComponentLaunchSpec, Option<&Path>) -> Result<LaunchOutcome, LaunchFailure>
    + Send
    + Sync;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/owosup-{}-{tag}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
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

fn to_map(val: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match val {
        Value::Object(map) => Ok(map),
        _ => Err("expected JSON object".into()),
    }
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

fn connect_client(
    sock: &Path,
    role: PeerRole,
    instance_id: &str,
    service_id: Option<&str>,
) -> Result<CtlClient<std::os::unix::net::UnixStream>, Box<dyn std::error::Error>> {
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
            instance_id: instance_id.to_owned(),
        },
        capabilities: vec!["service.call".into()],
        features: vec![FEATURE_RPC_CANCEL.into()],
        required_features: Vec::new(),
    })?;
    Ok(client)
}

fn register_service(
    client: &mut CtlClient<std::os::unix::net::UnixStream>,
    service_id: &str,
) -> TestResult {
    let reg = RegisterParams {
        service_id: service_id.to_owned(),
        version: "2.0.0".to_owned(),
        pid: std::process::id().max(1),
        host_id: None,
        capabilities: vec!["service.call".into()],
        abilities: AbilityManifest::default(),
        extra: Map::new(),
    };
    let _ = client.call("service.register", to_map(serde_json::to_value(reg)?)?)?;
    Ok(())
}

fn fetch_health(
    client: &mut CtlClient<std::os::unix::net::UnixStream>,
) -> Result<HubHealthSnapshot, Box<dyn std::error::Error>> {
    let map = client.call("service.health", Map::new())?;
    Ok(serde_json::from_value(Value::Object(map))?)
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    pred()
}

struct MockLauncher {
    start_calls: Arc<AtomicUsize>,
    stop_calls: Arc<AtomicUsize>,
    launch_times: Arc<Mutex<Vec<(String, Instant)>>>,
    on_start: Arc<StartCallback>,
}

impl MockLauncher {
    fn new<F>(on_start: F) -> Self
    where
        F: Fn(&str, &ComponentLaunchSpec, Option<&Path>) -> Result<LaunchOutcome, LaunchFailure>
            + Send
            + Sync
            + 'static,
    {
        Self {
            start_calls: Arc::new(AtomicUsize::new(0)),
            stop_calls: Arc::new(AtomicUsize::new(0)),
            launch_times: Arc::new(Mutex::new(Vec::new())),
            on_start: Arc::new(on_start),
        }
    }
}

impl ComponentLauncher for MockLauncher {
    fn start_component(
        &self,
        service_id: &str,
        spec: &ComponentLaunchSpec,
        socket_path: Option<&Path>,
    ) -> Result<LaunchOutcome, LaunchFailure> {
        self.start_calls.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut list) = self.launch_times.lock() {
            list.push((service_id.to_owned(), Instant::now()));
        }
        (self.on_start)(service_id, spec, socket_path)
    }

    fn stop_component(
        &self,
        service_id: &str,
        _spec: Option<&ComponentLaunchSpec>,
        _running_pid: Option<i32>,
    ) -> Result<String, LaunchFailure> {
        self.stop_calls.fetch_add(1, Ordering::SeqCst);
        Ok(format!("mock stopped {service_id}"))
    }
}

fn write_manifest(
    components_dir: &Path,
    service_id: &str,
    keep_alive: bool,
    run_at_load: bool,
) -> TestResult {
    write_json_0600(
        &components_dir.join(format!("{service_id}.json")),
        &json!({
            "schema_version": 2,
            "service_id": service_id,
            "display_name": format!("Test {service_id}"),
            "version": "2.0.0",
            "launch": {
                "bin_rel": format!("libexec/owo-{service_id}"),
                "keep_alive": keep_alive,
                "run_at_load": run_at_load,
                "on_demand": !keep_alive && !run_at_load
            }
        }),
    )
}

#[test]
fn boot_launches_missing_supervised_skips_present_and_on_demand() -> TestResult {
    let tmp = TempDir::new("boot")?;
    let comps = tmp.path().join("components");
    write_manifest(&comps, "missing-ka", true, false)?;
    write_manifest(&comps, "present-ral", false, true)?;
    write_manifest(&comps, "on-demand", false, false)?;

    let sock = tmp.path().join("owod.sock");
    let sock_for_cb = sock.clone();
    let spawned_handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let handles_for_cb = Arc::clone(&spawned_handles);
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let stop_rx = Arc::new(Mutex::new(stop_rx));

    let launcher = Arc::new(MockLauncher::new(move |service_id, _spec, _sock| {
        let sid = service_id.to_owned();
        let sock_clone = sock_for_cb.clone();
        let rx_clone = Arc::clone(&stop_rx);
        let h = thread::spawn(move || {
            if let Ok(mut c) = connect_client(&sock_clone, PeerRole::Product, "mock-boot", Some(&sid))
            {
                let _ = register_service(&mut c, &sid);
                if let Ok(guard) = rx_clone.lock() {
                    let _ = guard.recv_timeout(Duration::from_secs(5));
                }
            }
        });
        if let Ok(mut list) = handles_for_cb.lock() {
            list.push(h);
        }
        Ok(LaunchOutcome {
            method: "mock".into(),
            pid: Some(std::process::id()),
            detail: None,
        })
    }));

    let mut cfg = HubConfig::in_dir(tmp.path()).with_supervisor(SupervisorConfig {
        boot_grace_ms: 150,
        base_backoff_ms: 40,
        max_backoff_ms: 200,
        crash_loop_threshold: 5,
        crash_loop_window_ms: 60_000,
    });
    cfg.boot_reconcile_window_ms = 0;

    let hub = MicrokernelHub::open(cfg)?.with_launcher(Arc::clone(&launcher) as Arc<dyn ComponentLauncher>);
    let mut server = HubServer::bind(&sock, hub)?;

    // Register `present-ral` BEFORE boot grace expires so it must not be launched.
    let mut present_client = connect_client(&sock, PeerRole::Product, "present-1", Some("present-ral"))?;
    register_service(&mut present_client, "present-ral")?;

    let mut cli = connect_client(&sock, PeerRole::Client, "cli-boot", None)?;
    assert!(
        wait_until(Duration::from_secs(2), || {
            fetch_health(&mut cli).is_ok_and(|h| {
                h.supervised
                    .iter()
                    .any(|s| s.service_id == "missing-ka" && s.status == SupervisedStatus::Online)
            })
        }),
        "missing-ka should be launched and come online after boot grace"
    );

    // Give extra time to ensure present-ral and on-demand are never launched.
    thread::sleep(Duration::from_millis(200));
    let launched: Vec<String> = launcher
        .launch_times
        .lock()
        .map(|g| g.iter().map(|(id, _)| id.clone()).collect())
        .unwrap_or_default();
    assert_eq!(launched, vec!["missing-ka".to_owned()]);

    let health = fetch_health(&mut cli)?;
    let ids: Vec<(&str, SupervisedStatus)> = health
        .supervised
        .iter()
        .map(|s| (s.service_id.as_str(), s.status))
        .collect();
    assert_eq!(
        ids,
        vec![
            ("missing-ka", SupervisedStatus::Online),
            ("present-ral", SupervisedStatus::Online),
        ]
    );

    let _ = stop_tx.send(());
    drop(present_client);
    drop(cli);
    server.stop();
    if let Ok(mut list) = spawned_handles.lock() {
        for h in list.drain(..) {
            let _ = h.join();
        }
    }
    Ok(())
}

#[test]
fn crash_relaunches_with_backoff_degrades_after_threshold_and_logs_warn() -> TestResult {
    let tmp = TempDir::new("crashloop")?;
    let comps = tmp.path().join("components");
    write_manifest(&comps, "flaky", true, false)?;

    let sock = tmp.path().join("owod.sock");
    let sock_for_cb = sock.clone();
    let crash_mode = Arc::new(AtomicUsize::new(1));
    let crash_mode_cb = Arc::clone(&crash_mode);
    let spawned_handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let handles_for_cb = Arc::clone(&spawned_handles);
    let (hold_tx, hold_rx) = mpsc::channel::<()>();
    let hold_rx = Arc::new(Mutex::new(hold_rx));

    let launcher = Arc::new(MockLauncher::new(move |service_id, _spec, _sock| {
        let sid = service_id.to_owned();
        let sock_clone = sock_for_cb.clone();
        let should_crash = crash_mode_cb.load(Ordering::SeqCst) == 1;
        let rx_clone = Arc::clone(&hold_rx);
        let h = thread::spawn(move || {
            if let Ok(mut c) = connect_client(&sock_clone, PeerRole::Product, "mock-flaky", Some(&sid))
            {
                let _ = register_service(&mut c, &sid);
                if should_crash {
                    // Immediate disconnect simulates a crashing component.
                    thread::sleep(Duration::from_millis(10));
                    drop(c);
                } else if let Ok(guard) = rx_clone.lock() {
                    let _ = guard.recv_timeout(Duration::from_secs(5));
                }
            }
        });
        if let Ok(mut list) = handles_for_cb.lock() {
            list.push(h);
        }
        Ok(LaunchOutcome {
            method: "mock".into(),
            pid: Some(std::process::id()),
            detail: None,
        })
    }));

    let mut cfg = HubConfig::in_dir(tmp.path()).with_supervisor(SupervisorConfig {
        boot_grace_ms: 40,
        base_backoff_ms: 25,
        max_backoff_ms: 200,
        crash_loop_threshold: 5,
        crash_loop_window_ms: 60_000,
    });
    cfg.boot_reconcile_window_ms = 0;

    let hub = MicrokernelHub::open(cfg)?.with_launcher(Arc::clone(&launcher) as Arc<dyn ComponentLauncher>);
    let mut server = HubServer::bind(&sock, hub)?;
    let mut cli = connect_client(&sock, PeerRole::Client, "cli-crash", None)?;

    // Wait for 5 launches + crash-loop degradation.
    assert!(
        wait_until(Duration::from_secs(5), || {
            fetch_health(&mut cli).is_ok_and(|h| {
                h.supervised.iter().any(|s| {
                    s.service_id == "flaky"
                        && s.status == SupervisedStatus::Degraded
                        && s.recent_launches == 5
                })
            })
        }),
        "flaky component must degrade after 5 crashes"
    );

    // Ensure no 6th launch happens after Degraded.
    thread::sleep(Duration::from_millis(300));
    assert_eq!(launcher.start_calls.load(Ordering::SeqCst), 5);

    // Verify backoff actually grew between early and late relaunches.
    let times: Vec<Instant> = launcher
        .launch_times
        .lock()
        .map(|g| g.iter().map(|(_, t)| *t).collect())
        .unwrap_or_default();
    assert_eq!(times.len(), 5);
    let first_gap = times[1].saturating_duration_since(times[0]);
    let last_gap = times[4].saturating_duration_since(times[3]);
    assert!(
        last_gap > first_gap,
        "expected backoff growth: first_gap={first_gap:?}, last_gap={last_gap:?}"
    );

    // Verify a Warn log record (`component.degraded`) was emitted to owo-log.db.
    let log_res = cli.call(
        "log.query",
        to_map(json!({
            "service": "owod",
            "level": "warn",
            "limit": 20
        }))?,
    )?;
    let records = log_res
        .get("records")
        .and_then(Value::as_array)
        .ok_or("missing records array in log.query")?;
    assert!(
        records.iter().any(|r| {
            r.get("message").and_then(Value::as_str) == Some("component.degraded")
                && r.get("payload")
                    .and_then(|p| p.get("service_id"))
                    .and_then(Value::as_str)
                    == Some("flaky")
        }),
        "expected component.degraded Warn log record, got: {records:?}"
    );

    // Manual `service.start` (as used by `owo doctor --fix`) clears degraded and restarts cleanly.
    crash_mode.store(0, Ordering::SeqCst);
    let start_res = cli.call("service.start", to_map(json!({ "service_id": "flaky" }))?)?;
    assert_eq!(start_res.get("started").and_then(Value::as_bool), Some(true));
    let health_after = fetch_health(&mut cli)?;
    assert!(health_after.supervised.iter().any(|s| {
        s.service_id == "flaky" && s.status == SupervisedStatus::Online && s.recent_launches == 0
    }));

    // Verify recovery is not one-shot: a subsequent crash relaunches instead of immediately degrading.
    let launches_before_retest = launcher.start_calls.load(Ordering::SeqCst);
    let _ = hold_tx.send(());
    assert!(
        wait_until(Duration::from_secs(2), || {
            launcher.start_calls.load(Ordering::SeqCst) > launches_before_retest
        }),
        "post-recovery crash must trigger a fresh relaunch"
    );

    let _ = hold_tx.send(());
    drop(cli);
    server.stop();
    if let Ok(mut list) = spawned_handles.lock() {
        for h in list.drain(..) {
            let _ = h.join();
        }
    }
    Ok(())
}

#[test]
fn clean_service_stop_suppresses_relaunch() -> TestResult {
    let tmp = TempDir::new("stop")?;
    let comps = tmp.path().join("components");
    write_manifest(&comps, "steady", true, false)?;

    let sock = tmp.path().join("owod.sock");
    let launcher = Arc::new(MockLauncher::new(|_id, _spec, _sock| {
        Ok(LaunchOutcome {
            method: "mock".into(),
            pid: Some(std::process::id()),
            detail: None,
        })
    }));

    let mut cfg = HubConfig::in_dir(tmp.path()).with_supervisor(SupervisorConfig {
        // Use a generous boot grace so initial connect+register never races the supervisor
        // under heavy CI load; post-stop suppression is still verified against `base_backoff_ms`.
        boot_grace_ms: 5_000,
        base_backoff_ms: 30,
        max_backoff_ms: 100,
        crash_loop_threshold: 5,
        crash_loop_window_ms: 60_000,
    });
    cfg.boot_reconcile_window_ms = 0;

    let hub = MicrokernelHub::open(cfg)?.with_launcher(Arc::clone(&launcher) as Arc<dyn ComponentLauncher>);
    let mut server = HubServer::bind(&sock, hub)?;

    let mut svc = connect_client(&sock, PeerRole::Product, "steady-1", Some("steady"))?;
    register_service(&mut svc, "steady")?;

    // A non-owning peer claiming `hello.client.service_id = Some("steady")` without registering
    // MUST NOT be treated as a clean self-stop (stop_component must still run).
    let mut impostor = connect_client(&sock, PeerRole::Product, "steady-impostor", Some("steady"))?;
    let stop_res = impostor.call("service.stop", to_map(json!({ "service_id": "steady" }))?)?;
    assert_eq!(stop_res.get("stopped").and_then(Value::as_bool), Some(true));
    assert_eq!(
        launcher.stop_calls.load(Ordering::SeqCst),
        1,
        "non-owning peer claiming hello.client.service_id must not bypass stop_component"
    );
    drop(impostor);
    let mut cli = connect_client(&sock, PeerRole::Client, "cli-stop", None)?;
    // Now drop the component connection (simulating exit after lifecycle.quit).
    drop(svc);

    // Wait well past backoff/grace — must never relaunch.
    thread::sleep(Duration::from_millis(250));
    assert_eq!(launcher.start_calls.load(Ordering::SeqCst), 0);

    let health = fetch_health(&mut cli)?;
    assert!(health.supervised.iter().any(|s| {
        s.service_id == "steady" && s.status == SupervisedStatus::Stopped
    }));

    drop(cli);
    server.stop();
    Ok(())
}

#[test]
fn concurrent_service_start_coalesces_with_supervisor_launch() -> TestResult {
    let tmp = TempDir::new("coalesce")?;
    let comps = tmp.path().join("components");
    write_manifest(&comps, "slowboot", true, false)?;

    let sock = tmp.path().join("owod.sock");
    let sock_for_cb = sock.clone();
    let (launch_started_tx, launch_started_rx) = mpsc::channel::<()>();
    let (allow_reg_tx, allow_reg_rx) = mpsc::channel::<()>();
    let allow_reg_rx = Arc::new(Mutex::new(allow_reg_rx));
    let launch_started_tx = Arc::new(Mutex::new(Some(launch_started_tx)));
    let spawned_handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let handles_for_cb = Arc::clone(&spawned_handles);
    let (hold_tx, hold_rx) = mpsc::channel::<()>();
    let hold_rx = Arc::new(Mutex::new(hold_rx));

    let launcher = Arc::new(MockLauncher::new(move |service_id, _spec, _sock| {
        if let Ok(mut tx_opt) = launch_started_tx.lock() {
            if let Some(tx) = tx_opt.take() {
                let _ = tx.send(());
            }
        }
        let sid = service_id.to_owned();
        let sock_clone = sock_for_cb.clone();
        let reg_rx = Arc::clone(&allow_reg_rx);
        let hold_rx_c = Arc::clone(&hold_rx);
        let h = thread::spawn(move || {
            if let Ok(guard) = reg_rx.lock() {
                let _ = guard.recv_timeout(Duration::from_secs(5));
            }
            if let Ok(mut c) = connect_client(&sock_clone, PeerRole::Product, "slow-1", Some(&sid)) {
                let _ = register_service(&mut c, &sid);
                if let Ok(guard) = hold_rx_c.lock() {
                    let _ = guard.recv_timeout(Duration::from_secs(5));
                }
            }
        });
        if let Ok(mut list) = handles_for_cb.lock() {
            list.push(h);
        }
        Ok(LaunchOutcome {
            method: "mock".into(),
            pid: Some(std::process::id()),
            detail: None,
        })
    }));

    let mut cfg = HubConfig::in_dir(tmp.path()).with_supervisor(SupervisorConfig {
        boot_grace_ms: 50,
        base_backoff_ms: 50,
        max_backoff_ms: 200,
        crash_loop_threshold: 5,
        crash_loop_window_ms: 60_000,
    });
    cfg.boot_reconcile_window_ms = 0;

    let hub = MicrokernelHub::open(cfg)?.with_launcher(Arc::clone(&launcher) as Arc<dyn ComponentLauncher>);
    let mut server = HubServer::bind(&sock, hub)?;

    // Wait until the supervisor has initiated the cold-start launch (still awaiting register).
    launch_started_rx.recv_timeout(Duration::from_secs(2))?;

    // Concurrently send `service.start` while the supervisor launch is in flight.
    let sock_for_start = sock.clone();
    let start_thread = thread::spawn(move || -> Result<bool, String> {
        let mut cli = connect_client(&sock_for_start, PeerRole::Client, "cli-coalesce", None)
            .map_err(|e| e.to_string())?;
        let res = cli
            .call(
                "service.start",
                to_map(json!({ "service_id": "slowboot" })).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        Ok(res.get("started").and_then(Value::as_bool) == Some(true))
    });

    // Give `service.start` time to arrive and coalesce, then let the component register.
    thread::sleep(Duration::from_millis(60));
    let _ = allow_reg_tx.send(());

    let started = start_thread.join().map_err(|_| "start thread panicked")??;
    assert!(started);
    // Exactly ONE launch happened — no double launch!
    assert_eq!(launcher.start_calls.load(Ordering::SeqCst), 1);

    let _ = hold_tx.send(());
    server.stop();
    if let Ok(mut list) = spawned_handles.lock() {
        for h in list.drain(..) {
            let _ = h.join();
        }
    }
    Ok(())
}

#[test]
fn draining_hub_never_launches_supervised_components() -> TestResult {
    let tmp = TempDir::new("drain")?;
    let comps = tmp.path().join("components");
    write_manifest(&comps, "draining-svc", true, false)?;

    let sock = tmp.path().join("owod.sock");
    let launcher = Arc::new(MockLauncher::new(|_id, _spec, _sock| {
        Ok(LaunchOutcome {
            method: "mock".into(),
            pid: Some(std::process::id()),
            detail: None,
        })
    }));

    let mut cfg = HubConfig::in_dir(tmp.path()).with_supervisor(SupervisorConfig {
        boot_grace_ms: 80,
        base_backoff_ms: 20,
        max_backoff_ms: 100,
        crash_loop_threshold: 5,
        crash_loop_window_ms: 60_000,
    });
    cfg.boot_reconcile_window_ms = 0;

    let hub = MicrokernelHub::open(cfg)?.with_launcher(Arc::clone(&launcher) as Arc<dyn ComponentLauncher>);
    let mut server = HubServer::bind(&sock, hub)?;
    let _ = server.drain_and_stop(
        "2.0.0".to_owned(),
        HubDrainingReason::Shutdown,
        1_000,
        200,
    )?;
    thread::sleep(Duration::from_millis(120));
    assert_eq!(launcher.start_calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn owod_restart_relaunches_enabled_missing_components() -> TestResult {
    let tmp = TempDir::new("restart")?;
    let comps = tmp.path().join("components");
    write_manifest(&comps, "survivor", true, false)?;

    let sock = tmp.path().join("owod.sock");

    // 1. First owod instance starts with `survivor` already connected (0 launches).
    let launcher1 = Arc::new(MockLauncher::new(|_id, _spec, _sock| {
        Ok(LaunchOutcome {
            method: "mock".into(),
            pid: Some(std::process::id()),
            detail: None,
        })
    }));
    let mut cfg1 = HubConfig::in_dir(tmp.path()).with_supervisor(SupervisorConfig {
        boot_grace_ms: 80,
        base_backoff_ms: 20,
        max_backoff_ms: 100,
        crash_loop_threshold: 5,
        crash_loop_window_ms: 60_000,
    });
    cfg1.boot_reconcile_window_ms = 0;
    let hub1 = MicrokernelHub::open(cfg1)?.with_launcher(Arc::clone(&launcher1) as Arc<dyn ComponentLauncher>);
    let mut server1 = HubServer::bind(&sock, hub1)?;

    let mut svc1 = connect_client(&sock, PeerRole::Product, "surv-1", Some("survivor"))?;
    register_service(&mut svc1, "survivor")?;
    thread::sleep(Duration::from_millis(120));
    assert_eq!(launcher1.start_calls.load(Ordering::SeqCst), 0);

    // 2. Stop owod and drop the component (simulating an owod restart with missing components).
    drop(svc1);
    server1.stop();

    // 3. Second owod instance starts on the same data_dir; survivor is missing and must be relaunched.
    let sock_for_cb = sock.clone();
    let (hold_tx, hold_rx) = mpsc::channel::<()>();
    let hold_rx = Arc::new(Mutex::new(hold_rx));
    let handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let handles_cb = Arc::clone(&handles);
    let launcher2 = Arc::new(MockLauncher::new(move |service_id, _spec, _sock| {
        let sid = service_id.to_owned();
        let sock_c = sock_for_cb.clone();
        let rx_c = Arc::clone(&hold_rx);
        let h = thread::spawn(move || {
            if let Ok(mut c) = connect_client(&sock_c, PeerRole::Product, "surv-2", Some(&sid)) {
                let _ = register_service(&mut c, &sid);
                if let Ok(g) = rx_c.lock() {
                    let _ = g.recv_timeout(Duration::from_secs(5));
                }
            }
        });
        if let Ok(mut list) = handles_cb.lock() {
            list.push(h);
        }
        Ok(LaunchOutcome {
            method: "mock".into(),
            pid: Some(std::process::id()),
            detail: None,
        })
    }));

    let mut cfg2 = HubConfig::in_dir(tmp.path()).with_supervisor(SupervisorConfig {
        boot_grace_ms: 80,
        base_backoff_ms: 20,
        max_backoff_ms: 100,
        crash_loop_threshold: 5,
        crash_loop_window_ms: 60_000,
    });
    cfg2.boot_reconcile_window_ms = 0;
    let hub2 = MicrokernelHub::open(cfg2)?.with_launcher(Arc::clone(&launcher2) as Arc<dyn ComponentLauncher>);
    let mut server2 = HubServer::bind(&sock, hub2)?;
    let mut cli2 = connect_client(&sock, PeerRole::Client, "cli-restart", None)?;

    assert!(
        wait_until(Duration::from_secs(2), || {
            fetch_health(&mut cli2).is_ok_and(|h| {
                h.supervised
                    .iter()
                    .any(|s| s.service_id == "survivor" && s.status == SupervisedStatus::Online)
            })
        }),
        "restarted owod must relaunch enabled-but-missing survivor component"
    );
    assert_eq!(launcher2.start_calls.load(Ordering::SeqCst), 1);

    let _ = hold_tx.send(());
    drop(cli2);
    server2.stop();
    if let Ok(mut list) = handles.lock() {
        for h in list.drain(..) {
            let _ = h.join();
        }
    }
    Ok(())
}

/// `#305` item 4: `keep_alive: {"SuccessfulExit": false}` is accepted by `owod` manifest discovery,
/// supervises `on_demand: false` daemons, and does NOT boot-launch `on_demand: true` daemons.
#[test]
fn keep_alive_successful_exit_false_semantics_for_supervised_and_on_demand() -> TestResult {
    let tmp = TempDir::new("sup-keepalive-dict")?;
    let comps = tmp.path().join("components");
    fs::create_dir_all(&comps)?;
    fs::set_permissions(&comps, fs::Permissions::from_mode(0o700))?;

    for (service_id, on_demand) in [("always-svc", false), ("ondemand-svc", true)] {
        let p = comps.join(format!("{service_id}.json"));
        let val = json!({
            "schema_version": 2,
            "service_id": service_id,
            "display_name": format!("Test {service_id}"),
            "version": "2.0.0",
            "launch": {
                "label": format!("dev.owo.{service_id}"),
                "bin_rel": format!("libexec/owo-{service_id}"),
                "on_demand": on_demand,
                "keep_alive": { "SuccessfulExit": false },
                "run_at_load": !on_demand
            }
        });
        fs::write(&p, serde_json::to_vec_pretty(&val)?)?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600))?;
    }

    let sock = tmp.path().join("owod.sock");
    let sock_cb = sock.clone();
    let (hold_tx, hold_rx) = mpsc::channel::<()>();
    let hold_rx = Arc::new(Mutex::new(hold_rx));
    let handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let handles_cb = Arc::clone(&handles);

    let launcher = Arc::new(MockLauncher::new(move |service_id, _spec, _sock| {
        let sid = service_id.to_owned();
        let sock_c = sock_cb.clone();
        let rx_c = Arc::clone(&hold_rx);
        let h = thread::spawn(move || {
            if let Ok(mut c) = connect_client(&sock_c, PeerRole::Product, "ka-svc", Some(&sid)) {
                let _ = register_service(&mut c, &sid);
                if let Ok(g) = rx_c.lock() {
                    let _ = g.recv_timeout(Duration::from_secs(5));
                }
            }
        });
        if let Ok(mut list) = handles_cb.lock() {
            list.push(h);
        }
        Ok(LaunchOutcome {
            method: "mock".into(),
            pid: Some(std::process::id()),
            detail: None,
        })
    }));

    let mut cfg = HubConfig::in_dir(tmp.path()).with_supervisor(SupervisorConfig {
        boot_grace_ms: 60,
        base_backoff_ms: 20,
        max_backoff_ms: 100,
        crash_loop_threshold: 5,
        crash_loop_window_ms: 60_000,
    });
    cfg.boot_reconcile_window_ms = 0;

    let hub = MicrokernelHub::open(cfg)?
        .with_launcher(Arc::clone(&launcher) as Arc<dyn ComponentLauncher>);
    let mut server = HubServer::bind(&sock, hub)?;
    let mut cli = connect_client(&sock, PeerRole::Client, "cli-ka", None)?;

    assert!(
        wait_until(Duration::from_secs(2), || {
            fetch_health(&mut cli).is_ok_and(|h| {
                h.supervised
                    .iter()
                    .any(|s| s.service_id == "always-svc" && s.status == SupervisedStatus::Online)
            })
        }),
        "on_demand=false component with keep_alive={{SuccessfulExit:false}} must be supervised"
    );

    let started: Vec<String> = launcher
        .launch_times
        .lock()
        .map(|g| g.iter().map(|(id, _)| id.clone()).collect())
        .unwrap_or_default();
    assert_eq!(started, vec!["always-svc".to_owned()]);

    let _ = hold_tx.send(());
    drop(cli);
    server.stop();
    if let Ok(mut list) = handles.lock() {
        for h in list.drain(..) {
            let _ = h.join();
        }
    }
    Ok(())
}

/// `#343` item 1: Killing a running on-demand component (`buddyd`-like, `keep_alive:
/// {"SuccessfulExit": false}, on_demand: true`) triggers backoff relaunches up to `Degraded`,
/// while a never-started on-demand sibling stays lazy (0 launches, absent from `health.supervised`).
#[test]
fn running_on_demand_component_relaunches_with_backoff_while_unstarted_stays_lazy() -> TestResult {
    let tmp = TempDir::new("ondemand-crash")?;
    let comps = tmp.path().join("components");
    for service_id in ["buddyd-like", "never-started"] {
        write_json_0600(
            &comps.join(format!("{service_id}.json")),
            &json!({
                "schema_version": 2,
                "service_id": service_id,
                "display_name": format!("Test {service_id}"),
                "version": "2.0.0",
                "launch": {
                    "bin_rel": format!("libexec/owo-{service_id}"),
                    "keep_alive": { "SuccessfulExit": false },
                    "on_demand": true
                }
            }),
        )?;
    }

    let sock = tmp.path().join("owod.sock");
    let sock_cb = sock.clone();
    let handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
    let handles_cb = Arc::clone(&handles);

    let launcher = Arc::new(MockLauncher::new(move |service_id, _spec, _sock| {
        let sid = service_id.to_owned();
        let sock_c = sock_cb.clone();
        let h = thread::spawn(move || {
            if let Ok(mut c) = connect_client(&sock_c, PeerRole::Product, "od-relaunch", Some(&sid))
            {
                let _ = register_service(&mut c, &sid);
                thread::sleep(Duration::from_millis(10));
                drop(c);
            }
        });
        if let Ok(mut list) = handles_cb.lock() {
            list.push(h);
        }
        Ok(LaunchOutcome {
            method: "mock".into(),
            pid: Some(std::process::id()),
            detail: None,
        })
    }));

    let mut cfg = HubConfig::in_dir(tmp.path()).with_supervisor(SupervisorConfig {
        boot_grace_ms: 40,
        base_backoff_ms: 25,
        max_backoff_ms: 200,
        crash_loop_threshold: 4,
        crash_loop_window_ms: 60_000,
    });
    cfg.boot_reconcile_window_ms = 0;

    let hub = MicrokernelHub::open(cfg)?
        .with_launcher(Arc::clone(&launcher) as Arc<dyn ComponentLauncher>);
    let mut server = HubServer::bind(&sock, hub)?;
    let mut cli = connect_client(&sock, PeerRole::Client, "cli-od", None)?;

    // Neither on-demand component is eagerly launched at boot.
    thread::sleep(Duration::from_millis(120));
    assert_eq!(launcher.start_calls.load(Ordering::SeqCst), 0);
    assert!(fetch_health(&mut cli)?.supervised.is_empty());

    // Start `buddyd-like`, register it online, then kill/drop it without `service.stop`.
    let mut initial = connect_client(&sock, PeerRole::Product, "od-init", Some("buddyd-like"))?;
    register_service(&mut initial, "buddyd-like")?;
    assert!(fetch_health(&mut cli)?.supervised.iter().any(|s| {
        s.service_id == "buddyd-like" && s.status == SupervisedStatus::Online
    }));
    drop(initial);

    // Wait for backoff relaunches until crash-loop degradation (4 relaunches).
    assert!(
        wait_until(Duration::from_secs(5), || {
            fetch_health(&mut cli).is_ok_and(|h| {
                h.supervised.iter().any(|s| {
                    s.service_id == "buddyd-like"
                        && s.status == SupervisedStatus::Degraded
                        && s.recent_launches == 4
                })
            })
        }),
        "running on-demand component must relaunch with backoff and degrade at threshold"
    );

    // Verify exponential backoff grew between early and late relaunches, and `never-started`
    // remained completely lazy.
    let launches: Vec<(String, Instant)> = launcher
        .launch_times
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    assert_eq!(launches.len(), 4);
    assert!(launches.iter().all(|(id, _)| id == "buddyd-like"));
    let first_gap = launches[1].1.saturating_duration_since(launches[0].1);
    let last_gap = launches[3].1.saturating_duration_since(launches[2].1);
    assert!(
        last_gap > first_gap,
        "expected growing backoff for on-demand relaunches: first={first_gap:?}, last={last_gap:?}"
    );
    let health = fetch_health(&mut cli)?;
    assert!(
        health
            .supervised
            .iter()
            .all(|s| s.service_id != "never-started"),
        "never-started on-demand component must stay absent from supervised health"
    );

    drop(cli);
    server.stop();
    if let Ok(mut list) = handles.lock() {
        for h in list.drain(..) {
            let _ = h.join();
        }
    }
    Ok(())
}

/// `#343` item 3: A `--data-dir` hub spawned without an injected launcher disables default
/// supervision (never invokes `launchctl`), and `OWO_LAUNCHCTL=forbid` blocks
/// `SystemComponentLauncher` fail-closed on explicit `service.start`/`service.stop`.
#[test]
fn sandbox_data_dir_hub_disables_supervision_and_forbids_launchctl() -> TestResult {
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let tmp = TempDir::new("sandbox-datadir")?;
    let comps = tmp.path().join("components");
    write_json_0600(
        &comps.join("sandbox-svc.json"),
        &json!({
            "schema_version": 2,
            "service_id": "sandbox-svc",
            "display_name": "Sandbox Test Service",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.sandbox-never-kickstart",
                "keep_alive": { "SuccessfulExit": false },
                "run_at_load": true,
                "on_demand": false
            }
        }),
    )?;
    write_json_0600(
        &comps.join("sandbox-app.json"),
        &json!({
            "schema_version": 2,
            "service_id": "sandbox-app",
            "display_name": "Sandbox Test App Bundle",
            "version": "2.0.0",
            "launch": {
                "bundle_name": "OwO Buddy.app",
                "on_demand": true
            }
        }),
    )?;

    let sock = tmp.path().join("owod.sock");
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_owod"))
        .args(["serve", "--data-dir"])
        .arg(tmp.path())
        .arg("--socket")
        .arg(&sock)
        .env("OWO_LAUNCHCTL", "forbid")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let _guard = ChildGuard(child);

    assert!(
        wait_until(Duration::from_secs(5), || sock.exists()),
        "sandbox owod binary did not bind {}",
        sock.display()
    );

    let mut cli = connect_client(&sock, PeerRole::Client, "cli-sandbox", None)?;

    // 1. Default supervision MUST be disabled on `--data-dir` hubs.
    let health = fetch_health(&mut cli)?;
    assert!(
        health.supervised.is_empty(),
        "expected no default supervision on --data-dir hub, got {:?}",
        health.supervised
    );

    // Wait until the real `owod` binary exits its 1.5s boot-reconcile window so `service.start`
    // reaches `SystemComponentLauncher` instead of being deferred by boot-reconcile.
    assert!(
        wait_until(Duration::from_secs(5), || {
            fetch_health(&mut cli).is_ok_and(|h| !h.boot_reconciling)
        }),
        "sandbox owod binary did not exit boot-reconcile window"
    );
    assert!(
        fetch_health(&mut cli)?.supervised.is_empty(),
        "supervision must remain disabled after boot-reconcile on --data-dir hub"
    );

    // 2. Explicit `service.start` and `service.stop` hitting `SystemComponentLauncher` with a
    // launchd label MUST fail closed under `OWO_LAUNCHCTL=forbid` without calling `/bin/launchctl`.
    let start_err = cli
        .call("service.start", to_map(json!({ "service_id": "sandbox-svc" }))?)
        .err()
        .ok_or("expected service.start to fail closed under OWO_LAUNCHCTL=forbid")?;
    assert!(
        start_err.to_string().contains("OWO_LAUNCHCTL=forbid"),
        "expected OWO_LAUNCHCTL=forbid in start error, got: {start_err}"
    );

    let stop_err = cli
        .call("service.stop", to_map(json!({ "service_id": "sandbox-svc" }))?)
        .err()
        .ok_or("expected service.stop to fail closed under OWO_LAUNCHCTL=forbid")?;
    assert!(
        stop_err.to_string().contains("OWO_LAUNCHCTL=forbid"),
        "expected OWO_LAUNCHCTL=forbid in stop error, got: {stop_err}"
    );

    // 3. A `PeerRole::Client` passing `self_stop: true` on an offline launchd-labeled service
    // MUST NOT bypass `stop_component` / `OWO_LAUNCHCTL=forbid`.
    let spoof_err = cli
        .call(
            "service.stop",
            to_map(json!({ "service_id": "sandbox-svc", "self_stop": true }))?,
        )
        .err()
        .ok_or("expected client self_stop=true to fail closed under OWO_LAUNCHCTL=forbid")?;
    assert!(
        spoof_err.to_string().contains("OWO_LAUNCHCTL=forbid"),
        "expected OWO_LAUNCHCTL=forbid on client self_stop spoof, got: {spoof_err}"
    );

    // 4. `.app` bundle launches (`bundle_name` / LaunchServices `/usr/bin/open`) MUST ALSO fail
    // closed under `OWO_LAUNCHCTL=forbid` without spawning host `/Applications/*.app` (#376).
    let app_start_err = cli
        .call("service.start", to_map(json!({ "service_id": "sandbox-app" }))?)
        .err()
        .ok_or("expected .app service.start to fail closed under OWO_LAUNCHCTL=forbid")?;
    assert!(
        app_start_err.to_string().contains("OWO_LAUNCHCTL=forbid"),
        "expected OWO_LAUNCHCTL=forbid in .app start error, got: {app_start_err}"
    );

    Ok(())
}
