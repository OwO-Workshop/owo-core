//! Regression tests for issue #379 (`owod` resilience & provenance):
//! - `HungTimeout` eviction calls `disconnect_peer(target_token)` and closes the hung socket
//! - `service.start` during boot reconciliation returns retryable `boot_reconciling`
//! - `ServiceHealthRecord` & `HubHealthSnapshot` expose `version` and `build_commit`
//! - `OWO_APP_BUNDLE_DIRS` override honors `""` (none), colon-separated dirs, `..` rejection, and unset default

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    AbilityManifest, ClientIdentity, CommandSpec, CtlClient, CtlError, ErrorCode, HelloParams,
    MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
    PeerAuthPolicy, PeerRole, RegisterParams, Reversibility, RiskTier,
};
use owod::hub::{
    ComponentLauncher, HubConfig, HubHealthSnapshot, HubServer, LaunchFailure, LaunchOutcome,
    MicrokernelHub, SessionContext,
};
use owod::registry::{app_bundle_dirs_from, ComponentLaunchSpec, OwnerIdentity};
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/owo-d379-{}-{tag}-{n}", std::process::id()));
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

fn make_hello(role: PeerRole, name: &str, service_id: Option<&str>) -> HelloParams {
    HelloParams {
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
            instance_id: name.to_owned(),
        },
        capabilities: vec!["state.publish".into(), "commands".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    }
}

fn connect_client(
    sock: &Path,
    role: PeerRole,
    name: &str,
    service_id: Option<&str>,
) -> Result<CtlClient<UnixStream>, Box<dyn std::error::Error>> {
    let mut client =
        CtlClient::connect_with_policy(sock, Duration::from_secs(3), &PeerAuthPolicy::default())?;
    let _ = client.handshake(&make_hello(role, name, service_id))?;
    Ok(client)
}

fn register_service_with_commit(
    client: &mut CtlClient<UnixStream>,
    service_id: &str,
    version: &str,
    build_commit: Option<&str>,
) -> TestResult {
    let mut abilities = AbilityManifest::default();
    abilities.commands.push(CommandSpec {
        name: format!("{service_id}.ping"),
        description: "Test ping command".to_owned(),
        input_schema: Map::new(),
        output_schema: Map::new(),
        risk_tier: RiskTier::ReadOnly,
        requires_approval: false,
        async_job: false,
        idempotent: true,
        deprecated: false,
        since_version: None,
        reversibility: Some(Reversibility::Reversible),
        extra: Map::new(),
    });
    let mut params = RegisterParams {
        service_id: service_id.to_owned(),
        version: version.to_owned(),
        pid: std::process::id().max(1),
        host_id: None,
        capabilities: vec!["commands".into()],
        abilities,
        extra: Map::new(),
    };
    if let Some(commit) = build_commit {
        params = params.with_build_commit(commit);
    }
    let Value::Object(map) = serde_json::to_value(&params)? else {
        return Err("register params did not serialize to object".into());
    };
    let _ = client.call("service.register", map)?;
    Ok(())
}

struct NoopLauncher;

impl ComponentLauncher for NoopLauncher {
    fn start_component(
        &self,
        _service_id: &str,
        _spec: &ComponentLaunchSpec,
        _socket_path: Option<&Path>,
    ) -> Result<LaunchOutcome, LaunchFailure> {
        Ok(LaunchOutcome {
            pid: Some(std::process::id()),
            method: "mock".to_owned(),
            detail: None,
        })
    }

    fn stop_component(
        &self,
        _service_id: &str,
        _spec: Option<&ComponentLaunchSpec>,
        _running_pid: Option<i32>,
    ) -> Result<String, LaunchFailure> {
        Ok("stopped".to_owned())
    }
}

