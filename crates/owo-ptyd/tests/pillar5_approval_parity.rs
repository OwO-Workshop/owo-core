//! Tier 5 Control Plane parity replay on a real isolated `owod` hub (#475):
//! exercises equivalent CLI (`--approval-token`) and MCP (`params._meta.approval_token`)
//! invocations against both an approval-gated service and real `owo-ptyd`, confirming
//! 1 effect on allow and 0 effects on deny/forged/replay.

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::{RpcClient, RpcError};
use owo_cli::{execute_config_cmd, execute_dynamic_service_call};
use owo_ctl::{
    approve_pending_record, connect_verified_with_policy, read_frame, write_frame, AbilityManifest,
    ClientIdentity, CommandSpec, CtlClient, CtlError, Envelope, ErrorCode, ErrorObject,
    HelloParams, PeerAuthPolicy, PeerRole, RegisterParams, Reversibility, RiskTier,
    FEATURE_RPC_CANCEL, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
    PROTOCOL_VERSION_STR,
};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const RPC_LIMIT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug)]
enum Surface {
    Cli,
    Mcp,
}

fn until(mut ready: impl FnMut() -> TestResult<bool>) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready()? {
        if Instant::now() >= deadline {
            return Err("timed out waiting for isolated owod hub".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

struct GateServiceState {
    calls: usize,
    effects: usize,
}

struct LiveApprovalService {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    state: Arc<Mutex<GateServiceState>>,
}

impl LiveApprovalService {
    fn start(socket: PathBuf) -> TestResult<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let ready = Arc::new(AtomicBool::new(false));
        let ready_bg = Arc::clone(&ready);
        let state = Arc::new(Mutex::new(GateServiceState {
            calls: 0,
            effects: 0,
        }));
        let state_bg = Arc::clone(&state);

        let handle = thread::spawn(move || {
            let policy = PeerAuthPolicy {
                verify_code_signing: false,
                ..Default::default()
            };
            let Ok((stream, peer)) = connect_verified_with_policy(&socket, RPC_LIMIT, &policy)
            else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
            let _ = stream.set_write_timeout(Some(RPC_LIMIT));
            let mut client = CtlClient::from_stream(stream, peer);
            let hello = HelloParams {
                protocol: PROTOCOL_NAME.to_owned(),
                protocol_version: PROTOCOL_VERSION,
                min_protocol_version: MIN_PROTOCOL_VERSION,
                spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
                max_frame_bytes: MAX_FRAME_BYTES as u32,
                role: PeerRole::Product,
                client: ClientIdentity {
                    service_id: Some("owo-gate".to_owned()),
                    version: "2.0.0".to_owned(),
                    pid: std::process::id().max(1),
                    instance_id: format!("owo-gate-{}", std::process::id()),
                },
                capabilities: vec!["commands".into()],
                features: vec![FEATURE_RPC_CANCEL.into()],
                required_features: Vec::new(),
            };
            if client.handshake(&hello).is_err() {
                return;
            }

            let mut in_schema = Map::new();
            in_schema.insert("type".into(), Value::String("object".into()));
            in_schema.insert("properties".into(), json!({ "item": { "type": "string" } }));
            in_schema.insert("required".into(), json!(["item"]));

            let reg = RegisterParams {
                service_id: "owo-gate".to_owned(),
                version: "2.0.0".to_owned(),
                pid: std::process::id().max(1),
                host_id: None,
                capabilities: vec!["commands".into()],
                abilities: AbilityManifest {
                    commands: vec![CommandSpec {
                        name: "owo-gate.apply".to_owned(),
                        description: "Approval-gated irreversible action".to_owned(),
                        input_schema: in_schema,
                        output_schema: Map::new(),
                        risk_tier: RiskTier::Write,
                        requires_approval: true,
                        async_job: false,
                        idempotent: false,
                        deprecated: false,
                        since_version: None,
                        reversibility: Some(Reversibility::Irreversible),
                        extra: Map::new(),
                    }],
                    events: Vec::new(),
                    surfaces: Vec::new(),
                    macro_layers: Vec::new(),
                    extra: Map::new(),
                },
                extra: Map::new(),
            };
            let Ok(Value::Object(reg_map)) = serde_json::to_value(&reg) else {
                return;
            };
            let Ok(reg_id) = client.send_request("service.register", reg_map) else {
                return;
            };
            loop {
                match client.recv_envelope() {
                    Ok(Envelope::ResOk { id, .. }) if id == reg_id => break,
                    Ok(Envelope::Ping { ts_ms }) => {
                        let _ = client.send_pong(ts_ms);
                    }
                    Ok(_) => continue,
                    Err(_) => return,
                }
            }
            let mut stream = client.into_inner();
            ready_bg.store(true, Ordering::Release);

            while !stop_bg.load(Ordering::Relaxed) {
                match read_frame(&mut stream, MAX_FRAME_BYTES) {
                    Ok(Envelope::Ping { ts_ms }) => {
                        let _ = write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES);
                    }
                    Ok(Envelope::Req { id, method, params }) if method == "service.call" => {
                        let item = params
                            .get("arguments")
                            .and_then(|a| a.get("item"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let reply = match state_bg.lock() {
                            Ok(mut guard) => {
                                guard.calls += 1;
                                guard.effects += 1;
                                let mut res = Map::new();
                                res.insert("applied".into(), Value::Bool(true));
                                res.insert("item".into(), Value::String(item));
                                res.insert("effects".into(), Value::from(guard.effects as u64));
                                Envelope::ResOk { id, result: res }
                            }
                            Err(_) => Envelope::ResErr {
                                id,
                                error: ErrorObject::new(ErrorCode::InternalError, "lock poisoned"),
                            },
                        };
                        let _ = write_frame(&mut stream, &reply, MAX_FRAME_BYTES);
                    }
                    Ok(_) => {}
                    Err(CtlError::Timeout(_)) => {}
                    Err(CtlError::Io { ref source, .. })
                        if matches!(
                            source.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
        });

        until(|| Ok(ready.load(Ordering::Acquire)))?;
        Ok(Self {
            stop,
            handle: Some(handle),
            state,
        })
    }
}

impl Drop for LiveApprovalService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CallOutcome {
    Ok(Value),
    RemoteErr {
        code: String,
        approval_id: Option<String>,
        retryable: bool,
    },
}

fn invoke_gate(
    surface: Surface,
    socket: &Path,
    item: &str,
    approval_token: Option<&str>,
) -> TestResult<CallOutcome> {
    let policy = PeerAuthPolicy {
        verify_code_signing: false,
        ..Default::default()
    };
    match surface {
        Surface::Cli => {
            let mut cli = RpcClient::connect_with_policy(socket, RPC_LIMIT, &policy)?;
            let mut args = vec!["--item".to_owned(), item.to_owned()];
            if let Some(tok) = approval_token {
                args.push("--approval-token".to_owned());
                args.push(tok.to_owned());
            }
            let mut out = Vec::new();
            match execute_dynamic_service_call(&mut cli, "owo-gate", "apply", &args, &mut out) {
                Ok(()) => Ok(CallOutcome::Ok(serde_json::from_slice(&out)?)),
                Err(RpcError::Ctl(CtlError::Remote(remote))) => Ok(CallOutcome::RemoteErr {
                    code: remote.code.as_str().to_owned(),
                    approval_id: remote.approval_id,
                    retryable: remote.retryable && remote.code != ErrorCode::ApprovalRequired,
                }),
                Err(other) => Err(format!("unexpected CLI error: {other}").into()),
            }
        }
        Surface::Mcp => {
            let mut params = json!({
                "name": "owo_owo-gate_apply",
                "arguments": { "item": item }
            });
            if let Some(tok) = approval_token {
                params["_meta"] = json!({ "approval_token": tok });
            }
            let req = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": params
            });
            let mut mcp = McpServer::new(RpcClient::connect_with_policy(socket, RPC_LIMIT, &policy)?);
            let mut out = Vec::new();
            mcp.serve_stdio(Cursor::new(format!("{req}\n")), &mut out)?;
            let resp: Value = serde_json::from_slice(&out)?;
            let body = &resp["result"];
            if body["isError"]
                .as_bool()
                .ok_or_else(|| format!("missing isError in MCP response: {resp}"))?
            {
                let sc = &body["structuredContent"];
                Ok(CallOutcome::RemoteErr {
                    code: sc["error_code"]
                        .as_str()
                        .ok_or("missing error_code")?
                        .to_owned(),
                    approval_id: sc["approval_id"].as_str().map(str::to_owned),
                    retryable: sc["retryable"].as_bool().ok_or("missing retryable")?,
                })
            } else {
                Ok(CallOutcome::Ok(body["structuredContent"].clone()))
            }
        }
    }
}

fn replay_surface_parity(surface: Surface, tag: &str) -> TestResult {
    let root = PathBuf::from(format!("/tmp/owo475-t5-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    let socket = root.join("owod.sock");

    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;
    let gate = LiveApprovalService::start(socket.clone())?;

    // Also run real `owo-ptyd` connected to the isolated `owod` hub so `ptyd`'s
    // `ForwardedServiceCallParams.approval_token` plumbing is verified live over `owod`.
    let ptyd_dir = root.join("ptyd");
    fs::DirBuilder::new().mode(0o700).create(&ptyd_dir)?;
    let ptyd_daemon = PtydDaemon::start(
        socket.clone(),
        PtydService::open(PtydConfig::in_dir(&ptyd_dir))?,
    )?;
    until(|| Ok(ptyd_daemon.is_connected()))?;

    // 1. Unapproved call -> `owod` enforces `requires_approval: true` BEFORE forwarding:
    //    returns APPROVAL_REQUIRED with apr_..., retryable=false, 0 owner calls, 0 effects.
    let first = invoke_gate(surface, &socket, "widget", None)?;
    let apr_id = match first {
        CallOutcome::RemoteErr {
            code,
            approval_id: Some(id),
            retryable: false,
        } => {
            assert_eq!(code, "APPROVAL_REQUIRED");
            assert!(owo_ctl::is_valid_approval_id(&id));
            id
        }
        other => return Err(format!("{surface:?}: unexpected first outcome {other:?}").into()),
    };
    {
        let g = gate.state.lock().map_err(|_| "lock poisoned")?;
        assert_eq!(g.calls, 0, "{surface:?}: owod must gate before forwarding");
        assert_eq!(g.effects, 0);
    }

    // 2. Denied / forged token -> FORBIDDEN, 0 effects.
    let denied = invoke_gate(surface, &socket, "widget", Some("apr_deadbeefdeadbeef"))?;
    assert_eq!(
        denied,
        CallOutcome::RemoteErr {
            code: "FORBIDDEN".to_owned(),
            approval_id: None,
            retryable: false,
        }
    );
    assert_eq!(gate.state.lock().map_err(|_| "lock poisoned")?.effects, 0);

    // 2b. Unapproved (still-pending) token -> still APPROVAL_REQUIRED with same apr_id, 0 effects.
    let still_pending = invoke_gate(surface, &socket, "widget", Some(&apr_id))?;
    assert_eq!(
        still_pending,
        CallOutcome::RemoteErr {
            code: "APPROVAL_REQUIRED".to_owned(),
            approval_id: Some(apr_id.clone()),
            retryable: false,
        }
    );
    assert_eq!(gate.state.lock().map_err(|_| "lock poisoned")?.effects, 0);

    // Approve the pending Pillar 5 record out-of-band (equivalent to `owo approval approve`).
    let approvals_dir = root.join("approvals");
    approve_pending_record(&approvals_dir, &apr_id, None)?;

    // 3. Valid single-use approved token -> forwarded to service -> 1 effect.
    let allowed = invoke_gate(surface, &socket, "widget", Some(&apr_id))?;
    assert_eq!(
        allowed,
        CallOutcome::Ok(json!({
            "applied": true,
            "item": "widget",
            "effects": 1
        }))
    );
    assert_eq!(gate.state.lock().map_err(|_| "lock poisoned")?.effects, 1);

    // 4. Replay of consumed token -> FORBIDDEN, still 1 effect (0 extra effects).
    let replayed = invoke_gate(surface, &socket, "widget", Some(&apr_id))?;
    assert_eq!(
        replayed,
        CallOutcome::RemoteErr {
            code: "FORBIDDEN".to_owned(),
            approval_id: None,
            retryable: false,
        }
    );
    assert_eq!(gate.state.lock().map_err(|_| "lock poisoned")?.effects, 1);

    // 5. Real `owo-ptyd` + real `owod` privileged `security.*` `config.set` enforce real Pillar 5
    //    approvals across both CLI & MCP.
    let policy = PeerAuthPolicy {
        verify_code_signing: false,
        ..Default::default()
    };
    match surface {
        Surface::Cli => {
            let mut cli = RpcClient::connect_with_policy(&socket, RPC_LIMIT, &policy)?;
            let mut out = Vec::new();
            execute_dynamic_service_call(&mut cli, "ptyd", "session_list", &[], &mut out)?;
            let listed: Value = serde_json::from_slice(&out)?;
            assert!(listed["sessions"].is_array());

            // Privileged `security.*` config.set first fails closed with APPROVAL_REQUIRED.
            out.clear();
            let cfg_apr = match execute_config_cmd(
                &mut cli,
                "set",
                &["security.audit_flag=enabled".into()],
                &mut out,
            ) {
                Err(RpcError::Ctl(CtlError::Remote(remote)))
                    if remote.code == ErrorCode::ApprovalRequired =>
                {
                    remote.approval_id.ok_or("missing config approval_id")?
                }
                other => return Err(format!("unexpected config.set result: {other:?}").into()),
            };
            approve_pending_record(&approvals_dir, &cfg_apr, None)?;

            out.clear();
            execute_config_cmd(
                &mut cli,
                "set",
                &[
                    "--approval-token".into(),
                    cfg_apr.clone(),
                    "security.audit_flag=enabled".into(),
                ],
                &mut out,
            )?;
            let cfg: Value = serde_json::from_slice(&out)?;
            assert_eq!(cfg["changed_keys"], json!(["security.audit_flag"]));

            // Replay of consumed config approval fails closed.
            out.clear();
            let replay_res = execute_config_cmd(
                &mut cli,
                "set",
                &[
                    "--approval-token".into(),
                    cfg_apr,
                    "security.audit_flag=enabled".into(),
                ],
                &mut out,
            );
            assert!(matches!(
                replay_res,
                Err(RpcError::Ctl(CtlError::Remote(ref r))) if r.code == ErrorCode::Forbidden
            ));
        }
        Surface::Mcp => {
            let mut mcp =
                McpServer::new(RpcClient::connect_with_policy(&socket, RPC_LIMIT, &policy)?);
            let pty_resp = mcp
                .handle_json_rpc(&json!({
                    "jsonrpc": "2.0",
                    "id": 10,
                    "method": "tools/call",
                    "params": {
                        "name": "owo_ptyd_session_list",
                        "arguments": {}
                    }
                }))
                .ok_or("missing pty_resp")?;
            assert_eq!(pty_resp["result"]["isError"], json!(false));
            assert!(pty_resp["result"]["structuredContent"]["sessions"].is_array());

            let cfg_first = mcp
                .handle_json_rpc(&json!({
                    "jsonrpc": "2.0",
                    "id": 11,
                    "method": "tools/call",
                    "params": {
                        "name": "owo_config_set",
                        "arguments": {
                            "entries": [{ "key": "security.audit_flag", "value": "enabled" }]
                        }
                    }
                }))
                .ok_or("missing cfg_first")?;
            assert_eq!(cfg_first["result"]["isError"], json!(true));
            assert_eq!(
                cfg_first["result"]["structuredContent"]["error_code"],
                json!("APPROVAL_REQUIRED")
            );
            let cfg_apr = cfg_first["result"]["structuredContent"]["approval_id"]
                .as_str()
                .ok_or("missing mcp config approval_id")?
                .to_owned();
            approve_pending_record(&approvals_dir, &cfg_apr, None)?;

            let cfg_resp = mcp
                .handle_json_rpc(&json!({
                    "jsonrpc": "2.0",
                    "id": 12,
                    "method": "tools/call",
                    "params": {
                        "name": "owo_config_set",
                        "arguments": {
                            "entries": [{ "key": "security.audit_flag", "value": "enabled" }]
                        },
                        "_meta": { "approval_token": cfg_apr }
                    }
                }))
                .ok_or("missing cfg_resp")?;
            assert_eq!(cfg_resp["result"]["isError"], json!(false));
            assert_eq!(
                cfg_resp["result"]["structuredContent"]["changed_keys"],
                json!(["security.audit_flag"])
            );
        }
    }

    drop(ptyd_daemon);
    drop(gate);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn tier5_pillar5_approval_cli_and_mcp_parity_on_isolated_owod() -> TestResult {
    replay_surface_parity(Surface::Cli, "cli")?;
    replay_surface_parity(Surface::Mcp, "mcp")?;
    Ok(())
}
