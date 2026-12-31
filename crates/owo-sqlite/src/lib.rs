//! Hardened SQLite lifecycle shared by OwO Zone B1 daemons.
//!
//! One writer holds `<db>.lock` via `flock(LOCK_EX | LOCK_NB)` for the connection lifetime.
//! Pre-migration `VACUUM INTO` always replaces `.pre-v<target>.bak` so a rollback return-trip
//! cannot restore a stale snapshot.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use owo_ctl::sqlite_fs::{
    self, TempPathGuard, append_suffix, check_not_symlink, ensure_dir_0700, fsync_dir,
    harden_regular_file_0600_if_exists, open_regular_nofollow, remove_sqlite_sidecars,
    stage_and_commit_0600, unique_tmp_path, write_atomic_0600,
};
use owo_ctl::{CtlError, ErrorCode, UmaskGuard};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Canonical version ledger filename.
pub use owo_ctl::sqlite_fs::DB_VERSIONS_FILENAME;
/// Default busy timeout in milliseconds.
pub const DEFAULT_BUSY_TIMEOUT_MS: u32 = 5_000;
/// Maximum accepted `db-versions.json` payload size in bytes (`64 KiB`, matching `owo-cli`).
const MAX_DB_VERSIONS_BYTES: u64 = 64 * 1024;

static QUARANTINE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Fail-closed SQLite lifecycle error.
#[derive(Debug)]
#[non_exhaustive]
pub enum SqliteError {
    InvalidPath(String),
    SymlinkRefused(PathBuf),
    InsecurePermissions {
        path: PathBuf,
        mode: u32,
        uid: u32,
        expected_uid: u32,
        reason: String,
    },
    InvalidSqliteHeader {
        path: PathBuf,
        reason: String,
    },
    SchemaDowngrade {
        db_path: PathBuf,
        current_version: u32,
        supported_version: u32,
    },
    IntegrityCheckFailed {
        path: PathBuf,
        details: String,
    },
    BackupMissing(PathBuf),
    WriterLocked {
        path: PathBuf,
    },
    Io {
        context: String,
        source: io::Error,
    },
    Sqlite {
        context: String,
        source: rusqlite::Error,
    },
    Json {
        context: String,
        source: serde_json::Error,
    },
    LockPoisoned,
}

impl SqliteError {
    /// Maps this error to a canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidPath(_) => ErrorCode::InvalidParams,
            Self::SymlinkRefused(_) | Self::InsecurePermissions { .. } => ErrorCode::Unauthorized,
            Self::SchemaDowngrade { .. } => ErrorCode::UnsupportedVersion,
            Self::WriterLocked { .. } => ErrorCode::Conflict,
            Self::InvalidSqliteHeader { .. }
            | Self::IntegrityCheckFailed { .. }
            | Self::BackupMissing(_)
            | Self::Io { .. }
            | Self::Sqlite { .. }
            | Self::Json { .. }
            | Self::LockPoisoned => ErrorCode::InternalError,
        }
    }

    /// Wraps an underlying filesystem I/O error with context.
    pub fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    fn sqlite(context: impl Into<String>, source: rusqlite::Error) -> Self {
        Self::Sqlite {
            context: context.into(),
            source,
        }
    }
}

impl From<CtlError> for SqliteError {
    fn from(err: CtlError) -> Self {
        match err {
            CtlError::InvalidPath { path, reason } => {
                Self::InvalidPath(format!("'{path}': {reason}"))
            }
            CtlError::InvalidParams(msg) => Self::InvalidPath(msg),
            CtlError::SymlinkRefused(path) => Self::SymlinkRefused(path),
            CtlError::InsecurePermissions {
                path,
                mode,
                uid,
                expected_uid,
                reason,
            } => Self::InsecurePermissions {
                path,
                mode,
                uid,
                expected_uid,
                reason,
            },
            CtlError::Io { context, source } => Self::Io { context, source },
            CtlError::LockPoisoned => Self::LockPoisoned,
            other => Self::InvalidPath(other.to_string()),
        }
    }
}

