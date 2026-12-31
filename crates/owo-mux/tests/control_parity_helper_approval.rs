//! Tier 5 Control Parity + live `owod.sock` security tests for `#482`:
//! - Replays an approval-gated fake-`pi --mode rpc` turn (`confirm` + `select` + `input`)
//!   across Mux UI (`mux.inject` + `mux.capture`), `owo ptyd helper` CLI, and `owo_ptyd_helper`
//!   MCP against an isolated `HubServer` + `PtydDaemon`.
//! - Proves live kernel-verified `LOCAL_PEERPID` self-approval prevention (`PTY_ANCESTRY_DENIED`)
//!   when a subprocess inside `pi`'s process group connects directly to `owod.sock` and tries to
//!   call `ptyd.helper { op: "approve" }`.

mod common;

use common::{
    assert_parity_traces_match, assert_real_fault_rejected, invoke_cli_on_socket,
    invoke_mcp_on_socket, until_with, FixtureTempDir, IsolatedHub, MuxControlFixture,
};
use owo_ctl::{
    ClientIdentity, CtlClient, ErrorCode, HelloParams, InjectEvent, PeerRole, MAX_FRAME_BYTES,
    PROTOCOL_NAME, PROTOCOL_VERSION,
};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::Arc,
    time::Duration,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const RPC_LIMIT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug)]
enum Surface {
    MuxUi,
    Cli,
    Mcp,
}

fn until(ready: impl FnMut() -> TestResult<bool>) -> TestResult {
    until_with(Duration::from_secs(8), ready)
}

fn invoke_ptyd_helper(surface: Surface, socket: &Path, input: Value) -> TestResult<Value> {
    match surface {
        Surface::Cli => invoke_cli_on_socket(socket, "ptyd", "helper", input),
        Surface::Mcp => invoke_mcp_on_socket(socket, "ptyd", "helper", input),
        Surface::MuxUi => Err("MuxUi drives via mux.inject, not direct helper RPC".into()),
    }
}

fn submit_events(text: &str) -> Vec<InjectEvent> {
    vec![
        InjectEvent::Text { text: text.into() },
        InjectEvent::KeyTap {
            key: "Enter".into(),
            modifiers: Vec::new(),
            count: 1,
        },
    ]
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
case "$_prompt" in
  *"noop-dup"*)
    printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"dup"}}]}}}}\n'
    printf '{{"type":"agent_settled"}}\n'
    IFS= read -r _stats
    printf '{{"type":"response","command":"get_session_stats","success":true,"data":{{"tokens":{{"total":1}},"cost":0.0,"contextUsage":{{"percent":0.1}}}}}}\n'
    exit 0
    ;;
esac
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

