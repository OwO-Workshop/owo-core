//! Replay Helper turns through production Mux gestures, CLI and MCP.
//! The only installed agent is a recording executable in the isolated PTY host.
use super::{
    assert_parity_traces_match, assert_real_fault_rejected, invoke_frontend, until, until_with,
    Entry, FixtureTempDir, IsolatedHub, MuxControlFixture, Result,
};
use owo_ctl::InjectEvent;
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    thread,
    time::Duration,
};

fn submit_events(text: &str) -> Vec<InjectEvent> {
    vec![
        InjectEvent::Text { text: text.into() },
        InjectEvent::KeyTap {
            key: "Enter".into(),
            modifiers: vec![],
            count: 1,
        },
    ]
}

fn exercise(root: &Path, entry: Entry, inject_duplicate_leaf: bool) -> Result<Vec<Value>> {
    let program = root.join("agy");
    let marker = root.join("calls");
    fs::write(
        &program,
        r#"#!/bin/sh
for prompt do :; done
case "$prompt" in
  *success) echo success >> calls; echo complete ;;
  *failure) echo failure >> calls; echo unavailable >&2; exit 3 ;;
  *timeout) echo timeout >> calls; /bin/sleep 1.3; echo late >> calls ;;
  *cancel) echo cancel >> calls; /bin/sleep 1.3; echo late >> calls ;;
  *) exit 42 ;;
esac
"#,
    )?;
    fs::set_permissions(program, fs::Permissions::from_mode(0o700))?;
    fs::write(&marker, "")?;

    let hub = IsolatedHub::start_in_dir(root)?;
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

    let human = matches!(entry, Entry::Keyboard);
    let fixture = MuxControlFixture::builder(format!("t5h-{entry:?}"))
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(root.to_path_buf())
        .with_runtime_setup(move |rt| {
            if human {
                rt.set_helper_agent_timeout(Duration::from_secs(1));
                rt.apply_config_map(&serde_json::from_value(json!({"helper.agent":"auto"}))?)?;
            }
            Ok(())
        })
        .spawn()?;
    let mux = Arc::clone(fixture.controller());

    let result = (|| -> Result<Vec<Value>> {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .runtime()
                .shell()
                .terminal()
                .is_attached())
        })?;
        if human {
            let open = fixture.press_key_mods("k", &["cmd"], 2)?;
            assert_eq!(open["helper_modal_open"], true, "{open}");
        }
        let frontend = |request: Value| -> Result<Value> {
            invoke_frontend(entry, &socket, "ptyd", "helper", request)?
                .ok_or("missing helper result".into())
        };
        let mut trace = Vec::new();
        let mut calls = String::new();
        let mut extra_turn = 0usize;
        for (i, prompt) in ["success", "failure", "timeout", "cancel"]
            .into_iter()
            .enumerate()
        {
            let id = i + 1 + extra_turn;
            if human {
                let _ = fixture.inject_typed(&submit_events(prompt))?;
            } else {
                let started = frontend(
                    json!({"op":"start","turn":{"prompt":prompt,"agent":"auto","cwd":root,"timeout_ms":1000}}),
                )?;
                assert_eq!(started["id"], id, "{started}");
            }
            calls.push_str(prompt);
            calls.push('\n');
            until(|| Ok(fs::read_to_string(&marker)? == calls))?;
            if prompt == "cancel" {
                if human {
                    let _ = fixture.inject_typed(&submit_events("/clear"))?;
                } else {
                    let ack = frontend(json!({"op":"cancel","id":id}))?;
                    assert_eq!(ack["id"], id);
                }
            }
            let request = json!({"op":"result","id":id});
            let mut outcome = Value::Null;
            until(|| {
                if human {
                    let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
                    let rt = ctrl.runtime_mut();
                    rt.poll_helper_agent();
                    if rt.shell().is_helper_thinking() {
                        return Ok(false);
                    }
                }
                outcome = Value::Object(observer.dispatch_dynamic(
                    "ptyd",
                    "helper",
                    serde_json::from_value(request.clone())?,
                    None,
                )?);
                Ok(outcome["done"] == true)
            })?;
            let expected = match prompt {
                "success" => "complete",
                "failure" => "unavailable",
                "timeout" => "timed out",
                _ => "cancelled",
            };
            assert!(outcome.to_string().contains(expected), "{outcome}");
            if human {
                let ctrl = mux.lock().map_err(|_| "mux lock")?;
                let rt = ctrl.runtime();
                let displayed = rt
                    .shell()
                    .helper_lines()
                    .iter()
                    .any(|l| l.text.contains(expected));
                assert_eq!(
                    displayed,
                    prompt != "cancel",
                    "{:?}",
                    rt.shell().helper_lines()
                );
            } else {
                assert_eq!(frontend(request)?, outcome);
            }
            if inject_duplicate_leaf && prompt == "success" {
                // REAL fixture-level duplicate `ptyd.helper` launch through `owod`:
                // turn 1 `state` stays identical while `executions` increments 1 -> 2.
                let dup = frontend(
                    json!({"op":"start","turn":{"prompt":"success","agent":"auto","cwd":root,"timeout_ms":1000}}),
                )?;
                let dup_id = dup["id"].as_u64().ok_or("missing dup turn id")?;
                calls.push_str("success\n");
                extra_turn = 1;
                until(|| {
                    let dup_out = Value::Object(observer.dispatch_dynamic(
                        "ptyd",
                        "helper",
                        serde_json::from_value(json!({"op":"result","id":dup_id}))?,
                        None,
                    )?);
                    Ok(dup_out["done"] == true && fs::read_to_string(&marker)? == calls)
                })?;
            }
            trace.push(json!({
                "state": outcome,
                "executions": fs::read_to_string(&marker)?.lines().count()
            }));
        }
        thread::sleep(Duration::from_millis(1450));
        assert_eq!(fs::read_to_string(marker)?, calls);
        Ok(trace)
    })();

    let shutdown_res = fixture.shutdown();
    daemon.stop();
    shutdown_res?;
    result
}

