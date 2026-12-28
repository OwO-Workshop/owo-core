//! Integration tests for transparent CLI cold-start of offline and installed-but-stopped
//! first-party services via `owod` (`OwO-Workshop/owo-core#456`).

mod common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_cli::rpc_client::{RpcClient, RpcError};
use owo_ctl::{
    AbilityManifest, CommandSpec, ComponentInfo, ComponentListResult, ComponentState, CtlError,
    CtlServerSession, CtlUnixListener, Envelope, ErrorCode, ErrorObject, HelloSnapshot,
    PeerAuthPolicy, ProductAbilitiesRecord, RiskTier, ServerConfig, ServiceCallParams, ThemePreset,
};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static COLD_SOCK_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_sandbox_dir(tag: &str) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let seq = COLD_SOCK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!(
        "/tmp/owocold-{tag}-{}-{}-{seq}",
        std::process::id(),
        nanos % 100_000
    ));
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let sock = dir.join("owod.sock");
    Ok((dir, sock))
}

fn sample_command(service_id: &str, action: &str, desc: &str) -> CommandSpec {
    let mut input_schema = Map::new();
    input_schema.insert("type".into(), Value::String("object".into()));
    CommandSpec {
        name: format!("{service_id}.{action}"),
        description: desc.to_owned(),
        input_schema,
        output_schema: Map::new(),
        risk_tier: RiskTier::ReadOnly,
        requires_approval: false,
        async_job: false,
        idempotent: true,
        deprecated: false,
        since_version: None,
        reversibility: None,
        extra: Map::new(),
    }
}

fn sample_product(
    service_id: &str,
    online: bool,
    commands: Vec<CommandSpec>,
) -> ProductAbilitiesRecord {
    ProductAbilitiesRecord {
        service_id: service_id.to_owned(),
        version: "2.0.0".to_owned(),
        online,
        pid: if online { Some(5150) } else { None },
        protocol_version: Some("2.0.0".to_owned()),
        negotiated_protocol_version: Some("2.0.0".to_owned()),
        transport: None,
        protocol_compat: None,
        capabilities: vec!["commands".into()],
        abilities: AbilityManifest {
            commands,
            events: Vec::new(),
            surfaces: Vec::new(),
            macro_layers: Vec::new(),
            extra: Map::new(),
        },
        kernel_trust: owo_ctl::KernelTrust::FirstParty,
    }
}

fn sample_component(
    service_id: &str,
    state: ComponentState,
    cold_start_supported: bool,
) -> ComponentInfo {
    ComponentInfo {
        service_id: service_id.to_owned(),
        display_name: format!("OwO {service_id}"),
        state,
        version: Some("2.0.0".to_owned()),
        pid: None,
        cold_start_supported,
        manifest_path: Some(format!("components/{service_id}.json")),
        kernel_trust: owo_ctl::KernelTrust::FirstParty,
    }
}

#[derive(Clone)]
enum ColdStartOutcome {
    Succeed,
    Fail {
        code: ErrorCode,
        reason: String,
        message: String,
        stderr_tail: Option<String>,
        recovery_cmd: String,
    },
}

struct ColdStartHubState {
    products: Vec<ProductAbilitiesRecord>,
    components: Vec<ComponentInfo>,
    support_component_list: bool,
    cold_start_outcome: ColdStartOutcome,
    cold_start_count: usize,
    calls_seen: Vec<String>,
    service_calls_seen: Vec<ServiceCallParams>,
}

impl ColdStartHubState {
    fn new(products: Vec<ProductAbilitiesRecord>, components: Vec<ComponentInfo>) -> Self {
        Self {
            products,
            components,
            support_component_list: true,
            cold_start_outcome: ColdStartOutcome::Succeed,
            cold_start_count: 0,
            calls_seen: Vec::new(),
            service_calls_seen: Vec::new(),
        }
    }
}

struct ColdStartHub {
    sock_path: PathBuf,
    temp_dir: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    state: Arc<Mutex<ColdStartHubState>>,
}

