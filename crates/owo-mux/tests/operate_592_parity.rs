//! Tier 5 Control Parity (`PROG-104`, `Refs #592`) across CLI, MCP, `ControlSession`, `owod`,
//! and live Rust product daemons over isolated temp `owod` hubs (never touches live `~/.owo`).
//!
//! Proves all four Almanac Ch 3 (Operate) invariants end-to-end:
//! 1. End-to-end `idempotency_key` deduplication & conflict rejection (`effects == 1`).
//! 2. Optimistic `expected_rev` CAS + live `<svc>.applied_config` + `owo doctor` drift surfacing.
//! 3. `SyncCursor` `(hub_epoch, since_seq)` transition-gap recovery via `resync_state_and_config`.
//! 4. Advertised-ability gating, generic kernel caller stamping, and single-use Pillar 5
//!    `approval_token` verification across both `service.call` and privileged `config.set`.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use owo_authd::{AuthConfig, AuthDaemon, AuthService, AuthStore, MemoryKeychainBackend};
use owo_cli::doctor_backup::{run_doctor_with_roots, ManifestDiscoveryRoots};
use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::{ControlSession, RpcClient, RpcError};
use owo_cli::{execute_config_cmd, execute_dynamic_service_call_session};
use owo_ctl::{
    approve_pending_record, deny_pending_record, AbilityManifest, CallerIdentity, CommandSpec,
    ConfigSetEntry, CtlError, DaemonHost, ErrorCode, ErrorObject, HelloParams, HostEvent, HostStep,
    PeerAuthPolicy, PeerRole, RegisterParams, Reversibility, RiskTier, ServiceCallParams,
    StepAction, SyncCursor, UptimeClock,
};
use owo_stats::{MacosMetricsSampler, StatsConfig, StatsDaemon};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);
const LIMIT: Duration = Duration::from_secs(3);

