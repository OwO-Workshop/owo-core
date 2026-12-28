//! Hardened SQLite persistence for `~/.owo/products/ptyd/ptyd.db` (`CHARTER.md` §4, §10.3):
//! - `0700` parent directory, `umask(0o077)` creation guard, `O_NOFOLLOW` symlink refusal,
//!   and `0600` regular-file permissions on `ptyd.db`, `-wal`, `-shm`, `.bak`, `.lkg`, and
//!   `db-versions.json`.
//! - `WAL` journal mode, `fullfsync=ON`, `synchronous=FULL`, `foreign_keys=ON`.
//! - Forward-only `PRAGMA user_version` migrations with atomic `VACUUM INTO <db>.pre-v<N>.bak`,
//!   header `[60..64]` verification, `db-versions.json` updates, and `.lkg` recovery.
//! - Domain operations for folders, inline session/folder rename, **safe-ungroup folder
//!   deletion** (sessions are ungrouped rather than destroyed), bounded scrollback persistence,
//!   and `(host_id, sha256)` remote artifact cache.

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
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::ring::DEFAULT_MAX_RING_BYTES;

/// Canonical database filename under `~/.owo/products/ptyd/`.
pub const PTYD_DB_FILENAME: &str = "ptyd.db";

/// Version ledger written beside `ptyd.db` for offline `owo rollback`.
pub const DB_VERSIONS_FILENAME: &str = "db-versions.json";

/// Current `PRAGMA user_version` schema version for `ptyd.db`.
pub const PTYD_DB_SCHEMA_VERSION: u32 = 4;

/// Canonical primary left-rail session role.
pub const SESSION_ROLE_PRIMARY: &str = "primary";

/// Canonical contextual side-panel session role.
pub const SESSION_ROLE_CONTEXTUAL: &str = "contextual";

fn default_session_role() -> String {
    SESSION_ROLE_PRIMARY.to_owned()
}

/// Maximum number of decoupled auth provider bindings persisted per session.
pub const MAX_AUTH_BINDINGS: usize = 16;

/// SQLite 3 file header magic bytes (`[0..16]`).
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

const SQLITE_USER_VERSION_OFFSET: usize = 60;
const SQLITE_HEADER_MIN_LEN: usize = 64;
const DEFAULT_BUSY_TIMEOUT_MS: u32 = 5_000;

static UMASK_LOCK: Mutex<()> = Mutex::new(());
static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Fail-closed storage error type for `ptyd.db`.
#[derive(Debug)]
#[non_exhaustive]
pub enum DbError {
    InvalidPath(String),
    InvalidInput(String),
    NotFound(String),
    Conflict(String),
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

impl DbError {
    /// Maps this storage error to a canonical `owo-ctl` [`ErrorCode`].
    #[must_use]
    pub const fn error_code(&self) -> ErrorCode {
        match self {
            Self::InvalidPath(_) | Self::InvalidInput(_) | Self::NotFound(_) => {
                ErrorCode::InvalidParams
            }
            Self::Conflict(_) => ErrorCode::Conflict,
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

    fn io(context: impl Into<String>, source: io::Error) -> Self {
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

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(msg) => write!(f, "invalid database path: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::Conflict(msg) => write!(f, "conflict: {msg}"),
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

/// Summary returned by [`apply_migrations`] and [`PtydStore::open`].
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

/// Persisted folder metadata in `ptyd.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderRecord {
    pub folder_id: String,
    pub name: String,
    pub sort_order: i64,
    pub created_ts_ms: u64,
    pub updated_ts_ms: u64,
}

/// Summary returned when safely deleting a folder without destroying its sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderDeleteReport {
    pub folder_id: String,
    pub deleted: bool,
    pub ungrouped_session_ids: Vec<String>,
}

/// Decoupled per-session auth provider binding (`provider` + optional `profile` pin).
/// Stores metadata slugs only — never raw credentials or Keychain payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuthBinding {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl<'de> Deserialize<'de> for AuthBinding {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Obj {
            provider: String,
            #[serde(default)]
            profile: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Slug(String),
            Obj(Obj),
        }
        match Wire::deserialize(deserializer)? {
            Wire::Slug(provider) => Ok(Self {
                provider,
                profile: None,
            }),
            Wire::Obj(obj) => Ok(Self {
                provider: obj.provider,
                profile: obj.profile,
            }),
        }
    }
}

/// Validates and normalizes decoupled session auth bindings, rejecting raw credentials,
/// malformed slugs, oversized lists, and duplicate providers fail-closed.
pub fn validate_auth_bindings(bindings: &[AuthBinding]) -> Result<Vec<AuthBinding>, DbError> {
    if bindings.len() > MAX_AUTH_BINDINGS {
        return Err(DbError::InvalidInput(format!(
            "auth_bindings exceed maximum of {MAX_AUTH_BINDINGS}"
        )));
    }
    let mut seen = std::collections::HashSet::with_capacity(bindings.len());
    let mut out = Vec::with_capacity(bindings.len());
    for binding in bindings {
        let provider = binding.provider.trim();
        if owo_ctl::keychain::contains_raw_credential(provider) {
            return Err(DbError::InvalidInput(
                "raw credential material is forbidden in auth_bindings.provider".into(),
            ));
        }
        let normalized_provider = owo_ctl::session_presets::validate_agent_kind(provider)
            .map_err(|_| DbError::InvalidInput("invalid auth_bindings provider slug".into()))?;
        if normalized_provider == "shell" {
            return Err(DbError::InvalidInput(
                "invalid auth_bindings provider slug".into(),
            ));
        }
        if !seen.insert(normalized_provider.clone()) {
            return Err(DbError::InvalidInput(format!(
                "duplicate provider '{normalized_provider}' in auth_bindings"
            )));
        }
        let profile = match binding.profile.as_deref() {
            Some(raw_profile) => {
                let trimmed = raw_profile.trim();
                if owo_ctl::keychain::contains_raw_credential(trimmed) {
                    return Err(DbError::InvalidInput(
                        "raw credential material is forbidden in auth_bindings.profile".into(),
                    ));
                }
                let bytes = trimmed.as_bytes();
                if bytes.is_empty()
                    || bytes.len() > 64
                    || !bytes[0].is_ascii_alphanumeric()
                    || !bytes.iter().all(|&b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b':')
                    })
                {
                    return Err(DbError::InvalidInput(
                        "invalid auth_bindings profile slug".into(),
                    ));
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };
        out.push(AuthBinding {
            provider: normalized_provider,
            profile,
        });
    }
    Ok(out)
}

/// Persisted PTY session metadata in `ptyd.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    pub host_id: String,
    pub transport: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_bindings: Vec<AuthBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    pub status: String,
    pub created_ts_ms: u64,
    pub updated_ts_ms: u64,
    /// `primary` for left-rail sessions, `contextual` for side-panel agent sessions.
    #[serde(default = "default_session_role")]
    pub session_role: String,
    /// Stable contextual surface key such as `print:<device_id>` or `buddy:workspace`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_key: Option<String>,
    /// Coding-agent slug launched for a contextual session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_agent: Option<String>,
    /// Effort tier launched for a contextual session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_effort: Option<String>,
}

