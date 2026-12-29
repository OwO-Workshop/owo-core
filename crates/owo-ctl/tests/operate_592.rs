//! Tier 1 unit tests for Almanac Ch 3 (Operate) primitives in `owo-ctl` (Refs #592):
//! - Canonical JSON + SHA-256 argument & config digests
//! - Bounded TTL `IdempotencyTable` (dedup, conflict, in-flight, TTL expiry, capacity eviction)
//! - `ConfigApplyTracker` (`applied_config_rev` vs `config_apply_error` drift)
//! - `SyncCursor` (`log.record` isolation, `*.lagged`, `resync_required`, `observe_snapshot`)
//! - Hardened `0700`/`0600` `O_NOFOLLOW` `ApprovalRecord` persistence & binding checks

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::{
    ApprovalRecord, ApprovalStatus, CallerIdentity, ConfigApplyTracker, ConfigSetEntry, CtlError,
    ErrorCode, ErrorObject, ForwardedServiceCall, IdempotencyDecision, IdempotencyTable, PeerRole,
    ServiceCallParams, SyncCursor, SyncStep, applied_config_state_key, approve_pending_record,
    canonical_args_digest, canonical_config_entries_binding, deny_pending_record,
    generate_idempotency_key, mint_approval_id, read_approval_record, write_approval_record,
};
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("owo592-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn json_obj(val: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match val {
        Value::Object(map) => Ok(map),
        _ => Err("expected JSON object".into()),
    }
}

#[test]
fn canonical_digest_is_key_order_invariant_and_detects_value_changes() -> TestResult {
    let a = json_obj(json!({
        "z": 1,
        "a": { "d": true, "b": [1, 2, 3] },
        "m": "hello"
    }))?;
    let b = json_obj(json!({
        "m": "hello",
        "a": { "b": [1, 2, 3], "d": true },
        "z": 1
    }))?;
    let c = json_obj(json!({
        "m": "hello",
        "a": { "b": [1, 2, 4], "d": true },
        "z": 1
    }))?;

    let da = canonical_args_digest(&a);
    let db = canonical_args_digest(&b);
    let dc = canonical_args_digest(&c);
    assert_eq!(da.len(), 64);
    assert_eq!(da, db);
    assert_ne!(da, dc);

    let (keys1, cfg1) = canonical_config_entries_binding(&[
        ConfigSetEntry {
            key: "display.biome".into(),
            value: json!("slate-dark"),
            extra: Map::new(),
        },
        ConfigSetEntry {
            key: "buddy.enabled".into(),
            value: json!(true),
            extra: Map::new(),
        },
    ]);
    let (keys2, cfg2) = canonical_config_entries_binding(&[
        ConfigSetEntry {
            key: "buddy.enabled".into(),
            value: json!(true),
            extra: Map::new(),
        },
        ConfigSetEntry {
            key: "display.biome".into(),
            value: json!("slate-dark"),
            extra: Map::new(),
        },
    ]);
    assert_eq!(keys1, "buddy.enabled,display.biome");
    assert_eq!(keys1, keys2);
    assert_eq!(cfg1, cfg2);
    Ok(())
}

#[test]
fn auto_idempotency_key_generates_unique_valid_keys_and_preserves_caller_key() -> TestResult {
    let k1 = generate_idempotency_key("cli:ptyd.create");
    let k2 = generate_idempotency_key("cli:ptyd.create");
    assert_ne!(k1, k2);
    assert!(k1.starts_with("ik_"));
    assert!(k1.len() <= 128);

    let base = ServiceCallParams {
        service_id: "ptyd".into(),
        action: "session_create".into(),
        arguments: Map::new(),
        timeout_ms: None,
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    };
    let generated = base.clone().with_auto_idempotency_key("cli");
    assert!(generated.idempotency_key.is_some());
    generated.validate()?;

    let explicit = ServiceCallParams {
        idempotency_key: Some("ik_caller_pinned_1".into()),
        ..base
    }
    .with_auto_idempotency_key("cli");
    assert_eq!(
        explicit.idempotency_key.as_deref(),
        Some("ik_caller_pinned_1")
    );
    Ok(())
}

