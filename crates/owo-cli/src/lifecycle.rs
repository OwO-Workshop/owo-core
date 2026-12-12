//! Atomic `owo update --from-dir` (`<= 5s` `health.get` + auto-rollback) and offline
//! `owo rollback` with direct SQLite header `[60..64]` inspection (`CHARTER.md` §§7, 10.3).
//!
//! Zero `rusqlite` dependency: SQLite `PRAGMA user_version` is read directly from file header
//! bytes `[60..64]` (big-endian `u32`) via `std::fs::File` with `O_NOFOLLOW`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use owo_ctl::{Clock, CtlError, ErrorCode, PeerAuthPolicy, UptimeClock, resolve_socket_path};
use serde_json::{Map, Value, json};

use crate::doctor_backup::discover_component_dbs;
use crate::rpc_client::{RpcClient, RpcError};
use crate::{
    ELOOP_ERRNO, O_NOFOLLOW, TempFileGuard, append_suffix, check_no_symlink_components_under,
    check_not_symlink, ensure_dir_0700, io_err, now_unix_ms, open_regular_nofollow,
    reject_traversal, remove_sqlite_sidecars, resolve_owo_home, unique_tmp_path,
    validate_safe_filename, write_atomic_0600, write_pretty_json,
};

/// SQLite 3 file header magic bytes (`[0..16]`).
pub const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Byte offset of big-endian `u32` `PRAGMA user_version` in the SQLite 3 file header.
pub const SQLITE_USER_VERSION_OFFSET: usize = 60;

/// Minimum SQLite 3 header length required to verify magic and read `user_version` (`[60..64]`).
pub const SQLITE_HEADER_MIN_LEN: usize = 64;

/// Version ledger filename written beside managed SQLite databases by `owod` and components.
pub const DB_VERSIONS_FILENAME: &str = "db-versions.json";

/// Maximum `db-versions.json` file size accepted (`64 KiB`).
const MAX_DB_VERSIONS_BYTES: u64 = 64 * 1024;

/// Default and maximum post-update `health.get` verification deadline (`5_000 ms`, `<= 5s`).
pub const DEFAULT_UPDATE_HEALTH_TIMEOUT_MS: u64 = 5_000;
pub const MAX_UPDATE_HEALTH_TIMEOUT_MS: u64 = 5_000;

/// Default poll interval while awaiting `health.get` readiness (`100 ms`).
pub const DEFAULT_HEALTH_POLL_INTERVAL_MS: u64 = 100;

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Result of a single post-update `health.get` probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthProbe {
    Healthy { detail: Value },
    Pending { reason: String },
    Unhealthy { reason: String },
}

/// Injectable health verification seam for `owo update --from-dir`.
pub trait HealthChecker {
    fn check_health(&mut self, remaining_timeout: Duration) -> Result<HealthProbe, RpcError>;
}

/// Live `owod.sock` health verifier invoking `health.get` (or `service.health` fallback).
#[derive(Debug, Clone)]
pub struct SocketHealthChecker {
    socket_path: PathBuf,
    policy: PeerAuthPolicy,
}

impl SocketHealthChecker {
    /// Creates a health checker dialing `socket_path` with default fail-closed peer auth.
    #[must_use]
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            policy: PeerAuthPolicy::default(),
        }
    }

    /// Creates a health checker with an explicit [`PeerAuthPolicy`].
    #[must_use]
    pub fn new_with_policy(socket_path: PathBuf, policy: PeerAuthPolicy) -> Self {
        Self {
            socket_path,
            policy,
        }
    }

    /// Classifies a `health.get` / `service.health` JSON response object into a [`HealthProbe`].
    ///
    /// Supports both `owod`'s `HubHealthSnapshot` (`draining`, `boot_reconciling`) and
    /// `owo-ctl`'s `HealthGetResult` (`daemon_status`).
    #[must_use]
    pub fn classify_health_response(raw: &Map<String, Value>) -> HealthProbe {
        if let Some(status) = raw.get("daemon_status").and_then(Value::as_str) {
            return match status {
                "healthy" | "degraded" => HealthProbe::Healthy {
                    detail: Value::Object(raw.clone()),
                },
                "starting" => HealthProbe::Pending {
                    reason: "daemon_status is starting".to_owned(),
                },
                other => HealthProbe::Unhealthy {
                    reason: format!("daemon_status reported '{other}'"),
                },
            };
        }

        if raw.get("draining").and_then(Value::as_bool) == Some(true) {
            return HealthProbe::Unhealthy {
                reason: "owod reported draining=true".to_owned(),
            };
        }
        if raw.get("boot_reconciling").and_then(Value::as_bool) == Some(true) {
            return HealthProbe::Pending {
                reason: "owod is still in boot_reconciling window".to_owned(),
            };
        }
        if raw.contains_key("service") || raw.contains_key("hub_epoch") {
            return HealthProbe::Healthy {
                detail: Value::Object(raw.clone()),
            };
        }

        HealthProbe::Unhealthy {
            reason: "unrecognized health.get response payload".to_owned(),
        }
    }
}

