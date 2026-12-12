//! Storage hardening & fault-injection integration tests for `owod` persistence engines
//! (`owo.db`, `config_history`, and `64 MiB` `owo-log.db`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::{Clock, ConfigSetEntry, ErrorCode, LogLevel, REDACTED};
use serde_json::{Value, json};

use owod::config_store::{
    ConfigHistoryFilter, ConfigSchemaField, ConfigSchemaRegistry, ConfigStore, ConfigValueType,
    ConfigWriteRequest,
};
use owod::db_migrations::{
    DB_VERSIONS_FILENAME, Migration, OWO_DB_SCHEMA_VERSION, apply_migrations, lkg_path,
    open_owo_db, pre_migration_backup_path, read_pragma_user_version,
    read_sqlite_header_user_version, recover_from_lkg, restore_pre_migration_backup,
    write_lkg_checkpoint,
};
use owod::log_store::{
    DEFAULT_BATCH_FLUSH_INTERVAL_MS, DEFAULT_BATCH_MAX_ROWS, DEFAULT_LOG_DB_MAX_BYTES,
    DEFAULT_MAX_READ_SNAPSHOT_MS, LogEmitInput, LogKind, LogQueryFilter, LogStore, LogStoreConfig,
    LogSubscribeFilter, LogSubscriptionItem,
};

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "owod-storage-test-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct SteppingClock {
    now_ms: AtomicU64,
    step_ms: u64,
}

impl SteppingClock {
    fn new(start_ms: u64, step_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(start_ms),
            step_ms,
        }
    }
}

impl Clock for SteppingClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.fetch_add(self.step_ms, Ordering::SeqCst)
    }

    fn sleep(&self, _duration: Duration) {}
}

fn entry(key: &str, value: Value) -> ConfigSetEntry {
    ConfigSetEntry {
        key: key.to_owned(),
        value,
        extra: serde_json::Map::new(),
    }
}

#[test]
fn owo_db_enforces_0600_permissions_wal_fullfsync_and_refuses_symlinks()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("perms")?;
    let db_dir = dir.path().join("db");
    let db_path = db_dir.join("owo.db");

    let (conn, outcome) = open_owo_db(&db_path)?;
    assert_eq!(outcome.previous_version, 0);
    assert_eq!(outcome.current_version, OWO_DB_SCHEMA_VERSION);
    assert!(outcome.lkg_path.is_some());

    let dir_mode = fs::metadata(&db_dir)?.permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, "db parent dir must be 0700");

    let db_mode = fs::metadata(&db_path)?.permissions().mode() & 0o777;
    assert_eq!(db_mode, 0o600, "owo.db must be 0600");

    let lkg = lkg_path(&db_path);
    let lkg_mode = fs::metadata(&lkg)?.permissions().mode() & 0o777;
    assert_eq!(lkg_mode, 0o600, "owo.db.lkg must be 0600");

    let journal_mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    assert_eq!(journal_mode.to_ascii_lowercase(), "wal");

    let fullfsync: i64 = conn.pragma_query_value(None, "fullfsync", |r| r.get(0))?;
    assert_eq!(fullfsync, 1, "fullfsync must be ON for owo.db");

    let header_ver = read_sqlite_header_user_version(&db_path)?;
    let pragma_ver = read_pragma_user_version(&conn)?;
    assert_eq!(header_ver, OWO_DB_SCHEMA_VERSION);
    assert_eq!(header_ver, pragma_ver);

    drop(conn);

    // Symlink target must fail closed.
    let link_path = db_dir.join("symlinked.db");
    symlink(&db_path, &link_path)?;
    let sym_err = open_owo_db(&link_path);
    assert!(sym_err.is_err(), "opening a symlinked DB must fail closed");

    Ok(())
}

