//! Hardened metadata-only SQLite store for `~/.owo/products/authd/authd.db`.
//!
//! Matches the `owod` storage hardening contract (`CHARTER.md` §4, §10.3):
//! - `0700` parent directory and `0600` DB/WAL/SHM files created under `umask(0o077)` with
//!   `O_NOFOLLOW` symlink refusal and owner UID verification.
//! - `WAL` journal mode, `fullfsync=ON`, `synchronous=FULL`, `foreign_keys=ON`.
//! - Forward-only `PRAGMA user_version` migrations with pre-migration `VACUUM INTO .pre-v<N>.bak`,
//!   header bytes `[60..64]` verification, `db-versions.json`, and `.lkg` snapshots.
//! - Strictly metadata-only tables (`auth_profiles`, `auth_sessions`, `auth_handoffs`,
//!   `auth_tunnel_states`); zero raw credential columns and fail-closed secret scanning.

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::AuthError;
use crate::model::{
    validate_concrete_host_id, validate_query_host_id, validate_slug, AuthProvider, HandoffRecord,
    HandoffStatus, ProfileRecord, ProfileStatus, SessionRecord, SwitchTier, TunnelRecord,
    TunnelState,
};
use crate::permissions::{
    validate_bundle_id, validate_dr_fingerprint, validate_permission_id, HostPermissionRecord,
    PermReportEntry, TccStatus, CODE_SIGNING_PERMISSION_ID,
};
use crate::secret_guard::{reject_raw_credentials, validate_keychain_uri, validate_metadata_map};

/// Canonical database filename under `~/.owo/products/authd/`.
pub const AUTHD_DB_FILENAME: &str = "authd.db";

/// Version ledger written beside `authd.db` for offline `owo rollback`.
pub const DB_VERSIONS_FILENAME: &str = "db-versions.json";

/// Current `PRAGMA user_version` schema version for `authd.db`.
pub const AUTHD_DB_SCHEMA_VERSION: u32 = 3;

/// SQLite 3 file header magic bytes (`[0..16]`).
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Byte offset of big-endian `u32` `PRAGMA user_version` in the SQLite file header.
const SQLITE_USER_VERSION_OFFSET: usize = 60;

/// Minimum header bytes required to inspect magic + `user_version`.
const SQLITE_HEADER_MIN_LEN: usize = 64;

/// Default busy timeout for single-writer `authd.db`.
pub const DEFAULT_BUSY_TIMEOUT_MS: u32 = 5_000;

/// Process-wide lock serializing temporary `umask(0o077)` guards around SQLite file creation.
static UMASK_LOCK: Mutex<()> = Mutex::new(());

/// Monotonic counter for unique atomic staging temp filenames.
static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Forward-only SQLite migration step.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Summary returned after opening or migrating `authd.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationOutcome {
    pub previous_version: u32,
    pub current_version: u32,
    pub applied_versions: Vec<u32>,
    pub pre_migration_backup: Option<PathBuf>,
    pub lkg_path: Option<PathBuf>,
}

/// Persisted entry inside `<db_dir>/db-versions.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbVersionRecord {
    pub user_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_migration_backup: Option<String>,
    pub updated_ts_ms: u64,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Forward-only metadata-only migrations for `authd.db` (zero raw credential columns).
const AUTHD_DB_MIGRATIONS: [Migration; 3] = [
    Migration {
        version: 1,
        name: "genesis_auth_metadata",
        sql: r#"
CREATE TABLE IF NOT EXISTS auth_profiles (
    host_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    profile TEXT NOT NULL,
    account_label TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'unknown',
    expires_at_unix_ms INTEGER,
    config_dir TEXT,
    keychain_ref TEXT,
    is_active INTEGER NOT NULL DEFAULT 0 CHECK (is_active IN (0, 1)),
    updated_at_unix_ms INTEGER NOT NULL,
    PRIMARY KEY (host_id, provider, profile)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_auth_profiles_active
    ON auth_profiles(host_id, provider)
    WHERE is_active = 1;

CREATE TABLE IF NOT EXISTS auth_sessions (
    host_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    profile TEXT NOT NULL,
    resume_session_ref TEXT,
    state TEXT NOT NULL DEFAULT 'active',
    updated_at_unix_ms INTEGER NOT NULL,
    PRIMARY KEY (host_id, session_id)
);

CREATE INDEX IF NOT EXISTS idx_auth_sessions_host_provider
    ON auth_sessions(host_id, provider);

CREATE TABLE IF NOT EXISTS auth_handoffs (
    handoff_id TEXT PRIMARY KEY NOT NULL,
    host_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    from_profile TEXT,
    to_profile TEXT NOT NULL,
    tier TEXT NOT NULL,
    status TEXT NOT NULL,
    handoff_markdown TEXT NOT NULL,
    created_at_unix_ms INTEGER NOT NULL,
    resolved_at_unix_ms INTEGER
);

CREATE INDEX IF NOT EXISTS idx_auth_handoffs_host_status
    ON auth_handoffs(host_id, status);

CREATE TABLE IF NOT EXISTS auth_tunnel_states (
    host_id TEXT NOT NULL,
    provider TEXT NOT NULL,
    state TEXT NOT NULL,
    target_profile TEXT,
    switch_id TEXT,
    reason TEXT,
    updated_at_unix_ms INTEGER NOT NULL,
    PRIMARY KEY (host_id, provider)
);
"#,
    },
    Migration {
        version: 2,
        name: "host_permissions_registry",
        sql: r#"
CREATE TABLE IF NOT EXISTS host_permissions (
    host_id TEXT NOT NULL,
    bundle_id TEXT NOT NULL,
    permission TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'unknown',
    dr_stable INTEGER NOT NULL DEFAULT 0 CHECK (dr_stable IN (0, 1)),
    dr_fingerprint TEXT,
    updated_at_unix_ms INTEGER NOT NULL,
    PRIMARY KEY (host_id, bundle_id, permission)
);

CREATE INDEX IF NOT EXISTS idx_host_permissions_host
    ON host_permissions(host_id);
"#,
    },
    Migration {
        version: AUTHD_DB_SCHEMA_VERSION,
        name: "profile_metadata_json",
        sql: r#"
ALTER TABLE auth_profiles ADD COLUMN metadata_json TEXT;
"#,
    },
];

/// Returns the canonical forward-only migration table for `authd.db`.
#[must_use]
pub const fn authd_db_migrations() -> &'static [Migration] {
    &AUTHD_DB_MIGRATIONS
}

/// Resolves the canonical default `~/.owo/products/authd/authd.db` path (honoring `$OWO_HOME`).
pub fn default_authd_db_path() -> Result<PathBuf, AuthError> {
    let root = match std::env::var_os("OWO_HOME") {
        Some(owo_home) if !owo_home.is_empty() => PathBuf::from(owo_home),
        _ => match std::env::var_os("HOME") {
            Some(home) if !home.is_empty() => PathBuf::from(home).join(".owo"),
            _ => {
                return Err(AuthError::InvalidParams(
                    "neither OWO_HOME nor non-empty HOME is set in environment".to_owned(),
                ));
            }
        },
    };
    Ok(root.join("products").join("authd").join(AUTHD_DB_FILENAME))
}

/// Returns `<db>.pre-v<target_version>.bak`.
#[must_use]
pub fn pre_migration_backup_path(db_path: &Path, target_version: u32) -> PathBuf {
    append_suffix(db_path, &format!(".pre-v{target_version}.bak"))
}

/// Returns `<db>.lkg`.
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

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn unique_tmp_path(base: &Path, tag: &str) -> PathBuf {
    let n = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    append_suffix(base, &format!(".{tag}.{}.{n}.tmp", std::process::id()))
}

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

struct UmaskGuard<'a> {
    _lock: std::sync::MutexGuard<'a, ()>,
    previous: libc::mode_t,
}

impl<'a> UmaskGuard<'a> {
    fn restrict_077() -> Result<Self, AuthError> {
        let lock = UMASK_LOCK.lock().map_err(|_| AuthError::LockPoisoned)?;
        // SAFETY: `libc::umask` is serialized by `UMASK_LOCK` and cannot fail.
        let previous = unsafe { libc::umask(0o077) };
        Ok(Self {
            _lock: lock,
            previous,
        })
    }
}

impl Drop for UmaskGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: restores the prior process umask while `UMASK_LOCK` is held.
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

fn ensure_not_symlink(path: &Path) -> Result<Option<fs::Metadata>, AuthError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(AuthError::SymlinkRefused(path.to_path_buf()));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(AuthError::io(format!("stat '{}'", path.display()), err)),
    }
}

fn ensure_hardened_parent_dir(db_path: &Path) -> Result<PathBuf, AuthError> {
    let parent = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            AuthError::InvalidParams(format!(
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
            .map_err(|err| AuthError::io(format!("mkdir 0700 '{}'", parent.display()), err))?;
    }

    let dir_fd = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(parent)
    {
        Ok(f) => f,
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(AuthError::SymlinkRefused(parent.to_path_buf()));
        }
        Err(err) => {
            return Err(AuthError::io(
                format!("open dir '{}'", parent.display()),
                err,
            ))
        }
    };

    let meta = dir_fd
        .metadata()
        .map_err(|err| AuthError::io(format!("fstat dir '{}'", parent.display()), err))?;
    if !meta.is_dir() {
        return Err(AuthError::InvalidParams(format!(
            "database parent '{}' is not a directory",
            parent.display()
        )));
    }
    let expected_uid = current_euid();
    if meta.uid() != expected_uid {
        return Err(AuthError::InsecurePermissions {
            path: parent.to_path_buf(),
            mode: meta.mode() & 0o777,
            uid: meta.uid(),
            expected_uid,
            reason: "parent directory is not owned by current user".to_owned(),
        });
    }
    if (meta.mode() & 0o077) != 0 {
        dir_fd
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|err| AuthError::io(format!("fchmod 0700 '{}'", parent.display()), err))?;
    }
    Ok(parent.to_path_buf())
}