impl HealthChecker for SocketHealthChecker {
    fn check_health(&mut self, remaining_timeout: Duration) -> Result<HealthProbe, RpcError> {
        let timeout = remaining_timeout.clamp(Duration::from_millis(50), Duration::from_secs(5));
        let mut rpc = match RpcClient::connect_with_policy(&self.socket_path, timeout, &self.policy)
        {
            Ok(client) => client,
            Err(RpcError::Ctl(CtlError::Io { source, .. })) => {
                return Ok(HealthProbe::Pending {
                    reason: format!("connecting to owod.sock: {source}"),
                });
            }
            Err(err) => {
                return Ok(HealthProbe::Unhealthy {
                    reason: format!("handshake failed: {err}"),
                });
            }
        };

        let raw = match rpc.call_raw("health.get", Map::new()) {
            Ok(map) => map,
            Err(RpcError::Ctl(CtlError::Remote(ref err)))
                if err.code == ErrorCode::MethodNotFound =>
            {
                match rpc.call_raw("service.health", Map::new()) {
                    Ok(map) => map,
                    Err(e) => {
                        return Ok(HealthProbe::Unhealthy {
                            reason: format!("service.health failed: {e}"),
                        });
                    }
                }
            }
            Err(RpcError::Ctl(CtlError::Io { source, .. })) => {
                return Ok(HealthProbe::Pending {
                    reason: format!("health.get I/O interrupted: {source}"),
                });
            }
            Err(err) => {
                return Ok(HealthProbe::Unhealthy {
                    reason: format!("health.get failed: {err}"),
                });
            }
        };

        Ok(Self::classify_health_response(&raw))
    }
}

/// Injectable monotonic clock and sleep seam for deterministic update timeout tests.
pub trait PollClock {
    fn now_ms(&self) -> u64;
    fn sleep_ms(&mut self, ms: u64);
}

/// Production poll clock backed by `owo_ctl::UptimeClock` (`CLOCK_UPTIME_RAW`).
#[derive(Debug, Default)]
pub struct SystemPollClock {
    clock: UptimeClock,
}

impl PollClock for SystemPollClock {
    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn sleep_ms(&mut self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

/// Parsed options for `owo update --from-dir <path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateOptions {
    pub from_dir: PathBuf,
    pub timeout_ms: u64,
    pub poll_interval_ms: u64,
    pub release_id: Option<String>,
}

/// Structured report returned by [`execute_update_from_dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReport {
    pub ok: bool,
    pub release_id: String,
    pub current_link: PathBuf,
    pub previous_target: Option<PathBuf>,
    pub active_target: Option<PathBuf>,
    pub rolled_back: bool,
    pub elapsed_ms: u64,
    pub health_detail: Option<Value>,
    pub failure_reason: Option<String>,
}

impl UpdateReport {
    /// Serializes this update report to structured JSON.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        json!({
            "ok": self.ok,
            "release_id": self.release_id,
            "current_link": self.current_link.display().to_string(),
            "previous_target": self.previous_target.as_ref().map(|p| p.display().to_string()),
            "active_target": self.active_target.as_ref().map(|p| p.display().to_string()),
            "rolled_back": self.rolled_back,
            "elapsed_ms": self.elapsed_ms,
            "health_detail": self.health_detail,
            "failure_reason": self.failure_reason,
        })
    }
}

/// Ledger entry persisted in `<db_dir>/db-versions.json` (matching `owod::db_migrations`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbVersionRecord {
    pub user_version: u32,
    pub pre_migration_backup: Option<String>,
    pub updated_ts_ms: u64,
}

/// Per-database rollback outcome reported by [`execute_offline_rollback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbRollbackEntry {
    pub db_path: PathBuf,
    pub previous_header_version: u32,
    pub ledger_version: u32,
    pub restored_version: Option<u32>,
    pub backup_path: Option<PathBuf>,
    pub status: String,
}

/// Parsed options for offline `owo rollback`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackOptions {
    pub to_release: Option<String>,
    pub db_dir: Option<PathBuf>,
    pub dry_run: bool,
}

/// Structured report returned by [`execute_offline_rollback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackReport {
    pub ok: bool,
    pub dry_run: bool,
    pub release_previous: Option<PathBuf>,
    pub release_restored_to: Option<PathBuf>,
    pub databases: Vec<DbRollbackEntry>,
}

