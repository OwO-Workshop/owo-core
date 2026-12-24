//! Hardened SQLite connection lifecycle, forward-only migrations, pre-migration
//! `VACUUM INTO` backups, `db-versions.json`, and `.lkg` recovery (`CHARTER.md` §4, §10.3).

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use owo_ctl::ErrorCode;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Canonical primary database filename under `~/.owo/global/db/`.
pub const OWO_DB_FILENAME: &str = "owo.db";

/// Canonical isolated log database filename under `~/.owo/global/db/`.
pub const OWO_LOG_DB_FILENAME: &str = "owo-log.db";

/// Version ledger written beside managed SQLite databases for offline `owo rollback`.
pub const DB_VERSIONS_FILENAME: &str = "db-versions.json";

/// Current `PRAGMA user_version` schema version for `owo.db`.
pub const OWO_DB_SCHEMA_VERSION: u32 = 2;

/// SQLite 3 file header magic bytes (`[0..16]`).
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Byte offset of `PRAGMA user_version` (big-endian `u32`) in the SQLite file header.
const SQLITE_USER_VERSION_OFFSET: usize = 60;

/// Minimum SQLite header bytes needed to read `user_version` (`[60..64]`).
const SQLITE_HEADER_MIN_LEN: usize = 64;

/// Default SQLite busy timeout in milliseconds for single-writer connections.
pub const DEFAULT_BUSY_TIMEOUT_MS: u32 = 5_000;

/// Process-wide lock serializing temporary `umask(0o077)` guards around SQLite file creation.
static UMASK_LOCK: Mutex<()> = Mutex::new(());

/// Monotonic counter for unique atomic staging temp filenames.
static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unified fail-closed error type for SQLite lifecycle, migrations, and recovery.
#[derive(Debug)]
#[non_exhaustive]
pub enum DbError {
    /// Path failed basic validation (empty, missing parent, or non-regular file).
    InvalidPath(String),
    /// Refused to follow a symlink at a database, directory, backup, or WAL sidecar path.
    SymlinkRefused(PathBuf),
    /// Database directory or file failed owner UID or permission checks.
    InsecurePermissions {
        path: PathBuf,
        mode: u32,
        uid: u32,
        expected_uid: u32,
        reason: String,
    },
    /// File is missing the SQLite 3 header magic or truncated before bytes `[60..64]`.
    InvalidSqliteHeader { path: PathBuf, reason: String },
    /// On-disk `PRAGMA user_version` is newer than this binary supports (fail-closed downgrade).
    SchemaDowngrade {
        db_path: PathBuf,
        current_version: u32,
        supported_version: u32,
    },
    /// `PRAGMA quick_check` or WAL checkpoint verification failed.
    IntegrityCheckFailed { path: PathBuf, details: String },
    /// Required backup or `.lkg` snapshot does not exist.
    BackupMissing(PathBuf),
    /// Underlying filesystem error.
    Io { context: String, source: io::Error },
    /// Underlying SQLite engine error.
    Sqlite {
        context: String,
        source: rusqlite::Error,
    },
    /// JSON serialization/deserialization error (e.g. `db-versions.json`).
    Json {
        context: String,
        source: serde_json::Error,
    },
    /// Internal synchronization lock was poisoned.
    LockPoisoned,
}

impl DbError {
    /// Maps this storage error to a canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidPath(_) => ErrorCode::InvalidParams,
            Self::SymlinkRefused(_) | Self::InsecurePermissions { .. } => ErrorCode::Unauthorized,
            Self::SchemaDowngrade { .. } => ErrorCode::UnsupportedVersion,
            Self::InvalidSqliteHeader { .. }
            | Self::IntegrityCheckFailed { .. }
            | Self::BackupMissing(_)
            | Self::Io { .. }
            | Self::Sqlite { .. }
            | Self::Json { .. }
            | Self::LockPoisoned => ErrorCode::InternalError,
        }
    }

    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn sqlite(context: impl Into<String>, source: rusqlite::Error) -> Self {
        Self::Sqlite {
            context: context.into(),
            source,
        }
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(msg) => write!(f, "invalid database path: {msg}"),
            Self::SymlinkRefused(path) => {
                write!(f, "refused symlink at '{}'", path.display())
            }
            Self::InsecurePermissions {
                path,
                mode,
                uid,
                expected_uid,
                reason,
            } => write!(
                f,
                "insecure permissions on '{}' (mode={mode:#o}, uid={uid}, expected_uid={expected_uid}): {reason}",
                path.display()
            ),
            Self::InvalidSqliteHeader { path, reason } => {
                write!(f, "invalid SQLite header on '{}': {reason}", path.display())
            }
            Self::SchemaDowngrade {
                db_path,
                current_version,
                supported_version,
            } => write!(
                f,
                "refusing schema downgrade on '{}': on-disk user_version {current_version} > supported {supported_version}",
                db_path.display()
            ),
            Self::IntegrityCheckFailed { path, details } => {
                write!(
                    f,
                    "SQLite integrity check failed on '{}': {details}",
                    path.display()
                )
            }
            Self::BackupMissing(path) => {
                write!(f, "required SQLite backup missing at '{}'", path.display())
            }
            Self::Io { context, source } => write!(f, "I/O error ({context}): {source}"),
            Self::Sqlite { context, source } => write!(f, "SQLite error ({context}): {source}"),
            Self::Json { context, source } => write!(f, "JSON error ({context}): {source}"),
            Self::LockPoisoned => write!(f, "internal synchronization lock poisoned"),
        }
    }
}

impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Sqlite { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Forward-only schema migration step.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Connection hardening and durability flags.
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

/// Summary returned by [`apply_migrations`] and [`open_owo_db`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationOutcome {
    pub previous_version: u32,
    pub current_version: u32,
    pub applied_versions: Vec<u32>,
    pub pre_migration_backup: Option<PathBuf>,
    pub lkg_path: Option<PathBuf>,
}

/// Summary returned by [`recover_from_lkg`] and [`restore_pre_migration_backup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    pub db_path: PathBuf,
    pub source_path: PathBuf,
    pub quarantine_path: Option<PathBuf>,
    pub restored_version: u32,
}

/// Persisted record in `<db_dir>/db-versions.json` for offline `owo rollback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbVersionRecord {
    pub user_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_migration_backup: Option<String>,
    pub updated_ts_ms: u64,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Forward-only schema migrations for `owo.db`:
/// - `v1`: Genesis display-blind tables (`config_kv`, `config_meta`, `config_history`,
///   `components`, `hosts`, `workspaces`).
/// - `v2`: Unify legacy `display.mode` / `display.palette` into canonical `display.biome`
///   with a single compensating `config_history` revision when any row changes.
const OWO_DB_MIGRATIONS: [Migration; 2] = [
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
        version: OWO_DB_SCHEMA_VERSION,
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
            WHEN mode_str IN ('boring', 'fun') THEN 1
            WHEN mode_raw IS NULL AND pal_raw IS NOT NULL AND biome_raw IS NULL THEN 1
            ELSE 0
        END AS should_migrate,
        CASE
            WHEN mode_str = 'boring' THEN
                CASE
                    WHEN pal_str IS NOT NULL AND pal_str != '' THEN
                        CASE
                            WHEN pal_str IN ('default', 'slate') THEN 'slate-dark'
                            ELSE pal_str
                        END
                    ELSE 'slate-dark'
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
            WHEN mode_raw IS NULL AND pal_raw IS NOT NULL AND biome_raw IS NULL THEN
                CASE
                    WHEN pal_str IS NOT NULL AND pal_str != '' THEN
                        CASE
                            WHEN pal_str IN ('default', 'slate') THEN 'slate-dark'
                            ELSE pal_str
                        END
                    ELSE 'slate-dark'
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
    should_migrate,
    CASE WHEN target_biome IS NOT NULL THEN json_quote(target_biome) ELSE NULL END AS target_biome_json,
    CASE
        WHEN should_migrate = 1
             AND target_biome IS NOT NULL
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
      WHERE should_migrate = 1
        AND (write_biome = 1 OR remove_mode = 1 OR remove_palette = 1)
  );

INSERT INTO config_kv (key, value_json, rev, updated_ts_ms, actor_id, origin_client_id)
SELECT 'display.biome', target_biome_json, next_rev, ts_ms, 'owod-migration', NULL
FROM _owo_v2_mig
WHERE should_migrate = 1 AND write_biome = 1
ON CONFLICT(key) DO UPDATE SET
    value_json = excluded.value_json,
    rev = excluded.rev,
    updated_ts_ms = excluded.updated_ts_ms,
    actor_id = excluded.actor_id,
    origin_client_id = excluded.origin_client_id;

