//! Tier 1/2 integration tests for decoupled `auth_bindings`, in-memory Keychain injection
//! across `create_session`, `reconnect_box`, and `auth_handoff`, manifest frame budget, and
//! zero-plaintext verification across `ptyd.db`, `spawn_configs`, `owo-log.db`, and `StateTable`
//! (`OwO-Workshop/owo-core#481`).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_authd::{AuthConfig, AuthDaemon, AuthService, AuthStore};
use owo_cli::rpc_client::RpcClient;
use owo_ctl::keychain::{CredentialBlob, KeychainBackend, KeychainRef, MemoryKeychainBackend};
use owo_ctl::{CtlError, Envelope, RegisterParams, MAX_FRAME_BYTES};
use owo_ptyd::{
    build_ability_manifest, AuthBinding, AuthRefResolver, CommandOutput, CommandRunner,
    CreateSessionParams, MultiBoxError, PtydConfig, PtydDaemon, PtydService, ResolvedAuthRef,
    TransportKind, SERVICE_ID,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct ScratchDir {
    path: PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TMP_SEQ.fetch_add(1, Ordering::AcqRel);
        let path = PathBuf::from(format!("/tmp/owo-481-{tag}-{}-{seq}", std::process::id()));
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
    ) -> Result<(), CtlError> {
        self.inner.store_credential(key_ref, blob)
    }

    fn load_credential(&self, key_ref: &KeychainRef) -> Result<Option<CredentialBlob>, CtlError> {
        self.inner.load_credential(key_ref)
    }

    fn delete_credential(&self, key_ref: &KeychainRef) -> Result<bool, CtlError> {
        self.inner.delete_credential(key_ref)
    }

    fn has_credential(&self, key_ref: &KeychainRef) -> Result<bool, CtlError> {
        self.inner.has_credential(key_ref)
    }
}

fn synthetic_anth_cred(tag: &str) -> String {
    let p = ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat();
    format!("{p}03-Test{tag}0123456789abcdef")
}

fn synthetic_openai_cred(tag: &str) -> String {
    let p = ["s", "k", "-", "p", "r", "o", "j", "-"].concat();
    format!("{p}Test{tag}0123456789abcdef")
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    while !pred() {
        if Instant::now() >= deadline {
            return Err("timed out waiting for condition".into());
        }
        thread::sleep(Duration::from_millis(15));
    }
    Ok(())
}

fn read_scrollback_until_all(
    rpc: &mut RpcClient<std::os::unix::net::UnixStream>,
    session_id: &str,
    markers: &[&str],
    timeout: Duration,
) -> Result<String, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut args = Map::new();
        args.insert("session_id".into(), Value::String(session_id.to_owned()));
        let res = rpc.dispatch_dynamic("ptyd", "session_scrollback", args, None)?;
        let text = res
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if markers.iter().all(|marker| text.contains(marker)) {
            return Ok(text);
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out waiting for marker in scrollback of '{session_id}'").into());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn assert_file_free_of_markers(path: &Path, markers: &[&str]) -> TestResult {
    if !path.exists() {
        return Ok(());
    }
    let raw = fs::read(path)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("<file>");
    for (idx, marker) in markers.iter().enumerate() {
        let needle = marker.as_bytes();
        assert!(
            !raw.windows(needle.len()).any(|w| w == needle),
            "forbidden credential bytes (marker #{idx}) found in {name}"
        );
    }
    Ok(())
}

#[test]
fn ptyd_register_frame_stays_strictly_under_8192_bytes() -> TestResult {
    let abilities = build_ability_manifest();
    abilities.validate()?;
    let manifest_bytes = serde_json::to_vec(&abilities)?;
    assert!(
        manifest_bytes.len() < 8_192,
        "manifest ({} B) must stay under 8192 B",
        manifest_bytes.len()
    );

    let reg = RegisterParams {
        service_id: SERVICE_ID.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        pid: std::process::id(),
        host_id: None,
        capabilities: vec!["state".to_owned(), "streams".to_owned()],
        abilities,
        extra: Map::new(),
    };
    let Value::Object(reg_map) = serde_json::to_value(&reg)? else {
        return Err("register params did not serialize to object".into());
    };
    let env = Envelope::Req {
        id: 2,
        method: "service.register".to_owned(),
        params: reg_map,
    };
    let wire_bytes = serde_json::to_vec(&env)?;
    assert!(
        wire_bytes.len() + 4 < 8_192,
        "full service.register AF_UNIX frame ({} B) must stay strictly under 8192 B",
        wire_bytes.len() + 4
    );
    assert!(wire_bytes.len() <= MAX_FRAME_BYTES);
    Ok(())
}

