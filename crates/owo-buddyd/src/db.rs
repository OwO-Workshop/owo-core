//! Hardened `~/.owo/buddy/buddy.db` SQLite persistence (`0600` perms, `WAL`, `fullfsync=ON`,
//! pre-migration `VACUUM INTO .pre-v<N>.bak`, `db-versions.json`, and clean shutdown WAL checkpoint).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use owo_sqlite::{DbLock, SqliteError};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::care::{
    hearts_from_happiness, TamagotchiStats, ENERGY_MAX, ENERGY_MIN, HAPPINESS_MAX, HAPPINESS_MIN,
};
use crate::error::BuddyError;

/// Canonical filename for the Buddy private SQLite store under `~/.owo/buddy/`.
pub const BUDDY_DB_FILENAME: &str = "buddy.db";

/// Version ledger written beside `buddy.db` for offline `owo rollback`.
pub const DB_VERSIONS_FILENAME: &str = "db-versions.json";

/// Current `PRAGMA user_version` schema version for `buddy.db`.
pub const BUDDY_DB_SCHEMA_VERSION: u32 = 1;

/// SQLite 3 file header magic bytes (`[0..16]`).
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const SQLITE_HEADER_MIN_LEN: usize = 64;

/// Forward-only schema migration step for `buddy.db`.
#[derive(Debug, Clone, Copy)]
pub struct BuddyMigration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Persisted record in `<buddy_dir>/db-versions.json` for offline `owo rollback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbVersionRecord {
    pub user_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_migration_backup: Option<String>,
    pub updated_ts_ms: u64,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Summary returned after opening and migrating `buddy.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuddyMigrationOutcome {
    pub previous_version: u32,
    pub current_version: u32,
    pub applied_versions: Vec<u32>,
    pub pre_migration_backup: Option<PathBuf>,
}

/// Persisted row in `buddy_profiles`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuddyProfileRow {
    pub buddy_id: String,
    pub label: String,
    pub stats: TamagotchiStats,
    pub equipped_gear: BTreeMap<String, String>,
    pub updated_ts_ms: u64,
}

/// Persisted row in `ledger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub id: i64,
    pub buddy_id: String,
    pub kind: String,
    pub delta_happiness: i32,
    pub delta_energy: i32,
    pub delta_xp: u64,
    pub score: Option<u64>,
    pub metadata: Value,
    pub ts_ms: u64,
}

/// Input payload for appending a `ledger` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLedgerEntry<'a> {
    pub buddy_id: &'a str,
    pub kind: &'a str,
    pub delta_happiness: i32,
    pub delta_energy: i32,
    pub delta_xp: u64,
    pub score: Option<u64>,
    pub metadata: Value,
}