/// Input parameters for creating a persisted session record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSessionRecord {
    pub session_id: String,
    pub title: String,
    pub folder_id: Option<String>,
    pub host_id: String,
    pub transport: String,
    pub command: String,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub provider: Option<String>,
    pub auth_profile: Option<String>,
    pub agent_kind: Option<String>,
    pub auth_bindings: Vec<AuthBinding>,
    pub ssh_target: Option<String>,
    pub program: Option<String>,
    pub args: Option<Vec<String>>,
    pub session_role: String,
    pub context_key: Option<String>,
    pub context_agent: Option<String>,
    pub context_effort: Option<String>,
}

impl NewSessionRecord {
    /// Fills primary-session defaults for callers that omit contextual metadata.
    #[must_use]
    pub fn with_primary_defaults(mut self) -> Self {
        if self.session_role.trim().is_empty() {
            self.session_role = SESSION_ROLE_PRIMARY.to_owned();
        }
        self
    }
}

/// Persisted `(host_id, sha256)` cache entry for pulled remote [`owo_ctl::ArtifactRef`] files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedArtifactRecord {
    pub host_id: String,
    pub sha256: String,
    pub artifact_id: String,
    pub remote_path: String,
    pub local_path: String,
    pub mime_type: String,
    pub byte_len: u64,
    pub cached_ts_ms: u64,
}

/// Forward-only schema migrations for `~/.owo/products/ptyd/ptyd.db`.
const PTYD_DB_MIGRATIONS: [Migration; 4] = [
    Migration {
        version: 1,
        name: "genesis_ptyd_sessions_folders_cache",
        sql: r#"
CREATE TABLE IF NOT EXISTS folders (
    folder_id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_ts_ms INTEGER NOT NULL,
    updated_ts_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL,
    folder_id TEXT REFERENCES folders(folder_id) ON DELETE SET NULL,
    host_id TEXT NOT NULL DEFAULT 'local',
    transport TEXT NOT NULL DEFAULT 'local',
    command TEXT NOT NULL,
    cwd TEXT,
    cols INTEGER NOT NULL DEFAULT 80,
    rows INTEGER NOT NULL DEFAULT 24,
    provider TEXT,
    auth_profile TEXT,
    status TEXT NOT NULL DEFAULT 'running',
    scrollback BLOB NOT NULL DEFAULT x'',
    created_ts_ms INTEGER NOT NULL,
    updated_ts_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sessions_folder_id ON sessions(folder_id);
CREATE INDEX IF NOT EXISTS idx_sessions_host_id ON sessions(host_id);
CREATE INDEX IF NOT EXISTS idx_sessions_provider ON sessions(provider);

CREATE TABLE IF NOT EXISTS artifact_cache (
    host_id TEXT NOT NULL,
    sha256 TEXT NOT NULL,
    artifact_id TEXT NOT NULL,
    remote_path TEXT NOT NULL,
    local_path TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    byte_len INTEGER NOT NULL,
    cached_ts_ms INTEGER NOT NULL,
    PRIMARY KEY (host_id, sha256)
);
"#,
    },
    Migration {
        version: 2,
        name: "persist_session_spawn_metadata",
        sql: r#"
ALTER TABLE sessions ADD COLUMN ssh_target TEXT;
ALTER TABLE sessions ADD COLUMN program TEXT;
ALTER TABLE sessions ADD COLUMN args_json TEXT;
"#,
    },
    Migration {
        version: 3,
        name: "persist_session_agent_kind_and_auth_bindings",
        sql: r#"
ALTER TABLE sessions ADD COLUMN agent_kind TEXT;
ALTER TABLE sessions ADD COLUMN auth_bindings_json TEXT;
"#,
    },
    Migration {
        version: PTYD_DB_SCHEMA_VERSION,
        name: "persist_contextual_session_role",
        sql: r#"
ALTER TABLE sessions ADD COLUMN session_role TEXT NOT NULL DEFAULT 'primary';
ALTER TABLE sessions ADD COLUMN context_key TEXT;
ALTER TABLE sessions ADD COLUMN context_agent TEXT;
ALTER TABLE sessions ADD COLUMN context_effort TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS idx_sessions_live_context_key
    ON sessions(context_key)
    WHERE context_key IS NOT NULL AND session_role = 'contextual' AND status = 'running';
"#,
    },
];

/// Returns the canonical forward-only migration table for `ptyd.db`.
#[must_use]
pub const fn ptyd_db_migrations() -> &'static [Migration] {
    &PTYD_DB_MIGRATIONS
}

/// Resolves the canonical default `~/.owo/products/ptyd/` directory (honoring `$OWO_HOME`).
pub fn default_ptyd_data_dir() -> Result<PathBuf, DbError> {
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
    Ok(root.join("products").join("ptyd"))
}

/// Resolves the canonical short SSH ControlMaster socket directory path from an optional
/// `DARWIN_USER_TEMP_DIR` value (falling back to `std::env::temp_dir()`) + `owo-ctl`,
/// keeping `%C`-expanded Unix domain socket paths safely below macOS's `104`-byte `SUN_LEN`.
#[must_use]
pub fn default_ssh_control_dir_with(darwin_tmp: Option<&Path>) -> PathBuf {
    let base = match darwin_tmp {
        Some(dir) if !dir.as_os_str().is_empty() && dir.is_absolute() => dir.to_path_buf(),
        _ => std::env::temp_dir(),
    };
    base.join("owo-ctl")
}

/// Resolves the canonical short SSH ControlMaster socket directory path from
/// `$DARWIN_USER_TEMP_DIR` (falling back to `std::env::temp_dir()`) + `owo-ctl`,
/// keeping `%C`-expanded Unix domain socket paths safely below macOS's `104`-byte `SUN_LEN`.
#[must_use]
pub fn default_ssh_control_dir_path() -> PathBuf {
    let env_dir = std::env::var_os("DARWIN_USER_TEMP_DIR").map(PathBuf::from);
    default_ssh_control_dir_with(env_dir.as_deref())
}

/// Resolves and hardens (`0700`, `O_NOFOLLOW`, UID-verified) the canonical SSH ControlMaster
/// socket directory under `$DARWIN_USER_TEMP_DIR/owo-ctl` (falling back to `std::env::temp_dir()`).
pub fn default_ssh_control_dir() -> Result<PathBuf, DbError> {
    let dir = default_ssh_control_dir_path();
    ensure_hardened_dir(&dir)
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

pub(crate) fn current_euid() -> u32 {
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

/// Ensures `dir` exists as a non-symlink directory owned by `geteuid()` with `0700` permissions,
/// opening with `O_NOFOLLOW | O_DIRECTORY` to defeat symlink TOCTOU.
pub(crate) fn ensure_hardened_dir(dir: &Path) -> Result<PathBuf, DbError> {
    if ensure_not_symlink(dir)?.is_none() {
        let _umask = UmaskGuard::restrict_077()?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|err| DbError::io(format!("mkdir 0700 '{}'", dir.display()), err))?;
    }

    let dir_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)
        .map_err(|err| match err.raw_os_error() {
            Some(libc::ELOOP) => DbError::SymlinkRefused(dir.to_path_buf()),
            Some(libc::ENOTDIR) => DbError::InvalidPath(format!("'{}' is not a directory", dir.display())),
            _ => DbError::io(format!("open dir '{}'", dir.display()), err),
        })?;

    let meta = dir_fd
        .metadata()
        .map_err(|err| DbError::io(format!("fstat dir '{}'", dir.display()), err))?;
    if !meta.is_dir() {
        return Err(DbError::InvalidPath(format!(
            "'{}' is not a directory",
            dir.display()
        )));
    }
    let expected_uid = current_euid();
    if meta.uid() != expected_uid {
        return Err(DbError::InsecurePermissions {
            path: dir.to_path_buf(),
            mode: meta.mode() & 0o777,
            uid: meta.uid(),
            expected_uid,
            reason: "directory is not owned by current user".into(),
        });
    }
    if (meta.mode() & 0o077) != 0 {
        dir_fd
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|err| DbError::io(format!("fchmod 0700 '{}'", dir.display()), err))?;
    }

    Ok(dir.to_path_buf())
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
    ensure_hardened_dir(parent)
}

