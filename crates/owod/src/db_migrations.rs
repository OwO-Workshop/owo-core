//! Hardened SQLite connection lifecycle, forward-only migrations, pre-migration
//! `VACUUM INTO` backups, `db-versions.json`, and `.lkg` recovery (`CHARTER.md` §4, §10.3).
//!
//! Delegates all hardened filesystem operations and SQLite lifecycle machinery to [`owo_sqlite`]
//! and [`owo_ctl::sqlite_fs`], defining only `owod`-specific database paths, open profiles, and
//! the forward-only `owo.db` schema migration table.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

pub use owo_sqlite::SqliteError as DbError;
pub use owo_sqlite::{
    DB_VERSIONS_FILENAME, DEFAULT_BUSY_TIMEOUT_MS, DbVersionRecord, Migration, MigrationOutcome,
    RecoveryReport, apply_migrations, lkg_path, open_readonly_connection,
    pre_migration_backup_path, read_pragma_user_version, read_sqlite_header_user_version,
    recover_from_lkg, restore_pre_migration_backup, verify_quick_check, wal_checkpoint_truncate,
    write_lkg_checkpoint,
};

pub(crate) use owo_sqlite::update_db_versions_json;

/// Canonical primary database filename under `~/.owo/global/db/`.
pub const OWO_DB_FILENAME: &str = "owo.db";

/// Canonical isolated log database filename under `~/.owo/global/db/`.
pub const OWO_LOG_DB_FILENAME: &str = "owo-log.db";

/// Current `PRAGMA user_version` schema version for `owo.db`.
pub const OWO_DB_SCHEMA_VERSION: u32 = 3;

/// Connection hardening and durability flags for `owod` databases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbOpenOptions {
    pub fullfsync: bool,
    pub incremental_auto_vacuum: bool,
    pub synchronous_full: bool,
    pub busy_timeout_ms: u32,
}

impl DbOpenOptions {
    /// Durability profile for primary `~/.owo/global/db/owo.db` (`WAL`, `fullfsync=ON`, `FULL`).
    #[must_use]
    pub const fn owo_primary() -> Self {
        Self {
            fullfsync: true,
            incremental_auto_vacuum: false,
            synchronous_full: true,
            busy_timeout_ms: DEFAULT_BUSY_TIMEOUT_MS,
        }
    }

    /// High-throughput bounded profile for `~/.owo/global/db/owo-log.db`
    /// (`WAL`, `auto_vacuum=INCREMENTAL`, `NORMAL`).
    #[must_use]
    pub const fn owo_log() -> Self {
        Self {
            fullfsync: false,
            incremental_auto_vacuum: true,
            synchronous_full: false,
            busy_timeout_ms: DEFAULT_BUSY_TIMEOUT_MS,
        }
    }
}

/// Forward-only schema migrations for `owo.db`:
/// - `v1`: Genesis display-blind tables (`config_kv`, `config_meta`, `config_history`,
///   `components`, `hosts`, `workspaces`).
/// - `v2`: Unify legacy `display.mode` / `display.palette` into canonical `display.biome`
///   with a single compensating `config_history` revision when any row changes.
/// - `v3`: Unify pre-v3 minimal `display.biome` preset slugs (`slate-dark`, `graphite`,
///   `paper-light`, `nord-clean`, `high-contrast`, legacy aliases) into Biome #1
///   (`display.biome = "minimal"`) + `display.color_scheme = <preset>` in one atomic batch.
const OWO_DB_MIGRATIONS: [Migration; 3] = [
    Migration {
        version: 1,
        name: "genesis_config_and_registry",
        sql: r#"
CREATE TABLE IF NOT EXISTS config_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    current_rev INTEGER NOT NULL DEFAULT 0
);
INSERT OR IGNORE INTO config_meta (id, current_rev) VALUES (1, 0);

CREATE TABLE IF NOT EXISTS config_kv (
    key TEXT PRIMARY KEY NOT NULL,
    value_json TEXT NOT NULL,
    rev INTEGER NOT NULL,
    updated_ts_ms INTEGER NOT NULL,
    actor_id TEXT NOT NULL,
    origin_client_id TEXT
);

CREATE TABLE IF NOT EXISTS config_history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    rev INTEGER NOT NULL,
    key TEXT NOT NULL,
    old_val TEXT,
    new_val TEXT NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0,
    actor_id TEXT NOT NULL,
    origin_client_id TEXT,
    batch_id TEXT NOT NULL,
    tag TEXT,
    ts_ms INTEGER NOT NULL,
    undone_by_rev INTEGER
);
CREATE INDEX IF NOT EXISTS idx_config_history_rev ON config_history(rev);
CREATE INDEX IF NOT EXISTS idx_config_history_batch_id ON config_history(batch_id);
CREATE INDEX IF NOT EXISTS idx_config_history_key_rev ON config_history(key, rev);
CREATE INDEX IF NOT EXISTS idx_config_history_actor_rev ON config_history(actor_id, rev);
CREATE INDEX IF NOT EXISTS idx_config_history_tag ON config_history(tag);

