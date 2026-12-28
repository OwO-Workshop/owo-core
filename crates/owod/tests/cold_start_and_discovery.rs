use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use owo_ctl::{
    read_frame, write_frame, AbilityManifest, ClientIdentity, Clock, CtlClient, CtlError, Envelope,
    ErrorCode, HelloParams, PeerAuthPolicy, PeerRole, RegisterParams, UptimeClock,
    FEATURE_RPC_CANCEL, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    PROTOCOL_VERSION_STR,
};
use owod::hub::{
    ComponentLauncher, HubConfig, HubServer, LaunchFailure, LaunchOutcome, MicrokernelHub,
    SessionContext,
};
use owod::registry::{ComponentLaunchSpec, ComponentScanRoot, OwnerIdentity, ServiceRegistry};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/owocs-{}-{tag}-{id}", std::process::id()));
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

type StartCallback = dyn Fn(&str, &ComponentLaunchSpec, Option<&Path>) -> Result<LaunchOutcome, LaunchFailure>
    + Send
    + Sync;

type WorkerHandleSlot = Arc<Mutex<Option<thread::JoinHandle<Result<(), String>>>>>;

struct MockLauncher {
    start_calls: Arc<AtomicUsize>,
    stop_calls: Arc<AtomicUsize>,
    started_services: Arc<Mutex<Vec<String>>>,
    stopped_services: Arc<Mutex<Vec<String>>>,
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
            started_services: Arc::new(Mutex::new(Vec::new())),
            stopped_services: Arc::new(Mutex::new(Vec::new())),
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
        if let Ok(mut list) = self.started_services.lock() {
            list.push(service_id.to_owned());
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
        if let Ok(mut list) = self.stopped_services.lock() {
            list.push(service_id.to_owned());
        }
        Ok(format!("mock stopped {service_id}"))
    }
}