/// Opens `path` with `O_NOFOLLOW` (if present), verifies regular-file type + owner UID,
/// and enforces `0600` permissions via `fchmod`.
pub(crate) fn harden_regular_file_0600(path: &Path) -> Result<(), DbError> {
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
    if meta.uid() != expected_uid {
        return Err(DbError::InsecurePermissions {
            path: path.to_path_buf(),
            mode: meta.mode() & 0o777,
            uid: meta.uid(),
            expected_uid,
            reason: "file is not owned by current user".into(),
        });
    }
    if (meta.mode() & 0o777) != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| DbError::io(format!("fchmod 0600 '{}'", path.display()), err))?;
        let verified = file
            .metadata()
            .map_err(|err| DbError::io(format!("verify fstat '{}'", path.display()), err))?;
        let mode = verified.mode() & 0o777;
        if mode != 0o600 {
            return Err(DbError::InsecurePermissions {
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

fn harden_db_and_sidecars(db_path: &Path) -> Result<(), DbError> {
    if db_path.as_os_str().is_empty() {
        return Err(DbError::InvalidPath(
            "database path must not be empty".into(),
        ));
    }
    harden_regular_file_0600(db_path)?;
    harden_regular_file_0600(&wal_path(db_path))?;
    harden_regular_file_0600(&shm_path(db_path))?;
    Ok(())
}

fn wal_checkpoint_truncate(conn: &Connection) -> Result<bool, DbError> {
    let (busy, _log, _checkpointed): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(|err| DbError::sqlite("wal_checkpoint(TRUNCATE)", err))?;
    Ok(busy == 0)
}

/// Opens a hardened single-writer SQLite connection (`0600`, `WAL`, `fullfsync=ON`,
/// `synchronous=FULL`, `foreign_keys=ON`).
pub fn open_hardened_connection(db_path: &Path) -> Result<Connection, DbError> {
    ensure_hardened_parent_dir(db_path)?;
    harden_db_and_sidecars(db_path)?;

    let conn = {
        let _umask = UmaskGuard::restrict_077()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(db_path, flags)
            .map_err(|err| DbError::sqlite(format!("open '{}'", db_path.display()), err))?;

        conn.busy_timeout(std::time::Duration::from_millis(u64::from(
            DEFAULT_BUSY_TIMEOUT_MS,
        )))
        .map_err(|err| DbError::sqlite("set busy_timeout", err))?;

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

        conn.pragma_update(None, "fullfsync", "ON")
            .map_err(|err| DbError::sqlite("set fullfsync=ON", err))?;
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(|err| DbError::sqlite("set synchronous=FULL", err))?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|err| DbError::sqlite("set foreign_keys=ON", err))?;

        conn
    };

    harden_db_and_sidecars(db_path)?;
    Ok(conn)
}

fn open_readonly_connection(db_path: &Path) -> Result<Connection, DbError> {
    harden_db_and_sidecars(db_path)?;
    let conn = {
        let _umask = UmaskGuard::restrict_077()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(db_path, flags).map_err(|err| {
            DbError::sqlite(format!("open read-only '{}'", db_path.display()), err)
        })?;
        conn.busy_timeout(std::time::Duration::from_millis(u64::from(
            DEFAULT_BUSY_TIMEOUT_MS,
        )))
        .map_err(|err| DbError::sqlite("set read-only busy_timeout", err))?;
        conn.pragma_update(None, "query_only", "ON")
            .map_err(|err| DbError::sqlite("set query_only=ON", err))?;
        conn
    };
    harden_regular_file_0600(&shm_path(db_path))?;
    Ok(conn)
}

/// Reads `PRAGMA user_version` directly from SQLite file header bytes `[60..64]` (big-endian `u32`).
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
    file.read_exact(&mut header)
        .map_err(|err| DbError::InvalidSqliteHeader {
            path: db_path.to_path_buf(),
            reason: format!("failed to read 64-byte SQLite header: {err}"),
        })?;

    if &header[..SQLITE_MAGIC.len()] != SQLITE_MAGIC {
        return Err(DbError::InvalidSqliteHeader {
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

/// Runs `PRAGMA quick_check` and fails closed on any defect.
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
        let check_conn = open_readonly_connection(tmp.path())?;
        verify_quick_check(&check_conn, tmp.path())?;
    }

    fsync_file(tmp.path())?;
    fs::rename(tmp.path(), dest_path).map_err(|err| {
        DbError::io(
            format!("rename '{}' -> '{}'", tmp.path().display(), dest_path.display()),
            err,
        )
    })?;
    tmp.disarm();
    fsync_dir(&parent)?;
    Ok(())
}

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
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(dir)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                DbError::SymlinkRefused(dir.to_path_buf())
            } else {
                DbError::io(format!("open dir for fsync '{}'", dir.display()), err)
            }
        })?;
    file.sync_all()
        .map_err(|err| DbError::io(format!("fsync dir '{}'", dir.display()), err))
}

fn read_regular_string_nofollow(path: &Path) -> Result<Option<String>, DbError> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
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
    if meta.uid() != expected_uid {
        return Err(DbError::InsecurePermissions {
            path: path.to_path_buf(),
            mode: meta.mode() & 0o777,
            uid: meta.uid(),
            expected_uid,
            reason: "file is not owned by current user".into(),
        });
    }
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|err| DbError::io(format!("read '{}'", path.display()), err))?;
    Ok(Some(content))
}