#[test]
fn hung_eviction_disconnects_peer_socket_and_fails_waiters() -> TestResult {
    let dir = TempDir::new("hung-evict")?;
    let sock = dir.path().join("owod.sock");

    let mut cfg = HubConfig::in_dir(dir.path());
    cfg.boot_reconcile_window_ms = 0;
    cfg.hung_eviction_ms = 250;
    let hub = MicrokernelHub::open(cfg)?;
    let mut server = HubServer::bind(&sock, hub)?;

    let mut hung_svc = connect_client(&sock, PeerRole::Product, "hung-svc", Some("hungsvc"))?;
    register_service_with_commit(&mut hung_svc, "hungsvc", "2.1.0", Some("cafe1234"))?;

    // Pre-connect both callers so caller2's `service.call` enters `pending` before `hung_eviction_ms`
    // fires, guaranteeing `fail_all_waiters(..., "evicted")` is exercised deterministically.
    let mut caller1 = connect_client(&sock, PeerRole::Client, "caller-1", None)?;
    let mut caller2 = connect_client(&sock, PeerRole::Client, "caller-2", None)?;

    // 1. First call times out (`150ms`), which arms on-demand `begin_health_probe` on `hungsvc`.
    let mut probe_params = Map::new();
    probe_params.insert("service_id".into(), json!("hungsvc"));
    probe_params.insert("action".into(), json!("ping"));
    probe_params.insert("arguments".into(), json!({}));
    probe_params.insert("timeout_ms".into(), json!(150));
    match caller1.call("service.call", probe_params) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Timeout),
        other => {
            return Err(format!("expected Timeout to arm hung health probe, got {other:?}").into());
        }
    }

    // 2. Second caller sends an in-flight call while the probe is pending; `hung_eviction_ms`
    // (`250ms`) fires well before its `2_000ms` timeout and fails it via `fail_all_waiters`.
    let caller_thread = thread::spawn(move || -> Result<(ErrorCode, String), String> {
        let mut params = Map::new();
        params.insert("service_id".into(), json!("hungsvc"));
        params.insert("action".into(), json!("ping"));
        params.insert("arguments".into(), json!({}));
        params.insert("timeout_ms".into(), json!(2_000));
        match caller2.call("service.call", params) {
            Err(CtlError::Remote(obj)) => Ok((obj.code, obj.message)),
            other => Err(format!(
                "expected Remote error on hung eviction, got {other:?}"
            )),
        }
    });

    // Wait for second caller's request to fail via eviction (`Unavailable` + `"evicted"`).
    let (caller_code, caller_msg) = caller_thread
        .join()
        .map_err(|_| "caller thread panicked")?
        .map_err(|e| format!("caller error: {e}"))?;
    assert_eq!(caller_code, ErrorCode::Unavailable);
    assert!(
        caller_msg.contains("evicted"),
        "expected evicted waiter message, got '{caller_msg}'"
    );

    // Crucial #379 invariant: `owod` MUST have disconnected the hung peer socket (not leaked it).
    // Drain any queued forwarded request frames and verify EOF / peer close arrives promptly.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_peer_closed = false;
    while Instant::now() < deadline {
        match hung_svc.recv_envelope() {
            Ok(_) => continue,
            Err(err) if err.is_peer_closed() => {
                saw_peer_closed = true;
                break;
            }
            Err(err) => {
                return Err(format!("expected clean peer close on hung eviction, got {err:?}").into());
            }
        }
    }
    assert!(
        saw_peer_closed,
        "expected owod to disconnect hung peer socket upon HungTimeout eviction"
    );

    server.stop();
    Ok(())
}

