//! Regression tests for #381:
//! - Lazy/auto-reconnecting `owo mcp` (`initialize`/`ping` succeed while `owod` is offline/restarting).
//! - Transparent reconnect with bounded retry across `boot_reconciling`, broken transport `Io`,
//!   and poisoned streams during `tools/list` and `tools/call`.
//! - Multiplexed `stdin` + `owod.sock` (`poll(2)`) pushing `notifications/tools/list_changed`
//!   immediately while idle on `registry.changed` / `event.emit(registry.changed)` / hub restart.
//! - Fail-closed host security errors (zero retries) and non-duplication on `tools/call` timeout.

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::RpcClient;
use owo_ctl::{
    AbilityManifest, CommandSpec, CtlError, CtlServerSession, CtlUnixListener, Envelope, ErrorCode,
    ErrorObject, HelloSnapshot, PeerAuthPolicy, ProductAbilitiesRecord, RiskTier, ServerConfig,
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
        let path = PathBuf::from(format!("/tmp/owo-m381-{tag}-{}-{seq}", std::process::id()));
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

fn make_product(service_id: &str, action: &str, description: &str) -> ProductAbilitiesRecord {
    let mut input_schema = Map::new();
    input_schema.insert("type".into(), json!("object"));
    ProductAbilitiesRecord {
        service_id: service_id.to_owned(),
        version: "2.0.0".to_owned(),
        online: true,
        pid: Some(4242),
        protocol_version: Some("2.0.0".to_owned()),
        negotiated_protocol_version: Some("2.0.0".to_owned()),
        transport: None,
        protocol_compat: None,
        capabilities: vec!["commands".into()],
        abilities: AbilityManifest {
            commands: vec![CommandSpec {
                name: format!("{service_id}.{action}"),
                description: description.to_owned(),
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
            }],
            events: Vec::new(),
            surfaces: Vec::new(),
            macro_layers: Vec::new(),
            extra: Map::new(),
        },
        kernel_trust: owo_ctl::KernelTrust::FirstParty,
    }
}

enum PushCmd {
    Ping(u64),
    Notify {
        method: String,
        seq: Option<u64>,
        params: Map<String, Value>,
    },
    Shutdown,
}

struct StreamingHubConfig {
    hub_epoch: u64,
    products: Vec<ProductAbilitiesRecord>,
    boot_reconciling_discover_count: usize,
    stall_first_service_call: Option<Duration>,
    drop_after_first_service_call: bool,
}

struct StreamingConnCtx<'a> {
    stop: &'a AtomicBool,
    push_rx: &'a Arc<Mutex<Receiver<PushCmd>>>,
    products: &'a [ProductAbilitiesRecord],
    subscribed_topics: &'a Arc<Mutex<Vec<String>>>,
    pongs_seen: &'a Arc<Mutex<Vec<u64>>>,
    service_call_count: &'a Arc<AtomicUsize>,
    boot_remaining: &'a Arc<AtomicUsize>,
    stall_first: Option<Duration>,
    drop_after_first_call: bool,
}

struct StreamingHub {
    sock_path: PathBuf,
    stop: Arc<AtomicBool>,
    push_tx: Sender<PushCmd>,
    subscribed_topics: Arc<Mutex<Vec<String>>>,
    pongs_seen: Arc<Mutex<Vec<u64>>>,
    service_call_count: Arc<AtomicUsize>,
    handle: Option<JoinHandle<()>>,
}