#[test]
fn pre_migration_vacuum_backup_versions_json_and_lkg_recovery_work()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("migrations")?;
    let db_path = dir.path().join("global").join("db").join("owo.db");

    // Initialize at v1 and write a row so we can prove data survives backup & recovery.
    let mut store = ConfigStore::open(&db_path)?;
    store.set_batch(ConfigWriteRequest {
        entries: vec![entry("display.mode", json!("fun"))],
        actor_id: "user".to_owned(),
        origin_client_id: Some("mux-1".to_owned()),
        expected_rev: Some(0),
        batch_id: Some("batch-init-1".to_owned()),
        tag: Some("genesis-fun".to_owned()),
        dry_run: false,
    })?;
    let lkg = store.write_lkg()?;
    assert!(lkg.exists());
    drop(store);

    // Run a simulated v1 -> v2 migration.
    let (mut conn, _) = open_owo_db(&db_path)?;
    let v2_migrations = [
        owod::db_migrations::owo_db_migrations()[0],
        Migration {
            version: 2,
            name: "add_test_marker_table",
            sql: "CREATE TABLE IF NOT EXISTS test_v2_marker (id INTEGER PRIMARY KEY);",
        },
    ];
    let outcome = apply_migrations(&mut conn, &db_path, &v2_migrations)?;
    assert_eq!(outcome.previous_version, 1);
    assert_eq!(outcome.current_version, 2);
    assert_eq!(outcome.applied_versions, vec![2]);

    let bak = pre_migration_backup_path(&db_path, 2);
    assert_eq!(outcome.pre_migration_backup.as_deref(), Some(bak.as_path()));
    assert!(bak.exists(), "pre-v2 backup must exist");
    let bak_mode = fs::metadata(&bak)?.permissions().mode() & 0o777;
    assert_eq!(bak_mode, 0o600);
    assert_eq!(read_sqlite_header_user_version(&bak)?, 1);
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 2);

    // db-versions.json must exist with 0600 and record version 2 + backup name.
    let versions_path = dir
        .path()
        .join("global")
        .join("db")
        .join(DB_VERSIONS_FILENAME);
    let versions_mode = fs::metadata(&versions_path)?.permissions().mode() & 0o777;
    assert_eq!(versions_mode, 0o600);
    let versions_json: Value = serde_json::from_str(&fs::read_to_string(&versions_path)?)?;
    assert_eq!(versions_json["owo.db"]["user_version"], json!(2));

    // Attempting to open a v2 DB with v1 migrations must fail closed (schema downgrade).
    let downgrade_err = apply_migrations(&mut conn, &db_path, owod::db_migrations::owo_db_migrations());
    assert!(downgrade_err.is_err(), "schema downgrade must fail closed");
    drop(conn);

    // Offline pre-migration rollback restores v1 cleanly.
    let rollback_report = restore_pre_migration_backup(&db_path, 2)?;
    assert_eq!(rollback_report.restored_version, 1);
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 1);

    // Refresh LKG at v1, corrupt owo.db header bytes, and prove LKG recovery restores data.
    let (conn_v1, _) = open_owo_db(&db_path)?;
    write_lkg_checkpoint(&conn_v1, &db_path)?;
    drop(conn_v1);

    let mut corrupt_file = OpenOptions::new().write(true).open(&db_path)?;
    corrupt_file.write_all(b"CORRUPTED_HEADER_BYTES_1234567890")?;
    corrupt_file.sync_all()?;
    drop(corrupt_file);

    assert!(read_sqlite_header_user_version(&db_path).is_err());
    let recovery = recover_from_lkg(&db_path)?;
    assert_eq!(recovery.restored_version, 1);
    assert!(
        recovery
            .quarantine_path
            .as_ref()
            .is_some_and(|p| p.exists())
    );

    let restored_store = ConfigStore::open(&db_path)?;
    let mode_val = restored_store.get("display.mode")?;
    assert_eq!(
        mode_val.map(|s| s.value),
        Some(json!("fun")),
        "recovered DB must preserve pre-corruption config_kv state"
    );

    Ok(())
}