fn open_regular_nofollow_0600(path: &Path) -> Result<Option<File>, AuthError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(AuthError::SymlinkRefused(path.to_path_buf()));
        }
        Err(err) => return Err(AuthError::io(format!("open '{}'", path.display()), err)),
    };

    let meta = file
        .metadata()
        .map_err(|err| AuthError::io(format!("fstat '{}'", path.display()), err))?;
    if !meta.is_file() {
        return Err(AuthError::InvalidParams(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    let expected_uid = current_euid();
    if meta.uid() != expected_uid {
        return Err(AuthError::InsecurePermissions {
            path: path.to_path_buf(),
            mode: meta.mode() & 0o777,
            uid: meta.uid(),
            expected_uid,
            reason: "file is not owned by current user".to_owned(),
        });
    }
    if (meta.mode() & 0o777) != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| AuthError::io(format!("fchmod 0600 '{}'", path.display()), err))?;
        let verified = file
            .metadata()
            .map_err(|err| AuthError::io(format!("verify fstat '{}'", path.display()), err))?;
        let mode = verified.mode() & 0o777;
        if mode != 0o600 {
            return Err(AuthError::InsecurePermissions {
                path: path.to_path_buf(),
                mode,
                uid: verified.uid(),
                expected_uid,
                reason: "file permissions must be 0600".to_owned(),
            });
        }
    }
    Ok(Some(file))
}

fn harden_regular_file_0600(path: &Path) -> Result<(), AuthError> {
    let _ = open_regular_nofollow_0600(path)?;
    Ok(())
}

fn harden_db_and_sidecars(db_path: &Path) -> Result<(), AuthError> {
    if db_path.as_os_str().is_empty() {
        return Err(AuthError::InvalidParams(
            "database path must not be empty".to_owned(),
        ));
    }
    harden_regular_file_0600(db_path)?;
    harden_regular_file_0600(&wal_path(db_path))?;
    harden_regular_file_0600(&shm_path(db_path))?;
    Ok(())
}

/// Reads `PRAGMA user_version` directly from SQLite file header bytes `[60..64]`.
pub fn read_sqlite_header_user_version(db_path: &Path) -> Result<u32, AuthError> {
    let mut file =
        open_regular_nofollow_0600(db_path)?.ok_or_else(|| AuthError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: "file does not exist".to_owned(),
        })?;

    let mut header = [0u8; SQLITE_HEADER_MIN_LEN];
    file.read_exact(&mut header)
        .map_err(|err| AuthError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: format!("failed to read 64-byte SQLite header: {err}"),
        })?;

    if &header[..SQLITE_MAGIC.len()] != SQLITE_MAGIC {
        return Err(AuthError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: "SQLite format 3 magic mismatch".to_owned(),
        });
    }

    Ok(u32::from_be_bytes([
        header[SQLITE_USER_VERSION_OFFSET],
        header[SQLITE_USER_VERSION_OFFSET + 1],
        header[SQLITE_USER_VERSION_OFFSET + 2],
        header[SQLITE_USER_VERSION_OFFSET + 3],
    ]))
}

fn read_pragma_user_version(conn: &Connection) -> Result<u32, AuthError> {
    let raw: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|err| AuthError::sqlite("query user_version", err))?;
    u32::try_from(raw).map_err(|_| AuthError::InvalidSqliteHeader {
        path: PathBuf::from("<connection>"),
        reason: format!("negative or out-of-range user_version {raw}"),
    })
}

fn verify_quick_check(conn: &Connection, db_path: &Path) -> Result<(), AuthError> {
    let mut stmt = conn
        .prepare("PRAGMA quick_check;")
        .map_err(|err| AuthError::sqlite("prepare quick_check", err))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|err| AuthError::sqlite("query quick_check", err))?;

    let mut saw_ok = false;
    let mut issues = Vec::new();
    for row in rows {
        let line = row.map_err(|err| AuthError::sqlite("read quick_check row", err))?;
        if line == "ok" {
            saw_ok = true;
        } else {
            issues.push(line);
        }
    }
    if !issues.is_empty() {
        return Err(AuthError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: issues.join("; "),
        });
    }
    if !saw_ok {
        return Err(AuthError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: "PRAGMA quick_check returned zero rows".to_owned(),
        });
    }
    Ok(())
}

fn wal_checkpoint_truncate(conn: &Connection) -> Result<bool, AuthError> {
    let (busy, _log, _checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(|err| AuthError::sqlite("wal_checkpoint(TRUNCATE)", err))?;
    Ok(busy == 0)
}

fn open_hardened_connection(db_path: &Path) -> Result<Connection, AuthError> {
    ensure_hardened_parent_dir(db_path)?;
    harden_db_and_sidecars(db_path)?;

    let conn = {
        let _umask = UmaskGuard::restrict_077()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(db_path, flags)
            .map_err(|err| AuthError::sqlite(format!("open '{}'", db_path.display()), err))?;
        conn.busy_timeout(std::time::Duration::from_millis(u64::from(
            DEFAULT_BUSY_TIMEOUT_MS,
        )))
        .map_err(|err| AuthError::sqlite("set busy_timeout", err))?;

        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .map_err(|err| AuthError::sqlite("query journal_mode", err))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            let updated: String = conn
                .query_row("PRAGMA journal_mode = WAL;", [], |r| r.get(0))
                .map_err(|err| AuthError::sqlite("set journal_mode=WAL", err))?;
            if !updated.eq_ignore_ascii_case("wal") {
                return Err(AuthError::IntegrityCheckFailed {
                    path: db_path.to_path_buf(),
                    details: format!("failed to enter WAL journal mode (got '{updated}')"),
                });
            }
        }
        conn.pragma_update(None, "fullfsync", "ON")
            .map_err(|err| AuthError::sqlite("set fullfsync=ON", err))?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(|err| AuthError::sqlite("set synchronous=FULL", err))?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|err| AuthError::sqlite("set foreign_keys=ON", err))?;
        conn
    };

    harden_db_and_sidecars(db_path)?;
    Ok(conn)
}

fn open_readonly_connection(db_path: &Path) -> Result<Connection, AuthError> {
    harden_db_and_sidecars(db_path)?;
    let conn = {
        let _umask = UmaskGuard::restrict_077()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(db_path, flags).map_err(|err| {
            AuthError::sqlite(format!("open read-only '{}'", db_path.display()), err)
        })?;
        conn.busy_timeout(std::time::Duration::from_millis(u64::from(
            DEFAULT_BUSY_TIMEOUT_MS,
        )))
        .map_err(|err| AuthError::sqlite("set read-only busy_timeout", err))?;
        conn.pragma_update(None, "query_only", "ON")
            .map_err(|err| AuthError::sqlite("set query_only=ON", err))?;
        conn
    };
    harden_regular_file_0600(&shm_path(db_path))?;
    Ok(conn)
}

fn fsync_file(path: &Path) -> Result<(), AuthError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| AuthError::io(format!("open for fsync '{}'", path.display()), err))?;
    file.sync_all()
        .map_err(|err| AuthError::io(format!("fsync '{}'", path.display()), err))
}

fn fsync_dir(dir: &Path) -> Result<(), AuthError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir)
    {
        Ok(f) => f,
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(AuthError::SymlinkRefused(dir.to_path_buf()));
        }
        Err(err) => {
            return Err(AuthError::io(
                format!("open dir for fsync '{}'", dir.display()),
                err,
            ));
        }
    };
    file.sync_all()
        .map_err(|err| AuthError::io(format!("fsync dir '{}'", dir.display()), err))
}

