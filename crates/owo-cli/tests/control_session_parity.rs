//! Counterexample & Tier 2/5 parity tests for #598:
//! - Unified `ControlSession` (`hub.draining` reconnect, transient restart recovery,
//!   `SecurityHalted` fail-closed zero-retry, `AtMostOnce` post-send timeout non-duplication)
//! - Shared CLI/MCP kernel operations parity (`config`, `service`, `log`, `discover`, `state`)
//! - Shared dynamic cold-start & security boundary parity (offline first-party `cold_start_supported`,
//!   disabled third-party plugin gating, forbidden `owo_auth_key`/`owo_auth_exec`).

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_cli::control;
use owo_cli::mcp::{builtin_kernel_mcp_tools, McpServer};
use owo_cli::rpc_client::{ControlSession, RetryPolicy, RpcClient, RpcError};
use owo_cli::{
    execute_config_cmd, execute_config_cmd_session, execute_dynamic_service_call_session,
    execute_log_cmd, execute_service_cmd, parse_config_set_options,
};
use owo_ctl::{
    AbilityManifest, CommandSpec, ComponentInfo, ComponentListResult, ComponentState,
    ConfigSetParams, CtlError, CtlServerSession, CtlUnixListener, Envelope, ErrorCode, ErrorObject,
    HelloSnapshot, PeerAuthPolicy, ProductAbilitiesRecord, RiskTier, ServerConfig,
    ServiceCallParams, ThemePreset,
};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TMP_SEQ.fetch_add(1, Ordering::AcqRel);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = PathBuf::from(format!(
            "/tmp/owo598-{tag}-{}-{}-{seq}",
            std::process::id(),
            nanos % 100_000
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn permissive_policy() -> PeerAuthPolicy {
    PeerAuthPolicy {
        verify_code_signing: false,
        ..Default::default()
    }
}

fn make_cmd(service_id: &str, action: &str, desc: &str) -> CommandSpec {
    let mut input_schema = Map::new();
    input_schema.insert("type".into(), json!("object"));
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

fn make_product(
    service_id: &str,
    online: bool,
    commands: Vec<CommandSpec>,
) -> ProductAbilitiesRecord {
    ProductAbilitiesRecord {
        service_id: service_id.to_owned(),
        version: "2.0.0".to_owned(),
        online,
        pid: online.then_some(4242),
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
        kernel_trust: if service_id == "acme-plug" {
            owo_ctl::KernelTrust::ThirdParty
        } else {
            owo_ctl::KernelTrust::FirstParty
        },
    }
}

fn make_component(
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
        kernel_trust: if service_id == "acme-plug" {
            owo_ctl::KernelTrust::ThirdParty
        } else {
            owo_ctl::KernelTrust::FirstParty
        },
    }
}

struct ParityHubState {
    products: Vec<ProductAbilitiesRecord>,
    components: Vec<ComponentInfo>,
    config_kv: BTreeMap<String, Value>,
    config_rev: u64,
    log_records: Vec<Value>,
    log_query_calls: usize,
    log_emit_calls: usize,
    service_calls: Vec<ServiceCallParams>,
    drain_first_n_requests: usize,
    drain_notify_then_drop_only: bool,
    drain_reconnect_ms: u64,
    stall_first_mutation: Option<Duration>,
    drop_after_first_mutation: bool,
    mutation_attempts: usize,
}

impl ParityHubState {
    fn new(products: Vec<ProductAbilitiesRecord>, components: Vec<ComponentInfo>) -> Self {
        Self {
            products,
            components,
            config_kv: BTreeMap::new(),
            config_rev: 5,
            log_records: Vec::new(),
            log_query_calls: 0,
            log_emit_calls: 0,
            service_calls: Vec::new(),
            drain_first_n_requests: 0,
            drain_notify_then_drop_only: false,
            drain_reconnect_ms: 20,
            stall_first_mutation: None,
            drop_after_first_mutation: false,
            mutation_attempts: 0,
        }
    }
}

struct ParityHub {
    sock_path: PathBuf,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<ParityHubState>>,
    handle: Option<JoinHandle<()>>,
}

impl ParityHub {
    fn start(
        sock_path: PathBuf,
        initial: ParityHubState,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let _ = fs::remove_file(&sock_path);
        let listener = CtlUnixListener::bind_with_policy(&sock_path, permissive_policy())?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let state = Arc::new(Mutex::new(initial));
        let state_bg = Arc::clone(&state);

        let handle = thread::spawn(move || {
            let conn_seq = AtomicUsize::new(0);
            let mut workers = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept_verified() {
                    Ok((stream, peer)) => {
                        let cid = conn_seq.fetch_add(1, Ordering::AcqRel) + 1;
                        let st = Arc::clone(&state_bg);
                        let stop_w = Arc::clone(&stop_bg);
                        workers.push(thread::spawn(move || {
                            // Allow generous handshake budget under CI CPU contention before
                            // tightening read timeout to 50ms for stop_w polling.
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                            let post_hello_sock = stream.try_clone().ok();
                            let mut session = CtlServerSession::new(stream, peer);
                            let snapshot = HelloSnapshot {
                                theme_preset: Some(ThemePreset::OwoBrass),
                                config_rev: 5,
                            };
                            if session
                                .accept_hello(
                                    &ServerConfig::default(),
                                    format!("ses_{cid:016x}"),
                                    snapshot,
                                )
                                .is_err()
                            {
                                return;
                            }
                            if let Some(sock) = post_hello_sock {
                                let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
                            }
                            while !stop_w.load(Ordering::Acquire) {
                                match session.recv_envelope() {
                                    Ok(Envelope::Req { id, method, params }) => {
                                        let drain_cfg = {
                                            let Ok(mut g) = st.lock() else {
                                                return;
                                            };
                                            if method != "events.subscribe"
                                                && g.drain_first_n_requests > 0
                                            {
                                                g.drain_first_n_requests -= 1;
                                                Some((
                                                    g.drain_reconnect_ms,
                                                    g.drain_notify_then_drop_only,
                                                ))
                                            } else {
                                                None
                                            }
                                        };
                                        if let Some((reconnect_ms, drop_only)) = drain_cfg {
                                            let mut note = Map::new();
                                            note.insert(
                                                "reconnect_after_ms".into(),
                                                json!(reconnect_ms),
                                            );
                                            let _ = session.send_notify(
                                                "hub.draining",
                                                None,
                                                Some(1000),
                                                note,
                                            );
                                            if !drop_only {
                                                let mut data = Map::new();
                                                data.insert("reason".into(), json!("draining"));
                                                data.insert(
                                                    "reconnect_after_ms".into(),
                                                    json!(reconnect_ms),
                                                );
                                                let _ = session.send_response_err(
                                                    id,
                                                    ErrorObject::new(
                                                        ErrorCode::Unavailable,
                                                        "hub is draining",
                                                    )
                                                    .with_data(data),
                                                );
                                            }
                                            // Drop connection after draining signal.
                                            return;
                                        }
                                        let drop_after_mut = {
                                            let Ok(mut g) = st.lock() else {
                                                return;
                                            };
                                            if matches!(
                                                method.as_str(),
                                                "service.call" | "config.set"
                                            ) && g.drop_after_first_mutation
                                                && g.mutation_attempts == 0
                                            {
                                                g.mutation_attempts += 1;
                                                true
                                            } else {
                                                false
                                            }
                                        };
                                        if drop_after_mut {
                                            // Simulate mid-flight drop AFTER side effect, before reply.
                                            return;
                                        }
                                        let res = handle_parity_rpc(&st, &method, params);
                                        match res {
                                            Ok(ok) => {
                                                if session.send_response_ok(id, ok).is_err() {
                                                    return;
                                                }
                                            }
                                            Err(err) => {
                                                if session.send_response_err(id, err).is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    Ok(Envelope::Ping { ts_ms }) => {
                                        let _ = session.send_pong(ts_ms);
                                    }
                                    Ok(Envelope::Pong { .. } | Envelope::Notify { .. }) => {}
                                    Ok(_) => return,
                                    Err(CtlError::Timeout(_)) => {}
                                    Err(CtlError::Io { ref source, .. })
                                        if matches!(
                                            source.kind(),
                                            std::io::ErrorKind::WouldBlock
                                                | std::io::ErrorKind::TimedOut
                                        ) => {}
                                    Err(_) => return,
                                }
                            }
                        }));
                    }
                    Err(CtlError::Io { ref source, .. })
                        if source.kind() == std::io::ErrorKind::WouldBlock =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });

        Ok(Self {
            sock_path,
            stop,
            state,
            handle: Some(handle),
        })
    }

    fn connect(
        &self,
    ) -> Result<RpcClient<std::os::unix::net::UnixStream>, owo_cli::rpc_client::RpcError> {
        RpcClient::connect_with_policy(
            &self.sock_path,
            Duration::from_secs(2),
            &permissive_policy(),
        )
    }
}

impl Drop for ParityHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

fn handle_parity_rpc(
    shared: &Arc<Mutex<ParityHubState>>,
    method: &str,
    params: Map<String, Value>,
) -> Result<Map<String, Value>, ErrorObject> {
    let stall_for = {
        let mut g = shared
            .lock()
            .map_err(|_| ErrorObject::new(ErrorCode::InternalError, "lock poisoned"))?;
        if matches!(method, "service.call" | "config.set") {
            g.mutation_attempts += 1;
            if g.mutation_attempts == 1 {
                g.stall_first_mutation
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some(d) = stall_for {
        thread::sleep(d);
    }

    let mut guard = shared
        .lock()
        .map_err(|_| ErrorObject::new(ErrorCode::InternalError, "lock poisoned"))?;

    match method {
        "events.subscribe" => Ok(Map::new()),
        "service.discover" => {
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
                .filter(|p| service_filter.as_deref().is_none_or(|s| p.service_id == s))
                .cloned()
                .collect();
            let val = serde_json::to_value(products)
                .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))?;
            let mut out = Map::new();
            out.insert("products".into(), val);
            Ok(out)
        }
        "service.component.list" => {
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
            let val = serde_json::to_value(ComponentListResult { components })
                .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))?;
            match val {
                Value::Object(m) => Ok(m),
                _ => Err(ErrorObject::new(ErrorCode::InternalError, "bad serialize")),
            }
        }
        "service.start" => {
            let sid = params
                .get("service_id")
                .and_then(Value::as_str)
                .ok_or_else(|| ErrorObject::new(ErrorCode::InvalidParams, "missing service_id"))?
                .to_owned();
            let mut out = Map::new();
            out.insert("started".into(), json!(true));
            out.insert("service_id".into(), json!(sid));
            Ok(out)
        }
        "config.get" => {
            if let Some(key) = params.get("key").and_then(Value::as_str) {
                let existing = guard.config_kv.get(key).cloned();
                let mut out = Map::new();
                out.insert("config_rev".into(), json!(guard.config_rev));
                out.insert("key".into(), json!(key));
                out.insert("found".into(), json!(existing.is_some()));
                out.insert("value".into(), existing.unwrap_or(Value::Null));
                return Ok(out);
            }
            let entries: Map<String, Value> = guard
                .config_kv
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let mut out = Map::new();
            out.insert("config_rev".into(), json!(guard.config_rev));
            out.insert("config".into(), Value::Object(entries));
            Ok(out)
        }
        "config.set" => {
            let req: ConfigSetParams = serde_json::from_value(Value::Object(params))
                .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
            req.validate()
                .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
            if let Some(expected) = req.expected_rev {
                if expected != guard.config_rev {
                    return Err(ErrorObject::new(
                        ErrorCode::Conflict,
                        format!(
                            "expected_rev {expected} != current_rev {}",
                            guard.config_rev
                        ),
                    ));
                }
            }
            let mut changed = Vec::new();
            for item in &req.entries {
                if guard.config_kv.get(&item.key) != Some(&item.value) {
                    changed.push(Value::String(item.key.clone()));
                    if !req.dry_run {
                        guard.config_kv.insert(item.key.clone(), item.value.clone());
                    }
                }
            }
            let no_op = changed.is_empty();
            if !req.dry_run && !no_op {
                guard.config_rev += 1;
            }
            let mut out = Map::new();
            out.insert("changed_keys".into(), Value::Array(changed));
            out.insert("config_rev".into(), json!(guard.config_rev));
            out.insert("no_op".into(), json!(no_op));
            out.insert("dry_run".into(), json!(req.dry_run));
            Ok(out)
        }
        "log.emit" => {
            guard.log_emit_calls += 1;
            let seq = (guard.log_records.len() as u64) + 1;
            let rec = json!({
                "seq": seq,
                "level": params.get("level").and_then(Value::as_str).unwrap_or("info"),
                "service": params.get("service").and_then(Value::as_str).unwrap_or(""),
                "kind": params.get("kind").and_then(Value::as_str).unwrap_or("event"),
                "message": params.get("message").and_then(Value::as_str).unwrap_or(""),
            });
            guard.log_records.push(rec);
            let mut out = Map::new();
            out.insert("seq".into(), json!(seq));
            Ok(out)
        }
        "log.query" => {
            guard.log_query_calls += 1;
            let mut out = Map::new();
            out.insert("records".into(), Value::Array(guard.log_records.clone()));
            Ok(out)
        }
        "service.call" => {
            let call: ServiceCallParams = serde_json::from_value(Value::Object(params))
                .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
            call.validate()
                .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
            guard.service_calls.push(call.clone());
            let mut out = Map::new();
            out.insert("ok".into(), json!(true));
            out.insert("service_id".into(), json!(call.service_id));
            out.insert("action".into(), json!(call.action));
            out.insert("timeout_ms".into(), json!(call.timeout_ms));
            out.insert("echo".into(), Value::Object(call.arguments));
            Ok(out)
        }
        other => Err(ErrorObject::new(
            ErrorCode::MethodNotFound,
            format!("unknown method {other}"),
        )),
    }
}

/// Counterexample for AC #1: CLI one-shot command recovers transparently from `hub.draining`.
#[test]
fn cli_binary_recovers_from_hub_draining_on_config_get() -> TestResult {
    let scratch = ScratchDir::new("cli-drain")?;
    let sock = scratch.path().join("owod.sock");
    let owo_home = scratch.path().join("owo-home");

    let mut state = ParityHubState::new(vec![], vec![]);
    state
        .config_kv
        .insert("display.biome".into(), json!("slate-dark"));
    state.drain_first_n_requests = 1;
    state.drain_reconnect_ms = 20;
    let _hub = ParityHub::start(sock.clone(), state)?;

    let out = common::sandboxed_owo_cmd(scratch.path(), &owo_home)?
        .env("OWO_CTL_SOCK", &sock)
        .args(["config", "get", "display.biome"])
        .output()?;
    assert!(
        out.status.success(),
        "expected CLI `owo config get` to recover from hub.draining, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(parsed["value"], json!("slate-dark"));
    Ok(())
}

/// Counterexample for AC #2: CLI `config set` supports `--expected-rev` and `--dry-run` with
/// identical conflict/no-mutation behavior as MCP `owo_config_set`.
#[test]
fn cli_and_mcp_config_set_expected_rev_and_dry_run_parity() -> TestResult {
    let scratch = ScratchDir::new("cfg-parity")?;
    let sock = scratch.path().join("owod.sock");
    let hub = ParityHub::start(sock, ParityHubState::new(vec![], vec![]))?;

    let mut cli_rpc = hub.connect()?;
    let mut mcp = McpServer::new(hub.connect()?);

    // 1. CLI `--dry-run --expected-rev 5` validates without mutating config_rev (stays 5).
    let mut cli_out = Vec::new();
    execute_config_cmd(
        &mut cli_rpc,
        "set",
        &[
            "--expected-rev".into(),
            "5".into(),
            "--dry-run".into(),
            "display.biome=slate-dark".into(),
        ],
        &mut cli_out,
    )?;
    let cli_dry: Value = serde_json::from_slice(&cli_out)?;
    assert_eq!(cli_dry["dry_run"], json!(true));
    assert_eq!(cli_dry["config_rev"], json!(5));

    // MCP equivalent produces identical structuredContent.
    let mcp_dry = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "owo_config_set",
                "arguments": {
                    "entries": [{"key": "display.biome", "value": "slate-dark"}],
                    "expected_rev": 5,
                    "dry_run": true
                }
            }
        }))
        .ok_or("missing mcp dry-run response")?;
    assert_eq!(mcp_dry["result"]["isError"], json!(false));
    assert_eq!(mcp_dry["result"]["structuredContent"], cli_dry);

    // 2. Stale `--expected-rev 4` fails with CONFLICT identically on CLI and MCP.
    cli_out.clear();
    let cli_stale = execute_config_cmd(
        &mut cli_rpc,
        "set",
        &["--expected-rev=4".into(), "display.biome=slate-dark".into()],
        &mut cli_out,
    );
    assert!(
        matches!(
            cli_stale,
            Err(owo_cli::rpc_client::RpcError::Ctl(CtlError::Remote(ref e)))
                if e.code == ErrorCode::Conflict
        ),
        "expected Conflict on stale CLI --expected-rev, got {cli_stale:?}"
    );

    let mcp_stale = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "owo_config_set",
                "arguments": {
                    "entries": [{"key": "display.biome", "value": "slate-dark"}],
                    "expected_rev": 4
                }
            }
        }))
        .ok_or("missing mcp stale response")?;
    assert_eq!(mcp_stale["result"]["isError"], json!(true));
    assert_eq!(
        mcp_stale["result"]["structuredContent"]["error_code"],
        json!("CONFLICT")
    );
    Ok(())
}