#[test]
fn multi_root_discovery_priority_order_and_fail_closed_security() -> TestResult {
    let tmp = TempDir::new("multiroot")?;
    let prefix = tmp.path().join("prefix");
    let prefix_comps = prefix.join("share/owo/components");
    let global_dir = tmp.path().join("owo-home/global");
    let global_comps = global_dir.join("components");
    let sys_apps = tmp.path().join("SystemApps");
    let user_apps = tmp.path().join("UserApps");

    // 1. Priority 1: <prefix>/share/owo/components/ptyd.json (must win over global/components duplicate).
    write_json_0600(
        &prefix_comps.join("ptyd.json"),
        &json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "display_name": "Prefix PTYD",
            "version": "2.1.0",
            "launch": {
                "label": "dev.owo.ptyd",
                "bin_rel": "libexec/owo-ptyd",
                "args": ["serve"],
                "env": { "OWO_MODE": "prefix" },
                "keep_alive": true,
                "run_at_load": true
            }
        }),
    )?;
    // Lower-priority duplicate in global/components must lose to prefix.
    write_json_0600(
        &global_comps.join("ptyd.json"),
        &json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "display_name": "Global Shadow PTYD",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.ptyd.shadow",
                "bin_rel": "libexec/owo-ptyd-shadow"
            }
        }),
    )?;
    // 2. Priority 2: $OWO_HOME/global/components/hw.json
    write_json_0600(
        &global_comps.join("hw.json"),
        &json!({
            "schema_version": 2,
            "service_id": "hw",
            "display_name": "HW Broker",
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
    // 3. Priority 3: /Applications/OwO Mux.app/Contents/Resources/owo-component.json
    let sys_mux_bundle = sys_apps.join("OwO Mux.app");
    write_json_0600(
        &sys_mux_bundle.join("Contents/Resources/owo-component.json"),
        &json!({
            "schema_version": 2,
            "service_id": "mux",
            "display_name": "OwO Mux System",
            "version": "2.0.0",
            "bundle_name": "OwO Mux.app",
            "launch": {
                "bundle_name": "OwO Mux.app",
                "label": "dev.owo.mux",
                "on_demand": true
            }
        }),
    )?;
    // 4. Priority 4: ~/Applications/OwO Mux.app (shadowed by Priority 3) + ~/Applications/OwO Studio.app (unique)
    write_json_0600(
        &user_apps.join("OwO Mux.app/Contents/Resources/owo-component.json"),
        &json!({
            "schema_version": 2,
            "service_id": "mux",
            "display_name": "OwO Mux User Shadow",
            "version": "1.9.0",
            "launch": { "bundle_name": "OwO Mux.app" }
        }),
    )?;
    let user_studio_bundle = user_apps.join("OwO Studio.app");
    write_json_0600(
        &user_studio_bundle.join("Contents/Resources/owo-component.json"),
        &json!({
            "schema_version": 2,
            "service_id": "studio",
            "display_name": "OwO Studio",
            "version": "2.0.0",
            "launch": { "bundle_name": "OwO Studio.app", "on_demand": true }
        }),
    )?;

    // Open MicrokernelHub with all 4 roots; initial rescan runs automatically during open_with_clock!
    let mut cfg = HubConfig::in_dir(&tmp.path().join("hub"));
    cfg.install_prefix = Some(prefix.clone());
    cfg.component_dirs = vec![prefix_comps.clone(), global_comps.clone()];
    cfg.app_bundle_dirs = vec![sys_apps.clone(), user_apps.clone()];
    let hub = MicrokernelHub::open_with_clock(cfg, Arc::new(UptimeClock::new()))?;

    let listed = hub.registry().components(true);
    let by_id: BTreeMap<String, _> = listed
        .components
        .into_iter()
        .map(|c| (c.service_id.clone(), c))
        .collect();
    assert_eq!(
        by_id.len(),
        4,
        "expected 4 deduplicated components: {by_id:?}"
    );
    assert_eq!(
        by_id.get("ptyd").map(|c| c.display_name.as_str()),
        Some("Prefix PTYD")
    );
    assert_eq!(
        by_id.get("mux").map(|c| c.display_name.as_str()),
        Some("OwO Mux System")
    );
    assert_eq!(
        by_id.get("studio").map(|c| c.display_name.as_str()),
        Some("OwO Studio")
    );

    let ptyd_spec = hub
        .registry()
        .launch_spec("ptyd")
        .ok_or("missing ptyd launch spec")?;
    assert_eq!(ptyd_spec.label.as_deref(), Some("dev.owo.ptyd"));
    assert_eq!(ptyd_spec.bin_rel.as_deref(), Some("libexec/owo-ptyd"));
    assert_eq!(ptyd_spec.owning_root, prefix);
    assert_eq!(
        ptyd_spec.resolved_executable_with(&[])?,
        Some(prefix.join("libexec/owo-ptyd"))
    );
    assert!(ptyd_spec.keep_alive.is_enabled());
    assert!(ptyd_spec.run_at_load);
    assert_eq!(
        ptyd_spec.env.get("OWO_MODE").map(String::as_str),
        Some("prefix")
    );

    let mux_spec = hub
        .registry()
        .launch_spec("mux")
        .ok_or("missing mux launch spec")?;
    assert_eq!(
        mux_spec.app_bundle_path.as_deref(),
        Some(sys_mux_bundle.as_path())
    );
    assert_eq!(mux_spec.owning_root, sys_mux_bundle);

    // Negative security checks:
    // A. `..` traversal in launch.bin_rel fails closed.
    let bad_trav = TempDir::new("bad-trav")?;
    write_json_0600(
        &bad_trav.path().join("components/evil.json"),
        &json!({
            "schema_version": 2,
            "service_id": "evil",
            "launch": { "bin_rel": "../bin/evil" }
        }),
    )?;
    let err = ServiceRegistry::scan_component_roots(&[ComponentScanRoot::components_dir(
        bad_trav.path().join("components"),
        bad_trav.path().to_path_buf(),
    )])
    .err()
    .ok_or("expected traversal error")?;
    assert_eq!(err.error_code(), ErrorCode::InvalidParams);

    // B. Symlink manifest inside .app bundle fails closed (O_NOFOLLOW).
    let bad_sym = TempDir::new("bad-sym")?;
    let real_manifest = bad_sym.path().join("real.json");
    write_json_0600(
        &real_manifest,
        &json!({ "schema_version": 2, "service_id": "sym", "launch": { "bundle_name": "OwO Sym.app" } }),
    )?;
    let res_dir = bad_sym.path().join("Apps/OwO Sym.app/Contents/Resources");
    fs::create_dir_all(&res_dir)?;
    fs::set_permissions(
        bad_sym.path().join("Apps"),
        fs::Permissions::from_mode(0o700),
    )?;
    fs::set_permissions(
        bad_sym.path().join("Apps/OwO Sym.app"),
        fs::Permissions::from_mode(0o700),
    )?;
    fs::set_permissions(
        bad_sym.path().join("Apps/OwO Sym.app/Contents"),
        fs::Permissions::from_mode(0o700),
    )?;
    fs::set_permissions(&res_dir, fs::Permissions::from_mode(0o700))?;
    symlink(&real_manifest, res_dir.join("owo-component.json"))?;
    let sym_err = ServiceRegistry::scan_component_roots(&[ComponentScanRoot::AppBundlesDir(
        bad_sym.path().join("Apps"),
    )])
    .err()
    .ok_or("expected symlink refusal in .app bundle")?;
    assert!(matches!(sym_err, CtlError::SymlinkRefused(_)));

    // C. Group-writable manifest (0o620) in .app bundle fails closed.
    let bad_perm = TempDir::new("bad-perm")?;
    let perm_manifest = bad_perm
        .path()
        .join("Apps/OwO Perm.app/Contents/Resources/owo-component.json");
    write_json_0600(
        &perm_manifest,
        &json!({ "schema_version": 2, "service_id": "perm", "launch": { "bundle_name": "OwO Perm.app" } }),
    )?;
    fs::set_permissions(&perm_manifest, fs::Permissions::from_mode(0o620))?;
    let perm_err = ServiceRegistry::scan_component_roots(&[ComponentScanRoot::AppBundlesDir(
        bad_perm.path().join("Apps"),
    )])
    .err()
    .ok_or("expected 0o022 refusal")?;
    assert!(matches!(perm_err, CtlError::InsecurePermissions { .. }));

    Ok(())
}

#[test]
fn service_start_and_stop_reject_unknown_and_succeed_for_declared() -> TestResult {
    let tmp = TempDir::new("start-stop")?;
    let comp_dir = tmp.path().join("components");
    write_json_0600(
        &comp_dir.join("alpha.json"),
        &json!({
            "schema_version": 2,
            "service_id": "alpha",
            "display_name": "Alpha",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.alpha",
                "bin_rel": "libexec/owo-alpha"
            }
        }),
    )?;
    write_json_0600(
        &comp_dir.join("passive.json"),
        &json!({
            "schema_version": 2,
            "service_id": "passive",
            "display_name": "Passive",
            "version": "2.0.0"
        }),
    )?;

    let launcher = Arc::new(MockLauncher::new(|svc, _spec, _sock| {
        Ok(LaunchOutcome {
            pid: Some(4242),
            method: "mock".to_owned(),
            detail: Some(format!("started {svc}")),
        })
    }));
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    let mut hub = MicrokernelHub::open(cfg)?.with_launcher(launcher.clone());

    let mut cli_ctx = SessionContext {
        session_id: "ses-cli".into(),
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

    // Unknown service_id rejected with structured error.
    let unknown_start = hub
        .dispatch_request(
            &mut cli_ctx,
            "service.start",
            to_map(json!({ "service_id": "ghost" }))?,
        )
        .err()
        .ok_or("expected unknown service.start failure")?;
    assert_eq!(unknown_start.error_code(), ErrorCode::Unavailable);

    // Unlaunchable component rejected with structured error.
    let passive_start = hub
        .dispatch_request(
            &mut cli_ctx,
            "service.start",
            to_map(json!({ "service_id": "passive" }))?,
        )
        .err()
        .ok_or("expected unlaunchable service.start failure")?;
    assert_eq!(passive_start.error_code(), ErrorCode::Unavailable);

    // Unknown service.stop rejected.
    let unknown_stop = hub
        .dispatch_request(
            &mut cli_ctx,
            "service.stop",
            to_map(json!({ "service_id": "ghost" }))?,
        )
        .err()
        .ok_or("expected unknown service.stop failure")?;
    assert_eq!(unknown_stop.error_code(), ErrorCode::Unavailable);

    // Declared launchable service.start and service.stop succeed.
    let started = hub.dispatch_request(
        &mut cli_ctx,
        "service.start",
        to_map(json!({ "service_id": "alpha" }))?,
    )?;
    assert_eq!(started.get("started"), Some(&Value::Bool(true)));
    assert_eq!(launcher.start_calls.load(Ordering::SeqCst), 1);

    let stopped = hub.dispatch_request(
        &mut cli_ctx,
        "service.stop",
        to_map(json!({ "service_id": "alpha" }))?,
    )?;
    assert_eq!(stopped.get("stopped"), Some(&Value::Bool(true)));
    assert_eq!(launcher.stop_calls.load(Ordering::SeqCst), 1);

    Ok(())
}

#[test]
fn transparent_cold_start_singleflight_dedup_under_concurrent_calls() -> TestResult {
    let tmp = TempDir::new("singleflight")?;
    let comp_dir = tmp.path().join("components");
    write_json_0600(
        &comp_dir.join("synth.json"),
        &json!({
            "schema_version": 2,
            "service_id": "synth",
            "display_name": "Synth",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.synth",
                "bin_rel": "libexec/owo-synth"
            }
        }),
    )?;

    let sock = tmp.path().join("owod.sock");
    let worker_handle: WorkerHandleSlot = Arc::new(Mutex::new(None));
    let worker_slot = Arc::clone(&worker_handle);

    let launcher = Arc::new(MockLauncher::new(move |svc, _spec, socket_path| {
        let sock_path = socket_path
            .map(Path::to_path_buf)
            .ok_or_else(|| LaunchFailure {
                message: "missing socket_path".to_owned(),
                stderr_tail: None,
                recovery_cmd: "owo daemon status".to_owned(),
            })?;
        let service_name = svc.to_owned();
        let handle = thread::spawn(move || -> Result<(), String> {
            // Brief startup delay so all concurrent callers coalesce into the singleflight waiter list.
            thread::sleep(Duration::from_millis(80));
            let mut prod = connect_client(
                &sock_path,
                PeerRole::Product,
                "synth-mock",
                Some(&service_name),
            )
            .map_err(|e| e.to_string())?;
            register_service(&mut prod, &service_name).map_err(|e| e.to_string())?;
            let mut stream = prod.into_inner();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .map_err(|e| e.to_string())?;
            for _ in 0..4 {
                let env = read_frame(&mut stream, MAX_FRAME_BYTES).map_err(|e| e.to_string())?;
                if let Envelope::Req { id, method, params } = env {
                    if method == "service.call" {
                        let caller_idx = params
                            .get("arguments")
                            .and_then(|a| a.get("idx"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let mut result = Map::new();
                        result.insert("echo_idx".into(), Value::from(caller_idx));
                        result.insert("cold_started".into(), Value::Bool(true));
                        write_frame(
                            &mut stream,
                            &Envelope::ResOk { id, result },
                            MAX_FRAME_BYTES,
                        )
                        .map_err(|e| e.to_string())?;
                    }
                }
            }
            Ok(())
        });
        if let Ok(mut guard) = worker_slot.lock() {
            *guard = Some(handle);
        }
        Ok(LaunchOutcome {
            pid: Some(std::process::id()),
            method: "mock_spawn".to_owned(),
            detail: None,
        })
    }));

    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    cfg.cold_start_timeout_ms = 5_000;
    let hub = MicrokernelHub::open(cfg)?.with_launcher(launcher.clone());
    let mut server = HubServer::bind(&sock, hub)?;

    // Fire 4 concurrent service.call requests against offline "synth".
    let mut callers = Vec::new();
    for idx in 0..4u64 {
        let sock_clone = sock.clone();
        callers.push(thread::spawn(move || -> Result<u64, String> {
            let mut cli = connect_client(
                &sock_clone,
                PeerRole::Client,
                &format!("caller-{idx}"),
                None,
            )
            .map_err(|e| e.to_string())?;
            let res = cli
                .call(
                    "service.call",
                    to_map(json!({
                        "service_id": "synth",
                        "action": "ping",
                        "arguments": { "idx": idx },
                        "timeout_ms": 4000
                    }))
                    .map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
            let got = res
                .get("echo_idx")
                .and_then(Value::as_u64)
                .ok_or_else(|| format!("missing echo_idx in {res:?}"))?;
            Ok(got)
        }));
    }

    for (idx, handle) in callers.into_iter().enumerate() {
        let got = handle
            .join()
            .map_err(|_| "caller thread panicked")?
            .map_err(std::io::Error::other)?;
        assert_eq!(got, idx as u64);
    }

    assert_eq!(
        launcher.start_calls.load(Ordering::SeqCst),
        1,
        "singleflight dedup must invoke launcher exactly once across 4 concurrent calls"
    );

    if let Ok(mut slot) = worker_handle.lock() {
        if let Some(h) = slot.take() {
            h.join()
                .map_err(|_| "mock service thread panicked")?
                .map_err(std::io::Error::other)?;
        }
    }

    server.stop();
    Ok(())
}

#[test]
fn transparent_cold_start_spawns_real_temp_executable_and_forwards_call() -> TestResult {
    let tmp = TempDir::new("real-exec")?;
    let libexec = tmp.path().join("libexec");
    fs::create_dir_all(&libexec)?;
    fs::set_permissions(&libexec, fs::Permissions::from_mode(0o700))?;

    // Real executable helper using stdlib-only Python3 to speak the u32-BE owo-ctl v2 wire protocol.
    let helper_path = libexec.join("mock-helper");
    let script = r#"#!/usr/bin/env python3
import json, os, socket, struct, sys

def send_frame(sock, obj):
    raw = json.dumps(obj, separators=(",", ":")).encode("utf-8")
    sock.sendall(struct.pack(">I", len(raw)) + raw)

def recv_frame(sock):
    hdr = b""
    while len(hdr) < 4:
        chunk = sock.recv(4 - len(hdr))
        if not chunk:
            return None
        hdr += chunk
    length = struct.unpack(">I", hdr)[0]
    body = b""
    while len(body) < length:
        chunk = sock.recv(length - len(body))
        if not chunk:
            return None
        body += chunk
    return json.loads(body.decode("utf-8"))

sock_path = os.environ["OWO_CTL_SOCK"]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
send_frame(s, {
    "type": "req",
    "id": 1,
    "method": "hello",
    "params": {
        "protocol": "owo-ctl",
        "protocol_version": "2.0.0",
        "min_protocol_version": "2.0.0",
        "spec_version": "2.0.0",
        "max_frame_bytes": 262144,
        "role": "product",
        "client": {
            "service_id": "helper",
            "version": "2.0.0",
            "pid": os.getpid(),
            "instance_id": "helper-real-exec"
        },
        "capabilities": ["service.call"],
        "features": ["rpc.cancel"],
        "required_features": []
    }
})
_ = recv_frame(s)
send_frame(s, {
    "type": "req",
    "id": 3,
    "method": "service.register",
    "params": {
        "service_id": "helper",
        "version": "2.0.0",
        "pid": os.getpid(),
        "capabilities": ["service.call"],
        "abilities": {}
    }
})
_ = recv_frame(s)
while True:
    env = recv_frame(s)
    if env is None:
        break
    if env.get("type") == "notify" and env.get("method") == "lifecycle.quit":
        break
    if env.get("type") == "req" and env.get("method") == "service.call":
        msg = env.get("params", {}).get("arguments", {}).get("msg", "")
        send_frame(s, {
            "type": "res",
            "id": env["id"],
            "ok": True,
            "result": {"reply": f"helper-ok:{msg}", "pid": os.getpid()}
        })
s.close()
"#;
    fs::write(&helper_path, script)?;
    fs::set_permissions(&helper_path, fs::Permissions::from_mode(0o700))?;

    write_json_0600(
        &tmp.path().join("components/helper.json"),
        &json!({
            "schema_version": 2,
            "service_id": "helper",
            "display_name": "Real Helper",
            "version": "2.0.0",
            "launch": {
                "bin_rel": "libexec/mock-helper",
                "on_demand": true
            }
        }),
    )?;

    let sock = tmp.path().join("owod.sock");
    let mut cfg = HubConfig::in_dir(tmp.path());
    cfg.boot_reconcile_window_ms = 0;
    cfg.cold_start_timeout_ms = 5_000;
    let hub = MicrokernelHub::open(cfg)?;
    let mut server = HubServer::bind(&sock, hub)?;

    let mut cli = connect_client(&sock, PeerRole::Client, "real-caller", None)?;
    let res = cli.call(
        "service.call",
        to_map(json!({
            "service_id": "helper",
            "action": "echo",
            "arguments": { "msg": "hello-cold-start" },
            "timeout_ms": 5000
        }))?,
    )?;
    assert_eq!(
        res.get("reply").and_then(Value::as_str),
        Some("helper-ok:hello-cold-start")
    );

    // Stop the spawned helper cleanly via service.stop.
    let stop_res = cli.call("service.stop", to_map(json!({ "service_id": "helper" }))?)?;
    assert_eq!(stop_res.get("stopped"), Some(&Value::Bool(true)));

    server.stop();
    Ok(())
}

#[test]
fn cold_start_timeout_fails_closed_with_stderr_tail_without_wedging_hub_lock() -> TestResult {
    let tmp = TempDir::new("timeout")?;
    let libexec = tmp.path().join("libexec");
    fs::create_dir_all(&libexec)?;
    fs::set_permissions(&libexec, fs::Permissions::from_mode(0o700))?;

    // Case 2 tests delivery of an emitted diagnostic. Start its clock only after
    // the write so process scheduling cannot consume the diagnostic budget.
    // Case 1 still measures the real timeout. The client has its own wall limit.
    struct DiagnosticClock {
        marker: PathBuf,
        start: OnceLock<u64>,
    }

    impl Clock for DiagnosticClock {
        fn now_ms(&self) -> u64 {
            if self.start.get().is_none() && !self.marker.is_file() {
                return 0;
            }
            let now = UptimeClock::new().now_ms();
            now.saturating_sub(*self.start.get_or_init(|| now))
        }

        fn sleep(&self, duration: Duration) {
            thread::sleep(duration);
        }
    }

    // Helper prints diagnostic stderr and exits non-zero without ever registering.
    let failing_bin = libexec.join("fail-helper");
    fs::write(
        &failing_bin,
        "#!/bin/sh\necho 'fatal: missing hardware calibration' >&2 || exit 1\n: > \"$0.ready\" || exit 1\nexit 42\n",
    )?;
    fs::set_permissions(&failing_bin, fs::Permissions::from_mode(0o700))?;

    write_json_0600(
        &tmp.path().join("components/stall.json"),
        &json!({
            "schema_version": 2,
            "service_id": "stall",
            "display_name": "Stall Service",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.stall",
                "bin_rel": "libexec/owo-stall"
            }
        }),
    )?;
    write_json_0600(
        &tmp.path().join("components/broken.json"),
        &json!({
            "schema_version": 2,
            "service_id": "broken",
            "display_name": "Broken Service",
            "version": "2.0.0",
            "launch": {
                "bin_rel": "libexec/fail-helper"
            }
        }),
    )?;

    // Case 1: Launcher succeeds (simulating slow/wedged launchd job) but service never registers -> Timeout.
    let sock1 = tmp.path().join("owod1.sock");
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let stall_launcher = Arc::new(MockLauncher::new(move |_svc, _spec, _sock| {
        started_tx.send(()).map_err(|e| LaunchFailure {
            message: e.to_string(),
            stderr_tail: None,
            recovery_cmd: "restart fixture".to_owned(),
        })?;
        Ok(LaunchOutcome {
            pid: None,
            method: "launchctl_kickstart".to_owned(),
            detail: Some("stderr: waiting for daemon".to_owned()),
        })
    }));
    let mut cfg1 = HubConfig::in_dir(tmp.path());
    cfg1.boot_reconcile_window_ms = 0;
    cfg1.cold_start_timeout_ms = 350;
    let hub1 = MicrokernelHub::open(cfg1)?.with_launcher(stall_launcher);
    let mut server1 = HubServer::bind(&sock1, hub1)?;

    let sock_for_call = sock1.clone();
    let call_thread = thread::spawn(move || -> Result<CtlError, String> {
        let mut cli = connect_client(&sock_for_call, PeerRole::Client, "stall-caller", None)
            .map_err(|e| e.to_string())?;
        match cli.call(
            "service.call",
            to_map(json!({
                "service_id": "stall",
                "action": "ping",
                "arguments": {},
                "timeout_ms": 2000
            }))
            .map_err(|e| e.to_string())?,
        ) {
            Ok(ok) => Err(format!("expected timeout error, got Ok({ok:?})")),
            Err(err) => Ok(err),
        }
    });

    // While cold-start is waiting, service.health MUST remain fast and unblocked (hub.lock() not held!).
    started_rx.recv_timeout(Duration::from_secs(2))?;
    let health_start = Instant::now();
    let mut health_cli = connect_client(&sock1, PeerRole::Client, "health-probe", None)?;
    let _health = health_cli.call("service.health", Map::new())?;
    assert!(
        health_start.elapsed() < Duration::from_millis(200),
        "service.health must not stall while cold-start is waiting"
    );

    let err = call_thread
        .join()
        .map_err(|_| "call thread panicked")?
        .map_err(std::io::Error::other)?;
    assert_eq!(err.error_code(), ErrorCode::Timeout);
    if let CtlError::Remote(obj) = &err {
        let data = obj.data.as_ref().ok_or("expected structured error data")?;
        assert_eq!(
            data.get("service_id").and_then(Value::as_str),
            Some("stall")
        );
        assert!(data.get("recovery_cmd").and_then(Value::as_str).is_some());
    } else {
        return Err(format!("expected CtlError::Remote, got {err:?}").into());
    }
    server1.stop();

    // Case 2: Real temp failing executable captures stderr_tail and fails closed with actionable error.
    let sock2 = tmp.path().join("owod2.sock");
    let mut cfg2 = HubConfig::in_dir(tmp.path());
    cfg2.boot_reconcile_window_ms = 0;
    cfg2.cold_start_timeout_ms = 500;
    let clock = DiagnosticClock {
        marker: failing_bin.with_extension("ready"),
        start: OnceLock::new(),
    };
    let hub2 = MicrokernelHub::open_with_clock(cfg2, Arc::new(clock))?;
    let mut server2 = HubServer::bind(&sock2, hub2)?;
    let mut cli2 = connect_client(&sock2, PeerRole::Client, "broken-caller", None)?;
    let broken_err = cli2
        .call(
            "service.call",
            to_map(json!({
                "service_id": "broken",
                "action": "ping",
                "arguments": {},
                "timeout_ms": 2000
            }))?,
        )
        .err()
        .ok_or("expected broken helper to fail cold-start")?;
    assert!(
        matches!(
            broken_err.error_code(),
            ErrorCode::Unavailable | ErrorCode::Timeout
        ),
        "unexpected error code: {broken_err:?}"
    );
    if let CtlError::Remote(obj) = &broken_err {
        assert!(failing_bin.with_extension("ready").is_file());
        let data = obj.data.as_ref().ok_or("expected structured error data")?;
        let stderr_tail = data
            .get("stderr_tail")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            stderr_tail.contains("missing hardware calibration"),
            "expected stderr_tail to include helper stderr, got: {data:?}"
        );
    } else {
        return Err(format!("expected remote failure, got {broken_err:?}").into());
    }
    server2.stop();

    Ok(())
}

/// A6.3: `stream.open` targeting an offline launchable `buddy` cold-starts it on demand,
/// and `config.set` flipping `buddy.enabled` to `true` proactively starts `buddy`
/// (while biome selection stays display-only and never triggers `buddy` launch).
#[test]
fn a6_3_stream_open_and_buddy_enabled_flip_cold_start_buddy() -> TestResult {
    let tmp = TempDir::new("a6-3-buddy-cold-start")?;
    let comps = tmp.path().join("components");
    fs::create_dir_all(&comps)?;
    fs::set_permissions(&comps, fs::Permissions::from_mode(0o700))?;

    write_json_0600(
        &comps.join("buddy.json"),
        &json!({
            "schema_version": 2,
            "service_id": "buddy",
            "display_name": "OwO Buddy",
            "version": "2.0.0",
            "launch": {
                "label": "dev.owo.buddy",
                "bin_rel": "libexec/owo-buddyd",
                "on_demand": true,
                "keep_alive": { "SuccessfulExit": false },
                "run_at_load": false,
                "autostart_on_config_key": "buddy.enabled"
            }
        }),
    )?;

    // Part 1: `stream.open` targeting offline `buddy` cold-starts `buddy` and succeeds.
    let sock1 = tmp.path().join("owod-stream.sock");
    let sock1_cb = sock1.clone();
    let (hold1_tx, hold1_rx) = std::sync::mpsc::channel::<()>();
    let hold1_rx = Arc::new(Mutex::new(hold1_rx));
    let worker1: WorkerHandleSlot = Arc::new(Mutex::new(None));
    let worker1_cb = Arc::clone(&worker1);

    let launcher1 = Arc::new(MockLauncher::new(move |service_id, _spec, _sock| {
        let sid = service_id.to_owned();
        let s = sock1_cb.clone();
        let rx = Arc::clone(&hold1_rx);
        let h = thread::spawn(move || -> Result<(), String> {
            let mut c = connect_client(&s, PeerRole::Product, "buddy-stream-1", Some(&sid))
                .map_err(|e| e.to_string())?;
            register_service(&mut c, &sid).map_err(|e| e.to_string())?;
            if let Ok(g) = rx.lock() {
                let _ = g.recv_timeout(Duration::from_secs(5));
            }
            Ok(())
        });
        if let Ok(mut slot) = worker1_cb.lock() {
            *slot = Some(h);
        }
        Ok(LaunchOutcome {
            method: "mock".into(),
            pid: Some(std::process::id()),
            detail: None,
        })
    }));

    let mut cfg1 = HubConfig::in_dir(tmp.path());
    cfg1.boot_reconcile_window_ms = 0;
    let hub1 = MicrokernelHub::open(cfg1)?
        .with_launcher(Arc::clone(&launcher1) as Arc<dyn ComponentLauncher>);
    let mut server1 = HubServer::bind(&sock1, hub1)?;

    let mut cli1 = connect_client(&sock1, PeerRole::Client, "mux-stream-open", None)?;
    let opened = cli1.call(
        "stream.open",
        to_map(json!({
            "service_id": "buddy",
            "purpose": "frames.v1",
            "transports": ["inband"]
        }))?,
    )?;
    assert_eq!(opened.get("transport"), Some(&json!("inband")));
    assert_eq!(launcher1.start_calls.load(Ordering::SeqCst), 1);

    let _ = hold1_tx.send(());
    drop(cli1);
    server1.stop();
    if let Ok(mut slot) = worker1.lock() {
        if let Some(h) = slot.take() {
            let _ = h.join();
        }
    }

    // Part 2: `config.set` flipping `buddy.enabled` from `false` -> `true` cold-starts `buddy`,
    // whereas changing `display.biome` (even to a pixel biome) does not launch `buddy`.
    let sock2 = tmp.path().join("owod-buddy-enabled-flip.sock");
    let (started_tx, started_rx) = std::sync::mpsc::channel::<String>();
    let started_tx = Arc::new(Mutex::new(started_tx));
    let launcher2 = Arc::new(MockLauncher::new(move |service_id, _spec, _sock| {
        if let Ok(tx) = started_tx.lock() {
            let _ = tx.send(service_id.to_owned());
        }
        Ok(LaunchOutcome {
            method: "mock".into(),
            pid: Some(std::process::id()),
            detail: None,
        })
    }));

    let mut cfg2 = HubConfig::in_dir(tmp.path());
    cfg2.boot_reconcile_window_ms = 0;
    let hub2 = MicrokernelHub::open(cfg2)?
        .with_launcher(Arc::clone(&launcher2) as Arc<dyn ComponentLauncher>);
    let mut server2 = HubServer::bind(&sock2, hub2)?;

    let mut cli2 = connect_client(&sock2, PeerRole::Client, "cli-buddy-enabled-flip", None)?;
    let _ = cli2.call(
        "config.set",
        to_map(json!({
            "entries": [
                { "key": "buddy.enabled", "value": false },
                { "key": "display.biome", "value": "ancient-temple" }
            ]
        }))?,
    )?;
    assert_eq!(launcher2.start_calls.load(Ordering::SeqCst), 0);

    // Retired legacy `display.mode = "fun"` and `dry_run: true` must never trigger a `buddy` cold-start.
    let _ = cli2.call(
        "config.set",
        to_map(json!({
            "entries": [{ "key": "display.mode", "value": "fun" }]
        }))?,
    )?;
    let _ = cli2.call(
        "config.set",
        to_map(json!({
            "entries": [{ "key": "buddy.enabled", "value": true }],
            "dry_run": true
        }))?,
    )?;
    assert!(
        started_rx.recv_timeout(Duration::from_millis(100)).is_err(),
        "non-triggering config.set calls must not asynchronously launch buddy"
    );
    assert_eq!(launcher2.start_calls.load(Ordering::SeqCst), 0);

    let _ = cli2.call(
        "config.set",
        to_map(json!({
            "entries": [{ "key": "buddy.enabled", "value": true }]
        }))?,
    )?;
    let launched_service = started_rx.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(launched_service, "buddy");
    assert_eq!(launcher2.start_calls.load(Ordering::SeqCst), 1);

    drop(cli2);
    server2.stop();
    Ok(())
}

/// A9.3: `derive_install_prefix_from_exe` resolves `releases/<rev>/owod` as well as `bin/` and `libexec/`.
#[test]
fn a9_3_derive_install_prefix_resolves_releases_rev_layout() {
    use owod::registry::derive_install_prefix_from_exe;

    assert_eq!(
        derive_install_prefix_from_exe(Path::new("/var/owo/global/releases/rev-42/owod")),
        Some(PathBuf::from("/var/owo/global/releases/rev-42"))
    );
    assert_eq!(
        derive_install_prefix_from_exe(Path::new("/var/owo/global/releases/current/owod")),
        Some(PathBuf::from("/var/owo/global/releases/current"))
    );
    assert_eq!(
        derive_install_prefix_from_exe(Path::new("/var/owo/prefix/libexec/owod")),
        Some(PathBuf::from("/var/owo/prefix"))
    );
    assert_eq!(
        derive_install_prefix_from_exe(Path::new("/var/owo/prefix/bin/owod")),
        Some(PathBuf::from("/var/owo/prefix"))
    );
    assert_eq!(
        derive_install_prefix_from_exe(Path::new("/tmp/random/owod")),
        None
    );
}

/// `#525`: `ComponentLaunchSpec::resolved_executable_with` resolves shadowed `.app` bundle
/// executables (`Contents/MacOS/*`) via `bundle_name` across `app_bundle_dirs` and dereferences
/// `releases/current` fail-closed.
#[test]
fn resolved_executable_with_handles_shadowed_bundle_and_releases_current_fail_closed() -> TestResult
{
    let tmp = TempDir::new("shadowed-exec")?;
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
    fs::write(&printd_bin, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&printd_bin, fs::Permissions::from_mode(0o755))?;

    let flat_comp_dir = tmp.path().join("global/components");
    write_json_0600(
        &flat_comp_dir.join("owo-print.json"),
        &json!({
            "schema_version": 2,
            "service_id": "print",
            "version": "2.0.0",
            "bundle_name": "OwO Print.app",
            "launch": {
                "bin_rel": "Contents/MacOS/owo-printd",
                "bundle_name": "OwO Print.app",
                "on_demand": true
            }
        }),
    )?;

    let releases_dir = tmp.path().join("global/releases");
    let rev_dir = releases_dir.join("rev-1");
    fs::create_dir_all(rev_dir.join("libexec"))?;
    let ptyd_bin = rev_dir.join("libexec/owo-ptyd");
    fs::write(&ptyd_bin, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&ptyd_bin, fs::Permissions::from_mode(0o755))?;
    write_json_0600(
        &flat_comp_dir.join("ptyd.json"),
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
    let current_link = releases_dir.join("current");
    symlink("rev-1", &current_link)?;

    let discovered = ServiceRegistry::scan_component_roots(&[ComponentScanRoot::components_dir(
        flat_comp_dir,
        current_link.clone(),
    )])?;
    let print_spec = discovered
        .get("print")
        .and_then(|d| d.launch.as_ref())
        .ok_or("missing print launch spec")?;
    let ptyd_spec = discovered
        .get("ptyd")
        .and_then(|d| d.launch.as_ref())
        .ok_or("missing ptyd launch spec")?;

    // Prefix-relative `releases/current` binary resolves cleanly into `rev-1/libexec/owo-ptyd`.
    assert_eq!(ptyd_spec.resolved_executable_with(&[])?, Some(ptyd_bin));

    // Shadowed flat manifest resolves `Contents/MacOS/owo-printd` into `OwO Print.app`.
    assert_eq!(
        print_spec.resolved_executable_with(std::slice::from_ref(&apps_dir))?,
        Some(printd_bin.clone())
    );

    // Group-writable `0o775` binary fails closed.
    fs::set_permissions(&printd_bin, fs::Permissions::from_mode(0o775))?;
    assert!(matches!(
        print_spec.resolved_executable_with(std::slice::from_ref(&apps_dir)),
        Err(CtlError::InsecurePermissions { .. })
    ));
    fs::set_permissions(&printd_bin, fs::Permissions::from_mode(0o755))?;

    // Symlinked binary fails closed (`SymlinkRefused`).
    let decoy = tmp.path().join("decoy-printd");
    fs::write(&decoy, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&decoy, fs::Permissions::from_mode(0o755))?;
    fs::remove_file(&printd_bin)?;
    symlink(&decoy, &printd_bin)?;
    assert!(matches!(
        print_spec.resolved_executable_with(&[apps_dir]),
        Err(CtlError::SymlinkRefused(_))
    ));

    // Escaping `releases/current` symlink outside `releases/` fails closed (`InvalidParams`).
    let escape_dir = tmp.path().join("outside-release");
    fs::create_dir_all(&escape_dir)?;
    fs::remove_file(&current_link)?;
    symlink(&escape_dir, &current_link)?;
    assert!(matches!(
        ptyd_spec.resolved_executable_with(&[]),
        Err(CtlError::InvalidParams(_))
    ));

    Ok(())
}