#[test]
fn config_store_atomic_batch_rollback_optimistic_concurrency_and_echo_suppression()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("config-atomic")?;
    let db_path = dir.path().join("owo.db");
    let mut store = ConfigStore::open(&db_path)?;

    // Multi-key atomic set succeeds and bumps config_rev once.
    let res1 = store.set_batch(ConfigWriteRequest {
        entries: vec![
            entry("display.mode", json!("fun")),
            entry("display.audio", json!(true)),
            entry("buddy.enabled", json!(true)),
        ],
        actor_id: "mux-ui".to_owned(),
        origin_client_id: Some("client-alpha".to_owned()),
        expected_rev: Some(0),
        batch_id: Some("batch-001".to_owned()),
        tag: None,
        dry_run: false,
    })?;
    assert_eq!(res1.config_rev, 1);
    assert!(!res1.no_op);
    assert_eq!(res1.changed_keys.len(), 3);
    let notif = res1
        .notification
        .as_ref()
        .ok_or("expected change notification")?;
    assert!(notif.should_suppress_echo(Some("client-alpha")));
    assert!(!notif.should_suppress_echo(Some("client-beta")));
    assert!(!notif.should_suppress_echo(None));

    // Canonical no-op write does NOT bump config_rev or emit a notification.
    let noop = store.set_batch(ConfigWriteRequest {
        entries: vec![entry("display.mode", json!("fun"))],
        actor_id: "mux-ui".to_owned(),
        origin_client_id: Some("client-alpha".to_owned()),
        expected_rev: Some(1),
        batch_id: Some("batch-noop".to_owned()),
        tag: None,
        dry_run: false,
    })?;
    assert_eq!(noop.config_rev, 1);
    assert!(noop.no_op);
    assert!(noop.changed_keys.is_empty());
    assert!(noop.notification.is_none());

    // Stale expected_rev fails closed with ErrorCode::Conflict.
    let stale_err = store
        .set_batch(ConfigWriteRequest {
            entries: vec![entry("display.mode", json!("boring"))],
            actor_id: "cli".to_owned(),
            origin_client_id: None,
            expected_rev: Some(0),
            batch_id: None,
            tag: None,
            dry_run: false,
        })
        .err()
        .ok_or("expected stale expected_rev conflict")?;
    assert_eq!(stale_err.error_code(), ErrorCode::Conflict);

    // Atomic batch rollback: 1st entry valid, 2nd entry violates schema -> NEITHER persists.
    let invalid_batch_err = store
        .import_batch(
            vec![
                entry("display.mode", json!("boring")),
                entry("buddy.brain", json!("invalid-brain-mode")),
            ],
            "importer",
            Some("client-beta".to_owned()),
            Some(1),
            Some("batch-bad".to_owned()),
            None,
        )
        .err()
        .ok_or("expected schema validation failure")?;
    assert_eq!(invalid_batch_err.error_code(), ErrorCode::InvalidParams);
    assert_eq!(store.current_rev()?, 1);
    assert_eq!(
        store.get("display.mode")?.map(|e| e.value),
        Some(json!("fun")),
        "failed batch must not partially commit display.mode"
    );

    Ok(())
}