impl ColdStartHub {
    fn start(tag: &str, state: ColdStartHubState) -> Result<Self, Box<dyn std::error::Error>> {
        let (temp_dir, sock_path) = unique_sandbox_dir(tag)?;
        let listener = CtlUnixListener::bind(&sock_path)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let shared = Arc::new(Mutex::new(state));
        let shared_bg = Arc::clone(&shared);

        let handle = thread::spawn(move || {
            let mut served = 0usize;
            let mut workers = Vec::new();
            while !stop_bg.load(Ordering::Relaxed) && served < 32 {
                let Ok((stream, peer)) = listener.accept_verified() else {
                    break;
                };
                served += 1;
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let shared_conn = Arc::clone(&shared_bg);
                let conn_id = served;
                workers.push(thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let mut session = CtlServerSession::new(stream, peer);
                    let snapshot = HelloSnapshot {
                        theme_preset: Some(ThemePreset::OwoBrass),
                        config_rev: 1,
                    };
                    let cfg = ServerConfig::default();
                    if session
                        .accept_hello(&cfg, format!("ses_{conn_id:016x}"), snapshot)
                        .is_err()
                    {
                        return;
                    }

                    while let Ok(env) = session.recv_envelope() {
                        match env {
                            Envelope::Ping { ts_ms } => {
                                let _ = session.send_pong(ts_ms);
                            }
                            Envelope::Pong { .. } | Envelope::Notify { .. } => {}
                            Envelope::Req { id, method, params } => {
                                match handle_hub_request(&shared_conn, &method, params) {
                                    Ok(res_map) => {
                                        if session.send_response_ok(id, res_map).is_err() {
                                            break;
                                        }
                                    }
                                    Err(err_obj) => {
                                        if session.send_response_err(id, err_obj).is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                            _ => break,
                        }
                    }
                }));
            }
            for worker in workers {
                let _ = worker.join();
            }
        });

        Ok(Self {
            sock_path,
            temp_dir,
            stop,
            handle: Some(handle),
            state: shared,
        })
    }

    fn connect(&self) -> Result<RpcClient<std::os::unix::net::UnixStream>, RpcError> {
        let policy = PeerAuthPolicy {
            verify_code_signing: false,
            ..Default::default()
        };
        RpcClient::connect_with_policy(&self.sock_path, Duration::from_secs(2), &policy)
    }
}

impl Drop for ColdStartHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&self.sock_path);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_dir_all(&self.temp_dir);
    }
}

fn handle_hub_request(
    shared: &Arc<Mutex<ColdStartHubState>>,
    method: &str,
    params: Map<String, Value>,
) -> Result<Map<String, Value>, ErrorObject> {
    let mut guard = shared
        .lock()
        .map_err(|_| ErrorObject::new(ErrorCode::InternalError, "lock poisoned"))?;
    guard.calls_seen.push(method.to_owned());

    match method {
        "service.discover" | "abilities.get" => {
            let service_filter = params
                .get("service_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let include_offline = params
                .get("include_offline")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let products: Vec<ProductAbilitiesRecord> = guard
                .products
                .iter()
                .filter(|p| include_offline || p.online)
                .filter(|p| {
                    service_filter
                        .as_deref()
                        .is_none_or(|wanted| p.service_id == wanted)
                })
                .cloned()
                .collect();
            let val = serde_json::to_value(products)
                .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))?;
            let mut out = Map::new();
            out.insert("products".into(), val);
            Ok(out)
        }
        "service.component.list" => {
            if !guard.support_component_list {
                return Err(ErrorObject::new(
                    ErrorCode::MethodNotFound,
                    "service.component.list unsupported",
                ));
            }
            let include_stopped = params
                .get("include_stopped")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let components: Vec<ComponentInfo> = guard
                .components
                .iter()
                .filter(|c| include_stopped || c.state == ComponentState::Running)
                .cloned()
                .collect();
            let result = ComponentListResult { components };
            let val = serde_json::to_value(result)
                .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))?;
            let Value::Object(map) = val else {
                return Err(ErrorObject::new(
                    ErrorCode::InternalError,
                    "component list did not serialize to object",
                ));
            };
            Ok(map)
        }
        "service.call" => {
            let call: ServiceCallParams = serde_json::from_value(Value::Object(params))
                .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
            call.validate()
                .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
            guard.service_calls_seen.push(call.clone());

            let already_online = guard
                .products
                .iter()
                .any(|p| p.service_id == call.service_id && p.online);

            let mut cold_started = false;
            if !already_online {
                match guard.cold_start_outcome.clone() {
                    ColdStartOutcome::Succeed => {
                        guard.cold_start_count += 1;
                        cold_started = true;
                        if let Some(prod) = guard
                            .products
                            .iter_mut()
                            .find(|p| p.service_id == call.service_id)
                        {
                            prod.online = true;
                            prod.pid = Some(9001);
                        } else {
                            guard
                                .products
                                .push(sample_product(&call.service_id, true, Vec::new()));
                        }
                    }
                    ColdStartOutcome::Fail {
                        code,
                        reason,
                        message,
                        stderr_tail,
                        recovery_cmd,
                    } => {
                        let mut data = Map::new();
                        data.insert("service_id".into(), Value::String(call.service_id));
                        data.insert("reason".into(), Value::String(reason));
                        data.insert("recovery_cmd".into(), Value::String(recovery_cmd));
                        if let Some(tail) = stderr_tail {
                            data.insert("stderr_tail".into(), Value::String(tail));
                        }
                        return Err(ErrorObject::new(code, message)
                            .with_retryable(matches!(
                                code,
                                ErrorCode::Timeout | ErrorCode::Unavailable
                            ))
                            .with_data(data));
                    }
                }
            }

            let mut out = Map::new();
            out.insert("ok".into(), Value::Bool(true));
            out.insert("cold_started".into(), Value::Bool(cold_started));
            out.insert("service_id".into(), Value::String(call.service_id));
            out.insert("action".into(), Value::String(call.action));
            out.insert("echo".into(), Value::Object(call.arguments));
            Ok(out)
        }
        other => Err(ErrorObject::new(
            ErrorCode::MethodNotFound,
            format!("unknown method {other}"),
        )),
    }
}