#[test]
fn isolated_hub_multi_provider_keychain_injection_handoff_and_zero_leaks() -> TestResult {
    let dir = ScratchDir::new("e2e")?;
    let hub_dir = dir.path().join("hub");
    let ptyd_dir = dir.path().join("ptyd");
    fs::create_dir_all(&hub_dir)?;
    fs::create_dir_all(&ptyd_dir)?;
    let socket = dir.path().join("owod.sock");

    let _hub = HubServer::bind(&socket, MicrokernelHub::open(HubConfig::in_dir(&hub_dir))?)?;

    // Shared in-memory Keychain backend (never touches macOS Login Keychain).
    let shared_kc = SharedMemoryKeychain::new();

    let (auth_store, _) = AuthStore::open(&dir.path().join("authd.db"))?;
    let auth_owner = AuthService::new(
        auth_store,
        shared_kc.clone(),
        AuthConfig {
            switch_confirm: false,
            ..AuthConfig::default()
        },
    );
    let mut auth_daemon = AuthDaemon::connect(&socket, Duration::from_secs(3), auth_owner)?;
    let auth_stop = Arc::new(AtomicBool::new(false));
    let auth_stop_bg = Arc::clone(&auth_stop);
    let auth_thread = thread::spawn(move || auth_daemon.run_until(&auth_stop_bg));

    let mut ptyd_cfg = PtydConfig::in_dir(&ptyd_dir);
    ptyd_cfg.keychain = Arc::new(shared_kc.clone());
    ptyd_cfg.handoff_grace_ms = 25;
    let ptyd_svc = PtydService::open(ptyd_cfg)?;
    let mut ptyd_daemon = PtydDaemon::start(socket.clone(), ptyd_svc)?;
    wait_until(Duration::from_secs(3), || ptyd_daemon.is_connected())?;

    let anth_work = synthetic_anth_cred("AnthWork");
    let anth_backup = synthetic_anth_cred("AnthBack");
    let openai_work = synthetic_openai_cred("OpenAiWork");
    let all_creds = [anth_work.as_str(), anth_backup.as_str(), openai_work.as_str()];

    let run = (|| -> TestResult {
        let mut rpc = RpcClient::connect(&socket, Duration::from_secs(5))?;

        // 1. Login decoupled ModelApi + CloudAuth profiles into owo-authd.
        let login = |rpc: &mut RpcClient<std::os::unix::net::UnixStream>, payload: Value| -> TestResult {
            let Value::Object(map) = payload else {
                return Err("expected object".into());
            };
            let _ = rpc.dispatch_dynamic("auth", "login", map, None)?;
            Ok(())
        };
        login(
            &mut rpc,
            json!({
                "host_id": "local",
                "provider": "anthropic",
                "profile": "work",
                "credential": anth_work,
            }),
        )?;
        login(
            &mut rpc,
            json!({
                "host_id": "local",
                "provider": "anthropic",
                "profile": "backup",
                "set_active": false,
                "credential": anth_backup,
            }),
        )?;
        login(
            &mut rpc,
            json!({
                "host_id": "local",
                "provider": "openai",
                "profile": "work",
                "credential": openai_work,
            }),
        )?;
        login(
            &mut rpc,
            json!({
                "host_id": "local",
                "provider": "bedrock",
                "profile": "prod",
                "metadata": {
                    "aws_profile": "bedrock-prod",
                    "aws_region": "us-west-2"
                }
            }),
        )?;

        // 2. Spawn `/usr/bin/env` PTY with multi-provider auth_bindings (ModelApi + CloudAuth).
        let create_args = json!({
            "session_id": "pi-env-1",
            "title": "Pi Env",
            "program": "/usr/bin/env",
            "args": [],
            "agent_kind": "pi",
            "auth_bindings": [
                { "provider": "anthropic", "profile": "work" },
                { "provider": "openai" },
                "bedrock"
            ]
        });
        let Value::Object(create_map) = create_args else {
            return Err("create_args must be object".into());
        };
        let created = rpc.dispatch_dynamic("ptyd", "session_create", create_map, None)?;
        assert_eq!(
            created.get("agent_profile").and_then(Value::as_str),
            Some("pi")
        );
        assert_eq!(
            created
                .get("session")
                .and_then(|s| s.get("agent_kind"))
                .and_then(Value::as_str),
            Some("pi")
        );
        let created_json = serde_json::to_string(&created)?;
        for cred in &all_creds {
            assert!(
                !created_json.contains(cred),
                "session_create response must never include raw credential bytes"
            );
        }

        let anthropic_marker = format!("ANTHROPIC_API_KEY={anth_work}");
        let openai_marker = format!("OPENAI_API_KEY={openai_work}");
        let scrollback = read_scrollback_until_all(
            &mut rpc,
            "pi-env-1",
            &[
                anthropic_marker.as_str(),
                openai_marker.as_str(),
                "AWS_PROFILE=bedrock-prod",
                "AWS_REGION=us-west-2",
            ],
            Duration::from_secs(4),
        )?;
        assert!(
            scrollback.contains(&format!("ANTHROPIC_API_KEY={anth_work}")),
            "expected injected anthropic credential in child PTY env"
        );
        assert!(
            scrollback.contains(&format!("OPENAI_API_KEY={openai_work}")),
            "expected injected openai credential in child PTY env"
        );
        assert!(
            scrollback.contains("AWS_PROFILE=bedrock-prod"),
            "expected injected bedrock AWS_PROFILE in child PTY env"
        );
        assert!(
            scrollback.contains("AWS_REGION=us-west-2"),
            "expected injected bedrock AWS_REGION in child PTY env"
        );
        // Close `/usr/bin/env` session before handoff/shutdown so its printed stdout is never checkpointed.
        let mut close_env1 = Map::new();
        close_env1.insert("session_id".into(), Value::String("pi-env-1".to_owned()));
        let _ = rpc.dispatch_dynamic("ptyd", "session_close", close_env1, None)?;

        // 3. Test CustomSessionPreset with `auth_providers` launching via `preset_id`.
        let preset_env_file = dir.path().join("preset-env.txt");
        let preset_ready_file = dir.path().join("preset-ready.txt");
        let preset_script = format!(
            "/usr/bin/env > '{}'; echo OK > '{}'",
            preset_env_file.display(),
            preset_ready_file.display()
        );
        let Value::Object(upsert_map) = json!({
            "op": "upsert",
            "preset": {
                "id": "pi-work",
                "name": "Pi Work",
                "agent_kind": "pi",
                "command": "/bin/sh",
                "args": ["-c", preset_script],
                "auth_providers": ["anthropic", "openai"]
            }
        }) else {
            return Err("upsert map".into());
        };
        let _ = rpc.dispatch_dynamic("ptyd", "preset", upsert_map, None)?;
        let Value::Object(preset_create_map) = json!({
            "session_id": "pi-preset-1",
            "title": "Pi Work",
            "preset_id": "pi-work"
        }) else {
            return Err("preset create map".into());
        };
        let _ = rpc.dispatch_dynamic("ptyd", "session_create", preset_create_map, None)?;
        wait_until(Duration::from_secs(4), || preset_ready_file.exists())?;
        let preset_env = fs::read_to_string(&preset_env_file)?;
        assert!(
            preset_env.contains(&format!("ANTHROPIC_API_KEY={anth_work}")),
            "preset launch must inject bound anthropic credential"
        );
        assert!(
            preset_env.contains(&format!("OPENAI_API_KEY={openai_work}")),
            "preset launch must inject bound openai credential"
        );

        // 4. Execute `ptyd.auth_handoff` switching anthropic -> backup on multi-provider session.
        let handoff_env_file = dir.path().join("handoff-env.txt");
        let handoff_script = format!(
            "/usr/bin/env > '{}'; sleep 5",
            handoff_env_file.display()
        );
        let Value::Object(handoff_create_map) = json!({
            "session_id": "pi-handoff-1",
            "title": "Pi Handoff",
            "program": "/bin/sh",
            "args": ["-c", handoff_script],
            "agent_kind": "pi",
            "auth_bindings": [
                { "provider": "anthropic", "profile": "work" },
                { "provider": "openai" }
            ]
        }) else {
            return Err("handoff create map".into());
        };
        let _ = rpc.dispatch_dynamic("ptyd", "session_create", handoff_create_map, None)?;
        wait_until(Duration::from_secs(4), || {
            fs::read_to_string(&handoff_env_file)
                .is_ok_and(|s| s.contains(&format!("ANTHROPIC_API_KEY={anth_work}")))
        })?;
        let _ = fs::remove_file(&handoff_env_file);

        let Value::Object(handoff_map) = json!({
            "provider": "anthropic",
            "target_profile": "backup",
            "tier": "tier2_handoff"
        }) else {
            return Err("handoff map".into());
        };
        let handoff_res = rpc.dispatch_dynamic("ptyd", "auth_handoff", handoff_map, None)?;
        let restarted = handoff_res
            .get("restarted_sessions")
            .and_then(Value::as_array)
            .ok_or("missing restarted_sessions")?;
        assert!(
            restarted.iter().any(|v| v.as_str() == Some("pi-handoff-1")),
            "pi-handoff-1 bound to anthropic must restart on auth_handoff"
        );
        wait_until(Duration::from_secs(4), || {
            fs::read_to_string(&handoff_env_file)
                .is_ok_and(|s| s.contains(&format!("ANTHROPIC_API_KEY={anth_backup}")))
        })?;
        let handoff_env = fs::read_to_string(&handoff_env_file)?;
        assert!(
            handoff_env.contains(&format!("OPENAI_API_KEY={openai_work}")),
            "sibling openai binding must stay injected after anthropic auth_handoff"
        );
        // Verify persisted `auth_bindings` updated anthropic -> backup while leaving openai untouched.
        let sessions_after = rpc.dispatch_dynamic("ptyd", "session_list", Map::new(), None)?;
        let handoff_session = sessions_after
            .get("sessions")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find(|s| {
                    s.pointer("/session/session_id").and_then(Value::as_str) == Some("pi-handoff-1")
                })
            })
            .ok_or("missing pi-handoff-1 in session_list")?;
        let updated_bindings = handoff_session
            .pointer("/session/auth_bindings")
            .and_then(Value::as_array)
            .ok_or("missing auth_bindings on pi-handoff-1")?;
        assert!(
            updated_bindings.iter().any(|b| {
                b.get("provider").and_then(Value::as_str) == Some("anthropic")
                    && b.get("profile").and_then(Value::as_str) == Some("backup")
            }),
            "auth_handoff must persist updated anthropic:backup binding"
        );
        assert!(
            updated_bindings.iter().any(|b| {
                b.get("provider").and_then(Value::as_str) == Some("openai")
                    && b.get("profile").is_none()
            }),
            "auth_handoff must not alter sibling openai binding"
        );

        // 4b. Verify live `owo auth key` & `owo auth exec` against real `owod` + `owo-authd`.
        let mut live_key_out = Vec::new();
        owo_cli::execute_auth_key_cmd(
            &mut rpc,
            &shared_kc,
            &["anthropic".into(), "--profile".into(), "backup".into()],
            &mut live_key_out,
        )?;
        assert!(
            live_key_out == anth_backup.as_bytes(),
            "live owod+authd owo auth key output mismatch"
        );
        let cli_exec_out = dir.path().join("live-cli-exec.txt");
        let live_exec_code = owo_cli::execute_auth_exec_cmd(
            &mut rpc,
            &shared_kc,
            &[
                "--providers".into(),
                "anthropic:backup,openai,bedrock".into(),
                "--".into(),
                "/bin/sh".into(),
                "-c".into(),
                format!("/usr/bin/env > '{}'", cli_exec_out.display()),
            ],
        )?;
        assert_eq!(live_exec_code, 0);
        let live_exec_env = fs::read_to_string(&cli_exec_out)?;
        assert!(
            live_exec_env.contains(&format!("ANTHROPIC_API_KEY={anth_backup}"))
                && live_exec_env.contains(&format!("OPENAI_API_KEY={openai_work}"))
                && live_exec_env.contains("AWS_PROFILE=bedrock-prod"),
            "live owod+authd owo auth exec must inject all Keychain + CloudAuth vars"
        );

        // 5. Audit StateTable (`ptyd` + `auth`) and `owo-log.db` RPC queries for ZERO raw secrets.
        for svc_id in ["ptyd", "auth"] {
            let mut st_params = Map::new();
            st_params.insert("service_id".into(), Value::String(svc_id.to_owned()));
            let state_res = rpc.call_raw("state.get", st_params)?;
            let state_str = serde_json::to_string(&state_res)?;
            for cred in &all_creds {
                assert!(
                    !state_str.contains(cred),
                    "StateTable for '{svc_id}' must never contain raw credentials"
                );
            }
        }

        let mut log_params = Map::new();
        log_params.insert("limit".into(), Value::from(1_000_u64));
        let log_res = rpc.log_query(log_params)?;
        let log_str = serde_json::to_string(&log_res)?;
        for cred in &all_creds {
            assert!(
                !log_str.contains(cred),
                "owo-log.db query results must never contain raw credentials"
            );
        }

        // 6. Close `pi-handoff-1` while keeping `pi-preset-1` (clean file-redirected auth_bindings row)
        //    PERSISTED in `ptyd.db` during the on-disk raw-byte audit!
        let mut close_args = Map::new();
        close_args.insert("session_id".into(), Value::String("pi-handoff-1".to_owned()));
        let _ = rpc.dispatch_dynamic("ptyd", "session_close", close_args, None)?;

        Ok(())
    })();

    ptyd_daemon.stop();
    auth_stop.store(true, Ordering::Release);
    let _ = auth_thread.join();
    run?;

    // Audit on-disk SQLite files (ptyd.db, owo-log.db, authd.db + WAL files) for ZERO credential bytes.
    let db_files = [
        ptyd_dir.join("ptyd.db"),
        ptyd_dir.join("ptyd.db-wal"),
        hub_dir.join("db").join("owo-log.db"),
        hub_dir.join("db").join("owo-log.db-wal"),
        dir.path().join("authd.db"),
        dir.path().join("authd.db-wal"),
    ];
    for path in &db_files {
        assert_file_free_of_markers(path, &all_creds)?;
    }

    Ok(())
}