impl StreamingHub {
    fn start(sock_path: PathBuf, cfg: StreamingHubConfig) -> Result<Self, Box<dyn std::error::Error>> {
        let _ = fs::remove_file(&sock_path);
        let listener = CtlUnixListener::bind(&sock_path)?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let (push_tx, push_rx) = mpsc::channel::<PushCmd>();
        let push_rx = Arc::new(Mutex::new(push_rx));
        let subscribed_topics = Arc::new(Mutex::new(Vec::new()));
        let pongs_seen = Arc::new(Mutex::new(Vec::new()));
        let service_call_count = Arc::new(AtomicUsize::new(0));

        let topics_bg = Arc::clone(&subscribed_topics);
        let pongs_bg = Arc::clone(&pongs_seen);
        let calls_bg = Arc::clone(&service_call_count);
        let boot_remaining = Arc::new(AtomicUsize::new(cfg.boot_reconciling_discover_count));
        let products = Arc::new(cfg.products);
        let hub_epoch = cfg.hub_epoch;
        let stall_first = cfg.stall_first_service_call;
        let drop_after_first_call = cfg.drop_after_first_service_call;

        let handle = thread::spawn(move || {
            let mut conn_seq = 0u64;
            let ctx = StreamingConnCtx {
                stop: &stop_bg,
                push_rx: &push_rx,
                products: &products,
                subscribed_topics: &topics_bg,
                pongs_seen: &pongs_bg,
                service_call_count: &calls_bg,
                boot_remaining: &boot_remaining,
                stall_first,
                drop_after_first_call,
            };
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept_verified() {
                    Ok((stream, peer)) => {
                        conn_seq += 1;
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let server_cfg = ServerConfig {
                            hub_epoch,
                            ..Default::default()
                        };
                        let snapshot = HelloSnapshot {
                            theme_preset: Some(ThemePreset::OwoBrass),
                            config_rev: 1,
                        };
                        let mut session = CtlServerSession::new(stream, peer);
                        if session
                            .accept_hello(&server_cfg, format!("ses_{conn_seq:016x}"), snapshot)
                            .is_err()
                        {
                            continue;
                        }
                        let _ = serve_streaming_connection(&mut session, &ctx);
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
        });

        Ok(Self {
            sock_path,
            stop,
            push_tx,
            subscribed_topics,
            pongs_seen,
            service_call_count,
            handle: Some(handle),
        })
    }

    fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.push_tx.send(PushCmd::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.sock_path);
    }
}

impl Drop for StreamingHub {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn serve_streaming_connection(
    session: &mut CtlServerSession<UnixStream>,
    ctx: &StreamingConnCtx<'_>,
) -> Result<(), CtlError> {
    while !ctx.stop.load(Ordering::Acquire) {
        // Drain any outbound test push commands before polling the next client frame.
        loop {
            let next_cmd = {
                let Ok(rx) = ctx.push_rx.lock() else {
                    return Ok(());
                };
                rx.try_recv().ok()
            };
            match next_cmd {
                Some(PushCmd::Ping(ts_ms)) => {
                    session.send_ping(ts_ms)?;
                }
                Some(PushCmd::Notify {
                    method,
                    seq,
                    params,
                }) => {
                    session.send_notify(&method, seq, Some(10_000), params)?;
                }
                Some(PushCmd::Shutdown) => return Ok(()),
                None => break,
            }
        }

        match session.recv_envelope() {
            Ok(Envelope::Req { id, method, params }) => {
                if method == "service.call" && ctx.drop_after_first_call {
                    let call_num = ctx.service_call_count.fetch_add(1, Ordering::AcqRel) + 1;
                    if call_num == 1 {
                        // Simulate mid-flight hub crash AFTER executing side effect, before reply.
                        return Ok(());
                    }
                }
                let res = handle_streaming_request(&method, params, ctx);
                match res {
                    Ok(map) => session.send_response_ok(id, map)?,
                    Err(err) => session.send_response_err(id, err)?,
                }
            }
            Ok(Envelope::Ping { ts_ms }) => session.send_pong(ts_ms)?,
            Ok(Envelope::Pong { ts_ms }) => {
                if let Ok(mut guard) = ctx.pongs_seen.lock() {
                    guard.push(ts_ms);
                }
            }
            Ok(Envelope::Notify { .. }) => {}
            Ok(_) => {}
            Err(CtlError::Io { ref source, .. })
                if matches!(
                    source.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return Ok(()),
        }
    }
    Ok(())
}

fn handle_streaming_request(
    method: &str,
    params: Map<String, Value>,
    ctx: &StreamingConnCtx<'_>,
) -> Result<Map<String, Value>, ErrorObject> {
    match method {
        "events.subscribe" => {
            if let Some(arr) = params.get("topics").and_then(Value::as_array) {
                if let Ok(mut guard) = ctx.subscribed_topics.lock() {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            guard.push(s.to_owned());
                        }
                    }
                }
            }
            let mut out = Map::new();
            out.insert("subscribed".into(), params.get("topics").cloned().unwrap_or_else(|| json!([])));
            Ok(out)
        }
        "service.discover" => {
            let prev = ctx
                .boot_remaining
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
            if prev.is_ok() {
                let mut data = Map::new();
                data.insert("reason".into(), json!("boot_reconciling"));
                data.insert("retry_after_ms".into(), json!(50));
                return Err(ErrorObject::new(
                    ErrorCode::Unavailable,
                    "owod is boot_reconciling",
                )
                .with_data(data));
            }
            let val = serde_json::to_value(ctx.products)
                .map_err(|e| ErrorObject::new(ErrorCode::InternalError, e.to_string()))?;
            let mut out = Map::new();
            out.insert("products".into(), val);
            Ok(out)
        }
        "config.get" => {
            let mut out = Map::new();
            out.insert("found".into(), Value::Bool(true));
            out.insert("value".into(), json!([]));
            Ok(out)
        }
        "service.call" => {
            let call: ServiceCallParams = serde_json::from_value(Value::Object(params))
                .map_err(|e| ErrorObject::new(ErrorCode::InvalidParams, e.to_string()))?;
            let call_num = if ctx.drop_after_first_call {
                // Already incremented in serve_streaming_connection before reaching here.
                ctx.service_call_count.load(Ordering::Acquire)
            } else {
                ctx.service_call_count.fetch_add(1, Ordering::AcqRel) + 1
            };
            if call_num == 1 {
                if let Some(stall) = ctx.stall_first {
                    thread::sleep(stall);
                }
            }
            let mut out = Map::new();
            out.insert("service_id".into(), Value::String(call.service_id));
            out.insert("action".into(), Value::String(call.action));
            out.insert("call_num".into(), json!(call_num));
            out.insert("echo".into(), Value::Object(call.arguments));
            Ok(out)
        }
        other => Err(ErrorObject::new(
            ErrorCode::MethodNotFound,
            format!("unsupported mock method '{other}'"),
        )),
    }
}

fn read_json_line_with_timeout(
    reader: &mut BufReader<UnixStream>,
    timeout: Duration,
) -> Result<Value, Box<dyn std::error::Error>> {
    reader.get_ref().set_read_timeout(Some(timeout))?;
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err("unexpected EOF reading MCP stdout".into());
    }
    Ok(serde_json::from_str(line.trim())?)
}