fn update_db_versions_json(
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
        if let Some(content) = read_regular_string_nofollow(&versions_path)? {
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

/// Applies forward-only migrations to `conn` and `db_path`, creating a fresh `0600` pre-migration
/// `VACUUM INTO <db>.pre-v<target>.bak` snapshot whenever upgrading an existing database.
pub fn apply_migrations(
    conn: &mut Connection,
    db_path: &Path,
    migrations: &[Migration],
) -> Result<MigrationOutcome, DbError> {
    if migrations.is_empty() {
        return Err(DbError::InvalidPath(
            "migration list must not be empty".into(),
        ));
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

    // Always capture a fresh atomic pre-migration snapshot from the verified pre-upgrade DB
    // so rollback -> new writes -> re-upgrade never leaves a stale `.pre-v<target>.bak`.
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

/// Writes an atomic, `0600`, `quick_check`-verified `.lkg` last-known-good snapshot.
pub fn write_lkg_checkpoint(conn: &Connection, db_path: &Path) -> Result<PathBuf, DbError> {
    verify_quick_check(conn, db_path)?;
    let version = read_pragma_user_version(conn)?;
    let dest = lkg_path(db_path);
    atomic_vacuum_into(conn, &dest, version)?;
    Ok(dest)
}

/// Quarantines a corrupt database and atomically restores verified `<db>.lkg`.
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
        let check_conn = open_readonly_connection(source_path)?;
        verify_quick_check(&check_conn, source_path)?;
    }

    harden_db_and_sidecars(db_path)?;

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

fn validate_non_empty_id(value: &str, field: &str) -> Result<String, DbError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(DbError::InvalidInput(format!(
            "{field} must be 1..=128 non-empty characters"
        )));
    }
    if trimmed.chars().any(|c| c.is_control() || c == '/' || c == '\\') {
        return Err(DbError::InvalidInput(format!(
            "{field} contains forbidden control or path separator characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_display_name(value: &str, field: &str) -> Result<String, DbError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 128 {
        return Err(DbError::InvalidInput(format!(
            "{field} must be 1..=128 non-empty characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(DbError::InvalidInput(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn validate_session_status(status: &str) -> Result<(), DbError> {
    match status {
        "running" | "exited" | "detached" => Ok(()),
        other => Err(DbError::InvalidInput(format!(
            "invalid session status '{other}' (expected running, exited, or detached)"
        ))),
    }
}

/// Hardened SQLite store backing `owo-ptyd` (`~/.owo/products/ptyd/ptyd.db`).
pub struct PtydStore {
    conn: Connection,
}

impl PtydStore {
    /// Opens `ptyd.db` with `0600` permissions, `WAL`, `fullfsync=ON`, and runs forward-only
    /// migrations.
    pub fn open(db_path: &Path) -> Result<(Self, MigrationOutcome), DbError> {
        Self::open_with_migrations(db_path, ptyd_db_migrations())
    }

    /// Opens `ptyd.db` with an explicit migration slice (used by tests to verify v1->v2
    /// pre-migration `VACUUM INTO .pre-v<N>.bak` upgrades and rollback).
    pub fn open_with_migrations(
        db_path: &Path,
        migrations: &[Migration],
    ) -> Result<(Self, MigrationOutcome), DbError> {
        let mut conn = open_hardened_connection(db_path)?;
        let outcome = apply_migrations(&mut conn, db_path, migrations)?;
        Ok((Self { conn }, outcome))
    }

    /// Immutable reference to the underlying hardened SQLite connection.
    #[must_use]
    pub const fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Marks any stale `'running'` sessions from a prior `owo-ptyd` process exit as `'detached'`
    /// during daemon startup.
    pub fn reconcile_stale_running_sessions(&self) -> Result<usize, DbError> {
        let now_i64 = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
        self.conn
            .execute(
                "UPDATE sessions SET status = 'detached', updated_ts_ms = ?1 WHERE status = 'running'",
                params![now_i64],
            )
            .map_err(|err| DbError::sqlite("reconcile stale running sessions", err))
    }

    /// Creates a new folder in `ptyd.db`.
    pub fn create_folder(
        &self,
        folder_id: &str,
        name: &str,
        sort_order: i64,
    ) -> Result<FolderRecord, DbError> {
        let folder_id = validate_non_empty_id(folder_id, "folder_id")?;
        let name = validate_display_name(name, "folder name")?;
        let now = now_unix_ms();
        let now_i64 = i64::try_from(now).unwrap_or(i64::MAX);

        let inserted = self.conn.execute(
            "INSERT INTO folders (folder_id, name, sort_order, created_ts_ms, updated_ts_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![folder_id, name, sort_order, now_i64, now_i64],
        );
        match inserted {
            Ok(_) => Ok(FolderRecord {
                folder_id,
                name,
                sort_order,
                created_ts_ms: now,
                updated_ts_ms: now,
            }),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(DbError::Conflict(format!(
                    "folder '{folder_id}' already exists"
                )))
            }
            Err(err) => Err(DbError::sqlite("insert folder", err)),
        }
    }

    /// Lists all folders ordered by `(sort_order ASC, created_ts_ms ASC, folder_id ASC)`.
    pub fn list_folders(&self) -> Result<Vec<FolderRecord>, DbError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT folder_id, name, sort_order, created_ts_ms, updated_ts_ms
                 FROM folders
                 ORDER BY sort_order ASC, created_ts_ms ASC, folder_id ASC",
            )
            .map_err(|err| DbError::sqlite("prepare list_folders", err))?;
        let rows = stmt
            .query_map([], row_to_folder)
            .map_err(|err| DbError::sqlite("query list_folders", err))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| DbError::sqlite("read folder row", err))?);
        }
        Ok(out)
    }

    /// Performs inline rename on an existing folder.
    pub fn rename_folder(&self, folder_id: &str, new_name: &str) -> Result<FolderRecord, DbError> {
        let folder_id = validate_non_empty_id(folder_id, "folder_id")?;
        let new_name = validate_display_name(new_name, "folder name")?;
        let now_i64 = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);

        let updated = self
            .conn
            .execute(
                "UPDATE folders SET name = ?1, updated_ts_ms = ?2 WHERE folder_id = ?3",
                params![new_name, now_i64, folder_id],
            )
            .map_err(|err| DbError::sqlite("rename folder", err))?;
        if updated == 0 {
            return Err(DbError::NotFound(format!("folder '{folder_id}' not found")));
        }

        self.get_folder(&folder_id)?
            .ok_or_else(|| DbError::NotFound(format!("folder '{folder_id}' not found")))
    }

    /// Fetches a single folder by ID.
    pub fn get_folder(&self, folder_id: &str) -> Result<Option<FolderRecord>, DbError> {
        self.conn
            .query_row(
                "SELECT folder_id, name, sort_order, created_ts_ms, updated_ts_ms
                 FROM folders WHERE folder_id = ?1",
                params![folder_id],
                row_to_folder,
            )
            .optional()
            .map_err(|err| DbError::sqlite("get folder", err))
    }

    /// Deletes a folder safely by **ungrouping** all sessions inside it (`folder_id = NULL`)
    /// inside an `IMMEDIATE` transaction — NEVER destroying or killing sessions.
    pub fn delete_folder_safe_ungroup(
        &mut self,
        folder_id: &str,
    ) -> Result<FolderDeleteReport, DbError> {
        let folder_id = validate_non_empty_id(folder_id, "folder_id")?;
        let now = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| DbError::sqlite("begin safe-ungroup delete_folder", err))?;

        let exists: Option<String> = tx
            .query_row(
                "SELECT folder_id FROM folders WHERE folder_id = ?1",
                params![folder_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| DbError::sqlite("check folder exists", err))?;
        if exists.is_none() {
            return Err(DbError::NotFound(format!("folder '{folder_id}' not found")));
        }

        let ungrouped_session_ids: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT session_id FROM sessions WHERE folder_id = ?1 ORDER BY session_id ASC",
                )
                .map_err(|err| DbError::sqlite("list folder sessions", err))?;
            let rows = stmt
                .query_map(params![folder_id], |row| row.get::<_, String>(0))
                .map_err(|err| DbError::sqlite("query folder sessions", err))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row.map_err(|err| DbError::sqlite("read session_id", err))?);
            }
            ids
        };

        tx.execute(
            "UPDATE sessions SET folder_id = NULL, updated_ts_ms = ?1 WHERE folder_id = ?2",
            params![now, folder_id],
        )
        .map_err(|err| DbError::sqlite("ungroup sessions before folder delete", err))?;

        tx.execute(
            "DELETE FROM folders WHERE folder_id = ?1",
            params![folder_id],
        )
        .map_err(|err| DbError::sqlite("delete folder", err))?;

        tx.commit()
            .map_err(|err| DbError::sqlite("commit safe-ungroup folder delete", err))?;

        Ok(FolderDeleteReport {
            folder_id,
            deleted: true,
            ungrouped_session_ids,
        })
    }

    /// Inserts a new persisted session record (binding trimmed/validated `session_id` & `folder_id`).
    pub fn create_session(&self, input: &NewSessionRecord) -> Result<SessionRecord, DbError> {
        let session_id = validate_non_empty_id(&input.session_id, "session_id")?;
        let title = validate_display_name(&input.title, "session title")?;
        let validated_folder = match input.folder_id.as_deref() {
            Some(fid) => {
                let fid_clean = validate_non_empty_id(fid, "folder_id")?;
                if self.get_folder(&fid_clean)?.is_none() {
                    return Err(DbError::NotFound(format!(
                        "folder '{fid_clean}' does not exist"
                    )));
                }
                Some(fid_clean)
            }
            None => None,
        };
        let now = now_unix_ms();
        let now_i64 = i64::try_from(now).unwrap_or(i64::MAX);
        let cols = input.cols.max(1);
        let rows = input.rows.max(1);

        let validated_agent_kind = match input.agent_kind.as_deref() {
            Some(raw_kind) => {
                let trimmed = raw_kind.trim();
                if owo_ctl::keychain::contains_raw_credential(trimmed) {
                    return Err(DbError::InvalidInput(
                        "raw credential material is forbidden in agent_kind".into(),
                    ));
                }
                Some(
                    owo_ctl::session_presets::validate_agent_kind(trimmed)
                        .map_err(|err| DbError::InvalidInput(err.to_string()))?,
                )
            }
            None => None,
        };
        let validated_bindings = validate_auth_bindings(&input.auth_bindings)?;
        let auth_bindings_json = if validated_bindings.is_empty() {
            None
        } else {
            Some(
                serde_json::to_string(&validated_bindings).map_err(|source| DbError::Json {
                    context: "serialize session auth_bindings".into(),
                    source,
                })?,
            )
        };

        let args_json = input
            .args
            .as_ref()
            .map(|a| {
                serde_json::to_string(a).map_err(|source| DbError::Json {
                    context: "serialize session args".into(),
                    source,
                })
            })
            .transpose()?;

        let session_role = normalize_session_role(&input.session_role)?;
        let context_key = normalize_optional_context_key(input.context_key.as_deref())?;
        if session_role == SESSION_ROLE_CONTEXTUAL && context_key.is_none() {
            return Err(DbError::InvalidInput(
                "contextual sessions require a non-empty context_key".into(),
            ));
        }
        if session_role == SESSION_ROLE_PRIMARY && context_key.is_some() {
            return Err(DbError::InvalidInput(
                "primary sessions must not carry a context_key".into(),
            ));
        }

        let inserted = self.conn.execute(
            "INSERT INTO sessions (
                session_id, title, folder_id, host_id, transport, command, cwd,
                cols, rows, provider, auth_profile, status, scrollback,
                created_ts_ms, updated_ts_ms, ssh_target, program, args_json,
                agent_kind, auth_bindings_json, session_role, context_key,
                context_agent, context_effort
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'running', x'', ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
            params![
                session_id,
                title,
                validated_folder,
                input.host_id,
                input.transport,
                input.command,
                input.cwd,
                i64::from(cols),
                i64::from(rows),
                input.provider,
                input.auth_profile,
                now_i64,
                now_i64,
                input.ssh_target,
                input.program,
                args_json,
                validated_agent_kind,
                auth_bindings_json,
                session_role,
                context_key,
                input.context_agent,
                input.context_effort
            ],
        );

        match inserted {
            Ok(_) => Ok(SessionRecord {
                session_id,
                title,
                folder_id: validated_folder,
                host_id: input.host_id.clone(),
                transport: input.transport.clone(),
                command: input.command.clone(),
                cwd: input.cwd.clone(),
                cols,
                rows,
                provider: input.provider.clone(),
                auth_profile: input.auth_profile.clone(),
                agent_kind: validated_agent_kind,
                auth_bindings: validated_bindings,
                ssh_target: input.ssh_target.clone(),
                program: input.program.clone(),
                args: input.args.clone(),
                status: "running".to_owned(),
                created_ts_ms: now,
                updated_ts_ms: now,
                session_role,
                context_key,
                context_agent: input.context_agent.clone(),
                context_effort: input.context_effort.clone(),
            }),
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY =>
            {
                Err(DbError::NotFound("referenced folder does not exist".into()))
            }
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Err(DbError::Conflict(format!(
                    "session '{session_id}' already exists"
                )))
            }
            Err(err) => Err(DbError::sqlite("insert session", err)),
        }
    }

    /// Fetches a session by ID.
    pub fn get_session(&self, session_id: &str) -> Result<Option<SessionRecord>, DbError> {
        self.conn
            .query_row(
                "SELECT session_id, title, folder_id, host_id, transport, command, cwd,
                        cols, rows, provider, auth_profile, status, created_ts_ms, updated_ts_ms,
                        ssh_target, program, args_json, agent_kind, auth_bindings_json,
                        session_role, context_key, context_agent, context_effort
                 FROM sessions WHERE session_id = ?1",
                params![session_id],
                row_to_session,
            )
            .optional()
            .map_err(|err| DbError::sqlite("get session", err))
    }

    /// Returns the live contextual session for `context_key`, if one is running.
    pub fn find_live_contextual_session(
        &self,
        context_key: &str,
    ) -> Result<Option<SessionRecord>, DbError> {
        let Some(key) = normalize_optional_context_key(Some(context_key))? else {
            return Ok(None);
        };
        self.conn
            .query_row(
                "SELECT session_id, title, folder_id, host_id, transport, command, cwd,
                        cols, rows, provider, auth_profile, status, created_ts_ms, updated_ts_ms,
                        ssh_target, program, args_json, agent_kind, auth_bindings_json,
                        session_role, context_key, context_agent, context_effort
                 FROM sessions
                 WHERE context_key = ?1 AND session_role = 'contextual' AND status = 'running'
                 LIMIT 1",
                params![key],
                row_to_session,
            )
            .optional()
            .map_err(|err| DbError::sqlite("find live contextual session", err))
    }

    /// Promotes a contextual session to `primary` without changing its PTY identity.
    pub fn promote_session(&self, session_id: &str) -> Result<SessionRecord, DbError> {
        let current = self
            .get_session(session_id)?
            .ok_or_else(|| DbError::NotFound(format!("session '{session_id}' not found")))?;
        if current.session_role == SESSION_ROLE_PRIMARY {
            return Ok(current);
        }
        let now = now_unix_ms();
        let now_i64 = i64::try_from(now).unwrap_or(i64::MAX);
        self.conn
            .execute(
                "UPDATE sessions
                 SET session_role = 'primary', context_key = NULL, updated_ts_ms = ?2
                 WHERE session_id = ?1",
                params![session_id, now_i64],
            )
            .map_err(|err| DbError::sqlite("promote session", err))?;
        self.get_session(session_id)?
            .ok_or_else(|| DbError::NotFound(format!("session '{session_id}' not found")))
    }

    /// Lists all persisted sessions ordered by `(created_ts_ms ASC, session_id ASC)`.
    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>, DbError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, title, folder_id, host_id, transport, command, cwd,
                        cols, rows, provider, auth_profile, status, created_ts_ms, updated_ts_ms,
                        ssh_target, program, args_json, agent_kind, auth_bindings_json,
                        session_role, context_key, context_agent, context_effort
                 FROM sessions
                 ORDER BY created_ts_ms ASC, session_id ASC",
            )
            .map_err(|err| DbError::sqlite("prepare list_sessions", err))?;
        let rows = stmt
            .query_map([], row_to_session)
            .map_err(|err| DbError::sqlite("query list_sessions", err))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| DbError::sqlite("read session row", err))?);
        }
        Ok(out)
    }

    /// Lists all persisted sessions together with `length(scrollback)` (zero BLOB copying).
    pub fn list_sessions_with_scrollback_len(&self) -> Result<Vec<(SessionRecord, usize)>, DbError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT session_id, title, folder_id, host_id, transport, command, cwd,
                        cols, rows, provider, auth_profile, status, created_ts_ms, updated_ts_ms,
                        ssh_target, program, args_json, agent_kind, auth_bindings_json,
                        session_role, context_key, context_agent, context_effort, length(scrollback)
                 FROM sessions
                 ORDER BY created_ts_ms ASC, session_id ASC",
            )
            .map_err(|err| DbError::sqlite("prepare list_sessions_with_scrollback_len", err))?;
        let rows = stmt
            .query_map([], |row| {
                let rec = row_to_session(row)?;
                let len_raw: i64 = row.get(23)?;
                Ok((rec, usize::try_from(len_raw).unwrap_or(0)))
            })
            .map_err(|err| DbError::sqlite("query list_sessions_with_scrollback_len", err))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|err| DbError::sqlite("read session+len row", err))?);
        }
        Ok(out)
    }

    /// Returns `length(scrollback)` for a single session without copying the BLOB into RAM.
    pub fn session_scrollback_len(&self, session_id: &str) -> Result<Option<usize>, DbError> {
        let raw: Option<i64> = self
            .conn
            .query_row(
                "SELECT length(scrollback) FROM sessions WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| DbError::sqlite("query session scrollback len", err))?;
        Ok(raw.map(|n| usize::try_from(n).unwrap_or(0)))
    }

    /// Performs inline rename on an existing session.
    pub fn rename_session(
        &self,
        session_id: &str,
        new_title: &str,
    ) -> Result<SessionRecord, DbError> {
        let session_id = validate_non_empty_id(session_id, "session_id")?;
        let new_title = validate_display_name(new_title, "session title")?;
        let now_i64 = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);

        let updated = self
            .conn
            .execute(
                "UPDATE sessions SET title = ?1, updated_ts_ms = ?2 WHERE session_id = ?3",
                params![new_title, now_i64, session_id],
            )
            .map_err(|err| DbError::sqlite("rename session", err))?;
        if updated == 0 {
            return Err(DbError::NotFound(format!(
                "session '{session_id}' not found"
            )));
        }
        self.get_session(&session_id)?
            .ok_or_else(|| DbError::NotFound(format!("session '{session_id}' not found")))
    }

    /// Moves a session into `folder_id` (or ungroups it when `None`).
    pub fn move_session_to_folder(
        &self,
        session_id: &str,
        folder_id: Option<&str>,
    ) -> Result<SessionRecord, DbError> {
        let session_id = validate_non_empty_id(session_id, "session_id")?;
        let validated_folder = match folder_id {
            Some(fid) => {
                let clean = validate_non_empty_id(fid, "folder_id")?;
                if self.get_folder(&clean)?.is_none() {
                    return Err(DbError::NotFound(format!(
                        "folder '{clean}' does not exist"
                    )));
                }
                Some(clean)
            }
            None => None,
        };
        let now_i64 = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
        let updated = self
            .conn
            .execute(
                "UPDATE sessions SET folder_id = ?1, updated_ts_ms = ?2 WHERE session_id = ?3",
                params![validated_folder, now_i64, session_id],
            )
            .map_err(|err| DbError::sqlite("move session to folder", err))?;
        if updated == 0 {
            return Err(DbError::NotFound(format!(
                "session '{session_id}' not found"
            )));
        }
        self.get_session(&session_id)?
            .ok_or_else(|| DbError::NotFound(format!("session '{session_id}' not found")))
    }

    /// Updates a session's persisted working directory (`cwd`) in `ptyd.db`.
    pub fn update_session_cwd(
        &self,
        session_id: &str,
        cwd: &str,
    ) -> Result<SessionRecord, DbError> {
        let session_id = validate_non_empty_id(session_id, "session_id")?;
        let _ = validate_clean_abs_cwd(cwd)?;
        let now_i64 = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
        let updated = self
            .conn
            .execute(
                "UPDATE sessions SET cwd = ?1, updated_ts_ms = ?2 WHERE session_id = ?3",
                params![cwd, now_i64, session_id],
            )
            .map_err(|err| DbError::sqlite("update session cwd", err))?;
        if updated == 0 {
            return Err(DbError::NotFound(format!(
                "session '{session_id}' not found"
            )));
        }
        self.get_session(&session_id)?
            .ok_or_else(|| DbError::NotFound(format!("session '{session_id}' not found")))
    }

    /// Updates persisted PTY dimensions.
    pub fn update_session_size(
        &self,
        session_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), DbError> {
        let now_i64 = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
        let updated = self
            .conn
            .execute(
                "UPDATE sessions SET cols = ?1, rows = ?2, updated_ts_ms = ?3 WHERE session_id = ?4",
                params![i64::from(cols.max(1)), i64::from(rows.max(1)), now_i64, session_id],
            )
            .map_err(|err| DbError::sqlite("update session size", err))?;
        if updated == 0 {
            return Err(DbError::NotFound(format!(
                "session '{session_id}' not found"
            )));
        }
        Ok(())
    }

    /// Persists a batch of coalesced `(session_id, cols, rows)` updates in a single
    /// `IMMEDIATE` transaction so debounced resize flushes pay at most one `F_FULLFSYNC`.
    /// Sessions already closed/deleted before flush are skipped cleanly.
    pub fn update_session_sizes_batch(
        &mut self,
        updates: &[(String, u16, u16)],
    ) -> Result<usize, DbError> {
        if updates.is_empty() {
            return Ok(0);
        }
        let now_i64 = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| DbError::sqlite("begin update_session_sizes_batch", err))?;
        let mut updated_total = 0usize;
        {
            let mut stmt = tx
                .prepare(
                    "UPDATE sessions SET cols = ?1, rows = ?2, updated_ts_ms = ?3 WHERE session_id = ?4",
                )
                .map_err(|err| DbError::sqlite("prepare update_session_sizes_batch", err))?;
            for (session_id, cols, rows) in updates {
                let n = stmt
                    .execute(params![
                        i64::from((*cols).max(1)),
                        i64::from((*rows).max(1)),
                        now_i64,
                        session_id
                    ])
                    .map_err(|err| DbError::sqlite("execute update_session_sizes_batch", err))?;
                updated_total = updated_total.saturating_add(n);
            }
        }
        tx.commit()
            .map_err(|err| DbError::sqlite("commit update_session_sizes_batch", err))?;
        Ok(updated_total)
    }

    /// Updates a session's status (`running` | `exited` | `detached`).
    pub fn update_session_status(&self, session_id: &str, status: &str) -> Result<(), DbError> {
        validate_session_status(status)?;
        let now_i64 = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
        let updated = self
            .conn
            .execute(
                "UPDATE sessions SET status = ?1, updated_ts_ms = ?2 WHERE session_id = ?3",
                params![status, now_i64, session_id],
            )
            .map_err(|err| DbError::sqlite("update session status", err))?;
        if updated == 0 {
            return Err(DbError::NotFound(format!(
                "session '{session_id}' not found"
            )));
        }
        Ok(())
    }

    /// Updates a session's active auth profile metadata.
    pub fn update_session_auth_profile(
        &self,
        session_id: &str,
        auth_profile: Option<&str>,
    ) -> Result<(), DbError> {
        let now_i64 = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
        let updated = self
            .conn
            .execute(
                "UPDATE sessions SET auth_profile = ?1, updated_ts_ms = ?2 WHERE session_id = ?3",
                params![auth_profile, now_i64, session_id],
            )
            .map_err(|err| DbError::sqlite("update session auth_profile", err))?;
        if updated == 0 {
            return Err(DbError::NotFound(format!(
                "session '{session_id}' not found"
            )));
        }
        Ok(())
    }

    /// Updates a session's decoupled `auth_bindings_json` metadata (zero raw secrets).
    pub fn update_session_auth_bindings(
        &self,
        session_id: &str,
        bindings: &[AuthBinding],
    ) -> Result<(), DbError> {
        let validated = validate_auth_bindings(bindings)?;
        let encoded = if validated.is_empty() {
            None
        } else {
            Some(
                serde_json::to_string(&validated).map_err(|source| DbError::Json {
                    context: "serialize session auth_bindings".into(),
                    source,
                })?,
            )
        };
        let now_i64 = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
        let updated = self
            .conn
            .execute(
                "UPDATE sessions SET auth_bindings_json = ?1, updated_ts_ms = ?2 WHERE session_id = ?3",
                params![encoded, now_i64, session_id],
            )
            .map_err(|err| DbError::sqlite("update session auth_bindings", err))?;
        if updated == 0 {
            return Err(DbError::NotFound(format!(
                "session '{session_id}' not found"
            )));
        }
        Ok(())
    }

    /// Persists a bounded scrollback snapshot (`<= 4 MiB`) for a session.
    pub fn save_session_scrollback(
        &self,
        session_id: &str,
        scrollback: &[u8],
    ) -> Result<(), DbError> {
        if scrollback.len() > DEFAULT_MAX_RING_BYTES {
            return Err(DbError::InvalidInput(format!(
                "scrollback snapshot ({} B) exceeds 4 MiB limit ({DEFAULT_MAX_RING_BYTES} B)",
                scrollback.len()
            )));
        }
        let now_i64 = i64::try_from(now_unix_ms()).unwrap_or(i64::MAX);
        let updated = self
            .conn
            .execute(
                "UPDATE sessions SET scrollback = ?1, updated_ts_ms = ?2 WHERE session_id = ?3",
                params![scrollback, now_i64, session_id],
            )
            .map_err(|err| DbError::sqlite("save session scrollback", err))?;
        if updated == 0 {
            return Err(DbError::NotFound(format!(
                "session '{session_id}' not found"
            )));
        }
        Ok(())
    }

    /// Loads persisted scrollback bytes for a session.
    pub fn load_session_scrollback(&self, session_id: &str) -> Result<Option<Vec<u8>>, DbError> {
        self.conn
            .query_row(
                "SELECT scrollback FROM sessions WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| DbError::sqlite("load session scrollback", err))
    }

    /// Deletes a session record from `ptyd.db`.
    pub fn delete_session(&self, session_id: &str) -> Result<bool, DbError> {
        let deleted = self
            .conn
            .execute(
                "DELETE FROM sessions WHERE session_id = ?1",
                params![session_id],
            )
            .map_err(|err| DbError::sqlite("delete session", err))?;
        Ok(deleted > 0)
    }

    /// Looks up a cached remote artifact by composite key `(host_id, sha256)`.
    pub fn get_cached_artifact(
        &self,
        host_id: &str,
        sha256: &str,
    ) -> Result<Option<CachedArtifactRecord>, DbError> {
        self.conn
            .query_row(
                "SELECT host_id, sha256, artifact_id, remote_path, local_path, mime_type,
                        byte_len, cached_ts_ms
                 FROM artifact_cache WHERE host_id = ?1 AND sha256 = ?2",
                params![host_id, sha256],
                |row| {
                    let byte_len: i64 = row.get(6)?;
                    let cached_ts: i64 = row.get(7)?;
                    Ok(CachedArtifactRecord {
                        host_id: row.get(0)?,
                        sha256: row.get(1)?,
                        artifact_id: row.get(2)?,
                        remote_path: row.get(3)?,
                        local_path: row.get(4)?,
                        mime_type: row.get(5)?,
                        byte_len: u64::try_from(byte_len).unwrap_or(0),
                        cached_ts_ms: u64::try_from(cached_ts).unwrap_or(0),
                    })
                },
            )
            .optional()
            .map_err(|err| DbError::sqlite("get cached artifact", err))
    }

    /// Inserts or replaces a `(host_id, sha256)` cached artifact record.
    pub fn put_cached_artifact(&self, record: &CachedArtifactRecord) -> Result<(), DbError> {
        let byte_len = i64::try_from(record.byte_len).unwrap_or(i64::MAX);
        let cached_ts = i64::try_from(record.cached_ts_ms).unwrap_or(i64::MAX);
        self.conn
            .execute(
                "INSERT INTO artifact_cache (
                    host_id, sha256, artifact_id, remote_path, local_path, mime_type,
                    byte_len, cached_ts_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(host_id, sha256) DO UPDATE SET
                    artifact_id = excluded.artifact_id,
                    remote_path = excluded.remote_path,
                    local_path = excluded.local_path,
                    mime_type = excluded.mime_type,
                    byte_len = excluded.byte_len,
                    cached_ts_ms = excluded.cached_ts_ms",
                params![
                    record.host_id,
                    record.sha256,
                    record.artifact_id,
                    record.remote_path,
                    record.local_path,
                    record.mime_type,
                    byte_len,
                    cached_ts
                ],
            )
            .map_err(|err| DbError::sqlite("put cached artifact", err))?;
        Ok(())
    }
}