impl RollbackReport {
    /// Serializes this rollback report to structured JSON.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let dbs: Vec<Value> = self
            .databases
            .iter()
            .map(|entry| {
                json!({
                    "db_path": entry.db_path.display().to_string(),
                    "previous_header_version": entry.previous_header_version,
                    "ledger_version": entry.ledger_version,
                    "restored_version": entry.restored_version,
                    "backup_path": entry.backup_path.as_ref().map(|p| p.display().to_string()),
                    "status": entry.status,
                })
            })
            .collect();
        json!({
            "ok": self.ok,
            "dry_run": self.dry_run,
            "release_previous": self.release_previous.as_ref().map(|p| p.display().to_string()),
            "release_restored_to": self.release_restored_to.as_ref().map(|p| p.display().to_string()),
            "databases": dbs,
        })
    }
}

/// Reads `PRAGMA user_version` directly from SQLite 3 file header bytes `[60..64]` (big-endian
/// `u32`) via `std::fs::File` with `O_NOFOLLOW` and zero `rusqlite` dependency.
pub fn read_sqlite_header_user_version(path: &Path) -> Result<u32, RpcError> {
    reject_traversal(path, "SQLite database path")?;
    let mut file = open_regular_nofollow(path)?;
    let mut header = [0u8; SQLITE_HEADER_MIN_LEN];
    file.read_exact(&mut header).map_err(|err| {
        RpcError::Protocol(format!(
            "SQLite header on '{}' is truncated or unreadable (< {SQLITE_HEADER_MIN_LEN} bytes): {err}",
            path.display()
        ))
    })?;

    if &header[..SQLITE_MAGIC.len()] != SQLITE_MAGIC {
        return Err(RpcError::Protocol(format!(
            "invalid SQLite 3 magic header on '{}'",
            path.display()
        )));
    }

    let ver_bytes = [
        header[SQLITE_USER_VERSION_OFFSET],
        header[SQLITE_USER_VERSION_OFFSET + 1],
        header[SQLITE_USER_VERSION_OFFSET + 2],
        header[SQLITE_USER_VERSION_OFFSET + 3],
    ];
    Ok(u32::from_be_bytes(ver_bytes))
}

/// Reads and validates `<db_dir>/db-versions.json` with `O_NOFOLLOW` and bounded size.
pub fn read_db_versions_file(
    versions_path: &Path,
) -> Result<BTreeMap<String, DbVersionRecord>, RpcError> {
    reject_traversal(versions_path, "db-versions.json path")?;
    let file = open_regular_nofollow(versions_path)?;
    let mut buf = Vec::new();
    file.take(MAX_DB_VERSIONS_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| io_err(format!("read '{}'", versions_path.display()), err))?;
    if buf.len() as u64 > MAX_DB_VERSIONS_BYTES {
        return Err(RpcError::Protocol(format!(
            "'{}' exceeds {MAX_DB_VERSIONS_BYTES}-byte limit",
            versions_path.display()
        )));
    }

    let parsed: Value = serde_json::from_slice(&buf).map_err(|err| {
        RpcError::Protocol(format!(
            "invalid JSON in '{}': {err}",
            versions_path.display()
        ))
    })?;
    let Value::Object(map) = parsed else {
        return Err(RpcError::Protocol(format!(
            "'{}' must be a JSON object keyed by database filename",
            versions_path.display()
        )));
    };

    let mut out = BTreeMap::new();
    for (db_name, val) in map {
        let _ = validate_safe_filename(&db_name, "db-versions.json database key")?;
        let Value::Object(rec_obj) = val else {
            return Err(RpcError::Protocol(format!(
                "db-versions.json entry '{db_name}' must be an object"
            )));
        };
        let user_version_u64 = rec_obj
            .get("user_version")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                RpcError::Protocol(format!(
                    "db-versions.json entry '{db_name}' missing unsigned integer 'user_version'"
                ))
            })?;
        let user_version = u32::try_from(user_version_u64).map_err(|_| {
            RpcError::Protocol(format!(
                "db-versions.json entry '{db_name}' user_version {user_version_u64} exceeds u32"
            ))
        })?;
        let pre_migration_backup = match rec_obj.get("pre_migration_backup") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => {
                let _ = validate_safe_filename(name, "pre_migration_backup")?;
                Some(name.clone())
            }
            Some(_) => {
                return Err(RpcError::Protocol(format!(
                    "db-versions.json entry '{db_name}' pre_migration_backup must be string or null"
                )));
            }
        };
        let updated_ts_ms = rec_obj
            .get("updated_ts_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        out.insert(
            db_name,
            DbVersionRecord {
                user_version,
                pre_migration_backup,
                updated_ts_ms,
            },
        );
    }

    Ok(out)
}