impl fmt::Display for SqliteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(msg) => write!(f, "invalid database path: {msg}"),
            Self::SymlinkRefused(path) => write!(f, "refused symlink at '{}'", path.display()),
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
                write!(f, "SQLite integrity check failed on '{}': {details}", path.display())
            }
            Self::BackupMissing(path) => write!(f, "required SQLite backup missing at '{}'", path.display()),
            Self::WriterLocked { path } => {
                write!(f, "database writer lock held at '{}'", path.display())
            }
            Self::Io { context, source } => write!(f, "I/O error ({context}): {source}"),
            Self::Sqlite { context, source } => write!(f, "SQLite error ({context}): {source}"),
            Self::Json { context, source } => write!(f, "JSON error ({context}): {source}"),
            Self::LockPoisoned => write!(f, "internal synchronization lock poisoned"),
        }
    }
}

impl std::error::Error for SqliteError {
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

/// Connection hardening flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DbOpenOptions {
    pub fullfsync: bool,
    pub incremental_auto_vacuum: bool,
    pub synchronous_full: bool,
    pub busy_timeout_ms: u32,
    pub exclusive_writer_lock: bool,
}

impl DbOpenOptions {
    /// Primary daemon writer profile (`WAL`, `fullfsync=ON`, exclusive flock).
    #[must_use]
    pub const fn primary() -> Self {
        Self {
            fullfsync: true,
            incremental_auto_vacuum: false,
            synchronous_full: true,
            busy_timeout_ms: DEFAULT_BUSY_TIMEOUT_MS,
            exclusive_writer_lock: true,
        }
    }

    /// Writer profile without an extra flock (caller already holds a process lock).
    #[must_use]
    pub const fn primary_unlocked() -> Self {
        Self {
            exclusive_writer_lock: false,
            ..Self::primary()
        }
    }

    /// High-throughput bounded profile for `owo-log.db` (`WAL`, incremental auto-vacuum, `NORMAL`).
    #[must_use]
    pub const fn log() -> Self {
        Self {
            fullfsync: false,
            incremental_auto_vacuum: true,
            synchronous_full: false,
            busy_timeout_ms: DEFAULT_BUSY_TIMEOUT_MS,
            exclusive_writer_lock: false,
        }
    }
}

/// Summary returned by [`apply_migrations`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationOutcome {
    pub previous_version: u32,
    pub current_version: u32,
    pub applied_versions: Vec<u32>,
    pub pre_migration_backup: Option<PathBuf>,
    pub lkg_path: Option<PathBuf>,
}

/// Summary returned by recovery helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    pub db_path: PathBuf,
    pub source_path: PathBuf,
    pub quarantine_path: Option<PathBuf>,
    pub restored_version: u32,
}

/// Persisted `db-versions.json` record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbVersionRecord {
    pub user_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_migration_backup: Option<String>,
    #[serde(default)]
    pub updated_ts_ms: u64,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Exclusive `<db>.lock` held for a writer lifetime.
pub struct DbLock {
    file: File,
    path: PathBuf,
}