fn atomic_vacuum_into(
    conn: &Connection,
    dest_path: &Path,
    expected_version: u32,
) -> Result<(), AuthError> {
    let parent = ensure_hardened_parent_dir(dest_path)?;
    let _ = ensure_not_symlink(dest_path)?;

    let mut tmp = TempFileGuard::new(unique_tmp_path(dest_path, "vacuum"));
    let tmp_str = tmp.path().to_str().ok_or_else(|| {
        AuthError::InvalidParams(format!(
            "snapshot path '{}' is not valid UTF-8",
            tmp.path().display()
        ))
    })?;

    {
        let _umask = UmaskGuard::restrict_077()?;
        conn.execute("VACUUM INTO ?1", [tmp_str]).map_err(|err| {
            AuthError::sqlite(format!("VACUUM INTO '{}'", tmp.path().display()), err)
        })?;
    }

    harden_regular_file_0600(tmp.path())?;
    let snap_ver = read_sqlite_header_user_version(tmp.path())?;
    if snap_ver != expected_version {
        return Err(AuthError::InvalidSqliteHeader {
            path: tmp.path().to_path_buf(),
            reason: format!(
                "snapshot user_version {snap_ver} did not match expected {expected_version}"
            ),
        });
    }
    {
        let check_conn = open_readonly_connection(tmp.path())?;
        verify_quick_check(&check_conn, tmp.path())?;
    }

    fsync_file(tmp.path())?;
    fs::rename(tmp.path(), dest_path).map_err(|err| {
        AuthError::io(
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

fn update_db_versions_json(
    db_path: &Path,
    user_version: u32,
    pre_migration_backup: Option<&Path>,
) -> Result<(), AuthError> {
    let parent = ensure_hardened_parent_dir(db_path)?;
    let db_name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            AuthError::InvalidParams(format!(
                "database path '{}' has no valid UTF-8 filename",
                db_path.display()
            ))
        })?
        .to_owned();

    let versions_path = parent.join(DB_VERSIONS_FILENAME);
    let mut records: BTreeMap<String, DbVersionRecord> = if let Some(mut file) =
        open_regular_nofollow_0600(&versions_path)?
    {
        let mut content = String::new();
        file.read_to_string(&mut content)
            .map_err(|err| AuthError::io(format!("read '{}'", versions_path.display()), err))?;
        serde_json::from_str(&content)
            .map_err(|err| AuthError::json(format!("parse '{}'", versions_path.display()), err))?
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

    let encoded = serde_json::to_vec_pretty(&records)
        .map_err(|err| AuthError::json("serialize db-versions.json", err))?;

    let mut tmp = TempFileGuard::new(unique_tmp_path(&versions_path, "versions"));
    {
        let _umask = UmaskGuard::restrict_077()?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(tmp.path())
            .map_err(|err| AuthError::io(format!("create '{}'", tmp.path().display()), err))?;
        file.write_all(&encoded)
            .map_err(|err| AuthError::io("write db-versions.json", err))?;
        file.sync_all()
            .map_err(|err| AuthError::io("fsync db-versions.json", err))?;
    }
    fs::rename(tmp.path(), &versions_path).map_err(|err| {
        AuthError::io(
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

/// Applies forward-only migrations with pre-migration `VACUUM INTO .pre-v<N>.bak`,
/// header verification, `db-versions.json` update, and `.lkg` checkpointing.
pub fn apply_migrations(
    conn: &mut Connection,
    db_path: &Path,
    migrations: &[Migration],
) -> Result<MigrationOutcome, AuthError> {
    if migrations.is_empty() {
        return Err(AuthError::InvalidParams(
            "migration list must not be empty".to_owned(),
        ));
    }
    let mut prev_v = 0u32;
    for m in migrations {
        if m.version == 0 || m.version <= prev_v {
            return Err(AuthError::InvalidParams(format!(
                "migration '{}' version {} must be strictly ascending and > 0",
                m.name, m.version
            )));
        }
        prev_v = m.version;
    }
    let target_version = prev_v;
    let current_version = read_pragma_user_version(conn)?;

    if current_version > target_version {
        return Err(AuthError::SchemaDowngrade {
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
        if open_regular_nofollow_0600(&bak_path)?.is_none() {
            atomic_vacuum_into(conn, &bak_path, current_version)?;
        }
        Some(bak_path)
    } else {
        None
    };

    let mut applied_versions = Vec::new();
    for migration in migrations.iter().filter(|m| m.version > current_version) {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| {
                AuthError::sqlite(format!("begin migration v{}", migration.version), err)
            })?;
        tx.execute_batch(migration.sql).map_err(|err| {
            AuthError::sqlite(
                format!(
                    "execute migration v{} ({})",
                    migration.version, migration.name
                ),
                err,
            )
        })?;
        tx.pragma_update(None, "user_version", migration.version)
            .map_err(|err| {
                AuthError::sqlite(format!("set user_version={}", migration.version), err)
            })?;
        tx.commit().map_err(|err| {
            AuthError::sqlite(format!("commit migration v{}", migration.version), err)
        })?;
        applied_versions.push(migration.version);
    }

    if !wal_checkpoint_truncate(conn)? {
        return Err(AuthError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: "post-migration wal_checkpoint(TRUNCATE) was busy; header not synced"
                .to_owned(),
        });
    }
    harden_db_and_sidecars(db_path)?;

    let header_ver = read_sqlite_header_user_version(db_path)?;
    if header_ver != target_version {
        return Err(AuthError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: format!(
                "post-migration header user_version {header_ver} != expected {target_version}"
            ),
        });
    }

    update_db_versions_json(db_path, target_version, pre_migration_backup.as_deref())?;
    verify_quick_check(conn, db_path)?;
    let lkg = lkg_path(db_path);
    atomic_vacuum_into(conn, &lkg, target_version)?;

    Ok(MigrationOutcome {
        previous_version: current_version,
        current_version: target_version,
        applied_versions,
        pre_migration_backup,
        lkg_path: Some(lkg),
    })
}

/// Parameters for creating or updating a metadata-only profile row in `authd.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertProfileInput {
    pub host_id: String,
    pub provider: AuthProvider,
    pub profile: String,
    pub account_label: String,
    pub status: ProfileStatus,
    pub expires_at_unix_ms: Option<u64>,
    pub config_dir: Option<String>,
    pub keychain_ref: Option<String>,
    /// Optional non-secret metadata key/value map (`metadata_json`).
    /// `None` preserves existing metadata on update; `Some(map)` validates and replaces it
    /// (empty map clears `metadata_json` to `NULL`).
    pub metadata: Option<BTreeMap<String, String>>,
    pub set_active: bool,
}

/// Hardened metadata-only SQLite store for `owo-authd`.
pub struct AuthStore {
    path: PathBuf,
    conn: Connection,
    has_metadata_json: bool,
}

impl AuthStore {
    /// Opens or creates `authd.db` at `db_path` with full `0600` + `WAL` + `fullfsync=ON`
    /// hardening and applies all pending migrations.
    pub fn open(db_path: &Path) -> Result<(Self, MigrationOutcome), AuthError> {
        Self::open_with_migrations(db_path, authd_db_migrations())
    }

    /// Opens `authd.db` with an explicit migration slice (used to verify forward upgrades and
    /// `.pre-v<N>.bak` snapshots in tests).
    pub fn open_with_migrations(
        db_path: &Path,
        migrations: &[Migration],
    ) -> Result<(Self, MigrationOutcome), AuthError> {
        let mut conn = open_hardened_connection(db_path)?;
        let outcome = apply_migrations(&mut conn, db_path, migrations)?;
        let has_metadata_json = table_has_column(&conn, "auth_profiles", "metadata_json")?;
        Ok((
            Self {
                path: db_path.to_path_buf(),
                conn,
                has_metadata_json,
            },
            outcome,
        ))
    }

    /// Returns `(journal_mode, fullfsync, synchronous)` pragmas for verification tests.
    pub fn durability_pragmas(&self) -> Result<(String, i64, i64), AuthError> {
        let journal_mode: String = self
            .conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .map_err(|err| AuthError::sqlite("query journal_mode", err))?;
        let fullfsync: i64 = self
            .conn
            .pragma_query_value(None, "fullfsync", |r| r.get(0))
            .map_err(|err| AuthError::sqlite("query fullfsync", err))?;
        let synchronous: i64 = self
            .conn
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .map_err(|err| AuthError::sqlite("query synchronous", err))?;
        Ok((journal_mode, fullfsync, synchronous))
    }

    /// Runs `PRAGMA wal_checkpoint(TRUNCATE)` so callers/tests can verify flushed DB bytes.
    pub fn checkpoint_truncate(&self) -> Result<bool, AuthError> {
        let ok = wal_checkpoint_truncate(&self.conn)?;
        harden_db_and_sidecars(&self.path)?;
        Ok(ok)
    }

    /// Validates metadata fields on an [`UpsertProfileInput`] without mutating SQLite.
    pub(crate) fn validate_profile_input(input: &UpsertProfileInput) -> Result<String, AuthError> {
        let host_id = validate_concrete_host_id(Some(&input.host_id))?;
        validate_slug("profile", &input.profile)?;
        validate_metadata_text("account_label", &input.account_label, 128)?;
        if let Some(ref dir) = input.config_dir {
            validate_metadata_text("config_dir", dir, 256)?;
            if dir.contains('`') {
                return Err(AuthError::InvalidParams(
                    "config_dir must not contain backticks".to_owned(),
                ));
            }
        }
        if let Some(ref kc_ref) = input.keychain_ref {
            validate_keychain_uri("keychain_ref", kc_ref)?;
        }
        if let Some(ref metadata) = input.metadata {
            validate_metadata_map("metadata_json", metadata)?;
        }
        Ok(host_id)
    }

    /// Inserts or updates a metadata-only profile row (rejecting any raw credential text).
    ///
    /// If `set_active == true` and a *different* active profile already exists for
    /// `(host_id, provider)`, fails closed with [`AuthError::Conflict`] so callers cannot
    /// bypass `auth.switch` / `auth.switch_confirm` / tunnel `reconnecting`.
    pub fn upsert_profile(
        &mut self,
        input: &UpsertProfileInput,
    ) -> Result<ProfileRecord, AuthError> {
        let host_id = Self::validate_profile_input(input)?;
        if !self.has_metadata_json && input.metadata.as_ref().is_some_and(|m| !m.is_empty()) {
            return Err(AuthError::InvalidParams(
                "profile metadata_json requires authd.db schema v3".to_owned(),
            ));
        }

        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| AuthError::sqlite("begin upsert_profile", err))?;

        if input.set_active {
            let existing_active: Option<String> = tx
                .query_row(
                    "SELECT profile FROM auth_profiles WHERE host_id = ?1 AND provider = ?2 AND is_active = 1",
                    params![host_id, input.provider.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|err| AuthError::sqlite("check existing active profile", err))?;
            if let Some(active_name) = existing_active {
                if active_name != input.profile {
                    return Err(AuthError::Conflict(format!(
                        "provider '{}' on host '{host_id}' already has active profile '{active_name}'; use auth.switch to rotate active profiles",
                        input.provider.as_str()
                    )));
                }
            }
        }

        let active_flag: i64 = i64::from(input.set_active);
        let expires_i64 = input
            .expires_at_unix_ms
            .map(i64::try_from)
            .transpose()
            .map_err(|_| AuthError::InvalidParams("expires_at_unix_ms out of range".to_owned()))?;
        let now_i64 = i64::try_from(now)
            .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;

        if self.has_metadata_json {
            let replace_metadata: i64 = i64::from(input.metadata.is_some());
            let metadata_json: Option<String> = match input.metadata.as_ref() {
                Some(map) if !map.is_empty() => Some(
                    serde_json::to_string(map)
                        .map_err(|err| AuthError::json("serialize metadata_json", err))?,
                ),
                _ => None,
            };
            tx.execute(
                r#"
                INSERT INTO auth_profiles (
                    host_id, provider, profile, account_label, status,
                    expires_at_unix_ms, config_dir, keychain_ref, is_active, updated_at_unix_ms,
                    metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                ON CONFLICT(host_id, provider, profile) DO UPDATE SET
                    account_label = excluded.account_label,
                    status = excluded.status,
                    expires_at_unix_ms = excluded.expires_at_unix_ms,
                    config_dir = excluded.config_dir,
                    keychain_ref = COALESCE(excluded.keychain_ref, auth_profiles.keychain_ref),
                    is_active = CASE WHEN excluded.is_active = 1 THEN 1 ELSE auth_profiles.is_active END,
                    updated_at_unix_ms = excluded.updated_at_unix_ms,
                    metadata_json = CASE WHEN ?12 = 1 THEN excluded.metadata_json ELSE auth_profiles.metadata_json END
                "#,
                params![
                    host_id,
                    input.provider.as_str(),
                    input.profile,
                    input.account_label,
                    input.status.as_str(),
                    expires_i64,
                    input.config_dir,
                    input.keychain_ref,
                    active_flag,
                    now_i64,
                    metadata_json,
                    replace_metadata,
                ],
            )
            .map_err(|err| AuthError::sqlite("upsert auth_profiles", err))?;
        } else {
            tx.execute(
                r#"
                INSERT INTO auth_profiles (
                    host_id, provider, profile, account_label, status,
                    expires_at_unix_ms, config_dir, keychain_ref, is_active, updated_at_unix_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                ON CONFLICT(host_id, provider, profile) DO UPDATE SET
                    account_label = excluded.account_label,
                    status = excluded.status,
                    expires_at_unix_ms = excluded.expires_at_unix_ms,
                    config_dir = excluded.config_dir,
                    keychain_ref = COALESCE(excluded.keychain_ref, auth_profiles.keychain_ref),
                    is_active = CASE WHEN excluded.is_active = 1 THEN 1 ELSE auth_profiles.is_active END,
                    updated_at_unix_ms = excluded.updated_at_unix_ms
                "#,
                params![
                    host_id,
                    input.provider.as_str(),
                    input.profile,
                    input.account_label,
                    input.status.as_str(),
                    expires_i64,
                    input.config_dir,
                    input.keychain_ref,
                    active_flag,
                    now_i64,
                ],
            )
            .map_err(|err| AuthError::sqlite("upsert auth_profiles", err))?;
        }

        let record = query_profile_conn(
            &tx,
            &host_id,
            input.provider,
            &input.profile,
            self.has_metadata_json,
        )?
        .ok_or_else(|| AuthError::NotFound("upserted profile vanished".to_owned()))?;
        tx.commit()
            .map_err(|err| AuthError::sqlite("commit upsert_profile", err))?;
        Ok(record)
    }

    /// Updates ONLY the Keychain URI reference stored on an existing metadata profile row.
    pub fn set_profile_keychain_ref(
        &mut self,
        host_id: &str,
        provider: AuthProvider,
        profile: &str,
        keychain_ref: Option<&str>,
    ) -> Result<ProfileRecord, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("profile", profile)?;
        if let Some(uri) = keychain_ref {
            validate_keychain_uri("keychain_ref", uri)?;
        }
        let now_i64 = i64::try_from(now_unix_ms())
            .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;
        let updated = self
            .conn
            .execute(
                "UPDATE auth_profiles SET keychain_ref = ?1, updated_at_unix_ms = ?2 WHERE host_id = ?3 AND provider = ?4 AND profile = ?5",
                params![keychain_ref, now_i64, host, provider.as_str(), profile],
            )
            .map_err(|err| AuthError::sqlite("update keychain_ref", err))?;
        if updated == 0 {
            return Err(AuthError::NotFound(format!(
                "profile '{profile}' not found for provider '{}' on host '{host}'",
                provider.as_str()
            )));
        }
        self.get_profile(&host, provider, profile)?
            .ok_or_else(|| AuthError::NotFound("profile vanished after update".to_owned()))
    }

    /// Atomically clears `keychain_ref`, resets `expires_at_unix_ms`, sets `status = needs_login`,
    /// and deactivates (`is_active = 0`) an existing profile on logout.
    pub fn logout_profile(
        &mut self,
        host_id: &str,
        provider: AuthProvider,
        profile: &str,
    ) -> Result<ProfileRecord, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("profile", profile)?;
        let now_i64 = i64::try_from(now_unix_ms())
            .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;
        let updated = self
            .conn
            .execute(
                r#"
                UPDATE auth_profiles
                SET keychain_ref = NULL,
                    expires_at_unix_ms = NULL,
                    status = ?1,
                    is_active = 0,
                    updated_at_unix_ms = ?2
                WHERE host_id = ?3 AND provider = ?4 AND profile = ?5
                "#,
                params![
                    ProfileStatus::NeedsLogin.as_str(),
                    now_i64,
                    host,
                    provider.as_str(),
                    profile
                ],
            )
            .map_err(|err| AuthError::sqlite("logout auth_profiles", err))?;
        if updated == 0 {
            return Err(AuthError::NotFound(format!(
                "profile '{profile}' not found for provider '{}' on host '{host}'",
                provider.as_str()
            )));
        }
        self.get_profile(&host, provider, profile)?
            .ok_or_else(|| AuthError::NotFound("profile vanished after logout".to_owned()))
    }

    /// Updates health probe metadata (`status`, `expires_at_unix_ms`) for an existing profile.
    pub fn update_profile_probe(
        &mut self,
        host_id: &str,
        provider: AuthProvider,
        profile: &str,
        status: ProfileStatus,
        expires_at_unix_ms: Option<u64>,
    ) -> Result<ProfileRecord, AuthError> {
        self.update_profile_probe_with_active(
            host_id,
            provider,
            profile,
            status,
            expires_at_unix_ms,
            None,
        )
    }

    /// Updates health probe metadata (`status`, `expires_at_unix_ms`) and optionally syncs
    /// `is_active` for an existing profile inside one `IMMEDIATE` transaction.
    pub fn update_profile_probe_with_active(
        &mut self,
        host_id: &str,
        provider: AuthProvider,
        profile: &str,
        status: ProfileStatus,
        expires_at_unix_ms: Option<u64>,
        cli_active: Option<bool>,
    ) -> Result<ProfileRecord, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("profile", profile)?;
        let expires_i64 = expires_at_unix_ms
            .map(i64::try_from)
            .transpose()
            .map_err(|_| AuthError::InvalidParams("expires_at_unix_ms out of range".to_owned()))?;
        let now_i64 = i64::try_from(now_unix_ms())
            .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| AuthError::sqlite("begin update_profile_probe", err))?;
        let updated = tx
            .execute(
                "UPDATE auth_profiles SET status = ?1, expires_at_unix_ms = ?2, updated_at_unix_ms = ?3 WHERE host_id = ?4 AND provider = ?5 AND profile = ?6",
                params![
                    status.as_str(),
                    expires_i64,
                    now_i64,
                    host,
                    provider.as_str(),
                    profile
                ],
            )
            .map_err(|err| AuthError::sqlite("update profile probe", err))?;
        if updated == 0 {
            return Err(AuthError::NotFound(format!(
                "profile '{profile}' not found for provider '{}' on host '{host}'",
                provider.as_str()
            )));
        }
        apply_cli_active_tx(&tx, &host, provider, profile, cli_active)?;
        let record = query_profile_conn(&tx, &host, provider, profile, self.has_metadata_json)?
            .ok_or_else(|| AuthError::NotFound("profile vanished after probe".to_owned()))?;
        tx.commit()
            .map_err(|err| AuthError::sqlite("commit update_profile_probe", err))?;
        Ok(record)
    }

    /// Records a logged-in Tier 1 CLI account (`gh`, `aws`, `tailscale`) seen by the probe, in one
    /// `IMMEDIATE` transaction:
    /// - inserts a metadata-only row (`account_label = profile`, no keychain ref) or updates
    ///   status/expiry on an existing one;
    /// - deletes this provider's `default` placeholder when it has no keychain ref, no expiry and
    ///   was never logged in (`needs_login`/`unknown`);
    /// - syncs `is_active` to match `cli_active` when the CLI reports it (`Some(true|false)`),
    ///   leaving `is_active` untouched when `None`.
    pub fn record_discovered_profile(
        &mut self,
        host_id: &str,
        provider: AuthProvider,
        profile: &str,
        status: ProfileStatus,
        expires_at_unix_ms: Option<u64>,
        cli_active: Option<bool>,
    ) -> Result<ProfileRecord, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("profile", profile)?;
        validate_metadata_text("account_label", profile, 128)?;
        let expires_i64 = expires_at_unix_ms
            .map(i64::try_from)
            .transpose()
            .map_err(|_| AuthError::InvalidParams("expires_at_unix_ms out of range".to_owned()))?;
        let now_i64 = i64::try_from(now_unix_ms())
            .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| AuthError::sqlite("begin record_discovered_profile", err))?;
        tx.execute(
            r#"
            DELETE FROM auth_profiles
            WHERE host_id = ?1 AND provider = ?2 AND profile = 'default' AND ?3 != 'default'
              AND keychain_ref IS NULL AND expires_at_unix_ms IS NULL
              AND status IN ('needs_login', 'unknown')
            "#,
            params![host, provider.as_str(), profile],
        )
        .map_err(|err| AuthError::sqlite("delete placeholder profile", err))?;
        tx.execute(
            r#"
            INSERT INTO auth_profiles (
                host_id, provider, profile, account_label, status,
                expires_at_unix_ms, config_dir, keychain_ref, is_active, updated_at_unix_ms
            ) VALUES (?1, ?2, ?3, ?3, ?4, ?5, NULL, NULL, 0, ?6)
            ON CONFLICT(host_id, provider, profile) DO UPDATE SET
                status = excluded.status,
                expires_at_unix_ms = excluded.expires_at_unix_ms,
                updated_at_unix_ms = excluded.updated_at_unix_ms
            "#,
            params![
                host,
                provider.as_str(),
                profile,
                status.as_str(),
                expires_i64,
                now_i64
            ],
        )
        .map_err(|err| AuthError::sqlite("upsert discovered profile", err))?;
        apply_cli_active_tx(&tx, &host, provider, profile, cli_active)?;
        let record = query_profile_conn(&tx, &host, provider, profile, self.has_metadata_json)?
            .ok_or_else(|| AuthError::NotFound("discovered profile vanished".to_owned()))?;
        tx.commit()
            .map_err(|err| AuthError::sqlite("commit record_discovered_profile", err))?;
        Ok(record)
    }

    /// Looks up a single metadata profile row.
    pub fn get_profile(
        &self,
        host_id: &str,
        provider: AuthProvider,
        profile: &str,
    ) -> Result<Option<ProfileRecord>, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("profile", profile)?;
        query_profile_conn(&self.conn, &host, provider, profile, self.has_metadata_json)
    }

    /// Returns the currently active profile for `(host_id, provider)`, if any.
    pub fn get_active_profile(
        &self,
        host_id: &str,
        provider: AuthProvider,
    ) -> Result<Option<ProfileRecord>, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        let sql = if self.has_metadata_json {
            r#"
            SELECT host_id, provider, profile, account_label, status,
                   expires_at_unix_ms, config_dir, keychain_ref, is_active, updated_at_unix_ms,
                   metadata_json
            FROM auth_profiles
            WHERE host_id = ?1 AND provider = ?2 AND is_active = 1
            "#
        } else {
            r#"
            SELECT host_id, provider, profile, account_label, status,
                   expires_at_unix_ms, config_dir, keychain_ref, is_active, updated_at_unix_ms,
                   NULL AS metadata_json
            FROM auth_profiles
            WHERE host_id = ?1 AND provider = ?2 AND is_active = 1
            "#
        };
        self.conn
            .query_row(sql, params![host, provider.as_str()], row_to_profile)
            .optional()
            .map_err(|err| AuthError::sqlite("query active profile", err))?
            .transpose()
    }

    /// Lists all metadata profiles matching `host_id` (`"all"` returns across every host).
    pub fn list_profiles(&self, host_id: &str) -> Result<Vec<ProfileRecord>, AuthError> {
        let host = validate_query_host_id(Some(host_id))?;
        let sql = if self.has_metadata_json {
            r#"
            SELECT host_id, provider, profile, account_label, status,
                   expires_at_unix_ms, config_dir, keychain_ref, is_active, updated_at_unix_ms,
                   metadata_json
            FROM auth_profiles
            WHERE (?1 = 'all' OR host_id = ?1)
            ORDER BY host_id ASC, provider ASC, profile ASC
            "#
        } else {
            r#"
            SELECT host_id, provider, profile, account_label, status,
                   expires_at_unix_ms, config_dir, keychain_ref, is_active, updated_at_unix_ms,
                   NULL AS metadata_json
            FROM auth_profiles
            WHERE (?1 = 'all' OR host_id = ?1)
            ORDER BY host_id ASC, provider ASC, profile ASC
            "#
        };
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|err| AuthError::sqlite("prepare list_profiles", err))?;
        let rows = stmt
            .query_map([host], row_to_profile)
            .map_err(|err| AuthError::sqlite("query list_profiles", err))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| AuthError::sqlite("read profile row", err))??);
        }
        Ok(out)
    }

    /// Atomically activates `target_profile` for `(host_id, provider)` and optionally records
    /// a `TunnelRecord` in the same `IMMEDIATE` transaction.
    pub fn activate_profile_with_tunnel(
        &mut self,
        host_id: &str,
        provider: AuthProvider,
        target_profile: &str,
        status_override: Option<ProfileStatus>,
        tunnel: Option<&TunnelRecord>,
    ) -> Result<Option<String>, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("profile", target_profile)?;
        if let Some(t) = tunnel {
            validate_tunnel_record(t)?;
        }
        let now_i64 = i64::try_from(now_unix_ms())
            .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| AuthError::sqlite("begin activate_profile_with_tunnel", err))?;

        let prev = activate_profile_tx(
            &tx,
            &host,
            provider,
            target_profile,
            status_override,
            now_i64,
        )?;
        if let Some(t) = tunnel {
            upsert_tunnel_tx(&tx, t)?;
        }

        tx.commit()
            .map_err(|err| AuthError::sqlite("commit activate_profile_with_tunnel", err))?;
        Ok(prev)
    }

    /// Atomically activates `target_profile` and inserts an `AutoConfirmed` handoff record
    /// inside a single `IMMEDIATE` transaction.
    pub fn activate_profile_with_handoff(
        &mut self,
        handoff: &mut HandoffRecord,
    ) -> Result<Option<String>, AuthError> {
        let host = validate_concrete_host_id(Some(&handoff.host_id))?;
        validate_slug("handoff_id", &handoff.handoff_id)?;
        validate_slug("to_profile", &handoff.to_profile)?;
        reject_raw_credentials("handoff_markdown", &handoff.handoff_markdown)?;

        let now_i64 = i64::try_from(handoff.created_at_unix_ms)
            .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| AuthError::sqlite("begin activate_profile_with_handoff", err))?;

        let prev = activate_profile_tx(
            &tx,
            &host,
            handoff.provider,
            &handoff.to_profile,
            None,
            now_i64,
        )?;
        handoff.from_profile.clone_from(&prev);
        insert_handoff_tx(&tx, handoff)?;

        tx.commit()
            .map_err(|err| AuthError::sqlite("commit activate_profile_with_handoff", err))?;
        Ok(prev)
    }

    /// Registers or updates an active session metadata row scoped by `(host_id, session_id)`.
    pub fn upsert_session(&mut self, record: &SessionRecord) -> Result<(), AuthError> {
        let host = validate_concrete_host_id(Some(&record.host_id))?;
        validate_slug("session_id", &record.session_id)?;
        validate_slug("profile", &record.profile)?;
        validate_metadata_text("state", &record.state, 32)?;
        if let Some(ref resume_ref) = record.resume_session_ref {
            validate_slug("resume_session_ref", resume_ref)?;
        }
        let now_i64 = i64::try_from(record.updated_at_unix_ms)
            .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;
        self.conn
            .execute(
                r#"
                INSERT INTO auth_sessions (
                    host_id, session_id, provider, profile, resume_session_ref, state, updated_at_unix_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                ON CONFLICT(host_id, session_id) DO UPDATE SET
                    provider = excluded.provider,
                    profile = excluded.profile,
                    resume_session_ref = excluded.resume_session_ref,
                    state = excluded.state,
                    updated_at_unix_ms = excluded.updated_at_unix_ms
                "#,
                params![
                    host,
                    record.session_id,
                    record.provider.as_str(),
                    record.profile,
                    record.resume_session_ref,
                    record.state,
                    now_i64,
                ],
            )
            .map_err(|err| AuthError::sqlite("upsert auth_sessions", err))?;
        Ok(())
    }

    /// Removes a tracked session row on `(host_id, session_id)`.
    pub fn remove_session(&mut self, host_id: &str, session_id: &str) -> Result<bool, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("session_id", session_id)?;
        let rows = self
            .conn
            .execute(
                "DELETE FROM auth_sessions WHERE host_id = ?1 AND session_id = ?2",
                params![host, session_id],
            )
            .map_err(|err| AuthError::sqlite("delete auth_sessions", err))?;
        Ok(rows > 0)
    }

    /// Lists tracked sessions for `(host_id, provider)`.
    pub fn list_sessions_for_provider(
        &self,
        host_id: &str,
        provider: AuthProvider,
    ) -> Result<Vec<SessionRecord>, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT host_id, session_id, provider, profile, resume_session_ref, state, updated_at_unix_ms
                FROM auth_sessions
                WHERE host_id = ?1 AND provider = ?2
                ORDER BY session_id ASC
                "#,
            )
            .map_err(|err| AuthError::sqlite("prepare list_sessions", err))?;
        let rows = stmt
            .query_map(params![host, provider.as_str()], row_to_session)
            .map_err(|err| AuthError::sqlite("query list_sessions", err))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| AuthError::sqlite("read session row", err))??);
        }
        Ok(out)
    }

    /// Persists a Tier 2/3 Agent Handoff record (validating zero raw credentials in Markdown).
    pub fn insert_handoff(&mut self, handoff: &HandoffRecord) -> Result<(), AuthError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| AuthError::sqlite("begin insert_handoff", err))?;
        insert_handoff_tx(&tx, handoff)?;
        tx.commit()
            .map_err(|err| AuthError::sqlite("commit insert_handoff", err))
    }

    /// Retrieves a handoff record by ID.
    pub fn get_handoff(&self, handoff_id: &str) -> Result<Option<HandoffRecord>, AuthError> {
        validate_slug("handoff_id", handoff_id)?;
        self.conn
            .query_row(
                r#"
                SELECT handoff_id, host_id, provider, from_profile, to_profile,
                       tier, status, handoff_markdown, created_at_unix_ms, resolved_at_unix_ms
                FROM auth_handoffs
                WHERE handoff_id = ?1
                "#,
                [handoff_id],
                row_to_handoff,
            )
            .optional()
            .map_err(|err| AuthError::sqlite("query auth_handoffs", err))?
            .transpose()
    }

    /// Lists pending handoffs for `host_id` (`"all"` returns across every host).
    pub fn list_pending_handoffs(&self, host_id: &str) -> Result<Vec<HandoffRecord>, AuthError> {
        let host = validate_query_host_id(Some(host_id))?;
        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT handoff_id, host_id, provider, from_profile, to_profile,
                       tier, status, handoff_markdown, created_at_unix_ms, resolved_at_unix_ms
                FROM auth_handoffs
                WHERE status = 'pending_confirm' AND (?1 = 'all' OR host_id = ?1)
                ORDER BY created_at_unix_ms ASC
                "#,
            )
            .map_err(|err| AuthError::sqlite("prepare list_pending_handoffs", err))?;
        let rows = stmt
            .query_map([host], row_to_handoff)
            .map_err(|err| AuthError::sqlite("query list_pending_handoffs", err))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| AuthError::sqlite("read handoff row", err))??);
        }
        Ok(out)
    }

    /// Atomically confirms or cancels a pending handoff (activating the target profile when
    /// approved) inside a single `IMMEDIATE` transaction.
    pub fn resolve_handoff(
        &mut self,
        host_id: &str,
        handoff_id: &str,
        approve: bool,
    ) -> Result<(HandoffRecord, Option<String>), AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("handoff_id", handoff_id)?;
        let now = now_unix_ms();
        let now_i64 = i64::try_from(now)
            .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| AuthError::sqlite("begin resolve_handoff", err))?;

        let mut handoff = tx
            .query_row(
                r#"
                SELECT handoff_id, host_id, provider, from_profile, to_profile,
                       tier, status, handoff_markdown, created_at_unix_ms, resolved_at_unix_ms
                FROM auth_handoffs
                WHERE handoff_id = ?1
                "#,
                [handoff_id],
                row_to_handoff,
            )
            .optional()
            .map_err(|err| AuthError::sqlite("load handoff for resolve", err))?
            .transpose()?
            .ok_or_else(|| AuthError::NotFound(format!("handoff '{handoff_id}' not found")))?;

        if handoff.host_id != host {
            return Err(AuthError::Conflict(format!(
                "handoff '{handoff_id}' is scoped to host '{}', not '{host}'",
                handoff.host_id
            )));
        }
        if handoff.status != HandoffStatus::PendingConfirm {
            return Err(AuthError::Conflict(format!(
                "handoff '{handoff_id}' is already resolved with status '{}'",
                handoff.status.as_str()
            )));
        }

        let new_status = if approve {
            HandoffStatus::Confirmed
        } else {
            HandoffStatus::Cancelled
        };

        let previous_profile = if approve {
            activate_profile_tx(
                &tx,
                &host,
                handoff.provider,
                &handoff.to_profile,
                None,
                now_i64,
            )?
        } else {
            None
        };

        tx.execute(
            "UPDATE auth_handoffs SET status = ?1, resolved_at_unix_ms = ?2 WHERE handoff_id = ?3",
            params![new_status.as_str(), now_i64, handoff_id],
        )
        .map_err(|err| AuthError::sqlite("update auth_handoffs status", err))?;

        tx.commit()
            .map_err(|err| AuthError::sqlite("commit resolve_handoff", err))?;

        handoff.status = new_status;
        handoff.resolved_at_unix_ms = Some(now);
        Ok((handoff, previous_profile))
    }

    /// Atomically transitions a `reconnecting` tunnel to `next_state` (`Connected` or
    /// `Disconnected`) and updates ONLY the matching `target_profile` status inside one
    /// `IMMEDIATE` transaction.
    pub fn resolve_reconnect(
        &mut self,
        host_id: &str,
        provider: AuthProvider,
        expected_switch_id: Option<&str>,
        next_state: TunnelState,
        next_profile_status: ProfileStatus,
        reason: Option<&str>,
    ) -> Result<TunnelRecord, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        if let Some(sw) = expected_switch_id {
            validate_slug("switch_id", sw)?;
        }
        if let Some(r) = reason {
            validate_metadata_text("reason", r, 256)?;
        }

        let now = now_unix_ms();
        let now_i64 = i64::try_from(now)
            .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| AuthError::sqlite("begin resolve_reconnect", err))?;

        let current = tx
            .query_row(
                r#"
                SELECT host_id, provider, state, target_profile, switch_id, reason, updated_at_unix_ms
                FROM auth_tunnel_states
                WHERE host_id = ?1 AND provider = ?2
                "#,
                params![host, provider.as_str()],
                row_to_tunnel,
            )
            .optional()
            .map_err(|err| AuthError::sqlite("query tunnel in resolve_reconnect", err))?
            .transpose()?
            .ok_or_else(|| {
                AuthError::NotFound(format!(
                    "no tunnel state recorded for provider '{}' on host '{host}'",
                    provider.as_str()
                ))
            })?;

        if current.state != TunnelState::Reconnecting {
            return Err(AuthError::Conflict(format!(
                "tunnel for '{}' on '{host}' is '{}', not 'reconnecting'",
                provider.as_str(),
                current.state.as_str()
            )));
        }
        if let Some(expected_sw) = expected_switch_id {
            if current.switch_id.as_deref() != Some(expected_sw) {
                return Err(AuthError::Conflict(format!(
                    "switch_id mismatch for '{}' on '{host}'",
                    provider.as_str()
                )));
            }
        }

        let updated = TunnelRecord {
            host_id: host.clone(),
            provider,
            state: next_state,
            target_profile: current.target_profile.clone(),
            switch_id: current.switch_id,
            reason: reason.map(str::to_owned),
            updated_at_unix_ms: now,
        };
        upsert_tunnel_tx(&tx, &updated)?;

        // Update status ONLY for the target profile that triggered this reconnect.
        if let Some(ref target_profile) = updated.target_profile {
            tx.execute(
                "UPDATE auth_profiles SET status = ?1, updated_at_unix_ms = ?2 WHERE host_id = ?3 AND provider = ?4 AND profile = ?5",
                params![
                    next_profile_status.as_str(),
                    now_i64,
                    host,
                    provider.as_str(),
                    target_profile
                ],
            )
            .map_err(|err| AuthError::sqlite("update target profile status on reconnect", err))?;
        }

        tx.commit()
            .map_err(|err| AuthError::sqlite("commit resolve_reconnect", err))?;
        Ok(updated)
    }

    /// Retrieves tunnel state for `(host_id, provider)`.
    pub fn get_tunnel_state(
        &self,
        host_id: &str,
        provider: AuthProvider,
    ) -> Result<Option<TunnelRecord>, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        self.conn
            .query_row(
                r#"
                SELECT host_id, provider, state, target_profile, switch_id, reason, updated_at_unix_ms
                FROM auth_tunnel_states
                WHERE host_id = ?1 AND provider = ?2
                "#,
                params![host, provider.as_str()],
                row_to_tunnel,
            )
            .optional()
            .map_err(|err| AuthError::sqlite("query auth_tunnel_states", err))?
            .transpose()
    }

    /// Lists tunnel states for `host_id` (`"all"` returns across every host).
    pub fn list_tunnel_states(&self, host_id: &str) -> Result<Vec<TunnelRecord>, AuthError> {
        let host = validate_query_host_id(Some(host_id))?;
        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT host_id, provider, state, target_profile, switch_id, reason, updated_at_unix_ms
                FROM auth_tunnel_states
                WHERE (?1 = 'all' OR host_id = ?1)
                ORDER BY host_id ASC, provider ASC
                "#,
            )
            .map_err(|err| AuthError::sqlite("prepare list_tunnel_states", err))?;
        let rows = stmt
            .query_map([host], row_to_tunnel)
            .map_err(|err| AuthError::sqlite("query list_tunnel_states", err))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| AuthError::sqlite("read tunnel row", err))??);
        }
        Ok(out)
    }

    /// Returns sorted distinct concrete `host_id`s currently present in metadata tables.
    pub fn known_hosts(&self) -> Result<Vec<String>, AuthError> {
        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT DISTINCT host_id FROM auth_profiles
                UNION
                SELECT DISTINCT host_id FROM auth_tunnel_states
                UNION
                SELECT DISTINCT host_id FROM auth_handoffs
                ORDER BY host_id ASC
                "#,
            )
            .map_err(|err| AuthError::sqlite("prepare known_hosts", err))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|err| AuthError::sqlite("query known_hosts", err))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| AuthError::sqlite("read known_host row", err))?);
        }
        Ok(out)
    }

    /// Atomically upserts one or more TCC permission self-reports for `(host_id, bundle_id)`,
    /// preserving any previously audited `(dr_stable, dr_fingerprint)` for that bundle.
    pub fn upsert_host_permissions_batch(
        &mut self,
        host_id: &str,
        bundle_id: &str,
        entries: &[PermReportEntry],
    ) -> Result<Vec<HostPermissionRecord>, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_bundle_id(bundle_id)?;
        if entries.is_empty() {
            return Err(AuthError::InvalidParams(
                "permission report batch must not be empty".to_owned(),
            ));
        }
        for entry in entries {
            let _ = validate_permission_id(&entry.permission, false)?;
        }

        let now = now_unix_ms();
        let now_i64 = i64::try_from(now).unwrap_or(i64::MAX);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| AuthError::sqlite("begin upsert_host_permissions_batch", err))?;

        let existing_dr: Option<(i64, Option<String>)> = tx
            .query_row(
                r#"
                SELECT dr_stable, dr_fingerprint
                FROM host_permissions
                WHERE host_id = ?1 AND bundle_id = ?2
                ORDER BY CASE WHEN permission = ?3 THEN 0 ELSE 1 END, updated_at_unix_ms DESC
                LIMIT 1
                "#,
                params![host, bundle_id, CODE_SIGNING_PERMISSION_ID],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|err| AuthError::sqlite("lookup existing bundle DR state", err))?;

        let (dr_stable_i64, dr_fingerprint) = existing_dr.unwrap_or((0, None));
        let mut updated = Vec::with_capacity(entries.len());

        for entry in entries {
            let rec = tx
                .query_row(
                    r#"
                    INSERT INTO host_permissions (
                        host_id, bundle_id, permission, status, dr_stable, dr_fingerprint, updated_at_unix_ms
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                    ON CONFLICT(host_id, bundle_id, permission) DO UPDATE SET
                        status = excluded.status,
                        updated_at_unix_ms = excluded.updated_at_unix_ms
                    RETURNING host_id, bundle_id, permission, status, dr_stable, dr_fingerprint, updated_at_unix_ms
                    "#,
                    params![
                        host,
                        bundle_id,
                        entry.permission,
                        entry.status.as_str(),
                        dr_stable_i64,
                        dr_fingerprint,
                        now_i64,
                    ],
                    row_to_host_permission,
                )
                .map_err(|err| AuthError::sqlite("upsert host_permissions", err))??;
            updated.push(rec);
        }

        tx.commit()
            .map_err(|err| AuthError::sqlite("commit upsert_host_permissions_batch", err))?;
        Ok(updated)
    }

    /// Persists a single bundle DR stability audit result into `host_permissions`.
    pub fn apply_bundle_dr_audit(
        &mut self,
        host_id: &str,
        bundle_id: &str,
        dr_stable: bool,
        dr_fingerprint: &str,
    ) -> Result<Vec<HostPermissionRecord>, AuthError> {
        self.apply_bundle_dr_audits_batch(host_id, &[(bundle_id, dr_stable, dr_fingerprint)])
    }

    /// Atomically persists one or more bundle DR audit verdicts in a single SQLite transaction,
    /// upserting each bundle's `code_signing` row and propagating `(dr_stable, dr_fingerprint)`
    /// to all existing TCC rows for that bundle without altering their reported TCC `status`.
    pub fn apply_bundle_dr_audits_batch(
        &mut self,
        host_id: &str,
        audits: &[(&str, bool, &str)],
    ) -> Result<Vec<HostPermissionRecord>, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        for &(bundle_id, _, dr_fingerprint) in audits {
            validate_bundle_id(bundle_id)?;
            validate_dr_fingerprint(dr_fingerprint)?;
        }
        if audits.is_empty() {
            return Ok(Vec::new());
        }

        let now = now_unix_ms();
        let now_i64 = i64::try_from(now).unwrap_or(i64::MAX);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| AuthError::sqlite("begin apply_bundle_dr_audits_batch", err))?;

        let mut bundle_ids = Vec::with_capacity(audits.len());
        for &(bundle_id, dr_stable, dr_fingerprint) in audits {
            let dr_stable_i64 = i64::from(dr_stable);
            let signing_status = if dr_stable {
                TccStatus::Granted
            } else {
                TccStatus::Denied
            };

            tx.execute(
                r#"
                INSERT INTO host_permissions (
                    host_id, bundle_id, permission, status, dr_stable, dr_fingerprint, updated_at_unix_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                ON CONFLICT(host_id, bundle_id, permission) DO UPDATE SET
                    status = excluded.status,
                    dr_stable = excluded.dr_stable,
                    dr_fingerprint = excluded.dr_fingerprint,
                    updated_at_unix_ms = excluded.updated_at_unix_ms
                "#,
                params![
                    host,
                    bundle_id,
                    CODE_SIGNING_PERMISSION_ID,
                    signing_status.as_str(),
                    dr_stable_i64,
                    dr_fingerprint,
                    now_i64,
                ],
            )
            .map_err(|err| AuthError::sqlite("upsert code_signing host_permission", err))?;

            tx.execute(
                r#"
                UPDATE host_permissions
                SET dr_stable = ?1, dr_fingerprint = ?2, updated_at_unix_ms = ?3
                WHERE host_id = ?4 AND bundle_id = ?5 AND permission != ?6
                "#,
                params![
                    dr_stable_i64,
                    dr_fingerprint,
                    now_i64,
                    host,
                    bundle_id,
                    CODE_SIGNING_PERMISSION_ID,
                ],
            )
            .map_err(|err| AuthError::sqlite("propagate bundle DR audit to TCC rows", err))?;

            bundle_ids.push(bundle_id);
        }

        let mut out = Vec::new();
        {
            let mut stmt = tx
                .prepare(
                    r#"
                    SELECT host_id, bundle_id, permission, status, dr_stable, dr_fingerprint, updated_at_unix_ms
                    FROM host_permissions
                    WHERE host_id = ?1 AND bundle_id = ?2
                    ORDER BY permission ASC
                    "#,
                )
                .map_err(|err| AuthError::sqlite("prepare read audited host_permissions", err))?;
            for bundle_id in bundle_ids {
                let rows = stmt
                    .query_map(params![host, bundle_id], row_to_host_permission)
                    .map_err(|err| AuthError::sqlite("query audited host_permissions", err))?;
                for row in rows {
                    out.push(
                        row.map_err(|err| AuthError::sqlite("read host_permission row", err))??,
                    );
                }
            }
        }

        tx.commit()
            .map_err(|err| AuthError::sqlite("commit apply_bundle_dr_audits_batch", err))?;
        Ok(out)
    }

    /// Lists persisted `host_permissions` rows scoped by `host_id` (`"all"` returns all hosts)
    /// and optional `bundle_id` filter.
    pub fn list_host_permissions(
        &self,
        host_id: &str,
        bundle_id: Option<&str>,
    ) -> Result<Vec<HostPermissionRecord>, AuthError> {
        let host = validate_query_host_id(Some(host_id))?;
        if let Some(bid) = bundle_id {
            validate_bundle_id(bid)?;
        }
        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT host_id, bundle_id, permission, status, dr_stable, dr_fingerprint, updated_at_unix_ms
                FROM host_permissions
                WHERE (?1 = 'all' OR host_id = ?1)
                  AND (?2 IS NULL OR bundle_id = ?2)
                ORDER BY host_id ASC, bundle_id ASC, permission ASC
                "#,
            )
            .map_err(|err| AuthError::sqlite("prepare list_host_permissions", err))?;
        let rows = stmt
            .query_map(params![host, bundle_id], row_to_host_permission)
            .map_err(|err| AuthError::sqlite("query list_host_permissions", err))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| AuthError::sqlite("read host_permission row", err))??);
        }
        Ok(out)
    }

    /// Retrieves a single `host_permissions` row for `(host_id, bundle_id, permission)`.
    pub fn get_host_permission(
        &self,
        host_id: &str,
        bundle_id: &str,
        permission: &str,
    ) -> Result<Option<HostPermissionRecord>, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_bundle_id(bundle_id)?;
        let _ = validate_permission_id(permission, true)?;
        self.conn
            .query_row(
                r#"
                SELECT host_id, bundle_id, permission, status, dr_stable, dr_fingerprint, updated_at_unix_ms
                FROM host_permissions
                WHERE host_id = ?1 AND bundle_id = ?2 AND permission = ?3
                "#,
                params![host, bundle_id, permission],
                row_to_host_permission,
            )
            .optional()
            .map_err(|err| AuthError::sqlite("query get_host_permission", err))?
            .transpose()
    }
}