fn read_child_line_with_timeout(
    rx: &Receiver<Result<Value, String>>,
    timeout: Duration,
) -> Result<Value, Box<dyn std::error::Error>> {
    match rx.recv_timeout(timeout) {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(e)) => Err(e.into()),
        Err(e) => Err(format!("timed out waiting for MCP child stdout line: {e}").into()),
    }
}

#[test]
fn compiled_owo_mcp_initialize_and_ping_succeed_while_owod_offline() -> TestResult {
    let scratch = ScratchDir::new("offline")?;
    let owo_home = scratch.path().join("owo-home");
    let missing_sock = scratch.path().join("owod.sock");

    let mut child = common::sandboxed_owo_cmd(scratch.path(), &owo_home)?
        .arg("mcp")
        .env("OWO_CTL_SOCK", &missing_sock)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdin = child.stdin.take().ok_or("missing child stdin")?;
    let stdout = child.stdout.take().ok_or("missing child stdout")?;
    let mut reader = BufReader::new(stdout);

    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
    )?;
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":2,"method":"ping"}))?;
    stdin.flush()?;
    drop(stdin);

    let mut lines = Vec::new();
    let mut line = String::new();
    while reader.read_line(&mut line)? > 0 {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(serde_json::from_str::<Value>(trimmed)?);
        }
        line.clear();
    }

    let status = child.wait()?;
    assert!(
        status.success(),
        "expected owo mcp to succeed initialize+ping while owod is offline, got status {status}"
    );
    assert_eq!(lines.len(), 2, "expected 2 JSON-RPC replies, got {lines:?}");
    assert_eq!(lines[0]["id"], json!(1));
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], json!("owo-mcp"));
    assert_eq!(lines[1]["id"], json!(2));
    assert_eq!(lines[1]["result"], json!({}));
    Ok(())
}

