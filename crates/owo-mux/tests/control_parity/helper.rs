//! Replay Helper turns through production Mux gestures, CLI and MCP.
//! The only installed agent is a recording executable in the isolated PTY host.
use super::{invoke_frontend, until, until_with, Entry, Result, RpcClient, TempDirGuard, LIMIT};
use owo_ctl::{InjectBatchParams, InjectEvent};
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
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

fn submit(text: &str) -> InjectBatchParams {
    InjectBatchParams {
        surface: Some("mux".into()),
        events: vec![
            InjectEvent::Text { text: text.into() },
            InjectEvent::KeyTap {
                key: "Enter".into(),
                modifiers: vec![],
                count: 1,
            },
        ],
        extra: Map::new(),
    }
}

fn exercise(root: &Path, entry: Entry) -> Result<Vec<Value>> {
    let socket = root.join("owod.sock");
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
    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let data = root.join("ptyd");
    fs::create_dir(&data)?;
    let mut service = PtydService::open(PtydConfig::in_dir(&data))?;
    service.set_helper_search_path(root.as_os_str().to_owned());
    let mut daemon = PtydDaemon::start(socket.clone(), service)?;
    until(|| Ok(daemon.is_connected()))?;
    let mut observer = RpcClient::connect(&socket, LIMIT)?;
    observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(
            json!({"title":"Base","session_id":"local-1","program":"/bin/cat","cwd":root}),
        )?,
        None,
    )?;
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
    let result = (|| -> Result<Vec<Value>> {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .shell()
                .terminal()
                .is_attached())
        })?;
        let human = matches!(entry, Entry::Keyboard);
        if human {
            let mut rt = mux.lock().map_err(|_| "mux lock")?;
            rt.set_helper_agent_timeout(Duration::from_secs(1));
            rt.apply_config_map(&serde_json::from_value(
                json!({"display.mode":"fun","helper.agent":"auto"}),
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
        }
        let frontend = |request: Value| -> Result<Value> {
            invoke_frontend(entry, &socket, "ptyd", "helper", request)?
                .ok_or("missing helper result".into())
        };
        let mut trace = Vec::new();
        let mut calls = String::new();
        for (i, prompt) in ["success", "failure", "timeout", "cancel"]
            .into_iter()
            .enumerate()
        {
            let id = i + 1;
            if human {
                mux.lock()
                    .map_err(|_| "mux lock")?
                    .inject(&submit(prompt))?;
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
                    mux.lock()
                        .map_err(|_| "mux lock")?
                        .inject(&submit("/clear"))?;
                } else {
                    let ack = frontend(json!({"op":"cancel","id":id}))?;
                    assert_eq!(ack["id"], id);
                }
            }
            let request = json!({"op":"result","id":id});
            let mut outcome = Value::Null;
            until(|| {
                if human {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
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
                let rt = mux.lock().map_err(|_| "mux lock")?;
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
            trace.push(
                json!({"state":outcome,"executions":fs::read_to_string(&marker)?.lines().count()}),
            );
        }
        thread::sleep(Duration::from_millis(1450));
        assert_eq!(fs::read_to_string(marker)?, calls);
        Ok(trace)
    })();
    stop.store(true, Ordering::SeqCst);
    worker.join().map_err(|_| "Mux worker panic")??;
    daemon.stop();
    result
}

fn exercise_pi_rpc(root: &Path, entry: Entry) -> Result<Value> {
    const PI_WAIT: Duration = Duration::from_secs(8);
    let socket = root.join("owod.sock");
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

    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let data = root.join("ptyd");
    fs::create_dir(&data)?;
    let mut service = PtydService::open(PtydConfig::in_dir(&data))?;
    service.set_helper_search_path(root.as_os_str().to_owned());
    let mut daemon = PtydDaemon::start(socket.clone(), service)?;
    until_with(PI_WAIT, || Ok(daemon.is_connected()))?;

    let mut observer = RpcClient::connect(&socket, LIMIT)?;
    observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(
            json!({"title":"Base","session_id":"local-1","program":"/bin/cat","cwd":root}),
        )?,
        None,
    )?;

    let outcome = if matches!(entry, Entry::Keyboard) {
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
        let run_res = (|| -> Result<Value> {
            until_with(PI_WAIT, || {
                Ok(mux
                    .lock()
                    .map_err(|_| "mux lock")?
                    .shell()
                    .terminal()
                    .is_attached())
            })?;
            {
                let mut rt = mux.lock().map_err(|_| "mux lock")?;
                rt.set_helper_agent_timeout(PI_WAIT);
                rt.apply_config_map(&serde_json::from_value(
                    json!({"display.mode":"fun","helper.agent":"auto"}),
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
                // Drive the production `helper_brain_pill` picker gesture until `BRAIN: PI`.
                let mut selected_pi = false;
                for _ in 0..8 {
                    let (scene, _) = rt.shell_mut().build_scene(1_280, 800, 1.0, 1_000)?;
                    if scene
                        .texts
                        .iter()
                        .any(|t| t.id == "helper_brain_txt" && t.text == "BRAIN: PI")
                    {
                        selected_pi = true;
                        break;
                    }
                    let _ = rt.inject(&InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![InjectEvent::PointerClick {
                            x: 0.0,
                            y: 0.0,
                            button: Some("left".into()),
                            count: 1,
                            target_id: Some("helper_brain_pill".into()),
                            meta: false,
                        }],
                        extra: Map::new(),
                    })?;
                }
                assert!(selected_pi, "helper_brain_pill must cycle to BRAIN: PI");
                let _ = rt.inject(&submit("deploy now"))?;
            }

            let ui_steps: [(&str, InjectBatchParams); 4] = [
                (
                    "Approve Deploy",
                    InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![InjectEvent::KeyTap {
                            key: "Enter".into(),
                            modifiers: vec![],
                            count: 1,
                        }],
                        extra: Map::new(),
                    },
                ),
                (
                    "Skip Canary?",
                    InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![InjectEvent::KeyTap {
                            key: "Escape".into(),
                            modifiers: vec![],
                            count: 1,
                        }],
                        extra: Map::new(),
                    },
                ),
                (
                    "Pick Region",
                    InjectBatchParams {
                        surface: Some("mux".into()),
                        events: vec![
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
                        extra: Map::new(),
                    },
                ),
                ("Release Tag", submit("v2.4")),
            ];
            for (expected_title, batch) in ui_steps {
                until_with(PI_WAIT, || {
                    let mut rt = mux.lock().map_err(|_| "mux lock")?;
                    rt.poll_helper_agent();
                    Ok(rt
                        .shell()
                        .helper_pending_approval()
                        .is_some_and(|a| a.title == expected_title))
                })?;
                let _ = mux.lock().map_err(|_| "mux lock")?.inject(&batch)?;
            }

            let mut out = Value::Null;
            until_with(PI_WAIT, || {
                let mut rt = mux.lock().map_err(|_| "mux lock")?;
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
            let rt = mux.lock().map_err(|_| "mux lock")?;
            assert!(rt
                .shell()
                .helper_lines()
                .iter()
                .any(|l| l.text.contains("approved deploy eu-west v2.4")));
            assert!(rt.shell().helper_pending_approval().is_none());
            Ok(out)
        })();
        stop.store(true, Ordering::SeqCst);
        let worker_res = worker.join().map_err(|_| "Mux worker panic");
        match (run_res, worker_res) {
            (Err(err), _) => Err(err),
            (Ok(_), Err(err)) => Err(err.into()),
            (Ok(_), Ok(Err(err))) => Err(err.into()),
            (Ok(out), Ok(Ok(_))) => Ok(out),
        }
    } else {
        let frontend = |request: Value| -> Result<Value> {
            invoke_frontend(entry, &socket, "ptyd", "helper", request)?
                .ok_or("missing helper result".into())
        };
        (|| -> Result<Value> {
            let started = frontend(json!({
                "op": "start",
                "turn": {"agent": "pi", "prompt": "deploy now", "cwd": root, "timeout_ms": 8000}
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
                    assert!(bogus.is_string(), "expected rejection for unknown approval_id: {bogus}");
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
    assert_eq!(executions, 1);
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

pub(super) fn replay() -> Result {
    let mut baseline = None;
    for entry in [Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let root = TempDirGuard::new(&format!("t5h-{entry:?}"))?;
        let trace = exercise(root.path(), entry)?;
        println!(
            "{}",
            json!({"action":"ptyd.helper","entry":format!("{entry:?}"),"trace":trace})
        );
        if let Some(expected) = &baseline {
            assert_eq!(&trace, expected);
        } else {
            baseline = Some(trace.clone());
        }
        let mut duplicate = trace;
        duplicate[0]["executions"] = json!(2);
        assert_ne!(Some(duplicate), baseline);
    }
    println!(
        "{}",
        json!({"action":"ptyd.helper","human":"Mux Cmd+K twice, prompt, Enter and /clear","observable":"Owner reply, error or cancellation and launch count","case":"launch, failure, timeout and clear","status":"verified"})
    );

    let mut pi_baseline = None;
    for entry in [Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let root = TempDirGuard::new(&format!("t5h-pi-{entry:?}"))?;
        let trace = exercise_pi_rpc(root.path(), entry)?;
        println!(
            "{}",
            json!({"action":"ptyd.helper","mode":"pi-rpc-approve","entry":format!("{entry:?}"),"trace":trace})
        );
        if let Some(expected) = &pi_baseline {
            assert_eq!(&trace, expected);
        } else {
            pi_baseline = Some(trace.clone());
        }
        let mut duplicate = trace;
        duplicate["executions"] = json!(2);
        assert_ne!(Some(duplicate), pi_baseline);
    }
    println!(
        "{}",
        json!({"action":"ptyd.helper","human":"Mux Cmd+K twice, helper_brain_pill -> BRAIN: PI, prompt, Enter and inline Pillar 5 Micro-Approval Card (allow/deny/select/input)","observable":"Owner reply, extension_ui_response bridge and launch count","case":"pi --mode rpc turn + Pillar 5 approve/deny parity","status":"verified"})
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
