//! Tier 5 Control Parity + live `owod.sock` security tests for `#482`:
//! - Replays an approval-gated fake-`pi --mode rpc` turn (`confirm` + `select` + `input`)
//!   across Mux UI (`mux.inject` + `mux.capture`), `owo ptyd helper` CLI, and `owo_ptyd_helper`
//!   MCP against an isolated `HubServer` + `PtydDaemon`.
//! - Proves live kernel-verified `LOCAL_PEERPID` self-approval prevention (`PTY_ANCESTRY_DENIED`)
//!   when a subprocess inside `pi`'s process group connects directly to `owod.sock` and tries to
//!   call `ptyd.helper { op: "approve" }`.

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::{parse_service_call_arguments, RpcClient};
use owo_ctl::{
    CaptureRequest, ClientIdentity, CtlClient, ErrorCode, HelloParams, InjectBatchParams,
    InjectEvent, PeerRole, MAX_FRAME_BYTES, PROTOCOL_NAME, PROTOCOL_VERSION,
};
use owo_mux::{
    audio_queue::MockAudioBackend,
    clock::UptimeClock,
    render_target::MetalOffscreenTarget,
    runtime_bridge::{run_owod_mux_loop, MuxRuntime},
};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};
use std::{
    fs,
    io::Cursor,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const RPC_LIMIT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug)]
enum Surface {
    MuxUi,
    Cli,
    Mcp,
}

fn until(mut ready: impl FnMut() -> TestResult<bool>) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready()? {
        if Instant::now() >= deadline {
            return Err("timed out waiting for isolated hub state".into());
        }
        thread::sleep(Duration::from_millis(15));
    }
    Ok(())
}

fn invoke_ptyd_helper(surface: Surface, socket: &Path, input: Value) -> TestResult<Value> {
    match surface {
        Surface::Cli => {
            let owo_cli::Route::ServiceCall {
                service,
                action,
                args,
            } = owo_cli::parse_route(&["ptyd", "helper", "--json", &input.to_string()])
            else {
                return Err("CLI no longer routes ptyd helper".into());
            };
            let args = parse_service_call_arguments(&service, &action, &args)?;
            let mut cli = RpcClient::connect(socket, RPC_LIMIT)?;
            Ok(match cli.dispatch_dynamic(&service, &action, args, None) {
                Ok(reply) => Value::Object(reply),
                Err(e) => Value::String(e.format_three_part()),
            })
        }
        Surface::Mcp => {
            let request = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "owo_ptyd_helper",
                    "arguments": input
                }
            });
            let mut mcp = McpServer::new(RpcClient::connect(socket, RPC_LIMIT)?);
            let mut bytes = Vec::new();
            mcp.serve_stdio(Cursor::new(format!("{request}\n")), &mut bytes)?;
            let lines = String::from_utf8(bytes)?;
            let replies = lines
                .lines()
                .map(serde_json::from_str::<Value>)
                .collect::<Result<Vec<_>, _>>()?;
            let responses: Vec<_> = replies.iter().filter(|r| r["id"] == 1).collect();
            assert_eq!(responses.len(), 1);
            let body = &responses[0]["result"];
            let text = body["content"][0]["text"]
                .as_str()
                .ok_or("MCP response missing text")?;
            Ok(if body["isError"].as_bool().ok_or("missing MCP isError")? {
                Value::String(text.into())
            } else {
                serde_json::from_str(text)?
            })
        }
        Surface::MuxUi => Err("MuxUi drives via mux.inject, not direct helper RPC".into()),
    }
}

fn submit_text(text: &str) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::Text { text: text.into() },
            InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: Vec::new(),
                count: 1,
            },
        ],
        extra: Map::new(),
    }
}