fn temp_root(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!(
        "/tmp/owo592-{tag}-{}-{}-{seq}",
        std::process::id(),
        nanos % 100_000
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    Ok(dir)
}

struct DemoProduct {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    increment_effects: Arc<AtomicUsize>,
    wipe_effects: Arc<AtomicUsize>,
    observed_callers: Arc<Mutex<Vec<CallerIdentity>>>,
}

impl DemoProduct {
    fn spawn(socket: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let increment_effects = Arc::new(AtomicUsize::new(0));
        let wipe_effects = Arc::new(AtomicUsize::new(0));
        let observed_callers: Arc<Mutex<Vec<CallerIdentity>>> = Arc::new(Mutex::new(Vec::new()));

        let inc_bg = Arc::clone(&increment_effects);
        let wipe_bg = Arc::clone(&wipe_effects);
        let callers_bg = Arc::clone(&observed_callers);
        let sock = socket.to_path_buf();

        let mut inc_schema = Map::new();
        inc_schema.insert("type".into(), json!("object"));
        inc_schema.insert(
            "properties".into(),
            json!({ "amount": { "type": "integer" } }),
        );

        let mut wipe_schema = Map::new();
        wipe_schema.insert("type".into(), json!("object"));
        wipe_schema.insert(
            "properties".into(),
            json!({ "target": { "type": "string" } }),
        );
        wipe_schema.insert("required".into(), json!(["target"]));

        let abilities = AbilityManifest {
            commands: vec![
                CommandSpec {
                    name: "opdemo.increment".into(),
                    description: "Increment counter with idempotency".into(),
                    input_schema: inc_schema,
                    output_schema: Map::new(),
                    risk_tier: RiskTier::Write,
                    requires_approval: false,
                    async_job: false,
                    idempotent: false,
                    deprecated: false,
                    since_version: None,
                    reversibility: Some(Reversibility::Reversible),
                    extra: Map::new(),
                },
                CommandSpec {
                    name: "opdemo.wipe".into(),
                    description: "Approval-gated wipe".into(),
                    input_schema: wipe_schema,
                    output_schema: Map::new(),
                    risk_tier: RiskTier::Privileged,
                    requires_approval: true,
                    async_job: false,
                    idempotent: false,
                    deprecated: false,
                    since_version: None,
                    reversibility: Some(Reversibility::Irreversible),
                    extra: Map::new(),
                },
            ],
            ..AbilityManifest::default()
        };

        let hello = HelloParams::product("opdemo", "2.0.0", &["commands", "state"], &[]);
        let reg = RegisterParams {
            service_id: "opdemo".into(),
            version: "2.0.0".into(),
            pid: std::process::id(),
            host_id: Some("local".into()),
            capabilities: vec!["commands".into(), "state".into()],
            abilities,
            extra: Map::new(),
        };
        let mut host = DaemonHost::connect_and_register(
            &sock,
            LIMIT,
            &PeerAuthPolicy::default(),
            &hello,
            &reg,
            SyncCursor::new(),
        )?;
        let initial_rev = host.hello().snapshot.config_rev;
        let _ = host.publish_config_applied("opdemo", initial_rev);

        let handle = thread::spawn(move || {
            let _ = host.run_reactor::<CtlError, _, _>(
                &stop_bg,
                None,
                |_| {},
                |h, step| match step {
                    HostStep::Tick => Ok(StepAction::Wait(Some(Duration::from_millis(20)))),
                    HostStep::Event(HostEvent::Exit(exit)) => Ok(StepAction::Exit(exit)),
                    HostStep::Event(HostEvent::Request { id, method, params }) => {
                        if method != "service.call" {
                            h.reply_err(
                                id,
                                ErrorObject::new(ErrorCode::MethodNotFound, "unsupported"),
                            )?;
                            return Ok(StepAction::Continue);
                        }
                        let outcome = h.dispatch_service_call(params, |call| {
                            if let Ok(mut guard) = callers_bg.lock() {
                                guard.push(call.caller_identity());
                            }
                            match call.action.as_str() {
                                "increment" => {
                                    let amount = call
                                        .arguments
                                        .get("amount")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(1) as usize;
                                    let next = inc_bg.fetch_add(amount, Ordering::SeqCst) + amount;
                                    let mut res = Map::new();
                                    res.insert("count".into(), json!(next));
                                    Ok(res)
                                }
                                "wipe" => {
                                    let target = call
                                        .arguments
                                        .get("target")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_owned();
                                    let next = wipe_bg.fetch_add(1, Ordering::SeqCst) + 1;
                                    let mut res = Map::new();
                                    res.insert("wiped".into(), json!(target));
                                    res.insert("effects".into(), json!(next));
                                    Ok(res)
                                }
                                other => Err(ErrorObject::new(
                                    ErrorCode::MethodNotFound,
                                    format!("unknown opdemo action '{other}'"),
                                )),
                            }
                        });
                        match outcome {
                            Ok(res) => h.reply_ok(id, res)?,
                            Err(err) => h.reply_err(id, err)?,
                        }
                        Ok(StepAction::Continue)
                    }
                    HostStep::Event(_) => Ok(StepAction::Continue),
                },
            );
        });

        Ok(Self {
            stop,
            handle: Some(handle),
            increment_effects,
            wipe_effects,
            observed_callers,
        })
    }
}

impl Drop for DemoProduct {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn mcp_roundtrip(
    server: &mut McpServer<UnixStream>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    });
    server
        .handle_json_rpc(&req)
        .ok_or_else(|| format!("missing JSON-RPC response for {method}").into())
}

fn assert_remote_code<T: std::fmt::Debug>(
    res: Result<T, RpcError>,
    expected: ErrorCode,
    label: &str,
) -> Result<ErrorObject, Box<dyn std::error::Error>> {
    match res {
        Err(RpcError::Ctl(CtlError::Remote(obj))) if obj.code == expected => Ok(obj),
        other => Err(format!("{label}: expected {expected:?}, got {other:?}").into()),
    }
}