#[test]
fn mcp_lazy_initialize_ping_and_boot_reconciling_recovery() -> TestResult {
    let scratch = ScratchDir::new("boot")?;
    let sock_path = scratch.path().join("owod.sock");

    let mut server = McpServer::connect_lazy_with_policy(
        sock_path.clone(),
        Duration::from_secs(2),
        permissive_policy(),
    )
    .with_retry_schedule(vec![Duration::from_millis(20); 4], thread::sleep);

    // 1. Before owod is listening, initialize and ping succeed without dialing.
    let init = server
        .handle_json_rpc(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
        .ok_or("missing initialize response")?;
    assert_eq!(init["result"]["serverInfo"]["name"], json!("owo-mcp"));
    assert!(!server.is_connected());

    let ping = server
        .handle_json_rpc(&json!({"jsonrpc":"2.0","id":2,"method":"ping"}))
        .ok_or("missing ping response")?;
    assert_eq!(ping["result"], json!({}));
    assert!(!server.is_connected());

    // 2. Start hub with two boot_reconciling rejections before succeeding -> tools/list recovers.
    let _hub = StreamingHub::start(
        sock_path,
        StreamingHubConfig {
            hub_epoch: 1,
            products: vec![make_product("mux", "ping", "Ping mux")],
            boot_reconciling_discover_count: 2,
            stall_first_service_call: None,
            drop_after_first_service_call: false,
        },
    )?;

    let list_resp = server
        .handle_json_rpc(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}))
        .ok_or("missing tools/list response")?;
    let tools = list_resp["result"]["tools"]
        .as_array()
        .ok_or("tools array missing after boot_reconciling recovery")?;
    assert!(tools.iter().any(|t| t["name"] == json!("owo_mux_ping")));
    assert!(server.is_connected());
    Ok(())
}

#[test]
fn mcp_survives_live_owod_restart_on_tools_list_and_tools_call() -> TestResult {
    let scratch = ScratchDir::new("restart")?;
    let sock_path = scratch.path().join("owod.sock");

    let hub_gen1 = StreamingHub::start(
        sock_path.clone(),
        StreamingHubConfig {
            hub_epoch: 1,
            products: vec![make_product("mux", "old_action", "Gen1 tool")],
            boot_reconciling_discover_count: 0,
            stall_first_service_call: None,
            drop_after_first_service_call: false,
        },
    )?;

    let mut server = McpServer::connect_lazy_with_policy(
        sock_path.clone(),
        Duration::from_secs(2),
        permissive_policy(),
    )
    .with_retry_schedule(vec![Duration::from_millis(25); 5], thread::sleep);

    let list1 = server.list_tools()?;
    assert!(list1.find_tool("owo_mux_old_action").is_some());

    // Restart owod cleanly: tear down Gen 1 and bring up Gen 2 with a new catalog and epoch.
    hub_gen1.shutdown();
    let hub_gen2 = StreamingHub::start(
        sock_path.clone(),
        StreamingHubConfig {
            hub_epoch: 2,
            products: vec![make_product("mux", "new_action", "Gen2 tool")],
            boot_reconciling_discover_count: 0,
            stall_first_service_call: None,
            drop_after_first_service_call: false,
        },
    )?;

    let list2 = server.list_tools()?;
    assert!(list2.find_tool("owo_mux_new_action").is_some());
    assert!(list2.find_tool("owo_mux_old_action").is_none());

    // Restart owod again right before tools/call -> transparently reconnects and invokes action.
    hub_gen2.shutdown();
    let _hub_gen3 = StreamingHub::start(
        sock_path,
        StreamingHubConfig {
            hub_epoch: 3,
            products: vec![make_product("mux", "new_action", "Gen3 tool")],
            boot_reconciling_discover_count: 0,
            stall_first_service_call: None,
            drop_after_first_service_call: false,
        },
    )?;

    let call_resp = server
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": "owo_mux_new_action", "arguments": { "k": "v" } }
        }))
        .ok_or("missing tools/call response")?;
    assert_eq!(call_resp["result"]["isError"], json!(false));
    assert_eq!(call_resp["result"]["structuredContent"]["action"], json!("new_action"));
    assert_eq!(call_resp["result"]["structuredContent"]["echo"]["k"], json!("v"));
    Ok(())
}