struct StaticRefResolver {
    refs: Mutex<BTreeMap<(String, String), ResolvedAuthRef>>,
}

impl StaticRefResolver {
    fn new(entries: Vec<ResolvedAuthRef>) -> Self {
        let mut map = BTreeMap::new();
        for item in entries {
            map.insert((item.host_id.clone(), item.provider.clone()), item);
        }
        Self {
            refs: Mutex::new(map),
        }
    }
}

impl AuthRefResolver for StaticRefResolver {
    fn resolve_ref(
        &self,
        host_id: &str,
        provider: &str,
        _profile: Option<&str>,
    ) -> Result<ResolvedAuthRef, MultiBoxError> {
        let guard = self
            .refs
            .lock()
            .map_err(|_| MultiBoxError::AuthHandoffFailed("lock poisoned".into()))?;
        guard
            .get(&(host_id.to_owned(), provider.to_owned()))
            .cloned()
            .ok_or_else(|| MultiBoxError::NotFound(format!("missing ref for {host_id}/{provider}")))
    }
}

struct OkSshRunner;

impl CommandRunner for OkSshRunner {
    fn run(&self, _program: &str, _args: &[String]) -> Result<CommandOutput, MultiBoxError> {
        Ok(CommandOutput {
            status_code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}

#[test]
fn reconnect_box_and_spawn_configs_inject_ephemerally_and_fail_closed_on_bad_refs() -> TestResult {
    let dir = ScratchDir::new("reconnect-adv")?;
    let kc = SharedMemoryKeychain::new();
    let kref = KeychainRef::for_profile("dev-box", "anthropic", "work")?;
    let cred_val = synthetic_anth_cred("RemoteBox");
    kc.store_credential(&kref, &CredentialBlob::from_utf8(cred_val.clone())?)?;

    let mut non_secret = BTreeMap::new();
    non_secret.insert("OWO_TEST_TAG".to_owned(), "remote-ok".to_owned());
    let resolver = Arc::new(StaticRefResolver::new(vec![ResolvedAuthRef {
        host_id: "dev-box".to_owned(),
        provider: "anthropic".to_owned(),
        profile: "work".to_owned(),
        provider_kind: "model_api".to_owned(),
        env_var: "ANTHROPIC_API_KEY".to_owned(),
        keychain_ref: Some(kref.to_uri()),
        non_secret_env: non_secret,
    }]));

    let mut cfg = PtydConfig::in_dir(dir.path());
    cfg.keychain = Arc::new(kc.clone());
    cfg.auth_ref_resolver = resolver;
    cfg.command_runner = Arc::new(OkSshRunner);

    let mut svc = PtydService::open(cfg)?;

    // 1. Spawn remote-tagged session that writes its env to a scratch file and exits so reconnect_box respawns it.
    let remote_env_file = dir.path().join("remote-env.txt");
    let remote_script = format!("/usr/bin/env > '{}'; echo PASS_OK", remote_env_file.display());
    let _ = svc.create_session(CreateSessionParams {
        session_id: Some("remote-env-1".into()),
        title: "Remote Env".into(),
        folder_id: None,
        host_id: Some("dev-box".into()),
        transport: Some(TransportKind::Ssh),
        ssh_target: Some("dev@dev-box".into()),
        program: "/bin/sh".into(),
        args: vec!["-c".into(), remote_script],
        cwd: None,
        env: vec![("NON_SECRET_CALLER".into(), "1".into())],
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: Some("pi".into()),
        auth_bindings: vec![AuthBinding {
            provider: "anthropic".into(),
            profile: Some("work".into()),
        }],
        spawn_pty: true,
            ..Default::default()
        })?;

    // Verify `spawn_configs` holds ZERO credential bytes and ZERO injected secret env keys.
    let cached = svc
        .cached_spawn_env("remote-env-1")
        .ok_or("missing cached spawn_configs entry")?;
    assert!(
        cached.iter().all(|(k, v)| k != "ANTHROPIC_API_KEY" && !v.contains(&cred_val)),
        "spawn_configs must never store secret env vars"
    );

    // Wait for first short-lived PTY to exit naturally, verify first env injection, then rotate Keychain value and call reconnect_box.
    wait_until(Duration::from_secs(3), || {
        svc.session_view("remote-env-1").is_ok_and(|v| !v.live)
    })?;
    let first_env = fs::read_to_string(&remote_env_file)?;
    assert!(
        first_env.contains(&format!("ANTHROPIC_API_KEY={cred_val}")),
        "first remote spawn must receive initial Keychain credential"
    );
    let _ = fs::remove_file(&remote_env_file);

    let rotated_val = synthetic_anth_cred("Rotated");
    kc.store_credential(&kref, &CredentialBlob::from_utf8(rotated_val.clone())?)?;

    let snap = svc.reconnect_box("dev-box")?;
    assert_eq!(snap.host_id, "dev-box");
    wait_until(Duration::from_secs(3), || {
        fs::read_to_string(&remote_env_file).is_ok_and(|s| {
            s.contains(&format!("ANTHROPIC_API_KEY={rotated_val}"))
                && s.contains("OWO_TEST_TAG=remote-ok")
        })
    })?;

    // Still ZERO secrets in spawn_configs after reconnect_box!
    let cached_after = svc
        .cached_spawn_env("remote-env-1")
        .ok_or("missing cached spawn_configs entry after reconnect")?;
    assert!(
        cached_after
            .iter()
            .all(|(k, v)| k != "ANTHROPIC_API_KEY" && !v.contains(&rotated_val)),
        "spawn_configs must remain secret-free after reconnect_box"
    );

    // 2. Fail-closed checks: raw credential in auth_bindings, duplicate providers, missing Keychain item.
    let raw_in_binding = svc.create_session(CreateSessionParams {
        session_id: Some("bad-raw".into()),
        title: "Bad".into(),
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/sh".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: vec![AuthBinding {
            provider: "anthropic".into(),
            profile: Some(cred_val.clone()),
        }],
        spawn_pty: false,
            ..Default::default()
        });
    assert!(raw_in_binding.is_err());

    let dup_binding = svc.create_session(CreateSessionParams {
        session_id: Some("bad-dup".into()),
        title: "Bad Dup".into(),
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/sh".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: vec![
            AuthBinding {
                provider: "anthropic".into(),
                profile: None,
            },
            AuthBinding {
                provider: "anthropic".into(),
                profile: None,
            },
        ],
        spawn_pty: false,
            ..Default::default()
        });
    assert!(dup_binding.is_err());