INSERT INTO config_history (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
SELECT next_rev, 'display.biome', biome_raw, target_biome_json, 0, 'owod-migration', NULL, batch_id, 'migration-v2', ts_ms
FROM _owo_v2_mig
WHERE should_migrate = 1 AND write_biome = 1;

DELETE FROM config_kv
WHERE key = 'display.mode'
  AND EXISTS (SELECT 1 FROM _owo_v2_mig WHERE should_migrate = 1 AND remove_mode = 1);

INSERT INTO config_history (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
SELECT next_rev, 'display.mode', mode_raw, 'null', 1, 'owod-migration', NULL, batch_id, 'migration-v2', ts_ms
FROM _owo_v2_mig
WHERE should_migrate = 1 AND remove_mode = 1;

DELETE FROM config_kv
WHERE key = 'display.palette'
  AND EXISTS (SELECT 1 FROM _owo_v2_mig WHERE should_migrate = 1 AND remove_palette = 1);

INSERT INTO config_history (rev, key, old_val, new_val, deleted, actor_id, origin_client_id, batch_id, tag, ts_ms)
SELECT next_rev, 'display.palette', pal_raw, 'null', 1, 'owod-migration', NULL, batch_id, 'migration-v2', ts_ms
FROM _owo_v2_mig
WHERE should_migrate = 1 AND remove_palette = 1;

DROP TABLE _owo_v2_mig;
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

/// Returns the canonical pre-migration backup path (`<db>.pre-v<N>.bak`).
#[must_use]
pub fn pre_migration_backup_path(db_path: &Path, target_version: u32) -> PathBuf {
    append_suffix(db_path, &format!(".pre-v{target_version}.bak"))
}

/// Returns the canonical last-known-good snapshot path (`<db>.lkg`).
#[must_use]
pub fn lkg_path(db_path: &Path) -> PathBuf {
    append_suffix(db_path, ".lkg")
}

pub(crate) fn wal_path(db_path: &Path) -> PathBuf {
    append_suffix(db_path, "-wal")
}

pub(crate) fn shm_path(db_path: &Path) -> PathBuf {
    append_suffix(db_path, "-shm")
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn unique_tmp_path(base: &Path, tag: &str) -> PathBuf {
    let n = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    append_suffix(base, &format!(".{tag}.{}.{n}.tmp", std::process::id()))
}

/// RAII cleanup guard removing an uncommitted temp file on error.
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Scoped RAII guard holding `umask(0o077)` while creating sensitive SQLite files.
struct UmaskGuard<'a> {
    _lock: std::sync::MutexGuard<'a, ()>,
    previous: libc::mode_t,
}

impl<'a> UmaskGuard<'a> {
    fn restrict_077() -> Result<Self, DbError> {
        let lock = UMASK_LOCK.lock().map_err(|_| DbError::LockPoisoned)?;
        // SAFETY: `libc::umask` is process-global and serialized by `UMASK_LOCK`; it cannot fail.
        let previous = unsafe { libc::umask(0o077) };
        Ok(Self {
            _lock: lock,
            previous,
        })
    }
}

impl Drop for UmaskGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: restores the prior process umask while `UMASK_LOCK` is still held.
        let _ = unsafe { libc::umask(self.previous) };
    }
}

fn current_euid() -> u32 {
    // SAFETY: `libc::geteuid` is an infallible POSIX getter.
    unsafe { libc::geteuid() }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn ensure_not_symlink(path: &Path) -> Result<Option<fs::Metadata>, DbError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(DbError::SymlinkRefused(path.to_path_buf()));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(DbError::io(format!("stat '{}'", path.display()), err)),
    }
}

fn ensure_hardened_parent_dir(db_path: &Path) -> Result<PathBuf, DbError> {
    let parent = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            DbError::InvalidPath(format!(
                "database path '{}' has no parent directory",
                db_path.display()
            ))
        })?;

    if ensure_not_symlink(parent)?.is_none() {
        let _umask = UmaskGuard::restrict_077()?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|err| DbError::io(format!("mkdir 0700 '{}'", parent.display()), err))?;
    }

    // Open directory with `O_NOFOLLOW` so UID/mode checks and any safe `fchmod` operate on
    // a pinned FD immune to racing symlink swaps.
    let dir_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(parent)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                DbError::SymlinkRefused(parent.to_path_buf())
            } else {
                DbError::io(format!("open dir '{}'", parent.display()), err)
            }
        })?;
    let meta = dir_fd
        .metadata()
        .map_err(|err| DbError::io(format!("fstat dir '{}'", parent.display()), err))?;
    if !meta.is_dir() {
        return Err(DbError::InvalidPath(format!(
            "database parent '{}' is not a directory",
            parent.display()
        )));
    }
    let expected_uid = current_euid();
    let mode = meta.mode() & 0o777;
    if meta.uid() != expected_uid {
        return Err(DbError::InsecurePermissions {
            path: parent.to_path_buf(),
            mode,
            uid: meta.uid(),
            expected_uid,
            reason: "parent directory is not owned by current user".into(),
        });
    }
    if (mode & 0o022) != 0 {
        return Err(DbError::InsecurePermissions {
            path: parent.to_path_buf(),
            mode,
            uid: meta.uid(),
            expected_uid,
            reason: format!(
                "refusing group/world-writable directory (mode {mode:04o}, possible tampering); inspect contents and run `chmod 0700 '{}'` or remove it manually",
                parent.display()
            ),
        });
    }
    if (mode & 0o077) != 0 {
        dir_fd
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|err| DbError::io(format!("fchmod 0700 '{}'", parent.display()), err))?;
    }

    Ok(parent.to_path_buf())
}