#[test]
fn idempotency_table_replays_ok_rejects_arg_mismatch_tracks_inflight_and_evicts() -> TestResult {
    let mut table = IdempotencyTable::new(2, 1_000);
    let caller = CallerIdentity {
        pid: Some(4242),
        service_id: None,
        role: Some(PeerRole::Client),
    };
    let args1 = json_obj(json!({ "name": "session-a", "cols": 80 }))?;
    let args2 = json_obj(json!({ "name": "session-b", "cols": 80 }))?;

    // 1. Fresh key enters InFlight.
    let resv = match table.begin(&caller, "session_create", "ik_1", &args1, 100) {
        IdempotencyDecision::Execute(r) => r,
        other => return Err(format!("expected Execute, got {other:?}").into()),
    };

    // 2. Concurrent retry while InFlight -> retryable Conflict.
    match table.begin(&caller, "session_create", "ik_1", &args1, 110) {
        IdempotencyDecision::InFlight(err) => {
            assert_eq!(err.code, ErrorCode::Conflict);
            assert!(err.retryable);
        }
        other => return Err(format!("expected InFlight, got {other:?}").into()),
    }

    // 3. Mismatched args for same key -> fail-closed non-retryable Conflict.
    match table.begin(&caller, "session_create", "ik_1", &args2, 120) {
        IdempotencyDecision::Conflict(err) => {
            assert_eq!(err.code, ErrorCode::Conflict);
            assert!(!err.retryable);
        }
        other => return Err(format!("expected Conflict, got {other:?}").into()),
    }

    // 4. Complete Ok -> matching retry returns cached result verbatim.
    let committed = json_obj(json!({ "session_id": "ses_1", "effects": 1 }))?;
    table.complete_ok(resv, committed.clone(), 150);
    match table.begin(&caller, "session_create", "ik_1", &args1, 200) {
        IdempotencyDecision::ReplayOk(replayed) => assert_eq!(replayed, committed),
        other => return Err(format!("expected ReplayOk, got {other:?}").into()),
    }

    // 5. Different caller with the same key executes independently.
    let other_caller = CallerIdentity {
        pid: Some(9999),
        service_id: Some("mux".into()),
        role: Some(PeerRole::Product),
    };
    let other_resv = match table.begin(&other_caller, "session_create", "ik_1", &args2, 210) {
        IdempotencyDecision::Execute(r) => r,
        other => return Err(format!("expected Execute for distinct caller, got {other:?}").into()),
    };
    table.complete_ok(other_resv, json_obj(json!({ "session_id": "ses_2" }))?, 220);

    // 6. Retryable or ApprovalRequired error aborts reservation so retry succeeds once approved.
    let cap_resv = match table.begin(&caller, "purge", "ik_apr", &args1, 230) {
        IdempotencyDecision::Execute(r) => r,
        other => return Err(format!("expected Execute, got {other:?}").into()),
    };
    // Capacity is 2, so oldest completed entry ("ik_1" for `caller`) was evicted.
    assert_eq!(table.len(), 2);
    table.complete_err(
        cap_resv,
        ErrorObject::new(ErrorCode::ApprovalRequired, "needs approval"),
        240,
    );
    assert_eq!(table.len(), 1);
    match table.begin(&caller, "purge", "ik_apr", &args1, 250) {
        IdempotencyDecision::Execute(r) => table.abort(r),
        other => return Err(format!("expected re-executable after ApprovalRequired abort, got {other:?}").into()),
    }

    // 7. TTL expiration evicts completed entry at `inserted_at_ms + ttl_ms`.
    table.prune_expired(1_220);
    assert!(table.is_empty());
    Ok(())
}

#[test]
fn forwarded_service_call_decodes_kernel_caller_identity_and_runs_idempotency() -> TestResult {
    let params = json_obj(json!({
        "service_id": "ptyd",
        "action": "session_create",
        "arguments": { "cwd": "/tmp" },
        "idempotency_key": "ik_fwd_1",
        "approval_token": "apr_0123456789abcdef",
        "caller_pid": 5150,
        "caller_service_id": "mux",
        "caller_role": "product"
    }))?;
    let call = ForwardedServiceCall::from_params_map(params)?;
    assert_eq!(call.caller_pid, Some(5150));
    assert_eq!(call.caller_service_id.as_deref(), Some("mux"));
    assert_eq!(call.caller_role, Some(PeerRole::Product));
    assert_eq!(call.idempotency_key.as_deref(), Some("ik_fwd_1"));

    let mut table = IdempotencyTable::default();
    let mut effects = 0u64;
    let first = table
        .run_call(&call, 1_000, |_| {
            effects += 1;
            let mut out = Map::new();
            out.insert("effects".into(), Value::from(effects));
            Ok(out)
        })
        .map_err(|e| format!("first failed: {e:?}"))?;
    let second = table
        .run_call(&call, 1_010, |_| {
            effects += 1;
            let mut out = Map::new();
            out.insert("effects".into(), Value::from(effects));
            Ok(out)
        })
        .map_err(|e| format!("second failed: {e:?}"))?;

    assert_eq!(effects, 1);
    assert_eq!(first, second);
    Ok(())
}