/// Atomically writes `<db_dir>/db-versions.json` with `0600` permissions.
pub fn write_db_versions_file(
    versions_path: &Path,
    records: &BTreeMap<String, DbVersionRecord>,
) -> Result<(), RpcError> {
    let mut root = Map::new();
    for (db_name, rec) in records {
        let _ = validate_safe_filename(db_name, "db-versions.json database key")?;
        let mut obj = Map::new();
        obj.insert("user_version".to_owned(), Value::from(rec.user_version));
        if let Some(ref bak) = rec.pre_migration_backup {
            let _ = validate_safe_filename(bak, "pre_migration_backup")?;
            obj.insert("pre_migration_backup".to_owned(), Value::String(bak.clone()));
        }
        obj.insert("updated_ts_ms".to_owned(), Value::from(rec.updated_ts_ms));
        root.insert(db_name.clone(), Value::Object(obj));
    }
    let encoded = serde_json::to_vec_pretty(&Value::Object(root))
        .map_err(|err| RpcError::Protocol(format!("serialize db-versions.json: {err}")))?;
    write_atomic_0600(versions_path, &encoded, "db-versions")
}

/// Parses `owo update --from-dir <path> [--timeout-ms <1..=5000>] [--release-id <name>]`.
pub fn parse_update_args(args: &[String]) -> Result<UpdateOptions, RpcError> {
    let mut from_dir: Option<PathBuf> = None;
    let mut timeout_ms = DEFAULT_UPDATE_HEALTH_TIMEOUT_MS;
    let mut release_id: Option<String> = None;

    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--from-dir" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--from-dir requires a directory path".to_owned())
                })?;
                let path = PathBuf::from(raw);
                reject_traversal(&path, "--from-dir")?;
                from_dir = Some(path);
                idx += 2;
            }
            "--timeout-ms" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--timeout-ms requires an integer (1..=5000)".to_owned())
                })?;
                let parsed = raw.parse::<u64>().map_err(|_| {
                    RpcError::InvalidArgument(format!("invalid --timeout-ms value '{raw}'"))
                })?;
                if parsed == 0 || parsed > MAX_UPDATE_HEALTH_TIMEOUT_MS {
                    return Err(RpcError::InvalidArgument(format!(
                        "--timeout-ms must be between 1 and {MAX_UPDATE_HEALTH_TIMEOUT_MS} (got {parsed})"
                    )));
                }
                timeout_ms = parsed;
                idx += 2;
            }
            "--release-id" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--release-id requires a release name".to_owned())
                })?;
                let _ = validate_safe_filename(raw, "--release-id")?;
                release_id = Some(raw.clone());
                idx += 2;
            }
            other => {
                return Err(RpcError::InvalidArgument(format!(
                    "unknown update option '{other}' (usage: owo update --from-dir <path> [--timeout-ms 1..=5000])"
                )));
            }
        }
    }

    let from_dir = from_dir.ok_or_else(|| {
        RpcError::InvalidArgument(
            "usage: owo update --from-dir <path> [--timeout-ms 1..=5000]".to_owned(),
        )
    })?;

    Ok(UpdateOptions {
        from_dir,
        timeout_ms,
        poll_interval_ms: DEFAULT_HEALTH_POLL_INTERVAL_MS,
        release_id,
    })
}