/// Opens `path` with `O_NOFOLLOW` (if it exists), verifies regular-file type + owner UID,
/// fails closed on group/world-writable modes (`mode & 0o022 != 0`), and tightens safe
/// read-excessive modes to `0600` via `fchmod` (immune to symlink TOCTOU).
fn harden_regular_file_0600(path: &Path) -> Result<(), DbError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(DbError::SymlinkRefused(path.to_path_buf()));
        }
        Err(err) => return Err(DbError::io(format!("open '{}'", path.display()), err)),
    };

    let meta = file
        .metadata()
        .map_err(|err| DbError::io(format!("fstat '{}'", path.display()), err))?;
    if !meta.is_file() {
        return Err(DbError::InvalidPath(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    let expected_uid = current_euid();
    let mode = meta.mode() & 0o777;
    if meta.uid() != expected_uid {
        return Err(DbError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
            uid: meta.uid(),
            expected_uid,
            reason: "file is not owned by current user".into(),
        });
    }
    if (mode & 0o022) != 0 {
        return Err(DbError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
            uid: meta.uid(),
            expected_uid,
            reason: format!(
                "refusing group/world-writable file (mode {mode:04o}, possible tampering); inspect contents and run `chmod 0600 '{}'` or remove it manually",
                path.display()
            ),
        });
    }
    if mode != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| DbError::io(format!("fchmod 0600 '{}'", path.display()), err))?;
        let verified = file
            .metadata()
            .map_err(|err| DbError::io(format!("verify fstat '{}'", path.display()), err))?;
        let verified_mode = verified.mode() & 0o777;
        if verified_mode != 0o600 {
            return Err(DbError::InsecurePermissions {
                path: path.to_path_buf(),
                mode: verified_mode,
                uid: verified.uid(),
                expected_uid,
                reason: "file permissions must be 0600".into(),
            });
        }
    }
    Ok(())
}

fn harden_db_and_sidecars(db_path: &Path) -> Result<(), DbError> {
    if db_path.as_os_str().is_empty() {
        return Err(DbError::InvalidPath("database path must not be empty".into()));
    }
    harden_regular_file_0600(db_path)?;
    harden_regular_file_0600(&wal_path(db_path))?;
    harden_regular_file_0600(&shm_path(db_path))?;
    Ok(())
}

/// Runs `PRAGMA wal_checkpoint(TRUNCATE)` and returns `Ok(true)` iff `busy == 0` (complete
/// checkpoint and WAL truncation) or `Ok(false)` when an active reader prevented truncation.
pub fn wal_checkpoint_truncate(conn: &Connection) -> Result<bool, DbError> {
    let (busy, _log, _checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(|err| DbError::sqlite("wal_checkpoint(TRUNCATE)", err))?;
    Ok(busy == 0)
}

/// Opens a hardened single-writer SQLite connection under `umask(0o077)` with `0600` file
/// permissions, `0700` parent directory, symlink refusal, `WAL`, and requested durability pragmas.
pub fn open_hardened_connection(
    db_path: &Path,
    options: DbOpenOptions,
) -> Result<Connection, DbError> {
    ensure_hardened_parent_dir(db_path)?;
    // Verify symlink refusal, regular-file type, owner UID, and 0600 BEFORE opening SQLite.
    harden_db_and_sidecars(db_path)?;

    let conn = {
        let _umask = UmaskGuard::restrict_077()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(db_path, flags)
            .map_err(|err| DbError::sqlite(format!("open '{}'", db_path.display()), err))?;

        conn.busy_timeout(std::time::Duration::from_millis(u64::from(
            options.busy_timeout_ms,
        )))
        .map_err(|err| DbError::sqlite("set busy_timeout", err))?;

        // `auto_vacuum = INCREMENTAL` must be configured before any tables are created on a fresh DB.
        if options.incremental_auto_vacuum {
            let current_av: i64 = conn
                .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
                .map_err(|err| DbError::sqlite("query auto_vacuum", err))?;
            if current_av != 2 {
                conn.pragma_update(None, "auto_vacuum", 2_i64)
                    .map_err(|err| DbError::sqlite("set auto_vacuum=INCREMENTAL", err))?;
                let page_count: i64 = conn
                    .pragma_query_value(None, "page_count", |r| r.get(0))
                    .map_err(|err| DbError::sqlite("query page_count", err))?;
                if page_count > 0 {
                    conn.execute_batch("VACUUM;")
                        .map_err(|err| DbError::sqlite("vacuum for incremental auto_vacuum", err))?;
                }
            }
            let verified_av: i64 = conn
                .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
                .map_err(|err| DbError::sqlite("verify auto_vacuum", err))?;
            if verified_av != 2 {
                return Err(DbError::IntegrityCheckFailed {
                    path: db_path.to_path_buf(),
                    details: format!(
                        "failed to enable auto_vacuum=INCREMENTAL (got {verified_av})"
                    ),
                });
            }
        }

        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .map_err(|err| DbError::sqlite("query journal_mode", err))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            let updated: String = conn
                .query_row("PRAGMA journal_mode = WAL;", [], |r| r.get(0))
                .map_err(|err| DbError::sqlite("set journal_mode=WAL", err))?;
            if !updated.eq_ignore_ascii_case("wal") {
                return Err(DbError::IntegrityCheckFailed {
                    path: db_path.to_path_buf(),
                    details: format!("failed to enter WAL journal mode (got '{updated}')"),
                });
            }
        }

        if options.fullfsync {
            conn.pragma_update(None, "fullfsync", "ON")
                .map_err(|err| DbError::sqlite("set fullfsync=ON", err))?;
        }
        let sync_mode = if options.synchronous_full {
            "FULL"
        } else {
            "NORMAL"
        };
        conn.pragma_update(None, "synchronous", sync_mode)
            .map_err(|err| DbError::sqlite("set synchronous", err))?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|err| DbError::sqlite("set foreign_keys=ON", err))?;

        conn
    };

    harden_db_and_sidecars(db_path)?;
    Ok(conn)
}

