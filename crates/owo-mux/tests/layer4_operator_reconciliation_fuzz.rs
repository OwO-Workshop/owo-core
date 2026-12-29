//! Layer 4 Operator-Role Multi-Daemon Post-Commit Dropped-Reply Reconciliation Fuzzer
//! (`OwO-Workshop/owo-core#628`, `CHARTER.md` Pillar 4, Almanac Ch 1 & Ch 3):
//!
//! Runs an isolated in-process `owod` `HubServer` (`SimClock`) behind a real `AF_UNIX`
//! `DropReplyProxy` alongside live `owo-ptyd`, `owo-authd`, and `owo-hw-broker` daemons.
//! Exercises randomized operator sequences that inject REAL post-commit `ResOk` reply drops
//! across all four Core owners:
//! 1. `owod` (`config.set`)
//! 2. `owo-ptyd` (`session_create`)
//! 3. `owo-authd` (`switch`)
//! 4. `owo-hw-broker` (`lease_acquire`)
//!
//! Verifies via independent owner-side effect-counting oracles (never trusting only caller return
//! codes or final visible snapshots) that:
//! - Retrying with the original `idempotency_key` reconciles cleanly with `effects == 1`
//! - Reusing an `idempotency_key` with altered arguments fails closed (`ErrorCode::Conflict`, 0 effects)
//! - Denied / unadvertised calls fail closed with 0 owner mutations
//! - Fault-injected broken-operator self-tests (omitting/rotating `idempotency_key` on retry after
//!   a real post-commit dropped reply on EACH of the 4 owners — even when final visible state is
//!   identical!) are CAUGHT by the independent effect-counting oracle and shrunk by `ddmin` to the
//!   exact 1-op minimal reproducer.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use owo_authd::{
    AuthConfig, AuthDaemon, AuthError, AuthService, AuthStore, LoginRequest, MemoryKeychainBackend,
    ProviderId, SwitchCommandOutput, SwitchExecutor,
};
use owo_ctl::fuzz::{
    run_stateful_fuzzer, shrink_failing_sequence, DropReplyProxy, DropRule, EffectCounter,
    FuzzBudget, FuzzTempDir, SplitMix64,
};
use owo_ctl::{
    ClientIdentity, Clock, ConfigSetEntry, CtlClient, CtlError, ErrorCode, HelloParams,
    PeerAuthPolicy, PeerRole, ServiceCallParams, SimClock, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION,
    PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owo_hw_broker::{
    run_owod_service_loop_with_stop, HwBroker, HwBrokerConfig, DEFAULT_PSRAM_BUDGET_BYTES,
    USB_SETTLE_DELAY_MS,
};
use owo_ptyd::{PtydConfig, PtydDaemon, PtydService, PtydStore, PTYD_DB_FILENAME};
use owod::db_migrations::open_readonly_connection;
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const RPC_TIMEOUT: Duration = Duration::from_secs(4);
const BIOMES: [&str; 4] = ["minimal", "ancient-temple", "deep-ocean", "space"];
const GH_PROFILES: [&str; 3] = ["work", "personal", "staging"];

struct CountingSwitchExecutor {
    calls: Arc<AtomicUsize>,
}

impl SwitchExecutor for CountingSwitchExecutor {
    fn run(&self, _program: &str, _args: &[String]) -> Result<SwitchCommandOutput, AuthError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(SwitchCommandOutput {
            status_code: 0,
            stdout: "switched\n".to_owned(),
            stderr: String::new(),
        })
    }
}

fn permissive_policy() -> PeerAuthPolicy {
    PeerAuthPolicy {
        verify_code_signing: false,
        ..PeerAuthPolicy::default()
    }
}

fn connect_client(sock: &Path, instance: &str) -> Result<CtlClient<UnixStream>, String> {
    let mut client = CtlClient::connect_with_policy(sock, RPC_TIMEOUT, &permissive_policy())
        .map_err(|e| format!("connect {instance}: {e}"))?;
    let hello = HelloParams {
        protocol: PROTOCOL_NAME.to_owned(),
        protocol_version: PROTOCOL_VERSION,
        min_protocol_version: MIN_PROTOCOL_VERSION,
        spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
        max_frame_bytes: MAX_FRAME_BYTES as u32,
        role: PeerRole::Client,
        client: ClientIdentity {
            service_id: None,
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            instance_id: instance.to_owned(),
        },
        capabilities: vec!["commands".into(), "config.get".into(), "config.set".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    };
    let _ = client
        .handshake(&hello)
        .map_err(|e| format!("handshake {instance}: {e}"))?;
    Ok(client)
}

fn wait_for_services(client: &mut CtlClient<UnixStream>, expected: &[&str]) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(res) = client.call("service.discover", Map::new()) {
            let online: Vec<&str> = res
                .get("products")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|p| p.get("online").and_then(Value::as_bool) == Some(true))
                .filter_map(|p| p.get("service_id").and_then(Value::as_str))
                .collect();
            if expected.iter().all(|svc| online.contains(svc)) {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(15));
    }
    Err(format!("timed out waiting for Core services {expected:?}"))
}

fn to_map(val: Value) -> Result<Map<String, Value>, String> {
    match val {
        Value::Object(m) => Ok(m),
        _ => Err("expected JSON object".into()),
    }
}