/// Atomically stages `opts.from_dir` into `$OWO_HOME/global/releases/<release_id>`, atomically
/// swaps `releases/current`, verifies `health.get` within `<= 5s`, and automatically rolls back
/// `releases/current` on failure or timeout.
pub fn execute_update_from_dir(
    owo_home: &Path,
    opts: &UpdateOptions,
    health: &mut dyn HealthChecker,
    clock: &mut dyn PollClock,
) -> Result<UpdateReport, RpcError> {
    if opts.timeout_ms == 0 || opts.timeout_ms > MAX_UPDATE_HEALTH_TIMEOUT_MS {
        return Err(RpcError::InvalidArgument(format!(
            "update health timeout must be in 1..={MAX_UPDATE_HEALTH_TIMEOUT_MS} ms"
        )));
    }
    reject_traversal(owo_home, "OWO_HOME")?;
    reject_traversal(&opts.from_dir, "--from-dir")?;

    let Some(src_meta) = check_not_symlink(&opts.from_dir)? else {
        return Err(RpcError::InvalidArgument(format!(
            "--from-dir '{}' does not exist",
            opts.from_dir.display()
        )));
    };
    if !src_meta.is_dir() {
        return Err(RpcError::InvalidArgument(format!(
            "--from-dir '{}' is not a directory",
            opts.from_dir.display()
        )));
    }

    let releases_dir = owo_home.join("global").join("releases");
    check_no_symlink_components_under(owo_home, &releases_dir)?;
    ensure_dir_0700(&releases_dir)?;

    let current_link = releases_dir.join("current");
    let previous_target = read_release_symlink_or_reject_non_symlink(&current_link)?;

    let release_id = match &opts.release_id {
        Some(explicit) => {
            let _ = validate_safe_filename(explicit, "release_id")?;
            if explicit.starts_with('.') || explicit == "current" {
                return Err(RpcError::InvalidArgument(format!(
                    "release_id '{explicit}' is reserved"
                )));
            }
            explicit.clone()
        }
        None => {
            let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
            format!("release-{}-{seq}", now_unix_ms())
        }
    };
    let final_release_dir = releases_dir.join(&release_id);
    if check_not_symlink(&final_release_dir)?.is_some() {
        return Err(RpcError::InvalidArgument(format!(
            "release directory '{}' already exists",
            final_release_dir.display()
        )));
    }

    // Stage into a unique hidden 0700 directory inside releases/ before committing.
    let stage_seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging_path = releases_dir.join(format!(".staging.{}.{stage_seq}", std::process::id()));
    let mut staging_guard = TempDirGuard::new(staging_path);
    DirBuilder::new()
        .mode(0o700)
        .create(staging_guard.path())
        .map_err(|err| io_err(format!("create staging dir '{}'", staging_guard.path().display()), err))?;

    let copied_files = copy_dir_tree_hardened(&opts.from_dir, staging_guard.path())?;
    if copied_files == 0 {
        return Err(RpcError::InvalidArgument(format!(
            "--from-dir '{}' contains zero regular files to install",
            opts.from_dir.display()
        )));
    }

    fs::rename(staging_guard.path(), &final_release_dir).map_err(|err| {
        io_err(
            format!(
                "commit staged release '{}' -> '{}'",
                staging_guard.path().display(),
                final_release_dir.display()
            ),
            err,
        )
    })?;
    staging_guard.disarm();

    // Atomically swap releases/current -> <release_id>.
    atomic_swap_symlink(&releases_dir, &current_link, Path::new(&release_id))?;

    // Verify health.get within <= opts.timeout_ms (<= 5s); auto-rollback on any failure.
    let start_ms = clock.now_ms();
    let poll_step = opts.poll_interval_ms.max(1);
    let mut failure_reason: Option<String> = None;
    let mut health_detail: Option<Value> = None;

    loop {
        let elapsed = clock.now_ms().saturating_sub(start_ms);
        let remaining = opts.timeout_ms.saturating_sub(elapsed).max(1);
        match health.check_health(Duration::from_millis(remaining)) {
            Ok(HealthProbe::Healthy { detail }) => {
                health_detail = Some(detail);
                break;
            }
            Ok(HealthProbe::Unhealthy { reason }) => {
                failure_reason = Some(reason);
                break;
            }
            Ok(HealthProbe::Pending { reason }) => {
                let now_elapsed = clock.now_ms().saturating_sub(start_ms);
                if now_elapsed >= opts.timeout_ms {
                    failure_reason = Some(format!(
                        "health.get timed out after {now_elapsed}ms (limit {}ms): {reason}",
                        opts.timeout_ms
                    ));
                    break;
                }
                let sleep_for = poll_step.min(opts.timeout_ms.saturating_sub(now_elapsed));
                clock.sleep_ms(sleep_for.max(1));
            }
            Err(err) => {
                failure_reason = Some(format!("health.get check errored: {err}"));
                break;
            }
        }
    }

    let elapsed_ms = clock.now_ms().saturating_sub(start_ms);
    if let Some(reason) = failure_reason {
        // Automatic rollback of releases/current.
        match &previous_target {
            Some(prev) => atomic_swap_symlink(&releases_dir, &current_link, prev)?,
            None => {
                if fs::symlink_metadata(&current_link).is_ok() {
                    fs::remove_file(&current_link).map_err(|err| {
                        io_err(
                            format!("remove failed current symlink '{}'", current_link.display()),
                            err,
                        )
                    })?;
                }
            }
        }
        return Ok(UpdateReport {
            ok: false,
            release_id,
            current_link,
            active_target: previous_target.clone(),
            previous_target,
            rolled_back: true,
            elapsed_ms,
            health_detail: None,
            failure_reason: Some(reason),
        });
    }

    Ok(UpdateReport {
        ok: true,
        release_id: release_id.clone(),
        current_link,
        previous_target,
        active_target: Some(PathBuf::from(release_id)),
        rolled_back: false,
        elapsed_ms,
        health_detail,
        failure_reason: None,
    })
}

/// Parses `owo rollback [--to-release <id>] [--db-dir <dir>] [--dry-run]`.
pub fn parse_rollback_args(args: &[String]) -> Result<RollbackOptions, RpcError> {
    let mut to_release = None;
    let mut db_dir = None;
    let mut dry_run = false;

    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--dry-run" => {
                dry_run = true;
                idx += 1;
            }
            "--to-release" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--to-release requires a release name".to_owned())
                })?;
                let _ = validate_safe_filename(raw, "--to-release")?;
                to_release = Some(raw.clone());
                idx += 2;
            }
            "--db-dir" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--db-dir requires a directory path".to_owned())
                })?;
                let p = PathBuf::from(raw);
                reject_traversal(&p, "--db-dir")?;
                db_dir = Some(p);
                idx += 2;
            }
            other => {
                return Err(RpcError::InvalidArgument(format!(
                    "unknown rollback option '{other}' (usage: owo rollback [--to-release <id>] [--db-dir <dir>] [--dry-run])"
                )));
            }
        }
    }

    Ok(RollbackOptions {
        to_release,
        db_dir,
        dry_run,
    })
}