/// Opens a hardened read-only SQLite connection (`SQLITE_OPEN_READ_ONLY`, `query_only=ON`).
pub fn open_readonly_connection(
    db_path: &Path,
    busy_timeout_ms: u32,
) -> Result<Connection, DbError> {
    harden_db_and_sidecars(db_path)?;
    let conn = {
        let _umask = UmaskGuard::restrict_077()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(db_path, flags).map_err(|err| {
            DbError::sqlite(format!("open read-only '{}'", db_path.display()), err)
        })?;
        conn.busy_timeout(std::time::Duration::from_millis(u64::from(busy_timeout_ms)))
            .map_err(|err| DbError::sqlite("set read-only busy_timeout", err))?;
        conn.pragma_update(None, "query_only", "ON")
            .map_err(|err| DbError::sqlite("set query_only=ON", err))?;
        conn
    };
    harden_regular_file_0600(&shm_path(db_path))?;
    Ok(conn)
}

/// Reads `PRAGMA user_version` directly from SQLite file header bytes `[60..64]` (big-endian `u32`).
///
/// Validates the 16-byte `SQLite format 3\0` header magic and refuses symlinks (`O_NOFOLLOW`) so
/// offline recovery tools can verify database versions without invoking SQLite.
pub fn read_sqlite_header_user_version(db_path: &Path) -> Result<u32, DbError> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(db_path)
    {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(DbError::InvalidSqliteHeader {
                path: db_path.to_path_buf(),
                reason: "file does not exist".into(),
            });
        }
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(DbError::SymlinkRefused(db_path.to_path_buf()));
        }
        Err(err) => {
            return Err(DbError::io(
                format!("open header '{}'", db_path.display()),
                err,
            ));
        }
    };

    let meta = file
        .metadata()
        .map_err(|err| DbError::io(format!("fstat header '{}'", db_path.display()), err))?;
    if !meta.is_file() {
        return Err(DbError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: "not a regular file".into(),
        });
    }

    let mut header = [0u8; SQLITE_HEADER_MIN_LEN];
    file.read_exact(&mut header).map_err(|err| {
        DbError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: format!("failed to read 64-byte SQLite header: {err}"),
        }
    })?;

    if &header[..SQLITE_MAGIC.len()] != SQLITE_MAGIC {
        return Err(DbError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: "SQLite format 3 magic mismatch".into(),
        });
    }

    let ver_bytes = [
        header[SQLITE_USER_VERSION_OFFSET],
        header[SQLITE_USER_VERSION_OFFSET + 1],
        header[SQLITE_USER_VERSION_OFFSET + 2],
        header[SQLITE_USER_VERSION_OFFSET + 3],
    ];
    Ok(u32::from_be_bytes(ver_bytes))
}

/// Reads `PRAGMA user_version` via SQLite on an open connection.
pub fn read_pragma_user_version(conn: &Connection) -> Result<u32, DbError> {
    let raw: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|err| DbError::sqlite("query user_version", err))?;
    u32::try_from(raw).map_err(|_| DbError::InvalidSqliteHeader {
        path: PathBuf::from("<connection>"),
        reason: format!("negative or out-of-range user_version {raw}"),
    })
}

/// Runs `PRAGMA quick_check` and fails closed if zero rows or any page/index defect is reported.
pub fn verify_quick_check(conn: &Connection, db_path: &Path) -> Result<(), DbError> {
    let mut stmt = conn
        .prepare("PRAGMA quick_check;")
        .map_err(|err| DbError::sqlite("prepare quick_check", err))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|err| DbError::sqlite("query quick_check", err))?;

    let mut saw_ok = false;
    let mut issues = Vec::new();
    for row in rows {
        let line = row.map_err(|err| DbError::sqlite("read quick_check row", err))?;
        if line == "ok" {
            saw_ok = true;
        } else {
            issues.push(line);
        }
    }
    if !issues.is_empty() {
        return Err(DbError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: issues.join("; "),
        });
    }
    if !saw_ok {
        return Err(DbError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: "PRAGMA quick_check returned zero rows".into(),
        });
    }
    Ok(())
}

