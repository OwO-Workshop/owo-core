//! Replay Helper turns through production Mux gestures, CLI and MCP.
//! The only installed agent is a recording executable in the isolated PTY host.
use super::{invoke_frontend, until, Entry, Result, RpcClient, LIMIT};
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
    os::unix::fs::{DirBuilderExt, PermissionsExt},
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

pub(super) fn replay() -> Result {
    let mut baseline = None;
    for entry in [Entry::Keyboard, Entry::Cli, Entry::Mcp] {
        let root = std::env::temp_dir().join(format!("t5h-{}-{entry:?}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise(&root, entry);
        fs::remove_dir_all(root)?;
        let trace = result?;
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