#[test]
fn dispatch_dynamic_cold_starts_registered_offline_service_with_kebab_action() -> TestResult {
    let offline_print = sample_product(
        "print",
        false,
        vec![
            sample_command("print", "list_jobs", "List active print jobs"),
            sample_command("print", "status", "Printer telemetry status"),
        ],
    );
    let hub = ColdStartHub::start("reg-off", ColdStartHubState::new(vec![offline_print], vec![]))?;
    let mut rpc = hub.connect()?;

    // Unknown action on an offline service with cached commands still fails closed before service.call.
    let bad = rpc.dispatch_dynamic("print", "nonexistent", Map::new(), None);
    assert!(matches!(
        bad,
        Err(RpcError::CommandNotFound {
            ref service_id,
            ref action,
            ref available,
        }) if service_id == "print"
            && action == "nonexistent"
            && available == &vec!["list_jobs".to_owned(), "status".to_owned()]
    ));
    {
        let guard = hub
            .state
            .lock()
            .map_err(|_| std::io::Error::other("lock poisoned"))?;
        assert!(guard.service_calls_seen.is_empty());
    }

    // Valid kebab-case action normalizes to snake_case and forwards service.call for cold-start.
    let mut args = Map::new();
    args.insert("limit".into(), json!(3));
    let res = rpc.dispatch_dynamic("print", "list-jobs", args, Some(5_000))?;
    assert_eq!(res.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(res.get("cold_started"), Some(&Value::Bool(true)));
    assert_eq!(res.get("service_id").and_then(Value::as_str), Some("print"));
    assert_eq!(res.get("action").and_then(Value::as_str), Some("list_jobs"));
    assert_eq!(
        res.get("echo")
            .and_then(Value::as_object)
            .and_then(|m| m.get("limit"))
            .and_then(Value::as_i64),
        Some(3)
    );

    let guard = hub
        .state
        .lock()
        .map_err(|_| std::io::Error::other("lock poisoned"))?;
    assert_eq!(guard.cold_start_count, 1);
    assert!(
        !guard
            .calls_seen
            .iter()
            .any(|m| m == "service.component.list"),
        "registered offline service should not need service.component.list fallback"
    );
    assert_eq!(guard.service_calls_seen.len(), 1);
    assert_eq!(guard.service_calls_seen[0].service_id, "print");
    assert_eq!(guard.service_calls_seen[0].action, "list_jobs");
    Ok(())
}

#[test]
fn dispatch_dynamic_cold_starts_offline_service_with_empty_cached_commands() -> TestResult {
    let offline_print = sample_product("print", false, Vec::new());
    let hub = ColdStartHub::start(
        "empty-cmds",
        ColdStartHubState::new(vec![offline_print], vec![]),
    )?;
    let mut rpc = hub.connect()?;

    let res = rpc.dispatch_dynamic("print", "printer-status", Map::new(), None)?;
    assert_eq!(res.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(res.get("cold_started"), Some(&Value::Bool(true)));
    assert_eq!(
        res.get("action").and_then(Value::as_str),
        Some("printer_status")
    );
    Ok(())
}

#[test]
fn dispatch_dynamic_cold_starts_installed_component_never_yet_registered() -> TestResult {
    let components = vec![
        sample_component("print", ComponentState::Stopped, true),
        sample_component("uninstalled", ComponentState::NotInstalled, false),
    ];
    let hub = ColdStartHub::start("comp-only", ColdStartHubState::new(vec![], components))?;
    let mut rpc = hub.connect()?;

    // Installed on-demand component that has never connected yet triggers cold-start via service.call.
    let res = rpc.dispatch_dynamic("print", "list-jobs", Map::new(), None)?;
    assert_eq!(res.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(res.get("cold_started"), Some(&Value::Bool(true)));
    assert_eq!(res.get("action").and_then(Value::as_str), Some("list_jobs"));

    // NotInstalled component still fails closed with ServiceNotFound and zero service.call.
    let not_installed = rpc.dispatch_dynamic("uninstalled", "status", Map::new(), None);
    assert!(matches!(
        not_installed,
        Err(RpcError::ServiceNotFound { ref service_id }) if service_id == "uninstalled"
    ));

    let guard = hub
        .state
        .lock()
        .map_err(|_| std::io::Error::other("lock poisoned"))?;
    assert_eq!(guard.service_calls_seen.len(), 1);
    assert_eq!(guard.service_calls_seen[0].service_id, "print");
    Ok(())
}

#[test]
fn dispatch_dynamic_rejects_unknown_service_without_service_call() -> TestResult {
    let mut state = ColdStartHubState::new(vec![], vec![]);
    state.support_component_list = false;
    let hub = ColdStartHub::start("unknown", state)?;
    let mut rpc = hub.connect()?;

    let err = rpc.dispatch_dynamic("ghost", "ping", Map::new(), None);
    assert!(matches!(
        err,
        Err(RpcError::ServiceNotFound { ref service_id }) if service_id == "ghost"
    ));

    let guard = hub
        .state
        .lock()
        .map_err(|_| std::io::Error::other("lock poisoned"))?;
    assert!(guard.service_calls_seen.is_empty());
    Ok(())
}

#[test]
fn dispatch_dynamic_returns_offline_for_third_party_and_non_cold_startable_components() -> TestResult
{
    let mut offline_plugin = sample_product(
        "acme-plug",
        false,
        vec![sample_command("acme-plug", "ping", "Third-party ping")],
    );
    offline_plugin.kernel_trust = owo_ctl::KernelTrust::ThirdParty;
    let stopped_manual = sample_component("print", ComponentState::Stopped, false);
    let hub = ColdStartHub::start(
        "no-cold",
        ColdStartHubState::new(vec![offline_plugin], vec![stopped_manual]),
    )?;
    let mut rpc = hub.connect()?;

    let plugin_err = rpc.dispatch_dynamic("acme-plug", "ping", Map::new(), None);
    assert!(matches!(
        plugin_err,
        Err(RpcError::ServiceOffline { ref service_id }) if service_id == "acme-plug"
    ));

    let manual_err = rpc.dispatch_dynamic("print", "status", Map::new(), None);
    assert!(matches!(
        manual_err,
        Err(RpcError::ServiceOffline { ref service_id }) if service_id == "print"
    ));

    // Malformed actions fail fast with InvalidArgument before issuing any service.call.
    for bad_action in ["   ", "--help", "ListJobs", "a;b"] {
        let err = rpc.dispatch_dynamic("print", bad_action, Map::new(), None);
        assert!(
            matches!(err, Err(RpcError::InvalidArgument(_))),
            "expected InvalidArgument for '{bad_action}', got {err:?}"
        );
    }

    let guard = hub
        .state
        .lock()
        .map_err(|_| std::io::Error::other("lock poisoned"))?;
    assert!(guard.service_calls_seen.is_empty());
    Ok(())
}

#[test]
fn dispatch_dynamic_surfaces_cold_start_failure_and_timeout_cleanly() -> TestResult {
    // 1. Cold-start launch failure (Unavailable + stderr_tail + recovery_cmd).
    let mut fail_state = ColdStartHubState::new(
        vec![sample_product(
            "print",
            false,
            vec![sample_command("print", "status", "Printer status")],
        )],
        vec![],
    );
    fail_state.cold_start_outcome = ColdStartOutcome::Fail {
        code: ErrorCode::Unavailable,
        reason: "cold_start_failed".to_owned(),
        message: "service 'print' cold-start exited with status 1".to_owned(),
        stderr_tail: Some("keychain access denied".to_owned()),
        recovery_cmd: "owo component restart print".to_owned(),
    };
    let fail_hub = ColdStartHub::start("cs-fail", fail_state)?;
    let mut rpc = fail_hub.connect()?;

    let err = rpc
        .dispatch_dynamic("print", "status", Map::new(), None)
        .err()
        .ok_or("expected cold-start failure error")?;
    assert!(matches!(
        err,
        RpcError::Ctl(CtlError::Remote(ref obj)) if obj.code == ErrorCode::Unavailable
    ));
    let formatted = err.format_three_part();
    assert!(
        formatted.contains("keychain access denied"),
        "expected stderr_tail in formatted error: {formatted}"
    );
    assert!(
        formatted.contains("owo component restart print"),
        "expected recovery_cmd in formatted error: {formatted}"
    );

    // 2. Cold-start timeout (Timeout + stderr_tail + recovery_cmd).
    let mut timeout_state = ColdStartHubState::new(
        vec![sample_product(
            "print",
            false,
            vec![sample_command("print", "status", "Printer status")],
        )],
        vec![],
    );
    timeout_state.cold_start_outcome = ColdStartOutcome::Fail {
        code: ErrorCode::Timeout,
        reason: "cold_start_timeout".to_owned(),
        message: "service 'print' cold-start timed out after 5000ms".to_owned(),
        stderr_tail: Some("connecting to printer mqtt".to_owned()),
        recovery_cmd: "owo component restart print".to_owned(),
    };
    let timeout_hub = ColdStartHub::start("cs-timeout", timeout_state)?;
    let mut rpc2 = timeout_hub.connect()?;

    let err2 = rpc2
        .dispatch_dynamic("print", "status", Map::new(), Some(500))
        .err()
        .ok_or("expected cold-start timeout error")?;
    assert!(matches!(
        err2,
        RpcError::Ctl(CtlError::Remote(ref obj)) if obj.code == ErrorCode::Timeout
    ));
    let formatted2 = err2.format_three_part();
    assert!(
        formatted2.contains("connecting to printer mqtt"),
        "expected stderr_tail in timeout error: {formatted2}"
    );
    assert!(
        formatted2.contains("owo component restart print"),
        "expected recovery_cmd in timeout error: {formatted2}"
    );
    Ok(())
}

#[test]
fn compiled_owo_binary_cold_starts_offline_print_over_private_socket() -> TestResult {
    let offline_print = sample_product(
        "print",
        false,
        vec![sample_command("print", "list_jobs", "List active print jobs")],
    );
    let hub = ColdStartHub::start("bin-cs", ColdStartHubState::new(vec![offline_print], vec![]))?;
    let home = hub.temp_dir.join("home");
    let owo_home = hub.temp_dir.join("owo-home");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&owo_home)?;

    let out = common::sandboxed_owo_cmd(&home, &owo_home)?
        .env("OWO_CTL_SOCK", &hub.sock_path)
        .args(["print", "list-jobs", "--limit", "2"])
        .output()?;
    assert!(
        out.status.success(),
        "expected owo print list-jobs to succeed via cold-start, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(parsed.get("ok"), Some(&Value::Bool(true)));
    assert_eq!(parsed.get("cold_started"), Some(&Value::Bool(true)));
    assert_eq!(
        parsed.get("action").and_then(Value::as_str),
        Some("list_jobs")
    );

    // Unknown service via compiled CLI still fails closed with ServiceNotFound.
    let missing = common::sandboxed_owo_cmd(&home, &owo_home)?
        .env("OWO_CTL_SOCK", &hub.sock_path)
        .args(["ghost", "ping"])
        .output()?;
    assert!(!missing.status.success());
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("Service 'ghost' was not found"),
        "expected ServiceNotFound guidance, got: {stderr}"
    );
    Ok(())
}
