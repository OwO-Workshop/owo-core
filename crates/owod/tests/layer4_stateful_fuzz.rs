//! Layer 4 stateful sequence fuzzer for `owod` (`CHARTER.md` Pillar 4, Almanac Ch 1 & Ch 3):
//! exercises randomized permitted/denied/conflicting/post-commit-dropped-reply `config.set`,
//! Pillar 5 approval gates, `state.publish` ownership boundaries, and `SimClock` TTL sweeps
//! against an independent SQLite `config_history` effect-counting oracle with automatic `ddmin`
//! shrinking and fault-injected checker self-tests.

use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use owo_ctl::fuzz::{
    run_stateful_fuzzer, shrink_failing_sequence, DropReplyProxy, DropRule, EffectCounter,
    FuzzBudget, FuzzTempDir, SplitMix64,
};
use owo_ctl::{
    approve_pending_record, ClientIdentity, Clock, ConfigSetEntry, CtlClient, CtlError, ErrorCode,
    HelloParams, PeerAuthPolicy, PeerRole, SimClock, StateGetParams, StatePublishParams,
    DEFAULT_IDEMPOTENCY_TTL_MS, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
    PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owod::db_migrations::open_readonly_connection;
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use rusqlite::OptionalExtension;
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIOMES: [&str; 4] = ["minimal", "ancient-temple", "deep-ocean", "space"];

fn permissive_policy() -> PeerAuthPolicy {
    PeerAuthPolicy {
        verify_code_signing: false,
        ..PeerAuthPolicy::default()
    }
}

fn connect_client(sock: &Path, instance: &str) -> Result<CtlClient<UnixStream>, String> {
    let mut client =
        CtlClient::connect_with_policy(sock, Duration::from_secs(3), &permissive_policy())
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

/// Independent SQLite oracle reading `owo.db` directly (read-only with 5s busy timeout)
/// rather than trusting RPC replies.
fn read_owner_config_history_count(db_path: &Path) -> Result<u64, String> {
    let conn = open_readonly_connection(db_path, 5_000)
        .map_err(|e| format!("open owo.db ro: {e}"))?;
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM config_history", [], |r| r.get(0))
        .map_err(|e| format!("count config_history: {e}"))?;
    u64::try_from(count).map_err(|_| format!("negative config_history count {count}"))
}

fn read_owner_config_value(db_path: &Path, key: &str) -> Result<Option<Value>, String> {
    let conn = open_readonly_connection(db_path, 5_000)
        .map_err(|e| format!("open owo.db ro: {e}"))?;
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM config_kv WHERE key = ?1",
            [key],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("query config_kv[{key}]: {e}"))?;
    match raw {
        Some(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| format!("decode config_kv[{key}]: {e}")),
        None => Ok(None),
    }
}

fn config_set_params_map(
    entries: Vec<ConfigSetEntry>,
    expected_rev: Option<u64>,
    idempotency_key: Option<&str>,
    approval_token: Option<&str>,
) -> Map<String, Value> {
    let mut map = Map::new();
    let entries_val: Vec<Value> = entries
        .into_iter()
        .map(|e| json!({ "key": e.key, "value": e.value }))
        .collect();
    map.insert("entries".into(), Value::Array(entries_val));
    if let Some(rev) = expected_rev {
        map.insert("expected_rev".into(), Value::from(rev));
    }
    if let Some(key) = idempotency_key {
        map.insert("idempotency_key".into(), Value::String(key.to_owned()));
    }
    if let Some(tok) = approval_token {
        map.insert("approval_token".into(), Value::String(tok.to_owned()));
    }
    map
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum OwodFuzzOp {
    SetBiome {
        biome_idx: u8,
        use_expected_rev: bool,
    },
    DroppedReplySetBiomeAndRetry {
        biome_idx: u8,
        interleave_other_writer: bool,
        use_expected_rev: bool,
    },
    ConflictingIdempotencyKeyRetry {
        biome_idx: u8,
    },
    StaleExpectedRevWrite {
        biome_idx: u8,
    },
    DeniedRawSecretWrite {
        variant: u8,
    },
    PrivilegedApprovalFlow {
        approve: bool,
        replay_after: bool,
    },
    UnauthorizedCrossOwnerStatePublish,
    AdvanceClock {
        delta_ms: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OwodFaultMode {
    None,
    /// Deliberate broken-operator fault for checker self-test: after a post-commit dropped reply
    /// and intervening toggle back to the prior value, the retry omits `idempotency_key`, causing
    /// a duplicate SQLite `config_history` row even though the final `config_kv` value is identical!
    DropKeyOnRetryAfterInterleave,
}

fn generate_owod_sequence(rng: &mut SplitMix64, len: usize) -> Vec<OwodFuzzOp> {
    let mut ops = Vec::with_capacity(len);
    for _ in 0..len {
        let op = match rng.next_usize(8) {
            0 => OwodFuzzOp::SetBiome {
                biome_idx: (rng.next_u64() % 4) as u8,
                use_expected_rev: rng.next_bool(),
            },
            1 => OwodFuzzOp::DroppedReplySetBiomeAndRetry {
                biome_idx: (rng.next_u64() % 4) as u8,
                interleave_other_writer: rng.next_bool(),
                use_expected_rev: rng.next_bool(),
            },
            2 => OwodFuzzOp::ConflictingIdempotencyKeyRetry {
                biome_idx: (rng.next_u64() % 4) as u8,
            },
            3 => OwodFuzzOp::StaleExpectedRevWrite {
                biome_idx: (rng.next_u64() % 4) as u8,
            },
            4 => OwodFuzzOp::DeniedRawSecretWrite {
                variant: (rng.next_u64() % 3) as u8,
            },
            5 => OwodFuzzOp::PrivilegedApprovalFlow {
                approve: rng.next_bool(),
                replay_after: rng.next_bool(),
            },
            6 => OwodFuzzOp::UnauthorizedCrossOwnerStatePublish,
            _ => OwodFuzzOp::AdvanceClock {
                delta_ms: [1_000, 30_000, DEFAULT_IDEMPOTENCY_TTL_MS + 100][rng.next_usize(3)],
            },
        };
        ops.push(op);
    }
    ops
}

fn bucket_owod_op(op: &OwodFuzzOp) -> usize {
    match op {
        OwodFuzzOp::SetBiome { .. } => 0,
        OwodFuzzOp::DroppedReplySetBiomeAndRetry { .. } => 1,
        OwodFuzzOp::ConflictingIdempotencyKeyRetry { .. } => 2,
        OwodFuzzOp::StaleExpectedRevWrite { .. } => 3,
        OwodFuzzOp::DeniedRawSecretWrite { .. } => 4,
        OwodFuzzOp::PrivilegedApprovalFlow { .. } => 5,
        OwodFuzzOp::UnauthorizedCrossOwnerStatePublish => 6,
        OwodFuzzOp::AdvanceClock { .. } => 7,
    }
}

fn run_owod_sequence(ops: &[OwodFuzzOp], fault_mode: OwodFaultMode) -> Result<(), String> {
    let tmp = FuzzTempDir::new("owod-seq")?;
    let hub_sock = tmp.path().join("owod.sock");
    let proxy_sock = tmp.path().join("proxy.sock");
    let db_path = tmp.path().join("owo.db");
    let approvals_dir = tmp.path().join("approvals");

    let clock = Arc::new(SimClock::new(10_000));
    let clock_dyn: Arc<dyn Clock + Send + Sync> = Arc::clone(&clock) as _;
    let hub = MicrokernelHub::open_with_clock(HubConfig::in_dir(tmp.path()), clock_dyn)
        .map_err(|e| format!("open hub: {e}"))?;
    let mut server = HubServer::bind(&hub_sock, hub).map_err(|e| format!("bind hub: {e}"))?;
    let proxy =
        DropReplyProxy::start(proxy_sock.clone(), hub_sock.clone()).map_err(|e| format!("{e}"))?;

    let mut direct = connect_client(&hub_sock, "direct-oracle")?;
    let mut operator = connect_client(proxy.proxy_socket(), "op-client")?;

    let init_hist = read_owner_config_history_count(&db_path)?;
    let mut oracle = EffectCounter::new(init_hist);
    let mut current_biome: Option<String> = read_owner_config_value(&db_path, "display.biome")?
        .and_then(|v| v.as_str().map(str::to_owned));
    let mut current_rev = direct
        .call("config.get", Map::new())
        .map_err(|e| format!("initial config.get: {e}"))?
        .get("config_rev")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut last_committed_key: Option<(String, String, u64)> = None; // (ik, biome, committed_at_ms)
    let mut priv_mode_val = "default".to_owned();
    let mut seq_key_id: u64 = 1;

    for (step_idx, op) in ops.iter().enumerate() {
        match op {
            OwodFuzzOp::SetBiome {
                biome_idx,
                use_expected_rev,
            } => {
                let target = BIOMES[usize::from(*biome_idx % 4)];
                let ik = format!("ik_cfg_set_{seq_key_id}");
                seq_key_id += 1;
                let expected_rev = (*use_expected_rev).then_some(current_rev);
                let params = config_set_params_map(
                    vec![ConfigSetEntry {
                        key: "display.biome".into(),
                        value: json!(target),
                        extra: Map::new(),
                    }],
                    expected_rev,
                    Some(&ik),
                    None,
                );
                let res = operator
                    .call("config.set", params)
                    .map_err(|e| format!("step {step_idx} SetBiome: {e}"))?;
                let changed = current_biome.as_deref() != Some(target);
                if changed {
                    oracle.record_committed(1);
                    current_rev += 1;
                    current_biome = Some(target.to_owned());
                }
                let got_rev = res.get("config_rev").and_then(Value::as_u64).unwrap_or(0);
                if got_rev != current_rev {
                    return Err(format!(
                        "step {step_idx} SetBiome rev mismatch: got {got_rev}, expected {current_rev}"
                    ));
                }
                last_committed_key = Some((ik, target.to_owned(), clock.now_ms()));
                oracle.verify_owner_effects(
                    &format!("step {step_idx} SetBiome"),
                    read_owner_config_history_count(&db_path)?,
                )?;
            }
            OwodFuzzOp::DroppedReplySetBiomeAndRetry {
                biome_idx,
                interleave_other_writer,
                use_expected_rev,
            } => {
                // Pick a biome guaranteed to differ from `current_biome` so attempt #1 really commits.
                let mut idx = usize::from(*biome_idx % 4);
                if current_biome.as_deref() == Some(BIOMES[idx]) {
                    idx = (idx + 1) % 4;
                }
                let target = BIOMES[idx];
                let prior = current_biome
                    .clone()
                    .unwrap_or_else(|| BIOMES[(idx + 1) % 4].to_owned());
                let ik = format!("ik_cfg_drop_{seq_key_id}");
                seq_key_id += 1;
                let expected_rev = (*use_expected_rev).then_some(current_rev);

                // Arm real UDS post-commit ResOk drop before sending attempt #1.
                let drops_before = proxy.dropped_post_commit_count();
                proxy.arm(DropRule::NextConfigSet);

                let params = config_set_params_map(
                    vec![ConfigSetEntry {
                        key: "display.biome".into(),
                        value: json!(target),
                        extra: Map::new(),
                    }],
                    expected_rev,
                    Some(&ik),
                    None,
                );
                let attempt1 = operator.call("config.set", params.clone());
                if attempt1.is_ok() {
                    return Err(format!(
                        "step {step_idx}: DropReplyProxy failed to drop post-commit config.set reply"
                    ));
                }
                if proxy.dropped_post_commit_count() != drops_before + 1 {
                    return Err(format!(
                        "step {step_idx}: expected 1 post-commit drop, got {}",
                        proxy.dropped_post_commit_count() - drops_before
                    ));
                }
                let dropped_ok = proxy
                    .last_dropped_ok_result()
                    .ok_or_else(|| format!("step {step_idx}: missing captured dropped ResOk"))?;

                // Owner committed attempt #1 BEFORE the reply dropped!
                oracle.record_dropped_reply();
                oracle.record_committed(1);
                current_rev += 1;
                current_biome = Some(target.to_owned());
                oracle.verify_owner_effects(
                    &format!("step {step_idx} post-commit drop"),
                    read_owner_config_history_count(&db_path)?,
                )?;

                // Optionally interleave a second independent writer toggling back to `prior`
                // before the operator retries (proving idempotency reconciliation does not rely
                // merely on current KV equality!).
                if *interleave_other_writer
                    || fault_mode == OwodFaultMode::DropKeyOnRetryAfterInterleave
                {
                    let interleave_params = config_set_params_map(
                        vec![ConfigSetEntry {
                            key: "display.biome".into(),
                            value: json!(prior),
                            extra: Map::new(),
                        }],
                        None,
                        None,
                        None,
                    );
                    let _ = direct
                        .call("config.set", interleave_params)
                        .map_err(|e| format!("step {step_idx} interleave writer: {e}"))?;
                    oracle.record_committed(1);
                    current_rev += 1;
                    current_biome = Some(prior);
                    oracle.verify_owner_effects(
                        &format!("step {step_idx} interleave"),
                        read_owner_config_history_count(&db_path)?,
                    )?;
                }

                // Reconnect operator on fresh UDS stream and retry!
                operator = connect_client(proxy.proxy_socket(), "op-client-retry")?;
                let retry_params = if fault_mode == OwodFaultMode::DropKeyOnRetryAfterInterleave {
                    // Fault-injected self-test: broken operator drops idempotency_key AND expected_rev!
                    config_set_params_map(
                        vec![ConfigSetEntry {
                            key: "display.biome".into(),
                            value: json!(target),
                            extra: Map::new(),
                        }],
                        None,
                        None,
                        None,
                    )
                } else {
                    params
                };

                let hist_before_retry = read_owner_config_history_count(&db_path)?;
                let retry_res = operator
                    .call("config.set", retry_params)
                    .map_err(|e| format!("step {step_idx} operator retry failed: {e}"))?;
                oracle.record_replayed();
                let hist_after_retry = read_owner_config_history_count(&db_path)?;
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} dropped-reply retry"),
                    hist_before_retry,
                    hist_after_retry,
                )?;
                if retry_res.get("config_rev") != dropped_ok.get("config_rev")
                    || retry_res.get("batch_id") != dropped_ok.get("batch_id")
                {
                    return Err(format!(
                        "step {step_idx}: reconciled retry reply diverged from committed reply ({retry_res:?} vs {dropped_ok:?})"
                    ));
                }
                last_committed_key = Some((ik, target.to_owned(), clock.now_ms()));
            }
            OwodFuzzOp::ConflictingIdempotencyKeyRetry { biome_idx } => {
                if let Some((ref prev_ik, ref prev_biome, committed_at)) = last_committed_key {
                    let age = clock.now_ms().saturating_sub(committed_at);
                    if age < DEFAULT_IDEMPOTENCY_TTL_MS {
                        let mut idx = usize::from(*biome_idx % 4);
                        if BIOMES[idx] == prev_biome.as_str() {
                            idx = (idx + 1) % 4;
                        }
                        let conflicting_biome = BIOMES[idx];
                        let before = read_owner_config_history_count(&db_path)?;
                        let params = config_set_params_map(
                            vec![ConfigSetEntry {
                                key: "display.biome".into(),
                                value: json!(conflicting_biome),
                                extra: Map::new(),
                            }],
                            None,
                            Some(prev_ik),
                            None,
                        );
                        match operator.call("config.set", params) {
                            Err(CtlError::Remote(obj)) if obj.code == ErrorCode::Conflict => {}
                            other => {
                                return Err(format!(
                                    "step {step_idx}: conflicting idempotency_key '{prev_ik}' must fail closed with Conflict, got {other:?}"
                                ));
                            }
                        }
                        oracle.record_denied();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} conflicting key"),
                            before,
                            read_owner_config_history_count(&db_path)?,
                        )?;
                    }
                }
            }
            OwodFuzzOp::StaleExpectedRevWrite { biome_idx } => {
                let stale_rev = current_rev.saturating_add(99);
                let target = BIOMES[usize::from(*biome_idx % 4)];
                let before = read_owner_config_history_count(&db_path)?;
                let params = config_set_params_map(
                    vec![ConfigSetEntry {
                        key: "display.biome".into(),
                        value: json!(target),
                        extra: Map::new(),
                    }],
                    Some(stale_rev),
                    None,
                    None,
                );
                match operator.call("config.set", params) {
                    Err(CtlError::Remote(obj)) if obj.code == ErrorCode::Conflict => {}
                    other => {
                        return Err(format!(
                            "step {step_idx}: stale expected_rev={stale_rev} must fail closed with Conflict, got {other:?}"
                        ));
                    }
                }
                oracle.record_denied();
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} stale expected_rev"),
                    before,
                    read_owner_config_history_count(&db_path)?,
                )?;
            }
            OwodFuzzOp::DeniedRawSecretWrite { variant } => {
                let (key, val) = match variant % 3 {
                    0 => ("custom.api_secret", json!("raw-unencrypted-secret-value")),
                    1 => ("custom.token", json!("Bearer SuperSecretToken99999")),
                    _ => ("auth.password", json!("hunter2-plaintext")),
                };
                let before = read_owner_config_history_count(&db_path)?;
                let params = config_set_params_map(
                    vec![ConfigSetEntry {
                        key: key.into(),
                        value: val,
                        extra: Map::new(),
                    }],
                    None,
                    None,
                    None,
                );
                match operator.call("config.set", params) {
                    Err(CtlError::Remote(obj)) if obj.code == ErrorCode::SecretRejected => {}
                    other => {
                        return Err(format!(
                            "step {step_idx}: raw secret write '{key}' must fail closed with SecretRejected, got {other:?}"
                        ));
                    }
                }
                oracle.record_denied();
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} secret rejected"),
                    before,
                    read_owner_config_history_count(&db_path)?,
                )?;
            }
            OwodFuzzOp::PrivilegedApprovalFlow {
                approve,
                replay_after,
            } => {
                let next_mode = if priv_mode_val == "strict" {
                    "permissive"
                } else {
                    "strict"
                };
                let ik = format!("ik_priv_{seq_key_id}");
                seq_key_id += 1;
                let before = read_owner_config_history_count(&db_path)?;
                let unapproved = config_set_params_map(
                    vec![ConfigSetEntry {
                        key: "security.approval_mode".into(),
                        value: json!(next_mode),
                        extra: Map::new(),
                    }],
                    None,
                    Some(&ik),
                    None,
                );
                let apr_id = match operator.call("config.set", unapproved) {
                    Err(CtlError::Remote(obj)) if obj.code == ErrorCode::ApprovalRequired => obj
                        .approval_id
                        .ok_or_else(|| format!("step {step_idx}: missing approval_id"))?,
                    other => {
                        return Err(format!(
                            "step {step_idx}: unapproved security.approval_mode must return ApprovalRequired, got {other:?}"
                        ));
                    }
                };
                oracle.record_denied();
                EffectCounter::verify_zero_mutation(
                    &format!("step {step_idx} unapproved challenge"),
                    before,
                    read_owner_config_history_count(&db_path)?,
                )?;

                if *approve {
                    let _ = approve_pending_record(&approvals_dir, &apr_id, None)
                        .map_err(|e| format!("step {step_idx} approve: {e}"))?;
                    let approved_params = config_set_params_map(
                        vec![ConfigSetEntry {
                            key: "security.approval_mode".into(),
                            value: json!(next_mode),
                            extra: Map::new(),
                        }],
                        None,
                        Some(&ik),
                        Some(&apr_id),
                    );
                    let _ = operator
                        .call("config.set", approved_params)
                        .map_err(|e| format!("step {step_idx} approved config.set: {e}"))?;
                    oracle.record_committed(1);
                    current_rev += 1;
                    priv_mode_val = next_mode.to_owned();
                    oracle.verify_owner_effects(
                        &format!("step {step_idx} approved privileged write"),
                        read_owner_config_history_count(&db_path)?,
                    )?;

                    if *replay_after {
                        // Replaying the consumed single-use approval token with a NEW idempotency
                        // key MUST fail closed with Forbidden and 0 new mutations.
                        let before_replay = read_owner_config_history_count(&db_path)?;
                        let replay_params = config_set_params_map(
                            vec![ConfigSetEntry {
                                key: "security.approval_mode".into(),
                                value: json!(if next_mode == "strict" {
                                    "permissive"
                                } else {
                                    "strict"
                                }),
                                extra: Map::new(),
                            }],
                            None,
                            Some(&format!("ik_priv_replay_{seq_key_id}")),
                            Some(&apr_id),
                        );
                        seq_key_id += 1;
                        match operator.call("config.set", replay_params) {
                            Err(CtlError::Remote(obj)) if obj.code == ErrorCode::Forbidden => {}
                            other => {
                                return Err(format!(
                                    "step {step_idx}: replayed approval token must fail closed with Forbidden, got {other:?}"
                                ));
                            }
                        }
                        oracle.record_denied();
                        EffectCounter::verify_zero_mutation(
                            &format!("step {step_idx} approval replay"),
                            before_replay,
                            read_owner_config_history_count(&db_path)?,
                        )?;
                    }
                }
            }
            OwodFuzzOp::UnauthorizedCrossOwnerStatePublish => {
                // Client role cannot publish arbitrary service state (fails closed with Forbidden).
                let pub_params = serde_json::to_value(&StatePublishParams {
                    service_id: "buddy".into(),
                    key: "buddy.ambient".into(),
                    summary_state: None,
                    payload: Map::from_iter([("spoofed".into(), json!(true))]),
                    host_id: None,
                })
                .map_err(|e| format!("encode state.publish: {e}"))?;
                let map = pub_params
                    .as_object()
                    .cloned()
                    .ok_or_else(|| "state.publish obj".to_owned())?;
                match operator.call("state.publish", map) {
                    Err(CtlError::Remote(obj)) if obj.code == ErrorCode::Forbidden => {}
                    other => {
                        return Err(format!(
                            "step {step_idx}: cross-owner state.publish must fail closed with Forbidden, got {other:?}"
                        ));
                    }
                }
                oracle.record_denied();
                // Read back StateTable independently to prove `buddy.ambient` was never written.
                let get_params = serde_json::to_value(&StateGetParams {
                    service_id: Some("buddy".into()),
                    key: Some("buddy.ambient".into()),
                    host_id: None,
                })
                .map_err(|e| format!("encode state.get: {e}"))?;
                let get_map = get_params
                    .as_object()
                    .cloned()
                    .ok_or_else(|| "state.get obj".to_owned())?;
                let state_res = direct
                    .call("state.get", get_map)
                    .map_err(|e| format!("step {step_idx} state.get: {e}"))?;
                let entries = state_res
                    .get("entries")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                if entries != 0 {
                    return Err(format!(
                        "step {step_idx}: denied state.publish left {entries} entry in StateTable"
                    ));
                }
            }
            OwodFuzzOp::AdvanceClock { delta_ms } => {
                clock.advance_ms(*delta_ms);
            }
        }
    }

    oracle.verify_owner_effects("final owod check", read_owner_config_history_count(&db_path)?)?;
    drop(operator);
    drop(direct);
    drop(proxy);
    server.stop();
    Ok(())
}