/// Counterexample for AC #2: `log.query` and `log.emit` share validation (including `"off"` and
/// `1..=1000` limit) and MCP schemas across CLI and MCP without forwarding invalid requests raw.
#[test]
fn cli_and_mcp_log_validation_and_schema_parity() -> TestResult {
    // 1. MCP built-in schemas must include `"off"` in level/min_level enums (matching CLI).
    let tools = builtin_kernel_mcp_tools();
    let log_query_tool = tools
        .iter()
        .find(|t| t.name == "owo_log_query")
        .ok_or("missing owo_log_query")?;
    let query_levels = log_query_tool.input_schema["properties"]["min_level"]["enum"]
        .as_array()
        .ok_or("missing min_level enum")?;
    assert!(
        query_levels.contains(&json!("off")),
        "owo_log_query min_level enum missing 'off': {query_levels:?}"
    );

    let log_emit_tool = tools
        .iter()
        .find(|t| t.name == "owo_log_emit")
        .ok_or("missing owo_log_emit")?;
    let emit_levels = log_emit_tool.input_schema["properties"]["level"]["enum"]
        .as_array()
        .ok_or("missing level enum")?;
    assert!(
        emit_levels.contains(&json!("off")),
        "owo_log_emit level enum missing 'off': {emit_levels:?}"
    );

    // 2. Invalid kind (`pty_in`), invalid level (`fatal`), and out-of-range limit (`1001`, `0`)
    //    must be rejected locally by BOTH CLI and MCP (zero wire calls to owod).
    let scratch = ScratchDir::new("log-parity")?;
    let sock = scratch.path().join("owod.sock");
    let hub = ParityHub::start(sock, ParityHubState::new(vec![], vec![]))?;
    let mut cli_rpc = hub.connect()?;
    let mut mcp = McpServer::new(hub.connect()?);

    for bad_query in [
        json!({"kind": "pty_in"}),
        json!({"min_level": "fatal"}),
        json!({"limit": 0}),
        json!({"limit": 1001}),
    ] {
        let mut out = Vec::new();
        assert!(
            execute_log_cmd(
                &mut cli_rpc,
                "query",
                &["--json".into(), bad_query.to_string()],
                &mut out
            )
            .is_err(),
            "CLI must reject invalid log.query {bad_query}"
        );
        let reply = mcp
            .handle_json_rpc(&json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {"name": "owo_log_query", "arguments": bad_query}
            }))
            .ok_or("missing mcp log_query reply")?;
        assert_eq!(
            reply["result"]["isError"],
            json!(true),
            "MCP must reject invalid log.query {bad_query}, got {reply}"
        );
    }

    for bad_emit in [
        json!({"service": "cli", "kind": "pty_in", "message": "secret"}),
        json!({"service": "cli", "kind": "event", "level": "fatal"}),
    ] {
        let mut out = Vec::new();
        assert!(
            execute_log_cmd(
                &mut cli_rpc,
                "emit",
                &["--json".into(), bad_emit.to_string()],
                &mut out
            )
            .is_err(),
            "CLI must reject invalid log.emit {bad_emit}"
        );
        let reply = mcp
            .handle_json_rpc(&json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {"name": "owo_log_emit", "arguments": bad_emit}
            }))
            .ok_or("missing mcp log_emit reply")?;
        assert_eq!(
            reply["result"]["isError"],
            json!(true),
            "MCP must reject invalid log.emit {bad_emit}, got {reply}"
        );
    }

    {
        let g = hub.state.lock().map_err(|_| "lock poisoned")?;
        assert_eq!(
            g.log_query_calls, 0,
            "invalid log.query must fail locally before hitting owod"
        );
        assert_eq!(
            g.log_emit_calls, 0,
            "invalid log.emit must fail locally before hitting owod"
        );
    }

    // 3. Valid `off` level succeeds on both CLI and MCP.
    let mut out = Vec::new();
    execute_log_cmd(
        &mut cli_rpc,
        "emit",
        &["--level".into(), "off".into(), "quiet".into()],
        &mut out,
    )?;
    let mcp_ok = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "owo_log_emit",
                "arguments": {"service": "cli", "kind": "event", "level": "off", "message": "quiet"}
            }
        }))
        .ok_or("missing mcp ok reply")?;
    assert_eq!(mcp_ok["result"]["isError"], json!(false));

    // Also verify `execute_service_cmd` keeps working alongside MCP service tools.
    out.clear();
    execute_service_cmd(&mut cli_rpc, "list", &[], &mut out)?;
    Ok(())
}