fn row_to_folder(row: &rusqlite::Row<'_>) -> rusqlite::Result<FolderRecord> {
    let created: i64 = row.get(3)?;
    let updated: i64 = row.get(4)?;
    Ok(FolderRecord {
        folder_id: row.get(0)?,
        name: row.get(1)?,
        sort_order: row.get(2)?,
        created_ts_ms: u64::try_from(created).unwrap_or(0),
        updated_ts_ms: u64::try_from(updated).unwrap_or(0),
    })
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    let cols_raw: i64 = row.get(7)?;
    let rows_raw: i64 = row.get(8)?;
    let created: i64 = row.get(12)?;
    let updated: i64 = row.get(13)?;
    let ssh_target: Option<String> = row.get(14)?;
    let program: Option<String> = row.get(15)?;
    let args_json: Option<String> = row.get(16)?;
    let agent_kind: Option<String> = row.get(17)?;
    let auth_bindings_json: Option<String> = row.get(18)?;
    let args = args_json.and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok());
    let auth_bindings = auth_bindings_json
        .and_then(|raw| serde_json::from_str::<Vec<AuthBinding>>(&raw).ok())
        .unwrap_or_default();
    Ok(SessionRecord {
        session_id: row.get(0)?,
        title: row.get(1)?,
        folder_id: row.get(2)?,
        host_id: row.get(3)?,
        transport: row.get(4)?,
        command: row.get(5)?,
        cwd: row.get(6)?,
        cols: u16::try_from(cols_raw).unwrap_or(80),
        rows: u16::try_from(rows_raw).unwrap_or(24),
        provider: row.get(9)?,
        auth_profile: row.get(10)?,
        agent_kind,
        auth_bindings,
        ssh_target,
        program,
        args,
        status: row.get(11)?,
        created_ts_ms: u64::try_from(created).unwrap_or(0),
        updated_ts_ms: u64::try_from(updated).unwrap_or(0),
        session_role: row
            .get::<_, Option<String>>(19)?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(default_session_role),
        context_key: row.get(20)?,
        context_agent: row.get(21)?,
        context_effort: row.get(22)?,
    })
}

