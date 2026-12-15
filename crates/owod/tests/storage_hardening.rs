//! Storage hardening & fault-injection integration tests for `owod` persistence engines
//! (`owo.db`, `config_history`, and `64 MiB` `owo-log.db`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use owo_ctl::{Clock, ConfigSetEntry, ErrorCode, LogLevel, REDACTED};
use serde_json::{Value, json};

use owod::config_store::{
    ConfigHistoryFilter, ConfigSchemaField, ConfigSchemaRegistry, ConfigStore, ConfigStoreError,
    ConfigValueType, ConfigWriteRequest,
};
use owod::db_migrations::{
    DB_VERSIONS_FILENAME, DbError, Migration, OWO_DB_SCHEMA_VERSION, apply_migrations, lkg_path,
    open_owo_db, open_readonly_connection, pre_migration_backup_path, read_pragma_user_version,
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
    calls: AtomicU64,
}

impl SteppingClock {
    fn new(start_ms: u64, step_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(start_ms),
            step_ms,
            calls: AtomicU64::new(0),
        }
    }

    fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Clock for SteppingClock {
    fn now_ms(&self) -> u64 {
        self.calls.fetch_add(1, Ordering::SeqCst);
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
    let sym_err = open_owo_db(&link_path)
        .err()
        .ok_or("opening a symlinked DB must fail closed")?;
    assert_eq!(sym_err.error_code(), ErrorCode::Unauthorized);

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

    // Missing pre-migration backup must return BackupMissing (not InvalidSqliteHeader).
    let missing_err = restore_pre_migration_backup(&db_path, 99)
        .err()
        .ok_or("expected missing backup error")?;
    assert!(matches!(missing_err, DbError::BackupMissing(_)));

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

    // db-versions.json must exist with 0600 and record version 2 + pre_migration_backup name.
    let versions_path = dir
        .path()
        .join("global")
        .join("db")
        .join(DB_VERSIONS_FILENAME);
    let versions_mode = fs::metadata(&versions_path)?.permissions().mode() & 0o777;
    assert_eq!(versions_mode, 0o600);
    let versions_json: Value = serde_json::from_str(&fs::read_to_string(&versions_path)?)?;
    assert_eq!(versions_json["owo.db"]["user_version"], json!(2));
    assert_eq!(
        versions_json["owo.db"]["pre_migration_backup"],
        json!("owo.db.pre-v2.bak")
    );

    // Attempting to open a v2 DB with v1 migrations must fail closed (UnsupportedVersion).
    let downgrade_err =
        apply_migrations(&mut conn, &db_path, owod::db_migrations::owo_db_migrations())
            .err()
            .ok_or("schema downgrade must fail closed")?;
    assert_eq!(downgrade_err.error_code(), ErrorCode::UnsupportedVersion);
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

/// A5.2: `restore_pre_migration_backup` refreshes `<db>.lkg` in-place so a later `recover_from_lkg`
/// restores the rolled-back v1 snapshot rather than drifting back to a stale v2 LKG checkpoint.
#[test]
fn a5_2_pre_migration_rollback_refreshes_lkg_preventing_version_drift()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("a5-2-lkg-drift")?;
    let db_path = dir.path().join("global").join("db").join("owo.db");

    // 1. Create v1 DB with config row.
    let mut store = ConfigStore::open(&db_path)?;
    store.set_batch(ConfigWriteRequest {
        entries: vec![entry("display.mode", json!("fun"))],
        actor_id: "user".to_owned(),
        origin_client_id: None,
        expected_rev: Some(0),
        batch_id: Some("batch-v1".to_owned()),
        tag: None,
        dry_run: false,
    })?;
    drop(store);

    // 2. Migrate v1 -> v2 and write an LKG checkpoint at v2.
    let (mut conn, _) = open_owo_db(&db_path)?;
    let v2_migrations = [
        owod::db_migrations::owo_db_migrations()[0],
        Migration {
            version: 2,
            name: "v2_drift_check",
            sql: "CREATE TABLE IF NOT EXISTS v2_drift_marker (id INTEGER PRIMARY KEY);",
        },
    ];
    let _ = apply_migrations(&mut conn, &db_path, &v2_migrations)?;
    write_lkg_checkpoint(&conn, &db_path)?;
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 2);
    drop(conn);

    // 3. Roll back to v1 WITHOUT manually calling `write_lkg_checkpoint`.
    let rollback = restore_pre_migration_backup(&db_path, 2)?;
    assert_eq!(rollback.restored_version, 1);
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 1);

    // 4. Corrupt active DB and recover from LKG -> MUST restore v1 (never stale v2!).
    let mut corrupt = OpenOptions::new().write(true).open(&db_path)?;
    corrupt.write_all(b"CORRUPTED_HEADER_BYTES_FOR_A5_2_TEST")?;
    corrupt.sync_all()?;
    drop(corrupt);

    let recovered = recover_from_lkg(&db_path)?;
    assert_eq!(
        recovered.restored_version, 1,
        "LKG recovery after rollback must restore v1, not stale v2"
    );
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 1);

    let reopened = ConfigStore::open(&db_path)?;
    assert_eq!(
        reopened.get("display.mode")?.map(|s| s.value),
        Some(json!("fun"))
    );
    Ok(())
}