fn validate_metadata_text(field: &str, text: &str, max_len: usize) -> Result<(), AuthError> {
    if text.is_empty() || text.len() > max_len {
        return Err(AuthError::InvalidParams(format!(
            "{field} length must be 1..={max_len} bytes"
        )));
    }
    if text.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(AuthError::InvalidParams(format!(
            "{field} must not contain control characters"
        )));
    }
    reject_raw_credentials(field, text)
}

fn validate_tunnel_record(record: &TunnelRecord) -> Result<(), AuthError> {
    let _ = validate_concrete_host_id(Some(&record.host_id))?;
    if let Some(ref target) = record.target_profile {
        validate_slug("target_profile", target)?;
    }
    if let Some(ref switch_id) = record.switch_id {
        validate_slug("switch_id", switch_id)?;
    }
    if let Some(ref reason) = record.reason {
        validate_metadata_text("reason", reason, 256)?;
    }
    Ok(())
}

fn apply_cli_active_tx(
    tx: &Transaction<'_>,
    host_id: &str,
    provider: AuthProvider,
    profile: &str,
    cli_active: Option<bool>,
) -> Result<(), AuthError> {
    match cli_active {
        Some(true) => {
            tx.execute(
                "UPDATE auth_profiles SET is_active = 0 WHERE host_id = ?1 AND provider = ?2 AND is_active = 1 AND profile != ?3",
                params![host_id, provider.as_str(), profile],
            )
            .map_err(|err| AuthError::sqlite("deactivate prior active profile on probe", err))?;
            tx.execute(
                "UPDATE auth_profiles SET is_active = 1 WHERE host_id = ?1 AND provider = ?2 AND profile = ?3",
                params![host_id, provider.as_str(), profile],
            )
            .map_err(|err| AuthError::sqlite("activate cli-active profile on probe", err))?;
        }
        Some(false) => {
            tx.execute(
                "UPDATE auth_profiles SET is_active = 0 WHERE host_id = ?1 AND provider = ?2 AND profile = ?3 AND is_active = 1",
                params![host_id, provider.as_str(), profile],
            )
            .map_err(|err| AuthError::sqlite("deactivate cli-inactive profile on probe", err))?;
        }
        None => {}
    }
    Ok(())
}

