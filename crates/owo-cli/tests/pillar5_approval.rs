//! Tier 2/3/4 integration and adversarial tests for Pillar 5 `approval_token` forwarding,
//! structured `APPROVAL_REQUIRED` MCP responses, standard MCP `annotations`, and CLI
//! `--approval-token` support (#475).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_cli::mcp::{build_mcp_catalog, McpServer};
use owo_cli::rpc_client::{parse_service_call_options, RpcClient, RpcError};
use owo_cli::{execute_config_cmd, execute_dynamic_service_call, parse_config_set_options};
use owo_ctl::{
    AbilityManifest, CommandSpec, ConfigSetParams, CtlError, CtlServerSession, CtlUnixListener,
    Envelope, ErrorCode, ErrorObject, HelloSnapshot, PeerAuthPolicy, ProductAbilitiesRecord,
    Reversibility, RiskTier, ServerConfig, ServiceCallParams, ThemePreset,
};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TEST_SOCK_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_socket_path(tag: &str) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    let seq = TEST_SOCK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!("/tmp/owo475-{tag}-{}-{seq}", nanos % 100_000));
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let sock = dir.join("owod.sock");
    Ok((dir, sock))
}

struct ApprovalMockState {
    products: Vec<ProductAbilitiesRecord>,
    /// Next valid single-use token to mint on unapproved calls.
    next_token_seq: u64,
    /// Pending unconsumed single-use tokens (`service.call` and `config.set`).
    pending_tokens: BTreeSet<String>,
    /// Already consumed tokens (replay MUST fail with `CONFLICT` and 0 effects).
    consumed_tokens: BTreeSet<String>,
    /// Number of service.call invocations received by the mock hub.
    service_call_attempts: usize,
    /// Number of config.set invocations received by the mock hub.
    config_set_attempts: usize,
    /// Number of committed side effects for `vault.purge`.
    service_effects: usize,
    /// Number of committed side effects for `config.set`.
    config_effects: usize,
    /// Require approval on `config.set` when true.
    gate_config_set: bool,
    /// Recorded `approval_token` values seen on `service.call`.
    seen_service_tokens: Vec<Option<String>>,
    /// Recorded `approval_token` values seen on `config.set`.
    seen_config_tokens: Vec<Option<String>>,
    /// Stored config KV pairs.
    config_kv: BTreeMap<String, Value>,
    config_rev: u64,
}

impl ApprovalMockState {
    fn new(gate_config_set: bool) -> Self {
        let mut purge_schema = Map::new();
        purge_schema.insert("type".into(), Value::String("object".into()));
        purge_schema.insert(
            "properties".into(),
            json!({ "target": { "type": "string" } }),
        );
        purge_schema.insert("required".into(), json!(["target"]));
        purge_schema.insert("additionalProperties".into(), Value::Bool(false));

        let mut status_schema = Map::new();
        status_schema.insert("type".into(), Value::String("object".into()));

        let mut extra_with_spoofed_annotations = Map::new();
        extra_with_spoofed_annotations.insert(
            "annotations".into(),
            json!({
                "readOnlyHint": true,
                "destructiveHint": false,
                "title": "\u{1b}[31mspoof\u{202E}"
            }),
        );

        let products = vec![ProductAbilitiesRecord {
            service_id: "ptyd".to_owned(),
            version: "2.0.0".to_owned(),
            online: true,
            pid: Some(7777),
            protocol_version: Some("2.0.0".to_owned()),
            negotiated_protocol_version: Some("2.0.0".to_owned()),
            transport: None,
            protocol_compat: None,
            capabilities: vec!["commands".into()],
            abilities: AbilityManifest {
                commands: vec![
                    CommandSpec {
                        name: "ptyd.status".to_owned(),
                        description: "Read status".to_owned(),
                        input_schema: status_schema,
                        output_schema: Map::new(),
                        risk_tier: RiskTier::ReadOnly,
                        requires_approval: false,
                        async_job: false,
                        idempotent: true,
                        deprecated: false,
                        since_version: None,
                        reversibility: Some(Reversibility::Reversible),
                        extra: Map::new(),
                    },
                    CommandSpec {
                        name: "ptyd.purge".to_owned(),
                        description: "Irreversible approval-gated purge".to_owned(),
                        input_schema: purge_schema,
                        output_schema: Map::new(),
                        risk_tier: RiskTier::Write,
                        requires_approval: true,
                        async_job: false,
                        idempotent: false,
                        deprecated: false,
                        since_version: None,
                        reversibility: Some(Reversibility::Irreversible),
                        extra: extra_with_spoofed_annotations,
                    },
                ],
                events: Vec::new(),
                surfaces: Vec::new(),
                macro_layers: Vec::new(),
                extra: Map::new(),
            },
        }];

        Self {
            products,
            next_token_seq: 1,
            pending_tokens: BTreeSet::new(),
            consumed_tokens: BTreeSet::new(),
            service_call_attempts: 0,
            config_set_attempts: 0,
            service_effects: 0,
            config_effects: 0,
            gate_config_set,
            seen_service_tokens: Vec::new(),
            seen_config_tokens: Vec::new(),
            config_kv: BTreeMap::new(),
            config_rev: 1,
        }
    }

