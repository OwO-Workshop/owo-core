use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::{parse_service_call_arguments, RpcClient};
use owo_ptyd::{build_ability_manifest, PtydConfig, PtydDaemon, PtydService};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Value};
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const RPC_LIMIT: Duration = Duration::from_secs(3);

#[test]
fn helper_dispatch_is_declared_and_rejects_invalid_turns() -> TestResult {
    let manifest = build_ability_manifest();
    assert!(manifest
        .commands
        .iter()
        .any(|cmd| cmd.name == "ptyd.helper" && !cmd.idempotent));
    let dir = std::env::temp_dir().join(format!("owo-helper-invalid-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir)?;
    let mut service = PtydService::open(PtydConfig::in_dir(&dir))?;
    for i in 0..128 {
        for request in [
            json!({"op":"start","turn":{"agent":i,"prompt":"test"}}),
            json!({"op":"cancel","id":i}),
            json!({"op":"result","id":i}),
        ] {
            assert!(service
                .dispatch_action("helper", serde_json::from_value(request)?)
                .is_err());
        }
    }
    drop(service);
    fs::remove_dir_all(dir)?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum ControlEntry {
    Cli,
    Mcp,
}

fn until(mut ready: impl FnMut() -> TestResult<bool>) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready()? {
        if Instant::now() >= deadline {
            return Err("timed out waiting for isolated Control hub".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn invoke_ptyd_helper(entry: ControlEntry, socket: &Path, input: Value) -> TestResult<Value> {
    match entry {
        ControlEntry::Cli => {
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
        ControlEntry::Mcp => {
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
    }
}

fn exercise_pi_control_parity(root: &Path, entry: ControlEntry) -> TestResult<Vec<Value>> {
    let socket = root.join("owod.sock");
    let fake_pi = root.join("pi");
    let calls_file = root.join("calls");
    let abort_file = root.join("aborted");
    fs::write(
        &fake_pi,
        format!(
            r#"#!/bin/sh
if [ "$1" != "--mode" ] || [ "$2" != "rpc" ] || [ "$3" != "--no-session" ]; then
  echo "bad argv: $*" >&2
  exit 9
fi
IFS= read -r prompt_line
case "$prompt_line" in
  *success*)
    echo "success" >> "{calls}"
    printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"pi "}}}}\n'
    printf '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","delta":"complete"}}}}\n'
    printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"pi complete"}}]}}}}\n'
    printf '{{"type":"agent_settled"}}\n'
    IFS= read -r _stats
    printf '{{"type":"response","command":"get_session_stats","success":true,"data":{{"tokens":{{"input":12,"output":8,"total":20}},"cost":0.004,"contextUsage":{{"tokens":20,"contextWindow":1000,"percent":2.0}}}}}}\n'
    ;;
  *failure*)
    echo "failure" >> "{calls}"
    echo "pi backend unavailable" >&2
    exit 3
    ;;
  *cancel*)
    echo "cancel" >> "{calls}"
    while IFS= read -r cmd; do
      case "$cmd" in
        *'"type":"abort"'*)
          echo "aborted" >> "{aborted}"
          printf '{{"type":"agent_settled"}}\n'
          exit 0
          ;;
      esac
    done
    ;;
  *)
    exit 42
    ;;
esac
"#,
            calls = calls_file.display(),
            aborted = abort_file.display()
        ),
    )?;
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o700))?;
    fs::write(&calls_file, "")?;

    let _server = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let data = root.join("ptyd");
    fs::create_dir(&data)?;
    let mut service = PtydService::open(PtydConfig::in_dir(&data))?;
    service.set_helper_search_path(root.as_os_str().to_owned());
    let mut daemon = PtydDaemon::start(socket.clone(), service)?;
    until(|| Ok(daemon.is_connected()))?;

    let mut observer = RpcClient::connect(&socket, RPC_LIMIT)?;
    let mut trace = Vec::new();
    let mut expected_calls = String::new();

    for (idx, prompt) in ["success", "failure", "cancel"].into_iter().enumerate() {
        let id = u64::try_from(idx + 1)?;
        let started = invoke_ptyd_helper(
            entry,
            &socket,
            json!({
                "op": "start",
                "turn": {
                    "agent": "pi",
                    "prompt": prompt,
                    "cwd": root,
                    "timeout_ms": 5000
                }
            }),
        )?;
        assert_eq!(started["id"], id, "{started}");
        assert_eq!(started["agent"], "pi", "{started}");

        expected_calls.push_str(prompt);
        expected_calls.push('\n');
        until(|| Ok(fs::read_to_string(&calls_file)? == expected_calls))?;

        if prompt == "cancel" {
            let ack = invoke_ptyd_helper(entry, &socket, json!({ "op": "cancel", "id": id }))?;
            assert_eq!(ack["id"], id, "{ack}");
        }

        let result_req = json!({ "op": "result", "id": id });
        let mut outcome = Value::Null;
        until(|| {
            outcome = Value::Object(observer.dispatch_dynamic(
                "ptyd",
                "helper",
                serde_json::from_value(result_req.clone())?,
                None,
            )?);
            Ok(outcome["done"] == true)
        })?;
        assert_eq!(invoke_ptyd_helper(entry, &socket, result_req)?, outcome);

        match prompt {
            "success" => {
                assert_eq!(outcome["reply"], "pi complete");
                assert_eq!(outcome["usage"]["tokens"], 20);
                assert_eq!(outcome["usage"]["cost"], 0.004);
                assert_eq!(outcome["usage"]["context_pct"], 2.0);
            }
            "failure" => {
                assert!(outcome["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("pi backend unavailable")));
            }
            _ => {
                assert!(outcome["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("cancelled")));
                assert_eq!(fs::read_to_string(&abort_file)?.trim(), "aborted");
            }
        }
        trace.push(json!({
            "state": outcome,
            "executions": fs::read_to_string(&calls_file)?.lines().count()
        }));
    }

    daemon.stop();
    Ok(trace)
}

#[test]
fn ticket_472_tier5_pi_helper_cli_and_mcp_parity() -> TestResult {
    let mut baseline: Option<Vec<Value>> = None;
    for entry in [ControlEntry::Cli, ControlEntry::Mcp] {
        let root = std::env::temp_dir().join(format!(
            "t5-pi-{}-{entry:?}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = exercise_pi_control_parity(&root, entry);
        let _ = fs::remove_dir_all(&root);
        let trace = result?;
        println!(
            "{}",
            json!({
                "action": "ptyd.helper",
                "agent": "pi",
                "entry": format!("{entry:?}"),
                "trace": trace
            })
        );
        if let Some(expected) = &baseline {
            assert_eq!(&trace, expected);
        } else {
            baseline = Some(trace.clone());
        }
        // Negative comparator check: synthetic duplicate launch must diverge.
        let mut divergent = trace;
        divergent[0]["executions"] = json!(2);
        assert_ne!(Some(divergent), baseline);
    }
    println!(
        "{}",
        json!({
            "action": "ptyd.helper",
            "agent": "pi",
            "entries": ["Cli", "Mcp"],
            "human_ui_status": "deferred to Wave 3 (#482)",
            "status": "verified"
        })
    );
    Ok(())
}
