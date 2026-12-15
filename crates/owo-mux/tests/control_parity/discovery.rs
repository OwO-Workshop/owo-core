//! Read-only parity against the real broker, using an isolated product connection.
use super::{until, Result, LIMIT};
use owo_cli::{
    control,
    mcp::McpServer,
    rpc_client::{default_hello_params, RpcClient},
};
use owo_ctl::{read_frame, write_frame, CtlClient, Envelope, PeerRole, MAX_FRAME_BYTES};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::DirBuilderExt, path::Path};

fn replay(root: &Path) -> Result {
    let socket = root.join("owod.sock");
    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(root))?)?;
    let mut cli = RpcClient::connect(&socket, LIMIT)?;
    let mut mcp = McpServer::new(RpcClient::connect(&socket, LIMIT)?);
    let mut call = |name: &str, args: Value| -> Result<Value> {
        let reply = mcp
            .handle_json_rpc(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": args}
            }))
            .ok_or("missing response")?;
        Ok(reply["result"].clone())
    };
    let service = "owo-demo";
    let target = json!({"service_id":service});
    assert_eq!(call("owo_state", target.clone())?["isError"], true);
    for revision in [1, 2] {
        let mut hello = default_hello_params();
        hello.role = PeerRole::Product;
        hello.client.service_id = Some(service.into());
        hello.client.instance_id = format!("demo-{revision}");
        let mut owner = CtlClient::connect(&socket, LIMIT)?;
        owner.handshake(&hello)?;
        let schema =
            json!({"type":"object","properties":{"count":{"type":"integer","maximum":revision}}});
        let registration = json!({
            "service_id":service,"version":"2.0.0","pid":std::process::id(),"capabilities":["state","commands"],
            "abilities":{"state_schemas":{"progress":schema},"commands":[{
                "name":"owo-demo.preview","description":"Read progress","input_schema":{"type":"object","properties":{"limit":{"type":"integer"}}},
                "output_schema":schema,"risk_tier":"read_only","requires_approval":false
            }]}
        });
        owner.call("service.register", serde_json::from_value(registration)?)?;
        let unknown = call("owo_state", target.clone())?;
        assert_eq!(
            unknown["structuredContent"]["entries"],
            json!([]),
            "{unknown}"
        );
        owner.call(
            "state.publish",
            serde_json::from_value(
                json!({"service_id":service,"key":"progress","payload":{"count":revision}}),
            )?,
        )?;
        let params = json!({"service_id":service,"key":"progress"});
        let before = cli.call_raw("state.get", serde_json::from_value(params.clone())?)?;
        let mut evidence = Vec::new();
        for (action, arguments, args) in [
            ("discover", vec![service.to_owned()], target.clone()),
            (
                "state",
                vec![service.to_owned(), "progress".into()],
                params.clone(),
            ),
        ] {
            let mut out = Vec::new();
            control::execute(&mut cli, action, &arguments, &mut out)?;
            let human: Value = serde_json::from_slice(&out)?;
            let result = call(&format!("owo_{action}"), args)?;
            let legacy: Value = serde_json::from_str(
                result["content"][0]["text"]
                    .as_str()
                    .ok_or("missing text")?,
            )?;
            assert_eq!(human, legacy);
            assert_eq!(human, result["structuredContent"]);
            if action == "discover" {
                let s = &human["services"][0];
                assert_eq!(
                    s["actions"][0]["input_schema"]["properties"]["limit"]["type"],
                    "integer"
                );
                assert_eq!(s["actions"][0]["output_schema"], schema);
                assert_eq!(s["state_schemas"]["progress"], schema);
            } else {
                assert_eq!(human["entries"], before["entries"]);
                assert_eq!(human["entries"][0]["payload"]["count"], revision);
                assert!(human["entries"][0]["updated_at_unix_ms"].is_u64());
            }
            evidence.push(json!({
                "status": "verified", "action": format!("control.{action}"),
                "owner": service, "revision": revision, "result": human, "effects": 0
            }));
        }
        assert_eq!(
            before,
            cli.call_raw("state.get", serde_json::from_value(params)?)?
        );
        // The registered owner counts the calls and checks the argument type on the wire.
        let mut stream = owner.into_inner();
        let dispatch = std::thread::spawn(
            move || -> std::result::Result<_, Box<dyn std::error::Error + Send + Sync>> {
                let mut count = 0;
                while count < 2 {
                    let frame = read_frame(&mut stream, MAX_FRAME_BYTES)?;
                    match frame {
                        Envelope::Req { id, method, params } => {
                            assert_eq!(method, "service.call");
                            assert_eq!(params["action"], "preview");
                            assert_eq!(params["arguments"], json!({"limit":3}));
                            count += 1;
                            let result = serde_json::from_value(json!({"count":revision}))?;
                            write_frame(
                                &mut stream,
                                &Envelope::ResOk { id, result },
                                MAX_FRAME_BYTES,
                            )?;
                        }
                        Envelope::Ping { ts_ms } => {
                            write_frame(&mut stream, &Envelope::Pong { ts_ms }, MAX_FRAME_BYTES)?
                        }
                        Envelope::Notify { .. } => {}
                        _ => return Err("unexpected owner frame".into()),
                    }
                }
                Ok((stream, count))
            },
        );
        for entry in [super::Entry::Cli, super::Entry::Mcp] {
            assert_eq!(
                super::invoke_frontend(entry, &socket, service, "preview", json!({"limit":3}))?,
                Some(json!({"count":revision}))
            );
        }
        let (stream, calls) = dispatch
            .join()
            .map_err(|_| "owner thread failed")?
            .map_err(|e| e.to_string())?;
        assert_eq!(calls, 2);
        assert_eq!(
            before,
            cli.call_raw(
                "state.get",
                serde_json::from_value(json!({"service_id":service,"key":"progress"}))?
            )?
        );
        drop(stream);
        until(|| Ok(call("owo_discover", target.clone())?["isError"] == true))?;
        assert!(
            control::execute(&mut cli, "discover", &[service.into()], &mut Vec::new()).is_err()
        );
        for record in evidence {
            println!("{record}");
        }
    }
    Ok(())
}

#[test]
fn live_discovery_and_state() -> Result {
    let root = std::env::temp_dir().join(format!("t5-read-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let outcome = replay(&root);
    fs::remove_dir_all(&root)?;
    outcome
}