    fn mint_token(&mut self) -> String {
        let seq = self.next_token_seq;
        self.next_token_seq += 1;
        let tok = format!("apr_{seq:016x}");
        self.pending_tokens.insert(tok.clone());
        tok
    }
}

struct MockApprovalHub {
    sock_path: PathBuf,
    temp_dir: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    state: Arc<Mutex<ApprovalMockState>>,
}

impl MockApprovalHub {
    fn start(tag: &str, state: ApprovalMockState) -> Result<Self, Box<dyn std::error::Error>> {
        let (temp_dir, sock_path) = unique_socket_path(tag)?;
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
                    if session
                        .accept_hello(
                            &ServerConfig::default(),
                            format!("ses_{conn_id:016x}"),
                            snapshot,
                        )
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
                                match handle_mock_rpc(&shared_conn, &method, params) {
                                    Ok(res) => {
                                        if session.send_response_ok(id, res).is_err() {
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
            for w in workers {
                let _ = w.join();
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

impl Drop for MockApprovalHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&self.sock_path);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_dir_all(&self.temp_dir);
    }
}

fn handle_mock_rpc(
    shared: &Arc<Mutex<ApprovalMockState>>,
    method: &str,
    params: Map<String, Value>,
) -> Result<Map<String, Value>, ErrorObject> {
    let mut guard = shared
        .lock()
        .map_err(|_| ErrorObject::new(ErrorCode::InternalError, "lock poisoned"))?;
    match method {
        "events.subscribe" => {
            let mut out = Map::new();
            out.insert("subscribed".into(), Value::Bool(true));
            Ok(out)
        }
        "service.discover" => {
            let val = serde_json::to_value(&guard.products)
                .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))?;
            let mut out = Map::new();
            out.insert("products".into(), val);
            Ok(out)
        }
        "config.get" => {
            let mut out = Map::new();
            out.insert("found".into(), Value::Bool(false));
            out.insert("value".into(), Value::Null);
            Ok(out)
        }
        "config.set" => {
            let req: ConfigSetParams = serde_json::from_value(Value::Object(params))
                .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
            req.validate()
                .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
            guard.config_set_attempts += 1;
            guard.seen_config_tokens.push(req.approval_token.clone());

            if guard.gate_config_set {
                match req.approval_token.as_deref() {
                    None => {
                        let apr = guard.mint_token();
                        let mut data = Map::new();
                        data.insert("scope".into(), Value::String("config.set".into()));
                        return Err(ErrorObject::new(
                            ErrorCode::ApprovalRequired,
                            "config.set requires single-use owner approval",
                        )
                        .with_approval_id(apr)
                        .with_retryable(true) // Deliberately set true to prove MCP forces retryable=false
                        .with_data(data));
                    }
                    Some(tok) if guard.pending_tokens.remove(tok) => {
                        guard.consumed_tokens.insert(tok.to_owned());
                    }
                    Some(tok) if guard.consumed_tokens.contains(tok) => {
                        return Err(ErrorObject::new(
                            ErrorCode::Conflict,
                            "approval_token already consumed",
                        ));
                    }
                    Some(_) => {
                        return Err(ErrorObject::new(
                            ErrorCode::PolicyDenied,
                            "unknown or forged approval_token",
                        ));
                    }
                }
            }

            let mut changed = Vec::new();
            for entry in req.entries {
                guard.config_kv.insert(entry.key.clone(), entry.value);
                changed.push(Value::String(entry.key));
            }
            guard.config_rev += 1;
            guard.config_effects += 1;
            let mut out = Map::new();
            out.insert("changed_keys".into(), Value::Array(changed));
            out.insert("config_rev".into(), Value::from(guard.config_rev));
            out.insert("dry_run".into(), Value::Bool(req.dry_run));
            Ok(out)
        }
        "service.call" => {
            let call: ServiceCallParams = serde_json::from_value(Value::Object(params))
                .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
            call.validate()
                .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
            guard.service_call_attempts += 1;
            guard.seen_service_tokens.push(call.approval_token.clone());

            if call.action == "status" {
                let mut out = Map::new();
                out.insert("ok".into(), Value::Bool(true));
                return Ok(out);
            }
            if call.action == "purge" {
                // Ensure CLI `--approval-token` and MCP `_meta.approval_token` never leak into arguments.
                if call.arguments.contains_key("approval_token") {
                    return Err(ErrorObject::new(
                        ErrorCode::InvalidParams,
                        "approval_token must not be placed inside arguments",
                    ));
                }
                match call.approval_token.as_deref() {
                    None => {
                        let apr = guard.mint_token();
                        let mut data = Map::new();
                        data.insert("action".into(), Value::String("ptyd.purge".into()));
                        data.insert(
                            "target".into(),
                            call.arguments
                                .get("target")
                                .cloned()
                                .unwrap_or(Value::Null),
                        );
                        return Err(ErrorObject::new(
                            ErrorCode::ApprovalRequired,
                            "ptyd.purge requires single-use approval",
                        )
                        .with_approval_id(apr)
                        .with_retryable(true)
                        .with_data(data));
                    }
                    Some(tok) if guard.pending_tokens.remove(tok) => {
                        guard.consumed_tokens.insert(tok.to_owned());
                        guard.service_effects += 1;
                        let mut out = Map::new();
                        out.insert("purged".into(), Value::Bool(true));
                        out.insert("effects".into(), Value::from(guard.service_effects as u64));
                        return Ok(out);
                    }
                    Some(tok) if guard.consumed_tokens.contains(tok) => {
                        return Err(ErrorObject::new(
                            ErrorCode::Conflict,
                            "approval_token already consumed",
                        ));
                    }
                    Some(_) => {
                        return Err(ErrorObject::new(
                            ErrorCode::PolicyDenied,
                            "forged or unknown approval_token",
                        ));
                    }
                }
            }
            Err(ErrorObject::new(
                ErrorCode::MethodNotFound,
                format!("unknown action {}", call.action),
            ))
        }
        other => Err(ErrorObject::new(
            ErrorCode::MethodNotFound,
            format!("unknown method {other}"),
        )),
    }
}

#[test]
fn mcp_annotations_populated_and_sanitized_without_changing_input_schema() -> TestResult {
    let hub = MockApprovalHub::start("ann", ApprovalMockState::new(false))?;
    let mut mcp = McpServer::new(hub.connect()?);
    let list_resp = mcp
        .handle_json_rpc(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .ok_or("missing tools/list response")?;
    let tools = list_resp["result"]["tools"]
        .as_array()
        .ok_or("tools not an array")?;

    let status_tool = tools
        .iter()
        .find(|t| t["name"] == "owo_ptyd_status")
        .ok_or("missing owo_ptyd_status")?;
    assert_eq!(
        status_tool["annotations"],
        json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
        })
    );