fn config_set_map(
    entries: Vec<ConfigSetEntry>,
    expected_rev: Option<u64>,
    idempotency_key: Option<&str>,
) -> Map<String, Value> {
    let mut map = Map::new();
    let arr: Vec<Value> = entries
        .into_iter()
        .map(|e| json!({ "key": e.key, "value": e.value }))
        .collect();
    map.insert("entries".into(), Value::Array(arr));
    if let Some(rev) = expected_rev {
        map.insert("expected_rev".into(), Value::from(rev));
    }
    if let Some(key) = idempotency_key {
        map.insert("idempotency_key".into(), Value::String(key.to_owned()));
    }
    map
}

fn service_call_map(
    service_id: &str,
    action: &str,
    arguments: Map<String, Value>,
    idempotency_key: Option<&str>,
) -> Result<Map<String, Value>, String> {
    let params = ServiceCallParams {
        service_id: service_id.to_owned(),
        action: action.to_owned(),
        arguments,
        timeout_ms: None,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: idempotency_key.map(str::to_owned),
        target_host: None,
        approval_token: None,
    };
    to_map(serde_json::to_value(&params).map_err(|e| format!("encode service.call: {e}"))?)
}

/// Independent owner oracle for `owod` reading `owo.db` `config_history` directly read-only
/// (never trusts `owod` RPCs or `LIMIT 500`, uses 5s busy timeout against concurrent hub writes).
fn read_owod_history_count(owo_db: &Path) -> Result<u64, String> {
    let conn = open_readonly_connection(owo_db, 5_000)
        .map_err(|e| format!("open owo.db ro: {e}"))?;
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM config_history", [], |r| r.get(0))
        .map_err(|e| format!("count config_history: {e}"))?;
    u64::try_from(count).map_err(|_| format!("negative config_history count {count}"))
}