/// Executes offline release and SQLite database rollback with zero `owod.sock` or `rusqlite`
/// dependency, reconciling SQLite header bytes `[60..64]` against `db-versions.json` and
/// `.pre-v<N>.bak` snapshots.
pub fn execute_offline_rollback(
    owo_home: &Path,
    opts: &RollbackOptions,
) -> Result<RollbackReport, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    let _ = check_not_symlink(owo_home)?;

    let mut db_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    if let Some(ref explicit_dir) = opts.db_dir {
        let _ = check_not_symlink(explicit_dir)?;
        db_dirs.insert(explicit_dir.clone());
    } else {
        let global_db_dir = owo_home.join("global").join("db");
        if check_not_symlink(&global_db_dir)?.is_some() {
            db_dirs.insert(global_db_dir);
        }
        // Discover component DB parent directories dynamically via owo-component.json manifests.
        for db in discover_component_dbs(owo_home)? {
            if !db.rollback {
                continue;
            }
            if let Some(parent) = db.full_path.parent() {
                if check_not_symlink(parent)?.is_some() {
                    db_dirs.insert(parent.to_path_buf());
                }
            }
        }
    }

    let mut entries = Vec::new();
    for dir in db_dirs {
        reconcile_db_dir_offline(&dir, opts.dry_run, &mut entries)?;
    }

    let (release_previous, release_restored_to) =
        rollback_release_symlink(owo_home, opts.to_release.as_deref(), opts.dry_run)?;

    Ok(RollbackReport {
        ok: true,
        dry_run: opts.dry_run,
        release_previous,
        release_restored_to,
        databases: entries,
    })
}

/// CLI entrypoint for `owo update --from-dir <path>`.
pub fn run_update_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let opts = parse_update_args(args)?;
    let owo_home = resolve_owo_home()?;
    let socket_path = resolve_socket_path()?;
    let mut checker = SocketHealthChecker::new(socket_path);
    let mut clock = SystemPollClock::default();

    let report = execute_update_from_dir(&owo_home, &opts, &mut checker, &mut clock)?;
    write_pretty_json(stdout, &report.to_json_value())?;
    if !report.ok {
        return Err(RpcError::Protocol(
            report
                .failure_reason
                .unwrap_or_else(|| "update health check failed; rolled back".to_owned()),
        ));
    }
    Ok(())
}

/// CLI entrypoint for offline `owo rollback`.
pub fn run_rollback_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let opts = parse_rollback_args(args)?;
    let owo_home = resolve_owo_home()?;
    let report = execute_offline_rollback(&owo_home, &opts)?;
    write_pretty_json(stdout, &report.to_json_value())
}

fn reconcile_db_dir_offline(
    db_dir: &Path,
    dry_run: bool,
    out: &mut Vec<DbRollbackEntry>,
) -> Result<(), RpcError> {
    let versions_path = db_dir.join(DB_VERSIONS_FILENAME);
    if check_not_symlink(&versions_path)?.is_none() {
        return Ok(());
    }
    let mut records = read_db_versions_file(&versions_path)?;
    let mut ledger_dirty = false;

    let keys: Vec<String> = records.keys().cloned().collect();
    for db_name in keys {
        let Some(record) = records.get(&db_name).cloned() else {
            continue;
        };
        let db_path = db_dir.join(&db_name);
        let live_version = read_sqlite_header_user_version(&db_path)?;

        let backup_name = match &record.pre_migration_backup {
            Some(explicit) => Some(explicit.clone()),
            None => {
                let candidate = format!("{db_name}.pre-v{live_version}.bak");
                if check_not_symlink(&db_dir.join(&candidate))?.is_some() {
                    Some(candidate)
                } else {
                    None
                }
            }
        };

        let Some(backup_file) = backup_name else {
            if live_version > record.user_version {
                return Err(RpcError::Protocol(format!(
                    "database '{}' header user_version ({live_version}) exceeds db-versions.json ({}) with no pre-migration backup",
                    db_path.display(),
                    record.user_version
                )));
            }
            out.push(DbRollbackEntry {
                db_path,
                previous_header_version: live_version,
                ledger_version: record.user_version,
                restored_version: None,
                backup_path: None,
                status: "skipped_no_backup".to_owned(),
            });
            continue;
        };

        let backup_path = db_dir.join(&backup_file);
        if check_not_symlink(&backup_path)?.is_none() {
            return Err(RpcError::Protocol(format!(
                "pre-migration backup '{}' declared for '{}' is missing",
                backup_path.display(),
                db_path.display()
            )));
        }

        let backup_version = read_sqlite_header_user_version(&backup_path)?;
        if backup_version >= live_version || backup_version >= record.user_version {
            return Err(RpcError::Protocol(format!(
                "refusing rollback of '{}': backup '{}' header user_version ({backup_version}) must be strictly < live ({live_version}) and ledger ({})",
                db_path.display(),
                backup_path.display(),
                record.user_version
            )));
        }

        if dry_run {
            out.push(DbRollbackEntry {
                db_path,
                previous_header_version: live_version,
                ledger_version: record.user_version,
                restored_version: Some(backup_version),
                backup_path: Some(backup_path),
                status: "would_restore".to_owned(),
            });
            continue;
        }

        atomic_restore_db_from_snapshot(&backup_path, &db_path)?;
        let verified = read_sqlite_header_user_version(&db_path)?;
        if verified != backup_version {
            return Err(RpcError::Protocol(format!(
                "post-rollback header verification mismatch on '{}': got {verified}, expected {backup_version}",
                db_path.display()
            )));
        }

        records.insert(
            db_name,
            DbVersionRecord {
                user_version: backup_version,
                pre_migration_backup: None,
                updated_ts_ms: now_unix_ms(),
            },
        );
        ledger_dirty = true;

        out.push(DbRollbackEntry {
            db_path,
            previous_header_version: live_version,
            ledger_version: record.user_version,
            restored_version: Some(backup_version),
            backup_path: Some(backup_path),
            status: "restored".to_owned(),
        });
    }

    if ledger_dirty && !dry_run {
        write_db_versions_file(&versions_path, &records)?;
    }

    Ok(())
}