impl DbLock {
    /// Acquires `flock(LOCK_EX | LOCK_NB)` on `<db>.lock`.
    pub fn acquire(db_path: &Path) -> Result<Self, SqliteError> {
        ensure_hardened_parent_dir(db_path)?;
        let path = lock_path(db_path);
        let file = {
            let _umask = UmaskGuard::restrict_077()?;
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                .map_err(|err| match err.raw_os_error() {
                    Some(libc::ELOOP) => SqliteError::SymlinkRefused(path.clone()),
                    _ => SqliteError::io(format!("open lock '{}'", path.display()), err),
                })?
        };
        harden_regular_file_0600(&path)?;
        // SAFETY: `LOCK_EX | LOCK_NB` is a valid flock request on an owned fd.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock
                || err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
            {
                return Err(SqliteError::WriterLocked { path });
            }
            return Err(SqliteError::io(format!("flock '{}'", path.display()), err));
        }
        Ok(Self { file, path })
    }

    /// Lockfile path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DbLock {
    fn drop(&mut self) {
        // SAFETY: unlock the advisory flock held by this owned fd.
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Hardened writer connection plus optional exclusive flock.
pub struct HardenedDb {
    conn: Connection,
    path: PathBuf,
    _lock: Option<DbLock>,
}

impl HardenedDb {
    /// Opens a hardened writer, optionally taking the exclusive `<db>.lock`.
    pub fn open(path: &Path, options: DbOpenOptions) -> Result<Self, SqliteError> {
        let lock = if options.exclusive_writer_lock {
            Some(DbLock::acquire(path)?)
        } else {
            None
        };
        let conn = open_hardened_connection(path, options)?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            _lock: lock,
        })
    }

    /// Borrow the live connection.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Mutably borrow the live connection.
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Database path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Apply migrations on this writer.
    pub fn apply_migrations(
        &mut self,
        migrations: &[Migration],
    ) -> Result<MigrationOutcome, SqliteError> {
        apply_migrations(&mut self.conn, &self.path, migrations)
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `<db>.lock` path.
#[must_use]
pub fn lock_path(db_path: &Path) -> PathBuf {
    append_suffix(db_path, ".lock")
}

/// `<db>.pre-v<target>.bak` path.
#[must_use]
pub fn pre_migration_backup_path(db_path: &Path, target_version: u32) -> PathBuf {
    append_suffix(db_path, &format!(".pre-v{target_version}.bak"))
}

/// `<db>.lkg` path.
#[must_use]
pub fn lkg_path(db_path: &Path) -> PathBuf {
    append_suffix(db_path, ".lkg")
}

fn wal_path(db_path: &Path) -> PathBuf {
    append_suffix(db_path, "-wal")
}

fn shm_path(db_path: &Path) -> PathBuf {
    append_suffix(db_path, "-shm")
}

fn ensure_hardened_parent_dir(db_path: &Path) -> Result<PathBuf, SqliteError> {
    let parent = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            SqliteError::InvalidPath(format!(
                "database path '{}' has no parent directory",
                db_path.display()
            ))
        })?;
    ensure_dir_0700(parent)?;
    Ok(parent.to_path_buf())
}

/// Hardens an existing regular file to `0600` via [`owo_ctl::sqlite_fs`], returning `Ok(())`
/// when absent.
///
/// Group/world-writable modes (`mode & 0o022 != 0`) and symlinks fail closed without chmod.
/// Safe read-excessive modes (`0644`, `0700`, ...) auto-tighten to `0600`.
pub fn harden_regular_file_0600(path: &Path) -> Result<(), SqliteError> {
    harden_regular_file_0600_if_exists(path).map_err(SqliteError::from)
}

/// Hardens `<db>`, `<db>-wal`, and `<db>-shm` to `0600`, failing closed on group/world-writable modes.
pub fn harden_db_and_sidecars(db_path: &Path) -> Result<(), SqliteError> {
    if db_path.as_os_str().is_empty() {
        return Err(SqliteError::InvalidPath(
            "database path must not be empty".into(),
        ));
    }
    harden_regular_file_0600(db_path)?;
    harden_regular_file_0600(&wal_path(db_path))?;
    harden_regular_file_0600(&shm_path(db_path))?;
    Ok(())
}