    // Spoofed dangerous env var (`DYLD_INSERT_LIBRARIES`) must fail closed without creating DB row.
    let evil_resolver = Arc::new(StaticRefResolver::new(vec![ResolvedAuthRef {
        host_id: "local".to_owned(),
        provider: "anthropic".to_owned(),
        profile: "work".to_owned(),
        provider_kind: "model_api".to_owned(),
        env_var: "DYLD_INSERT_LIBRARIES".to_owned(),
        keychain_ref: Some(KeychainRef::for_profile("local", "anthropic", "work")?.to_uri()),
        non_secret_env: BTreeMap::new(),
    }]));
    svc.set_auth_ref_resolver(evil_resolver);
    let evil_res = svc.create_session(CreateSessionParams {
        session_id: Some("bad-dyld".into()),
        title: "Bad DYLD".into(),
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/sh".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: None,
        auth_bindings: vec![AuthBinding {
            provider: "anthropic".into(),
            profile: Some("work".into()),
        }],
        spawn_pty: true,
            ..Default::default()
        });
    assert!(evil_res.is_err());
    assert!(
        svc.store().get_session("bad-dyld")?.is_none(),
        "failed auth resolution must leave zero orphaned session rows"
    );

    // 3. Cross-target substitution spoof (self-consistent openai/work returned for anthropic/work)
    //    and runtime-injection env var (`NODE_OPTIONS`, `HTTPS_PROXY`) must fail closed.
    let sub_ref = KeychainRef::for_profile("local", "openai", "work")?;
    kc.store_credential(&sub_ref, &CredentialBlob::from_utf8(cred_val.clone())?)?;
    svc.set_auth_ref_resolver(Arc::new(StaticRefResolver::new(vec![ResolvedAuthRef {
        host_id: "local".to_owned(),
        provider: "openai".to_owned(),
        profile: "work".to_owned(),
        provider_kind: "model_api".to_owned(),
        env_var: "OPENAI_API_KEY".to_owned(),
        keychain_ref: Some(sub_ref.to_uri()),
        non_secret_env: BTreeMap::new(),
    }])));
    assert!(svc
        .create_session(CreateSessionParams {
            session_id: Some("bad-sub".into()),
            title: "Bad Sub".into(),
            folder_id: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: vec![AuthBinding {
                provider: "anthropic".into(),
                profile: Some("work".into()),
            }],
            spawn_pty: true,
            ..Default::default()
        })
        .is_err());