fn write_approval_fake_pi(root: &Path, calls_file: &Path, resp_file: &Path) -> TestResult {
    let script = format!(
        r#"#!/bin/sh
if [ "$1" != "--mode" ] || [ "$2" != "rpc" ] || [ "$3" != "--no-session" ]; then
  echo "bad argv: $*" >&2
  exit 9
fi
echo "run" >> "{calls}"
IFS= read -r _prompt
printf '{{"type":"extension_ui_request","id":"p5-c","method":"confirm","title":"Approve Deploy","message":"Proceed with release?"}}\n'
IFS= read -r r1
printf '%s\n' "$r1" >> "{resp}"
printf '{{"type":"extension_ui_request","id":"p5-s","method":"select","title":"Pick Region","message":"Choose region","options":["us-east","eu-west"]}}\n'
IFS= read -r r2
printf '%s\n' "$r2" >> "{resp}"
printf '{{"type":"extension_ui_request","id":"p5-i","method":"input","title":"Release Tag","message":"Enter tag","placeholder":"v2.0"}}\n'
IFS= read -r r3
printf '%s\n' "$r3" >> "{resp}"
printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"approved deploy eu-west v2.4"}}]}}}}\n'
printf '{{"type":"agent_settled"}}\n'
IFS= read -r _stats
printf '{{"type":"response","command":"get_session_stats","success":true,"data":{{"tokens":{{"total":33}},"cost":0.006,"contextUsage":{{"percent":3.3}}}}}}\n'
"#,
        calls = calls_file.display(),
        resp = resp_file.display()
    );
    let fake_pi = root.join("pi");
    fs::write(&fake_pi, script)?;
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o700))?;
    fs::write(calls_file, "")?;
    fs::write(resp_file, "")?;
    Ok(())
}