fn activate_profile_tx(
    tx: &Transaction<'_>,
    host_id: &str,
    provider: AuthProvider,
    target_profile: &str,
    status_override: Option<ProfileStatus>,
    now_i64: i64,
) -> Result<Option<String>, AuthError> {
    let target_exists: bool = tx
        .query_row(
            "SELECT 1 FROM auth_profiles WHERE host_id = ?1 AND provider = ?2 AND profile = ?3",
            params![host_id, provider.as_str(), target_profile],
            |_| Ok(true),
        )
        .optional()
        .map_err(|err| AuthError::sqlite("check target profile exists", err))?
        .unwrap_or(false);
    if !target_exists {
        return Err(AuthError::NotFound(format!(
            "profile '{target_profile}' not found for provider '{}' on host '{host_id}'",
            provider.as_str()
        )));
    }

    let prev: Option<String> = tx
        .query_row(
            "SELECT profile FROM auth_profiles WHERE host_id = ?1 AND provider = ?2 AND is_active = 1",
            params![host_id, provider.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(|err| AuthError::sqlite("query previous active profile", err))?;

    tx.execute(
        "UPDATE auth_profiles SET is_active = 0 WHERE host_id = ?1 AND provider = ?2 AND is_active = 1",
        params![host_id, provider.as_str()],
    )
    .map_err(|err| AuthError::sqlite("deactivate prior profile", err))?;

    if let Some(status) = status_override {
        tx.execute(
            "UPDATE auth_profiles SET is_active = 1, status = ?1, updated_at_unix_ms = ?2 WHERE host_id = ?3 AND provider = ?4 AND profile = ?5",
            params![status.as_str(), now_i64, host_id, provider.as_str(), target_profile],
        )
        .map_err(|err| AuthError::sqlite("activate profile with status", err))?;
    } else {
        tx.execute(
            "UPDATE auth_profiles SET is_active = 1, updated_at_unix_ms = ?1 WHERE host_id = ?2 AND provider = ?3 AND profile = ?4",
            params![now_i64, host_id, provider.as_str(), target_profile],
        )
        .map_err(|err| AuthError::sqlite("activate profile", err))?;
    }

    Ok(prev)
}

fn insert_handoff_tx(tx: &Transaction<'_>, handoff: &HandoffRecord) -> Result<(), AuthError> {
    let host = validate_concrete_host_id(Some(&handoff.host_id))?;
    validate_slug("handoff_id", &handoff.handoff_id)?;
    validate_slug("to_profile", &handoff.to_profile)?;
    if let Some(ref from) = handoff.from_profile {
        validate_slug("from_profile", from)?;
    }
    reject_raw_credentials("handoff_markdown", &handoff.handoff_markdown)?;

    let created_i64 = i64::try_from(handoff.created_at_unix_ms)
        .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;
    let resolved_i64 = handoff
        .resolved_at_unix_ms
        .map(i64::try_from)
        .transpose()
        .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;

    tx.execute(
        r#"
        INSERT INTO auth_handoffs (
            handoff_id, host_id, provider, from_profile, to_profile,
            tier, status, handoff_markdown, created_at_unix_ms, resolved_at_unix_ms
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
        "#,
        params![
            handoff.handoff_id,
            host,
            handoff.provider.as_str(),
            handoff.from_profile,
            handoff.to_profile,
            handoff.tier.as_str(),
            handoff.status.as_str(),
            handoff.handoff_markdown,
            created_i64,
            resolved_i64,
        ],
    )
    .map_err(|err| AuthError::sqlite("insert auth_handoffs", err))?;
    Ok(())
}

fn upsert_tunnel_tx(tx: &Transaction<'_>, record: &TunnelRecord) -> Result<(), AuthError> {
    validate_tunnel_record(record)?;
    let now_i64 = i64::try_from(record.updated_at_unix_ms)
        .map_err(|_| AuthError::InvalidParams("timestamp overflow".to_owned()))?;
    tx.execute(
        r#"
        INSERT INTO auth_tunnel_states (
            host_id, provider, state, target_profile, switch_id, reason, updated_at_unix_ms
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        ON CONFLICT(host_id, provider) DO UPDATE SET
            state = excluded.state,
            target_profile = excluded.target_profile,
            switch_id = excluded.switch_id,
            reason = excluded.reason,
            updated_at_unix_ms = excluded.updated_at_unix_ms
        "#,
        params![
            record.host_id,
            record.provider.as_str(),
            record.state.as_str(),
            record.target_profile,
            record.switch_id,
            record.reason,
            now_i64,
        ],
    )
    .map_err(|err| AuthError::sqlite("upsert auth_tunnel_states", err))?;
    Ok(())
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, AuthError> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table});"))
        .map_err(|err| AuthError::sqlite(format!("prepare PRAGMA table_info({table})"), err))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|err| AuthError::sqlite(format!("query PRAGMA table_info({table})"), err))?;
    for row in rows {
        let name = row.map_err(|err| AuthError::sqlite("read table_info column", err))?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn query_profile_conn(
    conn: &Connection,
    host_id: &str,
    provider: AuthProvider,
    profile: &str,
    has_metadata_json: bool,
) -> Result<Option<ProfileRecord>, AuthError> {
    let sql = if has_metadata_json {
        r#"
        SELECT host_id, provider, profile, account_label, status,
               expires_at_unix_ms, config_dir, keychain_ref, is_active, updated_at_unix_ms,
               metadata_json
        FROM auth_profiles
        WHERE host_id = ?1 AND provider = ?2 AND profile = ?3
        "#
    } else {
        r#"
        SELECT host_id, provider, profile, account_label, status,
               expires_at_unix_ms, config_dir, keychain_ref, is_active, updated_at_unix_ms,
               NULL AS metadata_json
        FROM auth_profiles
        WHERE host_id = ?1 AND provider = ?2 AND profile = ?3
        "#
    };
    conn.query_row(sql, params![host_id, provider.as_str(), profile], row_to_profile)
        .optional()
        .map_err(|err| AuthError::sqlite("query profile", err))?
        .transpose()
}

fn row_to_profile(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<ProfileRecord, AuthError>> {
    let host_id: String = row.get(0)?;
    let provider_s: String = row.get(1)?;
    let profile: String = row.get(2)?;
    let account_label: String = row.get(3)?;
    let status_s: String = row.get(4)?;
    let expires_opt: Option<i64> = row.get(5)?;
    let config_dir: Option<String> = row.get(6)?;
    let keychain_ref: Option<String> = row.get(7)?;
    let is_active_i: i64 = row.get(8)?;
    let updated_i: i64 = row.get(9)?;
    let metadata_raw: Option<String> = row.get(10)?;

    Ok((|| {
        let provider = AuthProvider::from_str(&provider_s)?;
        let status = ProfileStatus::from_str(&status_s)?;
        let expires_at_unix_ms = expires_opt
            .map(u64::try_from)
            .transpose()
            .map_err(|_| AuthError::InvalidParams("negative expires_at_unix_ms".to_owned()))?;
        let updated_at_unix_ms = u64::try_from(updated_i)
            .map_err(|_| AuthError::InvalidParams("negative updated_at_unix_ms".to_owned()))?;
        let metadata = match metadata_raw {
            Some(ref raw) if !raw.trim().is_empty() => {
                reject_raw_credentials("metadata_json", raw)?;
                let parsed: BTreeMap<String, String> = serde_json::from_str(raw)
                    .map_err(|err| AuthError::json("parse auth_profiles.metadata_json", err))?;
                validate_metadata_map("metadata_json", &parsed)?;
                parsed
            }
            _ => BTreeMap::new(),
        };
        Ok(ProfileRecord {
            host_id,
            provider,
            profile,
            account_label,
            status,
            expires_at_unix_ms,
            config_dir,
            keychain_ref,
            metadata,
            is_active: is_active_i != 0,
            updated_at_unix_ms,
        })
    })())
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<SessionRecord, AuthError>> {
    let host_id: String = row.get(0)?;
    let session_id: String = row.get(1)?;
    let provider_s: String = row.get(2)?;
    let profile: String = row.get(3)?;
    let resume_session_ref: Option<String> = row.get(4)?;
    let state: String = row.get(5)?;
    let updated_i: i64 = row.get(6)?;

    Ok((|| {
        let provider = AuthProvider::from_str(&provider_s)?;
        let updated_at_unix_ms = u64::try_from(updated_i)
            .map_err(|_| AuthError::InvalidParams("negative updated_at_unix_ms".to_owned()))?;
        Ok(SessionRecord {
            host_id,
            session_id,
            provider,
            profile,
            resume_session_ref,
            state,
            updated_at_unix_ms,
        })
    })())
}

fn row_to_handoff(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<HandoffRecord, AuthError>> {
    let handoff_id: String = row.get(0)?;
    let host_id: String = row.get(1)?;
    let provider_s: String = row.get(2)?;
    let from_profile: Option<String> = row.get(3)?;
    let to_profile: String = row.get(4)?;
    let tier_s: String = row.get(5)?;
    let status_s: String = row.get(6)?;
    let handoff_markdown: String = row.get(7)?;
    let created_i: i64 = row.get(8)?;
    let resolved_opt: Option<i64> = row.get(9)?;

    Ok((|| {
        let provider = AuthProvider::from_str(&provider_s)?;
        let tier = SwitchTier::from_str(&tier_s)?;
        let status = HandoffStatus::from_str(&status_s)?;
        let created_at_unix_ms = u64::try_from(created_i)
            .map_err(|_| AuthError::InvalidParams("negative created_at_unix_ms".to_owned()))?;
        let resolved_at_unix_ms = resolved_opt
            .map(u64::try_from)
            .transpose()
            .map_err(|_| AuthError::InvalidParams("negative resolved_at_unix_ms".to_owned()))?;
        Ok(HandoffRecord {
            handoff_id,
            host_id,
            provider,
            from_profile,
            to_profile,
            tier,
            status,
            handoff_markdown,
            created_at_unix_ms,
            resolved_at_unix_ms,
        })
    })())
}

fn row_to_tunnel(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<TunnelRecord, AuthError>> {
    let host_id: String = row.get(0)?;
    let provider_s: String = row.get(1)?;
    let state_s: String = row.get(2)?;
    let target_profile: Option<String> = row.get(3)?;
    let switch_id: Option<String> = row.get(4)?;
    let reason: Option<String> = row.get(5)?;
    let updated_i: i64 = row.get(6)?;

    Ok((|| {
        let provider = AuthProvider::from_str(&provider_s)?;
        let state = TunnelState::from_str(&state_s)?;
        let updated_at_unix_ms = u64::try_from(updated_i)
            .map_err(|_| AuthError::InvalidParams("negative updated_at_unix_ms".to_owned()))?;
        Ok(TunnelRecord {
            host_id,
            provider,
            state,
            target_profile,
            switch_id,
            reason,
            updated_at_unix_ms,
        })
    })())
}

fn row_to_host_permission(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<HostPermissionRecord, AuthError>> {
    let host_id: String = row.get(0)?;
    let bundle_id: String = row.get(1)?;
    let permission: String = row.get(2)?;
    let status_s: String = row.get(3)?;
    let dr_stable_i: i64 = row.get(4)?;
    let dr_fingerprint: Option<String> = row.get(5)?;
    let updated_i: i64 = row.get(6)?;

    Ok((|| {
        let status = TccStatus::from_str(&status_s)?;
        let updated_at_unix_ms = u64::try_from(updated_i)
            .map_err(|_| AuthError::InvalidParams("negative updated_at_unix_ms".to_owned()))?;
        Ok(HostPermissionRecord {
            host_id,
            bundle_id,
            permission,
            status,
            dr_stable: dr_stable_i != 0,
            dr_fingerprint,
            updated_at_unix_ms,
        })
    })())
}