fn exercise_pi_rpc(root: &Path, entry: Entry, inject_duplicate_leaf: bool) -> Result<Value> {
    const PI_WAIT: Duration = Duration::from_secs(12);
    let calls_file = root.join("pi-calls");
    let resp_file = root.join("pi-responses.jsonl");
    let fake_pi = root.join("pi");
    fs::write(
        &fake_pi,
        r#"#!/bin/sh
if [ "$1" != "--mode" ] || [ "$2" != "rpc" ] || [ "$3" != "--no-session" ]; then
  echo "bad argv: $*" >&2
  exit 9
fi
DIR=$(dirname "$0")
echo run >> "$DIR/pi-calls"
IFS= read -r _prompt
case "$_prompt" in
  *"deploy now"*) ;;
  *"noop-dup"*)
    printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"dup"}]}}\n'
    printf '{"type":"agent_settled"}\n'
    IFS= read -r _stats
    printf '{"type":"response","command":"get_session_stats","success":true,"data":{"tokens":{"total":1},"cost":0.0,"contextUsage":{"percent":0.1}}}\n'
    exit 0
    ;;
  *) echo "unexpected prompt: $_prompt" >&2; exit 10 ;;
esac
printf '{"type":"extension_ui_request","id":"p5-c","method":"confirm","title":"Approve Deploy","message":"Proceed?"}\n'
IFS= read -r r1
printf '%s\n' "$r1" >> "$DIR/pi-responses.jsonl"
printf '{"type":"extension_ui_request","id":"p5-d","method":"confirm","title":"Skip Canary?","message":"Bypass canary?"}\n'
IFS= read -r r2
printf '%s\n' "$r2" >> "$DIR/pi-responses.jsonl"
printf '{"type":"extension_ui_request","id":"p5-s","method":"select","title":"Pick Region","message":"Region","options":["us-east","eu-west"]}\n'
IFS= read -r r3
printf '%s\n' "$r3" >> "$DIR/pi-responses.jsonl"
printf '{"type":"extension_ui_request","id":"p5-i","method":"input","title":"Release Tag","message":"Tag","placeholder":"v2.0"}\n'
IFS= read -r r4
printf '%s\n' "$r4" >> "$DIR/pi-responses.jsonl"
printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"approved deploy eu-west v2.4"}]}}\n'
printf '{"type":"agent_settled"}\n'
IFS= read -r _stats
printf '{"type":"response","command":"get_session_stats","success":true,"data":{"tokens":{"total":33},"cost":0.006,"contextUsage":{"percent":3.3}}}\n'
"#,
    )?;
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o700))?;
    fs::write(&calls_file, "")?;
    fs::write(&resp_file, "")?;

    let hub = IsolatedHub::start_in_dir(root)?;
    let socket = hub.socket().to_path_buf();
    let data = root.join("ptyd");
    fs::create_dir(&data)?;
    let mut service = PtydService::open(PtydConfig::in_dir(&data))?;
    service.set_helper_search_path(root.as_os_str().to_owned());
    let mut daemon = PtydDaemon::start(socket.clone(), service)?;
    until_with(PI_WAIT, || Ok(daemon.is_connected()))?;

    let mut observer = hub.connect_client()?;
    observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(
            json!({"title":"Base","session_id":"local-1","program":"/bin/cat","cwd":root}),
        )?,
        None,
    )?;

    let outcome = if matches!(entry, Entry::Keyboard) {
        let fixture = MuxControlFixture::builder("t5h-pi-ui")
            .attach_to_hub(&hub)
            .use_live_host_probe()
            .initial_cwd(root.to_path_buf())
            .with_runtime_setup(move |rt| {
                rt.set_helper_agent_timeout(PI_WAIT);
                rt.apply_config_map(&serde_json::from_value(json!({"helper.agent":"auto"}))?)?;
                Ok(())
            })
            .spawn()?;
        let mux = Arc::clone(fixture.controller());

        let run_res = (|| -> Result<Value> {
            until_with(PI_WAIT, || {
                Ok(mux
                    .lock()
                    .map_err(|_| "mux lock")?
                    .runtime()
                    .shell()
                    .terminal()
                    .is_attached())
            })?;
            // Open Helper, cycle `helper_brain_pill` to `BRAIN: PI`, and submit atomically under
            // the runtime lock so `run_owod_mux_loop` cannot attach a contextual PTY mid-cycle and
            // reroute `helper_input` when `PATH` has no preinstalled agent CLIs (5 clicks vs 3).
            {
                let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
                let rt = ctrl.runtime_mut();
                let open = rt.inject(&owo_ctl::InjectBatchParams {
                    surface: Some("mux".into()),
                    events: vec![InjectEvent::KeyTap {
                        key: "k".into(),
                        modifiers: vec!["cmd".into()],
                        count: 2,
                    }],
                    extra: serde_json::Map::new(),
                })?;
                assert!(open.helper_modal_open, "Cmd+K x2 must open Helper modal");
                let mut selected_pi = false;
                for _ in 0..8 {
                    let (scene, _) = rt.build_scene(1_280, 800, 1.0)?;
                    if scene
                        .texts
                        .iter()
                        .any(|t| t.id == "helper_brain_txt" && t.text == "BRAIN: PI")
                    {
                        selected_pi = true;
                        break;
                    }
                    let _ = rt.inject(&owo_ctl::InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![InjectEvent::PointerClick {
                            x: 0.0,
                            y: 0.0,
                            button: Some("left".into()),
                            count: 1,
                            target_id: Some("helper_brain_pill".into()),
                            meta: false,
                        }],
                        extra: serde_json::Map::new(),
                    })?;
                }
                assert!(selected_pi, "helper_brain_pill must cycle to BRAIN: PI");
                let _ = rt.inject(&owo_ctl::InjectBatchParams {
                    surface: Some("mux".into()),
                    events: submit_events("deploy now"),
                    extra: serde_json::Map::new(),
                })?;
            }

            let ui_steps: [(&str, Vec<InjectEvent>); 4] = [
                (
                    "Approve Deploy",
                    vec![InjectEvent::KeyTap {
                        key: "Enter".into(),
                        modifiers: vec![],
                        count: 1,
                    }],
                ),
                (
                    "Skip Canary?",
                    vec![InjectEvent::KeyTap {
                        key: "Escape".into(),
                        modifiers: vec![],
                        count: 1,
                    }],
                ),
                (
                    "Pick Region",
                    vec![
                        InjectEvent::KeyTap {
                            key: "Down".into(),
                            modifiers: vec![],
                            count: 1,
                        },
                        InjectEvent::KeyTap {
                            key: "Enter".into(),
                            modifiers: vec![],
                            count: 1,
                        },
                    ],
                ),
                ("Release Tag", submit_events("v2.4")),
            ];
            for (expected_title, events) in ui_steps {
                until_with(PI_WAIT, || {
                    let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
                    let rt = ctrl.runtime_mut();
                    rt.poll_helper_agent();
                    Ok(rt
                        .shell()
                        .helper_pending_approval()
                        .is_some_and(|a| a.title == expected_title))
                })
                .map_err(|e| {
                    let diag = mux.lock().ok().map(|ctrl| {
                        let rt = ctrl.runtime();
                        format!(
                            "expected={expected_title:?} pref={:?} brain={:?} thinking={} pending={:?} lines={:?} calls={:?}",
                            rt.helper_agent_preference(),
                            rt.shell().helper_brain_selection(),
                            rt.shell().is_helper_thinking(),
                            rt.shell().helper_pending_approval().map(|a| a.title.clone()),
                            rt.shell().helper_lines().iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
                            fs::read_to_string(&calls_file).ok(),
                        )
                    });
                    format!("{e}; {diag:?}")
                })?;
                let _ = fixture.inject_typed(&events)?;
            }

            let mut out = Value::Null;
            until_with(PI_WAIT, || {
                let mut ctrl = mux.lock().map_err(|_| "mux lock")?;
                let rt = ctrl.runtime_mut();
                rt.poll_helper_agent();
                if rt.shell().is_helper_thinking() {
                    return Ok(false);
                }
                out = Value::Object(observer.dispatch_dynamic(
                    "ptyd",
                    "helper",
                    serde_json::from_value(json!({"op":"result","id":1}))?,
                    None,
                )?);
                Ok(out["done"] == true)
            })?;
            let ctrl = mux.lock().map_err(|_| "mux lock")?;
            let rt = ctrl.runtime();
            assert!(rt
                .shell()
                .helper_lines()
                .iter()
                .any(|l| l.text.contains("approved deploy eu-west v2.4")));
            assert!(rt.shell().helper_pending_approval().is_none());
            Ok(out)
        })();
        let shutdown_res = fixture.shutdown();
        match (run_res, shutdown_res) {
            (Err(err), _) => Err(err),
            (Ok(_), Err(err)) => Err(err),
            (Ok(out), Ok(())) => Ok(out),
        }
    } else {
        let frontend = |request: Value| -> Result<Value> {
            invoke_frontend(entry, &socket, "ptyd", "helper", request)?
                .ok_or("missing helper result".into())
        };
        (|| -> Result<Value> {
            let started = frontend(json!({
                "op": "start",
                "turn": {"agent": "pi", "prompt": "deploy now", "cwd": root, "timeout_ms": 12000}
            }))?;
            let id = started["id"].as_u64().ok_or("missing turn id")?;
            let mut last_approval_id = String::new();
            for (expected_title, decision, val) in [
                ("Approve Deploy", "allow", None),
                ("Skip Canary?", "deny", None),
                ("Pick Region", "value", Some("eu-west")),
                ("Release Tag", "value", Some("v2.4")),
            ] {
                let mut approval_id = String::new();
                until_with(PI_WAIT, || {
                    let res = frontend(json!({"op":"result","id":id}))?;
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
                if expected_title == "Approve Deploy" {
                    // Unknown approval_id must fail closed without resolving the pending prompt.
                    let bogus = frontend(json!({
                        "op": "approve",
                        "id": id,
                        "approval_id": "bogus-approval-id",
                        "decision": "allow"
                    }))?;
                    assert!(
                        bogus.is_string(),
                        "expected rejection for unknown approval_id: {bogus}"
                    );
                }
                let mut req = json!({
                    "op": "approve",
                    "id": id,
                    "approval_id": approval_id,
                    "decision": decision
                });
                if let Some(v) = val {
                    req["value"] = json!(v);
                }
                let ack = frontend(req)?;
                assert_eq!(ack["resolved"], json!(true), "{ack}");
                last_approval_id = approval_id;
            }
            // Replaying an already-consumed approval_id must fail closed without extra writes.
            let replay_err = frontend(json!({
                "op": "approve",
                "id": id,
                "approval_id": last_approval_id,
                "decision": "allow"
            }))?;
            assert!(
                replay_err.is_string(),
                "expected replay rejection for consumed approval_id: {replay_err}"
            );
            let mut out = Value::Null;
            until_with(PI_WAIT, || {
                out = frontend(json!({"op":"result","id":id}))?;
                Ok(out["done"] == true)
            })?;
            if inject_duplicate_leaf {
                // REAL fixture-level duplicate `pi` launch through `owod`:
                // final `state` and `responses` stay identical while `executions` jumps 1 -> 2.
                let dup = frontend(json!({
                    "op": "start",
                    "turn": {"agent": "pi", "prompt": "noop-dup", "cwd": root, "timeout_ms": 12000}
                }))?;
                let dup_id = dup["id"].as_u64().ok_or("missing dup id")?;
                until_with(PI_WAIT, || {
                    Ok(frontend(json!({"op":"result","id":dup_id}))?["done"] == true)
                })?;
            }
            Ok(out)
        })()
    };

    daemon.stop();
    let state = outcome?;
    let responses: Vec<Value> = fs::read_to_string(&resp_file)?
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    let executions = fs::read_to_string(&calls_file)?.lines().count();
    assert_eq!(state["reply"], json!("approved deploy eu-west v2.4"));
    assert_eq!(state["usage"]["tokens"], json!(33));
    assert_eq!(executions, if inject_duplicate_leaf { 2 } else { 1 });
    assert_eq!(
        responses,
        vec![
            json!({"type":"extension_ui_response","id":"p5-c","confirmed":true}),
            json!({"type":"extension_ui_response","id":"p5-d","confirmed":false}),
            json!({"type":"extension_ui_response","id":"p5-s","value":"eu-west"}),
            json!({"type":"extension_ui_response","id":"p5-i","value":"v2.4"}),
        ]
    );
    Ok(json!({
        "state": state,
        "executions": executions,
        "responses": responses,
    }))
}

use std::sync::Arc;

pub(super) fn replay() -> Result {
    let mut traces = Vec::new();
    for entry in [Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let root = FixtureTempDir::new(&format!("t5h-{entry:?}"))?;
        let trace = exercise(root.path(), entry, false)?;
        println!(
            "{}",
            json!({"action":"ptyd.helper","entry":format!("{entry:?}"),"trace":trace})
        );
        traces.push(Value::Array(trace));
    }
    assert_parity_traces_match(&traces, "ptyd.helper")?;
    let fault_root = FixtureTempDir::new("t5h-fault")?;
    let fault = Value::Array(exercise(fault_root.path(), Entry::Mcp, true)?);
    assert_eq!(fault[0]["state"], traces[0][0]["state"]);
    assert_ne!(
        fault, traces[0],
        "ptyd.helper: comparator must detect real duplicate agent launch"
    );
    println!(
        "{}",
        json!({"action":"ptyd.helper","human":"Mux Cmd+K twice, prompt, Enter and /clear","observable":"Owner reply, error or cancellation and launch count","case":"launch, failure, timeout and clear","duplicate_control":"detected","status":"verified"})
    );

    let mut pi_traces = Vec::new();
    for entry in [Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let root = FixtureTempDir::new(&format!("t5h-pi-{entry:?}"))?;
        let trace = exercise_pi_rpc(root.path(), entry, false)?;
        println!(
            "{}",
            json!({"action":"ptyd.helper","mode":"pi-rpc-approve","entry":format!("{entry:?}"),"trace":trace})
        );
        pi_traces.push(trace);
    }
    assert_parity_traces_match(&pi_traces, "ptyd.helper#pi-rpc")?;
    let pi_fault_root = FixtureTempDir::new("t5h-pi-fault")?;
    let pi_fault = exercise_pi_rpc(pi_fault_root.path(), Entry::Mcp, true)?;
    assert_real_fault_rejected(
        &pi_traces[0],
        &pi_fault,
        &["state", "responses"],
        "ptyd.helper#pi-rpc",
    )?;
    println!(
        "{}",
        json!({"action":"ptyd.helper","human":"Mux Cmd+K twice, helper_brain_pill -> BRAIN: PI, prompt, Enter and inline Pillar 5 Micro-Approval Card (allow/deny/select/input)","observable":"Owner reply, extension_ui_response bridge and launch count","case":"pi --mode rpc turn + Pillar 5 approve/deny parity","duplicate_control":"detected","status":"verified"})
    );
    Ok(())
}

#[test]
fn viewer_has_no_helper_subprocess() {
    let client = include_str!("../../src/helper_client.rs");
    let bridge = include_str!("../../src/runtime_bridge.rs");
    assert!(!client.contains("std::process") && !client.contains("Command::new"));
    assert!(
        !bridge.contains("run_cli_subprocess") && !bridge.contains("LocalCliHelperAgentRunner")
    );
}