    let mut bad_meta = BTreeMap::new();
    bad_meta.insert("NODE_OPTIONS".to_owned(), "--require=/tmp/pwn.js".to_owned());
    svc.set_auth_ref_resolver(Arc::new(StaticRefResolver::new(vec![ResolvedAuthRef {
        host_id: "local".to_owned(),
        provider: "bedrock".to_owned(),
        profile: "org:prod".to_owned(),
        provider_kind: "cloud_auth".to_owned(),
        env_var: String::new(),
        keychain_ref: None,
        non_secret_env: bad_meta,
    }])));
    assert!(svc
        .create_session(CreateSessionParams {
            session_id: Some("bad-node-opts".into()),
            title: "Bad Node".into(),
            folder_id: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: vec![AuthBinding {
                provider: "bedrock".into(),
                profile: Some("org:prod".into()),
            }],
            spawn_pty: true,
            ..Default::default()
        })
        .is_err());

    // 4. Valid `:` profile slug (`org:prod`) + missing Keychain item fail-closed + decoupled
    //    preset non-interference on legacy `auth_handoff("claude", ...)`.
    let colon_ref = KeychainRef::for_profile("local", "anthropic", "org:prod")?;
    svc.set_auth_ref_resolver(Arc::new(StaticRefResolver::new(vec![
        ResolvedAuthRef {
            host_id: "local".to_owned(),
            provider: "anthropic".to_owned(),
            profile: "org:prod".to_owned(),
            provider_kind: "model_api".to_owned(),
            env_var: "ANTHROPIC_API_KEY".to_owned(),
            keychain_ref: Some(colon_ref.to_uri()),
            non_secret_env: BTreeMap::new(),
        },
        ResolvedAuthRef {
            host_id: "local".to_owned(),
            provider: "bedrock".to_owned(),
            profile: "org:prod".to_owned(),
            provider_kind: "cloud_auth".to_owned(),
            env_var: String::new(),
            keychain_ref: None,
            non_secret_env: BTreeMap::from([("AWS_REGION".to_owned(), "us-east-1".to_owned())]),
        },
    ])));
    // Missing Keychain entry for `anthropic/org:prod` fails closed with zero orphaned DB row.
    assert!(svc
        .create_session(CreateSessionParams {
            session_id: Some("missing-kc".into()),
            title: "Missing KC".into(),
            folder_id: None,
            host_id: None,
            transport: None,
            ssh_target: None,
            program: "/bin/sh".into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: vec![AuthBinding {
                provider: "anthropic".into(),
                profile: Some("org:prod".into()),
            }],
            spawn_pty: true,
            ..Default::default()
        })
        .is_err());
    assert!(svc.store().get_session("missing-kc")?.is_none());