#[test]
fn config_store_conflict_safe_undo_and_genesis_rollback() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("config-undo")?;
    let db_path = dir.path().join("owo.db");
    let mut store = ConfigStore::open(&db_path)?;

    // Rev 1: set display.mode & display.palette
    store.set_batch(ConfigWriteRequest {
        entries: vec![
            entry("display.mode", json!("fun")),
            entry("display.palette", json!("cobalt")),
        ],
        actor_id: "agent-a".to_owned(),
        origin_client_id: Some("agent-client-a".to_owned()),
        expected_rev: Some(0),
        batch_id: Some("batch-rev-1".to_owned()),
        tag: Some("baseline".to_owned()),
        dry_run: false,
    })?;

    // Rev 2: set logging.level (disjoint key)
    store.set_batch(ConfigWriteRequest {
        entries: vec![entry("logging.level", json!("debug"))],
        actor_id: "agent-b".to_owned(),
        origin_client_id: Some("agent-client-b".to_owned()),
        expected_rev: Some(1),
        batch_id: Some("batch-rev-2".to_owned()),
        tag: None,
        dry_run: false,
    })?;

    // Rev 3: supersede display.mode -> "boring"
    store.set_batch(ConfigWriteRequest {
        entries: vec![entry("display.mode", json!("boring"))],
        actor_id: "human".to_owned(),
        origin_client_id: Some("cli-1".to_owned()),
        expected_rev: Some(2),
        batch_id: Some("batch-rev-3".to_owned()),
        tag: None,
        dry_run: false,
    })?;

    // Undoing batch-rev-1 MUST return ErrorCode::Conflict because display.mode was superseded by rev 3.
    let undo_conflict = store
        .undo_batch("batch-rev-1", "human", Some("cli-1".to_owned()))
        .err()
        .ok_or("expected CONFLICT when undoing superseded batch")?;
    assert_eq!(undo_conflict.error_code(), ErrorCode::Conflict);
    assert_eq!(store.current_rev()?, 3);

    // Undoing batch-rev-2 (disjoint key logging.level) MUST succeed cleanly and remove logging.level.
    let undo_disjoint = store.undo_batch("batch-rev-2", "human", Some("cli-1".to_owned()))?;
    assert_eq!(undo_disjoint.config_rev, 4);
    assert!(store.get("logging.level")?.is_none());

    // Undoing batch-rev-2 a second time returns Conflict (already undone).
    let double_undo = store
        .undo_batch("batch-rev-2", "human", None)
        .err()
        .ok_or("expected CONFLICT on double undo")?;
    assert_eq!(double_undo.error_code(), ErrorCode::Conflict);

    // Rollback to tag "baseline" (rev 1) restores display.mode="fun" and display.palette="cobalt".
    let rb = store.rollback_to_tag("baseline", "human", Some("cli-1".to_owned()))?;
    assert_eq!(rb.config_rev, 5);
    assert_eq!(store.get("display.mode")?.map(|e| e.value), Some(json!("fun")));
    assert_eq!(
        store.get("display.palette")?.map(|e| e.value),
        Some(json!("cobalt"))
    );
    assert!(store.get("logging.level")?.is_none());

    let hist = store.history(&ConfigHistoryFilter::default())?;
    assert!(hist.len() >= 5, "full Genesis history must be preserved");

    Ok(())
}

#[test]
fn config_store_rejects_raw_secret_values_and_omits_secrets_from_export()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("config-secrets")?;
    let db_path = dir.path().join("owo.db");

    let mut schema = ConfigSchemaRegistry::with_core_defaults();
    schema.register(ConfigSchemaField {
        key: "provider.auth_handle".to_owned(),
        value_type: ConfigValueType::Secret,
        default_value: None,
        description: "Keychain reference for provider credential".to_owned(),
    })?;
    let mut store = ConfigStore::open_with_schema(&db_path, schema)?;

    // Schema-typed secret key rejects raw values with ErrorCode::SecretRejected.
    let err1 = store
        .set_batch(ConfigWriteRequest {
            entries: vec![entry("provider.auth_handle", json!("raw-credential-value-999"))],
            actor_id: "user".to_owned(),
            origin_client_id: None,
            expected_rev: Some(0),
            batch_id: None,
            tag: None,
            dry_run: false,
        })
        .err()
        .ok_or("expected SecretRejected on schema-typed secret field")?;
    assert_eq!(err1.error_code(), ErrorCode::SecretRejected);

    // Heuristic secret-named key also rejects raw values with ErrorCode::SecretRejected.
    let err2 = store
        .set_batch(ConfigWriteRequest {
            entries: vec![entry("custom.api_token", json!("raw-value-must-fail"))],
            actor_id: "user".to_owned(),
            origin_client_id: None,
            expected_rev: Some(0),
            batch_id: None,
            tag: None,
            dry_run: false,
        })
        .err()
        .ok_or("expected SecretRejected on token-named key")?;
    assert_eq!(err2.error_code(), ErrorCode::SecretRejected);

    // Safe Keychain URI reference is accepted on a secret-typed key, but excluded from export().
    let ok_ref = store.set_batch(ConfigWriteRequest {
        entries: vec![
            entry("display.mode", json!("boring")),
            entry("provider.auth_handle", json!("keychain://owo-auth/work-profile")),
        ],
        actor_id: "user".to_owned(),
        origin_client_id: None,
        expected_rev: Some(0),
        batch_id: None,
        tag: None,
        dry_run: false,
    })?;
    assert_eq!(ok_ref.config_rev, 1);

    let exported = store.export_non_secret()?;
    assert_eq!(exported.get("display.mode"), Some(&json!("boring")));
    assert!(
        !exported.contains_key("provider.auth_handle"),
        "config export must never emit secret-typed keys"
    );

    Ok(())
}