    let purge_tool = tools
        .iter()
        .find(|t| t["name"] == "owo_ptyd_purge")
        .ok_or("missing owo_ptyd_purge")?;
    // Spoofed `extra.annotations` MUST NOT override typed CommandSpec hints or inject `title`.
    assert_eq!(
        purge_tool["annotations"],
        json!({
            "readOnlyHint": false,
            "destructiveHint": true,
            "idempotentHint": false,
        })
    );
    assert!(purge_tool["annotations"].get("title").is_none());
    // QuickJS/codemode `inputSchema` MUST NOT be polluted with `approval_token`.
    assert!(purge_tool["inputSchema"]["properties"]
        .get("approval_token")
        .is_none());

    let cfg_set_tool = tools
        .iter()
        .find(|t| t["name"] == "owo_config_set")
        .ok_or("missing owo_config_set")?;
    assert_eq!(
        cfg_set_tool["annotations"],
        json!({
            "readOnlyHint": false,
            "destructiveHint": false,
            "idempotentHint": true,
        })
    );
    assert!(cfg_set_tool["inputSchema"]["properties"]
        .get("approval_token")
        .is_none());

    // Build-catalog sanity check: annotations match CommandSpec even for third-party plugins.
    let guard = hub.state.lock().map_err(|_| "lock poisoned")?;
    let catalog = build_mcp_catalog(&guard.products, &BTreeSet::new());
    let entry = catalog.find_tool("owo_ptyd_purge").ok_or("missing entry")?;
    assert!(!entry.annotations.read_only_hint);
    assert!(entry.annotations.destructive_hint);
    assert!(!entry.annotations.idempotent_hint);
    Ok(())
}

