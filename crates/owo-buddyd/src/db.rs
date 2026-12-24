//! Hardened `~/.owo/buddy/buddy.db` SQLite persistence (`0600` perms, `WAL`, `fullfsync=ON`,
//! pre-migration `VACUUM INTO .pre-v<N>.bak`, `db-versions.json`, and clean shutdown WAL checkpoint).

use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::care::{
    hearts_from_happiness, ENERGY_MAX, ENERGY_MIN, HAPPINESS_MAX, HAPPINESS_MIN, TamagotchiStats,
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

const SQLITE_USER_VERSION_OFFSET: usize = 60;
const SQLITE_HEADER_MIN_LEN: usize = 64;
const DEFAULT_BUSY_TIMEOUT_MS: u32 = 5_000;

static UMASK_LOCK: Mutex<()> = Mutex::new(());
static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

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
    fn restrict_077() -> Result<Self, BuddyError> {
        let lock = UMASK_LOCK.lock().map_err(|_| BuddyError::LockPoisoned)?;
        // SAFETY: `libc::umask` is serialized under `UMASK_LOCK` and cannot fail.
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

fn ensure_hardened_parent_dir(db_path: &Path) -> Result<PathBuf, BuddyError> {
    let parent = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            BuddyError::InvalidParams(format!(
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
            .map_err(|err| BuddyError::io(format!("mkdir 0700 '{}'", parent.display()), err))?;
    }

    let dir_fd = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(parent)
    {
        Ok(f) => f,
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(BuddyError::SymlinkRefused(parent.to_path_buf()));
        }
        Err(err) => {
            return Err(BuddyError::io(
                format!("open dir '{}'", parent.display()),
                err,
            ));
        }
    };
    let meta = dir_fd
        .metadata()
        .map_err(|err| BuddyError::io(format!("fstat dir '{}'", parent.display()), err))?;
    let expected_uid = current_euid();
    if meta.uid() != expected_uid {
        return Err(BuddyError::InsecurePermissions {
            path: parent.to_path_buf(),
            mode: meta.mode() & 0o777,
            uid: meta.uid(),
            expected_uid,
            reason: "parent directory is not owned by current user".into(),
        });
    }
    if (meta.mode() & 0o077) != 0 {
        dir_fd
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|err| BuddyError::io(format!("fchmod 0700 '{}'", parent.display()), err))?;
    }
    Ok(parent.to_path_buf())
}

fn harden_regular_file_0600(path: &Path) -> Result<(), BuddyError> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(BuddyError::SymlinkRefused(path.to_path_buf()));
        }
        Err(err) => return Err(BuddyError::io(format!("open '{}'", path.display()), err)),
    };

    let meta = file
        .metadata()
        .map_err(|err| BuddyError::io(format!("fstat '{}'", path.display()), err))?;
    if !meta.is_file() {
        return Err(BuddyError::InvalidParams(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    let expected_uid = current_euid();
    if meta.uid() != expected_uid {
        return Err(BuddyError::InsecurePermissions {
            path: path.to_path_buf(),
            mode: meta.mode() & 0o777,
            uid: meta.uid(),
            expected_uid,
            reason: "file is not owned by current user".into(),
        });
    }
    if (meta.mode() & 0o777) != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| BuddyError::io(format!("fchmod 0600 '{}'", path.display()), err))?;
        let verified = file
            .metadata()
            .map_err(|err| BuddyError::io(format!("verify fstat '{}'", path.display()), err))?;
        let mode = verified.mode() & 0o777;
        if mode != 0o600 {
            return Err(BuddyError::InsecurePermissions {
                path: path.to_path_buf(),
                mode,
                uid: verified.uid(),
                expected_uid,
                reason: "file permissions must be 0600".into(),
            });
        }
    }
    Ok(())
}

fn harden_db_and_sidecars(db_path: &Path) -> Result<(), BuddyError> {
    if db_path.as_os_str().is_empty() {
        return Err(BuddyError::InvalidParams(
            "database path must not be empty".into(),
        ));
    }
    harden_regular_file_0600(db_path)?;
    harden_regular_file_0600(&wal_path(db_path))?;
    harden_regular_file_0600(&shm_path(db_path))?;
    Ok(())
}