#[test]
fn layer4_owod_stateful_config_state_and_approval_fuzzer() -> TestResult {
    let fault_mode = match std::env::var("OWO_FUZZ_INJECT_FAULT").ok().as_deref() {
        None | Some("") | Some("ptyd_session_create" | "authd_switch" | "hw_lease_acquire") => {
            OwodFaultMode::None
        }
        Some("owod_config_set") => OwodFaultMode::DropKeyOnRetryAfterInterleave,
        Some(other) => {
            return Err(format!("unknown OWO_FUZZ_INJECT_FAULT value '{other}'").into());
        }
    };
    let budget = FuzzBudget::from_env(0x0628_0001_0001, 24, 10, 18);
    let report = run_stateful_fuzzer(
        "owod",
        "config_state_approval_and_dropped_reply",
        budget,
        8,
        generate_owod_sequence,
        bucket_owod_op,
        |ops| run_owod_sequence(ops, fault_mode),
    )
    .map_err(|fail| fail.to_string())?;
    assert!(report.total_ops >= budget.sequences * budget.min_len);
    println!("{}", report.to_json());
    Ok(())
}

#[test]
fn layer4_owod_fault_injected_oracle_catches_duplicate_config_effect_and_shrinks() -> TestResult {
    let mut rng = SplitMix64::new(0x0628_DEAD_0001);
    let mut noisy = generate_owod_sequence(&mut rng, 10);
    noisy.push(OwodFuzzOp::DroppedReplySetBiomeAndRetry {
        biome_idx: 2,
        interleave_other_writer: true,
        use_expected_rev: false,
    });
    noisy.push(OwodFuzzOp::SetBiome {
        biome_idx: 1,
        use_expected_rev: false,
    });

    let fault_err = run_owod_sequence(&noisy, OwodFaultMode::DropKeyOnRetryAfterInterleave)
        .err()
        .ok_or("independent SQLite config_history oracle MUST catch duplicate mutation when retry drops idempotency_key")?;
    assert!(
        fault_err.contains("forbidden mutation on denied/replayed call"),
        "expected duplicate-config diagnostic, got: {fault_err}"
    );
    let shrunk = shrink_failing_sequence(&noisy, |cand| {
        run_owod_sequence(cand, OwodFaultMode::DropKeyOnRetryAfterInterleave).is_err()
    });
    assert_eq!(
        shrunk.len(),
        1,
        "shrinker must reduce 12-op duplicate-config fault to exact 1-op minimal reproducer; got {shrunk:?}"
    );
    assert!(matches!(
        shrunk[0],
        OwodFuzzOp::DroppedReplySetBiomeAndRetry { .. }
    ));
    println!(
        "{}",
        json!({
            "tier": 4,
            "crate": "owod",
            "self_test": "duplicate_config_effect_caught_and_shrunk",
            "original_len": noisy.len(),
            "shrunk_len": shrunk.len(),
            "status": "verified"
        })
    );
    Ok(())
}