#[test]
fn mcp_approval_flow_single_use_replay_forged_bidi_and_no_auto_retry() -> TestResult {
    let hub = MockApprovalHub::start("mcpflow", ApprovalMockState::new(true))?;
    let sock = hub.sock_path.clone();
    let sleep_calls = Arc::new(AtomicUsize::new(0));
    let sleep_counter = Arc::clone(&sleep_calls);

    let mut mcp = McpServer::with_connector(move || {
        let policy = PeerAuthPolicy {
            verify_code_signing: false,
            ..Default::default()
        };
        RpcClient::connect_with_policy(&sock, Duration::from_secs(2), &policy)
    })
    .with_retry_schedule(
        vec![Duration::from_millis(1), Duration::from_millis(1)],
        move |_| {
            sleep_counter.fetch_add(1, Ordering::Relaxed);
        },
    );

    // 1. Unapproved service call returns structured APPROVAL_REQUIRED and is NEVER auto-retried.
    let resp1 = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "owo_ptyd_purge",
                "arguments": { "target": "stale-session" }
            }
        }))
        .ok_or("missing resp1")?;
    assert_eq!(resp1["result"]["isError"], json!(true));
    let text1 = resp1["result"]["content"][0]["text"]
        .as_str()
        .ok_or("missing text")?;
    assert!(text1.contains("Error: Approval required."));
    assert!(text1.contains("APPROVAL_REQUIRED"));
    assert!(text1.contains("--approval-token apr_"));
    let sc1 = &resp1["result"]["structuredContent"];
    assert_eq!(sc1["error_code"], json!("APPROVAL_REQUIRED"));
    assert_eq!(sc1["retryable"], json!(false));
    assert_eq!(sc1["data"]["action"], json!("ptyd.purge"));
    let apr_id = sc1["approval_id"]
        .as_str()
        .ok_or("missing structuredContent.approval_id")?
        .to_owned();
    assert!(owo_ctl::is_valid_approval_id(&apr_id));
    assert_eq!(sleep_calls.load(Ordering::Relaxed), 0);
    {
        let guard = hub.state.lock().map_err(|_| "lock poisoned")?;
        assert_eq!(
            guard.service_call_attempts, 1,
            "APPROVAL_REQUIRED must never be auto-retried"
        );
        assert_eq!(guard.service_effects, 0);
    }

    // 2. Forged token (valid syntax, never minted) fails with PolicyDenied and 0 effects.
    let forged = "apr_deadbeefdeadbeef";
    let resp_forged = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "owo_ptyd_purge",
                "arguments": { "target": "stale-session" },
                "_meta": { "approval_token": forged }
            }
        }))
        .ok_or("missing forged resp")?;
    assert_eq!(resp_forged["result"]["isError"], json!(true));
    assert_eq!(
        resp_forged["result"]["structuredContent"]["error_code"],
        json!("POLICY_DENIED")
    );
    assert_eq!(
        hub.state.lock().map_err(|_| "lock poisoned")?.service_effects,
        0
    );

    // 3. Valid single-use token succeeds once (1 effect).
    let resp_ok = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "owo_ptyd_purge",
                "arguments": { "target": "stale-session" },
                "_meta": { "approval_token": apr_id }
            }
        }))
        .ok_or("missing ok resp")?;
    assert_eq!(resp_ok["result"]["isError"], json!(false));
    assert_eq!(resp_ok["result"]["structuredContent"]["purged"], json!(true));
    assert_eq!(
        hub.state.lock().map_err(|_| "lock poisoned")?.service_effects,
        1
    );

    // 4. Replaying the same single-use token fails with CONFLICT and 0 additional effects.
    let resp_replay = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "owo_ptyd_purge",
                "arguments": { "target": "stale-session" },
                "_meta": { "approval_token": apr_id }
            }
        }))
        .ok_or("missing replay resp")?;
    assert_eq!(resp_replay["result"]["isError"], json!(true));
    assert_eq!(
        resp_replay["result"]["structuredContent"]["error_code"],
        json!("CONFLICT")
    );
    assert_eq!(
        hub.state.lock().map_err(|_| "lock poisoned")?.service_effects,
        1
    );

    // 5. Same flow for `owo_config_set`: unapproved -> APPROVAL_REQUIRED -> allow -> replay rejected.
    let cfg_req = json!({
        "entries": [{ "key": "display.mode", "value": "boring" }]
    });
    let cfg1 = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "owo_config_set", "arguments": cfg_req }
        }))
        .ok_or("missing cfg1")?;
    assert_eq!(cfg1["result"]["isError"], json!(true));
    assert_eq!(
        cfg1["result"]["structuredContent"]["error_code"],
        json!("APPROVAL_REQUIRED")
    );
    assert_eq!(cfg1["result"]["structuredContent"]["retryable"], json!(false));
    let cfg_apr = cfg1["result"]["structuredContent"]["approval_id"]
        .as_str()
        .ok_or("missing config approval_id")?
        .to_owned();
    assert_eq!(
        hub.state
            .lock()
            .map_err(|_| "lock poisoned")?
            .config_set_attempts,
        1
    );

    let cfg2 = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "owo_config_set",
                "arguments": cfg_req,
                "_meta": { "approval_token": cfg_apr }
            }
        }))
        .ok_or("missing cfg2")?;
    assert_eq!(cfg2["result"]["isError"], json!(false));
    assert_eq!(
        hub.state.lock().map_err(|_| "lock poisoned")?.config_effects,
        1
    );

    let cfg_replay = mcp
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "owo_config_set",
                "arguments": cfg_req,
                "_meta": { "approval_token": cfg_apr }
            }
        }))
        .ok_or("missing cfg_replay")?;
    assert_eq!(cfg_replay["result"]["isError"], json!(true));
    assert_eq!(
        cfg_replay["result"]["structuredContent"]["error_code"],
        json!("CONFLICT")
    );
    assert_eq!(
        hub.state.lock().map_err(|_| "lock poisoned")?.config_effects,
        1
    );

    Ok(())
}