/// Stages a verified snapshot into a `0600` temp file, removes stale `-wal`/`-shm` sidecars,
/// and atomically swaps it over `dest_db`.
pub(crate) fn atomic_restore_db_from_snapshot(
    snapshot: &Path,
    dest_db: &Path,
) -> Result<u64, RpcError> {
    let mut reader = open_regular_nofollow(snapshot)?;
    let _ = check_not_symlink(dest_db)?;
    let parent = dest_db.parent().ok_or_else(|| {
        RpcError::InvalidArgument(format!("'{}' has no parent directory", dest_db.display()))
    })?;
    ensure_dir_0700(parent)?;

    let mut tmp = TempFileGuard::new(unique_tmp_path(dest_db, "restore"));
    let copied = {
        let mut writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(tmp.path())
            .map_err(|err| io_err(format!("create '{}'", tmp.path().display()), err))?;
        writer
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| io_err(format!("chmod 0600 '{}'", tmp.path().display()), err))?;
        let n = io::copy(&mut reader, &mut writer).map_err(|err| {
            io_err(
                format!(
                    "copy snapshot '{}' -> '{}'",
                    snapshot.display(),
                    dest_db.display()
                ),
                err,
            )
        })?;
        writer
            .sync_all()
            .map_err(|err| io_err(format!("fsync '{}'", tmp.path().display()), err))?;
        n
    };

    remove_sqlite_sidecars(dest_db)?;

    fs::rename(tmp.path(), dest_db).map_err(|err| {
        io_err(
            format!(
                "rename '{}' -> '{}'",
                tmp.path().display(),
                dest_db.display()
            ),
            err,
        )
    })?;
    tmp.disarm();
    Ok(copied)
}

fn rollback_release_symlink(
    owo_home: &Path,
    explicit_target: Option<&str>,
    dry_run: bool,
) -> Result<(Option<PathBuf>, Option<PathBuf>), RpcError> {
    let releases_dir = owo_home.join("global").join("releases");
    if check_not_symlink(&releases_dir)?.is_none() {
        if let Some(target) = explicit_target {
            return Err(RpcError::InvalidArgument(format!(
                "cannot rollback to release '{target}': '{}' does not exist",
                releases_dir.display()
            )));
        }
        return Ok((None, None));
    }

    let current_link = releases_dir.join("current");
    let previous = read_release_symlink_or_reject_non_symlink(&current_link)?;

    let chosen_target = match explicit_target {
        Some(name) => {
            let candidate = releases_dir.join(name);
            let Some(meta) = check_not_symlink(&candidate)? else {
                return Err(RpcError::InvalidArgument(format!(
                    "target release '{name}' does not exist under '{}'",
                    releases_dir.display()
                )));
            };
            if !meta.is_dir() {
                return Err(RpcError::InvalidArgument(format!(
                    "target release '{name}' is not a directory"
                )));
            }
            Some(PathBuf::from(name))
        }
        None => {
            let current_name = previous
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(ToOwned::to_owned);
            let mut candidates = Vec::new();
            for entry_res in fs::read_dir(&releases_dir)
                .map_err(|err| io_err(format!("read_dir '{}'", releases_dir.display()), err))?
            {
                let entry = entry_res.map_err(|err| {
                    io_err(format!("read_dir entry '{}'", releases_dir.display()), err)
                })?;
                let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                    continue;
                };
                if name == "current" || name.starts_with('.') {
                    continue;
                }
                if current_name.as_deref() == Some(name.as_str()) {
                    continue;
                }
                let path = entry.path();
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    if !meta.file_type().is_symlink() && meta.is_dir() {
                        candidates.push(name);
                    }
                }
            }
            candidates.sort();
            candidates.pop().map(PathBuf::from)
        }
    };

    if let Some(ref target) = chosen_target {
        if !dry_run {
            atomic_swap_symlink(&releases_dir, &current_link, target)?;
        }
    }

    Ok((previous, chosen_target))
}