#[test]
fn log_store_scrubs_secrets_strips_ansi_batches_writes_and_serves_fts5_queries()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(DEFAULT_LOG_DB_MAX_BYTES, 64 * 1024 * 1024);
    assert_eq!(DEFAULT_BATCH_FLUSH_INTERVAL_MS, 50);
    assert_eq!(DEFAULT_BATCH_MAX_ROWS, 500);
    assert_eq!(DEFAULT_MAX_READ_SNAPSHOT_MS, 5_000);

    let dir = TempTestDir::new("log-fts-scrub")?;
    let log_path = dir.path().join("db").join("owo-log.db");
    let store = LogStore::open(LogStoreConfig::new(log_path.clone()))?;

    let mode = fs::metadata(&log_path)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "owo-log.db must be 0600");

    let live_sub = store.subscribe(LogSubscribeFilter::default())?;

    // Synthesize fixture tokens dynamically so static scanners never see literal credentials.
    let gh_fixture = format!("{}{}", "ghp_", "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789");
    let bearer_fixture = format!("{} {}", "Bearer", "tok_live_9876543210abcdef");
    let aws_fixture = format!("{}{}", "AKIA", "IOSFODNN7EXAMPLE");

    let seq1 = store.emit(LogEmitInput {
        ts_ms: Some(1_700_000_001_000),
        ts_mono_ns: Some(100),
        level: LogLevel::Warn,
        service: "ptyd".to_owned(),
        session_id: Some("sess-1".to_owned()),
        op_id: Some("op-42".to_owned()),
        kind: LogKind::PtyOut,
        message: format!("\x1b[31mdeploy failed\x1b[0m using {gh_fixture} and {aws_fixture}"),
        payload: json!({
            "authorization": bearer_fixture,
            "note": "\x1b[32mok-status\x1b[0m",
            "nested": {
                "api_key": "should-never-persist"
            }
        }),
    })?;
    assert_eq!(seq1, 1);

    // Live subscriber receives the scrubbed, ANSI-stripped record immediately (notify hot path).
    let sub_item = live_sub
        .recv_timeout(Duration::from_secs(2))
        .ok_or("expected subscriber record")?;
    match sub_item {
        LogSubscriptionItem::Record(rec) => {
            assert_eq!(rec.seq, 1);
            assert!(!rec.message.contains('\x1b'));
            assert!(!rec.message.contains(&gh_fixture));
            assert!(!rec.message.contains(&aws_fixture));
            assert!(rec.message.contains("deploy failed"));
            assert!(rec.message.contains(REDACTED));
            assert_eq!(rec.payload["authorization"], json!(REDACTED));
            assert_eq!(rec.payload["nested"]["api_key"], json!(REDACTED));
            assert_eq!(rec.payload["note"], json!("ok-status"));
        }
        LogSubscriptionItem::Lagged(_) => return Err("unexpected lag on first item".into()),
    }

    // Flush batched writer and query via FTS5.
    store.flush()?;

    let rows = store.query(&LogQueryFilter {
        fts_query: Some("deploy".to_owned()),
        service: Some("ptyd".to_owned()),
        kind: Some(LogKind::PtyOut),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].seq, 1);
    assert!(!rows[0].message.contains(&gh_fixture));
    assert!(!rows[0].message.contains(&aws_fixture));
    assert_eq!(rows[0].payload["authorization"], json!(REDACTED));

    // Confirm scrubbed tokens are completely absent from FTS5 index too.
    let leaked_rows = store.query(&LogQueryFilter {
        fts_query: Some(gh_fixture),
        ..LogQueryFilter::default()
    })?;
    assert!(leaked_rows.is_empty(), "scrubbed tokens must never be indexed");

    // Verify 500-row threshold triggers flush cleanly without manual flush().
    for i in 0..500u32 {
        store.emit(LogEmitInput {
            ts_ms: Some(1_700_000_002_000 + u64::from(i)),
            ts_mono_ns: None,
            level: LogLevel::Info,
            service: "owod".to_owned(),
            session_id: None,
            op_id: None,
            kind: LogKind::Event,
            message: format!("batch-row-{i}"),
            payload: json!({ "idx": i }),
        })?;
    }
    store.flush()?;
    let stats = store.stats()?;
    assert!(stats.flushed_rows >= 501);
    assert!(stats.flushed_batches >= 1);

    store.shutdown()?;
    Ok(())
}

