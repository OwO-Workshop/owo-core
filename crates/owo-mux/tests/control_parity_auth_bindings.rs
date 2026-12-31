//! Tier 5 OwO Control parity replay for `ptyd.session_create` with decoupled `auth_bindings`
//! across the production OwO Mux bridge, `owo` CLI, and `owo mcp` on an isolated `owod` +
//! `owo-authd` + `owo-ptyd` + `MemoryKeychainBackend` stack (`OwO-Workshop/owo-core#481`).
//!
//! Also verifies the `CHARTER.md` §10.6 CLI-only boundary: `owo mcp` never exposes raw-secret
//! commands (`owo_auth_key` / `owo_auth_exec`) while `ptyd.session_create` stays strictly
//! metadata-only over `owod.sock`, `ptyd.db`, `owo-log.db`, and `StateTable`.

mod common;

use std::fs;
use std::io::Cursor;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use common::{
    assert_real_fault_rejected, until_with, FixtureTempDir, IsolatedHub, MuxControlFixture,
};
use owo_authd::{AuthConfig, AuthDaemon, AuthService, AuthStore};
use owo_cli::mcp::McpServer;
use owo_cli::rpc_client::{parse_service_call_arguments, RpcClient};
use owo_ctl::keychain::{CredentialBlob, KeychainBackend, KeychainRef, MemoryKeychainBackend};
use owo_ctl::{CtlError, InjectEvent};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService};
use serde_json::{json, Map, Value};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const LIMIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
enum Entry {
    MuxBridge,
    Cli,
    Mcp,
}

#[derive(Clone)]
struct SharedMemoryKeychain {
    inner: Arc<MemoryKeychainBackend>,
}

impl SharedMemoryKeychain {
    fn new() -> Self {
        Self {
            inner: Arc::new(MemoryKeychainBackend::new()),
        }
    }
}

impl KeychainBackend for SharedMemoryKeychain {
    fn store_credential(
        &self,
        key_ref: &KeychainRef,
        blob: &CredentialBlob,
    ) -> std::result::Result<(), CtlError> {
        self.inner.store_credential(key_ref, blob)
    }

    fn load_credential(
        &self,
        key_ref: &KeychainRef,
    ) -> std::result::Result<Option<CredentialBlob>, CtlError> {
        self.inner.load_credential(key_ref)
    }

    fn delete_credential(&self, key_ref: &KeychainRef) -> std::result::Result<bool, CtlError> {
        self.inner.delete_credential(key_ref)
    }

    fn has_credential(&self, key_ref: &KeychainRef) -> std::result::Result<bool, CtlError> {
        self.inner.has_credential(key_ref)
    }
}

fn synthetic_anth(tag: &str) -> String {
    let p = ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat();
    format!("{p}03-Par{tag}0123456789abcdef")
}

fn synthetic_openai(tag: &str) -> String {
    let p = ["s", "k", "-", "p", "r", "o", "j", "-"].concat();
    format!("{p}Par{tag}0123456789abcdef")
}

fn until(ready: impl FnMut() -> Result<bool>) -> Result {
    until_with(LIMIT, ready)
}

fn overview_counts(observer: &mut RpcClient<UnixStream>) -> Result<Value> {
    let params = serde_json::from_value(json!({"service_id": "ptyd", "key": "overview"}))?;
    let reply = observer.call_raw("state.get", params)?;
    let payload = &reply["entries"][0]["payload"];
    Ok(json!([payload["session_count"], payload["live_pty_count"]]))
}

fn tap_cmd_n(count: u8) -> InjectEvent {
    InjectEvent::KeyTap {
        key: "n".into(),
        modifiers: vec!["cmd".into()],
        count,
    }
}

fn click(id: &str) -> InjectEvent {
    InjectEvent::PointerClick {
        x: 0.0,
        y: 0.0,
        button: Some("left".into()),
        count: 1,
        target_id: Some(id.to_owned()),
        meta: false,
    }
}

fn assert_file_free_of_creds(path: &Path, creds: &[&str]) -> Result {
    if !path.exists() {
        return Ok(());
    }
    let raw = fs::read(path)?;
    for cred in creds {
        let needle = cred.as_bytes();
        assert!(
            !raw.windows(needle.len()).any(|w| w == needle),
            "raw credential bytes leaked to disk"
        );
    }
    Ok(())
}