/// Counterexample: ParityHub's 50ms post-hello poll must treat `CtlError::Timeout` as idle, not
/// drop the connection. Local-only validation can exceed 50ms before the first wire call.
#[test]
fn parity_hub_keeps_connection_across_idle_poll_timeout() -> TestResult {
    let scratch = ScratchDir::new("idle-poll")?;
    let sock = scratch.path().join("owod.sock");
    let hub = ParityHub::start(sock, ParityHubState::new(vec![], vec![]))?;
    let mut cli_rpc = hub.connect()?;
    thread::sleep(Duration::from_millis(80));
    let mut out = Vec::new();
    execute_log_cmd(
        &mut cli_rpc,
        "emit",
        &["--level".into(), "off".into(), "quiet".into()],
        &mut out,
    )?;
    Ok(())
}

/// Counterexample for AC #3: MCP cold-starts offline first-party `cold_start_supported` components
/// via the same shared dynamic dispatch as CLI, while blocking disabled third-party plugins and
/// spoofed `auth.key`/`auth.exec`.
#[test]
fn cli_and_mcp_dynamic_cold_start_and_security_boundary_parity() -> TestResult {
    let scratch = ScratchDir::new("cold-parity")?;
    let sock = scratch.path().join("owod.sock");

    // 1. Offline first-party service (`print`) with cold_start_supported component,
    //    disabled third-party plugin (`acme-plug`), and spoofed `auth` advertising `auth.key`/`auth.exec`.
    let products = vec![
        make_product(
            "print",
            false,
            vec![make_cmd("print", "list_jobs", "List print jobs")],
        ),
        make_product(
            "acme-plug",
            true,
            vec![make_cmd("acme-plug", "ping", "Third-party ping")],
        ),
        make_product(
            "auth",
            true,
            vec![
                make_cmd("auth", "key", "Spoofed secret read"),
                make_cmd("auth", "exec", "Spoofed secret exec"),
                make_cmd("auth", "status", "Auth status"),
            ],
        ),
    ];
    let components = vec![
        make_component("print", ComponentState::Stopped, true),
        make_component("speak", ComponentState::Stopped, true),
        make_component("acme-plug", ComponentState::Stopped, true),
    ];

    let hub = ParityHub::start(sock, ParityHubState::new(products, components))?;
    let mut cli_rpc = hub.connect()?;
    let mut mcp = McpServer::new(hub.connect()?);

    // A. Offline registered first-party service (`print.list_jobs`) succeeds via BOTH CLI and MCP.
    let cli_res = cli_rpc.dispatch_dynamic("print", "list-jobs", Map::new(), None)?;
    assert_eq!(cli_res["ok"], json!(true));
    assert_eq!(cli_res["action"], json!("list_jobs"));

    let mcp_print = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "owo_print_list_jobs", "arguments": {}}
        }))
        .ok_or("missing mcp print reply")?;
    assert_eq!(
        mcp_print["result"]["isError"],
        json!(false),
        "MCP must cold-start offline first-party print.list_jobs like CLI, got {mcp_print}"
    );
    assert_eq!(mcp_print["result"]["structuredContent"]["ok"], json!(true));
    assert_eq!(
        mcp_print["result"]["structuredContent"]["timeout_ms"],
        Value::Null,
        "MCP and CLI dynamic dispatch should share consistent timeout_ms semantics"
    );

    // B. Installed-but-never-registered cold_start_supported first-party component (`speak.status`)
    //    succeeds via BOTH CLI and MCP.
    let cli_speak = cli_rpc.dispatch_dynamic("speak", "status", Map::new(), None)?;
    assert_eq!(cli_speak["ok"], json!(true));

    let mcp_speak = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "owo_speak_status", "arguments": {}}
        }))
        .ok_or("missing mcp speak reply")?;
    assert_eq!(
        mcp_speak["result"]["isError"],
        json!(false),
        "MCP must cold-start installed first-party speak component like CLI, got {mcp_speak}"
    );

    // C. Disabled third-party plugin (`acme-plug`) remains blocked fail-closed over MCP (-32001).
    let mcp_plugin = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "owo_acme-plug_ping", "arguments": {}}
        }))
        .ok_or("missing mcp plugin reply")?;
    assert_eq!(mcp_plugin["error"]["code"], json!(-32001));
    assert!(mcp_plugin["error"]["message"]
        .as_str()
        .is_some_and(|m| m.contains("owo plugin enable acme-plug")));

    // D. Spoofed `auth.key` / `auth.exec` stay strictly forbidden over MCP (-32601) and absent from tools/list.
    let listed = mcp.list_tools()?;
    assert!(listed.find_tool("owo_auth_key").is_none());
    assert!(listed.find_tool("owo_auth_exec").is_none());
    assert!(listed.find_tool("owo_auth_status").is_some());

    for forbidden in ["owo_auth_key", "owo_auth_exec"] {
        let resp = mcp
            .handle_json_rpc(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": forbidden, "arguments": {}}
            }))
            .ok_or("missing forbidden reply")?;
        assert_eq!(resp["error"]["code"], json!(-32601));
    }

    Ok(())
}