fn wait_for_applied_rev(
    rpc: &mut RpcClient<UnixStream>,
    service_id: &str,
    expected_rev: u64,
    timeout: Duration,
) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    let key = format!("{service_id}.applied_config");
    let deadline = Instant::now() + timeout;
    loop {
        let mut params = Map::new();
        params.insert("service_id".into(), json!(service_id));
        params.insert("key".into(), json!(key));
        let res = rpc.call_raw("state.get", params)?;
        if let Some(entries) = res.get("entries").and_then(Value::as_array) {
            if let Some(payload) = entries
                .first()
                .and_then(|e| e.get("payload"))
                .and_then(Value::as_object)
            {
                if payload.get("applied_config_rev").and_then(Value::as_u64) == Some(expected_rev) {
                    return Ok(payload.clone());
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for {service_id}.applied_config rev {expected_rev}"
            )
            .into());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn tier5_idempotency_cli_mcp_and_reconciled_session_parity() -> TestResult {
    let root = temp_root("idem")?;
    let socket = root.join("owod.sock");
    let hub_dir = root.join("hub");
    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;
    let demo = DemoProduct::spawn(&socket)?;

    // Enable third-party opdemo plugin in owod config so MCP tools/list exposes it.
    let mut setup_rpc = RpcClient::connect(&socket, LIMIT)?;
    let _ = setup_rpc.set_plugin_enabled("opdemo", true)?;

    // 1. CLI --idempotency-key deduplicates exact retries and rejects conflicting arguments.
    let sock_for_cli = socket.clone();
    let mut session = ControlSession::with_connector(move || RpcClient::connect(&sock_for_cli, LIMIT))
        .with_retry_schedule(vec![Duration::from_millis(10)], |_| {});
    let cli_args = vec![
        "--idempotency-key".to_owned(),
        "cli-idem-1".to_owned(),
        "amount=2".to_owned(),
    ];
    let mut out1 = Vec::new();
    execute_dynamic_service_call_session(&mut session, "opdemo", "increment", &cli_args, &mut out1)?;
    let val1: Value = serde_json::from_slice(&out1)?;
    assert_eq!(val1["count"], json!(2));
    assert_eq!(demo.increment_effects.load(Ordering::SeqCst), 2);

    let mut out2 = Vec::new();
    execute_dynamic_service_call_session(&mut session, "opdemo", "increment", &cli_args, &mut out2)?;
    let val2: Value = serde_json::from_slice(&out2)?;
    assert_eq!(val2, val1, "exact CLI retry must return identical result");
    assert_eq!(
        demo.increment_effects.load(Ordering::SeqCst),
        2,
        "exact CLI retry must incur zero duplicate effects"
    );

    let conflict_args = vec![
        "--idempotency-key".to_owned(),
        "cli-idem-1".to_owned(),
        "amount=9".to_owned(),
    ];
    let mut out_conflict = Vec::new();
    let conflict_err = execute_dynamic_service_call_session(
        &mut session,
        "opdemo",
        "increment",
        &conflict_args,
        &mut out_conflict,
    );
    let _ = assert_remote_code(conflict_err, ErrorCode::Conflict, "cli idempotency conflict")?;
    assert_eq!(demo.increment_effects.load(Ordering::SeqCst), 2);

    // 2. MCP _meta.idempotency_key deduplicates exact retries and rejects conflicting arguments.
    let mut mcp = McpServer::new(RpcClient::connect(&socket, LIMIT)?);
    let _ = mcp_roundtrip(&mut mcp, 1, "initialize", json!({}))?;
    let _ = mcp_roundtrip(&mut mcp, 2, "tools/list", json!({}))?;
    let mcp_call1 = mcp_roundtrip(
        &mut mcp,
        3,
        "tools/call",
        json!({
            "name": "owo_opdemo_increment",
            "arguments": { "amount": 3 },
            "_meta": { "idempotency_key": "mcp-idem-1" }
        }),
    )?;
    assert_ne!(mcp_call1["result"]["isError"], json!(true));
    assert_eq!(demo.increment_effects.load(Ordering::SeqCst), 5);

    let mcp_call2 = mcp_roundtrip(
        &mut mcp,
        4,
        "tools/call",
        json!({
            "name": "owo_opdemo_increment",
            "arguments": { "amount": 3 },
            "_meta": { "idempotency_key": "mcp-idem-1" }
        }),
    )?;
    assert_eq!(
        mcp_call2["result"]["content"][0]["text"],
        mcp_call1["result"]["content"][0]["text"]
    );
    assert_eq!(demo.increment_effects.load(Ordering::SeqCst), 5);

    let mcp_conflict = mcp_roundtrip(
        &mut mcp,
        5,
        "tools/call",
        json!({
            "name": "owo_opdemo_increment",
            "arguments": { "amount": 7 },
            "_meta": { "idempotency_key": "mcp-idem-1" }
        }),
    )?;
    assert_eq!(mcp_conflict["result"]["isError"], json!(true));
    assert!(mcp_conflict["result"]["content"][0]["text"]
        .as_str()
        .is_some_and(|t| t.contains("CONFLICT")));
    assert_eq!(demo.increment_effects.load(Ordering::SeqCst), 5);

    // 3. ControlSession::service_call_reconciled preserves caller key across retries.
    let mut rec_args = Map::new();
    rec_args.insert("amount".into(), json!(4));
    let call = ServiceCallParams {
        service_id: "opdemo".into(),
        action: "increment".into(),
        arguments: rec_args,
        timeout_ms: None,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: Some("rec-idem-1".into()),
        target_host: None,
        approval_token: None,
    };
    let rec1 = session.service_call_reconciled(call.clone(), "cli")?;
    let rec2 = session.service_call_reconciled(call, "cli")?;
    assert_eq!(rec1, rec2);
    assert_eq!(rec1.get("count"), Some(&json!(9)));
    assert_eq!(demo.increment_effects.load(Ordering::SeqCst), 9);

    // 4. Every forwarded call carried kernel-stamped caller_pid + caller_role.
    let my_pid = i32::try_from(std::process::id())?;
    let callers = demo
        .observed_callers
        .lock()
        .map_err(|_| "callers lock poisoned")?;
    assert!(!callers.is_empty());
    for caller in callers.iter() {
        assert_eq!(caller.pid, Some(my_pid));
        assert_eq!(caller.role, Some(PeerRole::Client));
    }
    drop(callers);

    drop(demo);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn tier5_delegated_authority_and_advertised_ability_gate_cli_and_mcp() -> TestResult {
    let root = temp_root("authz")?;
    let socket = root.join("owod.sock");
    let hub_dir = root.join("hub");
    let approvals_dir = hub_dir.join(owo_ctl::APPROVALS_DIR_NAME);
    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;
    let demo = DemoProduct::spawn(&socket)?;

    let mut rpc = RpcClient::connect(&socket, LIMIT)?;
    let _ = rpc.set_plugin_enabled("opdemo", true)?;

    // 1. Unadvertised action fails closed at owod BEFORE reaching product (effects == 0).
    let unadvertised = rpc.service_call(&ServiceCallParams {
        service_id: "opdemo".into(),
        action: "hidden_backdoor".into(),
        arguments: Map::new(),
        timeout_ms: None,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    });
    let _ = assert_remote_code(
        unadvertised,
        ErrorCode::MethodNotFound,
        "unadvertised action gate",
    )?;
    assert_eq!(demo.wipe_effects.load(Ordering::SeqCst), 0);

    // 2. Approval-gated service.call via CLI: unapproved -> APPROVAL_REQUIRED -> forged/denied/wrong-args fail -> approved succeeds once -> replay fails.
    let mut wipe_args = Map::new();
    wipe_args.insert("target".into(), json!("vault-a"));
    let challenge = rpc.dispatch_dynamic_with_options(
        "opdemo",
        "wipe",
        wipe_args.clone(),
        None,
        None,
        Some("wipe-idem-1".into()),
    );
    let challenge_obj = assert_remote_code(
        challenge,
        ErrorCode::ApprovalRequired,
        "unapproved wipe challenge",
    )?;
    let apr_id = challenge_obj
        .approval_id
        .ok_or("missing approval_id on APPROVAL_REQUIRED")?;
    assert_eq!(demo.wipe_effects.load(Ordering::SeqCst), 0);

    // Forged token fails closed.
    let forged = rpc.dispatch_dynamic_with_options(
        "opdemo",
        "wipe",
        wipe_args.clone(),
        None,
        Some("apr_0123456789abcdef".into()),
        None,
    );
    let _ = assert_remote_code(forged, ErrorCode::Forbidden, "forged token")?;

    // Still-pending token fails closed.
    let still_pending = rpc.dispatch_dynamic_with_options(
        "opdemo",
        "wipe",
        wipe_args.clone(),
        None,
        Some(apr_id.clone()),
        None,
    );
    let _ = assert_remote_code(
        still_pending,
        ErrorCode::ApprovalRequired,
        "still-pending token",
    )?;

    // Approve record, then test wrong-args fail-closed before exact matching execution.
    let _ = approve_pending_record(&approvals_dir, &apr_id, None)?;
    let mut wrong_args = Map::new();
    wrong_args.insert("target".into(), json!("vault-b"));
    let mismatched = rpc.dispatch_dynamic_with_options(
        "opdemo",
        "wipe",
        wrong_args,
        None,
        Some(apr_id.clone()),
        None,
    );
    let _ = assert_remote_code(mismatched, ErrorCode::Forbidden, "wrong-args token")?;
    assert_eq!(demo.wipe_effects.load(Ordering::SeqCst), 0);

    // Exact matching approved CLI call succeeds once.
    let ok_res = rpc.dispatch_dynamic_with_options(
        "opdemo",
        "wipe",
        wipe_args.clone(),
        None,
        Some(apr_id.clone()),
        Some("wipe-idem-1".into()),
    )?;
    assert_eq!(ok_res.get("wiped"), Some(&json!("vault-a")));
    assert_eq!(demo.wipe_effects.load(Ordering::SeqCst), 1);

    // Replaying the consumed single-use token fails closed with FORBIDDEN and 0 new effects.
    let replayed = rpc.dispatch_dynamic_with_options(
        "opdemo",
        "wipe",
        wipe_args.clone(),
        None,
        Some(apr_id),
        Some("wipe-idem-2".into()),
    );
    let _ = assert_remote_code(replayed, ErrorCode::Forbidden, "replayed token")?;
    assert_eq!(demo.wipe_effects.load(Ordering::SeqCst), 1);

    // 3. Denied approval record stays fail-closed.
    let challenge2 = rpc.dispatch_dynamic("opdemo", "wipe", wipe_args.clone(), None);
    let apr_deny = assert_remote_code(
        challenge2,
        ErrorCode::ApprovalRequired,
        "deny flow challenge",
    )?
    .approval_id
    .ok_or("missing approval_id for deny")?;
    let _ = deny_pending_record(&approvals_dir, &apr_deny)?;
    let denied = rpc.dispatch_dynamic_with_options(
        "opdemo",
        "wipe",
        wipe_args,
        None,
        Some(apr_deny),
        None,
    );
    let _ = assert_remote_code(denied, ErrorCode::Forbidden, "denied token")?;
    assert_eq!(demo.wipe_effects.load(Ordering::SeqCst), 1);

    // 4. Approval-gated service.call via MCP parity.
    let mut mcp = McpServer::new(RpcClient::connect(&socket, LIMIT)?);
    let _ = mcp_roundtrip(&mut mcp, 1, "initialize", json!({}))?;
    let _ = mcp_roundtrip(&mut mcp, 2, "tools/list", json!({}))?;
    let mcp_challenge = mcp_roundtrip(
        &mut mcp,
        3,
        "tools/call",
        json!({
            "name": "owo_opdemo_wipe",
            "arguments": { "target": "vault-mcp" }
        }),
    )?;
    assert_eq!(mcp_challenge["result"]["isError"], json!(true));
    let mcp_apr = mcp_challenge["result"]["structuredContent"]["approval_id"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            mcp_challenge["result"]["content"][0]["text"]
                .as_str()
                .and_then(|text| {
                    let start = text.find("apr_")?;
                    let tok: String = text[start..]
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    Some(tok)
                })
        })
        .ok_or("missing mcp approval_id")?;
    let _ = approve_pending_record(&approvals_dir, &mcp_apr, None)?;

    let mcp_ok = mcp_roundtrip(
        &mut mcp,
        4,
        "tools/call",
        json!({
            "name": "owo_opdemo_wipe",
            "arguments": { "target": "vault-mcp" },
            "_meta": { "approval_token": mcp_apr }
        }),
    )?;
    assert_ne!(mcp_ok["result"]["isError"], json!(true));
    assert_eq!(demo.wipe_effects.load(Ordering::SeqCst), 2);

    let mcp_replay = mcp_roundtrip(
        &mut mcp,
        5,
        "tools/call",
        json!({
            "name": "owo_opdemo_wipe",
            "arguments": { "target": "vault-mcp" },
            "_meta": { "approval_token": mcp_apr }
        }),
    )?;
    assert_eq!(mcp_replay["result"]["isError"], json!(true));
    assert_eq!(demo.wipe_effects.load(Ordering::SeqCst), 2);

    // 5. Privileged `security.*` `config.set` requires approval, succeeds once, replay fails closed.
    let mut cfg_out = Vec::new();
    let cfg_challenge = execute_config_cmd(
        &mut rpc,
        "set",
        &["security.approval_mode=\"strict\"".to_owned()],
        &mut cfg_out,
    );
    let cfg_apr = assert_remote_code(
        cfg_challenge,
        ErrorCode::ApprovalRequired,
        "privileged config.set challenge",
    )?
    .approval_id
    .ok_or("missing approval_id on config.set")?;
    let _ = approve_pending_record(&approvals_dir, &cfg_apr, None)?;
    cfg_out.clear();
    execute_config_cmd(
        &mut rpc,
        "set",
        &[
            "--approval-token".to_owned(),
            cfg_apr.clone(),
            "security.approval_mode=\"strict\"".to_owned(),
        ],
        &mut cfg_out,
    )?;
    let cfg_res: Value = serde_json::from_slice(&cfg_out)?;
    assert!(cfg_res["config_rev"].as_u64().unwrap_or(0) >= 1);

    let cfg_replay = execute_config_cmd(
        &mut rpc,
        "set",
        &[
            "--approval-token".to_owned(),
            cfg_apr,
            "security.approval_mode=\"strict\"".to_owned(),
        ],
        &mut cfg_out,
    );
    let _ = assert_remote_code(cfg_replay, ErrorCode::Forbidden, "replayed config.set token")?;

    drop(demo);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn tier5_expected_rev_applied_config_rev_doctor_drift_and_sync_cursor_resync() -> TestResult {
    let root = temp_root("cfg-sync")?;
    let socket = root.join("owod.sock");
    let hub_dir = root.join("hub");
    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;

    // Start live owo-authd and owo-stats product daemons against the isolated hub.
    let db_path = root.join("authd.db");
    let (store, _) = AuthStore::open(&db_path)?;
    let auth_service = AuthService::new(store, MemoryKeychainBackend::new(), AuthConfig::default());
    let mut auth_daemon = AuthDaemon::connect(&socket, LIMIT, auth_service)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_auth = Arc::clone(&stop);
    let auth_handle = thread::spawn(move || {
        let _ = auth_daemon.run_until(&stop_auth);
    });

    let (mut stats_daemon, stats_wake) = StatsDaemon::connect(
        &socket,
        LIMIT,
        StatsConfig::default(),
        MacosMetricsSampler::new(),
        Arc::new(UptimeClock),
    )?;
    let stats_handle = thread::spawn(move || {
        let _ = stats_daemon.run_session();
    });

    let mut rpc = RpcClient::connect(&socket, LIMIT)?;
    let initial_cfg = rpc.call_raw("config.get", Map::new())?;
    let initial_rev = initial_cfg
        .get("config_rev")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let _ = wait_for_applied_rev(&mut rpc, "auth", initial_rev, LIMIT)?;
    let _ = wait_for_applied_rev(&mut rpc, "stats", initial_rev, LIMIT)?;

    // 1. Optimistic expected_rev CAS via set_plugin_enabled and stale expected_rev CONFLICT.
    let updated_plugins = rpc.set_plugin_enabled("claude", true)?;
    let rev_after_plugin = updated_plugins
        .get("config_rev")
        .and_then(Value::as_u64)
        .ok_or("missing config_rev after set_plugin_enabled")?;
    assert!(rev_after_plugin > initial_rev);

    let stale_set = rpc.config_set(
        vec![ConfigSetEntry {
            key: "theme.preset".into(),
            value: json!("owo_amber"),
            extra: Map::new(),
        }],
        Some(initial_rev),
        false,
        None,
    );
    let stale_obj = assert_remote_code(stale_set, ErrorCode::Conflict, "stale expected_rev CAS")?;
    assert_eq!(
        stale_obj
            .data
            .as_ref()
            .and_then(|d| d.get("current_rev"))
            .and_then(Value::as_u64),
        Some(rev_after_plugin),
        "CONFLICT must report authoritative data.current_rev"
    );

    // 2. Both live products converge applied_config_rev to rev_after_plugin.
    let _ = wait_for_applied_rev(&mut rpc, "auth", rev_after_plugin, LIMIT)?;
    let _ = wait_for_applied_rev(&mut rpc, "stats", rev_after_plugin, LIMIT)?;

    // 3. owo doctor rpc.owod.config_sync reports ok when all products are converged.
    let roots = ManifestDiscoveryRoots {
        install_prefix: None,
        owo_home: root.clone(),
        app_bundle_dirs: Vec::new(),
        legacy_toml_path: None,
    };
    let doctor_ok = run_doctor_with_roots(&roots, &socket, false, false)?;
    let sync_check_ok = doctor_ok
        .checks
        .iter()
        .find(|c| c.id == "rpc.owod.config_sync")
        .ok_or("missing rpc.owod.config_sync doctor check")?;
    assert_eq!(sync_check_ok.status, "ok");

    // 4. Publishing a lagging/errored applied_config triggers warn in owo doctor.
    let drift_hello = HelloParams::product("drifter", "2.0.0", &["state"], &[]);
    let drift_reg = RegisterParams {
        service_id: "drifter".into(),
        version: "2.0.0".into(),
        pid: std::process::id(),
        host_id: Some("local".into()),
        capabilities: vec!["state".into()],
        abilities: AbilityManifest::default(),
        extra: Map::new(),
    };
    let mut drift_host = DaemonHost::connect_and_register(
        &socket,
        LIMIT,
        &PeerAuthPolicy::default(),
        &drift_hello,
        &drift_reg,
        SyncCursor::new(),
    )?;
    drift_host.publish_config_apply_error("drifter", Some(rev_after_plugin), "invalid config value")?;
    let _ = drift_host.call("state.get", Map::new())?;

    let doctor_warn = run_doctor_with_roots(&roots, &socket, false, false)?;
    let sync_check_warn = doctor_warn
        .checks
        .iter()
        .find(|c| c.id == "rpc.owod.config_sync")
        .ok_or("missing rpc.owod.config_sync doctor check")?;
    assert_eq!(sync_check_warn.status, "warn");
    assert!(sync_check_warn.message.contains("drifter"));
    assert!(sync_check_warn.message.contains("invalid config value"));

    // 5. SyncCursor resync_state_and_config recovers from epoch mismatch and converges state + rev.
    let mut stale_cursor = SyncCursor::from_hello(Some(999));
    let _ = stale_cursor.observe_notify("state.delta", Some(42), &Map::new());
    let watcher_hello = HelloParams::product("watcher", "2.0.0", &["state"], &[]);
    let mut watcher = DaemonHost::connect(
        &socket,
        LIMIT,
        &PeerAuthPolicy::default(),
        &watcher_hello,
        stale_cursor,
    )?;
    assert!(
        watcher.cursor().needs_resync(),
        "mismatched hub_epoch must mark cursor resync_required"
    );
    let snap = watcher.resync_state_and_config(&[(None, None)])?;
    assert!(!watcher.cursor().needs_resync());
    assert_eq!(snap.config_rev, Some(rev_after_plugin));
    assert!(snap
        .state_entries
        .iter()
        .any(|e| e.service_id == "auth" && e.key == "auth.applied_config"));

    drop(watcher);
    drop(drift_host);
    stop.store(true, Ordering::SeqCst);
    stats_wake.wake();
    let _ = auth_handle.join();
    let _ = stats_handle.join();
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