#[test]
fn mcp_multiplexed_pushes_tools_list_changed_while_idle_and_survives_idle_restart() -> TestResult {
    let scratch = ScratchDir::new("idle-mux")?;
    let sock_path = scratch.path().join("owod.sock");

    let hub_gen1 = StreamingHub::start(
        sock_path.clone(),
        StreamingHubConfig {
            hub_epoch: 10,
            products: vec![make_product("mux", "first", "First tool")],
            boot_reconciling_discover_count: 0,
            stall_first_service_call: None,
            drop_after_first_service_call: false,
        },
    )?;

    let (stdin_read, mut stdin_write) = UnixStream::pair()?;
    let (stdout_read, stdout_write) = UnixStream::pair()?;
    let mut stdout_reader = BufReader::new(stdout_read);

    let sock_for_server = sock_path.clone();
    let server_thread = thread::spawn(move || {
        let mut server = McpServer::connect_lazy_with_policy(
            sock_for_server,
            Duration::from_secs(2),
            permissive_policy(),
        );
        server.serve_stdio_multiplexed(stdin_read, stdout_write)
    });

    writeln!(
        stdin_write,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
    )?;
    writeln!(
        stdin_write,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})
    )?;
    stdin_write.flush()?;

    let r1 = read_json_line_with_timeout(&mut stdout_reader, Duration::from_secs(3))?;
    assert_eq!(r1["id"], json!(1));
    let r2 = read_json_line_with_timeout(&mut stdout_reader, Duration::from_secs(3))?;
    assert_eq!(r2["id"], json!(2));

    // Verify MCP subscribed to registry.changed + config.changed on connect.
    {
        let topics = hub_gen1
            .subscribed_topics
            .lock()
            .map_err(|_| "subscribed_topics lock poisoned")?;
        assert!(topics.iter().any(|t| t == "registry.changed"));
        assert!(topics.iter().any(|t| t == "config.changed"));
    }

    // 1. Idle Ping -> Pong keeps the connection alive without stdin traffic.
    hub_gen1.push_tx.send(PushCmd::Ping(777))?;
    let pong_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let saw_pong = hub_gen1
            .pongs_seen
            .lock()
            .map_err(|_| "pongs_seen lock poisoned")?
            .contains(&777);
        if saw_pong {
            break;
        }
        assert!(Instant::now() < pong_deadline, "timed out waiting for idle Pong(777)");
        thread::sleep(Duration::from_millis(10));
    }

    // 2. While stdin is completely idle, EventBus `event.emit` with topic `registry.changed`
    //    immediately pushes `notifications/tools/list_changed`.
    let mut ev_params = Map::new();
    ev_params.insert("topic".into(), json!("registry.changed"));
    ev_params.insert("source_service".into(), json!("owod"));
    ev_params.insert("payload".into(), json!({"service_id": "ptyd"}));
    hub_gen1.push_tx.send(PushCmd::Notify {
        method: "event.emit".into(),
        seq: Some(1),
        params: ev_params,
    })?;
    let note1 = read_json_line_with_timeout(&mut stdout_reader, Duration::from_secs(3))?;
    assert_eq!(note1["method"], json!("notifications/tools/list_changed"));

    // 3. Direct `registry.changed` notification while idle also pushes immediately.
    hub_gen1.push_tx.send(PushCmd::Notify {
        method: "registry.changed".into(),
        seq: Some(2),
        params: Map::new(),
    })?;
    let note2 = read_json_line_with_timeout(&mut stdout_reader, Duration::from_secs(3))?;
    assert_eq!(note2["method"], json!("notifications/tools/list_changed"));

    // 4. `config.changed` for `plugins.enabled` while idle also pushes immediately.
    let mut cfg_ev = Map::new();
    cfg_ev.insert("topic".into(), json!("config.changed"));
    cfg_ev.insert("source_service".into(), json!("owod"));
    cfg_ev.insert("payload".into(), json!({"changed_keys": ["plugins.enabled"]}));
    hub_gen1.push_tx.send(PushCmd::Notify {
        method: "event.emit".into(),
        seq: Some(3),
        params: cfg_ev,
    })?;
    let note3 = read_json_line_with_timeout(&mut stdout_reader, Duration::from_secs(3))?;
    assert_eq!(note3["method"], json!("notifications/tools/list_changed"));

    // 5. Live owod restart while idle: send hub.draining, shut down Gen 1, start Gen 2.
    hub_gen1.push_tx.send(PushCmd::Notify {
        method: "hub.draining".into(),
        seq: None,
        params: Map::new(),
    })?;
    thread::sleep(Duration::from_millis(30));
    hub_gen1.shutdown();

    let _hub_gen2 = StreamingHub::start(
        sock_path,
        StreamingHubConfig {
            hub_epoch: 11,
            products: vec![make_product("ptyd", "spawn", "Spawn PTY")],
            boot_reconciling_discover_count: 0,
            stall_first_service_call: None,
            drop_after_first_service_call: false,
        },
    )?;

    // Idle reconnect picks up new hub_epoch and emits notifications/tools/list_changed automatically.
    let note_restart = read_json_line_with_timeout(&mut stdout_reader, Duration::from_secs(3))?;
    assert_eq!(
        note_restart["method"],
        json!("notifications/tools/list_changed")
    );

    writeln!(
        stdin_write,
        "{}",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/list"})
    )?;
    stdin_write.flush()?;
    let r3 = read_json_line_with_timeout(&mut stdout_reader, Duration::from_secs(3))?;
    assert_eq!(r3["id"], json!(3));
    let tools3 = r3["result"]["tools"]
        .as_array()
        .ok_or("missing tools after idle restart")?;
    assert!(tools3.iter().any(|t| t["name"] == json!("owo_ptyd_spawn")));

    drop(stdin_write);
    let exit = server_thread.join().map_err(|_| "server thread panicked")?;
    exit?;
    Ok(())
}