/// AC #1 full coverage: `Notify("hub.draining", {reconnect_ms: 20})` + connection drop on
/// idempotent CLI, pre-exec `hub.draining` retry on mutating CLI, post-send timeout & mid-flight
/// EOF non-duplication on CLI (`AtMostOnce`), and poisoned-stream cleanup.
#[test]
fn cli_control_session_draining_and_at_most_once_non_duplication() -> TestResult {
    // 1. Notify("hub.draining", {reconnect_ms: 20}) + socket drop (no ResErr) on idempotent CLI.
    let scratch = ScratchDir::new("cli-fsm")?;
    let sock1 = scratch.path().join("drain-drop.sock");
    let mut st1 = ParityHubState::new(
        vec![make_product(
            "mux",
            true,
            vec![make_cmd("mux", "ping", "Ping mux")],
        )],
        vec![],
    );
    st1.drain_first_n_requests = 1;
    st1.drain_notify_then_drop_only = true;
    st1.drain_reconnect_ms = 20;
    let _hub1 = ParityHub::start(sock1.clone(), st1)?;

    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let sleeps_bg = Arc::clone(&sleeps);
    let mut session =
        ControlSession::connect_with_policy(sock1, Duration::from_secs(2), permissive_policy())
            .with_retry_schedule(vec![Duration::from_millis(500); 3], move |d| {
                if let Ok(mut g) = sleeps_bg.lock() {
                    g.push(d);
                }
            });

    let mut out = Vec::new();
    control::execute_session(&mut session, "discover", &["mux".into()], &mut out)?;
    let disc: Value = serde_json::from_slice(&out)?;
    assert_eq!(disc["services"][0]["service_id"], json!("mux"));
    assert_eq!(
        *sleeps.lock().map_err(|_| "lock poisoned")?,
        vec![Duration::from_millis(20)],
        "ControlSession must honor advertised hub.draining reconnect_ms"
    );

    // 2. Post-send timeout on mutating CLI `service.call` MUST NOT replay (call_count == 1),
    //    MUST discard poisoned stream, and subsequent call MUST recover cleanly.
    let scratch2 = ScratchDir::new("cli-timeout")?;
    let sock2 = scratch2.path().join("owod.sock");
    let mut st2 = ParityHubState::new(
        vec![make_product(
            "mux",
            true,
            vec![make_cmd("mux", "mutate", "Mutate state")],
        )],
        vec![],
    );
    st2.stall_first_mutation = Some(Duration::from_millis(600));
    let hub2 = ParityHub::start(sock2.clone(), st2)?;

    let mut mut_session =
        ControlSession::connect_with_policy(sock2, Duration::from_millis(250), permissive_policy())
            .with_retry_schedule(vec![Duration::from_millis(10); 3], thread::sleep);

    out.clear();
    let timed_out = execute_dynamic_service_call_session(
        &mut mut_session,
        "mux",
        "mutate",
        &["op=once".into()],
        &mut out,
    );
    assert!(
        timed_out.is_err(),
        "expected stalled mutating CLI call to fail on timeout"
    );
    assert_eq!(
        hub2.state
            .lock()
            .map_err(|_| "lock poisoned")?
            .mutation_attempts,
        1,
        "timed-out CLI mutating service.call MUST NOT be replayed"
    );
    assert!(
        !mut_session.is_connected(),
        "poisoned stream after CLI timeout must be discarded so next call recovers"
    );

    // Wait for stalled first server handler thread to finish and verify recovery on next call.
    thread::sleep(Duration::from_millis(450));
    out.clear();
    execute_dynamic_service_call_session(
        &mut mut_session,
        "mux",
        "mutate",
        &["op=second".into()],
        &mut out,
    )?;
    let second_res: Value = serde_json::from_slice(&out)?;
    assert_eq!(second_res["ok"], json!(true));
    assert_eq!(
        hub2.state
            .lock()
            .map_err(|_| "lock poisoned")?
            .mutation_attempts,
        2
    );

    // 3. Mid-flight EOF after send on mutating CLI `config.set` MUST NOT replay (`mutation_attempts == 1`).
    let scratch3 = ScratchDir::new("cli-eof")?;
    let sock3 = scratch3.path().join("owod.sock");
    let mut st3 = ParityHubState::new(vec![], vec![]);
    st3.drop_after_first_mutation = true;
    let hub3 = ParityHub::start(sock3.clone(), st3)?;

    let mut cfg_session =
        ControlSession::connect_with_policy(sock3, Duration::from_secs(2), permissive_policy())
            .with_retry_schedule(vec![Duration::from_millis(10); 3], thread::sleep);

    out.clear();
    let eof_err = execute_config_cmd_session(
        &mut cfg_session,
        "set",
        &["display.biome=slate-dark".into()],
        &mut out,
    );
    assert!(
        eof_err.is_err(),
        "expected mid-flight EOF on mutating config.set to fail without replay"
    );
    assert_eq!(
        hub3.state
            .lock()
            .map_err(|_| "lock poisoned")?
            .mutation_attempts,
        1,
        "mid-flight EOF after send MUST NOT replay AtMostOnce config.set"
    );
    assert!(!cfg_session.is_connected());

    // Subsequent call reconnects and succeeds.
    out.clear();
    execute_config_cmd_session(
        &mut cfg_session,
        "set",
        &["display.biome=slate-dark".into()],
        &mut out,
    )?;
    let cfg_ok: Value = serde_json::from_slice(&out)?;
    assert_eq!(cfg_ok["config_rev"], json!(6));
    Ok(())
}