#[test]
fn config_apply_tracker_keeps_previous_rev_on_apply_error() -> TestResult {
    let mut tracker = ConfigApplyTracker::new();
    assert_eq!(applied_config_state_key("ptyd"), "ptyd.applied_config");

    let p1 = tracker.record_applied(4);
    assert_eq!(p1.get("applied_config_rev"), Some(&json!(4)));
    assert!(!p1.contains_key("config_apply_error"));

    // Failed reload of rev 5 MUST NOT advance applied_config_rev past 4.
    let p2 = tracker.record_apply_error(Some(5), "\x1b[31minvalid font size\nline2");
    assert_eq!(p2.get("applied_config_rev"), Some(&json!(4)));
    assert_eq!(p2.get("failed_config_rev"), Some(&json!(5)));
    assert_eq!(
        p2.get("config_apply_error").and_then(Value::as_str),
        Some("invalid font size line2")
    );

    // Valid StatePublishParams ready for owod state.publish.
    let pub_params = tracker.state_publish_params("ptyd")?;
    assert_eq!(pub_params.service_id, "ptyd");
    assert_eq!(pub_params.key, "ptyd.applied_config");

    // Subsequent successful apply clears error and advances rev.
    let p3 = tracker.record_applied(6);
    assert_eq!(p3.get("applied_config_rev"), Some(&json!(6)));
    assert!(!p3.contains_key("config_apply_error"));
    assert!(!p3.contains_key("failed_config_rev"));
    Ok(())
}

#[test]
fn sync_cursor_ignores_log_record_seq_and_recovers_via_observe_snapshot() {
    let mut cursor = SyncCursor::from_hello(Some(7));
    let mut delta = Map::new();
    delta.insert("hub_epoch".into(), json!(7));
    assert_eq!(cursor.observe_notify("state.delta", Some(10), &delta), SyncStep::Accepted);
    assert_eq!(cursor.last_seen_seq(), Some(10));

    // `log.record` rowid=999999 must NEVER poison `last_seen_seq`.
    let log_params = Map::new();
    assert_eq!(
        cursor.observe_notify("log.record", Some(999_999), &log_params),
        SyncStep::Accepted
    );
    assert_eq!(cursor.last_seen_seq(), Some(10));

    // `event.lagged` triggers ResyncRequired and suppresses `since_seq`.
    assert_eq!(
        cursor.observe_notify("event.lagged", Some(11), &delta),
        SyncStep::ResyncRequired
    );
    assert!(cursor.needs_resync());
    assert_eq!(cursor.since_seq_for_epoch(Some(7)), None);

    // Full snapshot clears resync_required and adopts the snapshot epoch/seq.
    cursor.observe_snapshot(Some(8), Some(25));
    assert!(!cursor.needs_resync());
    assert_eq!(cursor.hub_epoch(), Some(8));
    assert_eq!(cursor.since_seq_for_epoch(Some(8)), Some(25));
}

#[test]
fn approval_record_disk_roundtrip_symlink_refusal_and_binding_checks() -> TestResult {
    let tmp = TempDir::new("apr")?;
    let approvals_dir = tmp.0.join("approvals");

    let apr_id = mint_approval_id()?;
    let args = json_obj(json!({ "target": "benchy" }))?;
    let digest = canonical_args_digest(&args);
    let record = ApprovalRecord {
        approval_id: apr_id.clone(),
        status: ApprovalStatus::Pending,
        caller_role: PeerRole::Client,
        caller_service_id: None,
        caller_pid: Some(std::process::id() as i32),
        target_service: "print".into(),
        action_or_keys: "start_job".into(),
        canonical_args_digest: digest.clone(),
        created_at_unix_ms: 1_000,
        expires_at_unix_ms: u64::MAX / 2,
    };
    let path = write_approval_record(&approvals_dir, &record)?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);

    let loaded = read_approval_record(&approvals_dir, &apr_id)?.ok_or("missing approval")?;
    assert_eq!(loaded, record);
    assert!(loaded.matches_binding(
        PeerRole::Client,
        None,
        std::process::id() as i32,
        "print",
        "start_job",
        &digest,
    ));
    assert!(!loaded.matches_binding(
        PeerRole::Product,
        Some("rogue"),
        std::process::id() as i32,
        "print",
        "start_job",
        &digest,
    ));

    // Owner approve clears PID only when bind_pid=Some(false).
    let approved = approve_pending_record(&approvals_dir, &apr_id, Some(false))?;
    assert_eq!(approved.status, ApprovalStatus::Approved);
    assert_eq!(approved.caller_pid, None);

    // Second approve on already-approved record fails closed with Conflict.
    assert!(matches!(
        approve_pending_record(&approvals_dir, &apr_id, None),
        Err(CtlError::Stream {
            code: ErrorCode::Conflict,
            ..
        })
    ));

    // Deny flow works on a fresh pending record.
    let apr2 = mint_approval_id()?;
    let rec2 = ApprovalRecord {
        approval_id: apr2.clone(),
        ..record
    };
    let _ = write_approval_record(&approvals_dir, &rec2)?;
    let denied = deny_pending_record(&approvals_dir, &apr2)?;
    assert_eq!(denied.status, ApprovalStatus::Denied);

    // Symlink at approvals_dir fails closed.
    let link_dir = tmp.0.join("approvals_link");
    symlink(&approvals_dir, &link_dir)?;
    assert!(matches!(
        read_approval_record(&link_dir, &apr_id),
        Err(CtlError::SymlinkRefused(_))
    ));
    Ok(())
}