#[test]
fn log_store_subscribe_drop_oldest_emits_log_lagged_and_self_suppression()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("log-lagged")?;
    let log_path = dir.path().join("owo-log.db");
    let store = LogStore::open(LogStoreConfig::new(log_path))?;

    // Ring capacity 3; suppress self logs from "buddy".
    let sub = store.subscribe(LogSubscribeFilter {
        exclude_service: Some("buddy".to_owned()),
        ring_capacity: 3,
        ..LogSubscribeFilter::default()
    })?;

    // Emit 2 self-logs (must be filtered out) and 7 matching events (4 dropped -> lag notification).
    for i in 0..2u32 {
        store.emit(LogEmitInput {
            ts_ms: None,
            ts_mono_ns: None,
            level: LogLevel::Info,
            service: "buddy".to_owned(),
            session_id: None,
            op_id: None,
            kind: LogKind::Event,
            message: format!("self-event-{i}"),
            payload: json!({}),
        })?;
    }
    for i in 1..=7u32 {
        store.emit(LogEmitInput {
            ts_ms: None,
            ts_mono_ns: None,
            level: LogLevel::Info,
            service: "macros".to_owned(),
            session_id: None,
            op_id: None,
            kind: LogKind::Event,
            message: format!("macro.fired.{i}"),
            payload: json!({ "n": i }),
        })?;
    }

    // First item MUST be LogSubscriptionItem::Lagged reporting 4 dropped records.
    let first = sub.try_recv().ok_or("expected lagged notification")?;
    match first {
        LogSubscriptionItem::Lagged(lag) => {
            assert_eq!(lag.dropped, 4);
            assert_eq!(lag.first_missed_seq, 3);
            assert_eq!(lag.last_missed_seq, 6);
            assert_eq!(lag.next_seq, 7);
            let wire = lag.to_wire_event_lagged();
            assert_eq!(wire.dropped_count, 4);
            assert_eq!(wire.next_seq, 7);
        }
        LogSubscriptionItem::Record(r) => {
            return Err(format!("expected Lagged before record seq {}", r.seq).into());
        }
    }

    // Next 3 items must be the newest 3 retained records (seq 7, 8, 9).
    let mut seqs = Vec::new();
    while let Some(item) = sub.try_recv() {
        match item {
            LogSubscriptionItem::Record(r) => {
                assert_eq!(r.service, "macros");
                seqs.push(r.seq);
            }
            LogSubscriptionItem::Lagged(_) => return Err("unexpected second lag".into()),
        }
    }
    assert_eq!(seqs, vec![7, 8, 9]);

    store.shutdown()?;
    Ok(())
}