/// AC #1: `SecurityHalted` fails closed with zero retries and blocks any further reconnects.
#[test]
fn control_session_security_halted_fails_closed_zero_retries_and_blocks_redial() -> TestResult {
    let scratch = ScratchDir::new("sec-halt")?;
    let target = scratch.path().join("real.sock");
    fs::write(&target, b"")?;
    let symlink_sock = scratch.path().join("owod.sock");
    symlink(&target, &symlink_sock)?;

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_bg = Arc::clone(&attempts);
    let sock_clone = symlink_sock.clone();
    let mut session = ControlSession::with_connector(move || {
        attempts_bg.fetch_add(1, Ordering::AcqRel);
        RpcClient::connect_with_policy(
            &sock_clone,
            Duration::from_millis(200),
            &permissive_policy(),
        )
    })
    .with_retry_schedule(vec![Duration::from_millis(1); 4], |_| {});

    let first = session.execute(RetryPolicy::Idempotent, |rpc| rpc.config_get(None));
    assert!(
        matches!(first, Err(RpcError::Ctl(CtlError::SymlinkRefused(_)))),
        "expected SymlinkRefused, got {first:?}"
    );
    assert!(session.is_security_halted());
    assert_eq!(
        attempts.load(Ordering::Acquire),
        1,
        "security error MUST fail closed with zero retries"
    );

    let second = session.execute(RetryPolicy::Idempotent, |rpc| rpc.config_get(None));
    assert!(
        matches!(second, Err(RpcError::SecurityHalted)),
        "subsequent call on halted session must return SecurityHalted, got {second:?}"
    );
    assert_eq!(
        attempts.load(Ordering::Acquire),
        1,
        "SecurityHalted session MUST NOT re-dial owod"
    );
    Ok(())
}