/// Executes an atomic, `0600`, `quick_check`-verified `VACUUM INTO` snapshot to `dest_path`.
fn atomic_vacuum_into(
    conn: &Connection,
    dest_path: &Path,
    expected_version: u32,
) -> Result<(), DbError> {
    let parent = ensure_hardened_parent_dir(dest_path)?;
    let _ = ensure_not_symlink(dest_path)?;

    let mut tmp = TempFileGuard::new(unique_tmp_path(dest_path, "vacuum"));
    let tmp_str = tmp.path().to_str().ok_or_else(|| {
        DbError::InvalidPath(format!(
            "snapshot path '{}' is not valid UTF-8",
            tmp.path().display()
        ))
    })?;

    {
        let _umask = UmaskGuard::restrict_077()?;
        conn.execute("VACUUM INTO ?1", [tmp_str])
            .map_err(|err| DbError::sqlite(format!("VACUUM INTO '{}'", tmp.path().display()), err))?;
    }

    harden_regular_file_0600(tmp.path())?;

    // Verify header bytes [60..64] and run PRAGMA quick_check on the produced snapshot before swap.
    let snap_ver = read_sqlite_header_user_version(tmp.path())?;
    if snap_ver != expected_version {
        return Err(DbError::InvalidSqliteHeader {
            path: tmp.path().to_path_buf(),
            reason: format!(
                "snapshot user_version {snap_ver} did not match expected {expected_version}"
            ),
        });
    }
    {
        let check_conn = open_readonly_connection(tmp.path(), DEFAULT_BUSY_TIMEOUT_MS)?;
        verify_quick_check(&check_conn, tmp.path())?;
    }

    fsync_file(tmp.path())?;
    fs::rename(tmp.path(), dest_path).map_err(|err| {
        DbError::io(
            format!(
                "rename '{}' -> '{}'",
                tmp.path().display(),
                dest_path.display()
            ),
            err,
        )
    })?;
    tmp.disarm();
    fsync_dir(&parent)?;
    Ok(())
}

/// Stages bytes into a unique `0600` `O_NOFOLLOW` temp file, fsyncs, and returns its guard.
fn stage_0600_file<F>(dest_path: &Path, tag: &str, writer: F) -> Result<TempFileGuard, DbError>
where
    F: FnOnce(&mut File) -> Result<(), DbError>,
{
    let tmp = TempFileGuard::new(unique_tmp_path(dest_path, tag));
    {
        let _umask = UmaskGuard::restrict_077()?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(tmp.path())
            .map_err(|err| DbError::io(format!("create '{}'", tmp.path().display()), err))?;
        writer(&mut file)?;
        file.sync_all()
            .map_err(|err| DbError::io(format!("fsync '{}'", tmp.path().display()), err))?;
    }
    Ok(tmp)
}

fn fsync_file(path: &Path) -> Result<(), DbError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| DbError::io(format!("open for fsync '{}'", path.display()), err))?;
    file.sync_all()
        .map_err(|err| DbError::io(format!("fsync '{}'", path.display()), err))
}

fn fsync_dir(dir: &Path) -> Result<(), DbError> {
    let file = File::open(dir)
        .map_err(|err| DbError::io(format!("open dir for fsync '{}'", dir.display()), err))?;
    file.sync_all()
        .map_err(|err| DbError::io(format!("fsync dir '{}'", dir.display()), err))
}

pub(crate) fn update_db_versions_json(
    db_path: &Path,
    user_version: u32,
    pre_migration_backup: Option<&Path>,
) -> Result<(), DbError> {
    let parent = ensure_hardened_parent_dir(db_path)?;
    let db_name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            DbError::InvalidPath(format!(
                "database path '{}' has no valid UTF-8 filename",
                db_path.display()
            ))
        })?
        .to_owned();

    let versions_path = parent.join(DB_VERSIONS_FILENAME);
    let mut records: BTreeMap<String, DbVersionRecord> =
        if ensure_not_symlink(&versions_path)?.is_some() {
            let content = fs::read_to_string(&versions_path).map_err(|err| {
                DbError::io(format!("read '{}'", versions_path.display()), err)
            })?;
            serde_json::from_str(&content).map_err(|source| DbError::Json {
                context: format!("parse '{}'", versions_path.display()),
                source,
            })?
        } else {
            BTreeMap::new()
        };

    let backup_name = pre_migration_backup
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned);

    records.insert(
        db_name,
        DbVersionRecord {
            user_version,
            pre_migration_backup: backup_name,
            updated_ts_ms: now_unix_ms(),
            extra: Map::new(),
        },
    );

    let encoded = serde_json::to_vec_pretty(&records).map_err(|source| DbError::Json {
        context: "serialize db-versions.json".into(),
        source,
    })?;

    let mut tmp = stage_0600_file(&versions_path, "versions", |f| {
        f.write_all(&encoded)
            .map_err(|err| DbError::io("write db-versions.json", err))
    })?;
    fs::rename(tmp.path(), &versions_path).map_err(|err| {
        DbError::io(
            format!(
                "rename '{}' -> '{}'",
                tmp.path().display(),
                versions_path.display()
            ),
            err,
        )
    })?;
    tmp.disarm();
    fsync_dir(&parent)?;
    Ok(())
}