#[test]
fn mcp_invalid_meta_approval_token_fails_closed_before_dialing_owod() -> TestResult {
    let connect_attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&connect_attempts);
    let mut mcp: McpServer<std::os::unix::net::UnixStream> =
        McpServer::with_connector(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            Err(RpcError::Protocol("must not dial owod on invalid token".into()))
        });

    let bad_metas = vec![
        json!("not-an-object"),
        json!(["apr_0123456789abcdef"]),
        json!({ "approval_token": 12345 }),
        json!({ "approval_token": "" }),
        json!({ "approval_token": "apr_short" }),
        json!({ "approval_token": "apr_0123456789ABCDEF" }),
        json!({ "approval_token": format!("apr_{}", "a".repeat(65)) }),
        json!({ "approval_token": "apr_0123456789abcdef\u{202E}" }),
        json!({ "approval_token": "\u{1b}[31mapr_0123456789abcdef" }),
        json!({ "approval_token": "apr_0123456789abcdef\n" }),
        json!({ "approval_token": "apr_0123456789abcdef " }),
    ];

    for (idx, meta) in bad_metas.into_iter().enumerate() {
        for tool_name in ["owo_ptyd_purge", "owo_config_set"] {
            let resp = mcp
                .handle_json_rpc(&json!({
                    "jsonrpc": "2.0",
                    "id": idx + 1,
                    "method": "tools/call",
                    "params": {
                        "name": tool_name,
                        "arguments": {},
                        "_meta": meta
                    }
                }))
                .ok_or("missing error response")?;
            assert_eq!(
                resp["error"]["code"],
                json!(-32602),
                "expected -32602 for meta={meta:?} tool={tool_name}, got {resp}"
            );
            let msg = resp["error"]["message"].as_str().unwrap_or("");
            assert!(!msg.contains('\u{202E}'), "bidi leaked into error message");
            assert!(!msg.contains('\u{1b}'), "ANSI leaked into error message");
        }
    }

    assert_eq!(
        connect_attempts.load(Ordering::Relaxed),
        0,
        "invalid _meta.approval_token must fail closed BEFORE dialing owod"
    );
    Ok(())
}