/// Reads `PRAGMA user_version` directly from SQLite file header bytes `[60..64]`.
pub fn read_sqlite_header_user_version(db_path: &Path) -> Result<u32, BuddyError> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(db_path)
    {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(BuddyError::InvalidSqliteHeader {
                path: db_path.to_path_buf(),
                reason: "file does not exist".into(),
            });
        }
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(BuddyError::SymlinkRefused(db_path.to_path_buf()));
        }
        Err(err) => {
            return Err(BuddyError::io(
                format!("open header '{}'", db_path.display()),
                err,
            ));
        }
    };

    let meta = file
        .metadata()
        .map_err(|err| BuddyError::io(format!("fstat header '{}'", db_path.display()), err))?;
    if !meta.is_file() {
        return Err(BuddyError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: "not a regular file".into(),
        });
    }

    let mut header = [0u8; SQLITE_HEADER_MIN_LEN];
    file.read_exact(&mut header)
        .map_err(|err| BuddyError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: format!("failed to read 64-byte SQLite header: {err}"),
        })?;
    if &header[..SQLITE_MAGIC.len()] != SQLITE_MAGIC {
        return Err(BuddyError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: "SQLite format 3 magic mismatch".into(),
        });
    }

    Ok(u32::from_be_bytes([
        header[SQLITE_USER_VERSION_OFFSET],
        header[SQLITE_USER_VERSION_OFFSET + 1],
        header[SQLITE_USER_VERSION_OFFSET + 2],
        header[SQLITE_USER_VERSION_OFFSET + 3],
    ]))
}

fn read_pragma_user_version(conn: &Connection) -> Result<u32, BuddyError> {
    let raw: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|err| BuddyError::sqlite("query user_version", err))?;
    u32::try_from(raw).map_err(|_| BuddyError::InvalidSqliteHeader {
        path: PathBuf::from("<connection>"),
        reason: format!("invalid user_version {raw}"),
    })
}

fn verify_quick_check(conn: &Connection, db_path: &Path) -> Result<(), BuddyError> {
    let mut stmt = conn
        .prepare("PRAGMA quick_check;")
        .map_err(|err| BuddyError::sqlite("prepare quick_check", err))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|err| BuddyError::sqlite("query quick_check", err))?;

    let mut saw_ok = false;
    let mut issues = Vec::new();
    for row in rows {
        let line = row.map_err(|err| BuddyError::sqlite("read quick_check row", err))?;
        if line == "ok" {
            saw_ok = true;
        } else {
            issues.push(line);
        }
    }
    if !issues.is_empty() {
        return Err(BuddyError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: issues.join("; "),
        });
    }
    if !saw_ok {
        return Err(BuddyError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: "PRAGMA quick_check returned zero rows".into(),
        });
    }
    Ok(())
}

fn wal_checkpoint_truncate(conn: &Connection) -> Result<bool, BuddyError> {
    let (busy, _log, _checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(|err| BuddyError::sqlite("wal_checkpoint(TRUNCATE)", err))?;
    Ok(busy == 0)
}

fn fsync_file(path: &Path) -> Result<(), BuddyError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| BuddyError::io(format!("open for fsync '{}'", path.display()), err))?;
    file.sync_all()
        .map_err(|err| BuddyError::io(format!("fsync '{}'", path.display()), err))
}

fn fsync_dir(dir: &Path) -> Result<(), BuddyError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                BuddyError::SymlinkRefused(dir.to_path_buf())
            } else {
                BuddyError::io(format!("open dir for fsync '{}'", dir.display()), err)
            }
        })?;
    file.sync_all()
        .map_err(|err| BuddyError::io(format!("fsync dir '{}'", dir.display()), err))
}

fn stage_0600_file<F>(dest_path: &Path, tag: &str, writer: F) -> Result<TempFileGuard, BuddyError>
where
    F: FnOnce(&mut File) -> Result<(), BuddyError>,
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
            .map_err(|err| BuddyError::io(format!("create '{}'", tmp.path().display()), err))?;
        writer(&mut file)?;
        file.sync_all()
            .map_err(|err| BuddyError::io(format!("fsync '{}'", tmp.path().display()), err))?;
    }
    Ok(tmp)
}

fn open_readonly_connection(db_path: &Path) -> Result<Connection, BuddyError> {
    harden_db_and_sidecars(db_path)?;
    let _umask = UmaskGuard::restrict_077()?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)
        .map_err(|err| BuddyError::sqlite(format!("open read-only '{}'", db_path.display()), err))?;
    conn.busy_timeout(Duration::from_millis(u64::from(DEFAULT_BUSY_TIMEOUT_MS)))
        .map_err(|err| BuddyError::sqlite("set read-only busy_timeout", err))?;
    conn.pragma_update(None, "query_only", "ON")
        .map_err(|err| BuddyError::sqlite("set query_only=ON", err))?;
    Ok(conn)
}