#[test]
fn mcp_security_error_fails_closed_zero_retries_and_timeout_does_not_duplicate_call() -> TestResult
{
    let scratch = ScratchDir::new("sec-timeout")?;

    // 1. Symlinked socket fails closed with zero retries.
    let real_target = scratch.path().join("target.sock");
    fs::write(&real_target, b"")?;
    let symlink_sock = scratch.path().join("owod.sock");
    symlink(&real_target, &symlink_sock)?;

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_bg = Arc::clone(&attempts);
    let sock_for_sec = symlink_sock.clone();
    let mut sec_server = McpServer::with_connector(move || {
        attempts_bg.fetch_add(1, Ordering::AcqRel);
        RpcClient::connect_with_policy(&sock_for_sec, Duration::from_millis(200), &permissive_policy())
    })
    .with_retry_schedule(vec![Duration::from_millis(5); 4], |_| {});

    let sec_err = sec_server.list_tools();
    assert!(
        matches!(sec_err, Err(owo_cli::rpc_client::RpcError::Ctl(CtlError::SymlinkRefused(_)))),
        "expected SymlinkRefused, got {sec_err:?}"
    );
    assert_eq!(
        attempts.load(Ordering::Acquire),
        1,
        "security error MUST fail closed with zero retries"
    );

    // 2. Timed-out tools/call MUST NOT duplicate side effects, yet clears poisoned stream for next call.
    let timeout_sock = scratch.path().join("timeout.sock");
    let hub = StreamingHub::start(
        timeout_sock.clone(),
        StreamingHubConfig {
            hub_epoch: 1,
            products: vec![make_product("mux", "mutate", "Stateful mutation")],
            boot_reconciling_discover_count: 0,
            stall_first_service_call: Some(Duration::from_millis(350)),
            drop_after_first_service_call: false,
        },
    )?;

    let mut server = McpServer::connect_lazy_with_policy(
        timeout_sock,
        Duration::from_millis(120),
        permissive_policy(),
    )
    .with_retry_schedule(vec![Duration::from_millis(10); 3], thread::sleep);

    let first_call = server
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "owo_mux_mutate", "arguments": {"op": "once"} }
        }))
        .ok_or("missing first call reply")?;
    assert_eq!(first_call["result"]["isError"], json!(true));
    assert_eq!(
        hub.service_call_count.load(Ordering::Acquire),
        1,
        "timed-out tools/call MUST NOT be replayed"
    );
    assert!(
        !server.is_connected(),
        "poisoned stream after timeout must be dropped so subsequent calls recover"
    );

    // Wait for stalled mock handler thread to finish its sleep and accept next connection.
    thread::sleep(Duration::from_millis(300));
    let second_call = server
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "owo_mux_mutate", "arguments": {"op": "second"} }
        }))
        .ok_or("missing second call reply")?;
    assert_eq!(second_call["result"]["isError"], json!(false));
    assert_eq!(second_call["result"]["structuredContent"]["call_num"], json!(2));
    assert_eq!(hub.service_call_count.load(Ordering::Acquire), 2);
    Ok(())
}