fn exercise(entry: Entry, root: &Path, inject_duplicate_leaf: bool) -> Result<Value> {
    let hub_dir = root.join("hub");
    let ptyd_dir = root.join("ptyd");
    fs::create_dir(&hub_dir)?;
    fs::create_dir(&ptyd_dir)?;

    let hub = IsolatedHub::start_in_dir(&hub_dir)?;
    let socket = hub.socket().to_path_buf();
    let shared_kc = SharedMemoryKeychain::new();

    let (auth_store, _) = AuthStore::open(&root.join("authd.db"))?;
    let auth_owner = AuthService::new(
        auth_store,
        shared_kc.clone(),
        AuthConfig {
            switch_confirm: false,
            ..AuthConfig::default()
        },
    );
    let mut auth_daemon = AuthDaemon::connect(&socket, LIMIT, auth_owner)?;
    let auth_stop = Arc::new(AtomicBool::new(false));
    let auth_signal = Arc::clone(&auth_stop);
    let auth_worker = thread::spawn(move || auth_daemon.run_until(&auth_signal));

    let mut ptyd_cfg = PtydConfig::in_dir(&ptyd_dir);
    ptyd_cfg.keychain = Arc::new(shared_kc.clone());
    let ptyd_svc = PtydService::open(ptyd_cfg)?;
    let mut ptyd_daemon = PtydDaemon::start(socket.clone(), ptyd_svc)?;
    until(|| Ok(ptyd_daemon.is_connected()))?;

    let anth_cred = synthetic_anth("Work");
    let openai_cred = synthetic_openai("Work");
    let all_creds = [anth_cred.as_str(), openai_cred.as_str()];

    let env_out = root.join("env.out");
    let ready_out = root.join("ready.out");
    let script = format!(
        "/usr/bin/env > '{}'; echo READY > '{}'; exec /bin/cat",
        env_out.display(),
        ready_out.display()
    );

    let mut observer = hub.connect_client()?;
    for payload in [
        json!({
            "host_id": "local",
            "provider": "anthropic",
            "profile": "work",
            "credential": anth_cred,
        }),
        json!({
            "host_id": "local",
            "provider": "openai",
            "profile": "work",
            "credential": openai_cred,
        }),
        json!({
            "host_id": "local",
            "provider": "bedrock",
            "profile": "prod",
            "metadata": {
                "aws_profile": "br-parity",
                "aws_region": "us-east-1"
            }
        }),
    ] {
        let Value::Object(map) = payload else {
            return Err("expected login object".into());
        };
        let _ = observer.dispatch_dynamic("auth", "login", map, None)?;
    }

    // Seed one baseline session so Mux attaches cleanly before triggering the target launch.
    let _ = observer.dispatch_dynamic(
        "ptyd",
        "session_create",
        serde_json::from_value(json!({
            "title": "Base",
            "session_id": "seed-1",
            "program": "/bin/cat",
            "cwd": root,
        }))?,
        None,
    )?;
    until(|| Ok(overview_counts(&mut observer)? == json!([1, 1])))?;

    // Register a custom preset carrying decoupled `auth_providers` for the Mux bridge tile path.
    let preset = json!({
        "id": "pi-bound",
        "name": "Pi Bound",
        "agent_kind": "pi",
        "workspace_mode": "current",
        "command": "/bin/sh",
        "args": ["-c", script],
        "auth_providers": ["anthropic", "openai", "bedrock"]
    });
    let _ = observer.dispatch_dynamic(
        "ptyd",
        "preset",
        serde_json::from_value(json!({ "op": "upsert", "preset": preset }))?,
        None,
    )?;

    let fixture = MuxControlFixture::builder(format!("t5-481-{entry:?}"))
        .attach_to_hub(&hub)
        .use_live_host_probe()
        .initial_cwd(root.to_owned())
        .spawn()?;
    let mux = Arc::clone(fixture.controller());

    let obs_res = (|| -> Result<Value> {
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .runtime()
                .shell()
                .terminal()
                .is_attached())
        })?;
        until(|| {
            Ok(mux
                .lock()
                .map_err(|_| "mux lock")?
                .runtime()
                .shell()
                .custom_session_presets()
                .iter()
                .any(|p| p.id == "pi-bound"))
        })?;

        let mut mcp_excludes_raw_secret_cmds = true;

        match entry {
            Entry::MuxBridge => {
                let _ = fixture.inject_typed(&[tap_cmd_n(2), click("session_picker_custom_pi-bound")])?;
            }
            Entry::Cli => {
                let raw_json = json!({
                    "title": "Pi Bound",
                    "program": "/bin/sh",
                    "args": ["-c", script],
                    "cwd": root,
                    "agent_kind": "pi",
                    "auth_bindings": [
                        { "provider": "anthropic" },
                        { "provider": "openai" },
                        { "provider": "bedrock" }
                    ]
                })
                .to_string();
                let owo_cli::Route::ServiceCall {
                    service,
                    action,
                    args,
                } = owo_cli::parse_route(&["ptyd", "session_create", "--json", &raw_json])
                else {
                    return Err("CLI failed to parse ptyd session_create route".into());
                };
                let parsed = parse_service_call_arguments(&service, &action, &args)?;
                let mut cli_rpc = hub.connect_client()?;
                let reply = cli_rpc.dispatch_dynamic(&service, &action, parsed, None)?;
                let reply_str = serde_json::to_string(&reply)?;
                for cred in &all_creds {
                    assert!(
                        !reply_str.contains(cred),
                        "CLI session_create reply leaked raw credentials"
                    );
                }
            }
            Entry::Mcp => {
                let rpc = hub.connect_client()?;
                let mut mcp = McpServer::new(rpc);
                let create_call = json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "owo_ptyd_session_create",
                        "arguments": {
                            "title": "Pi Bound",
                            "program": "/bin/sh",
                            "args": ["-c", script],
                            "cwd": root,
                            "agent_kind": "pi",
                            "auth_bindings": [
                                { "provider": "anthropic" },
                                { "provider": "openai" },
                                { "provider": "bedrock" }
                            ]
                        }
                    }
                });
                let input = format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{}}}}\n\
                     {{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{{}}}}\n\
                     {create_call}\n\
                     {{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{{\"name\":\"owo_auth_key\",\"arguments\":{{\"provider\":\"anthropic\"}}}}}}\n\
                     {{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/call\",\"params\":{{\"name\":\"owo_auth_exec\",\"arguments\":{{\"providers\":\"anthropic\"}}}}}}\n"
                );
                let mut out = Vec::new();
                mcp.serve_stdio(Cursor::new(input.as_bytes()), &mut out)?;
                let raw_out = String::from_utf8(out)?;
                for cred in &all_creds {
                    assert!(!raw_out.contains(cred), "MCP stdout leaked raw credentials");
                }
                let lines: Vec<Value> = raw_out
                    .lines()
                    .map(serde_json::from_str)
                    .collect::<std::result::Result<_, _>>()?;
                let tools = lines[1]
                    .pointer("/result/tools")
                    .and_then(Value::as_array)
                    .ok_or("missing MCP tools list")?;
                let names: Vec<&str> = tools
                    .iter()
                    .filter_map(|t| t.get("name").and_then(Value::as_str))
                    .collect();
                mcp_excludes_raw_secret_cmds = !names.contains(&"owo_auth_key")
                    && !names.contains(&"owo_auth_exec")
                    && (lines[3].get("error").is_some()
                        || lines[3].pointer("/result/isError") == Some(&Value::Bool(true)))
                    && (lines[4].get("error").is_some()
                        || lines[4].pointer("/result/isError") == Some(&Value::Bool(true)));
                assert!(
                    lines[2].pointer("/result/isError") != Some(&Value::Bool(true))
                        && lines[2].get("error").is_none(),
                    "MCP owo_ptyd_session_create failed"
                );
            }
        }

        until(|| Ok(overview_counts(&mut observer)? == json!([2, 2]) && ready_out.exists()))?;

        let mut extra_sid: Option<String> = None;
        if inject_duplicate_leaf {
            // REAL fixture-level duplicate `ptyd.session_create` through `owod`:
            // agent_profile, bound_providers, and injected creds stay identical while
            // `overview_counts` jumps `[2, 2]` -> `[3, 3]`.
            let dup = observer.dispatch_dynamic(
                "ptyd",
                "session_create",
                serde_json::from_value(json!({
                    "title": "Extra Fault",
                    "session_id": "fault-extra",
                    "program": "/bin/cat",
                    "cwd": root,
                }))?,
                None,
            )?;
            extra_sid = dup
                .get("session")
                .and_then(|s| s.get("session_id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            until(|| Ok(overview_counts(&mut observer)? == json!([3, 3])))?;
        }

        let observed_counts = overview_counts(&mut observer)?;
        let list_res = observer.dispatch_dynamic("ptyd", "session_list", Map::new(), None)?;
        let sessions = list_res
            .get("sessions")
            .and_then(Value::as_array)
            .ok_or("missing sessions array")?;
        let created = sessions
            .iter()
            .find(|s| {
                let id = s.pointer("/session/session_id").and_then(Value::as_str);
                id != Some("seed-1") && id != Some("fault-extra")
            })
            .ok_or("missing created session in session_list")?;
        let agent_profile = created
            .get("agent_profile")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let agent_kind = created
            .pointer("/session/agent_kind")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let bound_providers: Vec<String> = created
            .pointer("/session/auth_bindings")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|b| b.get("provider").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();

        // Audit StateTable + owo-log.db RPC for zero secret bytes.
        for svc_id in ["ptyd", "auth"] {
            let mut st_params = Map::new();
            st_params.insert("service_id".into(), Value::String(svc_id.to_owned()));
            let state_res = observer.call_raw("state.get", st_params)?;
            let state_str = serde_json::to_string(&state_res)?;
            for cred in &all_creds {
                assert!(
                    !state_str.contains(cred),
                    "StateTable leaked raw credential bytes"
                );
            }
        }
        let mut log_params = Map::new();
        log_params.insert("limit".into(), Value::from(1_000_u64));
        let log_res = observer.log_query(log_params)?;
        let log_str = serde_json::to_string(&log_res)?;
        for cred in &all_creds {
            assert!(
                !log_str.contains(cred),
                "owo-log.db query leaked raw credential bytes"
            );
        }

        let env_dump = fs::read_to_string(&env_out)?;
        let injected_anth_ok = env_dump.contains(&format!("ANTHROPIC_API_KEY={anth_cred}"));
        let injected_openai_ok = env_dump.contains(&format!("OPENAI_API_KEY={openai_cred}"));
        let injected_aws_profile = env_dump
            .lines()
            .find_map(|l| l.strip_prefix("AWS_PROFILE="))
            .unwrap_or_default()
            .to_owned();
        let injected_aws_region = env_dump
            .lines()
            .find_map(|l| l.strip_prefix("AWS_REGION="))
            .unwrap_or_default()
            .to_owned();

        // Close created session(s) so scrollback is not checkpointed onto disk on stop.
        for sid in created
            .pointer("/session/session_id")
            .and_then(Value::as_str)
            .into_iter()
            .chain(extra_sid.as_deref())
        {
            let mut close = Map::new();
            close.insert("session_id".into(), Value::String(sid.to_owned()));
            let _ = observer.dispatch_dynamic("ptyd", "session_close", close, None)?;
        }

        Ok(json!({
            "overview_counts": observed_counts,
            "agent_profile": agent_profile,
            "agent_kind": agent_kind,
            "bound_providers": bound_providers,
            "injected_anth_ok": injected_anth_ok,
            "injected_openai_ok": injected_openai_ok,
            "injected_aws_profile": injected_aws_profile,
            "injected_aws_region": injected_aws_region,
            "mcp_excludes_raw_secret_cmds": mcp_excludes_raw_secret_cmds,
        }))
    })();

    let shutdown_res = fixture.shutdown();
    ptyd_daemon.stop();
    auth_stop.store(true, Ordering::Release);
    let _ = auth_worker.join();
    shutdown_res?;

    let obs = obs_res?;

    for db_file in [
        ptyd_dir.join("ptyd.db"),
        ptyd_dir.join("ptyd.db-wal"),
        hub_dir.join("db").join("owo-log.db"),
        hub_dir.join("db").join("owo-log.db-wal"),
        root.join("authd.db"),
        root.join("authd.db-wal"),
    ] {
        assert_file_free_of_creds(&db_file, &all_creds)?;
    }

    Ok(obs)
}