/// Independent owner oracle for `owo-ptyd` reading `ptyd.db` read-only directly from SQLite.
fn read_ptyd_db_session_count(ptyd_db: &Path) -> Result<u64, String> {
    let (store, _) =
        PtydStore::open_readonly(ptyd_db).map_err(|e| format!("open ptyd.db ro: {e}"))?;
    let sessions = store
        .list_sessions()
        .map_err(|e| format!("list_sessions ro: {e}"))?;
    Ok(sessions.len() as u64)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum OperatorOp {
    /// Post-commit dropped reply on `owod` `config.set` + operator retry with `idempotency_key`.
    DroppedConfigSet {
        biome_idx: u8,
        interleave_toggle: bool,
        use_expected_rev: bool,
    },
    /// Post-commit dropped reply on `owo-ptyd` `session_create` + operator retry with `idempotency_key`.
    DroppedPtydSessionCreate { title_idx: u8 },
    /// Post-commit dropped reply on `owo-authd` `switch` + operator retry with `idempotency_key`.
    DroppedAuthSwitch { profile_idx: u8 },
    /// Post-commit dropped reply on `owo-hw-broker` `lease_acquire` + operator retry with `idempotency_key`.
    DroppedHwLeaseAcquire { tier: u8, ttl_ms: u64 },
    /// Reuse a recently committed `idempotency_key` with altered args across one of the 4 owners.
    ConflictingKeyRetry { owner_idx: u8 },
    /// Denied / unadvertised call across one of the 4 owners (MUST fail closed with 0 effects!).
    DeniedCall { owner_idx: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OperatorFaultMode {
    None,
    /// Broken operator drops `idempotency_key` on `owod` `config.set` retry after intervening toggle.
    BrokenConfigSetRetry,
    /// Broken operator rotates `idempotency_key` on `owo-ptyd` `session_create` retry.
    BrokenPtydCreateRetry,
    /// Broken operator rotates `idempotency_key` on `owo-authd` `switch` retry (identical active profile!).
    BrokenAuthSwitchRetry,
    /// Broken operator rotates `idempotency_key` on `owo-hw-broker` `lease_acquire` retry (identical active tier!).
    BrokenHwLeaseRetry,
}

fn generate_operator_sequence(rng: &mut SplitMix64, len: usize) -> Vec<OperatorOp> {
    let mut ops = Vec::with_capacity(len);
    for _ in 0..len {
        let op = match rng.next_usize(6) {
            0 => OperatorOp::DroppedConfigSet {
                biome_idx: (rng.next_u64() % 4) as u8,
                interleave_toggle: rng.next_bool(),
                use_expected_rev: rng.next_bool(),
            },
            1 => OperatorOp::DroppedPtydSessionCreate {
                title_idx: (rng.next_u64() % 4) as u8,
            },
            2 => OperatorOp::DroppedAuthSwitch {
                profile_idx: (rng.next_u64() % 3) as u8,
            },
            3 => OperatorOp::DroppedHwLeaseAcquire {
                tier: (rng.next_u64() % 3) as u8, // tiers 0..=2 (same owner can renew cleanly)
                ttl_ms: [10_000, 20_000, 30_000][rng.next_usize(3)],
            },
            4 => OperatorOp::ConflictingKeyRetry {
                owner_idx: (rng.next_u64() % 4) as u8,
            },
            _ => OperatorOp::DeniedCall {
                owner_idx: (rng.next_u64() % 4) as u8,
            },
        };
        ops.push(op);
    }
    ops
}

fn bucket_operator_op(op: &OperatorOp) -> usize {
    match op {
        OperatorOp::DroppedConfigSet { .. } => 0,
        OperatorOp::DroppedPtydSessionCreate { .. } => 1,
        OperatorOp::DroppedAuthSwitch { .. } => 2,
        OperatorOp::DroppedHwLeaseAcquire { .. } => 3,
        OperatorOp::ConflictingKeyRetry { .. } => 4,
        OperatorOp::DeniedCall { .. } => 5,
    }
}

/// RAII teardown guard ensuring `stop` is set, `HubServer` stops first (waking daemons on
/// immediate socket EOF without waiting out kqueue poll timers), and all daemon threads join even
/// on early `?` returns or unwinds.
struct OperatorRuntimeGuard {
    stop: Arc<AtomicBool>,
    proxy: Option<DropReplyProxy>,
    ptyd_daemon: Option<PtydDaemon>,
    server: Option<HubServer>,
    threads: Vec<thread::JoinHandle<()>>,
    _root: FuzzTempDir,
}

impl Drop for OperatorRuntimeGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.proxy.take());
        drop(self.ptyd_daemon.take());
        if let Some(mut srv) = self.server.take() {
            srv.stop();
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Runs one isolated multi-daemon operator-role sequence against live `owod`, `owo-ptyd`,
/// `owo-authd`, and `owo-hw-broker` behind a real `AF_UNIX` `DropReplyProxy`.
fn run_operator_sequence(ops: &[OperatorOp], fault_mode: OperatorFaultMode) -> Result<(), String> {
    let root_guard = FuzzTempDir::new("op")?;
    let root = root_guard.path().to_path_buf();
    let hub_dir = root.join("hub");
    let ptyd_dir = root.join("ptyd");
    let hw_home = root.join("hw");
    for d in [&hub_dir, &ptyd_dir, &hw_home] {
        fs::create_dir_all(d).map_err(|e| format!("mkdir {}: {e}", d.display()))?;
        fs::set_permissions(d, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod {}: {e}", d.display()))?;
    }

    let hub_sock = hub_dir.join("owod.sock");
    let proxy_sock = hub_dir.join("proxy.sock");
    let owo_db = hub_dir.join("owo.db");
    let ptyd_db = ptyd_dir.join(PTYD_DB_FILENAME);
    let auth_db = root.join("authd.db");

    let clock = Arc::new(SimClock::new(10_000));
    let clock_dyn: Arc<dyn Clock + Send + Sync> = Arc::clone(&clock) as _;

    // 1. Start isolated `owod` HubServer with deterministic SimClock + DropReplyProxy.
    let hub = MicrokernelHub::open_with_clock(HubConfig::in_dir(&hub_dir), Arc::clone(&clock_dyn))
        .map_err(|e| format!("open hub: {e}"))?;
    let server = HubServer::bind(&hub_sock, hub).map_err(|e| format!("bind hub: {e}"))?;
    let proxy =
        DropReplyProxy::start(proxy_sock.clone(), hub_sock.clone()).map_err(|e| format!("{e}"))?;

    let stop = Arc::new(AtomicBool::new(false));

    // 2. Start live `owo-ptyd` daemon.
    let ptyd_svc =
        PtydService::open(PtydConfig::in_dir(&ptyd_dir)).map_err(|e| format!("open ptyd: {e}"))?;
    let ptyd_daemon =
        PtydDaemon::start(hub_sock.clone(), ptyd_svc).map_err(|e| format!("start ptyd: {e}"))?;

    // Construct RAII guard early so every spawned daemon thread and server tears down cleanly
    // even if a subsequent setup step fails with `?` or unwinds.
    let mut rt_guard = OperatorRuntimeGuard {
        stop: Arc::clone(&stop),
        proxy: Some(proxy),
        ptyd_daemon: Some(ptyd_daemon),
        server: Some(server),
        threads: Vec::new(),
        _root: root_guard,
    };

    // 3. Start live `owo-authd` daemon with CountingSwitchExecutor and seeded `gh` profiles.
    let (auth_store, _) = AuthStore::open(&auth_db).map_err(|e| format!("open authd: {e}"))?;
    let auth_cfg = AuthConfig::from_provider_names(["gh"], true)
        .map_err(|e| format!("auth cfg: {e}"))?;
    let mut auth_svc = AuthService::new(auth_store, MemoryKeychainBackend::new(), auth_cfg);
    auth_svc.set_startup_perm_audit(false);
    let switch_exec_calls = Arc::new(AtomicUsize::new(0));
    auth_svc.set_switch_executor(Box::new(CountingSwitchExecutor {
        calls: Arc::clone(&switch_exec_calls),
    }));
    for slug in GH_PROFILES {
        let _ = auth_svc
            .login(&LoginRequest {
                host_id: Some("local".to_owned()),
                provider: ProviderId::Gh,
                profile: slug.to_owned(),
                account_label: Some(format!("{slug}@example.invalid")),
                config_dir: None,
                expires_at_unix_ms: None,
                status: None,
                set_active: Some(false),
                metadata: Some(BTreeMap::new()),
                credential: None,
            })
            .map_err(|e| format!("seed gh profile {slug}: {e}"))?;
    }
    let mut auth_daemon = AuthDaemon::connect(&hub_sock, RPC_TIMEOUT, auth_svc)
        .map_err(|e| format!("connect authd: {e}"))?;
    let stop_auth = Arc::clone(&stop);
    rt_guard.threads.push(thread::spawn(move || {
        let _ = auth_daemon.run_until(&stop_auth);
    }));

    // 4. Start live `owo-hw-broker` daemon with virtual Pad & Terminal + shared SimClock.
    let hw_broker = HwBroker::new(
        HwBrokerConfig {
            virtual_pad: true,
            virtual_terminal: true,
            owo_home: Some(hw_home),
            socket_path: Some(hub_sock.clone()),
            psram_budget_bytes: DEFAULT_PSRAM_BUDGET_BYTES,
            live_os_proc_watch: false,
        },
        Arc::clone(&clock_dyn),
    )
    .map_err(|e| format!("new hw broker: {e}"))?;
    clock.advance_ms(USB_SETTLE_DELAY_MS + 10);
    let hw_arc = Arc::new(Mutex::new(hw_broker));
    {
        let sock = hub_sock.clone();
        let broker = Arc::clone(&hw_arc);
        let stop_hw = Arc::clone(&stop);
        rt_guard.threads.push(thread::spawn(move || {
            let _ = run_owod_service_loop_with_stop(&sock, broker, &stop_hw);
        }));
    }

    let proxy = rt_guard
        .proxy
        .as_ref()
        .ok_or_else(|| "missing proxy".to_owned())?;

    let mut direct = connect_client(&hub_sock, "direct-oracle")?;
    wait_for_services(&mut direct, &["ptyd", "auth", "hw"])?;
    let mut operator = connect_client(proxy.proxy_socket(), "operator-0")?;

    // Independent effect counters for ALL 4 Core owners.
    let mut owod_oracle = EffectCounter::new(read_owod_history_count(&owo_db)?);
    let mut ptyd_oracle = EffectCounter::new(read_ptyd_db_session_count(&ptyd_db)?);
    let mut auth_oracle = EffectCounter::new(switch_exec_calls.load(Ordering::SeqCst) as u64);
    let mut hw_oracle = EffectCounter::new(0);

    // Track state needed for deterministic conflict tests & intervening config toggles.
    let mut current_biome: Option<String> = None;
    let mut current_cfg_rev: u64 = direct
        .call("config.get", Map::new())
        .map_err(|e| format!("init config.get: {e}"))?
        .get("config_rev")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut last_cfg_key: Option<(String, String)> = None;
    let mut last_ptyd_key: Option<(String, String)> = None;
    let mut last_auth_key: Option<(String, String)> = None;
    let mut last_hw_key: Option<(String, u8, u64)> = None;
    let mut key_seq: u64 = 1;

    let read_hw_lease_count = |broker: &Arc<Mutex<HwBroker>>| -> Result<u64, String> {
        broker
            .lock()
            .map(|g| g.lease_acquire_count())
            .map_err(|_| "hw lock poisoned".to_owned())
    };

    let run_result: Result<(), String> = (|| {
        for (step_idx, op) in ops.iter().enumerate() {
            match op {
                OperatorOp::DroppedConfigSet {
                    biome_idx,
                    interleave_toggle,
                    use_expected_rev,
                } => {
                    let mut idx = usize::from(*biome_idx % 4);
                    if current_biome.as_deref() == Some(BIOMES[idx]) {
                        idx = (idx + 1) % 4;
                    }
                    let target = BIOMES[idx];
                    let prior = current_biome
                        .clone()
                        .unwrap_or_else(|| BIOMES[(idx + 1) % 4].to_owned());
                    let ik = format!("ik_op_cfg_{key_seq}");
                    key_seq += 1;
                    let expected_rev = (*use_expected_rev).then_some(current_cfg_rev);
                    let params = config_set_map(
                        vec![ConfigSetEntry {
                            key: "display.biome".into(),
                            value: json!(target),
                            extra: Map::new(),
                        }],
                        expected_rev,
                        Some(&ik),
                    );

                    let drops_before = proxy.dropped_post_commit_count();
                    proxy.arm(DropRule::NextConfigSet);
                    if operator.call("config.set", params.clone()).is_ok() {
                        return Err(format!("step {step_idx}: config.set reply was not dropped"));
                    }
                    if proxy.dropped_post_commit_count() != drops_before + 1 {
                        return Err(format!("step {step_idx}: expected post-commit drop on config.set"));
                    }
                    let dropped_ok = proxy
                        .last_dropped_ok_result()
                        .ok_or_else(|| format!("step {step_idx}: missing dropped config.set ResOk"))?;
                    owod_oracle.record_dropped_reply();
                    owod_oracle.record_committed(1);
                    current_cfg_rev += 1;
                    current_biome = Some(target.to_owned());
                    owod_oracle.verify_owner_effects(
                        &format!("step {step_idx} owod post-commit"),
                        read_owod_history_count(&owo_db)?,
                    )?;

                    if *interleave_toggle || fault_mode == OperatorFaultMode::BrokenConfigSetRetry {
                        let _ = direct
                            .call(
                                "config.set",
                                config_set_map(
                                    vec![ConfigSetEntry {
                                        key: "display.biome".into(),
                                        value: json!(prior),
                                        extra: Map::new(),
                                    }],
                                    None,
                                    None,
                                ),
                            )
                            .map_err(|e| format!("step {step_idx} interleave config: {e}"))?;
                        owod_oracle.record_committed(1);
                        current_cfg_rev += 1;
                        current_biome = Some(prior);
                    }

                    operator = connect_client(proxy.proxy_socket(), &format!("op-cfg-{step_idx}"))?;
                    let before_retry = read_owod_history_count(&owo_db)?;
                    let retry_params = if fault_mode == OperatorFaultMode::BrokenConfigSetRetry {
                        // Broken operator omits idempotency_key + expected_rev -> duplicate commit!
                        config_set_map(
                            vec![ConfigSetEntry {
                                key: "display.biome".into(),
                                value: json!(target),
                                extra: Map::new(),
                            }],
                            None,
                            None,
                        )
                    } else {
                        params
                    };
                    let retry_res = operator
                        .call("config.set", retry_params)
                        .map_err(|e| format!("step {step_idx} config.set retry failed: {e}"))?;
                    owod_oracle.record_replayed();
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} owod config.set retry"),
                        before_retry,
                        read_owod_history_count(&owo_db)?,
                    )?;
                    if retry_res.get("config_rev") != dropped_ok.get("config_rev")
                        || retry_res.get("batch_id") != dropped_ok.get("batch_id")
                    {
                        return Err(format!(
                            "step {step_idx}: config.set retry diverged from dropped committed reply"
                        ));
                    }
                    last_cfg_key = Some((ik, target.to_owned()));
                }
                OperatorOp::DroppedPtydSessionCreate { title_idx } => {
                    let title = ["op-alpha", "op-beta", "op-gamma", "op-delta"]
                        [usize::from(*title_idx % 4)];
                    let ik = format!("ik_op_ptyd_{key_seq}");
                    key_seq += 1;
                    let args = to_map(json!({ "title": title, "spawn_pty": false }))?;
                    let call_map = service_call_map("ptyd", "session_create", args.clone(), Some(&ik))?;

                    let drops_before = proxy.dropped_post_commit_count();
                    proxy.arm(DropRule::NextServiceCall {
                        service_id: "ptyd".into(),
                        action: "session_create".into(),
                    });
                    if operator.call("service.call", call_map.clone()).is_ok() {
                        return Err(format!("step {step_idx}: ptyd.session_create reply was not dropped"));
                    }
                    if proxy.dropped_post_commit_count() != drops_before + 1 {
                        return Err(format!(
                            "step {step_idx}: expected post-commit drop on ptyd.session_create"
                        ));
                    }
                    let dropped_ok = proxy
                        .last_dropped_ok_result()
                        .ok_or_else(|| format!("step {step_idx}: missing dropped ptyd ResOk"))?;
                    ptyd_oracle.record_dropped_reply();
                    ptyd_oracle.record_committed(1);
                    ptyd_oracle.verify_owner_effects(
                        &format!("step {step_idx} ptyd post-commit"),
                        read_ptyd_db_session_count(&ptyd_db)?,
                    )?;

                    operator = connect_client(proxy.proxy_socket(), &format!("op-ptyd-{step_idx}"))?;
                    let before_retry = read_ptyd_db_session_count(&ptyd_db)?;
                    let retry_map = if fault_mode == OperatorFaultMode::BrokenPtydCreateRetry {
                        let bad_ik = format!("ik_op_ptyd_broken_{key_seq}");
                        key_seq += 1;
                        service_call_map("ptyd", "session_create", args, Some(&bad_ik))?
                    } else {
                        call_map
                    };
                    let retry_res = operator
                        .call("service.call", retry_map)
                        .map_err(|e| format!("step {step_idx} ptyd.session_create retry: {e}"))?;
                    ptyd_oracle.record_replayed();
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} ptyd.session_create retry"),
                        before_retry,
                        read_ptyd_db_session_count(&ptyd_db)?,
                    )?;
                    if retry_res.get("session") != dropped_ok.get("session") {
                        return Err(format!(
                            "step {step_idx}: ptyd retry session diverged from committed reply"
                        ));
                    }
                    last_ptyd_key = Some((ik, title.to_owned()));
                }
                OperatorOp::DroppedAuthSwitch { profile_idx } => {
                    let slug = GH_PROFILES[usize::from(*profile_idx % 3)];
                    let ik = format!("ik_op_auth_{key_seq}");
                    key_seq += 1;
                    let args = to_map(json!({
                        "host_id": "local",
                        "provider": "gh",
                        "profile": slug
                    }))?;
                    let call_map = service_call_map("auth", "switch", args.clone(), Some(&ik))?;

                    let drops_before = proxy.dropped_post_commit_count();
                    proxy.arm(DropRule::NextServiceCall {
                        service_id: "auth".into(),
                        action: "switch".into(),
                    });
                    if operator.call("service.call", call_map.clone()).is_ok() {
                        return Err(format!("step {step_idx}: auth.switch reply was not dropped"));
                    }
                    if proxy.dropped_post_commit_count() != drops_before + 1 {
                        return Err(format!(
                            "step {step_idx}: expected post-commit drop on auth.switch"
                        ));
                    }
                    let dropped_ok = proxy
                        .last_dropped_ok_result()
                        .ok_or_else(|| format!("step {step_idx}: missing dropped auth ResOk"))?;
                    auth_oracle.record_dropped_reply();
                    auth_oracle.record_committed(1);
                    auth_oracle.verify_owner_effects(
                        &format!("step {step_idx} auth post-commit"),
                        switch_exec_calls.load(Ordering::SeqCst) as u64,
                    )?;

                    operator = connect_client(proxy.proxy_socket(), &format!("op-auth-{step_idx}"))?;
                    let before_retry = switch_exec_calls.load(Ordering::SeqCst) as u64;
                    let retry_map = if fault_mode == OperatorFaultMode::BrokenAuthSwitchRetry {
                        // Broken operator rotates key -> SwitchExecutor runs TWICE even though
                        // final active profile in authd.db is IDENTICAL (`slug`)!
                        let bad_ik = format!("ik_op_auth_broken_{key_seq}");
                        key_seq += 1;
                        service_call_map("auth", "switch", args, Some(&bad_ik))?
                    } else {
                        call_map
                    };
                    let retry_res = operator
                        .call("service.call", retry_map)
                        .map_err(|e| format!("step {step_idx} auth.switch retry: {e}"))?;
                    auth_oracle.record_replayed();
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} auth.switch retry"),
                        before_retry,
                        switch_exec_calls.load(Ordering::SeqCst) as u64,
                    )?;
                    if retry_res != dropped_ok {
                        return Err(format!(
                            "step {step_idx}: auth.switch retry diverged from committed reply"
                        ));
                    }
                    last_auth_key = Some((ik, slug.to_owned()));
                }
                OperatorOp::DroppedHwLeaseAcquire { tier, ttl_ms } => {
                    let t = *tier % 3;
                    let ik = format!("ik_op_hw_{key_seq}");
                    key_seq += 1;
                    let args = to_map(json!({
                        "tier": t,
                        "owner_id": "op-owner",
                        "owner_pid": 4242,
                        "pidversion": 1,
                        "ttl_ms": ttl_ms,
                        "audio_policy": "allow"
                    }))?;
                    let call_map =
                        service_call_map("hw", "lease_acquire", args.clone(), Some(&ik))?;

                    let drops_before = proxy.dropped_post_commit_count();
                    proxy.arm(DropRule::NextServiceCall {
                        service_id: "hw".into(),
                        action: "lease_acquire".into(),
                    });
                    if operator.call("service.call", call_map.clone()).is_ok() {
                        return Err(format!(
                            "step {step_idx}: hw.lease_acquire reply was not dropped"
                        ));
                    }
                    if proxy.dropped_post_commit_count() != drops_before + 1 {
                        return Err(format!(
                            "step {step_idx}: expected post-commit drop on hw.lease_acquire"
                        ));
                    }
                    let dropped_ok = proxy
                        .last_dropped_ok_result()
                        .ok_or_else(|| format!("step {step_idx}: missing dropped hw ResOk"))?;
                    let committed_lease_id = dropped_ok
                        .get("lease_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| format!("step {step_idx}: missing committed lease_id"))?
                        .to_owned();
                    let committed_expires_at = dropped_ok
                        .get("expires_at_ms")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| format!("step {step_idx}: missing committed expires_at_ms"))?;
                    hw_oracle.record_dropped_reply();
                    hw_oracle.record_committed(1);
                    hw_oracle.verify_owner_effects(
                        &format!("step {step_idx} hw post-commit"),
                        read_hw_lease_count(&hw_arc)?,
                    )?;

                    // Advance virtual clock between dropped reply and retry so a duplicate
                    // renewal would also silently shift `expires_at_ms`!
                    clock.advance_ms(250);
                    operator = connect_client(proxy.proxy_socket(), &format!("op-hw-{step_idx}"))?;
                    let before_retry = read_hw_lease_count(&hw_arc)?;
                    let retry_map = if fault_mode == OperatorFaultMode::BrokenHwLeaseRetry {
                        // Broken operator rotates key -> HwBroker::lease_acquire runs a SECOND
                        // time (extending `expires_at_ms` and bumping `lease_acquire_count` even
                        // while `active_tier` and `lease_id` look identical!).
                        let bad_ik = format!("ik_op_hw_broken_{key_seq}");
                        key_seq += 1;
                        service_call_map("hw", "lease_acquire", args, Some(&bad_ik))?
                    } else {
                        call_map
                    };
                    let retry_res = operator
                        .call("service.call", retry_map)
                        .map_err(|e| format!("step {step_idx} hw.lease_acquire retry: {e}"))?;
                    let retry_lease_id = retry_res
                        .get("lease_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| format!("step {step_idx}: missing retry lease_id"))?
                        .to_owned();
                    let retry_expires_at = retry_res
                        .get("expires_at_ms")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| format!("step {step_idx}: missing retry expires_at_ms"))?;
                    hw_oracle.record_replayed();
                    EffectCounter::verify_zero_mutation(
                        &format!("step {step_idx} hw.lease_acquire retry"),
                        before_retry,
                        read_hw_lease_count(&hw_arc)?,
                    )?;
                    if retry_lease_id != committed_lease_id
                        || retry_expires_at != committed_expires_at
                    {
                        return Err(format!(
                            "step {step_idx}: hw.lease_acquire retry diverged ({retry_lease_id}@{retry_expires_at} != {committed_lease_id}@{committed_expires_at})"
                        ));
                    }
                    // Also check live HwBroker active_tier directly.
                    let active_tier = hw_arc
                        .lock()
                        .map_err(|_| "hw lock poisoned".to_owned())?
                        .display_active_state()
                        .active_tier;
                    if active_tier.is_none() {
                        return Err(format!(
                            "step {step_idx}: HwBroker active_tier unexpectedly None after lease_acquire"
                        ));
                    }
                    last_hw_key = Some((ik, t, *ttl_ms));
                }
                OperatorOp::ConflictingKeyRetry { owner_idx } => match owner_idx % 4 {
                    0 => {
                        if let Some((ref ik, ref prev_biome)) = last_cfg_key {
                            let alt = if prev_biome == "minimal" {
                                "space"
                            } else {
                                "minimal"
                            };
                            let before = read_owod_history_count(&owo_db)?;
                            let res = operator.call(
                                "config.set",
                                config_set_map(
                                    vec![ConfigSetEntry {
                                        key: "display.biome".into(),
                                        value: json!(alt),
                                        extra: Map::new(),
                                    }],
                                    None,
                                    Some(ik),
                                ),
                            );
                            match res {
                                Err(CtlError::Remote(obj)) if obj.code == ErrorCode::Conflict => {}
                                other => {
                                    return Err(format!(
                                        "step {step_idx}: conflicting owod key must fail with Conflict, got {other:?}"
                                    ));
                                }
                            }
                            owod_oracle.record_denied();
                            EffectCounter::verify_zero_mutation(
                                &format!("step {step_idx} owod conflict"),
                                before,
                                read_owod_history_count(&owo_db)?,
                            )?;
                        }
                    }
                    1 => {
                        if let Some((ref ik, ref prev_title)) = last_ptyd_key {
                            let before = read_ptyd_db_session_count(&ptyd_db)?;
                            let args = to_map(json!({
                                "title": format!("{prev_title}-conflict"),
                                "spawn_pty": false
                            }))?;
                            let call = service_call_map("ptyd", "session_create", args, Some(ik))?;
                            match operator.call("service.call", call) {
                                Err(CtlError::Remote(obj)) if obj.code == ErrorCode::Conflict => {}
                                other => {
                                    return Err(format!(
                                        "step {step_idx}: conflicting ptyd key must fail with Conflict, got {other:?}"
                                    ));
                                }
                            }
                            ptyd_oracle.record_denied();
                            EffectCounter::verify_zero_mutation(
                                &format!("step {step_idx} ptyd conflict"),
                                before,
                                read_ptyd_db_session_count(&ptyd_db)?,
                            )?;
                        }
                    }
                    2 => {
                        if let Some((ref ik, ref prev_slug)) = last_auth_key {
                            let alt = if prev_slug == "work" {
                                "personal"
                            } else {
                                "work"
                            };
                            let before = switch_exec_calls.load(Ordering::SeqCst) as u64;
                            let args = to_map(json!({
                                "host_id": "local",
                                "provider": "gh",
                                "profile": alt
                            }))?;
                            let call = service_call_map("auth", "switch", args, Some(ik))?;
                            match operator.call("service.call", call) {
                                Err(CtlError::Remote(obj)) if obj.code == ErrorCode::Conflict => {}
                                other => {
                                    return Err(format!(
                                        "step {step_idx}: conflicting auth key must fail with Conflict, got {other:?}"
                                    ));
                                }
                            }
                            auth_oracle.record_denied();
                            EffectCounter::verify_zero_mutation(
                                &format!("step {step_idx} auth conflict"),
                                before,
                                switch_exec_calls.load(Ordering::SeqCst) as u64,
                            )?;
                        }
                    }
                    _ => {
                        if let Some((ref ik, tier, prev_ttl)) = last_hw_key {
                            let before = read_hw_lease_count(&hw_arc)?;
                            let args = to_map(json!({
                                "tier": tier,
                                "owner_id": "op-owner",
                                "owner_pid": 4242,
                                "pidversion": 1,
                                "ttl_ms": prev_ttl + 123,
                                "audio_policy": "allow"
                            }))?;
                            let call = service_call_map("hw", "lease_acquire", args, Some(ik))?;
                            match operator.call("service.call", call) {
                                Err(CtlError::Remote(obj)) if obj.code == ErrorCode::Conflict => {}
                                other => {
                                    return Err(format!(
                                        "step {step_idx}: conflicting hw key must fail with Conflict, got {other:?}"
                                    ));
                                }
                            }
                            hw_oracle.record_denied();
                            EffectCounter::verify_zero_mutation(
                                &format!("step {step_idx} hw conflict"),
                                before,
                                read_hw_lease_count(&hw_arc)?,
                            )?;
                        }
                    }
                },
                OperatorOp::DeniedCall { owner_idx } => match owner_idx % 4 {
                    0 => {
                        let before = read_owod_history_count(&owo_db)?;
                        let res = operator.call(
                            "config.set",
                            config_set_map(
                                vec![ConfigSetEntry {
                                    key: "custom.api_secret".into(),
                                    value: json!("raw-plaintext-secret"),
                                    extra: Map::new(),
                                }],
                                None,
                                None,
                            ),
                        );
                        match res {
                            Err(CtlError::Remote(obj)) if obj.code == ErrorCode::SecretRejected => {}
                            other => {
                                return Err(format!(
                                    "step {step_idx}: denied owod secret write failed OPEN: {other:?}"
                                ));
                            }
                        }
                        owod_oracle.record_denied();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} owod denied"),
                            before,
                            read_owod_history_count(&owo_db)?,
                        )?;
                    }
                    1 => {
                        let before = read_ptyd_db_session_count(&ptyd_db)?;
                        let call = service_call_map("ptyd", "unadvertised_op", Map::new(), None)?;
                        match operator.call("service.call", call) {
                            Err(CtlError::Remote(obj)) if obj.code == ErrorCode::MethodNotFound => {}
                            other => {
                                return Err(format!(
                                    "step {step_idx}: unadvertised ptyd call failed OPEN: {other:?}"
                                ));
                            }
                        }
                        ptyd_oracle.record_denied();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} ptyd denied"),
                            before,
                            read_ptyd_db_session_count(&ptyd_db)?,
                        )?;
                    }
                    2 => {
                        let before = switch_exec_calls.load(Ordering::SeqCst) as u64;
                        let call = service_call_map("auth", "unadvertised_op", Map::new(), None)?;
                        match operator.call("service.call", call) {
                            Err(CtlError::Remote(obj)) if obj.code == ErrorCode::MethodNotFound => {}
                            other => {
                                return Err(format!(
                                    "step {step_idx}: unadvertised auth call failed OPEN: {other:?}"
                                ));
                            }
                        }
                        auth_oracle.record_denied();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} auth denied"),
                            before,
                            switch_exec_calls.load(Ordering::SeqCst) as u64,
                        )?;
                    }
                    _ => {
                        let before = read_hw_lease_count(&hw_arc)?;
                        let call = service_call_map("hw", "unadvertised_op", Map::new(), None)?;
                        match operator.call("service.call", call) {
                            Err(CtlError::Remote(obj)) if obj.code == ErrorCode::MethodNotFound => {}
                            other => {
                                return Err(format!(
                                    "step {step_idx}: unadvertised hw call failed OPEN: {other:?}"
                                ));
                            }
                        }
                        hw_oracle.record_denied();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} hw denied"),
                            before,
                            read_hw_lease_count(&hw_arc)?,
                        )?;
                    }
                },
            }
        }

        owod_oracle.verify_owner_effects("final owod", read_owod_history_count(&owo_db)?)?;
        ptyd_oracle.verify_owner_effects("final ptyd", read_ptyd_db_session_count(&ptyd_db)?)?;
        auth_oracle.verify_owner_effects(
            "final auth",
            switch_exec_calls.load(Ordering::SeqCst) as u64,
        )?;
        hw_oracle.verify_owner_effects("final hw", read_hw_lease_count(&hw_arc)?)?;
        Ok(())
    })();

    drop(operator);
    drop(direct);
    drop(rt_guard);
    run_result
}