#[test]
fn compiled_owo_mcp_binary_survives_restart_and_pushes_idle_list_changed() -> TestResult {
    let scratch = ScratchDir::new("bin-e2e")?;
    let owo_home = scratch.path().join("owo-home");
    let sock_path = scratch.path().join("owod.sock");

    // Start real `owo mcp` BEFORE any hub is listening.
    let mut child = common::sandboxed_owo_cmd(scratch.path(), &owo_home)?
        .arg("mcp")
        .env("OWO_CTL_SOCK", &sock_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdin = child.stdin.take().ok_or("missing child stdin")?;
    let stdout = child.stdout.take().ok_or("missing child stdout")?;
    let (line_tx, line_rx) = mpsc::channel::<Result<Value, String>>();
    let reader_handle = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        let parsed = serde_json::from_str::<Value>(trimmed)
                            .map_err(|e| format!("parse child stdout '{trimmed}': {e}"));
                        if line_tx.send(parsed).is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = line_tx.send(Err(e.to_string()));
                    break;
                }
            }
        }
    });

    // 1. initialize succeeds while owod is not running yet.
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
    )?;
    stdin.flush()?;
    let init = read_child_line_with_timeout(&line_rx, Duration::from_secs(3))?;
    assert_eq!(init["id"], json!(1));
    assert_eq!(init["result"]["serverInfo"]["name"], json!("owo-mcp"));

    // 2. Start Gen 1 hub -> tools/list connects transparently.
    let hub1 = StreamingHub::start(
        sock_path.clone(),
        StreamingHubConfig {
            hub_epoch: 1,
            products: vec![make_product("mux", "alpha", "Alpha tool")],
            boot_reconciling_discover_count: 0,
            stall_first_service_call: None,
            drop_after_first_service_call: false,
        },
    )?;

    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})
    )?;
    stdin.flush()?;
    let list1 = read_child_line_with_timeout(&line_rx, Duration::from_secs(3))?;
    assert_eq!(list1["id"], json!(2));
    assert!(list1["result"]["tools"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|t| t["name"] == json!("owo_mux_alpha"))));

    // 3. Push registry.changed while stdin is completely idle -> immediate notification.
    let mut ev_params = Map::new();
    ev_params.insert("topic".into(), json!("registry.changed"));
    ev_params.insert("source_service".into(), json!("owod"));
    ev_params.insert("payload".into(), json!({"service_id": "ptyd"}));
    hub1.push_tx.send(PushCmd::Notify {
        method: "event.emit".into(),
        seq: Some(1),
        params: ev_params,
    })?;
    let idle_note = read_child_line_with_timeout(&line_rx, Duration::from_secs(3))?;
    assert_eq!(idle_note["method"], json!("notifications/tools/list_changed"));

    // 4. Restart hub live -> compiled `owo mcp` stays alive, reconnects, emits list_changed,
    //    and serves updated tools.
    hub1.shutdown();
    let _hub2 = StreamingHub::start(
        sock_path,
        StreamingHubConfig {
            hub_epoch: 2,
            products: vec![make_product("mux", "beta", "Beta tool")],
            boot_reconciling_discover_count: 0,
            stall_first_service_call: None,
            drop_after_first_service_call: false,
        },
    )?;
    let restart_note = read_child_line_with_timeout(&line_rx, Duration::from_secs(4))?;
    assert_eq!(
        restart_note["method"],
        json!("notifications/tools/list_changed")
    );

    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/list"})
    )?;
    stdin.flush()?;
    let list2 = read_child_line_with_timeout(&line_rx, Duration::from_secs(3))?;
    assert_eq!(list2["id"], json!(3));
    assert!(list2["result"]["tools"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|t| t["name"] == json!("owo_mux_beta"))));

    drop(stdin);
    let status = child.wait()?;
    reader_handle
        .join()
        .map_err(|_| "stdout reader thread panicked")?;
    assert!(status.success(), "expected compiled owo mcp clean exit, got {status}");
    Ok(())
}