CREATE TABLE IF NOT EXISTS components (
    component_id TEXT PRIMARY KEY NOT NULL,
    manifest_path TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    updated_ts_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS hosts (
    host_id TEXT PRIMARY KEY NOT NULL,
    transport TEXT NOT NULL DEFAULT 'local',
    config_json TEXT NOT NULL DEFAULT '{}',
    updated_ts_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS workspaces (
    host_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    local_root_path TEXT NOT NULL,
    updated_ts_ms INTEGER NOT NULL,
    PRIMARY KEY (host_id, workspace_id)
);
"#,
    },
    Migration {
        version: 2,
        name: "unify_display_biome_v2",
        sql: r#"
CREATE TEMP TABLE _owo_v2_mig AS
WITH raw AS (
    SELECT
        (SELECT value_json FROM config_kv WHERE key = 'display.mode') AS mode_raw,
        (SELECT value_json FROM config_kv WHERE key = 'display.palette') AS pal_raw,
        (SELECT value_json FROM config_kv WHERE key = 'display.biome') AS biome_raw,
        (SELECT current_rev FROM config_meta WHERE id = 1) AS cur_rev,
        MAX(0, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)) AS ts_ms
),
parsed AS (
    SELECT
        mode_raw,
        pal_raw,
        biome_raw,
        cur_rev,
        ts_ms,
        CASE
            WHEN mode_raw IS NOT NULL AND json_valid(mode_raw) AND json_type(mode_raw) = 'text'
            THEN trim(json_extract(mode_raw, '$'))
            ELSE NULL
        END AS mode_str,
        CASE
            WHEN pal_raw IS NOT NULL AND json_valid(pal_raw) AND json_type(pal_raw) = 'text'
            THEN trim(json_extract(pal_raw, '$'))
            ELSE NULL
        END AS pal_str,
        CASE
            WHEN biome_raw IS NOT NULL AND json_valid(biome_raw) AND json_type(biome_raw) = 'text'
            THEN trim(json_extract(biome_raw, '$'))
            ELSE NULL
        END AS biome_str
    FROM raw
),
plan AS (
    SELECT
        mode_raw,
        pal_raw,
        biome_raw,
        cur_rev + 1 AS next_rev,
        ts_ms,
        'migration-v2-unify-display-biome-' || (cur_rev + 1) AS batch_id,
        CASE
            WHEN mode_str = 'boring'
                 OR (mode_raw IS NULL AND pal_raw IS NOT NULL AND biome_raw IS NULL) THEN
                CASE
                    WHEN pal_str IS NULL OR pal_str IN ('', 'default', 'slate') THEN 'slate-dark'
                    ELSE pal_str
                END
            WHEN mode_str = 'fun' THEN
                CASE
                    WHEN biome_str IS NOT NULL
                         AND biome_str != ''
                         AND biome_str NOT IN (
                             'slate-dark', 'graphite', 'paper-light', 'nord-clean',
                             'default', 'slate', 'slate-enterprise'
                         )
                    THEN biome_str
                    ELSE 'ancient-temple'
                END
            ELSE NULL
        END AS target_biome,
        CASE
            WHEN mode_str IN ('boring', 'fun') THEN 1
            ELSE 0
        END AS remove_mode,
        CASE
            WHEN (mode_str IN ('boring', 'fun') OR (mode_raw IS NULL AND biome_raw IS NULL))
                 AND pal_raw IS NOT NULL
            THEN 1
            ELSE 0
        END AS remove_palette
    FROM parsed
)
SELECT
    mode_raw,
    pal_raw,
    biome_raw,
    next_rev,
    ts_ms,
    batch_id,
    CASE WHEN target_biome IS NOT NULL THEN json_quote(target_biome) ELSE NULL END AS target_biome_json,
    CASE
        WHEN target_biome IS NOT NULL
             AND (biome_raw IS NULL OR biome_raw != json_quote(target_biome))
        THEN 1
        ELSE 0
    END AS write_biome,
    remove_mode,
    remove_palette
FROM plan;

UPDATE config_meta
SET current_rev = (SELECT next_rev FROM _owo_v2_mig)
WHERE id = 1
  AND EXISTS (
      SELECT 1 FROM _owo_v2_mig
      WHERE write_biome = 1 OR remove_mode = 1 OR remove_palette = 1
  );

INSERT INTO config_kv (key, value_json, rev, updated_ts_ms, actor_id, origin_client_id)
SELECT 'display.biome', target_biome_json, next_rev, ts_ms, 'owod-migration', NULL
FROM _owo_v2_mig
WHERE write_biome = 1
ON CONFLICT(key) DO UPDATE SET
    value_json = excluded.value_json,
    rev = excluded.rev,
    updated_ts_ms = excluded.updated_ts_ms,
    actor_id = excluded.actor_id,
    origin_client_id = excluded.origin_client_id;

INSERT INTO config_history (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
SELECT next_rev, 'display.biome', biome_raw, target_biome_json, 0, 'owod-migration', NULL, batch_id, 'migration-v2', ts_ms
FROM _owo_v2_mig
WHERE write_biome = 1;

DELETE FROM config_kv
WHERE key = 'display.mode'
  AND EXISTS (SELECT 1 FROM _owo_v2_mig WHERE remove_mode = 1);

INSERT INTO config_history (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
SELECT next_rev, 'display.mode', mode_raw, 'null', 1, 'owod-migration', NULL, batch_id, 'migration-v2', ts_ms
FROM _owo_v2_mig
WHERE remove_mode = 1;

DELETE FROM config_kv
WHERE key = 'display.palette'
  AND EXISTS (SELECT 1 FROM _owo_v2_mig WHERE remove_palette = 1);

INSERT INTO config_history (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
SELECT next_rev, 'display.palette', pal_raw, 'null', 1, 'owod-migration', NULL, batch_id, 'migration-v2', ts_ms
FROM _owo_v2_mig
WHERE remove_palette = 1;

DROP TABLE _owo_v2_mig;
"#,
    },
    Migration {
        version: 3,
        name: "unify_minimal_biome_and_color_scheme_v3",
        sql: r#"
CREATE TEMP TABLE _owo_v3_mig AS
WITH raw AS (
    SELECT
        (SELECT value_json FROM config_kv WHERE key = 'display.biome') AS biome_raw,
        (SELECT value_json FROM config_kv WHERE key = 'display.color_scheme') AS scheme_raw,
        (SELECT current_rev FROM config_meta WHERE id = 1) AS cur_rev,
        MAX(0, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)) AS ts_ms
),
parsed AS (
    SELECT
        biome_raw,
        scheme_raw,
        cur_rev,
        ts_ms,
        CASE
            WHEN biome_raw IS NOT NULL AND json_valid(biome_raw) AND json_type(biome_raw) = 'text'
            THEN lower(trim(json_extract(biome_raw, '$')))
            ELSE NULL
        END AS biome_str,
        CASE
            WHEN scheme_raw IS NOT NULL AND json_valid(scheme_raw) AND json_type(scheme_raw) = 'text'
            THEN lower(trim(json_extract(scheme_raw, '$')))
            ELSE NULL
        END AS scheme_str
    FROM raw
),
plan AS (
    SELECT
        biome_raw,
        scheme_raw,
        cur_rev + 1 AS next_rev,
        ts_ms,
        'migration-v3-unify-minimal-biome-' || (cur_rev + 1) AS batch_id,
        CASE
            WHEN biome_str IN (
                'slate-dark', 'graphite', 'paper-light', 'nord-clean', 'high-contrast',
                'default', 'slate', 'slate-enterprise', 'clean-studio', 'boring', 'classic',
                'mono', 'neutral', 'light', 'paper', 'nord', 'arctic', 'hc', 'wcag', 'aaa', 'contrast'
            ) THEN 'minimal'
            ELSE NULL
        END AS target_biome,
        CASE
            WHEN biome_str IN ('slate-dark', 'graphite', 'paper-light', 'nord-clean', 'high-contrast')
                 AND (scheme_str IS NULL OR scheme_str = '')
            THEN biome_str
            WHEN biome_str IN ('default', 'slate', 'slate-enterprise', 'clean-studio', 'boring', 'classic')
                 AND (scheme_str IS NULL OR scheme_str = '')
            THEN 'slate-dark'
            WHEN biome_str IN ('mono', 'neutral')
                 AND (scheme_str IS NULL OR scheme_str = '')
            THEN 'graphite'
            WHEN biome_str IN ('light', 'paper')
                 AND (scheme_str IS NULL OR scheme_str = '')
            THEN 'paper-light'
            WHEN biome_str IN ('nord', 'arctic')
                 AND (scheme_str IS NULL OR scheme_str = '')
            THEN 'nord-clean'
            WHEN biome_str IN ('hc', 'wcag', 'aaa', 'contrast')
                 AND (scheme_str IS NULL OR scheme_str = '')
            THEN 'high-contrast'
            ELSE NULL
        END AS target_scheme
    FROM parsed
)
SELECT
    biome_raw,
    scheme_raw,
    next_rev,
    ts_ms,
    batch_id,
    CASE WHEN target_biome IS NOT NULL THEN json_quote(target_biome) ELSE NULL END AS target_biome_json,
    CASE WHEN target_scheme IS NOT NULL THEN json_quote(target_scheme) ELSE NULL END AS target_scheme_json,
    CASE
        WHEN target_biome IS NOT NULL AND (biome_raw IS NULL OR biome_raw != json_quote(target_biome))
        THEN 1
        ELSE 0
    END AS write_biome,
    CASE
        WHEN target_scheme IS NOT NULL AND (scheme_raw IS NULL OR scheme_raw != json_quote(target_scheme))
        THEN 1
        ELSE 0
    END AS write_scheme
FROM plan;

UPDATE config_meta
SET current_rev = (SELECT next_rev FROM _owo_v3_mig)
WHERE id = 1
  AND EXISTS (
      SELECT 1 FROM _owo_v3_mig
      WHERE write_biome = 1 OR write_scheme = 1
  );

INSERT INTO config_kv (key, value_json, rev, updated_ts_ms, actor_id, origin_client_id)
SELECT 'display.biome', target_biome_json, next_rev, ts_ms, 'owod-migration', NULL
FROM _owo_v3_mig
WHERE write_biome = 1
ON CONFLICT(key) DO UPDATE SET
    value_json = excluded.value_json,
    rev = excluded.rev,
    updated_ts_ms = excluded.updated_ts_ms,
    actor_id = excluded.actor_id,
    origin_client_id = excluded.origin_client_id;

INSERT INTO config_history (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
SELECT next_rev, 'display.biome', biome_raw, target_biome_json, 0, 'owod-migration', NULL, batch_id, 'migration-v3', ts_ms
FROM _owo_v3_mig
WHERE write_biome = 1;

INSERT INTO config_kv (key, value_json, rev, updated_ts_ms, actor_id, origin_client_id)
SELECT 'display.color_scheme', target_scheme_json, next_rev, ts_ms, 'owod-migration', NULL
FROM _owo_v3_mig
WHERE write_scheme = 1
ON CONFLICT(key) DO UPDATE SET
    value_json = excluded.value_json,
    rev = excluded.rev,
    updated_ts_ms = excluded.updated_ts_ms,
    actor_id = excluded.actor_id,
    origin_client_id = excluded.origin_client_id;

INSERT INTO config_history (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
SELECT next_rev, 'display.color_scheme', scheme_raw, target_scheme_json, 0, 'owod-migration', NULL, batch_id, 'migration-v3', ts_ms
FROM _owo_v3_mig
WHERE write_scheme = 1;

DROP TABLE _owo_v3_mig;
"#,
    },
];

/// Returns the canonical forward-only migration table for `owo.db`.
#[must_use]
pub const fn owo_db_migrations() -> &'static [Migration] {
    &OWO_DB_MIGRATIONS
}

/// Resolves the canonical default `~/.owo/global/db/owo.db` path (honoring `$OWO_HOME`).
pub fn default_owo_db_path() -> Result<PathBuf, DbError> {
    Ok(resolve_global_db_dir()?.join(OWO_DB_FILENAME))
}

/// Resolves the canonical default `~/.owo/global/db/owo-log.db` path (honoring `$OWO_HOME`).
pub fn default_owo_log_db_path() -> Result<PathBuf, DbError> {
    Ok(resolve_global_db_dir()?.join(OWO_LOG_DB_FILENAME))
}

fn resolve_global_db_dir() -> Result<PathBuf, DbError> {
    let root = match std::env::var_os("OWO_HOME") {
        Some(owo_home) if !owo_home.is_empty() => PathBuf::from(owo_home),
        _ => match std::env::var_os("HOME") {
            Some(home) if !home.is_empty() => PathBuf::from(home).join(".owo"),
            _ => {
                return Err(DbError::InvalidPath(
                    "neither OWO_HOME nor non-empty HOME is set in environment".into(),
                ));
            }
        },
    };
    Ok(root.join("global").join("db"))
}

pub(crate) fn wal_path(db_path: &Path) -> PathBuf {
    owo_ctl::sqlite_fs::append_suffix(db_path, "-wal")
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn map_open_options(options: DbOpenOptions) -> owo_sqlite::DbOpenOptions {
    owo_sqlite::DbOpenOptions {
        fullfsync: options.fullfsync,
        incremental_auto_vacuum: options.incremental_auto_vacuum,
        synchronous_full: options.synchronous_full,
        busy_timeout_ms: options.busy_timeout_ms,
        exclusive_writer_lock: false,
    }
}

/// Opens a hardened single-writer SQLite connection under `umask(0o077)` with `0600` file
/// permissions, `0700` parent directory, symlink refusal, `WAL`, and requested durability pragmas.
pub fn open_hardened_connection(
    db_path: &Path,
    options: DbOpenOptions,
) -> Result<Connection, DbError> {
    owo_sqlite::open_hardened_connection(db_path, map_open_options(options))
}

/// Opens `owo.db` with primary durability flags (`0600`, `WAL`, `fullfsync=ON`) and runs all
/// pending forward-only migrations.
pub fn open_owo_db(db_path: &Path) -> Result<(Connection, MigrationOutcome), DbError> {
    let mut conn = open_hardened_connection(db_path, DbOpenOptions::owo_primary())?;
    let outcome = apply_migrations(&mut conn, db_path, owo_db_migrations())?;
    Ok((conn, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn update_db_versions_json_preserves_extra_fields_and_rejects_symlinks_and_022_dirs()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!(
            "oc689-owod-versions-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let _ = fs::remove_dir_all(&base);
        let db_dir = base.join("db");
        fs::create_dir_all(&db_dir)?;
        fs::set_permissions(&db_dir, fs::Permissions::from_mode(0o700))?;

        let versions_path = db_dir.join(DB_VERSIONS_FILENAME);
        let seeded = r#"{
  "owo-log.db": {
    "user_version": 1,
    "updated_ts_ms": 100,
    "future_flag": true,
    "schema_tag": "v99"
  },
  "owo.db": {
    "user_version": 3,
    "updated_ts_ms": 200,
    "sibling_extra": 42
  }
}"#;
        fs::write(&versions_path, seeded)?;
        fs::set_permissions(&versions_path, fs::Permissions::from_mode(0o600))?;

        let log_db = db_dir.join(OWO_LOG_DB_FILENAME);
        update_db_versions_json(&log_db, 2, None)?;

        let parsed: BTreeMap<String, DbVersionRecord> =
            serde_json::from_str(&fs::read_to_string(&versions_path)?)?;
        let log_rec = parsed
            .get(OWO_LOG_DB_FILENAME)
            .ok_or("missing owo-log.db record")?;
        assert_eq!(log_rec.user_version, 2);
        assert_eq!(
            log_rec.extra.get("future_flag"),
            Some(&Value::Bool(true)),
            "unknown extra fields on updated entry must be preserved"
        );
        assert_eq!(
            log_rec.extra.get("schema_tag"),
            Some(&Value::String("v99".to_owned()))
        );
        let owo_rec = parsed
            .get(OWO_DB_FILENAME)
            .ok_or("missing sibling owo.db record")?;
        assert_eq!(
            owo_rec.extra.get("sibling_extra"),
            Some(&Value::from(42))
        );

        // Tampered 0775 parent directory fails closed without chmod.
        fs::set_permissions(&db_dir, fs::Permissions::from_mode(0o775))?;
        assert!(matches!(
            update_db_versions_json(&log_db, 3, None),
            Err(DbError::InsecurePermissions { mode, .. }) if (mode & 0o777) == 0o775
        ));
        assert_eq!(
            fs::symlink_metadata(&db_dir)?.permissions().mode() & 0o7777,
            0o775
        );

        // ConfigStore::open and LogStore::open preserve InsecurePermissions (Unauthorized),
        // never flattening DbLock::acquire security errors into InvalidPath.
        let cfg_err = crate::config_store::ConfigStore::open(&db_dir.join(OWO_DB_FILENAME))
            .err()
            .ok_or("ConfigStore::open must fail closed on 0775 dir")?;
        assert_eq!(cfg_err.error_code(), owo_ctl::ErrorCode::Unauthorized);
        assert!(matches!(
            cfg_err,
            crate::config_store::ConfigStoreError::Db(DbError::InsecurePermissions { mode, .. })
                if (mode & 0o777) == 0o775
        ));
        let log_err = crate::log_store::LogStore::open(crate::log_store::LogStoreConfig::new(
            db_dir.join("fresh-log.db"),
        ))
            .err()
            .ok_or("LogStore::open must fail closed on 0775 dir")?;
        assert_eq!(log_err.error_code(), owo_ctl::ErrorCode::Unauthorized);
        assert!(matches!(
            log_err,
            crate::log_store::LogStoreError::Db(DbError::InsecurePermissions { mode, .. })
                if (mode & 0o777) == 0o775
        ));

        // Nearest valid passing neighbor: 0755 dir + 0644 ledger auto-tighten to 0700/0600.
        fs::set_permissions(&db_dir, fs::Permissions::from_mode(0o755))?;
        fs::set_permissions(&versions_path, fs::Permissions::from_mode(0o644))?;
        update_db_versions_json(&log_db, 2, None)?;
        assert_eq!(
            fs::symlink_metadata(&db_dir)?.permissions().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(&versions_path)?.permissions().mode() & 0o7777,
            0o600
        );

        // Tampered 0664/0666 db-versions.json fails closed without chmod.
        for bad_mode in [0o664_u32, 0o666_u32] {
            fs::set_permissions(&versions_path, fs::Permissions::from_mode(bad_mode))?;
            assert!(matches!(
                update_db_versions_json(&log_db, 3, None),
                Err(DbError::InsecurePermissions { ref path, mode, .. })
                    if path == &versions_path && (mode & 0o777) == bad_mode
            ));
            assert_eq!(
                fs::symlink_metadata(&versions_path)?.permissions().mode() & 0o7777,
                bad_mode
            );
        }
        fs::set_permissions(&versions_path, fs::Permissions::from_mode(0o600))?;

        // Symlinked db-versions.json fails closed with SymlinkRefused and leaves target untouched.
        let outside = base.join("outside.json");
        fs::write(&outside, "{}")?;
        fs::remove_file(&versions_path)?;
        symlink(&outside, &versions_path)?;
        assert!(matches!(
            update_db_versions_json(&log_db, 3, None),
            Err(DbError::SymlinkRefused(ref p)) if p == &versions_path
        ));
        assert_eq!(fs::read_to_string(&outside)?, "{}");

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}
