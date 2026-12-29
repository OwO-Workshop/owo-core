//! Tier 1/2/3 integration and fault-injection tests for Almanac Ch 3 (Operate) guarantees
//! across `owod` and `DaemonHost` (Refs #592):
//! - AC #1: Post-commit dropped-reply `idempotency_key` deduplication & conflicting-args `Conflict`
//! - AC #2: `expected_rev` optimistic concurrency with structured `current_rev` & `applied_config_rev` drift
//! - AC #3: `SyncCursor` transition-gap (`event.lagged` / `resync_required` / `hub_epoch` bump) resync
//! - AC #4: Fail-closed unadvertised action `MethodNotFound`, uniform verified caller metadata,
//!   and single-use caller+args-bound Pillar 5 `approval_token` on `service.call` & `config.set`

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use owo_ctl::{
    approve_pending_record, canonical_args_digest, canonical_config_entries_binding,
    write_approval_record, AbilityManifest, ApprovalRecord, ApprovalStatus, ClientIdentity,
    CommandSpec, ConfigSetEntry, ConfigSetParams, CtlClient, CtlError, DaemonHost, ErrorCode,
    HelloParams, HostEvent, PeerAuthPolicy, PeerRole, RegisterParams, RiskTier, ServiceCallParams,
    StateGetParams, StatePublishParams, SyncCursor, SyncStep, MAX_FRAME_BYTES,
    MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
};
use owod::hub::{HubConfig, HubServer, MicrokernelHub};
use serde_json::{json, Map, Value};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempHubDir(PathBuf);

impl TempHubDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/owod592-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHubDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn permissive_policy() -> PeerAuthPolicy {
    PeerAuthPolicy {
        verify_code_signing: false,
        ..PeerAuthPolicy::default()
    }
}