#[test]
fn config_store_atomic_batch_rollback_optimistic_concurrency_and_echo_suppression()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("config-atomic")?;
    let db_path = dir.path().join("owo.db");
    let mut store = ConfigStore::open(&db_path)?;

    // dry_run validates and previews changed_keys without bumping rev or persisting.
    let dry = store.set_batch(ConfigWriteRequest {
        entries: vec![entry("display.mode", json!("fun"))],
        actor_id: "mux-ui".to_owned(),
        origin_client_id: Some("client-alpha".to_owned()),
        expected_rev: Some(0),
        batch_id: Some("batch-dry-1".to_owned()),
        tag: None,
        dry_run: true,
    })?;
    assert!(dry.dry_run);
    assert_eq!(dry.config_rev, 0);
    assert_eq!(dry.changed_keys, vec!["display.mode"]);
    assert!(dry.notification.is_none());
    assert!(store.get("display.mode")?.is_none());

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

    // All 3 keys share batch-001 in Genesis config_history.
    let batch_rows = store.history(&ConfigHistoryFilter {
        batch_id: Some("batch-001".to_owned()),
        ..ConfigHistoryFilter::default()
    })?;
    assert_eq!(batch_rows.len(), 3);

    // Reusing an existing batch_id fails closed with ErrorCode::Conflict.
    let dup_batch_err = store
        .set_batch(ConfigWriteRequest {
            entries: vec![entry("display.palette", json!("cobalt"))],
            actor_id: "mux-ui".to_owned(),
            origin_client_id: None,
            expected_rev: Some(1),
            batch_id: Some("batch-001".to_owned()),
            tag: None,
            dry_run: false,
        })
        .err()
        .ok_or("expected duplicate batch_id conflict")?;
    assert_eq!(dup_batch_err.error_code(), ErrorCode::Conflict);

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
        tag: None,
        dry_run: false,
    })?;
    assert_eq!(store.tag_rev(Some(1), "baseline")?, 1);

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

    // Undoing batch-rev-1 MUST return ErrorCode::Conflict naming conflicting key "display.mode".
    let undo_conflict = store
        .undo_batch("batch-rev-1", "human", Some("cli-1".to_owned()))
        .err()
        .ok_or("expected CONFLICT when undoing superseded batch")?;
    assert_eq!(undo_conflict.error_code(), ErrorCode::Conflict);
    match undo_conflict {
        ConfigStoreError::Conflict {
            conflicting_keys, ..
        } => assert_eq!(conflicting_keys, vec!["display.mode"]),
        other => return Err(format!("expected Conflict variant, got {other}").into()),
    }
    assert_eq!(store.current_rev()?, 3);

    // undo_last_by_actor("agent-b") undoes rev 2 cleanly (disjoint key logging.level).
    let undo_actor = store.undo_last_by_actor("agent-b", "human", Some("cli-1".to_owned()))?;
    assert_eq!(undo_actor.config_rev, 4);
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
    assert_eq!(
        store.get("display.mode")?.map(|e| e.value),
        Some(json!("fun"))
    );
    assert_eq!(
        store.get("display.palette")?.map(|e| e.value),
        Some(json!("cobalt"))
    );
    assert!(store.get("logging.level")?.is_none());

    // Rollback to rev 0 restores empty Genesis state while preserving full audit history.
    let rb0 = store.rollback_to_rev(0, "human", Some("cli-1".to_owned()))?;
    assert_eq!(rb0.config_rev, 6);
    assert!(store.get_all()?.is_empty());

    let hist = store.history(&ConfigHistoryFilter::default())?;
    assert!(hist.len() >= 7, "full Genesis history must be preserved");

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
    // Explicit non-Secret schema key whose name contains "token" must remain allowed.
    schema.register(ConfigSchemaField {
        key: "llm.max_tokens".to_owned(),
        value_type: ConfigValueType::Integer {
            min: Some(1),
            max: Some(128_000),
        },
        default_value: Some(json!(4096)),
        description: "Context token budget".to_owned(),
    })?;
    let mut store = ConfigStore::open_with_schema(&db_path, schema)?;

    // Schema-typed secret key rejects raw values and malformed keychain:// strings without <service>/<account>.
    for bad_val in [
        json!("raw-credential-value-999"),
        json!("keychain://raw-without-slash"),
        json!("keychain:///"),
        json!("keychain://svc/a/b"),
    ] {
        let err = store
            .set_batch(ConfigWriteRequest {
                entries: vec![entry("provider.auth_handle", bad_val)],
                actor_id: "user".to_owned(),
                origin_client_id: None,
                expected_rev: Some(0),
                batch_id: None,
                tag: None,
                dry_run: false,
            })
            .err()
            .ok_or("expected SecretRejected on invalid secret value")?;
        assert_eq!(err.error_code(), ErrorCode::SecretRejected);
    }

    // Heuristic secret-named keys (including hyphenated api-key & authorization) reject raw values.
    for key_name in ["custom.api_token", "provider.api-key", "http.authorization"] {
        let err = store
            .set_batch(ConfigWriteRequest {
                entries: vec![entry(key_name, json!("raw-value-must-fail"))],
                actor_id: "user".to_owned(),
                origin_client_id: None,
                expected_rev: Some(0),
                batch_id: None,
                tag: None,
                dry_run: false,
            })
            .err()
            .ok_or("expected SecretRejected on secret-named key")?;
        assert_eq!(err.error_code(), ErrorCode::SecretRejected);
    }

    // Defense in depth: raw token or nested secret field inside a non-secret key is rejected.
    let sk_fixture = format!("{}{}", "sk-", "1234567890abcdef123456");
    let nested_err = store
        .set_batch(ConfigWriteRequest {
            entries: vec![entry("custom.meta", json!({ "password": "raw-password" }))],
            actor_id: "user".to_owned(),
            origin_client_id: None,
            expected_rev: Some(0),
            batch_id: None,
            tag: None,
            dry_run: false,
        })
        .err()
        .ok_or("expected SecretRejected on nested password key")?;
    assert_eq!(nested_err.error_code(), ErrorCode::SecretRejected);

    let raw_sk_err = store
        .set_batch(ConfigWriteRequest {
            entries: vec![entry("display.palette", json!(sk_fixture))],
            actor_id: "user".to_owned(),
            origin_client_id: None,
            expected_rev: Some(0),
            batch_id: None,
            tag: None,
            dry_run: false,
        })
        .err()
        .ok_or("expected SecretRejected on raw sk- token in non-secret key")?;
    assert_eq!(raw_sk_err.error_code(), ErrorCode::SecretRejected);

    // Valid keychain://<service>/<account> ref, Value::Null clear, and explicit non-Secret
    // `llm.max_tokens` are accepted; secret keys are excluded from export_non_secret().
    let ok_ref = store.set_batch(ConfigWriteRequest {
        entries: vec![
            entry("display.mode", json!("boring")),
            entry("llm.max_tokens", json!(8192)),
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
    assert_eq!(exported.get("llm.max_tokens"), Some(&json!(8192)));
    assert!(
        !exported.contains_key("provider.auth_handle"),
        "config export must never emit secret-typed keys"
    );

    // Value::Null clears a secret-typed key cleanly.
    let cleared = store.set_batch(ConfigWriteRequest {
        entries: vec![entry("provider.auth_handle", Value::Null)],
        actor_id: "user".to_owned(),
        origin_client_id: None,
        expected_rev: Some(1),
        batch_id: None,
        tag: None,
        dry_run: false,
    })?;
    assert_eq!(cleared.config_rev, 2);

    Ok(())
}

#[test]
fn log_store_scrubs_secrets_preserves_newlines_auto_flushes_and_filters_fts5()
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
    let sk_attached = format!("OPENAI_KEY={}{}", "sk-", "1234567890abcdef123456");

    let seq1 = store.emit(LogEmitInput {
        ts_ms: Some(1_700_000_001_000),
        ts_mono_ns: Some(100),
        level: LogLevel::Warn,
        service: "ptyd".to_owned(),
        session_id: Some("sess-1".to_owned()),
        op_id: Some("op-42".to_owned()),
        kind: LogKind::PtyOut,
        message: format!(
            "\x1b[31mdeploy failed\x1b[0m\nline2 using {gh_fixture} {aws_fixture} {sk_attached}"
        ),
        payload: json!({
            "authorization": bearer_fixture,
            "note": "\x1b[32mline-a\nline-b\x1b[0m",
            "nested": {
                "api_key": "should-never-persist"
            }
        }),
    })?;
    assert_eq!(seq1, 1);

    // Live subscriber receives scrubbed, ANSI-stripped, newline-preserving record immediately.
    let sub_item = live_sub
        .recv_timeout(Duration::from_secs(2))
        .ok_or("expected subscriber record")?;
    match sub_item {
        LogSubscriptionItem::Record(rec) => {
            assert_eq!(rec.seq, 1);
            assert!(!rec.message.contains('\x1b'));
            assert!(rec.message.contains('\n'), "newlines must be preserved");
            assert!(!rec.message.contains(&gh_fixture));
            assert!(!rec.message.contains(&aws_fixture));
            assert!(!rec.message.contains("1234567890abcdef123456"));
            assert!(rec.message.contains("deploy failed"));
            assert!(rec.message.contains(REDACTED));
            assert_eq!(rec.payload["authorization"], json!(REDACTED));
            assert_eq!(rec.payload["nested"]["api_key"], json!(REDACTED));
            assert_eq!(rec.payload["note"], json!("line-a\nline-b"));
        }
        LogSubscriptionItem::Lagged(_) => return Err("unexpected lag on first item".into()),
    }

    // Prove 50ms timer auto-flushes without calling store.flush().
    let deadline = Instant::now() + Duration::from_secs(2);
    while store.stats()?.flushed_rows < 1 {
        assert!(
            Instant::now() < deadline,
            "50ms batch timer failed to auto-flush first row"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    // FTS5 phrase search, edge syntax queries (*, OR, NEAR), and secret absence check.
    let phrase_rows = store.query(&LogQueryFilter {
        fts_query: Some("\"deploy failed\"".to_owned()),
        service: Some("ptyd".to_owned()),
        kind: Some(LogKind::PtyOut),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(phrase_rows.len(), 1);
    assert_eq!(phrase_rows[0].seq, 1);
    assert!(!phrase_rows[0].message.contains(&gh_fixture));

    for tricky in ["*", "deploy OR", "NEAR"] {
        let _ = store.query(&LogQueryFilter {
            fts_query: Some(tricky.to_owned()),
            ..LogQueryFilter::default()
        })?;
    }

    let leaked_rows = store.query(&LogQueryFilter {
        fts_query: Some(gh_fixture),
        ..LogQueryFilter::default()
    })?;
    assert!(leaked_rows.is_empty(), "scrubbed tokens must never be indexed");

    // Emit 100 Info rows then 5 Error rows; verify min_level + limit pushes into SQL WHERE.
    for i in 0..100u32 {
        store.emit(LogEmitInput {
            ts_ms: Some(1_700_000_002_000 + u64::from(i)),
            ts_mono_ns: None,
            level: LogLevel::Info,
            service: "owod".to_owned(),
            session_id: None,
            op_id: None,
            kind: LogKind::Event,
            message: format!("info-noise-{i}"),
            payload: json!({ "idx": i }),
        })?;
    }
    for i in 0..5u32 {
        store.emit(LogEmitInput {
            ts_ms: Some(1_700_000_003_000 + u64::from(i)),
            ts_mono_ns: None,
            level: LogLevel::Error,
            service: "owod".to_owned(),
            session_id: None,
            op_id: None,
            kind: LogKind::Error,
            message: format!("critical-err-{i}"),
            payload: json!({ "err_idx": i }),
        })?;
    }
    store.flush()?;

    let error_rows = store.query(&LogQueryFilter {
        service: Some("owod".to_owned()),
        min_level: Some(LogLevel::Error),
        limit: 50,
        descending: false,
        ..LogQueryFilter::default()
    })?;
    assert_eq!(
        error_rows.len(),
        5,
        "min_level must filter in SQL before LIMIT so preceding Info rows never hide Errors"
    );

    // Emit 500 rows and verify 500-row threshold auto-flushes WITHOUT calling store.flush().
    let before_rows = store.stats()?.flushed_rows;
    let before_batches = store.stats()?.flushed_batches;
    for i in 0..500u32 {
        store.emit(LogEmitInput {
            ts_ms: Some(1_700_000_004_000 + u64::from(i)),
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
    let batch_deadline = Instant::now() + Duration::from_secs(2);
    while store.stats()?.flushed_rows < before_rows + 500 {
        assert!(
            Instant::now() < batch_deadline,
            "500-row threshold failed to auto-flush without manual flush()"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(store.stats()?.flushed_batches > before_batches);

    store.shutdown()?;
    Ok(())
}

fn pty_in_input(message: &str) -> LogEmitInput {
    LogEmitInput {
        ts_ms: None,
        ts_mono_ns: None,
        level: LogLevel::Info,
        service: "ptyd".to_owned(),
        session_id: Some("local-1".to_owned()),
        op_id: None,
        kind: LogKind::PtyIn,
        message: message.to_owned(),
        payload: Value::Null,
    }
}

fn file_contains(path: &Path, needle: &str) -> Result<bool, Box<dyn std::error::Error>> {
    match fs::read(path) {
        // Case-insensitive: the unicode61 FTS tokenizer stores tokens lowercased.
        Ok(bytes) => Ok(bytes
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("read {}: {err}", path.display()).into()),
    }
}

/// Issue #314: the hub refuses keystroke records from any producer, whether the bytes ride in
/// the message or the payload.
#[test]
fn log_store_rejects_pty_in_with_message_body() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("log-reject-pty-in")?;
    let store = LogStore::open(LogStoreConfig::new(dir.path().join("owo-log.db")))?;

    let payload_only = LogEmitInput {
        payload: json!({"bytes": "x"}),
        ..pty_in_input("")
    };
    for input in [pty_in_input("x"), payload_only] {
        let err = store
            .emit(input.clone())
            .err()
            .ok_or("pty_in must be rejected")?;
        assert_eq!(err.error_code(), ErrorCode::InvalidParams);
        let journal_err = store
            .emit_journal(input)
            .err()
            .ok_or("journal pty_in must be rejected")?;
        assert_eq!(journal_err.error_code(), ErrorCode::InvalidParams);
    }

    store.flush()?;
    let rows = store.query(&LogQueryFilter {
        kind: Some(LogKind::PtyIn),
        ..LogQueryFilter::default()
    })?;
    assert!(rows.is_empty());
    store.shutdown()?;
    Ok(())
}

/// Issue #314: the first open after upgrade deletes every logged keystroke and leaves no copy of
/// its bytes in the rows, the FTS index, the main file or the WAL. `user_version` stays 1 so an
/// older owod can still open the database.
#[test]
fn log_store_v2_migration_purges_pty_in_rows_fts_and_bytes()
-> Result<(), Box<dyn std::error::Error>> {
    use owod::db_migrations::{DbOpenOptions, open_hardened_connection};

    let dir = TempTestDir::new("log-purge-pty-in")?;
    let log_path = dir.path().join("owo-log.db");
    let wal = dir.path().join("owo-log.db-wal");
    let secret = format!("{}{}", "FixturePw314", "Seeded");

    let store = LogStore::open(LogStoreConfig::new(log_path.clone()))?;
    store.emit(LogEmitInput {
        kind: LogKind::PtyOut,
        message: "kept-output-line".to_owned(),
        ..pty_in_input("")
    })?;
    store.flush()?;
    store.shutdown()?;

    // Rewind to a database holding keystroke rows, as owod stored them before #314. This
    // connection stays open so the seeded frames are still in the WAL when owod upgrades.
    let seed = open_hardened_connection(&log_path, DbOpenOptions::owo_log())?;
    seed.execute("DELETE FROM owo_log_purges", [])?;
    let purged = |conn: &rusqlite::Connection| -> rusqlite::Result<i64> {
        conn.query_row("SELECT count(*) FROM owo_log_purges", [], |r| r.get(0))
    };
    for i in 0..200_i64 {
        seed.execute(
            "INSERT INTO logs(ts_ms, level, service, session_id, kind, message, payload_json) \
             VALUES (?1, 'info', 'ptyd', 'local-1', 'pty_in', ?2, 'null')",
            rusqlite::params![i, format!("{secret} {i}\r")],
        )?;
        let (action, arguments) = if i == 0 {
            ("session_list", json!({}))
        } else {
            (
                "session_send",
                json!({"session_id": "local-1", "input": format!("{secret} rpc {i}\n")}),
            )
        };
        let payload = json!({"actor": "cli", "method": "service.call", "params_redacted": {
            "service_id": "ptyd", "action": action, "arguments": arguments}});
        seed.execute(
            "INSERT INTO logs(ts_ms, level, service, session_id, kind, message, payload_json) \
             VALUES (?1, 'info', 'owod', 'local-1', 'rpc', 'service.call', ?2)",
            rusqlite::params![i, payload.to_string()],
        )?;
    }
    assert!(file_contains(&log_path, &secret)? || file_contains(&wal, &secret)?);
    // The lowercased FTS token is on disk too, so the scans below can see index leftovers.
    let lower = secret.to_lowercase();
    let raw = [fs::read(&log_path)?, fs::read(&wal)?].concat();
    assert!(raw.windows(lower.len()).any(|w| w == lower.as_bytes()));

    // A reader pinning an old snapshot makes the byte scrub's checkpoint busy. owod must still
    // boot with the rows gone, and leave the marker unset so the next open retries the scrub.
    let reader = open_hardened_connection(&log_path, DbOpenOptions::owo_log())?;
    reader.execute_batch("BEGIN")?;
    let _: i64 = reader.query_row("SELECT count(*) FROM logs", [], |r| r.get(0))?;
    let store = LogStore::open(LogStoreConfig::new(log_path.clone()))?;
    assert_eq!(purged(&seed)?, 0);
    let deferred_rows = store.query(&LogQueryFilter {
        kind: Some(LogKind::PtyIn),
        ..LogQueryFilter::default()
    })?;
    assert!(
        deferred_rows.is_empty(),
        "purge must commit even when the scrub is deferred"
    );
    reader.execute_batch("COMMIT")?;
    drop(reader);
    store.shutdown()?;

    let store = LogStore::open(LogStoreConfig::new(log_path.clone()))?;
    assert_eq!(purged(&seed)?, 1);
    assert_eq!(read_pragma_user_version(&seed)?, 1);
    let pty_in_rows = store.query(&LogQueryFilter {
        kind: Some(LogKind::PtyIn),
        ..LogQueryFilter::default()
    })?;
    assert!(pty_in_rows.is_empty(), "pty_in rows survived the upgrade");
    let fts_hits = store.query(&LogQueryFilter {
        fts_query: Some(secret.clone()),
        ..LogQueryFilter::default()
    })?;
    assert!(
        fts_hits.is_empty(),
        "FTS index still matches the purged secret"
    );
    let fts_rows: i64 = seed.query_row(
        "SELECT count(*) FROM logs_fts WHERE logs_fts MATCH ?1",
        [&secret],
        |r| r.get(0),
    )?;
    assert_eq!(fts_rows, 0);
    let kept = store.query(&LogQueryFilter {
        kind: Some(LogKind::PtyOut),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].message, "kept-output-line");
    // Only ptyd `session_send` journal rows are purged; the rest of the RPC journal stays.
    let kept_rpc = store.query(&LogQueryFilter {
        kind: Some(LogKind::Rpc),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(kept_rpc.len(), 1);
    assert_eq!(
        kept_rpc[0].payload["params_redacted"]["action"],
        "session_list"
    );

    assert!(
        !file_contains(&log_path, &secret)?,
        "secret bytes left in owo-log.db"
    );
    assert!(
        !file_contains(&wal, &secret)?,
        "secret bytes left in the WAL"
    );

    store.shutdown()?;
    drop(seed);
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
fn log_store_enforces_storage_cap_backs_off_for_readers_and_bounds_read_snapshots()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("log-cap-timeout")?;
    let log_path = dir.path().join("owo-log.db");

    // 1. Storage cap enforcement (256 KiB cap exercising auto_vacuum=INCREMENTAL,
    //    FTS5 optimize, incremental_vacuum, and wal_checkpoint(TRUNCATE)).
    let test_cap: u64 = 256 * 1024;
    let mut cfg = LogStoreConfig::new(log_path.clone());
    cfg.max_db_bytes = test_cap;
    cfg.batch_max_rows = 64;
    let store = LogStore::open(cfg)?;

    let filler = "alpha beta gamma delta epsilon zeta ".repeat(60);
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
    assert!(stats.fts_optimize_runs > 0, "must run FTS5 optimize");
    assert!(
        stats.incremental_vacuum_runs > 0,
        "must run PRAGMA incremental_vacuum"
    );
    assert!(
        stats.wal_truncate_runs > 0,
        "must run PRAGMA wal_checkpoint(TRUNCATE)"
    );

    let footprint = store.db_footprint_bytes()?;
    assert!(
        footprint <= test_cap,
        "owo-log.db + WAL footprint ({footprint} bytes) must stay <= cap ({test_cap} bytes)"
    );

    // Newest rows must remain queryable while oldest rows were evicted.
    let newest = store.query(&LogQueryFilter {
        fts_query: Some("cap-entry-399".to_owned()),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(newest.len(), 1);
    let oldest = store.query(&LogQueryFilter {
        fts_query: Some("cap-entry-0".to_owned()),
        ..LogQueryFilter::default()
    })?;
    assert!(oldest.is_empty(), "oldest row must have been pruned");

    // 2. Concurrent active reader pins WAL: compaction must back off cleanly instead of wiping logs.
    let pinned_reader = open_readonly_connection(&log_path, 500)?;
    pinned_reader.execute_batch("BEGIN DEFERRED;")?;
    let before_pin_count: i64 =
        pinned_reader.query_row("SELECT COUNT(*) FROM logs", [], |r| r.get(0))?;
    assert!(before_pin_count > 0);

    for i in 400..520u32 {
        store.emit(LogEmitInput {
            ts_ms: Some(1_700_000_200_000 + u64::from(i)),
            ts_mono_ns: None,
            level: LogLevel::Info,
            service: "ptyd".to_owned(),
            session_id: Some("sess-cap".to_owned()),
            op_id: None,
            kind: LogKind::PtyOut,
            message: format!("pinned-entry-{i} {filler}"),
            payload: json!({ "seq_hint": i }),
        })?;
    }
    store.flush()?;

    let pinned_stats = store.stats()?;
    assert!(
        pinned_stats.checkpoint_busy_skips > 0,
        "compaction must detect busy WAL checkpoint and back off"
    );
    let still_present = store.query(&LogQueryFilter {
        fts_query: Some("pinned-entry-519".to_owned()),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(
        still_present.len(),
        1,
        "active reader must not cause compaction to wipe all rows"
    );

    // Release reader and verify next flush reclaims space back under cap.
    pinned_reader.execute_batch("COMMIT;")?;
    drop(pinned_reader);
    store.flush()?;
    assert!(store.db_footprint_bytes()? <= test_cap);

    store.shutdown()?;

    // 3. Bounded <= 5s read snapshot timeout genuinely interrupting SQLite via progress_handler.
    //    step_ms=1_500 -> started_ms=1_000, then progress_handler fires mid-query once > 5_000ms.
    let clock = Arc::new(SteppingClock::new(1_000, 1_500));
    let mut bounded_cfg = LogStoreConfig::new(log_path.clone());
    bounded_cfg.max_read_snapshot_ms = 60_000; // clamped to <= 5_000ms
    let clock_dyn: Arc<dyn Clock + Send + Sync> = Arc::clone(&clock) as _;
    let bounded_store = LogStore::open_with_clock(bounded_cfg, clock_dyn)?;
    let timeout_err = bounded_store
        .query(&LogQueryFilter {
            fts_query: Some("alpha".to_owned()),
            limit: 1_000,
            ..LogQueryFilter::default()
        })
        .err()
        .ok_or("expected <= 5s read snapshot timeout via SQLite progress_handler")?;
    assert_eq!(timeout_err.error_code(), ErrorCode::Timeout);
    assert!(
        clock.calls() >= 4,
        "progress_handler must advance clock multiple times during query execution (calls={})",
        clock.calls()
    );
    bounded_store.shutdown()?;

    // 4. owo-log.db schema downgrade fails closed with ErrorCode::UnsupportedVersion.
    let raw_conn = owod::db_migrations::open_hardened_connection(
        &log_path,
        owod::db_migrations::DbOpenOptions::owo_log(),
    )?;
    raw_conn.pragma_update(None, "user_version", 99_u32)?;
    drop(raw_conn);

    let log_downgrade = LogStore::open(LogStoreConfig::new(log_path))
        .err()
        .ok_or("owo-log.db schema downgrade must fail closed")?;
    assert_eq!(log_downgrade.error_code(), ErrorCode::UnsupportedVersion);

    Ok(())
}

#[test]
fn fail_closed_on_group_and_world_writable_db_dirs_and_files()
-> Result<(), Box<dyn std::error::Error>> {
    use owod::db_migrations::{DbOpenOptions, open_hardened_connection};

    // 1. Group/world-writable parent directories (0777, 0775) fail closed without chmod.
    for bad_dir_mode in [0o777_u32, 0o775_u32] {
        let dir = TempTestDir::new(&format!("bad-dir-{bad_dir_mode:o}"))?;
        let db_dir = dir.path().join("db");
        fs::create_dir_all(&db_dir)?;
        fs::set_permissions(&db_dir, fs::Permissions::from_mode(bad_dir_mode))?;
        let db_path = db_dir.join("owo.db");

        let err = open_hardened_connection(&db_path, DbOpenOptions::owo_primary())
            .err()
            .ok_or("expected InsecurePermissions for group/world-writable parent dir")?;
        assert!(
            matches!(err, DbError::InsecurePermissions { mode, .. } if (mode & 0o777) == bad_dir_mode),
            "expected InsecurePermissions({bad_dir_mode:#o}), got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains(&db_dir.display().to_string()),
            "missing path in: {msg}"
        );
        assert!(
            msg.contains(&format!("{bad_dir_mode:04o}")),
            "missing octal mode in: {msg}"
        );
        assert!(
            msg.contains("chmod 0700"),
            "missing chmod guidance in: {msg}"
        );

        let after_mode = fs::symlink_metadata(&db_dir)?.permissions().mode() & 0o777;
        assert_eq!(
            after_mode, bad_dir_mode,
            "parent dir mode must remain untouched on fail-closed"
        );
    }

    // 2. Group/world-writable DB, -wal, and -shm files (0666, 0664) fail closed without chmod.
    for bad_file_mode in [0o666_u32, 0o664_u32] {
        let dir = TempTestDir::new(&format!("bad-db-{bad_file_mode:o}"))?;
        let db_dir = dir.path().join("db");
        let db_path = db_dir.join("owo.db");
        let conn = open_hardened_connection(&db_path, DbOpenOptions::owo_primary())?;
        drop(conn);

        // Ensure sidecars exist so we can tamper with each target independently.
        let wal = db_dir.join("owo.db-wal");
        let shm = db_dir.join("owo.db-shm");
        if !wal.exists() {
            fs::write(&wal, b"")?;
            fs::set_permissions(&wal, fs::Permissions::from_mode(0o600))?;
        }
        if !shm.exists() {
            fs::write(&shm, b"")?;
            fs::set_permissions(&shm, fs::Permissions::from_mode(0o600))?;
        }

        for target in [&db_path, &wal, &shm] {
            fs::set_permissions(target, fs::Permissions::from_mode(bad_file_mode))?;

            let err = open_hardened_connection(&db_path, DbOpenOptions::owo_primary())
                .err()
                .ok_or("expected InsecurePermissions for group/world-writable DB/sidecar")?;
            assert!(
                matches!(err, DbError::InsecurePermissions { mode, .. } if (mode & 0o777) == bad_file_mode),
                "expected InsecurePermissions({bad_file_mode:#o}) for {}, got {err:?}",
                target.display()
            );
            let msg = err.to_string();
            assert!(
                msg.contains(&target.display().to_string()),
                "missing path in: {msg}"
            );
            assert!(
                msg.contains(&format!("{bad_file_mode:04o}")),
                "missing octal mode in: {msg}"
            );
            assert!(
                msg.contains("chmod 0600"),
                "missing chmod guidance in: {msg}"
            );

            let after_mode = fs::symlink_metadata(target)?.permissions().mode() & 0o777;
            assert_eq!(
                after_mode,
                bad_file_mode,
                "target {} mode must remain untouched on fail-closed",
                target.display()
            );

            // Restore strict mode before checking the next sidecar target.
            fs::set_permissions(target, fs::Permissions::from_mode(0o600))?;
        }
    }

    // 3. Safe auto-heal regression: read-excessive 0755 dir and 0644 DB file still auto-tighten.
    let safe_dir = TempTestDir::new("safe-auto-heal")?;
    let db_dir = safe_dir.path().join("db");
    let db_path = db_dir.join("owo.db");
    let conn = open_hardened_connection(&db_path, DbOpenOptions::owo_primary())?;
    drop(conn);
    fs::set_permissions(&db_dir, fs::Permissions::from_mode(0o755))?;
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644))?;

    let reopened = open_hardened_connection(&db_path, DbOpenOptions::owo_primary())?;
    drop(reopened);
    assert_eq!(
        fs::symlink_metadata(&db_dir)?.permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::symlink_metadata(&db_path)?.permissions().mode() & 0o777,
        0o600
    );

    Ok(())
}