fn normalize_session_role(raw: &str) -> Result<String, DbError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | SESSION_ROLE_PRIMARY => Ok(SESSION_ROLE_PRIMARY.to_owned()),
        SESSION_ROLE_CONTEXTUAL => Ok(SESSION_ROLE_CONTEXTUAL.to_owned()),
        other => Err(DbError::InvalidInput(format!(
            "session_role must be 'primary' or 'contextual', got '{other}'"
        ))),
    }
}

fn normalize_optional_context_key(raw: Option<&str>) -> Result<Option<String>, DbError> {
    let Some(value) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if value.len() > 128
        || value.bytes().any(|b| b < 0x20 || b == 0x7f)
        || value.contains("..")
    {
        return Err(DbError::InvalidInput(
            "context_key must be 1..=128 non-control characters without '..'".into(),
        ));
    }
    Ok(Some(value.to_owned()))
}

/// Validates that `cwd` is a non-empty, bounded, control-free absolute path without `..`.
pub(crate) fn validate_clean_abs_cwd(cwd: &str) -> Result<&Path, DbError> {
    let path = Path::new(cwd);
    if cwd.is_empty()
        || cwd.len() > 4096
        || cwd.bytes().any(|b| b < 0x20 || b == 0x7f)
        || !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(DbError::InvalidInput(
            "cwd must be a clean absolute directory path".to_owned(),
        ));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn default_ssh_control_dir_with_uses_darwin_tmp_and_falls_back_cleanly(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let base = PathBuf::from(format!("/tmp/oc150u-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base)?;
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700))?;

        let ctl_dir = ensure_hardened_dir(&default_ssh_control_dir_with(Some(&base)))?;
        assert_eq!(ctl_dir, base.join("owo-ctl"));
        let meta = fs::symlink_metadata(&ctl_dir)?;
        assert!(meta.is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        // Expanded %C socket path fits well inside macOS 103-byte SUN_LEN budget.
        assert!(
            crate::multibox::validate_control_path_str(&ctl_dir.join("%C")).is_ok(),
            "default_ssh_control_dir/%C must fit under SUN_LEN"
        );

        let fallback = std::env::temp_dir().join("owo-ctl");
        assert_eq!(default_ssh_control_dir_with(None), fallback);
        assert_eq!(default_ssh_control_dir_with(Some(Path::new(""))), fallback);
        assert_eq!(
            default_ssh_control_dir_with(Some(Path::new("relative/tmp"))),
            fallback
        );

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn update_session_sizes_batch_commits_existing_and_skips_deleted(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let base = PathBuf::from(format!("/tmp/oc345-batch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base)?;
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700))?;
        let db_path = base.join("ptyd.db");
        let (mut store, _) = PtydStore::open(&db_path)?;

        assert_eq!(store.update_session_sizes_batch(&[])?, 0);

        for sid in ["s1", "s2"] {
            let _ = store.create_session(&NewSessionRecord {
                session_id: sid.to_owned(),
                title: sid.to_owned(),
                folder_id: None,
                host_id: "local".to_owned(),
                transport: "local".to_owned(),
                command: "/bin/sh".to_owned(),
                cwd: None,
                cols: 80,
                rows: 24,
                provider: None,
                auth_profile: None,
                agent_kind: None,
                auth_bindings: Vec::new(),
                ssh_target: None,
                program: Some("/bin/sh".to_owned()),
                args: Some(Vec::new()),
                session_role: SESSION_ROLE_PRIMARY.to_owned(),
                context_key: None,
                context_agent: None,
                context_effort: None,
            })?;
        }

        let updated = store.update_session_sizes_batch(&[
            ("s1".to_owned(), 132, 42),
            ("missing".to_owned(), 100, 30),
            ("s2".to_owned(), 0, 0),
        ])?;
        assert_eq!(updated, 2);

        let s1 = store.get_session("s1")?.ok_or("s1 missing")?;
        assert_eq!((s1.cols, s1.rows), (132, 42));
        let s2 = store.get_session("s2")?.ok_or("s2 missing")?;
        assert_eq!((s2.cols, s2.rows), (1, 1));

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }

    #[test]
    fn update_session_cwd_persists_and_rejects_invalid_paths(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let base = PathBuf::from(format!("/tmp/oc375-cwd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base)?;
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700))?;
        let (store, _) = PtydStore::open(&base.join("ptyd.db"))?;
        let _ = store.create_session(&NewSessionRecord {
            session_id: "s1".to_owned(),
            title: "s1".to_owned(),
            folder_id: None,
            host_id: "local".to_owned(),
            transport: "local".to_owned(),
            command: "/bin/sh".to_owned(),
            cwd: Some("/".to_owned()),
            cols: 80,
            rows: 24,
            provider: None,
            auth_profile: None,
            agent_kind: None,
            auth_bindings: Vec::new(),
            ssh_target: None,
            program: Some("/bin/sh".to_owned()),
            args: Some(Vec::new()),
            session_role: SESSION_ROLE_PRIMARY.to_owned(),
            context_key: None,
            context_agent: None,
            context_effort: None,
        })?;

        let updated = store.update_session_cwd("s1", "/tmp")?;
        assert_eq!(updated.cwd.as_deref(), Some("/tmp"));
        assert_eq!(
            store.get_session("s1")?.and_then(|s| s.cwd).as_deref(),
            Some("/tmp")
        );

        assert!(store.update_session_cwd("s1", "relative/path").is_err());
        assert!(store.update_session_cwd("s1", "/tmp/../etc").is_err());
        assert!(store.update_session_cwd("missing", "/tmp").is_err());

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}