#[test]
fn layer4_operator_role_post_commit_dropped_reply_reconciliation_fuzzer() -> TestResult {
    let fault_mode = match std::env::var("OWO_FUZZ_INJECT_FAULT").ok().as_deref() {
        None | Some("") => OperatorFaultMode::None,
        Some("owod_config_set") => OperatorFaultMode::BrokenConfigSetRetry,
        Some("ptyd_session_create") => OperatorFaultMode::BrokenPtydCreateRetry,
        Some("authd_switch") => OperatorFaultMode::BrokenAuthSwitchRetry,
        Some("hw_lease_acquire") => OperatorFaultMode::BrokenHwLeaseRetry,
        Some(other) => {
            return Err(format!("unknown OWO_FUZZ_INJECT_FAULT value '{other}'").into());
        }
    };
    let budget = FuzzBudget::from_env(0x0628_0008_0001, 16, 10, 16);
    let report = run_stateful_fuzzer(
        "owo-core-operator",
        "dropped_reply_reconciliation_owod_ptyd_authd_hw",
        budget,
        6,
        generate_operator_sequence,
        bucket_operator_op,
        |ops| run_operator_sequence(ops, fault_mode),
    )
    .map_err(|fail| fail.to_string())?;
    assert!(report.total_ops >= budget.sequences * budget.min_len);
    println!("{}", report.to_json());
    Ok(())
}