fn to_map(val: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match val {
        Value::Object(m) => Ok(m),
        _ => Err("expected JSON object".into()),
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(1_000_000)
}

fn connect_client(sock: &Path, instance: &str) -> Result<CtlClient<std::os::unix::net::UnixStream>, Box<dyn std::error::Error>> {
    let mut client =
        CtlClient::connect_with_policy(sock, Duration::from_secs(3), &permissive_policy())?;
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
    let _ = client.handshake(&hello)?;
    Ok(client)
}

fn connect_product_client(
    sock: &Path,
    service_id: &str,
) -> Result<CtlClient<std::os::unix::net::UnixStream>, Box<dyn std::error::Error>> {
    let mut client =
        CtlClient::connect_with_policy(sock, Duration::from_secs(3), &permissive_policy())?;
    let hello = HelloParams::product(service_id, "2.0.0", &["commands", "state.publish"], &[]);
    let _ = client.handshake(&hello)?;
    let reg = RegisterParams {
        service_id: service_id.to_owned(),
        version: "2.0.0".to_owned(),
        pid: std::process::id().max(1),
        host_id: None,
        capabilities: vec!["commands".into(), "state.publish".into()],
        abilities: AbilityManifest::default(),
        extra: Map::new(),
    };
    let _ = client.call("service.register", to_map(serde_json::to_value(&reg)?)?)?;
    Ok(client)
}

fn sample_command(name: &str, requires_approval: bool) -> CommandSpec {
    CommandSpec {
        name: name.to_owned(),
        description: format!("test command {name}"),
        input_schema: Map::new(),
        output_schema: Map::new(),
        risk_tier: RiskTier::Write,
        requires_approval,
        async_job: false,
        idempotent: false,
        deprecated: false,
        since_version: None,
        reversibility: None,
        extra: Map::new(),
    }
}

fn wait_until(mut pred: impl FnMut() -> bool) -> TestResult {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !pred() {
        if Instant::now() >= deadline {
            return Err("timed out waiting for condition".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// AC #1: Post-commit dropped reply reconciles cleanly with `effects == 1`, while reusing the same
/// `idempotency_key` with altered arguments fails closed with `ErrorCode::Conflict` (`effects == 1`).
#[test]
fn ac1_dropped_reply_idempotency_dedup_and_conflict_on_arg_mismatch() -> TestResult {
    let tmp = TempHubDir::new("ac1")?;
    let sock = tmp.path().join("owod.sock");
    let _server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let effects = Arc::new(AtomicUsize::new(0));
    let drop_first_reply = Arc::new(AtomicBool::new(true));

    let stop_bg = Arc::clone(&stop);
    let ready_bg = Arc::clone(&ready);
    let effects_bg = Arc::clone(&effects);
    let drop_bg = Arc::clone(&drop_first_reply);
    let sock_bg = sock.clone();

    let worker = thread::spawn(move || {
        let hello = HelloParams::product("idem", "2.0.0", &["commands"], &[]);
        let reg = RegisterParams {
            service_id: "idem".into(),
            version: "2.0.0".into(),
            pid: std::process::id().max(1),
            host_id: None,
            capabilities: vec!["commands".into()],
            abilities: AbilityManifest {
                commands: vec![sample_command("idem.mutate", false)],
                ..AbilityManifest::default()
            },
            extra: Map::new(),
        };
        let Ok(mut host) = DaemonHost::connect_and_register(
            &sock_bg,
            Duration::from_millis(200),
            &permissive_policy(),
            &hello,
            &reg,
            SyncCursor::new(),
        ) else {
            return;
        };
        ready_bg.store(true, Ordering::Release);
        while !stop_bg.load(Ordering::Acquire) {
            match host.next_event() {
                Ok(HostEvent::Request { id, method, params }) if method == "service.call" => {
                    let res = host.dispatch_service_call(params, |call| {
                        let count = effects_bg.fetch_add(1, Ordering::AcqRel) + 1;
                        let mut out = Map::new();
                        out.insert("committed".into(), Value::Bool(true));
                        out.insert("effects".into(), Value::from(count as u64));
                        out.insert(
                            "item".into(),
                            call.arguments.get("item").cloned().unwrap_or(Value::Null),
                        );
                        Ok(out)
                    });
                    // Simulate a post-commit dropped reply on attempt #1 by intentionally
                    // suppressing the response frame so the caller times out / reconnects.
                    if drop_bg.swap(false, Ordering::AcqRel) {
                        continue;
                    }
                    match res {
                        Ok(ok) => {
                            let _ = host.reply_ok(id, ok);
                        }
                        Err(err) => {
                            let _ = host.reply_err(id, err);
                        }
                    }
                }
                Ok(HostEvent::Exit(_)) => break,
                Ok(_) => {}
                Err(CtlError::Timeout(_)) => {}
                Err(CtlError::Io { ref source, .. })
                    if matches!(
                        source.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
    });

    wait_until(|| ready.load(Ordering::Acquire))?;

    // 1. Caller #1 invokes `idem.mutate` with `ik_test_1` and times out because the reply drops post-commit.
    let mut cli1 = CtlClient::connect_with_policy(
        &sock,
        Duration::from_millis(300),
        &permissive_policy(),
    )?;
    let _ = cli1.handshake(&HelloParams {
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
            instance_id: "cli-ac1-1".to_owned(),
        },
        capabilities: vec!["commands".into()],
        features: Vec::new(),
        required_features: Vec::new(),
    })?;
    let call_1 = ServiceCallParams {
        service_id: "idem".into(),
        action: "mutate".into(),
        arguments: to_map(json!({ "item": "alpha" }))?,
        timeout_ms: Some(250),
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: Some("ik_test_1".into()),
        target_host: None,
        approval_token: None,
    };
    let dropped_res = cli1.call("service.call", to_map(serde_json::to_value(&call_1)?)?);
    assert!(
        dropped_res.is_err(),
        "expected timeout/dropped reply on attempt #1, got {dropped_res:?}"
    );
    wait_until(|| effects.load(Ordering::Acquire) == 1)?;

    // 2. Retry #1 on a fresh connection with exact same `ik_test_1` + identical args -> returns
    //    original committed result with `effects == 1` (ZERO duplicate mutation!).
    let mut cli2 = connect_client(&sock, "cli-ac1-2")?;
    let retry_ok = cli2.call("service.call", to_map(serde_json::to_value(&call_1)?)?)?;
    assert_eq!(retry_ok.get("committed"), Some(&json!(true)));
    assert_eq!(retry_ok.get("effects"), Some(&json!(1)));
    assert_eq!(retry_ok.get("item"), Some(&json!("alpha")));
    assert_eq!(effects.load(Ordering::Acquire), 1);

    // 3. Retry #2 reusing `ik_test_1` with ALTERED arguments -> fails closed with `Conflict` and 0 extra effects.
    let conflicting_call = ServiceCallParams {
        arguments: to_map(json!({ "item": "beta-mutated" }))?,
        ..call_1
    };
    let conflict_err = cli2.call(
        "service.call",
        to_map(serde_json::to_value(&conflicting_call)?)?,
    );
    match conflict_err {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Conflict),
        other => return Err(format!("expected Conflict on arg mismatch, got {other:?}").into()),
    }
    assert_eq!(effects.load(Ordering::Acquire), 1);

    stop.store(true, Ordering::Release);
    let _ = worker.join();
    Ok(())
}

/// AC #2: `expected_rev` optimistic concurrency rejects stale writer with `Conflict` + `current_rev`,
/// and product publishes `applied_config_rev` strictly AFTER applying (retaining old rev + surfacing
/// `config_apply_error` on injected reload failure).
#[test]
fn ac2_expected_rev_conflict_and_applied_config_rev_drift() -> TestResult {
    let tmp = TempHubDir::new("ac2")?;
    let sock = tmp.path().join("owod.sock");
    let _server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let ready_bg = Arc::clone(&ready);
    let sock_bg = sock.clone();

    let product = thread::spawn(move || {
        let hello = HelloParams::product("cfgprod", "2.0.0", &["commands", "state.publish"], &[]);
        let reg = RegisterParams {
            service_id: "cfgprod".into(),
            version: "2.0.0".into(),
            pid: std::process::id().max(1),
            host_id: None,
            capabilities: vec!["commands".into(), "state.publish".into()],
            abilities: AbilityManifest {
                commands: vec![sample_command("cfgprod.status", false)],
                ..AbilityManifest::default()
            },
            extra: Map::new(),
        };
        let Ok(mut host) = DaemonHost::connect(
            &sock_bg,
            Duration::from_millis(200),
            &permissive_policy(),
            &hello,
            SyncCursor::new(),
        ) else {
            return;
        };
        if let Ok(cfg) = host.call("config.get", Map::new()) {
            let rev = cfg.get("config_rev").and_then(Value::as_u64).unwrap_or(0);
            let _ = host.publish_config_applied("cfgprod", rev);
        }
        let _ = host.subscribe_events_with_cursor(vec!["config.changed".into()]);
        if host.register(&reg).is_err() {
            return;
        }
        ready_bg.store(true, Ordering::Release);

        while !stop_bg.load(Ordering::Acquire) {
            match host.next_event() {
                Ok(HostEvent::Notify {
                    method,
                    params,
                    sync,
                    ..
                }) => {
                    let is_cfg = method == "config.changed"
                        || (matches!(method.as_str(), "event.emit" | "events.emit")
                            && params.get("topic").and_then(Value::as_str)
                                == Some("config.changed"));
                    if sync == SyncStep::ResyncRequired || is_cfg {
                        if let Ok(cfg) = host.call("config.get", Map::new()) {
                            let rev = cfg.get("config_rev").and_then(Value::as_u64).unwrap_or(0);
                            let bad_biome = cfg
                                .get("config")
                                .and_then(|c| c.get("display.biome"))
                                .and_then(Value::as_str)
                                == Some("inject-apply-fail");
                            if bad_biome {
                                let _ = host.publish_config_apply_error(
                                    "cfgprod",
                                    Some(rev),
                                    "invalid runtime biome pack",
                                );
                            } else {
                                let _ = host.publish_config_applied("cfgprod", rev);
                            }
                        }
                    }
                }
                Ok(HostEvent::Exit(_)) => break,
                Ok(_) => {}
                Err(CtlError::Timeout(_)) => {}
                Err(CtlError::Io { ref source, .. })
                    if matches!(
                        source.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
    });

    wait_until(|| ready.load(Ordering::Acquire))?;

    let mut writer_a = connect_client(&sock, "writer-a")?;
    let mut writer_b = connect_client(&sock, "writer-b")?;

    let initial = writer_a.call("config.get", Map::new())?;
    let rev_r = initial
        .get("config_rev")
        .and_then(Value::as_u64)
        .ok_or("missing config_rev")?;

    // 1. Writer A advances config_rev from R -> R+1 with expected_rev = R.
    let set_a = ConfigSetParams {
        entries: vec![ConfigSetEntry {
            key: "display.biome".into(),
            value: json!("graphite"),
            extra: Map::new(),
        }],
        expected_rev: Some(rev_r),
        ..Default::default()
    };
    let ok_a = writer_a.call("config.set", to_map(serde_json::to_value(&set_a)?)?)?;
    assert_eq!(ok_a.get("config_rev"), Some(&json!(rev_r + 1)));

    // 2. Writer B tries stale expected_rev = R -> fails closed with Conflict carrying current_rev = R+1.
    let set_b = ConfigSetParams {
        entries: vec![ConfigSetEntry {
            key: "display.biome".into(),
            value: json!("paper-light"),
            extra: Map::new(),
        }],
        expected_rev: Some(rev_r),
        ..Default::default()
    };
    match writer_b.call("config.set", to_map(serde_json::to_value(&set_b)?)?) {
        Err(CtlError::Remote(obj)) => {
            assert_eq!(obj.code, ErrorCode::Conflict);
            let current_rev = obj
                .data
                .as_ref()
                .and_then(|d| d.get("current_rev"))
                .and_then(Value::as_u64);
            assert_eq!(current_rev, Some(rev_r + 1));
        }
        other => return Err(format!("expected Conflict with current_rev, got {other:?}").into()),
    }

    // 3. Wait for live product to report applied_config_rev == R + 1 in StateTable.
    let query = to_map(serde_json::to_value(&StateGetParams {
        service_id: Some("cfgprod".into()),
        key: Some("cfgprod.applied_config".into()),
        host_id: None,
    })?)?;
    wait_until(|| {
        writer_a
            .call("state.get", query.clone())
            .ok()
            .and_then(|res| res.get("entries")?.as_array()?.first().cloned())
            .and_then(|e| e.get("payload")?.get("applied_config_rev")?.as_u64())
            == Some(rev_r + 1)
    })?;

    // 4. Inject a runtime apply failure at R + 2: saved config_rev becomes R + 2, while product keeps
    //    applied_config_rev == R + 1 and publishes config_apply_error + failed_config_rev == R + 2.
    let set_fail = ConfigSetParams {
        entries: vec![ConfigSetEntry {
            key: "display.biome".into(),
            value: json!("inject-apply-fail"),
            extra: Map::new(),
        }],
        expected_rev: Some(rev_r + 1),
        ..Default::default()
    };
    let ok_fail = writer_a.call("config.set", to_map(serde_json::to_value(&set_fail)?)?)?;
    assert_eq!(ok_fail.get("config_rev"), Some(&json!(rev_r + 2)));

    wait_until(|| {
        writer_a
            .call("state.get", query.clone())
            .ok()
            .and_then(|res| res.get("entries")?.as_array()?.first().cloned())
            .and_then(|e| e.get("payload")?.get("config_apply_error")?.as_str().map(str::to_owned))
            .is_some()
    })?;
    let drift = writer_a.call("state.get", query)?;
    let payload = &drift["entries"][0]["payload"];
    assert_eq!(payload["applied_config_rev"], json!(rev_r + 1));
    assert_eq!(payload["failed_config_rev"], json!(rev_r + 2));
    assert!(
        payload["config_apply_error"]
            .as_str()
            .is_some_and(|s| s.contains("invalid runtime biome pack"))
    );

    stop.store(true, Ordering::Release);
    let _ = product.join();
    Ok(())
}

/// AC #3: `DaemonHost` detects `event.lagged` / ring overflow and `hub_epoch` rollover across
/// hub restart, performs full `state.watch(since_seq: None)` + `config.get` resync, and converges
/// both local state and `applied_config_rev`.
#[test]
fn ac3_sync_cursor_lagged_and_hub_epoch_rollover_resync() -> TestResult {
    let tmp = TempHubDir::new("ac3")?;
    let sock = tmp.path().join("owod.sock");

    let mut cfg1 = HubConfig::in_dir(tmp.path());
    cfg1.server.hub_epoch = 100;
    let mut server1 = HubServer::bind(&sock, MicrokernelHub::open(cfg1)?)?;

    // Publisher writes state & config on epoch 100.
    let mut pub_host = DaemonHost::connect_and_register(
        &sock,
        Duration::from_secs(2),
        &permissive_policy(),
        &HelloParams::product("pub", "2.0.0", &["commands", "state.publish"], &[]),
        &RegisterParams {
            service_id: "pub".into(),
            version: "2.0.0".into(),
            pid: std::process::id().max(1),
            host_id: None,
            capabilities: vec!["commands".into(), "state.publish".into()],
            abilities: AbilityManifest::default(),
            extra: Map::new(),
        },
        SyncCursor::new(),
    )?;
    pub_host.send_notify(
        "state.publish",
        to_map(serde_json::to_value(&StatePublishParams {
            service_id: "pub".into(),
            key: "pub.v".into(),
            summary_state: None,
            payload: to_map(json!({ "step": 1 }))?,
            host_id: None,
        })?)?,
    )?;

    // Subscriber connects via DaemonHost and watches state + subscribes to events with cursor.
    let mut sub_host = DaemonHost::connect(
        &sock,
        Duration::from_secs(2),
        &permissive_policy(),
        &HelloParams::product("sub", "2.0.0", &["commands", "state.publish"], &[]),
        SyncCursor::new(),
    )?;
    assert_eq!(sub_host.cursor().hub_epoch(), Some(100));
    let watch1 = sub_host.watch_state_with_cursor(Some("pub".into()), None, None)?;
    assert!(!watch1.resync_required);
    let _ = sub_host.subscribe_events_with_cursor(vec!["pub.tick".into(), "config.changed".into()])?;

    // Emit one event and observe it so SyncCursor advances to `(hub_epoch=100, seq=S)`.
    pub_host.send_notify(
        "events.emit",
        to_map(json!({
            "topic": "pub.tick",
            "source_service": "pub",
            "payload": { "n": 0 }
        }))?,
    )?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while sub_host.cursor().last_seen_seq().is_none() && Instant::now() < deadline {
        let _ = sub_host.next_event()?;
    }
    let cursor_before_gap = sub_host.into_cursor();
    assert_eq!(cursor_before_gap.hub_epoch(), Some(100));
    assert!(cursor_before_gap.last_seen_seq().is_some());

    // Overflow owod's 512-entry replay ring while subscriber is offline and mutate StateTable.
    for i in 1..=600u64 {
        pub_host.send_notify(
            "events.emit",
            to_map(json!({
                "topic": "pub.tick",
                "source_service": "pub",
                "payload": { "n": i }
            }))?,
        )?;
    }
    pub_host.send_notify(
        "state.publish",
        to_map(serde_json::to_value(&StatePublishParams {
            service_id: "pub".into(),
            key: "pub.v".into(),
            summary_state: None,
            payload: to_map(json!({ "step": 2 }))?,
            host_id: None,
        })?)?,
    )?;
    // Fence to guarantee the hub reactor processed all 600 emits + state.publish.
    let _ = pub_host.call("service.health", Map::new())?;

    // Reconnect on same epoch 100 with stale `since_seq`: `events.subscribe` MUST return
    // `resync_required: true`, setting `cursor.needs_resync()`, and `resync_state_and_config`
    // converges `pub.v` to `step == 2`.
    let mut sub_host_gap = DaemonHost::connect(
        &sock,
        Duration::from_secs(2),
        &permissive_policy(),
        &HelloParams::product("sub", "2.0.0", &["commands", "state.publish"], &[]),
        cursor_before_gap,
    )?;
    let sub_outcome = sub_host_gap
        .subscribe_events_with_cursor(vec!["pub.tick".into(), "config.changed".into()])?;
    assert!(
        sub_outcome.resync_required,
        "expected replay-ring overflow to return resync_required: true"
    );
    assert!(sub_host_gap.cursor().needs_resync());

    // Also prove explicit `event.lagged` notification forces `SyncStep::ResyncRequired` without
    // advancing `last_seen_seq`, then `resync_state_and_config` clears it and converges state.
    let lagged_step = sub_host_gap.cursor_mut().observe_notify(
        "event.lagged",
        Some(999_999),
        &to_map(json!({ "dropped_count": 64, "next_seq": 650, "hub_epoch": 100 }))?,
    );
    assert_eq!(lagged_step, SyncStep::ResyncRequired);
    assert!(sub_host_gap.cursor().needs_resync());

    let resynced = sub_host_gap.resync_state_and_config(&[(Some("pub".into()), None)])?;
    assert!(!sub_host_gap.cursor().needs_resync());
    assert!(
        resynced
            .state_entries
            .iter()
            .any(|e| e.key == "pub.v" && e.payload.get("step") == Some(&json!(2)))
    );
    let saved_cursor = sub_host_gap.into_cursor();
    assert_eq!(saved_cursor.hub_epoch(), Some(100));
    assert!(saved_cursor.last_seen_seq().is_some());

    // Restart hub on epoch 101 while advancing config_kv and StateTable.
    drop(pub_host);
    server1.stop();
    drop(server1);

    let mut cfg2 = HubConfig::in_dir(tmp.path());
    cfg2.server.hub_epoch = 101;
    let _server2 = HubServer::bind(&sock, MicrokernelHub::open(cfg2)?)?;

    let mut admin = connect_client(&sock, "admin-ac3")?;
    let set_res = admin.call(
        "config.set",
        to_map(serde_json::to_value(&ConfigSetParams {
            entries: vec![ConfigSetEntry {
                key: "display.biome".into(),
                value: json!("nord-clean"),
                extra: Map::new(),
            }],
            ..Default::default()
        })?)?,
    )?;
    let expected_rev = set_res
        .get("config_rev")
        .and_then(Value::as_u64)
        .ok_or("missing config_rev")?;

    // Reconnect subscriber carrying `saved_cursor` from epoch 100 -> must flag ResyncRequired on epoch 101!
    let mut sub_host2 = DaemonHost::connect(
        &sock,
        Duration::from_secs(2),
        &permissive_policy(),
        &HelloParams::product("sub", "2.0.0", &["commands", "state.publish"], &[]),
        saved_cursor,
    )?;
    assert_eq!(sub_host2.cursor().hub_epoch(), Some(101));
    assert!(sub_host2.cursor().needs_resync());
    assert_eq!(sub_host2.cursor().since_seq_for_epoch(Some(101)), None);

    let full = sub_host2.resync_state_and_config(&[(None, None)])?;
    assert!(!sub_host2.cursor().needs_resync());
    assert_eq!(full.config_rev, Some(expected_rev));
    assert_eq!(
        full.config
            .as_ref()
            .and_then(|c| c.get("display.biome"))
            .and_then(Value::as_str),
        Some("nord-clean")
    );
    Ok(())
}

/// AC #4: Unadvertised action fails closed with `MethodNotFound`; missing/pending/expired/forged/
/// mismatched-args/mismatched-caller/replayed `approval_token` fails closed with `effects == 0`;
/// valid single-use token succeeds once, stamps verified `caller_pid`/`caller_service_id`/`caller_role`,
/// and fails closed on replay; privileged `config.set` enforces the same single-use binding.
#[test]
fn ac4_advertised_ability_gating_caller_stamping_and_single_use_approvals() -> TestResult {
    let tmp = TempHubDir::new("ac4")?;
    let sock = tmp.path().join("owod.sock");
    let approvals_dir = tmp.path().join("approvals");
    let _server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let owner_calls = Arc::new(AtomicUsize::new(0));
    type StampedCaller = Arc<Mutex<Option<(Option<i32>, Option<String>, Option<PeerRole>)>>>;
    let observed_caller: StampedCaller = Arc::new(Mutex::new(None));

    let stop_bg = Arc::clone(&stop);
    let ready_bg = Arc::clone(&ready);
    let calls_bg = Arc::clone(&owner_calls);
    let caller_bg = Arc::clone(&observed_caller);
    let sock_bg = sock.clone();

    let worker = thread::spawn(move || {
        let hello = HelloParams::product("vault", "2.0.0", &["commands"], &[]);
        let reg = RegisterParams {
            service_id: "vault".into(),
            version: "2.0.0".into(),
            pid: std::process::id().max(1),
            host_id: None,
            capabilities: vec!["commands".into()],
            abilities: AbilityManifest {
                commands: vec![
                    sample_command("vault.allowed_op", true),
                    sample_command("vault.open_op", false),
                ],
                ..AbilityManifest::default()
            },
            extra: Map::new(),
        };
        let Ok(mut host) = DaemonHost::connect_and_register(
            &sock_bg,
            Duration::from_millis(200),
            &permissive_policy(),
            &hello,
            &reg,
            SyncCursor::new(),
        ) else {
            return;
        };
        ready_bg.store(true, Ordering::Release);
        while !stop_bg.load(Ordering::Acquire) {
            match host.next_event() {
                Ok(HostEvent::Request { id, method, params }) if method == "service.call" => {
                    let res = host.dispatch_service_call(params, |call| {
                        calls_bg.fetch_add(1, Ordering::AcqRel);
                        if let Ok(mut guard) = caller_bg.lock() {
                            *guard = Some((
                                call.caller_pid,
                                call.caller_service_id.clone(),
                                call.caller_role,
                            ));
                        }
                        let mut out = Map::new();
                        out.insert("ok".into(), Value::Bool(true));
                        out.insert("action".into(), Value::String(call.action.clone()));
                        Ok(out)
                    });
                    match res {
                        Ok(ok) => {
                            let _ = host.reply_ok(id, ok);
                        }
                        Err(err) => {
                            let _ = host.reply_err(id, err);
                        }
                    }
                }
                Ok(HostEvent::Exit(_)) => break,
                Ok(_) => {}
                Err(CtlError::Timeout(_)) => {}
                Err(CtlError::Io { ref source, .. })
                    if matches!(
                        source.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
    });

    wait_until(|| ready.load(Ordering::Acquire))?;

    let mut cli = connect_client(&sock, "cli-ac4")?;
    let mut prod_caller = connect_product_client(&sock, "macros")?;

    // (a) Unadvertised `secret_backdoor` MUST fail closed at owod with MethodNotFound (0 owner calls).
    let backdoor_call = ServiceCallParams {
        service_id: "vault".into(),
        action: "secret_backdoor".into(),
        arguments: Map::new(),
        timeout_ms: None,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };
    match cli.call(
        "service.call",
        to_map(serde_json::to_value(&backdoor_call)?)?,
    ) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::MethodNotFound),
        other => return Err(format!("expected MethodNotFound, got {other:?}").into()),
    }
    assert_eq!(owner_calls.load(Ordering::Acquire), 0);

    // (b1) `allowed_op` with NO token -> ApprovalRequired + minted pending apr_..., 0 owner calls.
    let args_x = to_map(json!({ "target": "x" }))?;
    let args_y = to_map(json!({ "target": "y" }))?;
    let op_x = ServiceCallParams {
        service_id: "vault".into(),
        action: "allowed_op".into(),
        arguments: args_x.clone(),
        timeout_ms: None,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };
    let minted_apr = match cli.call("service.call", to_map(serde_json::to_value(&op_x)?)?) {
        Err(CtlError::Remote(obj)) => {
            assert_eq!(obj.code, ErrorCode::ApprovalRequired);
            obj.approval_id.ok_or("missing approval_id")?
        }
        other => return Err(format!("expected ApprovalRequired, got {other:?}").into()),
    };
    assert_eq!(owner_calls.load(Ordering::Acquire), 0);

    // (b2) Trying to use the STILL-PENDING token without owner approval fails closed.
    let op_x_pending = ServiceCallParams {
        approval_token: Some(minted_apr.clone()),
        ..op_x.clone()
    };
    match cli.call(
        "service.call",
        to_map(serde_json::to_value(&op_x_pending)?)?,
    ) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::ApprovalRequired),
        other => return Err(format!("expected pending ApprovalRequired, got {other:?}").into()),
    }
    assert_eq!(owner_calls.load(Ordering::Acquire), 0);

    // (b3) Expired approved token fails closed with Forbidden (0 owner calls).
    let expired_id = "apr_11111111111111111111111111111111".to_owned();
    let _ = write_approval_record(
        &approvals_dir,
        &ApprovalRecord {
            approval_id: expired_id.clone(),
            status: ApprovalStatus::Approved,
            caller_role: PeerRole::Client,
            caller_service_id: None,
            caller_pid: Some(std::process::id() as i32),
            target_service: "vault".into(),
            action_or_keys: "allowed_op".into(),
            canonical_args_digest: canonical_args_digest(&args_x),
            created_at_unix_ms: 1,
            expires_at_unix_ms: 2,
        },
    )?;
    let op_x_expired = ServiceCallParams {
        approval_token: Some(expired_id),
        ..op_x.clone()
    };
    match cli.call(
        "service.call",
        to_map(serde_json::to_value(&op_x_expired)?)?,
    ) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Forbidden),
        other => return Err(format!("expected Forbidden on expired token, got {other:?}").into()),
    }
    assert_eq!(owner_calls.load(Ordering::Acquire), 0);

    // Approve `minted_apr` (bound to args_x and Client caller).
    let _ = approve_pending_record(&approvals_dir, &minted_apr, Some(true))?;

    // (b4) Replaying `minted_apr` against DIFFERENT arguments (`args_y`) fails closed with Forbidden!
    let op_y_confused = ServiceCallParams {
        arguments: args_y,
        approval_token: Some(minted_apr.clone()),
        ..op_x.clone()
    };
    match cli.call(
        "service.call",
        to_map(serde_json::to_value(&op_y_confused)?)?,
    ) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Forbidden),
        other => {
            return Err(format!("expected Forbidden on arg mismatch, got {other:?}").into());
        }
    }
    assert_eq!(owner_calls.load(Ordering::Acquire), 0);

    // (b5) Different caller (`PeerRole::Product`, `service_id="macros"`) trying to spend Client's token fails closed!
    match prod_caller.call(
        "service.call",
        to_map(serde_json::to_value(&op_x_pending)?)?,
    ) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Forbidden),
        other => {
            return Err(format!("expected Forbidden on caller mismatch, got {other:?}").into());
        }
    }
    assert_eq!(owner_calls.load(Ordering::Acquire), 0);

    // (b6) Valid single-use token succeeds ONCE and stamps verified caller_pid / caller_role / caller_service_id!
    let ok = cli.call(
        "service.call",
        to_map(serde_json::to_value(&op_x_pending)?)?,
    )?;
    assert_eq!(ok.get("ok"), Some(&json!(true)));
    assert_eq!(owner_calls.load(Ordering::Acquire), 1);
    let stamped = observed_caller
        .lock()
        .map_err(|_| "lock")?
        .clone()
        .ok_or("missing observed_caller")?;
    assert_eq!(stamped, (Some(std::process::id() as i32), None, Some(PeerRole::Client)));

    // (b7) Replaying the consumed single-use token fails closed with Forbidden (still 1 owner call)!
    match cli.call(
        "service.call",
        to_map(serde_json::to_value(&op_x_pending)?)?,
    ) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Forbidden),
        other => return Err(format!("expected Forbidden on replay, got {other:?}").into()),
    }
    assert_eq!(owner_calls.load(Ordering::Acquire), 1);

    // (c) Non-approval product-to-product `open_op` STILL stamps uniform caller_pid, caller_service_id, caller_role!
    let open_call = ServiceCallParams {
        service_id: "vault".into(),
        action: "open_op".into(),
        arguments: Map::new(),
        timeout_ms: None,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };
    let open_ok = prod_caller.call("service.call", to_map(serde_json::to_value(&open_call)?)?)?;
    assert_eq!(open_ok.get("ok"), Some(&json!(true)));
    let prod_stamped = observed_caller
        .lock()
        .map_err(|_| "lock")?
        .clone()
        .ok_or("missing prod_stamped")?;
    assert_eq!(
        prod_stamped,
        (
            Some(std::process::id() as i32),
            Some("macros".to_owned()),
            Some(PeerRole::Product)
        )
    );

    // (d) Privileged `config.set` (`security.lockdown`) enforces single-use approval binding!
    let priv_entries = vec![ConfigSetEntry {
        key: "security.lockdown".into(),
        value: json!(true),
        extra: Map::new(),
    }];
    let cfg_unapproved = ConfigSetParams {
        entries: priv_entries.clone(),
        ..Default::default()
    };
    let cfg_apr = match cli.call(
        "config.set",
        to_map(serde_json::to_value(&cfg_unapproved)?)?,
    ) {
        Err(CtlError::Remote(obj)) => {
            assert_eq!(obj.code, ErrorCode::ApprovalRequired);
            obj.approval_id.ok_or("missing config approval_id")?
        }
        other => return Err(format!("expected ApprovalRequired on security.*, got {other:?}").into()),
    };
    let _ = approve_pending_record(&approvals_dir, &cfg_apr, Some(true))?;

    // Mismatched config value under the same approval token fails closed.
    let cfg_mismatched = ConfigSetParams {
        entries: vec![ConfigSetEntry {
            key: "security.lockdown".into(),
            value: json!(false),
            extra: Map::new(),
        }],
        approval_token: Some(cfg_apr.clone()),
        ..Default::default()
    };
    match cli.call(
        "config.set",
        to_map(serde_json::to_value(&cfg_mismatched)?)?,
    ) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Forbidden),
        other => return Err(format!("expected Forbidden on config arg mismatch, got {other:?}").into()),
    }

    // Matching config.set succeeds ONCE, then replay fails closed!
    let cfg_approved = ConfigSetParams {
        entries: priv_entries.clone(),
        approval_token: Some(cfg_apr.clone()),
        ..Default::default()
    };
    let cfg_ok = cli.call("config.set", to_map(serde_json::to_value(&cfg_approved)?)?)?;
    assert_eq!(cfg_ok["changed_keys"], json!(["security.lockdown"]));

    match cli.call("config.set", to_map(serde_json::to_value(&cfg_approved)?)?) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Forbidden),
        other => return Err(format!("expected Forbidden on config token replay, got {other:?}").into()),
    }

    // Sanity check canonical_config_entries_binding matches on a fresh grant.
    let (keys_csv, cfg_digest) = canonical_config_entries_binding(&priv_entries);
    assert_eq!(keys_csv, "security.lockdown");
    assert_eq!(cfg_digest.len(), 64);
    assert!(now_unix_ms() > 0);

    stop.store(true, Ordering::Release);
    let _ = worker.join();
    Ok(())
}