fn read_release_symlink_or_reject_non_symlink(
    current_link: &Path,
) -> Result<Option<PathBuf>, RpcError> {
    match fs::symlink_metadata(current_link) {
        Ok(meta) => {
            if !meta.file_type().is_symlink() {
                return Err(RpcError::InvalidArgument(format!(
                    "'{}' exists and is not a symlink",
                    current_link.display()
                )));
            }
            let target = fs::read_link(current_link)
                .map_err(|err| io_err(format!("read_link '{}'", current_link.display()), err))?;
            Ok(Some(target))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_err(format!("stat '{}'", current_link.display()), err)),
    }
}

fn atomic_swap_symlink(
    releases_dir: &Path,
    current_link: &Path,
    target: &Path,
) -> Result<(), RpcError> {
    let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_link = releases_dir.join(format!(".current.{}.{seq}.tmp", std::process::id()));
    let mut guard = TempFileGuard::new(tmp_link);
    symlink(target, guard.path()).map_err(|err| {
        io_err(
            format!(
                "create staging symlink '{}' -> '{}'",
                guard.path().display(),
                target.display()
            ),
            err,
        )
    })?;
    fs::rename(guard.path(), current_link).map_err(|err| {
        io_err(
            format!(
                "atomic swap '{}' -> '{}'",
                guard.path().display(),
                current_link.display()
            ),
            err,
        )
    })?;
    guard.disarm();
    Ok(())
}

fn copy_dir_tree_hardened(src_dir: &Path, dst_dir: &Path) -> Result<usize, RpcError> {
    let mut count = 0usize;
    for entry_res in
        fs::read_dir(src_dir).map_err(|err| io_err(format!("read_dir '{}'", src_dir.display()), err))?
    {
        let entry =
            entry_res.map_err(|err| io_err(format!("read_dir entry '{}'", src_dir.display()), err))?;
        let name = entry.file_name();
        let src_path = entry.path();
        let meta = fs::symlink_metadata(&src_path)
            .map_err(|err| io_err(format!("stat '{}'", src_path.display()), err))?;
        if meta.file_type().is_symlink() {
            return Err(RpcError::Ctl(CtlError::SymlinkRefused(src_path)));
        }

        let dst_path = dst_dir.join(&name);
        if meta.is_dir() {
            DirBuilder::new()
                .mode(0o700)
                .create(&dst_path)
                .map_err(|err| io_err(format!("mkdir 0700 '{}'", dst_path.display()), err))?;
            count += copy_dir_tree_hardened(&src_path, &dst_path)?;
        } else if meta.is_file() {
            let exec = (meta.permissions().mode() & 0o111) != 0;
            let target_mode = if exec { 0o700 } else { 0o600 };
            let mut reader = OpenOptions::new()
                .read(true)
                .custom_flags(O_NOFOLLOW)
                .open(&src_path)
                .map_err(|err| {
                    if err.raw_os_error() == Some(ELOOP_ERRNO) {
                        RpcError::Ctl(CtlError::SymlinkRefused(src_path.clone()))
                    } else {
                        io_err(format!("open '{}'", src_path.display()), err)
                    }
                })?;
            let mut writer = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(target_mode)
                .custom_flags(O_NOFOLLOW)
                .open(&dst_path)
                .map_err(|err| io_err(format!("create '{}'", dst_path.display()), err))?;
            writer
                .set_permissions(fs::Permissions::from_mode(target_mode))
                .map_err(|err| io_err(format!("chmod '{}'", dst_path.display()), err))?;
            io::copy(&mut reader, &mut writer)
                .map_err(|err| io_err(format!("copy '{}'", src_path.display()), err))?;
            writer
                .sync_all()
                .map_err(|err| io_err(format!("fsync '{}'", dst_path.display()), err))?;
            count += 1;
        }
    }
    Ok(count)
}

struct TempDirGuard {
    path: PathBuf,
    armed: bool,
}

impl TempDirGuard {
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

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Returns the canonical pre-migration backup path (`<db>.pre-v<target_version>.bak`).
#[must_use]
pub fn pre_migration_backup_path(db_path: &Path, target_version: u32) -> PathBuf {
    append_suffix(db_path, &format!(".pre-v{target_version}.bak"))
}