fn exercise_surface(
    root: &Path,
    surface: Surface,
    inject_duplicate_leaf: bool,
) -> TestResult<Value> {
    let calls_file = root.join("calls.log");
    let resp_file = root.join("responses.jsonl");
    write_approval_fake_pi(root, &calls_file, &resp_file)?;

    let mut hub = IsolatedHub::start_in_dir(root)?;
    let socket = hub.socket().to_path_buf();
    let data = root.join("ptyd");
    fs::create_dir(&data)?;
    let mut service = PtydService::open(PtydConfig::in_dir(&data))?;
    service.set_helper_search_path(root.as_os_str().to_owned());
    let mut daemon = PtydDaemon::start(socket.clone(), service)?;
    until(|| Ok(daemon.is_connected()))?;

    let mut observer = hub.connect_client()?;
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
            let fixture = MuxControlFixture::builder("t5-482-ui")
                .attach_to_hub(&hub)
                .use_live_host_probe()
                .initial_cwd(root.to_owned())
                .with_runtime_setup(|rt| {
                    rt.set_helper_agent_timeout(Duration::from_secs(8));
                    rt.apply_config_map(&serde_json::from_value(json!({"helper.agent":"pi"}))?)?;
                    Ok(())
                })
                .spawn()?;
            let mux = Arc::clone(fixture.controller());
            let run_res = (|| -> TestResult<Value> {
                until(|| {
                    Ok(mux
                        .lock()
                        .map_err(|_| "mux lock")?
                        .runtime()
                        .shell()
                        .terminal()
                        .is_attached())
                })?;
                let mut open_and_submit = vec![InjectEvent::KeyTap {
                    key: "k".into(),
                    modifiers: vec!["cmd".into()],
                    count: 2,
                }];
                open_and_submit.extend(submit_events("deploy now"));
                let open = fixture.inject_typed(&open_and_submit)?;
                assert_eq!(open["helper_modal_open"], true, "{open}");

                // Step 1: Wait for inline Confirm Micro-Approval Card, verify capture, press Enter.
                until(|| {
                    let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
                    let rt = ctrl.runtime_mut();
                    rt.poll_helper_agent();
                    Ok(rt
                        .shell()
                        .helper_pending_approval()
                        .is_some_and(|a| a.title == "Approve Deploy"))
                })?;
                let cap_png = root.join("approval-card.png");
                let cap = fixture.capture_sized(Some(1_280), Some(800), Some(&cap_png), true)?;
                assert!(cap_png.exists() && cap["width"] == json!(1_280));
                let has_card_rect = cap
                    .get("layout_rects")
                    .and_then(Value::as_array)
                    .is_some_and(|rects| rects.iter().any(|r| r["id"] == "helper_approval_card"));
                assert!(has_card_rect, "mux.capture must expose helper_approval_card rect");
                {
                    let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
                    let (scene, _) = ctrl.runtime_mut().build_scene(1_280, 800, 1.0)?;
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
                }
                let _ = fixture.press_key("Enter", false, false)?;

                // Step 2: Wait for Select card, press Down + Enter to pick "eu-west".
                until(|| {
                    let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
                    let rt = ctrl.runtime_mut();
                    rt.poll_helper_agent();
                    Ok(rt
                        .shell()
                        .helper_pending_approval()
                        .is_some_and(|a| a.title == "Pick Region"))
                })?;
                let _ = fixture.inject_typed(&[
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
                ])?;

                // Step 3: Wait for Input card, type "v2.4" + Enter.
                until(|| {
                    let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
                    let rt = ctrl.runtime_mut();
                    rt.poll_helper_agent();
                    Ok(rt
                        .shell()
                        .helper_pending_approval()
                        .is_some_and(|a| a.title == "Release Tag"))
                })?;
                let _ = fixture.inject_typed(&submit_events("v2.4"))?;

                let mut outcome = Value::Null;
                until(|| {
                    let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
                    let rt = ctrl.runtime_mut();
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
                let ctrl = mux.lock().map_err(|_| "mux lock")?;
                let rt = ctrl.runtime();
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
            let shutdown_res = fixture.shutdown();
            shutdown_res?;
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
            if inject_duplicate_leaf {
                // REAL fixture-level duplicate `pi` launch through `owod`:
                // final `state` and `responses` match identically while `executions` jumps 1 -> 2.
                let dup = invoke_ptyd_helper(
                    surface,
                    &socket,
                    json!({
                        "op": "start",
                        "turn": { "agent": "pi", "prompt": "noop-dup", "cwd": root, "timeout_ms": 8000 }
                    }),
                )?;
                let dup_id = dup["id"].as_u64().ok_or("missing dup turn id")?;
                until(|| {
                    Ok(invoke_ptyd_helper(surface, &socket, json!({"op":"result","id":dup_id}))?["done"] == true)
                })?;
            }
            Ok(outcome)
        }
    }?;

    let responses: Vec<Value> = fs::read_to_string(&resp_file)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let executions = fs::read_to_string(&calls_file)?.lines().count();
    daemon.stop();
    hub.stop();

    assert_eq!(result["reply"], json!("approved deploy eu-west v2.4"));
    assert_eq!(result["usage"]["tokens"], json!(33));
    assert_eq!(executions, if inject_duplicate_leaf { 2 } else { 1 });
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
    let mut traces = Vec::new();
    for surface in [Surface::MuxUi, Surface::Cli, Surface::Mcp] {
        let root = FixtureTempDir::new(&format!("t5-482-{surface:?}"))?;
        let trace = exercise_surface(root.path(), surface, false)?;
        println!(
            "{}",
            json!({
                "action": "ptyd.helper",
                "feature": "pi_approval_bridge",
                "surface": format!("{surface:?}"),
                "trace": trace
            })
        );
        traces.push(trace);
    }
    assert_parity_traces_match(&traces, "ptyd.helper#482")?;
    let fault_root = FixtureTempDir::new("t5-482-fault")?;
    let fault = exercise_surface(fault_root.path(), Surface::Mcp, true)?;
    assert_real_fault_rejected(
        &traces[0],
        &fault,
        &["state", "responses"],
        "ptyd.helper#482",
    )?;
    Ok(())
}

#[test]
fn ticket_482_live_owod_self_approval_pty_ancestry_denied_and_replay_conflict() -> TestResult {
    let root_guard = FixtureTempDir::new("t5-482a")?;
    let root = root_guard.path().to_path_buf();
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

    let mut hub = IsolatedHub::start_in_dir(&root)?;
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
    hub.stop();
    Ok(())
}