/// Genesis (`v1`) schema for `buddy.db`: `kv_state`, `buddy_profiles`, and `ledger`.
const BUDDY_DB_MIGRATIONS: [BuddyMigration; 1] = [BuddyMigration {
    version: BUDDY_DB_SCHEMA_VERSION,
    name: "genesis_buddy_state_profiles_ledger",
    sql: r#"
CREATE TABLE IF NOT EXISTS kv_state (
    key TEXT PRIMARY KEY NOT NULL,
    value_json TEXT NOT NULL,
    updated_ts_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS buddy_profiles (
    buddy_id TEXT PRIMARY KEY NOT NULL,
    label TEXT NOT NULL,
    happiness INTEGER NOT NULL CHECK (happiness >= 40 AND happiness <= 100),
    energy INTEGER NOT NULL CHECK (energy >= 30 AND energy <= 100),
    focus_xp INTEGER NOT NULL CHECK (focus_xp >= 0),
    equipped_gear_json TEXT NOT NULL DEFAULT '{}',
    updated_ts_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS ledger (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    buddy_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    delta_happiness INTEGER NOT NULL DEFAULT 0,
    delta_energy INTEGER NOT NULL DEFAULT 0,
    delta_xp INTEGER NOT NULL DEFAULT 0,
    score INTEGER,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    ts_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_ledger_buddy_ts ON ledger(buddy_id, ts_ms);
CREATE INDEX IF NOT EXISTS idx_ledger_kind_ts ON ledger(kind, ts_ms);
"#,
}];

/// Returns the canonical forward-only migration table for `buddy.db`.
#[must_use]
pub const fn buddy_db_migrations() -> &'static [BuddyMigration] {
    &BUDDY_DB_MIGRATIONS
}

/// Resolves the canonical `~/.owo/buddy` root directory (honoring `$OWO_HOME`).
pub fn resolve_default_buddy_root() -> Result<PathBuf, BuddyError> {
    let base = match std::env::var_os("OWO_HOME") {
        Some(owo_home) if !owo_home.is_empty() => PathBuf::from(owo_home),
        _ => match std::env::var_os("HOME") {
            Some(home) if !home.is_empty() => PathBuf::from(home).join(".owo"),
            _ => {
                return Err(BuddyError::InvalidParams(
                    "neither OWO_HOME nor non-empty HOME is set in environment".into(),
                ));
            }
        },
    };
    Ok(base.join("buddy"))
}

/// Returns the canonical pre-migration backup path (`<db>.pre-v<target>.bak`).
#[must_use]
pub fn pre_migration_backup_path(db_path: &Path, target_version: u32) -> PathBuf {
    append_suffix(db_path, &format!(".pre-v{target_version}.bak"))
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn ensure_not_symlink(path: &Path) -> Result<Option<fs::Metadata>, BuddyError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(BuddyError::SymlinkRefused(path.to_path_buf()));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(BuddyError::io(format!("stat '{}'", path.display()), err)),
    }
}

fn harden_db_and_sidecars(db_path: &Path) -> Result<(), BuddyError> {
    owo_sqlite::harden_db_and_sidecars(db_path).map_err(map_sqlite_error)
}

/// Reads `PRAGMA user_version` directly from SQLite file header bytes `[60..64]`.
pub fn read_sqlite_header_user_version(db_path: &Path) -> Result<u32, BuddyError> {
    owo_sqlite::read_sqlite_header_user_version(db_path).map_err(map_sqlite_error)
}

fn wal_checkpoint_truncate(conn: &Connection) -> Result<bool, BuddyError> {
    owo_sqlite::wal_checkpoint_truncate(conn).map_err(map_sqlite_error)
}

fn open_hardened_connection(db_path: &Path) -> Result<Connection, BuddyError> {
    owo_sqlite::open_hardened_connection(db_path, owo_sqlite::DbOpenOptions::primary_unlocked())
        .map_err(map_sqlite_error)
}

fn map_sqlite_error(err: SqliteError) -> BuddyError {
    match err {
        SqliteError::InvalidPath(msg) => BuddyError::InvalidParams(msg),
        SqliteError::SymlinkRefused(path) => BuddyError::SymlinkRefused(path),
        SqliteError::InsecurePermissions {
            path,
            mode,
            uid,
            expected_uid,
            reason,
        } => BuddyError::InsecurePermissions {
            path,
            mode,
            uid,
            expected_uid,
            reason,
        },
        SqliteError::InvalidSqliteHeader { path, reason } => {
            BuddyError::InvalidSqliteHeader { path, reason }
        }
        SqliteError::SchemaDowngrade {
            db_path,
            current_version,
            supported_version,
        } => BuddyError::SchemaDowngrade {
            db_path,
            current_version,
            supported_version,
        },
        SqliteError::IntegrityCheckFailed { path, details } => {
            BuddyError::IntegrityCheckFailed { path, details }
        }
        SqliteError::BackupMissing(path) => BuddyError::NotFound(format!(
            "required SQLite backup missing at '{}'",
            path.display()
        )),
        SqliteError::WriterLocked { path } => {
            BuddyError::Conflict(format!("database writer lock held at '{}'", path.display()))
        }
        SqliteError::Io { context, source } => BuddyError::Io { context, source },
        SqliteError::Sqlite { context, source } => BuddyError::Sqlite { context, source },
        SqliteError::Json { context, source } => BuddyError::Json { context, source },
        SqliteError::LockPoisoned => BuddyError::LockPoisoned,
    }
}

fn apply_migrations(
    conn: &mut Connection,
    db_path: &Path,
    migrations: &[BuddyMigration],
) -> Result<BuddyMigrationOutcome, BuddyError> {
    let mapped: Vec<owo_sqlite::Migration> = migrations
        .iter()
        .map(|m| owo_sqlite::Migration {
            version: m.version,
            name: m.name,
            sql: m.sql,
        })
        .collect();
    let outcome = owo_sqlite::apply_migrations(conn, db_path, &mapped).map_err(map_sqlite_error)?;
    Ok(BuddyMigrationOutcome {
        previous_version: outcome.previous_version,
        current_version: outcome.current_version,
        applied_versions: outcome.applied_versions,
        pre_migration_backup: outcome.pre_migration_backup,
    })
}

/// Quarantines a corrupt `buddy.db` and restores the verified `.lkg` snapshot.
pub fn recover_from_lkg(db_path: &Path) -> Result<owo_sqlite::RecoveryReport, BuddyError> {
    owo_sqlite::recover_from_lkg(db_path).map_err(map_sqlite_error)
}

/// Restores `.pre-v<target>.bak` and refreshes `.lkg` to the restored version.
pub fn restore_pre_migration_backup(
    db_path: &Path,
    target_version: u32,
) -> Result<owo_sqlite::RecoveryReport, BuddyError> {
    owo_sqlite::restore_pre_migration_backup(db_path, target_version).map_err(map_sqlite_error)
}

/// Hardened single-writer handle for `~/.owo/buddy/buddy.db`.
pub struct BuddyDb {
    path: PathBuf,
    conn: Connection,
    migration_outcome: BuddyMigrationOutcome,
    _writer_lock: Option<DbLock>,
}

impl BuddyDb {
    /// Opens `~/.owo/buddy/buddy.db` (or explicit `db_path`) with `0600` perms, `WAL`,
    /// `fullfsync=ON`, and runs all canonical forward-only migrations.
    pub fn open(db_path: &Path) -> Result<Self, BuddyError> {
        Self::open_with_migrations(db_path, buddy_db_migrations())
    }

    /// Opens `db_path` with an explicit forward-only migration table (used by schema-upgrade tests).
    pub fn open_with_migrations(
        db_path: &Path,
        migrations: &[BuddyMigration],
    ) -> Result<Self, BuddyError> {
        // Check on-disk SQLite header BEFORE opening RW / setting WAL so newer-schema DBs
        // are refused fail-closed without mutating bytes on disk.
        if let Some(target_version) = migrations.iter().map(|m| m.version).max() {
            if let Some(meta) = ensure_not_symlink(db_path)? {
                if meta.is_file() && meta.len() >= SQLITE_HEADER_MIN_LEN as u64 {
                    let header_ver = read_sqlite_header_user_version(db_path)?;
                    if header_ver > target_version {
                        return Err(BuddyError::SchemaDowngrade {
                            db_path: db_path.to_path_buf(),
                            current_version: header_ver,
                            supported_version: target_version,
                        });
                    }
                }
            }
        }
        let writer_lock = DbLock::acquire(db_path).map_err(map_sqlite_error)?;
        let mut conn = open_hardened_connection(db_path)?;
        let migration_outcome = apply_migrations(&mut conn, db_path, migrations)?;
        Ok(Self {
            path: db_path.to_path_buf(),
            conn,
            migration_outcome,
            _writer_lock: Some(writer_lock),
        })
    }

    /// Opens an existing `buddy.db` read-only without taking the exclusive writer flock.
    pub fn open_readonly(db_path: &Path) -> Result<Self, BuddyError> {
        let conn =
            owo_sqlite::open_readonly_connection(db_path, owo_sqlite::DEFAULT_BUSY_TIMEOUT_MS)
                .map_err(map_sqlite_error)?;
        let current_version = read_sqlite_header_user_version(db_path)?;
        Ok(Self {
            path: db_path.to_path_buf(),
            conn,
            migration_outcome: BuddyMigrationOutcome {
                previous_version: current_version,
                current_version,
                applied_versions: Vec::new(),
                pre_migration_backup: None,
            },
            _writer_lock: None,
        })
    }

    #[must_use]
    pub const fn migration_outcome(&self) -> &BuddyMigrationOutcome {
        &self.migration_outcome
    }

    /// Checkpoints WAL (`TRUNCATE`) and closes the SQLite connection cleanly on daemon shutdown.
    pub fn checkpoint_and_close(self) -> Result<bool, BuddyError> {
        let ok = wal_checkpoint_truncate(&self.conn)?;
        let path = self.path;
        self.conn
            .close()
            .map_err(|(_c, err)| BuddyError::sqlite("close buddy.db", err))?;
        harden_db_and_sidecars(&path)?;
        Ok(ok)
    }

    /// Reads the current SQLite journal mode (should always be `"wal"`).
    pub fn journal_mode(&self) -> Result<String, BuddyError> {
        self.conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .map_err(|err| BuddyError::sqlite("query journal_mode", err))
    }

    /// Reads the current `PRAGMA fullfsync` value (`1` when ON).
    pub fn fullfsync_enabled(&self) -> Result<bool, BuddyError> {
        let val: i64 = self
            .conn
            .pragma_query_value(None, "fullfsync", |r| r.get(0))
            .map_err(|err| BuddyError::sqlite("query fullfsync", err))?;
        Ok(val != 0)
    }

    /// Sets a JSON value in `kv_state`.
    pub fn kv_set(&self, key: &str, value: &Value) -> Result<(), BuddyError> {
        if key.is_empty() || key.len() > 128 {
            return Err(BuddyError::InvalidParams(
                "kv_state key length must be 1..=128".into(),
            ));
        }
        let encoded = serde_json::to_string(value)
            .map_err(|err| BuddyError::json("serialize kv_state value", err))?;
        self.conn
            .execute(
                "INSERT INTO kv_state (key, value_json, updated_ts_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_ts_ms = excluded.updated_ts_ms",
                params![key, encoded, i64::try_from(now_unix_ms()).unwrap_or(i64::MAX)],
            )
            .map_err(|err| BuddyError::sqlite("upsert kv_state", err))?;
        Ok(())
    }

    /// Gets a JSON value from `kv_state`.
    pub fn kv_get(&self, key: &str) -> Result<Option<Value>, BuddyError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value_json FROM kv_state WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| BuddyError::sqlite("select kv_state", err))?;
        match raw {
            Some(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|err| BuddyError::json("parse kv_state value", err)),
            None => Ok(None),
        }
    }

    /// Upserts a buddy profile row with soft-floor Tamagotchi stats clamped into valid bounds.
    pub fn upsert_profile(&self, profile: &BuddyProfileRow) -> Result<(), BuddyError> {
        if profile.buddy_id.is_empty() || profile.buddy_id.len() > 64 {
            return Err(BuddyError::InvalidParams(
                "buddy_id length must be 1..=64".into(),
            ));
        }
        let clamped = profile.stats.clamped();
        let gear_json = serde_json::to_string(&profile.equipped_gear)
            .map_err(|err| BuddyError::json("serialize equipped_gear", err))?;
        let ts = if profile.updated_ts_ms == 0 {
            now_unix_ms()
        } else {
            profile.updated_ts_ms
        };
        self.conn
            .execute(
                "INSERT INTO buddy_profiles (buddy_id, label, happiness, energy, focus_xp, equipped_gear_json, updated_ts_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(buddy_id) DO UPDATE SET
                   label = excluded.label,
                   happiness = excluded.happiness,
                   energy = excluded.energy,
                   focus_xp = MAX(buddy_profiles.focus_xp, excluded.focus_xp),
                   equipped_gear_json = excluded.equipped_gear_json,
                   updated_ts_ms = excluded.updated_ts_ms",
                params![
                    profile.buddy_id,
                    profile.label,
                    i64::from(clamped.happiness),
                    i64::from(clamped.energy),
                    i64::try_from(clamped.focus_xp).unwrap_or(i64::MAX),
                    gear_json,
                    i64::try_from(ts).unwrap_or(i64::MAX),
                ],
            )
            .map_err(|err| BuddyError::sqlite("upsert buddy_profiles", err))?;
        Ok(())
    }

    /// Loads a buddy profile row from `buddy_profiles`.
    pub fn get_profile(&self, buddy_id: &str) -> Result<Option<BuddyProfileRow>, BuddyError> {
        let row: Option<(String, String, i64, i64, i64, String, i64)> = self
            .conn
            .query_row(
                "SELECT buddy_id, label, happiness, energy, focus_xp, equipped_gear_json, updated_ts_ms
                 FROM buddy_profiles WHERE buddy_id = ?1",
                [buddy_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| BuddyError::sqlite("select buddy_profiles", err))?;

        match row {
            Some((id, label, happiness, energy, focus_xp, gear_json, updated_ts)) => {
                let equipped_gear: BTreeMap<String, String> = serde_json::from_str(&gear_json)
                    .map_err(|err| BuddyError::json("parse equipped_gear_json", err))?;
                let clamped_happiness =
                    happiness.clamp(i64::from(HAPPINESS_MIN), i64::from(HAPPINESS_MAX)) as u8;
                let stats = TamagotchiStats {
                    happiness: clamped_happiness,
                    energy: energy.clamp(i64::from(ENERGY_MIN), i64::from(ENERGY_MAX)) as u8,
                    focus_xp: u64::try_from(focus_xp.max(0)).unwrap_or(0),
                    hearts: hearts_from_happiness(clamped_happiness),
                };
                Ok(Some(BuddyProfileRow {
                    buddy_id: id,
                    label,
                    stats,
                    equipped_gear,
                    updated_ts_ms: u64::try_from(updated_ts.max(0)).unwrap_or(0),
                }))
            }
            None => Ok(None),
        }
    }

    /// Appends an immutable event record to `ledger` and returns its row ID.
    pub fn append_ledger(&self, entry: &NewLedgerEntry<'_>) -> Result<i64, BuddyError> {
        let meta_json = serde_json::to_string(&entry.metadata)
            .map_err(|err| BuddyError::json("serialize ledger metadata", err))?;
        let score_sql = entry.score.map(|s| i64::try_from(s).unwrap_or(i64::MAX));
        self.conn
            .execute(
                "INSERT INTO ledger (buddy_id, kind, delta_happiness, delta_energy, delta_xp, score, metadata_json, ts_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    entry.buddy_id,
                    entry.kind,
                    i64::from(entry.delta_happiness),
                    i64::from(entry.delta_energy),
                    i64::try_from(entry.delta_xp).unwrap_or(i64::MAX),
                    score_sql,
                    meta_json,
                    i64::try_from(now_unix_ms()).unwrap_or(i64::MAX),
                ],
            )
            .map_err(|err| BuddyError::sqlite("insert ledger", err))?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Returns the most recent `limit` ledger entries for `buddy_id` (newest first).
    pub fn recent_ledger(
        &self,
        buddy_id: &str,
        limit: usize,
    ) -> Result<Vec<LedgerEntry>, BuddyError> {
        let capped = i64::try_from(limit.min(500)).unwrap_or(500);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, buddy_id, kind, delta_happiness, delta_energy, delta_xp, score, metadata_json, ts_ms
                 FROM ledger WHERE buddy_id = ?1 ORDER BY id DESC LIMIT ?2",
            )
            .map_err(|err| BuddyError::sqlite("prepare recent_ledger", err))?;
        let rows = stmt
            .query_map(params![buddy_id, capped], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, i64>(8)?,
                ))
            })
            .map_err(|err| BuddyError::sqlite("query recent_ledger", err))?;

        let mut out = Vec::new();
        for row in rows {
            let (id, bid, kind, dh, de, dxp, score, meta_json, ts_ms) =
                row.map_err(|err| BuddyError::sqlite("read ledger row", err))?;
            let metadata: Value = serde_json::from_str(&meta_json)
                .map_err(|err| BuddyError::json("parse ledger metadata_json", err))?;
            out.push(LedgerEntry {
                id,
                buddy_id: bid,
                kind,
                delta_happiness: i32::try_from(dh).unwrap_or(0),
                delta_energy: i32::try_from(de).unwrap_or(0),
                delta_xp: u64::try_from(dxp.max(0)).unwrap_or(0),
                score: score.and_then(|s| u64::try_from(s).ok()),
                metadata,
                ts_ms: u64::try_from(ts_ms.max(0)).unwrap_or(0),
            });
        }
        Ok(out)
    }

    /// Returns the highest recorded mini-game score for `(buddy_id, game_id)`.
    pub fn high_score(&self, buddy_id: &str, game_id: &str) -> Result<u64, BuddyError> {
        let kind = format!("minigame:{game_id}");
        let score: Option<i64> = self
            .conn
            .query_row(
                "SELECT MAX(score) FROM ledger WHERE buddy_id = ?1 AND kind = ?2",
                params![buddy_id, kind],
                |r| r.get(0),
            )
            .map_err(|err| BuddyError::sqlite("query high_score", err))?;
        Ok(score.and_then(|s| u64::try_from(s).ok()).unwrap_or(0))
    }
}