fn atomic_vacuum_into(
    conn: &Connection,
    dest_path: &Path,
    expected_version: u32,
) -> Result<(), BuddyError> {
    let parent = ensure_hardened_parent_dir(dest_path)?;
    let _ = ensure_not_symlink(dest_path)?;

    let mut tmp = TempFileGuard::new(unique_tmp_path(dest_path, "vacuum"));
    let tmp_str = tmp.path().to_str().ok_or_else(|| {
        BuddyError::InvalidParams(format!(
            "snapshot path '{}' is not valid UTF-8",
            tmp.path().display()
        ))
    })?;

    {
        let _umask = UmaskGuard::restrict_077()?;
        conn.execute("VACUUM INTO ?1", [tmp_str]).map_err(|err| {
            BuddyError::sqlite(format!("VACUUM INTO '{}'", tmp.path().display()), err)
        })?;
    }

    harden_regular_file_0600(tmp.path())?;

    let snap_ver = read_sqlite_header_user_version(tmp.path())?;
    if snap_ver != expected_version {
        return Err(BuddyError::InvalidSqliteHeader {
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
        BuddyError::io(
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
) -> Result<(), BuddyError> {
    let parent = ensure_hardened_parent_dir(db_path)?;
    let db_name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            BuddyError::InvalidParams(format!(
                "database path '{}' has no valid UTF-8 filename",
                db_path.display()
            ))
        })?
        .to_owned();

    let versions_path = parent.join(DB_VERSIONS_FILENAME);
    let mut records: BTreeMap<String, DbVersionRecord> =
        if ensure_not_symlink(&versions_path)?.is_some() {
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&versions_path)
                .map_err(|err| {
                    if err.raw_os_error() == Some(libc::ELOOP) {
                        BuddyError::SymlinkRefused(versions_path.clone())
                    } else {
                        BuddyError::io(format!("open '{}'", versions_path.display()), err)
                    }
                })?;
            let mut content = String::new();
            file.read_to_string(&mut content)
                .map_err(|err| BuddyError::io(format!("read '{}'", versions_path.display()), err))?;
            serde_json::from_str(&content)
                .map_err(|err| BuddyError::json(format!("parse '{}'", versions_path.display()), err))?
        } else {
            BTreeMap::new()
        };

    let backup_name = pre_migration_backup
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned);
    let preserved_extra = records
        .get(&db_name)
        .map(|existing| existing.extra.clone())
        .unwrap_or_default();

    records.insert(
        db_name,
        DbVersionRecord {
            user_version,
            pre_migration_backup: backup_name,
            updated_ts_ms: now_unix_ms(),
            extra: preserved_extra,
        },
    );

    let encoded = serde_json::to_vec_pretty(&records)
        .map_err(|err| BuddyError::json("serialize db-versions.json", err))?;
    let mut tmp = stage_0600_file(&versions_path, "versions", |f| {
        f.write_all(&encoded)
            .map_err(|err| BuddyError::io("write db-versions.json", err))
    })?;
    fs::rename(tmp.path(), &versions_path).map_err(|err| {
        BuddyError::io(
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

fn open_hardened_connection(db_path: &Path) -> Result<Connection, BuddyError> {
    ensure_hardened_parent_dir(db_path)?;
    harden_db_and_sidecars(db_path)?;

    let conn = {
        let _umask = UmaskGuard::restrict_077()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(db_path, flags)
            .map_err(|err| BuddyError::sqlite(format!("open '{}'", db_path.display()), err))?;

        conn.busy_timeout(Duration::from_millis(u64::from(DEFAULT_BUSY_TIMEOUT_MS)))
            .map_err(|err| BuddyError::sqlite("set busy_timeout", err))?;

        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .map_err(|err| BuddyError::sqlite("query journal_mode", err))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            let updated: String = conn
                .query_row("PRAGMA journal_mode = WAL;", [], |r| r.get(0))
                .map_err(|err| BuddyError::sqlite("set journal_mode=WAL", err))?;
            if !updated.eq_ignore_ascii_case("wal") {
                return Err(BuddyError::IntegrityCheckFailed {
                    path: db_path.to_path_buf(),
                    details: format!("failed to enter WAL mode (got '{updated}')"),
                });
            }
        }

        conn.pragma_update(None, "fullfsync", "ON")
            .map_err(|err| BuddyError::sqlite("set fullfsync=ON", err))?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(|err| BuddyError::sqlite("set synchronous=FULL", err))?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|err| BuddyError::sqlite("set foreign_keys=ON", err))?;
        conn
    };

    harden_db_and_sidecars(db_path)?;
    Ok(conn)
}

fn apply_migrations(
    conn: &mut Connection,
    db_path: &Path,
    migrations: &[BuddyMigration],
) -> Result<BuddyMigrationOutcome, BuddyError> {
    if migrations.is_empty() {
        return Err(BuddyError::InvalidParams(
            "migration list must not be empty".into(),
        ));
    }
    let mut prev_v = 0u32;
    for m in migrations {
        if m.version == 0 || m.version <= prev_v {
            return Err(BuddyError::InvalidParams(format!(
                "migration '{}' version {} must be strictly ascending and > 0",
                m.name, m.version
            )));
        }
        prev_v = m.version;
    }
    let target_version = prev_v;
    let current_version = read_pragma_user_version(conn)?;

    if current_version > target_version {
        return Err(BuddyError::SchemaDowngrade {
            db_path: db_path.to_path_buf(),
            current_version,
            supported_version: target_version,
        });
    }

    if current_version == target_version {
        return Ok(BuddyMigrationOutcome {
            previous_version: current_version,
            current_version,
            applied_versions: Vec::new(),
            pre_migration_backup: None,
        });
    }

    let pre_migration_backup = if current_version > 0 {
        verify_quick_check(conn, db_path)?;
        let bak_path = pre_migration_backup_path(db_path, target_version);
        let existing_valid = match ensure_not_symlink(&bak_path)? {
            Some(meta) if meta.is_file() => {
                harden_regular_file_0600(&bak_path).is_ok()
                    && read_sqlite_header_user_version(&bak_path)
                        .is_ok_and(|v| v == current_version)
                    && open_readonly_connection(&bak_path)
                        .and_then(|c| verify_quick_check(&c, &bak_path))
                        .is_ok()
            }
            Some(_) => {
                return Err(BuddyError::InvalidParams(format!(
                    "pre-migration backup path '{}' is not a regular file",
                    bak_path.display()
                )));
            }
            None => false,
        };
        if !existing_valid {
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
                BuddyError::sqlite(format!("begin migration v{}", migration.version), err)
            })?;
        tx.execute_batch(migration.sql).map_err(|err| {
            BuddyError::sqlite(
                format!("execute migration v{} ({})", migration.version, migration.name),
                err,
            )
        })?;
        tx.pragma_update(None, "user_version", migration.version)
            .map_err(|err| {
                BuddyError::sqlite(format!("set user_version={}", migration.version), err)
            })?;
        tx.commit().map_err(|err| {
            BuddyError::sqlite(format!("commit migration v{}", migration.version), err)
        })?;
        applied_versions.push(migration.version);
    }

    if !wal_checkpoint_truncate(conn)? {
        return Err(BuddyError::IntegrityCheckFailed {
            path: db_path.to_path_buf(),
            details: "post-migration wal_checkpoint(TRUNCATE) was busy".into(),
        });
    }
    harden_db_and_sidecars(db_path)?;

    let header_ver = read_sqlite_header_user_version(db_path)?;
    if header_ver != target_version {
        return Err(BuddyError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: format!(
                "post-migration header user_version {header_ver} != expected {target_version}"
            ),
        });
    }

    update_db_versions_json(db_path, target_version, pre_migration_backup.as_deref())?;

    Ok(BuddyMigrationOutcome {
        previous_version: current_version,
        current_version: target_version,
        applied_versions,
        pre_migration_backup,
    })
}

/// Hardened single-writer handle for `~/.owo/buddy/buddy.db`.
pub struct BuddyDb {
    path: PathBuf,
    conn: Connection,
    migration_outcome: BuddyMigrationOutcome,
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
        let mut conn = open_hardened_connection(db_path)?;
        let migration_outcome = apply_migrations(&mut conn, db_path, migrations)?;
        Ok(Self {
            path: db_path.to_path_buf(),
            conn,
            migration_outcome,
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
        let score_sql = entry
            .score
            .map(|s| i64::try_from(s).unwrap_or(i64::MAX));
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