/// Applies forward-only migrations to `conn` and `db_path`.
///
/// - Fails closed with [`DbError::SchemaDowngrade`] if on-disk `user_version > target_version`.
/// - When upgrading an existing initialized database (`current > 0`), creates an atomic `0600`
///   `VACUUM INTO <db>.pre-v<target>.bak` snapshot first.
/// - Checkpoints WAL with `TRUNCATE` and verifies header bytes `[60..64]` match `user_version`.
/// - Updates `<db_dir>/db-versions.json` and writes a verified `.lkg` checkpoint.
pub fn apply_migrations(
    conn: &mut Connection,
    db_path: &Path,
    migrations: &[Migration],
) -> Result<MigrationOutcome, DbError> {
    if migrations.is_empty() {
        return Err(DbError::InvalidPath("migration list must not be empty".into()));
    }
    let mut prev_v = 0u32;
    for m in migrations {
        if m.version == 0 || m.version <= prev_v {
            return Err(DbError::InvalidPath(format!(
                "migration '{}' version {} must be strictly ascending and > 0",
                m.name, m.version
            )));
        }
        prev_v = m.version;
    }
    let target_version = prev_v;
    let current_version = read_pragma_user_version(conn)?;

    if current_version > target_version {
        return Err(DbError::SchemaDowngrade {
            db_path: db_path.to_path_buf(),
            current_version,
            supported_version: target_version,
        });
    }

    if current_version == target_version {
        return Ok(MigrationOutcome {
            previous_version: current_version,
            current_version,
            applied_versions: Vec::new(),
            pre_migration_backup: None,
            lkg_path: None,
        });
    }

    let pre_migration_backup = if current_version > 0 {
        verify_quick_check(conn, db_path)?;
        let bak_path = pre_migration_backup_path(db_path, target_version);
        // Preserve an existing pre-v<target> backup from an earlier partial multi-step attempt.
        if ensure_not_symlink(&bak_path)?.is_none() {
            atomic_vacuum_into(conn, &bak_path, current_version)?;
        }
        Some(bak_path)
    } else {
        None
    };

    let mut applied_versions = Vec::new();
    for migration in migrations.iter().filter(|m| m.version > current_version) {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| {
                DbError::sqlite(format!("begin migration v{}", migration.version), err)
            })?;
        tx.execute_batch(migration.sql).map_err(|err| {
            DbError::sqlite(
                format!("execute migration v{} ({})", migration.version, migration.name),
                err,
            )
        })?;
        tx.pragma_update(None, "user_version", migration.version)
            .map_err(|err| {
                DbError::sqlite(format!("set user_version={}", migration.version), err)
            })?;
        tx.commit().map_err(|err| {
            DbError::sqlite(format!("commit migration v{}", migration.version), err)
        })?;
        applied_versions.push(migration.version);
    }

    // Flush page 1 into the main DB file so offline header [60..64] reads match `user_version`.
    if !wal_checkpoint_truncate(conn)? {
        return Err(DbError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: "post-migration wal_checkpoint(TRUNCATE) was busy; header not synced".into(),
        });
    }
    harden_db_and_sidecars(db_path)?;

    let header_ver = read_sqlite_header_user_version(db_path)?;
    if header_ver != target_version {
        return Err(DbError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: format!(
                "post-migration header user_version {header_ver} != expected {target_version}"
            ),
        });
    }

    update_db_versions_json(db_path, target_version, pre_migration_backup.as_deref())?;
    let lkg = write_lkg_checkpoint(conn, db_path)?;

    Ok(MigrationOutcome {
        previous_version: current_version,
        current_version: target_version,
        applied_versions,
        pre_migration_backup,
        lkg_path: Some(lkg),
    })
}

/// Opens `owo.db` with primary durability flags (`0600`, `WAL`, `fullfsync=ON`) and runs all
/// pending forward-only migrations.
pub fn open_owo_db(db_path: &Path) -> Result<(Connection, MigrationOutcome), DbError> {
    let mut conn = open_hardened_connection(db_path, DbOpenOptions::owo_primary())?;
    let outcome = apply_migrations(&mut conn, db_path, owo_db_migrations())?;
    Ok((conn, outcome))
}

/// Writes an atomic, `0600`, `quick_check`-verified `.lkg` last-known-good snapshot via `VACUUM INTO`.
pub fn write_lkg_checkpoint(conn: &Connection, db_path: &Path) -> Result<PathBuf, DbError> {
    verify_quick_check(conn, db_path)?;
    let version = read_pragma_user_version(conn)?;
    let dest = lkg_path(db_path);
    atomic_vacuum_into(conn, &dest, version)?;
    Ok(dest)
}

