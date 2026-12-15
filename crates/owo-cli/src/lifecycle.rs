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
use std::time::{Duration, Instant};

use owo_ctl::{Clock, CtlError, ErrorCode, PeerAuthPolicy, UptimeClock, resolve_socket_path};
use serde_json::{Map, Value, json};

use crate::doctor_backup::discover_component_dbs;
use crate::rpc_client::{RpcClient, RpcError};
use crate::{
    O_NOFOLLOW, TempPathGuard, check_no_symlink_components_under, check_not_symlink,
    ensure_dir_0700, fsync_dir, io_err, is_socket_actively_listening, now_unix_ms,
    open_regular_nofollow, read_json_object_bounded, reject_traversal, remove_sqlite_sidecars,
    resolve_owo_home, stage_and_commit_0600, validate_safe_filename, write_atomic_0600,
    write_pretty_json,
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

/// Maximum directory nesting depth allowed when staging `--from-dir`.
const MAX_RELEASE_TREE_DEPTH: usize = 32;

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
            return HealthProbe::Pending {
                reason: "owod is draining during graceful handoff".to_owned(),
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
        let budget = remaining_timeout.clamp(Duration::from_millis(1), Duration::from_secs(5));
        let deadline = Instant::now() + budget;

        let mut rpc = match RpcClient::connect_with_policy(&self.socket_path, budget, &self.policy)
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

        if Instant::now() >= deadline {
            return Ok(HealthProbe::Pending {
                reason: "health probe budget expired after handshake".to_owned(),
            });
        }

        let raw = match rpc.call_raw("health.get", Map::new()) {
            Ok(map) => map,
            Err(RpcError::Ctl(CtlError::Remote(ref err)))
                if err.code == ErrorCode::MethodNotFound =>
            {
                if Instant::now() >= deadline {
                    return Ok(HealthProbe::Pending {
                        reason: "health probe budget expired before service.health fallback"
                            .to_owned(),
                    });
                }
                match rpc.call_raw("service.health", Map::new()) {
                    Ok(map) => map,
                    Err(RpcError::Ctl(CtlError::Io { source, .. })) => {
                        return Ok(HealthProbe::Pending {
                            reason: format!("service.health I/O interrupted: {source}"),
                        });
                    }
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

/// Identity tuple `(hub_pid, hub_epoch)` extracted from a `health.get` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubIdentity {
    pub hub_pid: Option<u64>,
    pub hub_epoch: Option<u64>,
}

/// Extracts `(hub_pid, hub_epoch)` from a `health.get` / `service.health` payload when present.
#[must_use]
pub fn extract_hub_identity(detail: &Value) -> Option<HubIdentity> {
    let hub_pid = detail.get("hub_pid").and_then(Value::as_u64);
    let hub_epoch = detail.get("hub_epoch").and_then(Value::as_u64);
    if hub_pid.is_none() && hub_epoch.is_none() {
        None
    } else {
        Some(HubIdentity { hub_pid, hub_epoch })
    }
}

/// Returns `true` when `post` proves a freshly restarted hub instance relative to `pre`.
///
/// Any field observed before the swap (`hub_pid`, `hub_epoch`) must be present and strictly
/// different after the swap so a still-running pre-update `owod` cannot mask a broken release.
#[must_use]
pub fn is_new_hub_identity(pre: HubIdentity, post: Option<HubIdentity>) -> bool {
    let Some(post) = post else {
        return false;
    };
    let pid_changed = match pre.hub_pid {
        Some(old_pid) => post.hub_pid.is_some_and(|new_pid| new_pid != old_pid),
        None => true,
    };
    let epoch_changed = match pre.hub_epoch {
        Some(old_epoch) => post
            .hub_epoch
            .is_some_and(|new_epoch| new_epoch != old_epoch),
        None => true,
    };
    pid_changed && epoch_changed
}

/// Injectable hub restart seam invoked after swapping `releases/current` during `owo update`.
pub trait HubRestarter {
    fn restart_hub(&mut self) -> Result<(), RpcError>;
}

/// Production hub restarter invoking `owo daemon restart` (`launchctl kickstart -k`).
#[derive(Debug, Default)]
pub struct SystemHubRestarter;

impl HubRestarter for SystemHubRestarter {
    fn restart_hub(&mut self) -> Result<(), RpcError> {
        let env = crate::daemon_cmd::DaemonEnv::from_system_env()?;
        crate::daemon_cmd::check_launchd_allowed(
            &env.plist_dir,
            std::env::var_os(crate::daemon_cmd::OWO_LAUNCHCTL_ENV).as_deref(),
            std::env::var_os("HOME").as_deref(),
        )?;
        let mut runner = crate::daemon_cmd::SystemLaunchctlRunner;
        let _ = crate::daemon_cmd::execute_daemon(
            &crate::daemon_cmd::DaemonAction::Restart,
            &env,
            &mut runner,
        )?;
        Ok(())
    }
}

/// No-op hub restarter for offline unit tests where launchd restart is mocked or disabled.
#[derive(Debug, Default)]
pub struct NoopHubRestarter;

impl HubRestarter for NoopHubRestarter {
    fn restart_hub(&mut self) -> Result<(), RpcError> {
        Ok(())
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

/// Ledger entry persisted in `<db_dir>/db-versions.json` (matching `owod::db_migrations`,
/// retaining unknown fields via `extra` per `CHARTER.md` §10.1 forward tolerance).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbVersionRecord {
    pub user_version: u32,
    pub pre_migration_backup: Option<String>,
    pub updated_ts_ms: u64,
    pub extra: Map<String, Value>,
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
    let map = read_json_object_bounded(versions_path, MAX_DB_VERSIONS_BYTES, "db-versions.json")?;
    let mut out = BTreeMap::new();
    for (db_name, val) in map {
        let _ = validate_safe_filename(&db_name, "db-versions.json database key")?;
        let Value::Object(mut rec_obj) = val else {
            return Err(RpcError::Protocol(format!(
                "db-versions.json entry '{db_name}' must be an object"
            )));
        };
        let user_version_u64 = rec_obj
            .remove("user_version")
            .and_then(|v| v.as_u64())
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
        let pre_migration_backup = match rec_obj.remove("pre_migration_backup") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => {
                let _ = validate_safe_filename(&name, "pre_migration_backup")?;
                Some(name)
            }
            Some(_) => {
                return Err(RpcError::Protocol(format!(
                    "db-versions.json entry '{db_name}' pre_migration_backup must be string or null"
                )));
            }
        };
        let updated_ts_ms = rec_obj
            .remove("updated_ts_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        out.insert(
            db_name,
            DbVersionRecord {
                user_version,
                pre_migration_backup,
                updated_ts_ms,
                extra: rec_obj,
            },
        );
    }

    Ok(out)
}

/// Atomically writes `<db_dir>/db-versions.json` with `0600` permissions, preserving `extra`.
pub fn write_db_versions_file(
    versions_path: &Path,
    records: &BTreeMap<String, DbVersionRecord>,
) -> Result<(), RpcError> {
    let mut root = Map::new();
    for (db_name, rec) in records {
        let _ = validate_safe_filename(db_name, "db-versions.json database key")?;
        let mut obj = rec.extra.clone();
        obj.insert("user_version".to_owned(), Value::from(rec.user_version));
        if let Some(ref bak) = rec.pre_migration_backup {
            let _ = validate_safe_filename(bak, "pre_migration_backup")?;
            obj.insert("pre_migration_backup".to_owned(), Value::String(bak.clone()));
        } else {
            obj.remove("pre_migration_backup");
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
                    RpcError::InvalidArgument(
                        "--timeout-ms requires an integer (1..=5000)".to_owned(),
                    )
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
                validate_release_id(raw, "--release-id")?;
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

/// Atomically stages `opts.from_dir` into `$OWO_HOME/global/releases/<release_id>`, captures the
/// pre-update `(hub_pid, hub_epoch)`, atomically swaps `releases/current`, verifies a NEW
/// `(hub_pid, hub_epoch)` reports healthy via `health.get` within `<= 5s`, and automatically
/// rolls back `releases/current` (and quarantines the failed release dir) on failure or timeout.
///
/// Uses [`NoopHubRestarter`] so offline unit tests can exercise update/rollback without launchd;
/// production CLI calls [`execute_update_from_dir_with_restarter`] with [`SystemHubRestarter`].
pub fn execute_update_from_dir(
    owo_home: &Path,
    opts: &UpdateOptions,
    health: &mut dyn HealthChecker,
    clock: &mut dyn PollClock,
) -> Result<UpdateReport, RpcError> {
    let mut noop = NoopHubRestarter;
    execute_update_from_dir_with_restarter(owo_home, opts, health, &mut noop, clock)
}

/// Executes atomic release staging, pre-update `(hub_pid, hub_epoch)` capture, `releases/current`
/// swap, hub restart via `restarter`, post-update fresh-identity health verification, and
/// automatic rollback on failure or timeout.
pub fn execute_update_from_dir_with_restarter(
    owo_home: &Path,
    opts: &UpdateOptions,
    health: &mut dyn HealthChecker,
    restarter: &mut dyn HubRestarter,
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
            validate_release_id(explicit, "release_id")?;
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
    let mut staging_guard = TempPathGuard::dir(staging_path);
    DirBuilder::new()
        .mode(0o700)
        .create(staging_guard.path())
        .map_err(|err| {
            io_err(
                format!("create staging dir '{}'", staging_guard.path().display()),
                err,
            )
        })?;

    let copied_files = copy_dir_tree_hardened(&opts.from_dir, staging_guard.path(), 0)?;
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
    fsync_dir(&releases_dir)?;

    // Capture pre-update (hub_pid, hub_epoch) before swapping `releases/current` so we can prove
    // a newly restarted hub came up healthy instead of accepting the old process's response.
    let pre_probe_budget = Duration::from_millis(opts.timeout_ms.clamp(1, 500));
    let pre_identity = match health.check_health(pre_probe_budget) {
        Ok(HealthProbe::Healthy { detail }) => extract_hub_identity(&detail),
        _ => None,
    };

    // Atomically swap releases/current -> <release_id>.
    atomic_swap_symlink(&releases_dir, &current_link, Path::new(&release_id))?;

    let start_ms = clock.now_ms();
    let poll_step = opts.poll_interval_ms.max(1);
    let mut failure_reason: Option<String> = None;
    let mut health_detail: Option<Value> = None;
    let mut last_pending_reason = "health.get did not become ready".to_owned();
    let mut first_probe = true;

    // Trigger hub restart so the swapped `releases/current` binary actually boots.
    let restart_succeeded = match restarter.restart_hub() {
        Ok(()) => true,
        Err(err) => {
            failure_reason = Some(format!("hub restart failed: {err}"));
            false
        }
    };

    // Poll health.get strictly within opts.timeout_ms (<= 5s); auto-rollback on any failure.
    if failure_reason.is_none() {
        loop {
            let elapsed = clock.now_ms().saturating_sub(start_ms);
            if !first_probe && elapsed >= opts.timeout_ms {
                failure_reason = Some(format!(
                    "health.get timed out after {elapsed}ms (limit {}ms): {last_pending_reason}",
                    opts.timeout_ms
                ));
                break;
            }
            first_probe = false;

            let remaining = opts.timeout_ms.saturating_sub(elapsed).max(1);
            match health.check_health(Duration::from_millis(remaining)) {
                Ok(HealthProbe::Healthy { detail }) => {
                    if let Some(pre) = pre_identity {
                        let post = extract_hub_identity(&detail);
                        if !is_new_hub_identity(pre, post) {
                            last_pending_reason = format!(
                                "waiting for restarted owod with new (hub_pid, hub_epoch) (pre={pre:?}, seen={post:?})"
                            );
                            let now_elapsed = clock.now_ms().saturating_sub(start_ms);
                            if now_elapsed >= opts.timeout_ms {
                                failure_reason = Some(format!(
                                    "health.get timed out after {now_elapsed}ms (limit {}ms): {last_pending_reason}",
                                    opts.timeout_ms
                                ));
                                break;
                            }
                            let sleep_for =
                                poll_step.min(opts.timeout_ms.saturating_sub(now_elapsed));
                            clock.sleep_ms(sleep_for.max(1));
                            continue;
                        }
                    }
                    let post_elapsed = clock.now_ms().saturating_sub(start_ms);
                    if post_elapsed > opts.timeout_ms {
                        failure_reason = Some(format!(
                            "health.get succeeded after {post_elapsed}ms, exceeding {}ms limit",
                            opts.timeout_ms
                        ));
                    } else {
                        health_detail = Some(detail);
                    }
                    break;
                }
                Ok(HealthProbe::Unhealthy { reason }) => {
                    failure_reason = Some(reason);
                    break;
                }
                Ok(HealthProbe::Pending { reason }) => {
                    last_pending_reason = reason;
                    let now_elapsed = clock.now_ms().saturating_sub(start_ms);
                    if now_elapsed >= opts.timeout_ms {
                        failure_reason = Some(format!(
                            "health.get timed out after {now_elapsed}ms (limit {}ms): {last_pending_reason}",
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
    }

    let elapsed_ms = clock.now_ms().saturating_sub(start_ms);
    if let Some(reason) = failure_reason {
        // Automatic rollback of releases/current + quarantine failed release directory.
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
                    fsync_dir(&releases_dir)?;
                }
            }
        }
        quarantine_failed_release(&releases_dir, &final_release_dir, &release_id);
        if restart_succeeded && previous_target.is_some() {
            let _ = restarter.restart_hub();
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
                validate_release_id(raw, "--to-release")?;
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

struct PlannedDbDirRollback {
    versions_path: PathBuf,
    records: BTreeMap<String, DbVersionRecord>,
    steps: Vec<PlannedDbStep>,
}

struct PlannedDbStep {
    db_name: String,
    db_path: PathBuf,
    live_version: u32,
    ledger_version: u32,
    action: PlannedDbAction,
}

enum PlannedDbAction {
    SkipNoBackup,
    Restore {
        backup_path: PathBuf,
        backup_version: u32,
    },
}

/// Executes offline release and SQLite database rollback with zero `owod.sock` or `rusqlite`
/// dependency, pre-validating every DB and `--to-release` target before mutating disk.
pub fn execute_offline_rollback(
    owo_home: &Path,
    opts: &RollbackOptions,
) -> Result<RollbackReport, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    let _ = check_not_symlink(owo_home)?;
    if let Some(ref target) = opts.to_release {
        validate_release_id(target, "--to-release")?;
    }

    // 1. Pre-validate release rollback target BEFORE touching any database.
    let release_plan = plan_release_rollback(owo_home, opts.to_release.as_deref())?;

    // 2. Discover candidate DB directories and respect per-DB `rollback: false` exclusions.
    let mut db_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut excluded_dbs: BTreeSet<PathBuf> = BTreeSet::new();

    if let Some(ref explicit_dir) = opts.db_dir {
        reject_traversal(explicit_dir, "--db-dir")?;
        if let Some(meta) = check_not_symlink(explicit_dir)? {
            if !meta.is_dir() {
                return Err(RpcError::InvalidArgument(format!(
                    "--db-dir '{}' is not a directory",
                    explicit_dir.display()
                )));
            }
        }
        db_dirs.insert(explicit_dir.clone());
    } else {
        let global_db_dir = owo_home.join("global").join("db");
        check_no_symlink_components_under(owo_home, &global_db_dir)?;
        if check_not_symlink(&global_db_dir)?.is_some() {
            db_dirs.insert(global_db_dir);
        }
        for db in discover_component_dbs(owo_home)? {
            if !db.rollback {
                excluded_dbs.insert(db.full_path);
                continue;
            }
            if let Some(parent) = db.full_path.parent() {
                check_no_symlink_components_under(owo_home, parent)?;
                if check_not_symlink(parent)?.is_some() {
                    db_dirs.insert(parent.to_path_buf());
                }
            }
        }
    }

    // 3. Pre-validate EVERY DB directory and backup header BEFORE mutating any file on disk.
    let mut planned_dirs = Vec::new();
    for dir in db_dirs {
        if let Some(plan) = plan_db_dir_rollback(&dir, &excluded_dbs)? {
            planned_dirs.push(plan);
        }
    }

    // 4. Execute validated plan (mutating disk only when !dry_run).
    let mut entries = Vec::new();
    for mut dir_plan in planned_dirs {
        for step in dir_plan.steps {
            match step.action {
                PlannedDbAction::SkipNoBackup => {
                    entries.push(DbRollbackEntry {
                        db_path: step.db_path,
                        previous_header_version: step.live_version,
                        ledger_version: step.ledger_version,
                        restored_version: None,
                        backup_path: None,
                        status: "skipped_no_backup".to_owned(),
                    });
                }
                PlannedDbAction::Restore {
                    backup_path,
                    backup_version,
                } => {
                    if opts.dry_run {
                        entries.push(DbRollbackEntry {
                            db_path: step.db_path,
                            previous_header_version: step.live_version,
                            ledger_version: step.ledger_version,
                            restored_version: Some(backup_version),
                            backup_path: Some(backup_path),
                            status: "would_restore".to_owned(),
                        });
                        continue;
                    }

                    atomic_restore_db_from_snapshot(
                        &backup_path,
                        &step.db_path,
                        Some(backup_version),
                    )?;

                    let extra = dir_plan
                        .records
                        .get(&step.db_name)
                        .map(|r| r.extra.clone())
                        .unwrap_or_default();
                    dir_plan.records.insert(
                        step.db_name,
                        DbVersionRecord {
                            user_version: backup_version,
                            pre_migration_backup: None,
                            updated_ts_ms: now_unix_ms(),
                            extra,
                        },
                    );
                    // Persist ledger immediately after each restored DB so a later error never
                    // leaves an already-restored DB out of sync with db-versions.json.
                    write_db_versions_file(&dir_plan.versions_path, &dir_plan.records)?;

                    entries.push(DbRollbackEntry {
                        db_path: step.db_path,
                        previous_header_version: step.live_version,
                        ledger_version: step.ledger_version,
                        restored_version: Some(backup_version),
                        backup_path: Some(backup_path),
                        status: "restored".to_owned(),
                    });
                }
            }
        }
    }

    if !opts.dry_run {
        if let (Some(ref rel_dir), Some(ref target)) =
            (&release_plan.releases_dir, &release_plan.restored_to)
        {
            atomic_swap_symlink(rel_dir, &rel_dir.join("current"), target)?;
        }
    }

    Ok(RollbackReport {
        ok: true,
        dry_run: opts.dry_run,
        release_previous: release_plan.previous,
        release_restored_to: release_plan.restored_to,
        databases: entries,
    })
}

/// CLI entrypoint for `owo update --from-dir <path>`.
pub fn run_update_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let opts = parse_update_args(args)?;
    let owo_home = resolve_owo_home()?;
    let socket_path = resolve_socket_path()?;
    let mut checker = SocketHealthChecker::new(socket_path);
    let mut restarter = SystemHubRestarter;
    let mut clock = SystemPollClock::default();

    let report = execute_update_from_dir_with_restarter(
        &owo_home,
        &opts,
        &mut checker,
        &mut restarter,
        &mut clock,
    )?;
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
    if !opts.dry_run {
        if let Ok(sock) = resolve_socket_path() {
            if is_socket_actively_listening(&sock) {
                return Err(RpcError::Protocol(
                    "refusing offline rollback while owod is running; stop the daemon first (`owo daemon stop`)"
                        .to_owned(),
                ));
            }
        }
    }
    let report = execute_offline_rollback(&owo_home, &opts)?;
    write_pretty_json(stdout, &report.to_json_value())
}

fn plan_db_dir_rollback(
    db_dir: &Path,
    excluded_dbs: &BTreeSet<PathBuf>,
) -> Result<Option<PlannedDbDirRollback>, RpcError> {
    let versions_path = db_dir.join(DB_VERSIONS_FILENAME);
    if check_not_symlink(&versions_path)?.is_none() {
        return Ok(None);
    }
    let records = read_db_versions_file(&versions_path)?;
    let mut steps = Vec::new();

    for (db_name, record) in &records {
        let db_path = db_dir.join(db_name);
        if excluded_dbs.contains(&db_path) {
            continue;
        }
        let live_version = read_sqlite_header_user_version(&db_path)?;

        let backup_name = match &record.pre_migration_backup {
            Some(explicit) => Some(explicit.clone()),
            None => find_pre_migration_backup_name(db_dir, db_name, live_version, record.user_version)?,
        };

        let Some(backup_file) = backup_name else {
            if live_version > record.user_version {
                return Err(RpcError::Protocol(format!(
                    "database '{}' header user_version ({live_version}) exceeds db-versions.json ({}) with no pre-migration backup",
                    db_path.display(),
                    record.user_version
                )));
            }
            steps.push(PlannedDbStep {
                db_name: db_name.clone(),
                db_path,
                live_version,
                ledger_version: record.user_version,
                action: PlannedDbAction::SkipNoBackup,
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
        // Allow crashed mid-migration recovery where live_version (e.g. 2) > ledger (1) and
        // pre-v<N>.bak matches ledger (1), while rejecting any backup >= live or > ledger.
        if backup_version >= live_version || backup_version > record.user_version {
            return Err(RpcError::Protocol(format!(
                "refusing rollback of '{}': backup '{}' header user_version ({backup_version}) must be < live ({live_version}) and <= ledger ({})",
                db_path.display(),
                backup_path.display(),
                record.user_version
            )));
        }

        steps.push(PlannedDbStep {
            db_name: db_name.clone(),
            db_path,
            live_version,
            ledger_version: record.user_version,
            action: PlannedDbAction::Restore {
                backup_path,
                backup_version,
            },
        });
    }

    Ok(Some(PlannedDbDirRollback {
        versions_path,
        records,
        steps,
    }))
}

fn find_pre_migration_backup_name(
    db_dir: &Path,
    db_name: &str,
    live_version: u32,
    ledger_version: u32,
) -> Result<Option<String>, RpcError> {
    let exact = format!("{db_name}.pre-v{live_version}.bak");
    if check_not_symlink(&db_dir.join(&exact))?.is_some() {
        return Ok(Some(exact));
    }
    if live_version <= ledger_version {
        return Ok(None);
    }
    // Interrupted multi-step migration (e.g. v1 -> v3 crashed after committing v2): probe any
    // `<db>.pre-v<M>.bak` with `M >= live_version`.
    let prefix = format!("{db_name}.pre-v");
    let mut best: Option<(u32, String)> = None;
    for entry_res in
        fs::read_dir(db_dir).map_err(|err| io_err(format!("read_dir '{}'", db_dir.display()), err))?
    {
        let entry =
            entry_res.map_err(|err| io_err(format!("read_dir entry '{}'", db_dir.display()), err))?;
        let Some(fname) = entry.file_name().to_str().map(ToOwned::to_owned) else {
            continue;
        };
        let Some(ver_str) = fname
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(".bak"))
        else {
            continue;
        };
        let Ok(target_v) = ver_str.parse::<u32>() else {
            continue;
        };
        if target_v >= live_version
            && check_not_symlink(&entry.path())?.is_some()
            && best.as_ref().is_none_or(|(b, _)| target_v < *b)
        {
            best = Some((target_v, fname));
        }
    }
    Ok(best.map(|(_, name)| name))
}

/// Stages a verified snapshot into a `0600` temp file, optionally verifies the staged copy's
/// SQLite header `[60..64]`, removes stale `-wal`/`-shm` sidecars (`fsync_dir`), and atomically
/// swaps it over `dest_db` (`fsync_dir`).
pub(crate) fn atomic_restore_db_from_snapshot(
    snapshot: &Path,
    dest_db: &Path,
    expected_user_version: Option<u32>,
) -> Result<u64, RpcError> {
    reject_traversal(snapshot, "snapshot path")?;
    let mut reader = open_regular_nofollow(snapshot)?;
    stage_and_commit_0600(
        dest_db,
        "restore",
        true,
        |writer| {
            io::copy(&mut reader, writer).map_err(|err| {
                io_err(
                    format!(
                        "copy snapshot '{}' -> '{}'",
                        snapshot.display(),
                        dest_db.display()
                    ),
                    err,
                )
            })
        },
        |staged_tmp| {
            let staged_ver = read_sqlite_header_user_version(staged_tmp)?;
            if let Some(expected) = expected_user_version {
                if staged_ver != expected {
                    return Err(RpcError::Protocol(format!(
                        "staged snapshot '{}' header user_version ({staged_ver}) != expected ({expected})",
                        staged_tmp.display()
                    )));
                }
            }
            let _ = remove_sqlite_sidecars(dest_db)?;
            Ok(())
        },
    )
}

struct PlannedReleaseRollback {
    releases_dir: Option<PathBuf>,
    previous: Option<PathBuf>,
    restored_to: Option<PathBuf>,
}

fn plan_release_rollback(
    owo_home: &Path,
    explicit_target: Option<&str>,
) -> Result<PlannedReleaseRollback, RpcError> {
    let releases_dir = owo_home.join("global").join("releases");
    check_no_symlink_components_under(owo_home, &releases_dir)?;
    if check_not_symlink(&releases_dir)?.is_none() {
        if let Some(target) = explicit_target {
            return Err(RpcError::InvalidArgument(format!(
                "cannot rollback to release '{target}': '{}' does not exist",
                releases_dir.display()
            )));
        }
        return Ok(PlannedReleaseRollback {
            releases_dir: None,
            previous: None,
            restored_to: None,
        });
    }

    let current_link = releases_dir.join("current");
    let previous = read_release_symlink_or_reject_non_symlink(&current_link)?;

    let chosen_target = match explicit_target {
        Some(name) => {
            validate_release_id(name, "--to-release")?;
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
                // Only roll backward to releases strictly older than current (never roll forward).
                if let Some(ref cur) = current_name {
                    if name.as_str() >= cur.as_str() {
                        continue;
                    }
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

    Ok(PlannedReleaseRollback {
        releases_dir: Some(releases_dir),
        previous,
        restored_to: chosen_target,
    })
}

fn quarantine_failed_release(releases_dir: &Path, failed_dir: &Path, release_id: &str) {
    let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let quarantined = releases_dir.join(format!(".failed-{release_id}.{seq}"));
    if fs::rename(failed_dir, &quarantined).is_ok() {
        let _ = fsync_dir(releases_dir);
    } else {
        let _ = fs::remove_dir_all(failed_dir);
    }
}

fn validate_release_id(raw: &str, label: &str) -> Result<(), RpcError> {
    let _ = validate_safe_filename(raw, label)?;
    if raw.starts_with('.') || raw == "current" {
        return Err(RpcError::InvalidArgument(format!(
            "{label} '{raw}' is reserved"
        )));
    }
    Ok(())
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
    let mut guard = TempPathGuard::file(tmp_link);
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
    fsync_dir(releases_dir)
}

fn copy_dir_tree_hardened(
    src_dir: &Path,
    dst_dir: &Path,
    depth: usize,
) -> Result<usize, RpcError> {
    if depth > MAX_RELEASE_TREE_DEPTH {
        return Err(RpcError::InvalidArgument(format!(
            "release directory '{}' exceeds max nesting depth ({MAX_RELEASE_TREE_DEPTH})",
            src_dir.display()
        )));
    }
    let mut count = 0usize;
    for entry_res in fs::read_dir(src_dir)
        .map_err(|err| io_err(format!("read_dir '{}'", src_dir.display()), err))?
    {
        let entry = entry_res
            .map_err(|err| io_err(format!("read_dir entry '{}'", src_dir.display()), err))?;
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
            count += copy_dir_tree_hardened(&src_path, &dst_path, depth + 1)?;
        } else if meta.is_file() {
            let mut reader = open_regular_nofollow(&src_path)?;
            let fd_meta = reader
                .metadata()
                .map_err(|err| io_err(format!("fstat '{}'", src_path.display()), err))?;
            let target_mode = if (fd_meta.permissions().mode() & 0o111) != 0 {
                0o700
            } else {
                0o600
            };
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
        } else {
            return Err(RpcError::InvalidArgument(format!(
                "refusing non-regular file '{}' inside release directory",
                src_path.display()
            )));
        }
    }
    Ok(count)
}