/// WAL checkpoint truncate. Returns `Ok(false)` when a reader kept the WAL busy.
pub fn wal_checkpoint_truncate(conn: &Connection) -> Result<bool, SqliteError> {
    let (busy, _log, _checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(|err| SqliteError::sqlite("wal_checkpoint(TRUNCATE)", err))?;
    Ok(busy == 0)
}

/// Opens a hardened SQLite connection without taking `<db>.lock`.
pub fn open_hardened_connection(
    db_path: &Path,
    options: DbOpenOptions,
) -> Result<Connection, SqliteError> {
    ensure_hardened_parent_dir(db_path)?;
    let _ = check_not_symlink(db_path)?;
    harden_db_and_sidecars(db_path)?;
    let conn = {
        let _umask = UmaskGuard::restrict_077()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(db_path, flags)
            .map_err(|err| SqliteError::sqlite(format!("open '{}'", db_path.display()), err))?;
        conn.busy_timeout(std::time::Duration::from_millis(u64::from(
            options.busy_timeout_ms,
        )))
        .map_err(|err| SqliteError::sqlite("set busy_timeout", err))?;
        if options.incremental_auto_vacuum {
            let current_av: i64 = conn
                .pragma_query_value(None, "auto_vacuum", |r| r.get(0))
                .map_err(|err| SqliteError::sqlite("query auto_vacuum", err))?;
            if current_av != 2 {
                conn.pragma_update(None, "auto_vacuum", 2_i64)
                    .map_err(|err| SqliteError::sqlite("set auto_vacuum=INCREMENTAL", err))?;
                let page_count: i64 = conn
                    .pragma_query_value(None, "page_count", |r| r.get(0))
                    .map_err(|err| SqliteError::sqlite("query page_count", err))?;
                if page_count > 0 {
                    conn.execute_batch("VACUUM;").map_err(|err| {
                        SqliteError::sqlite("vacuum for incremental auto_vacuum", err)
                    })?;
                }
            }
        }
        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .map_err(|err| SqliteError::sqlite("query journal_mode", err))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            let updated: String = conn
                .query_row("PRAGMA journal_mode = WAL;", [], |r| r.get(0))
                .map_err(|err| SqliteError::sqlite("set journal_mode=WAL", err))?;
            if !updated.eq_ignore_ascii_case("wal") {
                return Err(SqliteError::IntegrityCheckFailed {
                    path: db_path.to_path_buf(),
                    details: format!("failed to enter WAL journal mode (got '{updated}')"),
                });
            }
        }
        if options.fullfsync {
            conn.pragma_update(None, "fullfsync", "ON")
                .map_err(|err| SqliteError::sqlite("set fullfsync=ON", err))?;
        }
        if options.synchronous_full {
            conn.pragma_update(None, "synchronous", "FULL")
                .map_err(|err| SqliteError::sqlite("set synchronous=FULL", err))?;
        } else {
            conn.pragma_update(None, "synchronous", "NORMAL")
                .map_err(|err| SqliteError::sqlite("set synchronous=NORMAL", err))?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|err| SqliteError::sqlite("set foreign_keys=ON", err))?;
        conn
    };
    harden_db_and_sidecars(db_path)?;
    Ok(conn)
}

/// Opens a hardened read-only SQLite connection (`SQLITE_OPEN_READ_ONLY`).
pub fn open_readonly_connection(
    db_path: &Path,
    busy_timeout_ms: u32,
) -> Result<Connection, SqliteError> {
    harden_regular_file_0600(db_path)?;
    let conn = {
        let _umask = UmaskGuard::restrict_077()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        Connection::open_with_flags(db_path, flags).map_err(|err| {
            SqliteError::sqlite(format!("open read-only '{}'", db_path.display()), err)
        })?
    };
    conn.busy_timeout(std::time::Duration::from_millis(u64::from(busy_timeout_ms)))
        .map_err(|err| SqliteError::sqlite("set busy_timeout", err))?;
    conn.pragma_update(None, "query_only", "ON")
        .map_err(|err| SqliteError::sqlite("set query_only=ON", err))?;
    Ok(conn)
}

/// Reads header `user_version` via `owo-ctl` (zero extra SQLite open).
pub fn read_sqlite_header_user_version(db_path: &Path) -> Result<u32, SqliteError> {
    owo_ctl::read_sqlite_header_user_version(db_path).map_err(|err| match err {
        owo_ctl::CtlError::SymlinkRefused(path) => SqliteError::SymlinkRefused(path),
        other => SqliteError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: other.to_string(),
        },
    })
}

/// Reads `PRAGMA user_version` from an open connection.
pub fn read_pragma_user_version(conn: &Connection) -> Result<u32, SqliteError> {
    let raw: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|err| SqliteError::sqlite("query user_version", err))?;
    u32::try_from(raw).map_err(|_| SqliteError::InvalidSqliteHeader {
        path: PathBuf::from("<connection>"),
        reason: format!("negative or out-of-range user_version {raw}"),
    })
}

/// Runs `PRAGMA quick_check`.
pub fn verify_quick_check(conn: &Connection, db_path: &Path) -> Result<(), SqliteError> {
    let mut stmt = conn
        .prepare("PRAGMA quick_check;")
        .map_err(|err| SqliteError::sqlite("prepare quick_check", err))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|err| SqliteError::sqlite("query quick_check", err))?;
    let mut saw_ok = false;
    let mut issues = Vec::new();
    for row in rows {
        let line = row.map_err(|err| SqliteError::sqlite("read quick_check row", err))?;
        if line == "ok" {
            saw_ok = true;
        } else {
            issues.push(line);
        }
    }
    if !issues.is_empty() {
        return Err(SqliteError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: issues.join("; "),
        });
    }
    if !saw_ok {
        return Err(SqliteError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: "PRAGMA quick_check returned zero rows".into(),
        });
    }
    Ok(())
}