#[test]
fn tier5_ptyd_session_create_auth_bindings_parity_across_mux_cli_and_mcp() -> Result {
    let mut observations = Vec::new();
    for entry in [Entry::MuxBridge, Entry::Cli, Entry::Mcp] {
        let root = FixtureTempDir::new(&format!("owo-t5-481-{entry:?}"))?;
        observations.push(exercise(entry, root.path(), false)?);
    }

    let expected = json!({
        "overview_counts": [2, 2],
        "agent_profile": "pi",
        "agent_kind": "pi",
        "bound_providers": ["anthropic", "openai", "bedrock"],
        "injected_anth_ok": true,
        "injected_openai_ok": true,
        "injected_aws_profile": "br-parity",
        "injected_aws_region": "us-east-1",
        "mcp_excludes_raw_secret_cmds": true,
    });

    assert_eq!(observations[0], expected, "Mux bridge observation mismatch");
    assert_eq!(observations[1], expected, "CLI observation mismatch");
    assert_eq!(observations[2], expected, "MCP observation mismatch");

    // REAL fixture-level duplicate session_create fault injection: bound providers and injected
    // creds match identically while overview_counts jumps [2, 2] -> [3, 3].
    let fault_root = FixtureTempDir::new("owo-t5-481-fault")?;
    let fault = exercise(Entry::Mcp, fault_root.path(), true)?;
    assert_real_fault_rejected(
        &observations[0],
        &fault,
        &[
            "agent_profile",
            "agent_kind",
            "bound_providers",
            "injected_anth_ok",
            "injected_openai_ok",
            "injected_aws_profile",
            "injected_aws_region",
            "mcp_excludes_raw_secret_cmds",
        ],
        "ptyd.session_create#auth_bindings",
    )?;

    Ok(())
}