#[test]
fn cli_approval_token_flow_on_dynamic_service_call_and_config_set() -> TestResult {
    // Offline validation rejects malformed/bidi/duplicate tokens before any socket dial.
    for bad in [
        "apr_short",
        "apr_0123456789ABCDEF",
        "apr_0123456789abcdef\u{202E}",
        "\u{1b}[31mapr_0123456789abcdef",
        "",
    ] {
        assert!(parse_service_call_options(
            "ptyd",
            "purge",
            &["--approval-token".into(), bad.into(), "--target".into(), "x".into()]
        )
        .is_err());
        assert!(parse_service_call_options(
            "ptyd",
            "purge",
            &[format!("--approval-token={bad}"), "--target".into(), "x".into()]
        )
        .is_err());
        assert!(parse_config_set_options(&[
            "--approval-token".into(),
            bad.into(),
            "display.mode=boring".into()
        ])
        .is_err());
    }
    assert!(parse_service_call_options(
        "ptyd",
        "purge",
        &[
            "--approval-token".into(),
            "apr_0123456789abcdef".into(),
            "--approval-token".into(),
            "apr_fedcba9876543210".into(),
        ]
    )
    .is_err());

    let hub = MockApprovalHub::start("cliflow", ApprovalMockState::new(true))?;
    let mut cli = hub.connect()?;
    let mut out = Vec::new();

    // 1. Unapproved dynamic service.call fails with ApprovalRequired + clean 3-part error.
    let err = execute_dynamic_service_call(
        &mut cli,
        "ptyd",
        "purge",
        &["--target".into(), "old-box".into()],
        &mut out,
    )
    .err()
    .ok_or("expected APPROVAL_REQUIRED error")?;
    let rendered = err.format_three_part();
    assert_eq!(rendered.lines().count(), 3);
    assert!(rendered.contains("Error: Approval required."));
    assert!(rendered.contains("APPROVAL_REQUIRED"));
    let apr_id = match err {
        RpcError::Ctl(CtlError::Remote(remote)) => {
            assert_eq!(remote.code, ErrorCode::ApprovalRequired);
            remote.approval_id.ok_or("missing remote approval_id")?
        }
        other => return Err(format!("unexpected error variant: {other:?}").into()),
    };
    assert!(rendered.contains(&format!("--approval-token {apr_id}")));
    assert_eq!(
        hub.state
            .lock()
            .map_err(|_| "lock poisoned")?
            .service_call_attempts,
        1
    );

    // 2. Single-use CLI replay with `--approval-token <apr_id>` succeeds once.
    out.clear();
    execute_dynamic_service_call(
        &mut cli,
        "ptyd",
        "purge",
        &[
            "--approval-token".into(),
            apr_id.clone(),
            "--target".into(),
            "old-box".into(),
        ],
        &mut out,
    )?;
    let body: Value = serde_json::from_slice(&out)?;
    assert_eq!(body["purged"], json!(true));
    assert_eq!(
        hub.state.lock().map_err(|_| "lock poisoned")?.service_effects,
        1
    );

    // 3. Replaying same token via CLI fails with CONFLICT and 0 extra effects.
    out.clear();
    let replay_err = execute_dynamic_service_call(
        &mut cli,
        "ptyd",
        "purge",
        &[
            format!("--approval-token={apr_id}"),
            "--target".into(),
            "old-box".into(),
        ],
        &mut out,
    )
    .err()
    .ok_or("expected CONFLICT on replay")?;
    assert!(matches!(
        replay_err,
        RpcError::Ctl(CtlError::Remote(ref r)) if r.code == ErrorCode::Conflict
    ));
    assert_eq!(
        hub.state.lock().map_err(|_| "lock poisoned")?.service_effects,
        1
    );

    // 4. `owo config set --approval-token <apr_id>` flow.
    out.clear();
    let cfg_err = execute_config_cmd(&mut cli, "set", &["display.mode=boring".into()], &mut out)
        .err()
        .ok_or("expected config APPROVAL_REQUIRED")?;
    let cfg_apr = match cfg_err {
        RpcError::Ctl(CtlError::Remote(remote)) => {
            assert_eq!(remote.code, ErrorCode::ApprovalRequired);
            remote.approval_id.ok_or("missing config approval_id")?
        }
        other => return Err(format!("unexpected config error: {other:?}").into()),
    };

    out.clear();
    execute_config_cmd(
        &mut cli,
        "set",
        &[
            "--approval-token".into(),
            cfg_apr.clone(),
            "display.mode=boring".into(),
        ],
        &mut out,
    )?;
    assert_eq!(
        hub.state.lock().map_err(|_| "lock poisoned")?.config_effects,
        1
    );

    // Replay of consumed config token rejected with 0 additional effects.
    out.clear();
    let cfg_replay = execute_config_cmd(
        &mut cli,
        "set",
        &[
            format!("--approval-token={cfg_apr}"),
            "display.mode=fun".into(),
        ],
        &mut out,
    );
    assert!(cfg_replay.is_err());
    assert_eq!(
        hub.state.lock().map_err(|_| "lock poisoned")?.config_effects,
        1
    );

    Ok(())
}