fn fsync_file(path: &Path) -> Result<(), SqliteError> {
    let file = open_regular_nofollow(path)?;
    file.sync_all()
        .map_err(|err| SqliteError::io(format!("fsync '{}'", path.display()), err))
}

fn atomic_vacuum_into(
    conn: &Connection,
    dest_path: &Path,
    expected_version: u32,
) -> Result<(), SqliteError> {
    let parent = ensure_hardened_parent_dir(dest_path)?;
    let _ = check_not_symlink(dest_path)?;
    let mut tmp = TempPathGuard::file(unique_tmp_path(dest_path, "vacuum"));
    let tmp_str = tmp.path().to_str().ok_or_else(|| {
        SqliteError::InvalidPath(format!(
            "snapshot path '{}' is not valid UTF-8",
            tmp.path().display()
        ))
    })?;
    {
        let _umask = UmaskGuard::restrict_077()?;
        conn.execute("VACUUM INTO ?1", [tmp_str]).map_err(|err| {
            SqliteError::sqlite(format!("VACUUM INTO '{}'", tmp.path().display()), err)
        })?;
    }
    harden_regular_file_0600(tmp.path())?;
    let snap_ver = read_sqlite_header_user_version(tmp.path())?;
    if snap_ver != expected_version {
        return Err(SqliteError::InvalidSqliteHeader {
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
        SqliteError::io(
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

struct LedgerLock {
    file: File,
}

impl LedgerLock {
    fn acquire(versions_path: &Path) -> Result<Self, SqliteError> {
        let path = append_suffix(versions_path, ".lock");
        let file = {
            let _umask = UmaskGuard::restrict_077()?;
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                .map_err(|err| match err.raw_os_error() {
                    Some(libc::ELOOP) => SqliteError::SymlinkRefused(path.clone()),
                    _ => SqliteError::io(format!("open ledger lock '{}'", path.display()), err),
                })?
        };
        harden_regular_file_0600(&path)?;
        loop {
            // SAFETY: `LOCK_EX` is a valid blocking advisory flock request on an owned fd.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { file });
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(SqliteError::io(format!("flock '{}'", path.display()), err));
        }
    }
}

impl Drop for LedgerLock {
    fn drop(&mut self) {
        // SAFETY: unlocks the advisory flock held by this owned fd.
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn read_regular_string_bounded_nofollow(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<String>, SqliteError> {
    let file = match open_regular_nofollow(path) {
        Ok(f) => f,
        Err(CtlError::Io { ref source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => return Err(SqliteError::from(err)),
    };
    let mut raw = Vec::new();
    (&file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|err| SqliteError::io(format!("read '{}'", path.display()), err))?;
    if raw.len() as u64 > max_bytes {
        return Err(SqliteError::InvalidPath(format!(
            "'{}' exceeds maximum size of {max_bytes} bytes",
            path.display()
        )));
    }
    let content = String::from_utf8(raw).map_err(|err| {
        SqliteError::InvalidPath(format!("'{}' is not valid UTF-8: {err}", path.display()))
    })?;
    Ok(Some(content))
}

fn load_db_versions_records(
    versions_path: &Path,
) -> Result<BTreeMap<String, DbVersionRecord>, SqliteError> {
    harden_regular_file_0600(versions_path)?;
    if let Some(content) = read_regular_string_bounded_nofollow(versions_path, MAX_DB_VERSIONS_BYTES)?
    {
        serde_json::from_str(&content).map_err(|source| SqliteError::Json {
            context: format!("parse '{}'", versions_path.display()),
            source,
        })
    } else {
        Ok(BTreeMap::new())
    }
}

/// Validates parent directory permissions, UTF-8 DB filename, `db-versions.json` permissions
/// (`0600`, non-symlink, fail-closed on `0o022`/`0o7000`), and JSON parseability before any
/// primary database schema migration or destructive recovery runs.
pub fn preflight_db_versions_json(db_path: &Path) -> Result<(), SqliteError> {
    let parent = ensure_hardened_parent_dir(db_path)?;
    let _ = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            SqliteError::InvalidPath(format!(
                "database path '{}' has no valid UTF-8 filename",
                db_path.display()
            ))
        })?;
    let versions_path = parent.join(DB_VERSIONS_FILENAME);
    let _ = load_db_versions_records(&versions_path)?;
    Ok(())
}

/// Atomically updates `<db_dir>/db-versions.json` at `0600` (`O_NOFOLLOW`, `fsync_dir`,
/// serialized via sibling `db-versions.json.lock`), preserving both sibling DB entries and
/// unknown forward-tolerant fields on the updated entry.
pub fn update_db_versions_json(
    db_path: &Path,
    user_version: u32,
    pre_migration_backup: Option<&Path>,
) -> Result<(), SqliteError> {
    let parent = ensure_hardened_parent_dir(db_path)?;
    let db_name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            SqliteError::InvalidPath(format!(
                "database path '{}' has no valid UTF-8 filename",
                db_path.display()
            ))
        })?
        .to_owned();
    let versions_path = parent.join(DB_VERSIONS_FILENAME);
    let _ledger_lock = LedgerLock::acquire(&versions_path)?;
    let mut records = load_db_versions_records(&versions_path)?;
    let existing_extra = records
        .remove(&db_name)
        .map(|prev| prev.extra)
        .unwrap_or_default();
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
            extra: existing_extra,
        },
    );
    let encoded = serde_json::to_vec_pretty(&records).map_err(|source| SqliteError::Json {
        context: "serialize db-versions.json".into(),
        source,
    })?;
    write_atomic_0600(&versions_path, &encoded, "versions")?;
    Ok(())
}

/// Applies forward-only migrations and always replaces `.pre-v<target>.bak` on upgrade.
pub fn apply_migrations(
    conn: &mut Connection,
    db_path: &Path,
    migrations: &[Migration],
) -> Result<MigrationOutcome, SqliteError> {
    if migrations.is_empty() {
        return Err(SqliteError::InvalidPath(
            "migration list must not be empty".into(),
        ));
    }
    let mut prev_v = 0u32;
    for m in migrations {
        if m.version == 0 || m.version <= prev_v {
            return Err(SqliteError::InvalidPath(format!(
                "migration '{}' version {} must be strictly ascending and > 0",
                m.name, m.version
            )));
        }
        prev_v = m.version;
    }
    let target_version = prev_v;
    let current_version = read_pragma_user_version(conn)?;
    if current_version > target_version {
        return Err(SqliteError::SchemaDowngrade {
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
    // Preflight ledger and LKG target BEFORE mutating schema so a tampered/corrupt ledger
    // cannot leave the DB upgraded while db-versions.json / .lkg remain stuck at the old version.
    preflight_db_versions_json(db_path)?;
    let _ = check_not_symlink(&lkg_path(db_path))?;
    let pre_migration_backup = if current_version > 0 {
        verify_quick_check(conn, db_path)?;
        let bak_path = pre_migration_backup_path(db_path, target_version);
        atomic_vacuum_into(conn, &bak_path, current_version)?;
        Some(bak_path)
    } else {
        None
    };
    let mut applied_versions = Vec::new();
    for migration in migrations.iter().filter(|m| m.version > current_version) {
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| {
                SqliteError::sqlite(format!("begin migration v{}", migration.version), err)
            })?;
        tx.execute_batch(migration.sql).map_err(|err| {
            SqliteError::sqlite(
                format!(
                    "execute migration v{} ({})",
                    migration.version, migration.name
                ),
                err,
            )
        })?;
        tx.pragma_update(None, "user_version", migration.version)
            .map_err(|err| {
                SqliteError::sqlite(format!("set user_version={}", migration.version), err)
            })?;
        tx.commit().map_err(|err| {
            SqliteError::sqlite(format!("commit migration v{}", migration.version), err)
        })?;
        applied_versions.push(migration.version);
    }
    if !wal_checkpoint_truncate(conn)? {
        return Err(SqliteError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: "post-migration wal_checkpoint(TRUNCATE) was busy; header not synced".into(),
        });
    }
    harden_db_and_sidecars(db_path)?;
    let header_ver = read_sqlite_header_user_version(db_path)?;
    if header_ver != target_version {
        return Err(SqliteError::InvalidSqliteHeader {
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

/// Writes a verified `.lkg` snapshot.
pub fn write_lkg_checkpoint(conn: &Connection, db_path: &Path) -> Result<PathBuf, SqliteError> {
    verify_quick_check(conn, db_path)?;
    let version = read_pragma_user_version(conn)?;
    let dest = lkg_path(db_path);
    atomic_vacuum_into(conn, &dest, version)?;
    Ok(dest)
}

/// Restores `<db>.lkg` after quarantining a corrupt live file.
pub fn recover_from_lkg(db_path: &Path) -> Result<RecoveryReport, SqliteError> {
    restore_verified_snapshot(db_path, &lkg_path(db_path), true, false)
}

/// Restores `.pre-v<target>.bak` and refreshes `.lkg` to the restored version.
pub fn restore_pre_migration_backup(
    db_path: &Path,
    target_version: u32,
) -> Result<RecoveryReport, SqliteError> {
    let source = pre_migration_backup_path(db_path, target_version);
    if check_not_symlink(&source)?.is_none() {
        return Err(SqliteError::BackupMissing(source));
    }
    let header_ver = read_sqlite_header_user_version(&source)?;
    if header_ver >= target_version {
        return Err(SqliteError::InvalidSqliteHeader {
            path: source,
            reason: format!(
                "pre-v{target_version} backup header user_version {header_ver} must be < {target_version}"
            ),
        });
    }
    restore_verified_snapshot(db_path, &source, false, true)
}

/// Copies a restored database onto `<db>.lkg` without opening SQLite. Used by offline `owo rollback`.
pub fn refresh_lkg_from_db_file(db_path: &Path) -> Result<PathBuf, SqliteError> {
    sqlite_fs::refresh_lkg_from_db_file(db_path).map_err(SqliteError::from)
}

fn restore_verified_snapshot(
    db_path: &Path,
    source_path: &Path,
    quarantine_existing: bool,
    refresh_lkg: bool,
) -> Result<RecoveryReport, SqliteError> {
    let _parent = ensure_hardened_parent_dir(db_path)?;
    let Some(src_meta) = check_not_symlink(source_path)? else {
        return Err(SqliteError::BackupMissing(source_path.to_path_buf()));
    };
    if !src_meta.is_file() {
        return Err(SqliteError::InvalidPath(format!(
            "snapshot '{}' is not a regular file",
            source_path.display()
        )));
    }
    let restored_version = read_sqlite_header_user_version(source_path)?;
    {
        let check_conn = open_readonly_connection(source_path, DEFAULT_BUSY_TIMEOUT_MS)?;
        verify_quick_check(&check_conn, source_path)?;
    }
    harden_db_and_sidecars(db_path)?;
    preflight_db_versions_json(db_path)?;
    if refresh_lkg {
        let lkg = lkg_path(db_path);
        if let Some(meta) = check_not_symlink(&lkg)? {
            if meta.is_dir() {
                return Err(SqliteError::InvalidPath(format!(
                    "refusing directory at LKG path '{}'",
                    lkg.display()
                )));
            }
        }
    }
    let mut quarantine_path = None;
    stage_and_commit_0600(
        db_path,
        "restore",
        true,
        |dst| -> Result<(), SqliteError> {
            let mut src = open_regular_nofollow(source_path)?;
            io::copy(&mut src, dst)
                .map_err(|err| SqliteError::io("copy verified snapshot into staging file", err))?;
            Ok(())
        },
        |_staged| -> Result<(), SqliteError> {
            let _ = remove_sqlite_sidecars(db_path)?;
            if quarantine_existing && check_not_symlink(db_path)?.is_some() {
                let seq = QUARANTINE_COUNTER.fetch_add(1, Ordering::Relaxed);
                let q_path = append_suffix(db_path, &format!(".corrupt.{}.{seq}", now_unix_ms()));
                fs::rename(db_path, &q_path).map_err(|err| {
                    SqliteError::io(
                        format!(
                            "quarantine '{}' -> '{}'",
                            db_path.display(),
                            q_path.display()
                        ),
                        err,
                    )
                })?;
                harden_regular_file_0600(&q_path)?;
                quarantine_path = Some(q_path);
            }
            Ok(())
        },
    )?;
    if refresh_lkg {
        refresh_lkg_from_db_file(db_path)?;
    }
    update_db_versions_json(db_path, restored_version, None)?;
    Ok(RecoveryReport {
        db_path: db_path.to_path_buf(),
        source_path: source_path.to_path_buf(),
        quarantine_path,
        restored_version,
    })
}