#[test]
fn layer4_operator_role_fault_injected_oracles_catch_all_four_owners_and_shrink() -> TestResult {
    let mut rng = SplitMix64::new(0x0628_DEAD_0008);
    let cases = [
        (
            "owod_config_set",
            OperatorFaultMode::BrokenConfigSetRetry,
            OperatorOp::DroppedConfigSet {
                biome_idx: 2,
                interleave_toggle: true,
                use_expected_rev: false,
            },
            "owod config.set retry",
        ),
        (
            "ptyd_session_create",
            OperatorFaultMode::BrokenPtydCreateRetry,
            OperatorOp::DroppedPtydSessionCreate { title_idx: 1 },
            "ptyd.session_create retry",
        ),
        (
            "authd_switch",
            OperatorFaultMode::BrokenAuthSwitchRetry,
            OperatorOp::DroppedAuthSwitch { profile_idx: 1 },
            "auth.switch retry",
        ),
        (
            "hw_lease_acquire",
            OperatorFaultMode::BrokenHwLeaseRetry,
            OperatorOp::DroppedHwLeaseAcquire {
                tier: 1,
                ttl_ms: 15_000,
            },
            "hw.lease_acquire retry",
        ),
    ];

    let mut shrunk_summary = Map::new();
    for (label, mode, fault_op, expected_diag) in cases {
        let mut noisy = generate_operator_sequence(&mut rng, 4);
        noisy.push(fault_op.clone());
        noisy.push(OperatorOp::DeniedCall { owner_idx: 0 });
        let err = run_operator_sequence(&noisy, mode)
            .err()
            .ok_or_else(|| {
                format!("independent owner oracle MUST catch broken-operator duplicate effect for {label}")
            })?;
        assert!(
            err.contains("forbidden mutation on denied/replayed call")
                && err.contains(expected_diag),
            "expected '{expected_diag}' duplicate-effect diagnostic for {label}, got: {err}"
        );
        let shrunk = shrink_failing_sequence(&noisy, |cand| {
            run_operator_sequence(cand, mode).is_err()
        });
        assert_eq!(
            shrunk.len(),
            1,
            "shrinker must reduce {label} broken-operator trace to exact 1-op reproducer; got {shrunk:?}"
        );
        assert_eq!(
            std::mem::discriminant(&shrunk[0]),
            std::mem::discriminant(&fault_op),
            "shrunk 1-op reproducer for {label} must match injected fault op variant; got {:?}",
            shrunk[0]
        );
        shrunk_summary.insert(label.to_owned(), json!(shrunk.len()));
    }

    println!(
        "{}",
        json!({
            "tier": 4,
            "crate": "owo-core-operator",
            "self_test": "all_four_owners_duplicate_effects_caught_and_shrunk",
            "owners_shrunk_lens": shrunk_summary,
            "status": "verified"
        })
    );
    Ok(())
}