/// Quarantines a corrupt database to `<db>.corrupt.<ts_ms>` and atomically restores verified `<db>.lkg`.
pub fn recover_from_lkg(db_path: &Path) -> Result<RecoveryReport, DbError> {
    let source = lkg_path(db_path);
    restore_verified_snapshot(db_path, &source, true, false)
}

/// Validates `<db>.pre-v<target_version>.bak` header bytes `[60..64]`, atomically restores it,
/// and refreshes `<db>.lkg` to the restored version so a subsequent LKG recovery never leaps
/// forward to an incompatible higher schema version.
pub fn restore_pre_migration_backup(
    db_path: &Path,
    target_version: u32,
) -> Result<RecoveryReport, DbError> {
    let source = pre_migration_backup_path(db_path, target_version);
    if ensure_not_symlink(&source)?.is_none() {
        return Err(DbError::BackupMissing(source));
    }
    let header_ver = read_sqlite_header_user_version(&source)?;
    if header_ver >= target_version {
        return Err(DbError::InvalidSqliteHeader {
            path: source,
            reason: format!(
                "pre-v{target_version} backup header user_version {header_ver} must be < {target_version}"
            ),
        });
    }
    restore_verified_snapshot(db_path, &source, false, true)
}

fn restore_verified_snapshot(
    db_path: &Path,
    source_path: &Path,
    quarantine_existing: bool,
    refresh_lkg: bool,
) -> Result<RecoveryReport, DbError> {
    let parent = ensure_hardened_parent_dir(db_path)?;
    let Some(src_meta) = ensure_not_symlink(source_path)? else {
        return Err(DbError::BackupMissing(source_path.to_path_buf()));
    };
    if !src_meta.is_file() {
        return Err(DbError::InvalidPath(format!(
            "snapshot '{}' is not a regular file",
            source_path.display()
        )));
    }

    let restored_version = read_sqlite_header_user_version(source_path)?;
    {
        let check_conn = open_readonly_connection(source_path, DEFAULT_BUSY_TIMEOUT_MS)?;
        verify_quick_check(&check_conn, source_path)?;
    }

    // Validate destination and sidecars before mutating anything on disk.
    harden_db_and_sidecars(db_path)?;

    // Stage and fsync the replacement copy BEFORE quarantining or deleting the existing DB/WAL.
    let mut tmp = stage_0600_file(db_path, "restore", |dst| {
        let mut src = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(source_path)
            .map_err(|err| {
                DbError::io(format!("open snapshot '{}'", source_path.display()), err)
            })?;
        io::copy(&mut src, dst)
            .map_err(|err| DbError::io("copy verified snapshot into staging file", err))?;
        Ok(())
    })?;

    let quarantine_path = if quarantine_existing && ensure_not_symlink(db_path)?.is_some() {
        let q_path = append_suffix(db_path, &format!(".corrupt.{}", now_unix_ms()));
        fs::rename(db_path, &q_path).map_err(|err| {
            DbError::io(
                format!("quarantine '{}' -> '{}'", db_path.display(), q_path.display()),
                err,
            )
        })?;
        harden_regular_file_0600(&q_path)?;
        Some(q_path)
    } else {
        None
    };

    // Remove stale WAL/SHM sidecars before swapping in the clean snapshot.
    for sidecar in [wal_path(db_path), shm_path(db_path)] {
        if ensure_not_symlink(&sidecar)?.is_some() {
            fs::remove_file(&sidecar)
                .map_err(|err| DbError::io(format!("remove stale '{}'", sidecar.display()), err))?;
        }
    }

    fs::rename(tmp.path(), db_path).map_err(|err| {
        DbError::io(
            format!("restore '{}' -> '{}'", tmp.path().display(), db_path.display()),
            err,
        )
    })?;
    tmp.disarm();
    fsync_dir(&parent)?;

    if refresh_lkg {
        let lkg_dest = lkg_path(db_path);
        let _ = ensure_not_symlink(&lkg_dest)?;
        let mut lkg_tmp = stage_0600_file(&lkg_dest, "lkg-refresh", |dst| {
            let mut src = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(db_path)
                .map_err(|err| DbError::io("open restored db for lkg refresh", err))?;
            io::copy(&mut src, dst)
                .map_err(|err| DbError::io("copy restored db into lkg staging", err))?;
            Ok(())
        })?;
        fs::rename(lkg_tmp.path(), &lkg_dest).map_err(|err| {
            DbError::io(
                format!(
                    "refresh lkg '{}' -> '{}'",
                    lkg_tmp.path().display(),
                    lkg_dest.display()
                ),
                err,
            )
        })?;
        lkg_tmp.disarm();
        fsync_dir(&parent)?;
    }

    update_db_versions_json(db_path, restored_version, None)?;

    Ok(RecoveryReport {
        db_path: db_path.to_path_buf(),
        source_path: source_path.to_path_buf(),
        quarantine_path,
        restored_version,
    })
}