fn exercise_surface(root: &Path, surface: Surface) -> TestResult<Value> {
    let socket = root.join("owod.sock");
    let calls_file = root.join("calls.log");
    let resp_file = root.join("responses.jsonl");
    write_approval_fake_pi(root, &calls_file, &resp_file)?;

    let mut server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let data = root.join("ptyd");
    fs::create_dir(&data)?;
    let mut service = PtydService::open(PtydConfig::in_dir(&data))?;
    service.set_helper_search_path(root.as_os_str().to_owned());
    let mut daemon = PtydDaemon::start(socket.clone(), service)?;
    until(|| Ok(daemon.is_connected()))?;

    let mut observer = RpcClient::connect(&socket, RPC_LIMIT)?;
    observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(
            json!({"title":"Base","session_id":"local-1","program":"/bin/cat","cwd":root}),
        )?,
        None,
    )?;

    let result = match surface {
        Surface::MuxUi => {
            let mux = Arc::new(Mutex::new(
                MuxRuntime::new_live(
                    UptimeClock::new(),
                    MetalOffscreenTarget::new()?,
                    MockAudioBackend::new(),
                    false,
                    Some(root.to_owned()),
                )?
                .with_owo_home(root.to_owned()),
            ));
            let stop = Arc::new(AtomicBool::new(false));
            let worker = {
                let signal = stop.clone();
                let path = socket.clone();
                let runtime = mux.clone();
                thread::spawn(move || run_owod_mux_loop(&path, runtime, signal))
            };
            let run_res = (|| -> TestResult<Value> {
                until(|| {
                    Ok(mux
                        .lock()
                        .map_err(|_| "mux lock")?
                        .shell()
                        .terminal()
                        .is_attached())
                })?;
                {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
                    rt.set_helper_agent_timeout(Duration::from_secs(8));
                    rt.apply_config_map(&serde_json::from_value(
                        json!({"display.mode":"fun","helper.agent":"pi"}),
                    )?)?;
                    let open = rt.inject(&InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![InjectEvent::KeyTap {
                            key: "k".into(),
                            modifiers: vec!["cmd".into()],
                            count: 2,
                        }],
                        extra: Map::new(),
                    })?;
                    assert!(open.helper_modal_open);
                    let _ = rt.inject(&submit_text("deploy now"))?;
                }

                // Step 1: Wait for inline Confirm Micro-Approval Card, verify capture, press Enter.
                until(|| {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
                    rt.poll_helper_agent();
                    Ok(rt
                        .shell()
                        .helper_pending_approval()
                        .is_some_and(|a| a.title == "Approve Deploy"))
                })?;
                {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
                    let cap_png = root.join("approval-card.png");
                    let cap = rt.capture(&CaptureRequest {
                        surface: Some("mux".into()),
                        out_path: Some(cap_png.to_string_lossy().into_owned()),
                        width: Some(1_280),
                        height: Some(800),
                        scale: Some(1.0),
                        include_layout_rects: true,
                        host_id: None,
                        extra: Map::new(),
                    })?;
                    assert!(cap_png.exists() && cap.width == 1_280);
                    let has_card_rect = cap
                        .layout_rects
                        .as_ref()
                        .is_some_and(|rects| rects.iter().any(|r| r.id == "helper_approval_card"));
                    assert!(has_card_rect, "mux.capture must expose helper_approval_card rect");
                    let (scene, _) = rt.shell_mut().build_scene(1_280, 800, 1.0, 1_000)?;
                    assert!(
                        scene
                            .texts
                            .iter()
                            .any(|t| t.id == "helper_brain_txt" && t.text == "BRAIN: PI"),
                        "missing BRAIN: PI in captured scene"
                    );
                    assert!(
                        scene
                            .texts
                            .iter()
                            .any(|t| t.id == "helper_approval_title" && t.text == "Approve Deploy"),
                        "missing inline approval card title in captured scene"
                    );
                    let _ = rt.inject(&InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![InjectEvent::KeyTap {
                            key: "Enter".into(),
                            modifiers: Vec::new(),
                            count: 1,
                        }],
                        extra: Map::new(),
                    })?;
                }

                // Step 2: Wait for Select card, press Down + Enter to pick "eu-west".
                until(|| {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
                    rt.poll_helper_agent();
                    Ok(rt
                        .shell()
                        .helper_pending_approval()
                        .is_some_and(|a| a.title == "Pick Region"))
                })?;
                {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
                    let _ = rt.inject(&InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![
                            InjectEvent::KeyTap {
                                key: "Down".into(),
                                modifiers: Vec::new(),
                                count: 1,
                            },
                            InjectEvent::KeyTap {
                                key: "Enter".into(),
                                modifiers: Vec::new(),
                                count: 1,
                            },
                        ],
                        extra: Map::new(),
                    })?;
                }

                // Step 3: Wait for Input card, type "v2.4" + Enter.
                until(|| {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
                    rt.poll_helper_agent();
                    Ok(rt
                        .shell()
                        .helper_pending_approval()
                        .is_some_and(|a| a.title == "Release Tag"))
                })?;
                {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
                    let _ = rt.inject(&submit_text("v2.4"))?;
                }

                let mut outcome = Value::Null;
                until(|| {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
                    rt.poll_helper_agent();
                    if rt.shell().is_helper_thinking() {
                        return Ok(false);
                    }
                    outcome = Value::Object(observer.dispatch_dynamic(
                        "ptyd",
                        "helper",
                        serde_json::from_value(json!({"op":"result","id":1}))?,
                        None,
                    )?);
                    Ok(outcome["done"] == true)
                })?;
                let rt = mux.lock().map_err(|_| "mux lock")?;
                assert!(
                    rt.shell()
                        .helper_lines()
                        .iter()
                        .any(|l| l.text.contains("approved deploy eu-west v2.4")),
                    "Mux transcript must show final approved reply"
                );
                assert!(rt.shell().helper_pending_approval().is_none());
                Ok(outcome)
            })();
            stop.store(true, Ordering::SeqCst);
            worker.join().map_err(|_| "Mux worker panic")??;
            run_res
        }
        Surface::Cli | Surface::Mcp => {
            let started = invoke_ptyd_helper(
                surface,
                &socket,
                json!({
                    "op": "start",
                    "turn": {
                        "agent": "pi",
                        "prompt": "deploy now",
                        "cwd": root,
                        "timeout_ms": 8000
                    }
                }),
            )?;
            let id = started["id"].as_u64().ok_or("missing turn id")?;

            let steps: [(&str, &str, Option<&str>); 3] = [
                ("Approve Deploy", "allow", None),
                ("Pick Region", "value", Some("eu-west")),
                ("Release Tag", "value", Some("v2.4")),
            ];
            for (expected_title, decision, val) in steps {
                let mut approval_id = String::new();
                until(|| {
                    let res = invoke_ptyd_helper(surface, &socket, json!({"op":"result","id":id}))?;
                    if let Some(pa) = res.get("pending_approval") {
                        if pa.get("title").and_then(Value::as_str) == Some(expected_title) {
                            approval_id = pa
                                .get("approval_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            return Ok(!approval_id.is_empty());
                        }
                    }
                    Ok(false)
                })?;
                let mut req = json!({
                    "op": "approve",
                    "id": id,
                    "approval_id": approval_id,
                    "decision": decision
                });
                if let Some(v) = val {
                    req["value"] = json!(v);
                }
                let ack = invoke_ptyd_helper(surface, &socket, req)?;
                assert_eq!(ack["resolved"], json!(true), "{ack}");
            }

            let mut outcome = Value::Null;
            until(|| {
                outcome = invoke_ptyd_helper(surface, &socket, json!({"op":"result","id":id}))?;
                Ok(outcome["done"] == true)
            })?;
            Ok(outcome)
        }
    }?;

    let responses: Vec<Value> = fs::read_to_string(&resp_file)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let executions = fs::read_to_string(&calls_file)?.lines().count();
    daemon.stop();
    server.stop();

    assert_eq!(result["reply"], json!("approved deploy eu-west v2.4"));
    assert_eq!(result["usage"]["tokens"], json!(33));
    assert_eq!(executions, 1);
    assert_eq!(
        responses,
        vec![
            json!({"type":"extension_ui_response","id":"p5-c","confirmed":true}),
            json!({"type":"extension_ui_response","id":"p5-s","value":"eu-west"}),
            json!({"type":"extension_ui_response","id":"p5-i","value":"v2.4"}),
        ]
    );
    Ok(json!({
        "state": result,
        "executions": executions,
        "responses": responses,
    }))
}