/// PROG-064 regression ratchet: unauthorized `PeerRole::Product` spamming `config.set` with
/// distinct `idempotency_key`s MUST fail closed BEFORE inserting into the hub's shared
/// `IdempotencyTable`, so it can never evict legitimate `PeerRole::Client` entries.
#[test]
fn ratchet_unauthorized_product_config_set_cannot_evict_client_idempotency() -> TestResult {
    let tmp = FuzzTempDir::new("owod-dos")?;
    let sock = tmp.path().join("owod.sock");
    let db_path = tmp.path().join("owo.db");
    let mut server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

    let mut client = connect_client(&sock, "legit-client")?;
    let mut rogue_product =
        CtlClient::connect_with_policy(&sock, Duration::from_secs(3), &permissive_policy())?;
    let _ = rogue_product.handshake(&HelloParams::product(
        "rogue",
        "2.0.0",
        &["commands", "config.set"],
        &[],
    ))?;

    // 1. Legitimate client commits `display.biome = "deep-ocean"` under `ik_client_protected`.
    let client_params = config_set_params_map(
        vec![ConfigSetEntry {
            key: "display.biome".into(),
            value: json!("deep-ocean"),
            extra: Map::new(),
        }],
        None,
        Some("ik_client_protected"),
        None,
    );
    let committed = client.call("config.set", client_params.clone())?;
    let hist_after_commit = read_owner_config_history_count(&db_path)?;

    // 2. Rogue product spams >1,024 unauthorized writes to `display.biome` with unique keys.
    for i in 0..1_100u32 {
        let spam = config_set_params_map(
            vec![ConfigSetEntry {
                key: "display.biome".into(),
                value: json!("minimal"),
                extra: Map::new(),
            }],
            None,
            Some(&format!("ik_rogue_spam_{i}")),
            None,
        );
        match rogue_product.call("config.set", spam) {
            Err(CtlError::Remote(obj)) if obj.code == ErrorCode::Forbidden => {}
            other => {
                return Err(format!("expected Forbidden for rogue product write {i}, got {other:?}").into());
            }
        }
    }
    assert_eq!(
        read_owner_config_history_count(&db_path)?,
        hist_after_commit,
        "unauthorized product writes must cause 0 config_history mutations"
    );

    // 3. Another client toggles `display.biome` back to `"minimal"`, then the original client
    //    retries `ik_client_protected`: entry MUST still be present in `config_idempotency`!
    let _ = client.call(
        "config.set",
        config_set_params_map(
            vec![ConfigSetEntry {
                key: "display.biome".into(),
                value: json!("minimal"),
                extra: Map::new(),
            }],
            None,
            None,
            None,
        ),
    )?;
    let hist_before_retry = read_owner_config_history_count(&db_path)?;
    let replayed = client.call("config.set", client_params)?;
    assert_eq!(
        replayed.get("config_rev"),
        committed.get("config_rev"),
        "client idempotency entry was evicted by unauthorized product spam!"
    );
    assert_eq!(
        read_owner_config_history_count(&db_path)?,
        hist_before_retry,
        "client retry after rogue spam must incur 0 new config_history rows"
    );

    drop(rogue_product);
    drop(client);
    server.stop();
    Ok(())
}