#[test]
fn service_start_during_boot_reconcile_returns_retryable_boot_reconciling() -> TestResult {
    let dir = TempDir::new("boot-reconcile")?;
    let sock = dir.path().join("owod.sock");

    // Write a valid launchable component manifest so the only blocker is boot reconciliation.
    let comp_dir = dir.path().join("components");
    fs::create_dir_all(&comp_dir)?;
    fs::set_permissions(&comp_dir, fs::Permissions::from_mode(0o700))?;
    let manifest_path = comp_dir.join("testsvc.json");
    let manifest = json!({
        "schema_version": 2,
        "service_id": "testsvc",
        "display_name": "Test Svc",
        "version": "2.0.0",
        "launch": {
            "bin_rel": "bin/testsvc"
        }
    });
    fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600))?;

    let mut cfg = HubConfig::in_dir(dir.path());
    cfg.boot_reconcile_window_ms = 60_000;
    let hub = MicrokernelHub::open(cfg)?.with_launcher(Arc::new(NoopLauncher));
    let mut server = HubServer::bind(&sock, hub)?;

    let mut cli = connect_client(&sock, PeerRole::Client, "cli", None)?;
    let mut params = Map::new();
    params.insert("service_id".into(), json!("testsvc"));
    let err = cli.call("service.start", params);

    match err {
        Err(CtlError::Remote(obj)) => {
            assert_eq!(obj.code, ErrorCode::Unavailable);
            assert!(
                obj.retryable,
                "service.start during boot_reconcile must be retryable: {obj:?}"
            );
            let reason = obj
                .data
                .as_ref()
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str);
            assert_eq!(reason, Some("boot_reconciling"));
            let retry_after = obj
                .data
                .as_ref()
                .and_then(|d| d.get("retry_after_ms"))
                .and_then(Value::as_u64);
            assert!(retry_after.is_some_and(|ms| ms >= 50));
        }
        other => {
            return Err(format!(
                "expected Unavailable boot_reconciling error, got {other:?}"
            )
            .into());
        }
    }

    server.stop();

    // Direct `MicrokernelHub::dispatch_request("service.start")` must enforce the exact same
    // retryable `boot_reconciling` gate as `ReactorRuntime::handle_live_service_start`.
    let mut direct_cfg = HubConfig::in_dir(dir.path());
    direct_cfg.boot_reconcile_window_ms = 60_000;
    let mut direct_hub = MicrokernelHub::open(direct_cfg)?.with_launcher(Arc::new(NoopLauncher));
    let mut ctx = SessionContext {
        session_id: "ses_direct_boot".into(),
        client_id: "cli".into(),
        subscriber_id: 1,
        role: PeerRole::Client,
        service_id: None,
        owner: OwnerIdentity::new(std::process::id() as i32, 1),
        direct_local_socket: true,
        negotiated_features: Vec::new(),
        peer_code_signing: None,
        protocol_version: None,
        negotiated_protocol_version: None,
        protocol_compat: None,
    };
    let mut direct_params = Map::new();
    direct_params.insert("service_id".into(), json!("testsvc"));
    match direct_hub.dispatch_request(&mut ctx, "service.start", direct_params) {
        Err(CtlError::Remote(obj)) => {
            assert_eq!(obj.code, ErrorCode::Unavailable);
            assert!(obj.retryable);
            assert_eq!(
                obj.data
                    .as_ref()
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str),
                Some("boot_reconciling")
            );
        }
        other => {
            return Err(format!(
                "expected direct dispatch_request boot_reconciling error, got {other:?}"
            )
            .into());
        }
    }
    Ok(())
}

#[test]
fn health_snapshot_exposes_service_version_and_build_commit() -> TestResult {
    let dir = TempDir::new("provenance")?;
    let sock = dir.path().join("owod.sock");

    let mut cfg = HubConfig::in_dir(dir.path());
    cfg.boot_reconcile_window_ms = 0;
    let hub = MicrokernelHub::open(cfg)?;
    let mut server = HubServer::bind(&sock, hub)?;

    let mut svc = connect_client(&sock, PeerRole::Product, "prov-svc", Some("provsvc"))?;
    register_service_with_commit(&mut svc, "provsvc", "2.3.4", Some("9f8e7d6c5b4a"))?;

    let mut cli = connect_client(&sock, PeerRole::Client, "cli", None)?;
    let health_map = cli.call("service.health", Map::new())?;
    let health: HubHealthSnapshot = serde_json::from_value(Value::Object(health_map))?;

    let rec = health
        .services
        .iter()
        .find(|s| s.service_id == "provsvc")
        .ok_or("missing provsvc in HubHealthSnapshot")?;
    assert_eq!(rec.version, "2.3.4");
    assert_eq!(rec.build_commit.as_deref(), Some("9f8e7d6c5b4a"));
    // HubHealthSnapshot carries build_commit field cleanly (None unless OWO_BUILD_COMMIT set at build time).
    let _hub_commit: Option<&str> = health.build_commit.as_deref();

    server.stop();
    Ok(())
}

#[test]
fn app_bundle_dirs_override_handles_empty_colon_list_traversal_and_unset() {
    // 1. Empty override (`OWO_APP_BUNDLE_DIRS=""`) disables scanning completely.
    let empty = app_bundle_dirs_from(Some(OsStr::new("")), Some(OsStr::new("/tmp/home-example")));
    assert!(empty.is_empty());

    // 2. Colon-separated explicit dirs override defaults and skip empty / `..` segments.
    let explicit = app_bundle_dirs_from(
        Some(OsStr::new("/opt/apps::/tmp/custom:/tmp/../escape")),
        Some(OsStr::new("/tmp/home-example")),
    );
    assert_eq!(
        explicit,
        vec![PathBuf::from("/opt/apps"), PathBuf::from("/tmp/custom")]
    );

    // 3. Unset override returns canonical default (`/Applications`, `$HOME/Applications`).
    let default_dirs = app_bundle_dirs_from(None, Some(OsStr::new("/tmp/home-example")));
    assert_eq!(
        default_dirs,
        vec![
            PathBuf::from("/Applications"),
            PathBuf::from("/tmp/home-example/Applications"),
        ]
    );
}
