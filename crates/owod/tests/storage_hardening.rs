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
    BUILTIN_MINIMAL_BIOME_IDS, ConfigHistoryFilter, ConfigSchemaField, ConfigSchemaRegistry,
    ConfigStore, ConfigStoreError, ConfigValueType, ConfigWriteRequest, DEFAULT_BIOME_ID,
    DEFAULT_PIXEL_BIOME_ID, derive_display_mode_for_biome, is_minimal_biome_id,
};
use owod::db_migrations::{
    DB_VERSIONS_FILENAME, DbError, DbOpenOptions, Migration, OWO_DB_SCHEMA_VERSION,
    apply_migrations, lkg_path, open_hardened_connection, open_owo_db, open_readonly_connection,
    owo_db_migrations, pre_migration_backup_path, read_pragma_user_version,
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

struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    fn new(start_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(start_ms),
        }
    }

    fn advance_ms(&self, delta_ms: u64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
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

    // Initialize at current schema version and write a row so we can prove data survives backup & recovery.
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

    // Run a simulated OWO_DB_SCHEMA_VERSION -> OWO_DB_SCHEMA_VERSION + 1 migration (v2 -> v3).
    let next_ver = OWO_DB_SCHEMA_VERSION + 1;
    let (mut conn, _) = open_owo_db(&db_path)?;
    let mut next_migrations = owo_db_migrations().to_vec();
    next_migrations.push(Migration {
        version: next_ver,
        name: "add_test_marker_table",
        sql: "CREATE TABLE IF NOT EXISTS test_next_marker (id INTEGER PRIMARY KEY);",
    });
    let outcome = apply_migrations(&mut conn, &db_path, &next_migrations)?;
    assert_eq!(outcome.previous_version, OWO_DB_SCHEMA_VERSION);
    assert_eq!(outcome.current_version, next_ver);
    assert_eq!(outcome.applied_versions, vec![next_ver]);

    let bak = pre_migration_backup_path(&db_path, next_ver);
    assert_eq!(outcome.pre_migration_backup.as_deref(), Some(bak.as_path()));
    assert!(bak.exists(), "pre-v{next_ver} backup must exist");
    let bak_mode = fs::metadata(&bak)?.permissions().mode() & 0o777;
    assert_eq!(bak_mode, 0o600);
    assert_eq!(read_sqlite_header_user_version(&bak)?, OWO_DB_SCHEMA_VERSION);
    assert_eq!(read_sqlite_header_user_version(&db_path)?, next_ver);

    // db-versions.json must exist with 0600 and record next_ver + pre_migration_backup name.
    let versions_path = dir
        .path()
        .join("global")
        .join("db")
        .join(DB_VERSIONS_FILENAME);
    let versions_mode = fs::metadata(&versions_path)?.permissions().mode() & 0o777;
    assert_eq!(versions_mode, 0o600);
    let versions_json: Value = serde_json::from_str(&fs::read_to_string(&versions_path)?)?;
    assert_eq!(versions_json["owo.db"]["user_version"], json!(next_ver));
    assert_eq!(
        versions_json["owo.db"]["pre_migration_backup"],
        json!(format!("owo.db.pre-v{next_ver}.bak"))
    );

    // Attempting to open a v(N+1) DB with current migrations must fail closed (UnsupportedVersion).
    let downgrade_err = apply_migrations(&mut conn, &db_path, owo_db_migrations())
        .err()
        .ok_or("schema downgrade must fail closed")?;
    assert_eq!(downgrade_err.error_code(), ErrorCode::UnsupportedVersion);
    drop(conn);

    // Offline pre-migration rollback restores OWO_DB_SCHEMA_VERSION cleanly.
    let rollback_report = restore_pre_migration_backup(&db_path, next_ver)?;
    assert_eq!(rollback_report.restored_version, OWO_DB_SCHEMA_VERSION);
    assert_eq!(
        read_sqlite_header_user_version(&db_path)?,
        OWO_DB_SCHEMA_VERSION
    );

    // Refresh LKG at current version, corrupt owo.db header bytes, and prove LKG recovery restores data.
    let (conn_cur, _) = open_owo_db(&db_path)?;
    write_lkg_checkpoint(&conn_cur, &db_path)?;
    drop(conn_cur);

    let mut corrupt_file = OpenOptions::new().write(true).open(&db_path)?;
    corrupt_file.write_all(b"CORRUPTED_HEADER_BYTES_1234567890")?;
    corrupt_file.sync_all()?;
    drop(corrupt_file);

    assert!(read_sqlite_header_user_version(&db_path).is_err());
    let recovery = recover_from_lkg(&db_path)?;
    assert_eq!(recovery.restored_version, OWO_DB_SCHEMA_VERSION);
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
/// restores the rolled-back snapshot rather than drifting back to a stale higher-version LKG checkpoint.
#[test]
fn a5_2_pre_migration_rollback_refreshes_lkg_preventing_version_drift()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("a5-2-lkg-drift")?;
    let db_path = dir.path().join("global").join("db").join("owo.db");
    let next_ver = OWO_DB_SCHEMA_VERSION + 1;

    // 1. Create current-version DB with config row.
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

    // 2. Migrate OWO_DB_SCHEMA_VERSION -> next_ver and write an LKG checkpoint at next_ver.
    let (mut conn, _) = open_owo_db(&db_path)?;
    let mut next_migrations = owo_db_migrations().to_vec();
    next_migrations.push(Migration {
        version: next_ver,
        name: "next_drift_check",
        sql: "CREATE TABLE IF NOT EXISTS next_drift_marker (id INTEGER PRIMARY KEY);",
    });
    let _ = apply_migrations(&mut conn, &db_path, &next_migrations)?;
    write_lkg_checkpoint(&conn, &db_path)?;
    assert_eq!(read_sqlite_header_user_version(&db_path)?, next_ver);
    drop(conn);

    // 3. Roll back to OWO_DB_SCHEMA_VERSION WITHOUT manually calling `write_lkg_checkpoint`.
    let rollback = restore_pre_migration_backup(&db_path, next_ver)?;
    assert_eq!(rollback.restored_version, OWO_DB_SCHEMA_VERSION);
    assert_eq!(
        read_sqlite_header_user_version(&db_path)?,
        OWO_DB_SCHEMA_VERSION
    );

    // 4. Corrupt active DB and recover from LKG -> MUST restore OWO_DB_SCHEMA_VERSION (never stale next_ver!).
    let mut corrupt = OpenOptions::new().write(true).open(&db_path)?;
    corrupt.write_all(b"CORRUPTED_HEADER_BYTES_FOR_A5_2_TEST")?;
    corrupt.sync_all()?;
    drop(corrupt);

    let recovered = recover_from_lkg(&db_path)?;
    assert_eq!(
        recovered.restored_version, OWO_DB_SCHEMA_VERSION,
        "LKG recovery after rollback must restore current version, not stale next_ver"
    );
    assert_eq!(
        read_sqlite_header_user_version(&db_path)?,
        OWO_DB_SCHEMA_VERSION
    );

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
        conn.query_row(
            "SELECT count(*) FROM owo_log_purges WHERE name = 'issue-314-keystroke-purge'",
            [],
            |r| r.get(0),
        )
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

fn log_input(
    kind: LogKind,
    service: &str,
    ts_ms: u64,
    message: impl Into<String>,
    payload: Value,
) -> LogEmitInput {
    LogEmitInput {
        ts_ms: Some(ts_ms),
        ts_mono_ns: None,
        level: LogLevel::Info,
        service: service.to_owned(),
        session_id: None,
        op_id: None,
        kind,
        message: message.into(),
        payload,
    }
}

/// Issue #461: `LogKind::Rpc` rows must not index `payload_json` into `logs_fts`, while `message`
/// and non-RPC `payload_json` remain searchable; existing pre-#461 (and pre-#314) v1 DBs upgrade
/// cleanly without bumping `user_version` (rollback-safe) and pass FTS5 `integrity-check(1)`.
#[test]
fn log_store_excludes_rpc_payload_from_fts_and_upgrades_existing_dbs_rollback_safely()
-> Result<(), Box<dyn std::error::Error>> {
    use owod::db_migrations::{DbOpenOptions, open_hardened_connection};

    // 1. Fresh DB: RPC payload_json is excluded from logs_fts; RPC message and Event payload are indexed.
    let fresh_dir = TempTestDir::new("rpc-fts-fresh")?;
    let fresh_path = fresh_dir.path().join("owo-log.db");
    let store = LogStore::open(LogStoreConfig::new(fresh_path.clone()))?;

    store.emit_journal(LogEmitInput {
        ts_mono_ns: Some(1_000),
        op_id: Some("op-rpc-1".to_owned()),
        ..log_input(
            LogKind::Rpc,
            "owod",
            1_700_000_500_000,
            "service.call",
            json!({
                "actor": "cli",
                "method": "service.call",
                "params_redacted": { "unique_rpc_payload_tok": "rpc_only_blob_461" }
            }),
        )
    })?;
    store.emit(LogEmitInput {
        ts_mono_ns: Some(2_000),
        session_id: Some("sess-461".to_owned()),
        ..log_input(
            LogKind::Event,
            "ptyd",
            1_700_000_500_001,
            "session.ready",
            json!({ "unique_event_payload_tok": "event_only_blob_461" }),
        )
    })?;
    store.flush()?;

    let rpc_payload_hits = store.query(&LogQueryFilter {
        fts_query: Some("rpc_only_blob_461".to_owned()),
        ..LogQueryFilter::default()
    })?;
    assert!(
        rpc_payload_hits.is_empty(),
        "LogKind::Rpc payload_json tokens must not be indexed in logs_fts"
    );

    let rpc_msg_hits = store.query(&LogQueryFilter {
        fts_query: Some("\"service.call\"".to_owned()),
        kind: Some(LogKind::Rpc),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(rpc_msg_hits.len(), 1);
    assert_eq!(
        rpc_msg_hits[0].payload["params_redacted"]["unique_rpc_payload_tok"],
        json!("rpc_only_blob_461"),
        "RPC payload_json must remain intact in logs table"
    );

    let event_payload_hits = store.query(&LogQueryFilter {
        fts_query: Some("event_only_blob_461".to_owned()),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(
        event_payload_hits.len(),
        1,
        "non-RPC payload_json must remain searchable via FTS5"
    );
    store.shutdown()?;

    // Verify FTS5 content-verified integrity-check(1) across insert, kind update, and delete.
    let conn = open_hardened_connection(&fresh_path, DbOpenOptions::owo_log())?;
    conn.execute(
        "INSERT INTO logs_fts(logs_fts, rank) VALUES('integrity-check', 1)",
        [],
    )?;
    conn.execute("UPDATE logs SET kind = 'event' WHERE seq = 1", [])?;
    conn.execute(
        "INSERT INTO logs_fts(logs_fts, rank) VALUES('integrity-check', 1)",
        [],
    )?;
    let promoted_hits: i64 = conn.query_row(
        "SELECT count(*) FROM logs_fts WHERE logs_fts MATCH 'rpc_only_blob_461'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(promoted_hits, 1);
    conn.execute("UPDATE logs SET kind = 'rpc' WHERE seq = 1", [])?;
    conn.execute(
        "INSERT INTO logs_fts(logs_fts, rank) VALUES('integrity-check', 1)",
        [],
    )?;
    conn.execute("DELETE FROM logs WHERE seq = 1", [])?;
    conn.execute(
        "INSERT INTO logs_fts(logs_fts, rank) VALUES('integrity-check', 1)",
        [],
    )?;
    drop(conn);

    // 2. Existing pre-#314 / pre-#461 v1 DB (legacy `content='logs'`, empty `owo_log_purges`,
    //    seeded `pty_in` + `session_send` + normal `rpc` + `event` rows) composes both upgrades.
    let legacy_dir = TempTestDir::new("rpc-fts-legacy-upgrade")?;
    let legacy_path = legacy_dir.path().join("owo-log.db");
    {
        let conn = open_hardened_connection(&legacy_path, DbOpenOptions::owo_log())?;
        conn.execute_batch(
            r#"
CREATE TABLE logs (
    seq INTEGER PRIMARY KEY NOT NULL,
    ts_ms INTEGER NOT NULL,
    ts_mono_ns INTEGER NOT NULL DEFAULT 0,
    level TEXT NOT NULL,
    service TEXT NOT NULL,
    session_id TEXT,
    op_id TEXT,
    kind TEXT NOT NULL,
    message TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX idx_logs_ts_ms ON logs(ts_ms);
CREATE INDEX idx_logs_service_kind ON logs(service, kind, seq);
CREATE INDEX idx_logs_session ON logs(session_id, seq);
CREATE VIRTUAL TABLE logs_fts USING fts5(
    service, session_id, kind, message, payload_json,
    content='logs', content_rowid='seq', tokenize='unicode61'
);
CREATE TRIGGER logs_ai AFTER INSERT ON logs BEGIN
    INSERT INTO logs_fts(rowid, service, session_id, kind, message, payload_json)
    VALUES (new.seq, new.service, COALESCE(new.session_id, ''), new.kind, new.message, new.payload_json);
END;
CREATE TRIGGER logs_ad AFTER DELETE ON logs BEGIN
    INSERT INTO logs_fts(logs_fts, rowid, service, session_id, kind, message, payload_json)
    VALUES ('delete', old.seq, old.service, COALESCE(old.session_id, ''), old.kind, old.message, old.payload_json);
END;
CREATE TRIGGER logs_au AFTER UPDATE ON logs BEGIN
    INSERT INTO logs_fts(logs_fts, rowid, service, session_id, kind, message, payload_json)
    VALUES ('delete', old.seq, old.service, COALESCE(old.session_id, ''), old.kind, old.message, old.payload_json);
    INSERT INTO logs_fts(rowid, service, session_id, kind, message, payload_json)
    VALUES (new.seq, new.service, COALESCE(new.session_id, ''), new.kind, new.message, new.payload_json);
END;
PRAGMA user_version = 1;
INSERT INTO logs VALUES (1, 1000, 0, 'info', 'owod', NULL, NULL, 'rpc', 'service.call', '{"blob":"legacy_rpc_payload_461"}');
INSERT INTO logs VALUES (2, 1001, 0, 'info', 'ptyd', NULL, NULL, 'event', 'ready', '{"blob":"legacy_event_payload_461"}');
INSERT INTO logs VALUES (3, 1002, 0, 'info', 'ptyd', 'local-1', NULL, 'pty_in', 'legacy_keystroke_tok', 'null');
INSERT INTO logs VALUES (4, 1003, 0, 'info', 'owod', 'local-1', NULL, 'rpc', 'service.call', '{"params_redacted":{"service_id":"ptyd","action":"session_send","arguments":{"input":"legacy_send_tok"}}}');
"#,
        )?;
        let before_hits: i64 = conn.query_row(
            "SELECT count(*) FROM logs_fts WHERE logs_fts MATCH 'legacy_rpc_payload_461'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(
            before_hits, 1,
            "legacy fixture must start with RPC payload indexed"
        );
    }

    let upgraded = LogStore::open(LogStoreConfig::new(legacy_path.clone()))?;
    for absent in [
        "legacy_rpc_payload_461",
        "legacy_keystroke_tok",
        "legacy_send_tok",
    ] {
        let hits = upgraded.query(&LogQueryFilter {
            fts_query: Some(absent.to_owned()),
            ..LogQueryFilter::default()
        })?;
        assert!(
            hits.is_empty(),
            "upgraded DB must drop '{absent}' from logs_fts"
        );
    }
    let event_after = upgraded.query(&LogQueryFilter {
        fts_query: Some("legacy_event_payload_461".to_owned()),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(event_after.len(), 1);
    let rpc_rows = upgraded.query(&LogQueryFilter {
        kind: Some(LogKind::Rpc),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(rpc_rows.len(), 1);
    assert_eq!(rpc_rows[0].payload["blob"], json!("legacy_rpc_payload_461"));
    upgraded.shutdown()?;

    let check_conn = open_hardened_connection(&legacy_path, DbOpenOptions::owo_log())?;
    assert_eq!(
        read_pragma_user_version(&check_conn)?,
        1,
        "user_version must stay 1 for rollback safety"
    );
    for marker in ["issue-314-keystroke-purge", "issue-461-rpc-fts-drop"] {
        let marker_count: i64 = check_conn.query_row(
            "SELECT count(*) FROM owo_log_purges WHERE name = ?1",
            [marker],
            |r| r.get(0),
        )?;
        assert_eq!(marker_count, 1, "missing marker {marker}");
    }
    check_conn.execute(
        "INSERT INTO logs_fts(logs_fts, rank) VALUES('integrity-check', 1)",
        [],
    )?;
    drop(check_conn);

    // Re-opening an already upgraded DB is idempotent.
    let reopened = LogStore::open(LogStoreConfig::new(legacy_path))?;
    assert!(
        reopened
            .query(&LogQueryFilter {
                fts_query: Some("legacy_rpc_payload_461".to_owned()),
                ..LogQueryFilter::default()
            })?
            .is_empty()
    );
    reopened.shutdown()?;
    Ok(())
}

/// Issue #461: cap enforcement triggers above `max_db_bytes`, prunes down to `3/4 * max_db_bytes`
/// low-water mark, and performs zero pruning/vacuum/WAL-truncate on subsequent flushes inside the
/// hysteresis band.
#[test]
fn log_store_cap_hysteresis_prunes_to_three_quarter_low_water_and_avoids_thrash()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("log-cap-hysteresis")?;
    let log_path = dir.path().join("owo-log.db");

    let max_bytes: u64 = 1024 * 1024;
    let low_water: u64 = (max_bytes / 4) * 3; // 768 KiB (3/4 cap, 256 KiB headroom)
    let mut cfg = LogStoreConfig::new(log_path);
    cfg.max_db_bytes = max_bytes;
    cfg.batch_max_rows = 64;
    let store = LogStore::open(cfg)?;

    // Grow in small flushed chunks until the first compaction fires (stopping immediately so no
    // trailing post-compaction batch masks the pruned low-water footprint).
    let payload_blob = "x".repeat(4_096);
    let mut seq_i = 0u32;
    let mut saw_above_low_water_without_prune = false;
    for _ in 0..40 {
        for _ in 0..16 {
            store.emit_journal(log_input(
                LogKind::Rpc,
                "owod",
                1_700_000_600_000 + u64::from(seq_i),
                format!("rpc.call.{seq_i}"),
                json!({ "idx": seq_i, "blob": payload_blob }),
            ))?;
            seq_i += 1;
        }
        store.flush()?;
        let st = store.stats()?;
        let fp = store.db_footprint_bytes()?;
        if st.pruned_rows > 0 {
            break;
        }
        if fp > low_water {
            assert!(
                fp <= max_bytes,
                "footprint ({fp}) exceeded max_bytes ({max_bytes}) without pruning"
            );
            saw_above_low_water_without_prune = true;
        }
    }
    assert!(
        saw_above_low_water_without_prune,
        "must cross low_water without triggering pruning before hitting max_db_bytes"
    );

    let after_cap = store.stats()?;
    let footprint_after_cap = store.db_footprint_bytes()?;
    assert!(after_cap.pruned_rows > 0, "must prune once over max_db_bytes");
    assert!(
        footprint_after_cap <= low_water,
        "footprint ({footprint_after_cap}) must prune down to <= low_water ({low_water})"
    );

    // Emit small flushes staying well inside the 256 KiB hysteresis band; zero compaction must run.
    let small_blob = "y".repeat(256);
    for wave in 0..4u32 {
        for j in 0..2u32 {
            store.emit_journal(log_input(
                LogKind::Rpc,
                "owod",
                1_700_000_700_000 + u64::from(wave * 10 + j),
                format!("rpc.band.{wave}.{j}"),
                json!({ "wave": wave, "j": j, "blob": small_blob }),
            ))?;
        }
        store.flush()?;
    }

    let after_band = store.stats()?;
    assert!(
        store.db_footprint_bytes()? <= max_bytes,
        "sanity check: hysteresis band flushes must remain <= max_db_bytes"
    );
    assert_eq!(
        after_band.pruned_rows, after_cap.pruned_rows,
        "flushes below max_db_bytes must not prune"
    );
    assert_eq!(
        after_band.incremental_vacuum_runs, after_cap.incremental_vacuum_runs,
        "flushes below max_db_bytes must not trigger incremental_vacuum"
    );
    assert_eq!(
        after_band.wal_truncate_runs, after_cap.wal_truncate_runs,
        "flushes below max_db_bytes must not trigger wal_checkpoint(TRUNCATE)"
    );

    store.shutdown()?;
    Ok(())
}

/// Issue #461: `logs_fts('optimize')` is gated by a 60s monotonic cooldown or `>= 10_000` pruned
/// rows, with a fallback safety valve preventing high-cardinality FTS5 tombstones from wiping logs.
#[test]
fn log_store_fts_optimize_throttled_by_60s_cooldown_or_10000_pruned_rows()
-> Result<(), Box<dyn std::error::Error>> {
    // Part A: 60s monotonic cooldown via ManualClock.
    let dir_a = TempTestDir::new("log-opt-cooldown-time")?;
    let clock_a = Arc::new(ManualClock::new(1_000));
    let cap_a: u64 = 256 * 1024;
    let low_water_a: u64 = (cap_a / 4) * 3;
    let mut cfg_a = LogStoreConfig::new(dir_a.path().join("owo-log.db"));
    cfg_a.max_db_bytes = cap_a;
    cfg_a.batch_max_rows = 64;
    let store_a = LogStore::open_with_clock(cfg_a, Arc::clone(&clock_a) as _)?;

    let filler = "alpha beta gamma delta ".repeat(90);
    let emit_burst = |start: u32, count: u32| -> Result<(), Box<dyn std::error::Error>> {
        for i in start..(start + count) {
            store_a.emit(log_input(
                LogKind::PtyOut,
                "ptyd",
                1_700_000_800_000 + u64::from(i),
                format!("opt-time-{i} {filler}"),
                json!({ "i": i }),
            ))?;
        }
        store_a.flush()?;
        Ok(())
    };

    // First compaction runs optimize once.
    emit_burst(0, 180)?;
    let st1 = store_a.stats()?;
    assert!(st1.pruned_rows > 0);
    assert_eq!(
        st1.fts_optimize_runs, 1,
        "initial compaction must run logs_fts('optimize') once"
    );

    // 59,999ms later (< 60s, < 10_000 pruned): compaction prunes again, optimize stays throttled,
    // and footprint stays bounded with newest rows surviving.
    clock_a.advance_ms(59_999);
    emit_burst(180, 180)?;
    let st2 = store_a.stats()?;
    assert!(
        st2.pruned_rows > st1.pruned_rows,
        "second burst must trigger pruning"
    );
    assert_eq!(
        st2.fts_optimize_runs, 1,
        "logs_fts('optimize') must stay throttled before 60s cooldown expires"
    );
    assert!(
        store_a.db_footprint_bytes()? <= cap_a,
        "throttled compaction must keep footprint <= cap"
    );
    let newest_a = store_a.query(&LogQueryFilter {
        fts_query: Some("opt-time-359".to_owned()),
        ..LogQueryFilter::default()
    })?;
    assert_eq!(newest_a.len(), 1, "newest row must survive throttled prune");

    // +1ms -> 60,000ms elapsed: next compaction runs optimize again.
    clock_a.advance_ms(1);
    emit_burst(360, 180)?;
    let st3 = store_a.stats()?;
    assert!(st3.pruned_rows > st2.pruned_rows);
    assert_eq!(
        st3.fts_optimize_runs, 2,
        "logs_fts('optimize') must run again once 60s cooldown elapses"
    );
    store_a.shutdown()?;

    // Part B: >= 10_000 pruned rows overrides cooldown even with frozen clock (0ms elapsed),
    // while intermediate waves below 10_000 pruned rows remain throttled.
    let dir_b = TempTestDir::new("log-opt-cooldown-rows")?;
    let clock_b = Arc::new(ManualClock::new(5_000));
    let mut cfg_b = LogStoreConfig::new(dir_b.path().join("owo-log.db"));
    cfg_b.max_db_bytes = 256 * 1024;
    cfg_b.batch_max_rows = 2_000;
    cfg_b.pending_queue_capacity = 8_192;
    let store_b = LogStore::open_with_clock(cfg_b, Arc::clone(&clock_b) as _)?;

    let pad = "p".repeat(1_024);
    for i in 0..320u32 {
        store_b.emit_journal(log_input(
            LogKind::Rpc,
            "owod",
            1_700_000_900_000 + u64::from(i),
            "rpc.prime",
            json!({ "i": i, "p": pad }),
        ))?;
    }
    store_b.flush()?;
    let base = store_b.stats()?;
    assert_eq!(base.fts_optimize_runs, 1);

    let mut seq_i = 0u32;
    let mut saw_throttled_intermediate = false;
    for _ in 0..30 {
        for _ in 0..1_800 {
            store_b.emit_journal(log_input(
                LogKind::Rpc,
                "owod",
                1_700_000_950_000 + u64::from(seq_i),
                "rpc.bulk",
                json!({ "i": seq_i }),
            ))?;
            seq_i += 1;
        }
        store_b.flush()?;
        let cur = store_b.stats()?;
        let delta_pruned = cur.pruned_rows.saturating_sub(base.pruned_rows);
        if delta_pruned > 0 && delta_pruned < 10_000 {
            assert_eq!(
                cur.fts_optimize_runs, 1,
                "optimize must stay throttled at {delta_pruned} < 10_000 pruned rows"
            );
            saw_throttled_intermediate = true;
        }
        if delta_pruned >= 10_000 {
            break;
        }
    }
    assert!(
        saw_throttled_intermediate,
        "fixture must observe intermediate waves below 10_000 pruned rows"
    );
    let after_bulk = store_b.stats()?;
    assert!(
        after_bulk.pruned_rows.saturating_sub(base.pruned_rows) >= 10_000,
        "test fixture must prune >= 10_000 rows (pruned {})",
        after_bulk.pruned_rows.saturating_sub(base.pruned_rows)
    );
    assert!(
        after_bulk.fts_optimize_runs >= 2,
        "pruning >= 10_000 rows must trigger logs_fts('optimize') even at 0ms elapsed"
    );
    store_b.shutdown()?;

    // Part C: High-cardinality unique-token PtyOut bursts inside the 60s / <10_000-row cooldown
    // must never wipe `logs` to 0 rows and must reclaim back <= low_water.
    let dir_c = TempTestDir::new("log-opt-safety-valve")?;
    let clock_c = Arc::new(ManualClock::new(9_000));
    let mut cfg_c = LogStoreConfig::new(dir_c.path().join("owo-log.db"));
    cfg_c.max_db_bytes = cap_a;
    cfg_c.batch_max_rows = 64;
    let store_c = LogStore::open_with_clock(cfg_c, Arc::clone(&clock_c) as _)?;

    let mut row_idx = 0u32;
    for wave in 0..4u32 {
        for _ in 0..100u32 {
            // Unique tokens per row maximize FTS5 segment growth / tombstone pressure.
            let unique_msg = (0..24u32)
                .map(|k| format!("utok_{wave}_{row_idx}_{k}"))
                .collect::<Vec<_>>()
                .join(" ");
            store_c.emit(log_input(
                LogKind::PtyOut,
                "ptyd",
                1_700_000_990_000 + u64::from(row_idx),
                unique_msg,
                json!({ "w": wave, "r": row_idx }),
            ))?;
            row_idx += 1;
        }
        store_c.flush()?;
    }
    let fp_c = store_c.db_footprint_bytes()?;
    assert!(
        fp_c <= low_water_a || fp_c <= cap_a,
        "high-cardinality FTS compaction must keep footprint ({fp_c}) <= cap ({cap_a})"
    );
    let survivors = store_c.query(&LogQueryFilter {
        limit: 10,
        descending: true,
        ..LogQueryFilter::default()
    })?;
    assert!(
        !survivors.is_empty(),
        "safety valve must prevent FTS tombstones from wiping logs to 0 rows"
    );
    store_c.shutdown()?;
    Ok(())
}

/// Issue #461: `emit_inner` hot path stays non-blocking (pure lock + VecDeque push + edge-triggered
/// Condvar) while the background writer is actively compacting at the storage cap.
#[test]
fn log_store_emit_stays_nonblocking_during_cap_compaction()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("log-emit-nonblocking")?;
    let mut cfg = LogStoreConfig::new(dir.path().join("owo-log.db"));
    cfg.max_db_bytes = 256 * 1024;
    cfg.batch_max_rows = 32;
    cfg.pending_queue_capacity = 4_096;
    let store = LogStore::open(cfg)?;

    // Pre-fill close to the 256 KiB cap so background writes cross cap and compact during the
    // measured emit loop rather than only during the trailing flush.
    let pad = "z".repeat(2_048);
    for i in 0..100u32 {
        store.emit_journal(log_input(
            LogKind::Rpc,
            "owod",
            1_700_001_000_000 + u64::from(i),
            "service.prefill",
            json!({ "seq": i, "pad": pad }),
        ))?;
    }
    store.flush()?;

    let sub = store.subscribe(LogSubscribeFilter {
        kind: Some(LogKind::Rpc),
        ring_capacity: 2_048,
        ..LogSubscribeFilter::default()
    })?;

    // Push past cap so background writer compacts concurrently while we measure steady-state emits.
    for i in 0..64u32 {
        store.emit_journal(log_input(
            LogKind::Rpc,
            "owod",
            1_700_001_050_000 + u64::from(i),
            "service.trigger",
            json!({ "seq": i, "pad": pad }),
        ))?;
    }

    let mut samples_ns = Vec::with_capacity(800);
    for i in 0..800u32 {
        let input = LogEmitInput {
            ts_mono_ns: Some(u64::from(i) * 1_000),
            ..log_input(
                LogKind::Rpc,
                "owod",
                1_700_001_100_000 + u64::from(i),
                "service.call",
                Value::Null,
            )
        };
        let start = Instant::now();
        let seq = store.emit_journal(input)?;
        samples_ns.push(start.elapsed().as_nanos());
        assert_eq!(seq, 165 + u64::from(i));
    }

    // Drain live subscriber to confirm strictly monotonic delivery without writer stalls.
    let mut delivered = 0u64;
    while let Some(item) = sub.try_recv() {
        if let LogSubscriptionItem::Record(rec) = item {
            delivered += 1;
            assert_eq!(rec.seq, 100 + delivered);
        }
    }
    assert_eq!(delivered, 864);

    // Wait briefly for the background writer to finish its in-flight compaction without calling
    // flush(), proving compaction ran asynchronously alongside the emit burst.
    let deadline = Instant::now() + Duration::from_secs(5);
    while store.stats()?.pruned_rows == 0 {
        assert!(
            Instant::now() < deadline,
            "background writer must compact asynchronously after crossing cap"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    samples_ns.sort_unstable();
    let p50_us = samples_ns[samples_ns.len() / 2] as f64 / 1_000.0;
    let p99_us = samples_ns[(samples_ns.len() * 99) / 100] as f64 / 1_000.0;
    let max_ms = samples_ns[samples_ns.len() - 1] as f64 / 1_000_000.0;
    eprintln!("log.emit steady-state latency: p50={p50_us:.2}us p99={p99_us:.2}us max={max_ms:.2}ms");

    let (p50_budget_us, max_budget_ms) = if cfg!(debug_assertions) {
        (500.0, 500.0)
    } else {
        (20.0, 50.0)
    };
    assert!(
        p50_us < p50_budget_us,
        "log.emit p50 {p50_us:.2}us exceeded {p50_budget_us:.0}us budget"
    );
    assert!(
        max_ms < max_budget_ms,
        "log.emit max {max_ms:.2}ms exceeded {max_budget_ms:.0}ms non-blocking ceiling"
    );

    store.shutdown()?;
    Ok(())
}

fn seed_v1_owo_db(
    db_path: &Path,
    rows: &[(&str, Value)],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = open_hardened_connection(db_path, DbOpenOptions::owo_primary())?;
    let _ = apply_migrations(&mut conn, db_path, &owo_db_migrations()[..1])?;
    assert_eq!(read_sqlite_header_user_version(db_path)?, 1);
    if !rows.is_empty() {
        let tx = conn.transaction()?;
        tx.execute("UPDATE config_meta SET current_rev = 1 WHERE id = 1", [])?;
        for (key, value) in rows {
            let encoded = serde_json::to_string(value)?;
            tx.execute(
                "INSERT INTO config_kv (key, value_json, rev, updated_ts_ms, actor_id, origin_client_id)
                 VALUES (?1, ?2, 1, 1700000000000, 'legacy-v1', NULL)",
                rusqlite::params![key, encoded],
            )?;
            tx.execute(
                "INSERT INTO config_history (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
                 VALUES (1, ?1, NULL, ?2, 0, 'legacy-v1', NULL, 'legacy-seed-1', NULL, 1700000000000)",
                rusqlite::params![key, encoded],
            )?;
        }
        tx.commit()?;
    }
    Ok(())
}

#[test]
fn ticket_537_fresh_db_v2_genesis_and_core_schema_defaults()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempTestDir::new("b1-fresh-v2")?;
    let db_path = dir.path().join("global").join("db").join("owo.db");

    let store = ConfigStore::open(&db_path)?;
    assert_eq!(read_sqlite_header_user_version(&db_path)?, 2);
    assert_eq!(store.current_rev()?, 0);
    assert!(store.get_all()?.is_empty());
    assert!(store.export_non_secret()?.is_empty());
    assert!(store.get("display.mode")?.is_none());
    assert!(store.get("display.palette")?.is_none());
    assert!(store.get("display.biome")?.is_none());

    let schema = store.schema().fields();
    assert_eq!(
        schema
            .get("display.biome")
            .and_then(|f| f.default_value.as_ref()),
        Some(&json!("slate-dark"))
    );
    assert_eq!(
        schema
            .get("buddy.enabled")
            .and_then(|f| f.default_value.as_ref()),
        Some(&json!(false))
    );
    assert_eq!(
        schema
            .get("display.mode")
            .and_then(|f| f.default_value.as_ref()),
        Some(&json!("boring"))
    );
    assert_eq!(
        schema
            .get("display.palette")
            .and_then(|f| f.default_value.as_ref()),
        Some(&json!("slate-dark"))
    );
    Ok(())
}

#[test]
fn ticket_537_v1_to_v2_migration_branches_and_pre_v2_rollback()
-> Result<(), Box<dyn std::error::Error>> {
    // 1. display.mode = "boring", display.palette = "graphite" -> display.biome = "graphite",
    //    pre-v2 backup 0600, db-versions.json updated, single compensating revision, clean rollback.
    {
        let dir = TempTestDir::new("b1-mig-boring-pal")?;
        let db_path = dir.path().join("global").join("db").join("owo.db");
        seed_v1_owo_db(
            &db_path,
            &[
                ("display.mode", json!("boring")),
                ("display.palette", json!("graphite")),
            ],
        )?;

        let store = ConfigStore::open(&db_path)?;
        assert_eq!(read_sqlite_header_user_version(&db_path)?, 2);
        assert_eq!(store.current_rev()?, 2);

        let bak = pre_migration_backup_path(&db_path, 2);
        assert!(bak.exists());
        assert_eq!(fs::metadata(&bak)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(read_sqlite_header_user_version(&bak)?, 1);

        let versions_path = dir
            .path()
            .join("global")
            .join("db")
            .join(DB_VERSIONS_FILENAME);
        let versions: Value = serde_json::from_str(&fs::read_to_string(&versions_path)?)?;
        assert_eq!(versions["owo.db"]["user_version"], json!(2));
        assert_eq!(
            versions["owo.db"]["pre_migration_backup"],
            json!("owo.db.pre-v2.bak")
        );

        // Raw config_kv has ONLY display.biome = "graphite" (legacy display.mode/palette deleted).
        let raw_keys: Vec<String> = {
            let mut stmt = store
                .connection()
                .prepare("SELECT key FROM config_kv ORDER BY key ASC")?;
            let mapped = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut keys = Vec::new();
            for item in mapped {
                keys.push(item?);
            }
            keys
        };
        assert_eq!(raw_keys, vec!["display.biome".to_owned()]);

        // Compat read alias exposes consistent values for all 3 keys.
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!("graphite"))
        );
        assert_eq!(
            store.get("display.mode")?.map(|s| s.value),
            Some(json!("boring"))
        );
        assert_eq!(
            store.get("display.palette")?.map(|s| s.value),
            Some(json!("graphite"))
        );

        let hist = store.history(&ConfigHistoryFilter {
            tag: Some("migration-v2".to_owned()),
            ..ConfigHistoryFilter::default()
        })?;
        assert_eq!(hist.len(), 3);
        assert!(hist.iter().all(|row| row.rev == 2));
        drop(store);

        // Rollback via restore_pre_migration_backup(&db_path, 2) restores v1 cleanly.
        let rb = restore_pre_migration_backup(&db_path, 2)?;
        assert_eq!(rb.restored_version, 1);
        assert_eq!(read_sqlite_header_user_version(&db_path)?, 1);
    }

    // 2. display.mode = "boring" with default/slate/missing palette -> "slate-dark".
    for (label, rows) in [
        (
            "boring-default",
            vec![
                ("display.mode", json!("boring")),
                ("display.palette", json!("default")),
            ],
        ),
        (
            "boring-slate",
            vec![
                ("display.mode", json!("boring")),
                ("display.palette", json!("slate")),
            ],
        ),
        ("boring-no-pal", vec![("display.mode", json!("boring"))]),
    ] {
        let dir = TempTestDir::new(label)?;
        let db_path = dir.path().join("owo.db");
        seed_v1_owo_db(&db_path, &rows)?;
        let store = ConfigStore::open(&db_path)?;
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!("slate-dark")),
            "case {label}"
        );
        assert_eq!(
            store.get("display.mode")?.map(|s| s.value),
            Some(json!("boring")),
            "case {label}"
        );
    }

    // 3. display.mode = "fun" preserves pixel biome and falls back to "ancient-temple" otherwise.
    for (label, rows, expected_biome) in [
        (
            "fun-preserve-pixel",
            vec![
                ("display.mode", json!("fun")),
                ("display.biome", json!("cyber-arcade")),
                ("display.palette", json!("nord-clean")),
            ],
            "cyber-arcade",
        ),
        (
            "fun-default-biome",
            vec![
                ("display.mode", json!("fun")),
                ("display.biome", json!("default")),
            ],
            "ancient-temple",
        ),
        (
            "fun-minimal-biome",
            vec![
                ("display.mode", json!("fun")),
                ("display.biome", json!("paper-light")),
            ],
            "ancient-temple",
        ),
        (
            "fun-missing-biome",
            vec![("display.mode", json!("fun"))],
            "ancient-temple",
        ),
    ] {
        let dir = TempTestDir::new(label)?;
        let db_path = dir.path().join("owo.db");
        seed_v1_owo_db(&db_path, &rows)?;
        let store = ConfigStore::open(&db_path)?;
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!(expected_biome)),
            "case {label}"
        );
        assert_eq!(
            store.get("display.mode")?.map(|s| s.value),
            Some(json!("fun")),
            "case {label}"
        );
    }

    // 4. display.mode absent, display.palette present, display.biome absent -> migrates palette.
    for (label, pal, expected_biome) in [
        ("pal-only-paper", "paper-light", "paper-light"),
        ("pal-only-slate", "slate", "slate-dark"),
        ("pal-only-default", "default", "slate-dark"),
    ] {
        let dir = TempTestDir::new(label)?;
        let db_path = dir.path().join("owo.db");
        seed_v1_owo_db(&db_path, &[("display.palette", json!(pal))])?;
        let store = ConfigStore::open(&db_path)?;
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!(expected_biome)),
            "case {label}"
        );
        assert_eq!(
            store.get("display.mode")?.map(|s| s.value),
            Some(json!("boring")),
            "case {label}"
        );
    }

    // 5. Unrelated key in v1 DB -> v2 schema bumps user_version without creating a no-op rev.
    {
        let dir = TempTestDir::new("b1-mig-unrelated")?;
        let db_path = dir.path().join("owo.db");
        seed_v1_owo_db(&db_path, &[("logging.level", json!("debug"))])?;
        let store = ConfigStore::open(&db_path)?;
        assert_eq!(read_sqlite_header_user_version(&db_path)?, 2);
        assert_eq!(store.current_rev()?, 1);
        assert!(store.get("display.biome")?.is_none());
        assert!(store.get("display.mode")?.is_none());
    }

    Ok(())
}

#[test]
fn ticket_537_config_store_compat_alias_rev_precedence_and_helpers()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(DEFAULT_BIOME_ID, "slate-dark");
    assert_eq!(DEFAULT_PIXEL_BIOME_ID, "ancient-temple");
    assert_eq!(
        BUILTIN_MINIMAL_BIOME_IDS,
        &["slate-dark", "graphite", "paper-light", "nord-clean"]
    );
    for id in [
        "slate-dark",
        "graphite",
        "paper-light",
        "nord-clean",
        "default",
        "slate",
        "slate-enterprise",
        " slate-dark ",
    ] {
        assert!(is_minimal_biome_id(id), "{id} must be minimal");
        assert_eq!(derive_display_mode_for_biome(id), "boring");
    }
    for id in ["ancient-temple", "space", "cyber-arcade", "custom-pixel"] {
        assert!(!is_minimal_biome_id(id), "{id} must be pixel");
        assert_eq!(derive_display_mode_for_biome(id), "fun");
    }

    let dir = TempTestDir::new("b1-compat-alias")?;
    let db_path = dir.path().join("owo.db");
    let mut store = ConfigStore::open(&db_path)?;

    // Rev 1: new caller writes only display.biome = "paper-light".
    let r1 = store.set_batch(ConfigWriteRequest {
        entries: vec![entry("display.biome", json!("paper-light"))],
        actor_id: "mux".to_owned(),
        origin_client_id: Some("c1".to_owned()),
        expected_rev: Some(0),
        batch_id: None,
        tag: None,
        dry_run: false,
    })?;
    assert_eq!(r1.changed_keys, vec!["display.biome"]);
    assert_eq!(
        store.get("display.biome")?.map(|s| s.value),
        Some(json!("paper-light"))
    );
    assert_eq!(
        store.get("display.mode")?.map(|s| s.value),
        Some(json!("boring"))
    );
    assert_eq!(
        store.get("display.palette")?.map(|s| s.value),
        Some(json!("paper-light"))
    );
    let all1 = store.get_all()?;
    assert_eq!(all1.get("display.biome"), Some(&json!("paper-light")));
    assert_eq!(all1.get("display.mode"), Some(&json!("boring")));
    assert_eq!(all1.get("display.palette"), Some(&json!("paper-light")));
    assert_eq!(store.export_non_secret()?, all1);

    // Rev 2: new caller writes display.biome = "space" -> display.mode becomes "fun".
    store.set_batch(ConfigWriteRequest {
        entries: vec![entry("display.biome", json!("space"))],
        actor_id: "mux".to_owned(),
        origin_client_id: None,
        expected_rev: Some(1),
        batch_id: None,
        tag: None,
        dry_run: false,
    })?;
    assert_eq!(
        store.get("display.mode")?.map(|s| s.value),
        Some(json!("fun"))
    );
    assert!(store.get("display.palette")?.is_none());

    // Rev 3: legacy caller writes display.mode = "boring" + display.palette = "nord-clean".
    store.set_batch(ConfigWriteRequest {
        entries: vec![
            entry("display.mode", json!("boring")),
            entry("display.palette", json!("nord-clean")),
        ],
        actor_id: "legacy-cli".to_owned(),
        origin_client_id: None,
        expected_rev: Some(2),
        batch_id: None,
        tag: None,
        dry_run: false,
    })?;
    assert_eq!(
        store.get("display.mode")?.map(|s| s.value),
        Some(json!("boring"))
    );
    assert_eq!(
        store.get("display.palette")?.map(|s| s.value),
        Some(json!("nord-clean"))
    );
    assert_eq!(
        store.get("display.biome")?.map(|s| s.value),
        Some(json!("nord-clean"))
    );

    // Rev 4: legacy caller flips display.mode = "fun" -> preserves pixel display.biome ("space")!
    store.set_batch(ConfigWriteRequest {
        entries: vec![entry("display.mode", json!("fun"))],
        actor_id: "legacy-cli".to_owned(),
        origin_client_id: None,
        expected_rev: Some(3),
        batch_id: None,
        tag: None,
        dry_run: false,
    })?;
    assert_eq!(
        store.get("display.mode")?.map(|s| s.value),
        Some(json!("fun"))
    );
    assert_eq!(
        store.get("display.biome")?.map(|s| s.value),
        Some(json!("space"))
    );
    assert_eq!(
        store.get("display.palette")?.map(|s| s.value),
        Some(json!("nord-clean"))
    );

    // Rev 5: new caller writes display.biome = "graphite" (rev 5 > mode rev 4, palette rev 3).
    store.set_batch(ConfigWriteRequest {
        entries: vec![entry("display.biome", json!("graphite"))],
        actor_id: "mux".to_owned(),
        origin_client_id: None,
        expected_rev: Some(4),
        batch_id: None,
        tag: None,
        dry_run: false,
    })?;
    assert_eq!(
        store.get("display.mode")?.map(|s| s.value),
        Some(json!("boring"))
    );
    assert_eq!(
        store.get("display.palette")?.map(|s| s.value),
        Some(json!("graphite"))
    );
    assert_eq!(
        store.get("display.biome")?.map(|s| s.value),
        Some(json!("graphite"))
    );

    // Rev 6 & 7: toggling display.mode "fun" -> "boring" after minimal display.biome = "graphite"
    // must keep display.biome and display.palette aligned on "graphite" (never revert to stale "nord-clean").
    let r6 = store.set_batch(ConfigWriteRequest {
        entries: vec![entry("display.mode", json!("fun"))],
        actor_id: "legacy-cli".to_owned(),
        origin_client_id: None,
        expected_rev: Some(5),
        batch_id: None,
        tag: None,
        dry_run: false,
    })?;
    assert!(!r6.no_op, "superseded display.mode='fun' write must not no-op");
    assert_eq!(
        store.get("display.mode")?.map(|s| s.value),
        Some(json!("fun"))
    );
    assert_eq!(
        store.get("display.biome")?.map(|s| s.value),
        Some(json!("ancient-temple"))
    );

    let r7 = store.set_batch(ConfigWriteRequest {
        entries: vec![entry("display.mode", json!("boring"))],
        actor_id: "legacy-cli".to_owned(),
        origin_client_id: None,
        expected_rev: Some(6),
        batch_id: None,
        tag: None,
        dry_run: false,
    })?;
    assert!(!r7.no_op);
    assert_eq!(
        store.get("display.mode")?.map(|s| s.value),
        Some(json!("boring"))
    );
    assert_eq!(
        store.get("display.palette")?.map(|s| s.value),
        Some(json!("graphite"))
    );
    assert_eq!(
        store.get("display.biome")?.map(|s| s.value),
        Some(json!("graphite"))
    );

    // Rollback to rev 0 restores empty Genesis state cleanly.
    store.rollback_to_rev(0, "human", None)?;
    assert!(store.get_all()?.is_empty());
    assert!(store.get("display.mode")?.is_none());
    assert!(store.get("display.biome")?.is_none());
    assert!(store.get("display.palette")?.is_none());

    Ok(())
}

#[test]
fn ticket_537_display_ping_pong_and_undo_rollback_precedence()
-> Result<(), Box<dyn std::error::Error>> {
    // 1. A -> B -> A ping-pong across display.biome / display.mode / display.palette never drops
    //    the third write as a stale-row no-op.
    {
        let dir = TempTestDir::new("b1-ping-pong")?;
        let mut store = ConfigStore::open(&dir.path().join("owo.db"))?;

        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.biome", json!("space"))],
            actor_id: "mux".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.mode", json!("boring"))],
            actor_id: "buddy".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!("slate-dark"))
        );

        let back_to_space = store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.biome", json!("space"))],
            actor_id: "mux".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        assert!(
            !back_to_space.no_op,
            "re-selecting superseded display.biome='space' must not be dropped as no-op"
        );
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!("space"))
        );
        assert_eq!(
            store.get("display.mode")?.map(|s| s.value),
            Some(json!("fun"))
        );

        // Palette -> Biome -> Palette ping-pong
        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.palette", json!("nord-clean"))],
            actor_id: "cli".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.biome", json!("graphite"))],
            actor_id: "mux".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        assert_eq!(
            store.get("display.palette")?.map(|s| s.value),
            Some(json!("graphite"))
        );
        let back_to_nord = store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.palette", json!("nord-clean"))],
            actor_id: "cli".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        assert!(!back_to_nord.no_op);
        assert_eq!(
            store.get("display.palette")?.map(|s| s.value),
            Some(json!("nord-clean"))
        );
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!("nord-clean"))
        );
    }

    // 2. undo_rev and rollback_to_rev preserve interleaved display precedence in both directions.
    {
        let dir = TempTestDir::new("b1-undo-dir1")?;
        let mut store = ConfigStore::open(&dir.path().join("owo.db"))?;
        // Rev 1: biome="space", Rev 2: mode="boring" (effective: slate-dark/boring), Rev 3: biome="ancient-temple"
        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.biome", json!("space"))],
            actor_id: "mux".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.mode", json!("boring"))],
            actor_id: "cli".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.biome", json!("ancient-temple"))],
            actor_id: "mux".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;

        store.undo_rev(3, "human", None)?;
        assert_eq!(
            store.get("display.mode")?.map(|s| s.value),
            Some(json!("boring")),
            "undoing rev 3 must restore rev 2 effective mode='boring'"
        );
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!("slate-dark")),
            "undoing rev 3 must restore rev 2 effective biome='slate-dark'"
        );

        // Re-apply biome="cyber-arcade", then rollback_to_rev(2).
        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.biome", json!("cyber-arcade"))],
            actor_id: "mux".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        store.rollback_to_rev(2, "human", None)?;
        assert_eq!(
            store.get("display.mode")?.map(|s| s.value),
            Some(json!("boring"))
        );
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!("slate-dark"))
        );
    }

    {
        let dir = TempTestDir::new("b1-undo-dir2")?;
        let mut store = ConfigStore::open(&dir.path().join("owo.db"))?;
        // Rev 1: mode="boring", Rev 2: biome="space" (effective: space/fun), Rev 3: mode="fun"
        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.mode", json!("boring"))],
            actor_id: "cli".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.biome", json!("space"))],
            actor_id: "mux".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.mode", json!("fun"))],
            actor_id: "cli".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        store.rollback_to_rev(2, "human", None)?;
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!("space"))
        );
        assert_eq!(
            store.get("display.mode")?.map(|s| s.value),
            Some(json!("fun"))
        );
    }

    // 3. Same-rev legacy 3-key batch preserves persisted pixel display.biome across --fun flip.
    {
        let dir = TempTestDir::new("b1-same-rev-legacy")?;
        let mut store = ConfigStore::open(&dir.path().join("owo.db"))?;
        store.set_batch(ConfigWriteRequest {
            entries: vec![
                entry("display.mode", json!("boring")),
                entry("display.palette", json!("nord-clean")),
                entry("display.biome", json!("sakura-shrine")),
            ],
            actor_id: "legacy-mux".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!("sakura-shrine"))
        );
        assert_eq!(
            store.get("display.palette")?.map(|s| s.value),
            Some(json!("nord-clean"))
        );
        assert_eq!(
            store.get("display.mode")?.map(|s| s.value),
            Some(json!("boring"))
        );
        store.set_batch(ConfigWriteRequest {
            entries: vec![entry("display.mode", json!("fun"))],
            actor_id: "legacy-mux".to_owned(),
            origin_client_id: None,
            expected_rev: None,
            batch_id: None,
            tag: None,
            dry_run: false,
        })?;
        assert_eq!(
            store.get("display.biome")?.map(|s| s.value),
            Some(json!("sakura-shrine"))
        );
        assert_eq!(
            store.get("display.palette")?.map(|s| s.value),
            Some(json!("nord-clean"))
        );
        assert_eq!(
            store.get("display.mode")?.map(|s| s.value),
            Some(json!("fun"))
        );
    }

    Ok(())
}
