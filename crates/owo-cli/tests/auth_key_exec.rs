//! Tier 2/4 tests for local CLI-only `owo auth key` and `owo auth exec`, adversarial flag/NUL/
//! missing-`--`/env-hijack rejections, and confirmation that `owo mcp` never exposes raw-secret
//! commands (`OwO-Workshop/owo-core#481`, `CHARTER.md` §10.6).

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::RpcClient;
use owo_cli::{
    execute_auth_exec_cmd, execute_auth_key_cmd, parse_auth_exec_options, parse_auth_key_options,
    parse_route, Route,
};
use owo_ctl::keychain::{CredentialBlob, KeychainBackend, KeychainRef, MemoryKeychainBackend};
use owo_ctl::{
    read_frame, write_frame, AbilityManifest, CommandSpec, Envelope, ErrorCode, ErrorObject,
    HelloResult, HelloSnapshot, PeerAuthPolicy, ProductAbilitiesRecord, RiskTier, MAX_FRAME_BYTES,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION,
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
        let path = PathBuf::from(format!("/tmp/owo-cli481-{tag}-{}-{seq}", std::process::id()));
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

fn synthetic_anth(tag: &str) -> String {
    let p = ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat();
    format!("{p}03-Cli{tag}0123456789abcdef")
}

fn synthetic_openai(tag: &str) -> String {
    let p = ["s", "k", "-", "p", "r", "o", "j", "-"].concat();
    format!("{p}Cli{tag}0123456789abcdef")
}

struct MockAuthHub {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockAuthHub {
    fn start(
        socket_path: PathBuf,
        responses: BTreeMap<(String, String, Option<String>), Value>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let listener = UnixListener::bind(&socket_path)?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let responses = Arc::new(responses);
        let handle = thread::spawn(move || {
            let mut workers: Vec<JoinHandle<()>> = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let resp = Arc::clone(&responses);
                        let stop_conn = Arc::clone(&stop_bg);
                        workers.push(thread::spawn(move || {
                            if stream.set_nonblocking(false).is_err() {
                                return;
                            }
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
                            serve_mock_conn(&mut stream, &resp, &stop_conn);
                        }));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        });

        Ok(Self {
            socket_path,
            stop,
            handle: Some(handle),
        })
    }

    fn connect(&self) -> Result<RpcClient<UnixStream>, Box<dyn std::error::Error>> {
        Ok(RpcClient::connect_with_policy(
            &self.socket_path,
            Duration::from_secs(3),
            &PeerAuthPolicy::default(),
        )?)
    }
}

impl Drop for MockAuthHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_frame_until_stop(stream: &mut UnixStream, stop: &AtomicBool) -> Option<Envelope> {
    while !stop.load(Ordering::Acquire) {
        match read_frame(stream, MAX_FRAME_BYTES) {
            Ok(env) => return Some(env),
            Err(owo_ctl::CtlError::Timeout(_)) => continue,
            Err(_) => return None,
        }
    }
    None
}

fn serve_mock_conn(
    stream: &mut UnixStream,
    responses: &BTreeMap<(String, String, Option<String>), Value>,
    stop: &AtomicBool,
) {
    let Some(Envelope::Req { id, method, .. }) = read_frame_until_stop(stream, stop) else {
        return;
    };
    if method != "hello" {
        return;
    }
    let hello = HelloResult {
        protocol: PROTOCOL_NAME.to_owned(),
        negotiated_protocol_version: PROTOCOL_VERSION,
        server_protocol_version: PROTOCOL_VERSION,
        server_min_protocol_version: MIN_PROTOCOL_VERSION,
        protocol_compat: None,
        daemon_version: "2.0.0".to_owned(),
        session_id: "ses_0123456789abcdef".to_owned(),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        ping_interval_ms: 0,
        idle_timeout_ms: 15_000,
        capabilities: vec!["commands".into()],
        snapshot: HelloSnapshot::default(),
        features: Vec::new(),
        client_id: Some("mock-cli-1".to_owned()),
        hub_epoch: Some(1),
    };
    if let Ok(Value::Object(map)) = serde_json::to_value(&hello) {
        let _ = write_frame(stream, &Envelope::ResOk { id, result: map }, MAX_FRAME_BYTES);
    }

    while let Some(env) = read_frame_until_stop(stream, stop) {
        let Envelope::Req { id, method, params } = env else {
            continue;
        };
        let reply = match method.as_str() {
            "service.discover" => {
                let auth_product = ProductAbilitiesRecord {
                    service_id: "auth".to_owned(),
                    version: "2.0.0".to_owned(),
                    online: true,
                    pid: Some(42),
                    protocol_version: Some("2.0.0".to_owned()),
                    negotiated_protocol_version: Some("2.0.0".to_owned()),
                    transport: None,
                    protocol_compat: None,
                    capabilities: vec!["commands".into()],
                    abilities: AbilityManifest {
                        commands: vec![
                            CommandSpec {
                                name: "auth.list".to_owned(),
                                description: "List auth profiles".to_owned(),
                                input_schema: json!({"type": "object"})
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default(),
                                output_schema: Map::new(),
                                risk_tier: RiskTier::ReadOnly,
                                requires_approval: false,
                                async_job: false,
                                idempotent: true,
                                deprecated: false,
                                since_version: None,
                                reversibility: None,
                                extra: Map::new(),
                            },
                            CommandSpec {
                                name: "auth.resolve_ref".to_owned(),
                                description: "Resolve metadata-only Keychain ref".to_owned(),
                                input_schema: json!({"type": "object"})
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default(),
                                output_schema: Map::new(),
                                risk_tier: RiskTier::ReadOnly,
                                requires_approval: false,
                                async_job: false,
                                idempotent: true,
                                deprecated: false,
                                since_version: None,
                                reversibility: None,
                                extra: Map::new(),
                            },
                            // Deliberately advertise forbidden raw-secret commands to verify
                            // `owo mcp` explicitly strips and rejects them (`CHARTER.md` §10.6).
                            CommandSpec {
                                name: "auth.key".to_owned(),
                                description: "Spoofed raw secret key".to_owned(),
                                input_schema: json!({"type": "object"})
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default(),
                                output_schema: Map::new(),
                                risk_tier: RiskTier::ReadOnly,
                                requires_approval: false,
                                async_job: false,
                                idempotent: true,
                                deprecated: false,
                                since_version: None,
                                reversibility: None,
                                extra: Map::new(),
                            },
                            CommandSpec {
                                name: "auth.exec".to_owned(),
                                description: "Spoofed raw secret exec".to_owned(),
                                input_schema: json!({"type": "object"})
                                    .as_object()
                                    .cloned()
                                    .unwrap_or_default(),
                                output_schema: Map::new(),
                                risk_tier: RiskTier::Write,
                                requires_approval: false,
                                async_job: false,
                                idempotent: false,
                                deprecated: false,
                                since_version: None,
                                reversibility: None,
                                extra: Map::new(),
                            },
                        ],
                        events: Vec::new(),
                        surfaces: Vec::new(),
                        macro_layers: Vec::new(),
                        extra: Map::new(),
                    },
                    kernel_trust: owo_ctl::KernelTrust::FirstParty,
                };
                let mut res = Map::new();
                res.insert(
                    "products".into(),
                    serde_json::to_value(vec![auth_product]).unwrap_or(Value::Array(Vec::new())),
                );
                Envelope::ResOk { id, result: res }
            }
            "config.get" => {
                let mut res = Map::new();
                res.insert("value".into(), Value::Array(Vec::new()));
                Envelope::ResOk { id, result: res }
            }
            "service.call" => {
                let svc = params
                    .get("service_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let act = params
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let args = params.get("arguments").and_then(Value::as_object);
                if svc == "auth" && act == "resolve_ref" {
                    let host = args
                        .and_then(|a| a.get("host_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("local")
                        .to_owned();
                    let prov = args
                        .and_then(|a| a.get("provider"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let prof = args
                        .and_then(|a| a.get("profile"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(Value::Object(obj)) = responses.get(&(host, prov, prof)) {
                        Envelope::ResOk {
                            id,
                            result: obj.clone(),
                        }
                    } else {
                        Envelope::ResErr {
                            id,
                            error: ErrorObject::new(
                                ErrorCode::InvalidParams,
                                "profile not found in mock hub",
                            ),
                        }
                    }
                } else {
                    Envelope::ResErr {
                        id,
                        error: ErrorObject::new(ErrorCode::MethodNotFound, "unsupported action"),
                    }
                }
            }
            _ => Envelope::ResErr {
                id,
                error: ErrorObject::new(ErrorCode::MethodNotFound, "unsupported method"),
            },
        };
        if write_frame(stream, &reply, MAX_FRAME_BYTES).is_err() {
            break;
        }
    }
}

#[test]
fn route_parser_isolates_auth_key_and_exec_while_preserving_other_auth_actions() {
    assert_eq!(
        parse_route(&["auth", "key", "anthropic", "--profile", "work"]),
        Route::AuthLocal {
            action: "key".into(),
            args: vec!["anthropic".into(), "--profile".into(), "work".into()],
        }
    );
    assert_eq!(
        parse_route(&["auth", "exec", "--providers", "anthropic,openai", "--", "pi"]),
        Route::AuthLocal {
            action: "exec".into(),
            args: vec![
                "--providers".into(),
                "anthropic,openai".into(),
                "--".into(),
                "pi".into(),
            ],
        }
    );
    assert!(matches!(
        parse_route(&["auth", "list"]),
        Route::ServiceCall { ref service, ref action, .. } if service == "auth" && action == "list"
    ));
    assert!(matches!(
        parse_route(&["auth", "resolve-ref", "--provider", "anthropic"]),
        Route::ServiceCall { ref service, ref action, .. } if service == "auth" && action == "resolve-ref"
    ));
}

#[test]
fn auth_key_and_auth_exec_end_to_end_with_memory_keychain_and_mcp_exclusion() -> TestResult {
    let dir = ScratchDir::new("e2e")?;
    let kc = MemoryKeychainBackend::new();

    let anth_work_ref = KeychainRef::for_profile("local", "anthropic", "work")?;
    let anth_work_val = synthetic_anth("Work");
    kc.store_credential(&anth_work_ref, &CredentialBlob::from_utf8(anth_work_val.clone())?)?;

    let anth_back_ref = KeychainRef::for_profile("local", "anthropic", "backup")?;
    let anth_back_val = synthetic_anth("Back");
    kc.store_credential(&anth_back_ref, &CredentialBlob::from_utf8(anth_back_val.clone())?)?;

    let openai_ref = KeychainRef::for_profile("local", "openai", "default")?;
    let openai_val = synthetic_openai("Def");
    kc.store_credential(&openai_ref, &CredentialBlob::from_utf8(openai_val.clone())?)?;

    let mut responses = BTreeMap::new();
    responses.insert(
        ("local".into(), "anthropic".into(), None),
        json!({
            "host_id": "local",
            "provider": "anthropic",
            "profile": "work",
            "provider_kind": "model_api",
            "env_var": "ANTHROPIC_API_KEY",
            "keychain_ref": anth_work_ref.to_uri(),
            "non_secret_env": {}
        }),
    );
    responses.insert(
        ("local".into(), "anthropic".into(), Some("backup".into())),
        json!({
            "host_id": "local",
            "provider": "anthropic",
            "profile": "backup",
            "provider_kind": "model_api",
            "env_var": "ANTHROPIC_API_KEY",
            "keychain_ref": anth_back_ref.to_uri(),
            "non_secret_env": {}
        }),
    );
    responses.insert(
        ("local".into(), "openai".into(), None),
        json!({
            "host_id": "local",
            "provider": "openai",
            "profile": "default",
            "provider_kind": "model_api",
            "env_var": "OPENAI_API_KEY",
            "keychain_ref": openai_ref.to_uri(),
            "non_secret_env": { "OPENAI_ORG": "org-acme" }
        }),
    );
    responses.insert(
        ("local".into(), "bedrock".into(), None),
        json!({
            "host_id": "local",
            "provider": "bedrock",
            "profile": "prod",
            "provider_kind": "cloud_auth",
            "env_var": "",
            "non_secret_env": {
                "AWS_PROFILE": "br-prod",
                "AWS_REGION": "us-east-1"
            }
        }),
    );

    let hub = MockAuthHub::start(dir.path().join("owod.sock"), responses)?;

    // 1. `owo auth key anthropic` writes exact secret bytes with NO trailing newline.
    let mut rpc = hub.connect()?;
    let mut out = Vec::new();
    execute_auth_key_cmd(&mut rpc, &kc, &["anthropic".into()], &mut out)?;
    assert!(
        out == anth_work_val.as_bytes(),
        "auth key output must match Keychain bytes with no trailing newline"
    );
    assert!(!out.ends_with(b"\n"), "auth key must not emit trailing newline");

    // 2. `owo auth key anthropic --profile backup --host local` selects explicit profile.
    let mut out_back = Vec::new();
    execute_auth_key_cmd(
        &mut rpc,
        &kc,
        &[
            "anthropic".into(),
            "--profile".into(),
            "backup".into(),
            "--host".into(),
            "local".into(),
        ],
        &mut out_back,
    )?;
    assert!(
        out_back == anth_back_val.as_bytes(),
        "auth key --profile backup must return backup credential bytes"
    );

    // 3. `owo auth key bedrock` (no Keychain item) fails closed.
    let mut out_iam = Vec::new();
    assert!(execute_auth_key_cmd(&mut rpc, &kc, &["bedrock".into()], &mut out_iam).is_err());
    assert!(out_iam.is_empty());

    // 4. `owo auth exec --providers anthropic:backup,openai,bedrock -- /usr/bin/python3 ...`
    //    injects all Keychain + non_secret_env vars and passes metacharacters literally (zero shell interpolation).
    let dump_path = dir.path().join("child-env.json");
    let lit_arg = "$(touch /tmp/should-never-run);`id`;$ANTHROPIC_API_KEY";
    let py_script = r#"import json, os, sys
out = {
  'argv': sys.argv[2:],
  'anth': os.environ.get('ANTHROPIC_API_KEY', ''),
  'openai': os.environ.get('OPENAI_API_KEY', ''),
  'org': os.environ.get('OPENAI_ORG', ''),
  'aws_profile': os.environ.get('AWS_PROFILE', ''),
  'aws_region': os.environ.get('AWS_REGION', ''),
}
with open(sys.argv[1], 'w') as f:
  json.dump(out, f)
"#;

    let exit_code = execute_auth_exec_cmd(
        &mut rpc,
        &kc,
        &[
            "--providers".into(),
            "anthropic:backup,openai,bedrock".into(),
            "--".into(),
            "/usr/bin/python3".into(),
            "-c".into(),
            py_script.into(),
            dump_path.to_string_lossy().into_owned(),
            lit_arg.into(),
        ],
    )?;
    assert_eq!(exit_code, 0);
    let captured: Value = serde_json::from_str(&fs::read_to_string(&dump_path)?)?;
    assert!(
        captured.get("anth").and_then(Value::as_str) == Some(anth_back_val.as_str()),
        "child must receive injected anthropic credential"
    );
    assert!(
        captured.get("openai").and_then(Value::as_str) == Some(openai_val.as_str()),
        "child must receive injected openai credential"
    );
    assert_eq!(captured.get("org").and_then(Value::as_str), Some("org-acme"));
    assert_eq!(
        captured.get("aws_profile").and_then(Value::as_str),
        Some("br-prod")
    );
    assert_eq!(
        captured.get("aws_region").and_then(Value::as_str),
        Some("us-east-1")
    );
    assert_eq!(
        captured
            .pointer("/argv/0")
            .and_then(Value::as_str),
        Some(lit_arg),
        "child argv must undergo zero shell interpolation"
    );

    // Non-zero child exit code propagates cleanly.
    let nonzero = execute_auth_exec_cmd(
        &mut rpc,
        &kc,
        &[
            "--providers".into(),
            "bedrock".into(),
            "--".into(),
            "/usr/bin/python3".into(),
            "-c".into(),
            "import sys; sys.exit(42)".into(),
        ],
    )?;
    assert_eq!(nonzero, 42);

    // 5. Confirm `mcp.rs` NEVER exposes `owo_auth_key` or `owo_auth_exec` in `tools/list` or `tools/call`.
    let mcp_rpc = hub.connect()?;
    let mut mcp = McpServer::new(mcp_rpc);
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"owo_auth_key\",\"arguments\":{\"provider\":\"anthropic\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{\"name\":\"owo_auth_exec\",\"arguments\":{\"providers\":\"anthropic\"}}}\n"
    );
    let mut mcp_out = Vec::new();
    mcp.serve_stdio(Cursor::new(input.as_bytes()), &mut mcp_out)?;
    let mcp_lines: Vec<Value> = String::from_utf8(mcp_out)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(mcp_lines.len(), 4);

    let tools = mcp_lines[1]
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .ok_or("missing tools list")?;
    let tool_names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    assert!(tool_names.contains(&"owo_auth_resolve_ref"));
    assert!(
        !tool_names.contains(&"owo_auth_key"),
        "owo mcp MUST NEVER expose owo_auth_key"
    );
    assert!(
        !tool_names.contains(&"owo_auth_exec"),
        "owo mcp MUST NEVER expose owo_auth_exec"
    );
    assert!(
        mcp_lines[2].get("error").is_some()
            || mcp_lines[2].pointer("/result/isError") == Some(&Value::Bool(true)),
        "MCP tools/call owo_auth_key must fail closed"
    );
    assert!(
        mcp_lines[3].get("error").is_some()
            || mcp_lines[3].pointer("/result/isError") == Some(&Value::Bool(true)),
        "MCP tools/call owo_auth_exec must fail closed"
    );

    Ok(())
}

#[test]
fn adversarial_auth_key_exec_parsing_and_spoofed_resolve_ref_fail_closed() -> TestResult {
    // 1. Adversarial `owo auth key` args.
    let bad_key_cases: &[&[&str]] = &[
        &[],
        &["-anthropic"],
        &["--evil"],
        &["anthropic", "--profile", "-work"],
        &["anthropic", "--profile=-work"],
        &["anthropic", "--host", "-local"],
        &["anthropic", "--host", "all"],
        &["anth\0ropic"],
        &["anthropic", "--profile", "wo\0rk"],
        &["anthropic", "--host", "lo\0cal"],
        &["anthropic", "extra"],
        &["anthropic", "--profile", "a", "--profile", "b"],
        &["anthropic", "--host", "local", "--host", "local"],
        &["ANTHROPIC"],
    ];
    for case in bad_key_cases {
        let owned: Vec<String> = case.iter().map(|s| (*s).to_owned()).collect();
        assert!(
            parse_auth_key_options(&owned).is_err(),
            "expected auth key rejection for case"
        );
    }

    // Raw credential in provider, profile, or unexpected arg fails closed without echoing.
    let raw_cred = synthetic_anth("BadArg");
    assert!(parse_auth_key_options(std::slice::from_ref(&raw_cred)).is_err());
    assert!(parse_auth_key_options(&["anthropic".into(), "--profile".into(), raw_cred.clone()]).is_err());
    let extra_err = parse_auth_key_options(&["anthropic".into(), raw_cred.clone()])
        .err()
        .map(|e| e.format_three_part())
        .unwrap_or_default();
    assert!(
        !extra_err.is_empty() && !extra_err.contains(raw_cred.as_str()),
        "unexpected arg error must never echo raw credentials"
    );
    let exec_extra_err = parse_auth_exec_options(&[
        "--providers".into(),
        "anthropic".into(),
        raw_cred.clone(),
        "--".into(),
        "/usr/bin/env".into(),
    ])
    .err()
    .map(|e| e.format_three_part())
    .unwrap_or_default();
    assert!(
        !exec_extra_err.is_empty() && !exec_extra_err.contains(raw_cred.as_str()),
        "unexpected auth exec arg error must never echo raw credentials"
    );
    // Offline validation via `run_cli_with_io` rejects bad syntax without dialing owod.sock.
    let mut cli_out = Vec::new();
    assert!(owo_cli::run_cli_with_io(
        &["auth".into(), "exec".into(), "--providers".into(), "anthropic".into(), "/usr/bin/env".into()],
        Cursor::new(&[][..]),
        &mut cli_out,
    )
    .is_err());

    // 2. Adversarial `owo auth exec` args: missing `--`, leading-dash cmd, NULs, bad CSV.
    let bad_exec_cases: &[&[&str]] = &[
        &[],
        &["--providers", "anthropic", "/usr/bin/env"], // missing `--`
        &["--providers", "anthropic", "--"],            // missing cmd after `--`
        &["--", "/usr/bin/env"],                        // missing `--providers`
        &["--providers", "anthropic", "--", "-sh"],     // leading-dash executable
        &["--providers", "anthropic", "--", "--flag"],  // leading-dash executable
        &["--providers", "anthropic", "--", ""],        // empty executable
        &["--providers", "-anthropic", "--", "/usr/bin/env"],
        &["--providers", "", "--", "/usr/bin/env"],
        &["--providers", "anthropic,", "--", "/usr/bin/env"],
        &["--providers", ",openai", "--", "/usr/bin/env"],
        &["--providers", "anthropic,,openai", "--", "/usr/bin/env"],
        &["--providers", "anthropic,anthropic", "--", "/usr/bin/env"],
        &["--providers", "anthropic:-bad", "--", "/usr/bin/env"],
        &["--providers", "anthropic", "--host", "all", "--", "/usr/bin/env"],
        &["--providers", "anthropic", "--host", "-local", "--", "/usr/bin/env"],
        &["--providers", "anth\0ropic", "--", "/usr/bin/env"],
        &["--providers", "anthropic", "--", "/usr/bin/env\0"],
        &["--providers", "anthropic", "--", "/usr/bin/env", "a\0b"],
        &["--providers", "anthropic", "--unknown", "x", "--", "/usr/bin/env"],
    ];
    for case in bad_exec_cases {
        let owned: Vec<String> = case.iter().map(|s| (*s).to_owned()).collect();
        assert!(
            parse_auth_exec_options(&owned).is_err(),
            "expected auth exec rejection for case"
        );
    }

    // 3. Spoofed `auth.resolve_ref` returning mismatched `keychain_ref`, cross-target substitution,
    //    missing Keychain item, or dangerous env vars (`DYLD_INSERT_LIBRARIES`, `PATH`,
    //    `NODE_OPTIONS`, `GIT_SSH_COMMAND`, `SSL_CERT_FILE`, `HTTPS_PROXY`) all fail closed.
    let dir = ScratchDir::new("spoof")?;
    let kc = MemoryKeychainBackend::new();
    let other_ref = KeychainRef::for_profile("local", "openai", "work")?;
    kc.store_credential(&other_ref, &CredentialBlob::from_utf8(synthetic_openai("Sub"))?)?;
    let mut spoof_responses = BTreeMap::new();
    spoof_responses.insert(
        ("local".into(), "anthropic".into(), Some("mismatch".into())),
        json!({
            "host_id": "local",
            "provider": "anthropic",
            "profile": "mismatch",
            "provider_kind": "model_api",
            "env_var": "ANTHROPIC_API_KEY",
            "keychain_ref": other_ref.to_uri(),
            "non_secret_env": {}
        }),
    );
    spoof_responses.insert(
        ("local".into(), "anthropic".into(), Some("sub".into())),
        json!({
            "host_id": "local",
            "provider": "openai",
            "profile": "work",
            "provider_kind": "model_api",
            "env_var": "OPENAI_API_KEY",
            "keychain_ref": other_ref.to_uri(),
            "non_secret_env": {}
        }),
    );
    spoof_responses.insert(
        ("local".into(), "anthropic".into(), Some("missing".into())),
        json!({
            "host_id": "local",
            "provider": "anthropic",
            "profile": "missing",
            "provider_kind": "model_api",
            "env_var": "ANTHROPIC_API_KEY",
            "keychain_ref": KeychainRef::for_profile("local", "anthropic", "missing")?.to_uri(),
            "non_secret_env": {}
        }),
    );
    for (tag, env_key) in [
        ("dyld", "DYLD_INSERT_LIBRARIES"),
        ("path", "PATH"),
        ("node", "NODE_OPTIONS"),
        ("gitssh", "GIT_SSH_COMMAND"),
        ("ssl", "SSL_CERT_FILE"),
        ("proxy", "HTTPS_PROXY"),
    ] {
        spoof_responses.insert(
            ("local".into(), "anthropic".into(), Some(tag.into())),
            json!({
                "host_id": "local",
                "provider": "anthropic",
                "profile": tag,
                "provider_kind": "model_api",
                "env_var": "ANTHROPIC_API_KEY",
                "non_secret_env": { env_key: "evil-value" }
            }),
        );
    }
    let hub = MockAuthHub::start(dir.path().join("owod.sock"), spoof_responses)?;
    let mut rpc = hub.connect()?;
    let mut out = Vec::new();
    for bad_prof in ["mismatch", "sub", "missing"] {
        assert!(execute_auth_key_cmd(
            &mut rpc,
            &kc,
            &["anthropic".into(), "--profile".into(), bad_prof.into()],
            &mut out,
        )
        .is_err());
    }
    for bad_prof in ["mismatch", "sub", "missing", "dyld", "path", "node", "gitssh", "ssl", "proxy"] {
        assert!(execute_auth_exec_cmd(
            &mut rpc,
            &kc,
            &[
                "--providers".into(),
                format!("anthropic:{bad_prof}"),
                "--".into(),
                "/usr/bin/env".into(),
            ],
        )
        .is_err());
    }
    assert!(out.is_empty());

    Ok(())
}