/// F-01 / F-04 (`PROG-100`): `config.import_batch` and `config.undo` on privileged keys enforce
/// Pillar 5 approval, and neither `dry_run: true` nor stale `expected_rev` `Conflict` consumes a
/// valid single-use approval token.
#[test]
fn ratchet_config_import_batch_and_undo_require_approval_and_dry_run_or_conflict_never_consumes()
-> TestResult {
    let tmp = TempHubDir::new("ratchet-cfg")?;
    let sock = tmp.path().join("owod.sock");
    let approvals_dir = tmp.path().join("approvals");
    let _server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

    let mut cli = connect_client(&sock, "cli-ratchet-cfg")?;
    let initial_rev = cli
        .call("config.get", Map::new())?
        .get("config_rev")
        .and_then(Value::as_u64)
        .ok_or("missing initial config_rev")?;

    let import_req = |expected_rev: Option<u64>, dry_run: bool, token: Option<&str>| -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(
            "entries".into(),
            json!([{ "key": "security.lockdown", "value": true }]),
        );
        if let Some(r) = expected_rev {
            m.insert("expected_rev".into(), Value::from(r));
        }
        m.insert("dry_run".into(), Value::Bool(dry_run));
        if let Some(t) = token {
            m.insert("approval_token".into(), Value::String(t.to_owned()));
        }
        m
    };

    // 1. Unapproved config.import_batch on security.* fails closed with ApprovalRequired.
    let apr_id = match cli.call("config.import_batch", import_req(Some(initial_rev), false, None)) {
        Err(CtlError::Remote(obj)) => {
            assert_eq!(obj.code, ErrorCode::ApprovalRequired);
            obj.approval_id.ok_or("missing import_batch approval_id")?
        }
        other => return Err(format!("expected ApprovalRequired, got {other:?}").into()),
    };
    let _ = approve_pending_record(&approvals_dir, &apr_id, Some(true))?;

    // 2. dry_run: true with the approved token MUST succeed without writing or consuming the token.
    let dry = cli.call(
        "config.import_batch",
        import_req(Some(initial_rev), true, Some(&apr_id)),
    )?;
    assert_eq!(dry.get("dry_run"), Some(&json!(true)));
    assert_eq!(dry.get("config_rev"), Some(&json!(initial_rev)));

    // 3. Stale expected_rev with the same approved token MUST return Conflict without consuming it.
    match cli.call(
        "config.import_batch",
        import_req(Some(initial_rev + 99), false, Some(&apr_id)),
    ) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Conflict),
        other => return Err(format!("expected Conflict on stale rev, got {other:?}").into()),
    }

    // 4. Real commit with fresh expected_rev + the SAME unconsumed token MUST succeed ONCE.
    let committed = cli.call(
        "config.import_batch",
        import_req(Some(initial_rev), false, Some(&apr_id)),
    )?;
    let committed_rev = committed
        .get("config_rev")
        .and_then(Value::as_u64)
        .ok_or("missing committed config_rev")?;
    assert_eq!(committed_rev, initial_rev + 1);

    // 5. Replay of the now-consumed token MUST fail closed with Forbidden.
    match cli.call(
        "config.import_batch",
        import_req(Some(committed_rev), false, Some(&apr_id)),
    ) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Forbidden),
        other => return Err(format!("expected Forbidden on replay, got {other:?}").into()),
    }

    // 6. Unapproved config.undo reverting the privileged rev MUST fail closed with ApprovalRequired.
    let mut undo_req = Map::new();
    undo_req.insert("rev".into(), Value::from(committed_rev));
    let undo_apr = match cli.call("config.undo", undo_req.clone()) {
        Err(CtlError::Remote(obj)) => {
            assert_eq!(obj.code, ErrorCode::ApprovalRequired);
            obj.approval_id.ok_or("missing undo approval_id")?
        }
        other => return Err(format!("expected ApprovalRequired on config.undo, got {other:?}").into()),
    };
    let _ = approve_pending_record(&approvals_dir, &undo_apr, Some(true))?;
    undo_req.insert("approval_token".into(), Value::String(undo_apr));
    let undone = cli.call("config.undo", undo_req)?;
    assert_eq!(undone["changed_keys"], json!(["security.lockdown"]));
    Ok(())
}