#[test]
fn mcp_cold_start_offline_to_online_emits_list_changed_and_gates_pre_init() -> TestResult {
    let scratch = ScratchDir::new("cold-online")?;
    let sock_path = scratch.path().join("owod.sock");

    let (stdin_read, mut stdin_write) = UnixStream::pair()?;
    let (stdout_read, stdout_write) = UnixStream::pair()?;
    let mut stdout_reader = BufReader::new(stdout_read);

    // Put stdin_read in non-blocking mode to verify EAGAIN/WouldBlock never crashes the loop.
    stdin_read.set_nonblocking(true)?;

    let sock_for_server = sock_path.clone();
    let server_thread = thread::spawn(move || {
        let mut server = McpServer::connect_lazy_with_policy(
            sock_for_server,
            Duration::from_secs(2),
            permissive_policy(),
        )
        .with_retry_schedule(vec![Duration::from_millis(15); 2], thread::sleep);
        server.serve_stdio_multiplexed(stdin_read, stdout_write)
    });

    // 1. Initialize while owod is completely offline -> succeeds.
    writeln!(
        stdin_write,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
    )?;
    stdin_write.flush()?;
    let init = read_json_line_with_timeout(&mut stdout_reader, Duration::from_secs(3))?;
    assert_eq!(init["id"], json!(1));

    // 2. Initial tools/list fails while owod is offline -> returns -32000 and records offline failure.
    writeln!(
        stdin_write,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})
    )?;
    stdin_write.flush()?;
    let list_err = read_json_line_with_timeout(&mut stdout_reader, Duration::from_secs(3))?;
    assert_eq!(list_err["id"], json!(2));
    assert_eq!(list_err["error"]["code"], json!(-32000));

    // 3. Now owod comes online while MCP is idle -> idle reconnect emits list_changed!
    let _hub = StreamingHub::start(
        sock_path,
        StreamingHubConfig {
            hub_epoch: 1,
            products: vec![make_product("mux", "ready", "Now online")],
            boot_reconciling_discover_count: 0,
            stall_first_service_call: None,
            drop_after_first_service_call: false,
        },
    )?;

    let online_note = read_json_line_with_timeout(&mut stdout_reader, Duration::from_secs(4))?;
    assert_eq!(
        online_note["method"],
        json!("notifications/tools/list_changed")
    );

    drop(stdin_write);
    let exit = server_thread.join().map_err(|_| "server thread panicked")?;
    exit?;
    Ok(())
}

#[test]
fn mcp_midflight_eof_on_mutation_does_not_replay_and_kernel_tool_recovers_on_restart() -> TestResult
{
    let scratch = ScratchDir::new("at-most-once")?;
    let sock_path = scratch.path().join("owod.sock");

    let hub = StreamingHub::start(
        sock_path.clone(),
        StreamingHubConfig {
            hub_epoch: 1,
            products: vec![make_product("mux", "write_once", "Non-idempotent write")],
            boot_reconciling_discover_count: 0,
            stall_first_service_call: None,
            drop_after_first_service_call: true,
        },
    )?;

    let mut server = McpServer::connect_lazy_with_policy(
        sock_path.clone(),
        Duration::from_secs(2),
        permissive_policy(),
    )
    .with_retry_schedule(vec![Duration::from_millis(15); 3], thread::sleep);

    // 1. Mid-flight EOF after send_request MUST NOT replay service.call (`call_count == 1`).
    let first = server
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "owo_mux_write_once", "arguments": {"n": 1} }
        }))
        .ok_or("missing first reply")?;
    assert_eq!(first["result"]["isError"], json!(true));
    assert_eq!(
        hub.service_call_count.load(Ordering::Acquire),
        1,
        "mid-flight EOF after send_request MUST NOT double-execute a non-idempotent mutation"
    );

    // 2. Subsequent call transparently reconnects and succeeds.
    let second = server
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "owo_mux_write_once", "arguments": {"n": 2} }
        }))
        .ok_or("missing second reply")?;
    assert_eq!(second["result"]["isError"], json!(false));
    assert_eq!(hub.service_call_count.load(Ordering::Acquire), 2);

    // 3. Direct kernel tool (`owo_config_get`, bypassing `list_tools`) transparently reconnects
    //    immediately after a live hub restart.
    hub.shutdown();
    let _hub2 = StreamingHub::start(
        sock_path,
        StreamingHubConfig {
            hub_epoch: 2,
            products: Vec::new(),
            boot_reconciling_discover_count: 0,
            stall_first_service_call: None,
            drop_after_first_service_call: false,
        },
    )?;
    let cfg_resp = server
        .handle_json_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "owo_config_get", "arguments": {} }
        }))
        .ok_or("missing owo_config_get reply after restart")?;
    assert_eq!(cfg_resp["result"]["isError"], json!(false));
    assert_eq!(cfg_resp["result"]["structuredContent"]["found"], json!(true));
    Ok(())
}