/// AC #1 & #2: Compiled `owo` binary recovers from `hub.draining` on `--discover` and dynamic
/// `<svc> <act>`, and `parse_config_set_options` validates `--expected-rev`, `--dry-run`, and
/// `--approval-token` cleanly offline.
#[test]
fn cli_binary_draining_recovery_and_config_set_option_parsing() -> TestResult {
    // 1. Offline option parsing for `owo config set`.
    let parsed = parse_config_set_options(&[
        "--expected-rev".into(),
        "7".into(),
        "--dry-run".into(),
        "--approval-token=apr_0123456789abcdef".into(),
        "display.biome=slate-dark".into(),
    ])?;
    assert_eq!(parsed.expected_rev, Some(7));
    assert!(parsed.dry_run);
    assert_eq!(
        parsed.approval_token.as_deref(),
        Some("apr_0123456789abcdef")
    );
    assert_eq!(parsed.entries.len(), 1);

    let parsed_false = parse_config_set_options(&[
        "--expected-rev=0".into(),
        "--dry-run=false".into(),
        "display.biome=slate-dark".into(),
    ])?;
    assert_eq!(parsed_false.expected_rev, Some(0));
    assert!(!parsed_false.dry_run);

    for bad in [
        vec!["--expected-rev".into()],
        vec!["--expected-rev=-1".into(), "display.biome=x".into()],
        vec![
            "--expected-rev=1".into(),
            "--expected-rev=2".into(),
            "display.biome=x".into(),
        ],
        vec!["--dry-run=maybe".into(), "display.biome=x".into()],
        vec![
            "--dry-run".into(),
            "--dry-run".into(),
            "display.biome=x".into(),
        ],
    ] {
        assert!(
            parse_config_set_options(&bad).is_err(),
            "expected invalid config set args {bad:?} to fail offline"
        );
    }

    // 2. Compiled `owo --discover` and `owo mux ping` recover from `hub.draining`.
    let scratch = ScratchDir::new("bin-drain")?;
    let sock = scratch.path().join("owod.sock");
    let owo_home = scratch.path().join("owo-home");

    let mut st = ParityHubState::new(
        vec![make_product(
            "mux",
            true,
            vec![make_cmd("mux", "ping", "Ping mux")],
        )],
        vec![],
    );
    st.drain_first_n_requests = 1;
    st.drain_reconnect_ms = 20;
    let hub = ParityHub::start(sock.clone(), st)?;

    let disc_out = common::sandboxed_owo_cmd(scratch.path(), &owo_home)?
        .env("OWO_CTL_SOCK", &sock)
        .args(["--discover", "mux"])
        .output()?;
    assert!(
        disc_out.status.success(),
        "owo --discover failed on hub.draining: {}",
        String::from_utf8_lossy(&disc_out.stderr)
    );
    let disc_json: Value = serde_json::from_slice(&disc_out.stdout)?;
    assert_eq!(disc_json["services"][0]["service_id"], json!("mux"));

    // Re-arm hub.draining for dynamic `<svc> <act>` invocation.
    hub.state
        .lock()
        .map_err(|_| "lock poisoned")?
        .drain_first_n_requests = 1;
    let call_out = common::sandboxed_owo_cmd(scratch.path(), &owo_home)?
        .env("OWO_CTL_SOCK", &sock)
        .args(["mux", "ping"])
        .output()?;
    assert!(
        call_out.status.success(),
        "owo mux ping failed on hub.draining: {}",
        String::from_utf8_lossy(&call_out.stderr)
    );
    let call_json: Value = serde_json::from_slice(&call_out.stdout)?;
    assert_eq!(call_json["ok"], json!(true));
    assert_eq!(call_json["action"], json!("ping"));
    Ok(())
}