/// F-02 / F-14 / BR-08 (`PROG-100`): expired and cross-caller Pending tokens fail closed with
/// `Forbidden`, expired on-disk files are unlinked on prune, and an unwritable `approvals_dir`
/// fails closed on `consume` with `effects == 0`.
#[test]
fn ratchet_readonly_approvals_dir_fails_closed_and_pending_expiry_binding_returns_forbidden()
-> TestResult {
    let tmp = TempHubDir::new("ratchet-apr")?;
    let sock = tmp.path().join("owod.sock");
    let approvals_dir = tmp.path().join("approvals");
    let _server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let owner_calls = Arc::new(AtomicUsize::new(0));
    let stop_bg = Arc::clone(&stop);
    let ready_bg = Arc::clone(&ready);
    let calls_bg = Arc::clone(&owner_calls);
    let sock_bg = sock.clone();

    let worker = thread::spawn(move || {
        let hello = HelloParams::product("sec", "2.0.0", &["commands"], &[]);
        let reg = RegisterParams {
            service_id: "sec".into(),
            version: "2.0.0".into(),
            pid: std::process::id().max(1),
            host_id: None,
            capabilities: vec!["commands".into()],
            abilities: AbilityManifest {
                commands: vec![sample_command("sec.danger", true)],
                ..AbilityManifest::default()
            },
            extra: Map::new(),
        };
        let Ok(mut host) = DaemonHost::connect_and_register(
            &sock_bg,
            Duration::from_millis(200),
            &permissive_policy(),
            &hello,
            &reg,
            SyncCursor::new(),
        ) else {
            return;
        };
        ready_bg.store(true, Ordering::Release);
        while !stop_bg.load(Ordering::Acquire) {
            match host.next_event() {
                Ok(HostEvent::Request { id, method, params }) if method == "service.call" => {
                    let res = host.dispatch_service_call(params, |_call| {
                        calls_bg.fetch_add(1, Ordering::AcqRel);
                        let mut out = Map::new();
                        out.insert("ok".into(), Value::Bool(true));
                        Ok(out)
                    });
                    match res {
                        Ok(ok) => {
                            let _ = host.reply_ok(id, ok);
                        }
                        Err(err) => {
                            let _ = host.reply_err(id, err);
                        }
                    }
                }
                Ok(HostEvent::Exit(_)) => break,
                Ok(_) => {}
                Err(CtlError::Timeout(_)) => {}
                Err(CtlError::Io { ref source, .. })
                    if matches!(
                        source.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
    });
    wait_until(|| ready.load(Ordering::Acquire))?;

    let mut cli = connect_client(&sock, "cli-ratchet-apr")?;
    let mut prod = connect_product_client(&sock, "otherprod")?;

    let danger = ServiceCallParams {
        service_id: "sec".into(),
        action: "danger".into(),
        arguments: to_map(json!({ "n": 1 }))?,
        timeout_ms: None,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };

    // 1. Expired Pending record MUST return Forbidden (never ApprovalRequired) and be unlinked.
    let expired_pending = "apr_22222222222222222222222222222222".to_owned();
    let expired_path = write_approval_record(
        &approvals_dir,
        &ApprovalRecord {
            approval_id: expired_pending.clone(),
            status: ApprovalStatus::Pending,
            caller_role: PeerRole::Client,
            caller_service_id: None,
            caller_pid: Some(std::process::id() as i32),
            target_service: "sec".into(),
            action_or_keys: "danger".into(),
            canonical_args_digest: canonical_args_digest(&danger.arguments),
            created_at_unix_ms: 1,
            expires_at_unix_ms: 2,
        },
    )?;
    assert!(expired_path.exists());
    let mut expired_call = danger.clone();
    expired_call.approval_token = Some(expired_pending);
    match cli.call(
        "service.call",
        to_map(serde_json::to_value(&expired_call)?)?,
    ) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Forbidden),
        other => return Err(format!("expected Forbidden on expired pending, got {other:?}").into()),
    }
    assert!(
        !expired_path.exists(),
        "expired approval record file should be unlinked from disk"
    );

    // 2. Cross-caller Pending token MUST return Forbidden (not ApprovalRequired).
    let pending_id = match cli.call("service.call", to_map(serde_json::to_value(&danger)?)?) {
        Err(CtlError::Remote(obj)) => {
            assert_eq!(obj.code, ErrorCode::ApprovalRequired);
            obj.approval_id.ok_or("missing pending_id")?
        }
        other => return Err(format!("expected ApprovalRequired, got {other:?}").into()),
    };
    let mut with_pending = danger.clone();
    with_pending.approval_token = Some(pending_id.clone());
    match prod.call(
        "service.call",
        to_map(serde_json::to_value(&with_pending)?)?,
    ) {
        Err(CtlError::Remote(obj)) => assert_eq!(obj.code, ErrorCode::Forbidden),
        other => {
            return Err(format!("expected Forbidden on cross-caller pending, got {other:?}").into());
        }
    }

    // 3. Read-only approvals_dir after approval MUST fail closed on consume with 0 side effects.
    let _ = approve_pending_record(&approvals_dir, &pending_id, Some(true))?;
    fs::set_permissions(&approvals_dir, fs::Permissions::from_mode(0o500))?;
    let ro_res = cli.call(
        "service.call",
        to_map(serde_json::to_value(&with_pending)?)?,
    );
    // Restore 0o700 immediately so cleanup always succeeds.
    let _ = fs::set_permissions(&approvals_dir, fs::Permissions::from_mode(0o700));
    assert!(
        ro_res.is_err(),
        "unwritable approvals_dir must fail closed on consume, got {ro_res:?}"
    );
    assert_eq!(owner_calls.load(Ordering::Acquire), 0);

    stop.store(true, Ordering::Release);
    let _ = worker.join();
    Ok(())
}

/// BR-01 / BR-07 (`PROG-100`): a legacy product session that omits `FEATURE_CALLER_IDENTITY`
/// receives zero `caller_*` fields so strict `ServiceCallParams` (`deny_unknown_fields`) decodes
/// cleanly, and non-`requires_approval` calls pass explicit `approval_token` through untouched.
#[test]
fn ratchet_legacy_peer_without_caller_identity_and_non_approval_token_passthrough() -> TestResult {
    let tmp = TempHubDir::new("ratchet-legacy")?;
    let sock = tmp.path().join("owod.sock");
    let _server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

    let stop = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(false));
    let received_token: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let stop_bg = Arc::clone(&stop);
    let ready_bg = Arc::clone(&ready);
    let tok_bg = Arc::clone(&received_token);
    let sock_bg = sock.clone();

    let legacy_worker = thread::spawn(move || {
        let hello = HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Product,
            client: ClientIdentity {
                service_id: Some("legacymcp".into()),
                version: "1.9.0".into(),
                pid: std::process::id().max(1),
                instance_id: "legacymcp-1".into(),
            },
            capabilities: vec!["commands".into()],
            // Explicitly omit FEATURE_CALLER_IDENTITY to simulate un-upgraded owo-harness-mcp.
            features: Vec::new(),
            required_features: Vec::new(),
        };
        let reg = RegisterParams {
            service_id: "legacymcp".into(),
            version: "1.9.0".into(),
            pid: std::process::id().max(1),
            host_id: None,
            capabilities: vec!["commands".into()],
            abilities: AbilityManifest {
                commands: vec![sample_command("legacymcp.prompt_tool", false)],
                ..AbilityManifest::default()
            },
            extra: Map::new(),
        };
        let Ok(mut host) = DaemonHost::connect_and_register(
            &sock_bg,
            Duration::from_millis(200),
            &permissive_policy(),
            &hello,
            &reg,
            SyncCursor::new(),
        ) else {
            return;
        };
        ready_bg.store(true, Ordering::Release);
        while !stop_bg.load(Ordering::Acquire) {
            match host.next_event() {
                Ok(HostEvent::Request { id, method, params }) if method == "service.call" => {
                    // MUST deserialize cleanly into strict `#[serde(deny_unknown_fields)]` ServiceCallParams!
                    match serde_json::from_value::<ServiceCallParams>(Value::Object(params)) {
                        Ok(strict) => {
                            if let Ok(mut guard) = tok_bg.lock() {
                                *guard = strict.approval_token.clone();
                            }
                            let mut out = Map::new();
                            out.insert("strict_ok".into(), Value::Bool(true));
                            let _ = host.reply_ok(id, out);
                        }
                        Err(e) => {
                            let _ = host.reply_err(
                                id,
                                owo_ctl::ErrorObject::new(
                                    ErrorCode::InvalidParams,
                                    format!("strict decode failed: {e}"),
                                ),
                            );
                        }
                    }
                }
                Ok(HostEvent::Exit(_)) => break,
                Ok(_) => {}
                Err(CtlError::Timeout(_)) => {}
                Err(CtlError::Io { ref source, .. })
                    if matches!(
                        source.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
    });
    wait_until(|| ready.load(Ordering::Acquire))?;

    let mut cli = connect_client(&sock, "cli-legacy")?;
    let call = ServiceCallParams {
        service_id: "legacymcp".into(),
        action: "prompt_tool".into(),
        arguments: to_map(json!({ "q": "hello" }))?,
        timeout_ms: None,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: Some("apr_0123456789abcdef0123456789abcdef".into()),
    };
    let ok = cli.call("service.call", to_map(serde_json::to_value(&call)?)?)?;
    assert_eq!(ok.get("strict_ok"), Some(&json!(true)));
    assert_eq!(
        received_token.lock().map_err(|_| "lock")?.as_deref(),
        Some("apr_0123456789abcdef0123456789abcdef")
    );

    stop.store(true, Ordering::Release);
    let _ = legacy_worker.join();
    Ok(())
}

/// F-05 / F-07 (`PROG-100`): `events.subscribe` replays in-window missed `config.changed` events
/// through `DaemonHost::next_event()`, and preserving `IdempotencyTable` across owner reconnect
/// guarantees `effects == 1` on retry.
#[test]
fn ratchet_replayed_events_delivered_and_owner_reconnect_preserves_idempotency() -> TestResult {
    let tmp = TempHubDir::new("ratchet-replay")?;
    let sock = tmp.path().join("owod.sock");
    let _server = HubServer::bind(&sock, MicrokernelHub::open(HubConfig::in_dir(tmp.path()))?)?;

    // Part A: in-window missed config.changed is delivered on reconnect via subscribe_events_with_cursor.
    let hello_sub = HelloParams::product("subr", "2.0.0", &["commands"], &[]);
    let mut sub1 = DaemonHost::connect(
        &sock,
        Duration::from_millis(500),
        &permissive_policy(),
        &hello_sub,
        SyncCursor::new(),
    )?;
    let _ = sub1.subscribe_events_with_cursor(vec!["config.changed".into()])?;
    let mut admin = connect_client(&sock, "admin-replay")?;
    let _ = admin.call(
        "config.set",
        to_map(serde_json::to_value(&ConfigSetParams {
            entries: vec![ConfigSetEntry {
                key: "display.biome".into(),
                value: json!("graphite"),
                extra: Map::new(),
            }],
            ..Default::default()
        })?)?,
    )?;
    // Observe first config.changed so cursor has a valid seq.
    let mut saw_first = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !saw_first && Instant::now() < deadline {
        if let Ok(HostEvent::Notify { method, params, .. }) = sub1.next_event() {
            if owo_ctl::extract_config_changed_payload(&method, &params).is_some() {
                saw_first = true;
            }
        }
    }
    assert!(saw_first, "expected initial config.changed");
    let saved_cursor = sub1.into_cursor();

    // While disconnected, emit a second config.changed within the 512-item replay ring.
    let set2 = admin.call(
        "config.set",
        to_map(serde_json::to_value(&ConfigSetParams {
            entries: vec![ConfigSetEntry {
                key: "display.biome".into(),
                value: json!("paper-light"),
                extra: Map::new(),
            }],
            ..Default::default()
        })?)?,
    )?;
    let rev2 = set2
        .get("config_rev")
        .and_then(Value::as_u64)
        .ok_or("missing rev2")?;

    // Reconnect with preserved SyncCursor and subscribe -> replayed config.changed MUST arrive!
    let mut sub2 = DaemonHost::connect(
        &sock,
        Duration::from_millis(500),
        &permissive_policy(),
        &hello_sub,
        saved_cursor,
    )?;
    let sub_out = sub2.subscribe_events_with_cursor(vec!["config.changed".into()])?;
    assert!(!sub_out.resync_required);
    let mut replayed_rev = None;
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while replayed_rev.is_none() && Instant::now() < deadline2 {
        if let Ok(HostEvent::Notify { method, params, .. }) = sub2.next_event() {
            if let Some(payload) = owo_ctl::extract_config_changed_payload(&method, &params) {
                replayed_rev = payload.get("config_rev").and_then(Value::as_u64);
            }
        }
    }
    assert_eq!(replayed_rev, Some(rev2));

    // Part B: preserving IdempotencyTable across owner reconnect deduplicates retries (effects == 1).
    let hello_own = HelloParams::product("recon", "2.0.0", &["commands"], &[]);
    let reg_own = RegisterParams {
        service_id: "recon".into(),
        version: "2.0.0".into(),
        pid: std::process::id().max(1),
        host_id: None,
        capabilities: vec!["commands".into()],
        abilities: AbilityManifest {
            commands: vec![sample_command("recon.do", false)],
            ..AbilityManifest::default()
        },
        extra: Map::new(),
    };
    let effects = Arc::new(AtomicUsize::new(0));
    let effects_bg = Arc::clone(&effects);
    let ready1 = Arc::new(AtomicBool::new(false));
    let ready2 = Arc::new(AtomicBool::new(false));
    let ready1_bg = Arc::clone(&ready1);
    let ready2_bg = Arc::clone(&ready2);
    let sock_bg = sock.clone();

    let owner = thread::spawn(move || {
        // Session 1: handle first call, then disconnect while keeping IdempotencyTable.
        let Ok(mut host1) = DaemonHost::connect_and_register(
            &sock_bg,
            Duration::from_millis(200),
            &permissive_policy(),
            &hello_own,
            &reg_own,
            SyncCursor::new(),
        ) else {
            return;
        };
        ready1_bg.store(true, Ordering::Release);
        let mut handled_one = false;
        while !handled_one {
            if let Ok(HostEvent::Request { id, method, params }) = host1.next_event() {
                if method == "service.call" {
                    let res = host1.dispatch_service_call(params, |_c| {
                        let n = effects_bg.fetch_add(1, Ordering::AcqRel) + 1;
                        let mut out = Map::new();
                        out.insert("n".into(), Value::from(n as u64));
                        Ok(out)
                    });
                    match res {
                        Ok(ok) => {
                            let _ = host1.reply_ok(id, ok);
                        }
                        Err(e) => {
                            let _ = host1.reply_err(id, e);
                        }
                    }
                    handled_one = true;
                }
            }
        }
        let (cursor, idem) = host1.into_cursor_and_idempotency();

        // Session 2: reconnect with preserved IdempotencyTable and serve retry.
        let Ok(host2_raw) = DaemonHost::connect_and_register(
            &sock_bg,
            Duration::from_millis(200),
            &permissive_policy(),
            &hello_own,
            &reg_own,
            cursor,
        ) else {
            return;
        };
        let mut host2 = host2_raw.with_idempotency(idem);
        ready2_bg.store(true, Ordering::Release);
        let mut handled_two = false;
        while !handled_two {
            if let Ok(HostEvent::Request { id, method, params }) = host2.next_event() {
                if method == "service.call" {
                    let res = host2.dispatch_service_call(params, |_c| {
                        let n = effects_bg.fetch_add(1, Ordering::AcqRel) + 1;
                        let mut out = Map::new();
                        out.insert("n".into(), Value::from(n as u64));
                        Ok(out)
                    });
                    match res {
                        Ok(ok) => {
                            let _ = host2.reply_ok(id, ok);
                        }
                        Err(e) => {
                            let _ = host2.reply_err(id, e);
                        }
                    }
                    handled_two = true;
                }
            }
        }
    });

    wait_until(|| ready1.load(Ordering::Acquire))?;
    let call = ServiceCallParams {
        service_id: "recon".into(),
        action: "do".into(),
        arguments: to_map(json!({ "x": 1 }))?,
        timeout_ms: None,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: Some("ik_recon_1".into()),
        target_host: None,
        approval_token: None,
    };
    let r1 = admin.call("service.call", to_map(serde_json::to_value(&call)?)?)?;
    assert_eq!(r1.get("n"), Some(&json!(1)));

    wait_until(|| ready2.load(Ordering::Acquire))?;
    let r2 = admin.call("service.call", to_map(serde_json::to_value(&call)?)?)?;
    assert_eq!(r2.get("n"), Some(&json!(1)));
    assert_eq!(effects.load(Ordering::Acquire), 1);

    let _ = owner.join();
    Ok(())
}