#[test]
fn ticket_482_tier5_helper_pi_approval_parity_mux_cli_mcp() -> TestResult {
    let mut baseline: Option<Value> = None;
    for surface in [Surface::MuxUi, Surface::Cli, Surface::Mcp] {
        let root = std::env::temp_dir().join(format!(
            "t5-482-{}-{surface:?}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let res = exercise_surface(&root, surface);
        let _ = fs::remove_dir_all(&root);
        let trace = res?;
        println!(
            "{}",
            json!({
                "action": "ptyd.helper",
                "feature": "pi_approval_bridge",
                "surface": format!("{surface:?}"),
                "trace": trace
            })
        );
        if let Some(expected) = &baseline {
            assert_eq!(&trace, expected, "surface {surface:?} diverged from baseline");
        } else {
            baseline = Some(trace.clone());
        }
        // Negative comparator check: synthetic extra approval write must diverge.
        let mut divergent = trace;
        divergent["executions"] = json!(2);
        assert_ne!(Some(divergent), baseline);
    }
    Ok(())
}

#[test]
fn ticket_482_live_owod_self_approval_pty_ancestry_denied_and_replay_conflict() -> TestResult {
    let root = std::env::temp_dir().join(format!("t5-482a-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let socket = root.join("owod.sock");
    let self_out = root.join("self_attempt.txt");
    let resp_log = root.join("responses.jsonl");

    // Helper Python one-liner run INSIDE fake `pi`'s process group that performs a raw
    // length-prefixed `hello` + `service.call(ptyd.helper { op: "approve" })` over `owod.sock`
    // so `owod` stamps its kernel-verified `LOCAL_PEERPID` and `owo-ptyd` rejects it!
    let hello_template = serde_json::to_string(&owo_ctl::Envelope::Req {
        id: 1,
        method: "hello".to_owned(),
        params: serde_json::from_value(serde_json::to_value(HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: PROTOCOL_VERSION,
            spec_version: None,
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Client,
            client: ClientIdentity {
                instance_id: "rogue-pi".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                pid: 1,
                service_id: None,
            },
            capabilities: vec!["service.call".to_owned()],
            features: Vec::new(),
            required_features: Vec::new(),
        })?)?,
    })?;
    let attacker_py = root.join("self_approve.py");
    fs::write(
        &attacker_py,
        format!(
            r#"import json, os, socket, struct, sys
sock_path, turn_id, approval_id = sys.argv[1], int(sys.argv[2]), sys.argv[3]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
def send(obj):
    raw = json.dumps(obj).encode()
    s.sendall(struct.pack(">I", len(raw)) + raw)
def recv():
    hdr = b""
    while len(hdr) < 4:
        chunk = s.recv(4 - len(hdr))
        if not chunk:
            raise RuntimeError("eof")
        hdr += chunk
    n = struct.unpack(">I", hdr)[0]
    body = b""
    while len(body) < n:
        chunk = s.recv(n - len(body))
        if not chunk:
            raise RuntimeError("eof")
        body += chunk
    return json.loads(body.decode())
hello = json.loads({hello_json:?})
hello["params"]["client"]["pid"] = os.getpid()
send(hello)
hres = recv()
if not (hres.get("type") == "res" and hres.get("ok") is True):
    print(json.dumps(hres))
    sys.exit(0)
send({{
    "type": "req",
    "id": 3,
    "method": "service.call",
    "params": {{
        "service_id": "ptyd",
        "action": "helper",
        "arguments": {{
            "op": "approve",
            "id": turn_id,
            "approval_id": approval_id,
            "decision": "allow"
        }}
    }}
}})
print(json.dumps(recv()))
"#,
            hello_json = hello_template
        ),
    )?;

    let approval_id_file = root.join("approval_id.txt");
    let fake_pi = root.join("pi");
    fs::write(
        &fake_pi,
        format!(
            r#"#!/bin/sh
IFS= read -r _prompt
printf '{{"type":"extension_ui_request","id":"req-sec","method":"confirm","title":"Danger","message":"No self-approve"}}\n'
while [ ! -s "{aid_file}" ]; do /bin/sleep 0.02; done
aid=$(cat "{aid_file}")
/usr/bin/python3 "{attacker}" "{sock}" 1 "$aid" > "{self_out}.tmp" 2>&1
mv "{self_out}.tmp" "{self_out}"
IFS= read -r r1
printf '%s\n' "$r1" >> "{resp_log}"
printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"external approval succeeded"}}]}}}}\n'
printf '{{"type":"agent_settled"}}\n'
"#,
            aid_file = approval_id_file.display(),
            attacker = attacker_py.display(),
            sock = socket.display(),
            self_out = self_out.display(),
            resp_log = resp_log.display(),
        ),
    )?;
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o700))?;

    let mut server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&root))?)?;
    let data = root.join("ptyd");
    fs::create_dir(&data)?;
    let mut service = PtydService::open(PtydConfig::in_dir(&data))?;
    service.set_helper_search_path(root.as_os_str().to_owned());
    let mut daemon = PtydDaemon::start(socket.clone(), service)?;
    until(|| Ok(daemon.is_connected()))?;

    let mut client = CtlClient::connect(&socket, RPC_LIMIT)?;
    let _ = client.handshake(&HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: PROTOCOL_VERSION,
        spec_version: None,
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            instance_id: "external-human".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            service_id: None,
        },
        capabilities: vec!["service.call".to_owned()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;

    let _ = client.call(
        "service.call",
        serde_json::from_value(json!({
            "service_id": "ptyd",
            "action": "helper",
            "arguments": {
                "op": "start",
                "turn": { "agent": "pi", "prompt": "security", "cwd": root, "timeout_ms": 8000 }
            }
        }))?,
    )?;

    let mut approval_id = String::new();
    until(|| {
        let res = client.call(
            "service.call",
            serde_json::from_value(json!({
                "service_id": "ptyd",
                "action": "helper",
                "arguments": { "op": "result", "id": 1 }
            }))?,
        )?;
        if let Some(aid) = res
            .get("pending_approval")
            .and_then(|p| p.get("approval_id"))
            .and_then(Value::as_str)
        {
            approval_id = aid.to_owned();
            return Ok(true);
        }
        Ok(false)
    })?;

    // Unblock the rogue child inside `pi`'s process group so it attempts self-approval over `owod.sock`.
    fs::write(&approval_id_file, &approval_id)?;
    until(|| Ok(self_out.exists() && fs::metadata(&self_out)?.len() > 0))?;
    let raw_self_out = fs::read_to_string(&self_out)?;
    let self_reply: Value = serde_json::from_str(raw_self_out.trim())
        .map_err(|e| format!("failed to parse self_out ({e}): {raw_self_out}"))?;
    assert_eq!(
        self_reply["type"],
        json!("res"),
        "expected res envelope from owod.sock: {self_reply}"
    );
    assert_eq!(
        self_reply["ok"],
        json!(false),
        "self-approval over owod.sock must fail: {self_reply}"
    );
    assert_eq!(
        self_reply["error"]["code"],
        json!("PTY_ANCESTRY_DENIED"),
        "expected PTY_ANCESTRY_DENIED, got {self_reply}"
    );

    // External human caller succeeds, and replay fails with CONFLICT + zero extra writes.
    let ok = client.call(
        "service.call",
        serde_json::from_value(json!({
            "service_id": "ptyd",
            "action": "helper",
            "arguments": {
                "op": "approve",
                "id": 1,
                "approval_id": approval_id,
                "decision": "allow"
            }
        }))?,
    )?;
    assert_eq!(ok.get("resolved").and_then(Value::as_bool), Some(true));

    let replay_err = client
        .call(
            "service.call",
            serde_json::from_value(json!({
                "service_id": "ptyd",
                "action": "helper",
                "arguments": {
                    "op": "approve",
                    "id": 1,
                    "approval_id": approval_id,
                    "decision": "allow"
                }
            }))?,
        )
        .err()
        .ok_or("expected CONFLICT on replay")?;
    assert_eq!(replay_err.error_code(), ErrorCode::Conflict);

    until(|| {
        let res = client.call(
            "service.call",
            serde_json::from_value(json!({
                "service_id": "ptyd",
                "action": "helper",
                "arguments": { "op": "result", "id": 1 }
            }))?,
        )?;
        Ok(res.get("done").and_then(Value::as_bool) == Some(true))
    })?;

    let written_lines: Vec<Value> = fs::read_to_string(&resp_log)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(
        written_lines,
        vec![json!({"type":"extension_ui_response","id":"req-sec","confirmed":true})]
    );

    daemon.stop();
    server.stop();
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