#[test]
fn log_store_enforces_storage_cap_and_bounded_read_snapshots()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("log-cap-timeout")?;
    let log_path = dir.path().join("owo-log.db");

    // 1. Storage cap enforcement (256 KiB test cap exercising auto_vacuum=INCREMENTAL,
    //    FTS5 optimize, incremental_vacuum, and wal_checkpoint(TRUNCATE)).
    let test_cap: u64 = 256 * 1024;
    let mut cfg = LogStoreConfig::new(log_path.clone());
    cfg.max_db_bytes = test_cap;
    cfg.batch_max_rows = 64;
    let store = LogStore::open(cfg)?;

    let filler = "alpha beta gamma delta epsilon zeta ".repeat(60); // ~2.1 KiB per row
    for i in 0..400u32 {
        store.emit(LogEmitInput {
            ts_ms: Some(1_700_000_100_000 + u64::from(i)),
            ts_mono_ns: None,
            level: LogLevel::Info,
            service: "ptyd".to_owned(),
            session_id: Some("sess-cap".to_owned()),
            op_id: None,
            kind: LogKind::PtyOut,
            message: format!("cap-entry-{i} {filler}"),
            payload: json!({ "seq_hint": i }),
        })?;
    }
    store.flush()?;

    let stats = store.stats()?;
    assert!(stats.pruned_rows > 0, "cap enforcement must prune old rows");
    assert!(
        stats.fts_optimize_runs > 0,
        "cap enforcement must run FTS5 optimize"
    );
    assert!(
        stats.incremental_vacuum_runs > 0,
        "cap enforcement must run PRAGMA incremental_vacuum"
    );
    assert!(
        stats.wal_truncate_runs > 0,
        "cap enforcement must run PRAGMA wal_checkpoint(TRUNCATE)"
    );

    let footprint = store.db_footprint_bytes()?;
    let main_len = fs::metadata(&log_path).map_or(0, |m| m.len());
    let wal_len = fs::metadata(format!("{}-wal", log_path.display())).map_or(0, |m| m.len());
    let all_remaining = store.query(&LogQueryFilter {
        limit: 1_000,
        ..LogQueryFilter::default()
    })?;
    assert!(
        footprint <= test_cap,
        "owo-log.db + WAL footprint ({footprint} = main:{main_len} + wal:{wal_len}) must stay <= cap ({test_cap}); remaining={}, stats={stats:?}",
        all_remaining.len()
    );

    // Newest rows must remain queryable while oldest rows were evicted.
    let newest = store.query(&LogQueryFilter {
        fts_query: Some("cap-entry-399".to_owned()),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(
        newest.len(),
        1,
        "expected cap-entry-399 to remain (remaining={}, first={:?}, last={:?}, footprint={footprint}, stats={stats:?})",
        all_remaining.len(),
        all_remaining.first().map(|r| r.seq),
        all_remaining.last().map(|r| r.seq)
    );
    let oldest = store.query(&LogQueryFilter {
        fts_query: Some("cap-entry-0".to_owned()),
        ..LogQueryFilter::default()
    })?;
    assert!(oldest.is_empty(), "oldest row must have been pruned");

    store.shutdown()?;

    // 2. Bounded <= 5s read snapshot timeout using deterministic SteppingClock.
    let clock = Arc::new(SteppingClock::new(1_000, 6_000));
    let mut bounded_cfg = LogStoreConfig::new(log_path);
    // Attempting to configure > 5s must clamp to 5_000ms.
    bounded_cfg.max_read_snapshot_ms = 60_000;
    let bounded_store = LogStore::open_with_clock(bounded_cfg, clock)?;
    let timeout_err = bounded_store
        .query(&LogQueryFilter {
            fts_query: Some("alpha".to_owned()),
            ..LogQueryFilter::default()
        })
        .err()
        .ok_or("expected <= 5s read snapshot timeout")?;
    assert_eq!(timeout_err.error_code(), ErrorCode::Timeout);

    bounded_store.shutdown()?;
    Ok(())
}