    // Populate `org:prod` in Keychain and confirm `:` slug spawns cleanly.
    kc.store_credential(&colon_ref, &CredentialBlob::from_utf8(cred_val.clone())?)?;
    let colon_view = svc.create_session(CreateSessionParams {
        session_id: Some("colon-ok".into()),
        title: "Colon Profile".into(),
        folder_id: None,
        host_id: None,
        transport: None,
        ssh_target: None,
        program: "/bin/cat".into(),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
        cols: 80,
        rows: 24,
        provider: None,
        auth_profile: None,
        agent_kind: Some("claude".into()),
        auth_bindings: vec![AuthBinding {
            provider: "bedrock".into(),
            profile: Some("org:prod".into()),
        }],
        spawn_pty: true,
            ..Default::default()
        })?;
    assert_eq!(colon_view.agent_profile, "claude");
    // Legacy `auth_handoff("claude", ...)` MUST NOT touch a session decoupled to `bedrock`.
    let no_hit = svc.execute_auth_handoff("claude", "personal", None)?;
    assert!(
        !no_hit.affected_sessions.contains(&"colon-ok".to_owned()),
        "decoupled bedrock session must not be matched by legacy claude auth_handoff"
    );
    let _ = svc.close_session("colon-ok")?;

    // Audit ptyd.db raw bytes for zero credentials.
    let _ = svc.close_session("remote-env-1")?;
    drop(svc);
    assert_file_free_of_markers(&dir.path().join("ptyd.db"), &[&cred_val, &rotated_val])?;
    assert_file_free_of_markers(&dir.path().join("ptyd.db-wal"), &[&cred_val, &rotated_val])?;
    Ok(())
}
