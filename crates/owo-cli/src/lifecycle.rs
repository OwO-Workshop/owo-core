//! Atomic `owo update --from-dir` (`<= 5s` `health.get` + auto-rollback) and offline
//! `owo rollback` with direct SQLite header `[60..64]` inspection (`CHARTER.md` §§7, 10.3).
//!
//! Zero `rusqlite` dependency: SQLite `PRAGMA user_version` is read directly from file header
//! bytes `[60..64]` (big-endian `u32`) via `std::fs::File` with `O_NOFOLLOW`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use owo_ctl::{resolve_socket_path, Clock, CtlError, ErrorCode, PeerAuthPolicy, UptimeClock};
use serde_json::{json, Map, Value};

use crate::doctor_backup::discover_component_dbs;
use crate::rpc_client::{RpcClient, RpcError};
use crate::{
    check_no_symlink_components_under, check_not_symlink, ensure_dir_0700, ensure_external_dir,
    expand_eq_flags, fsync_dir, io_err, is_socket_actively_listening, now_unix_ms,
    open_regular_nofollow, read_json_object_bounded, reject_traversal, remove_sqlite_sidecars,
    resolve_owo_home, stage_and_commit_0600, validate_safe_filename, write_atomic_0600,
    write_pretty_json, TempPathGuard, O_NOFOLLOW,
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

/// Shared exclusive lock file under `$OWO_HOME/global/releases/` serializing `owo activate`,
/// `owo update`, `owo rollback`, `cutting_edge.py`, `dev-swap.sh`, and `install-updater.sh`.
pub const ACTIVATE_LOCK_FILENAME: &str = ".activate.lock";

/// Release metadata ledger written inside each release directory (`0600`).
pub const RELEASE_METADATA_FILENAME: &str = "release.json";

/// Maximum `release.json` size accepted (`128 KiB`).
const MAX_RELEASE_METADATA_BYTES: u64 = 128 * 1024;

/// Non-`.app` rollback archive directory inside a release (`releases/<id>/apps-archive/`).
pub const APPS_ARCHIVE_DIRNAME: &str = "apps-archive";

/// Spotlight / LaunchServices opt-out sentinel placed inside `apps-archive/`.
pub const METADATA_NEVER_INDEX_FILENAME: &str = ".metadata_never_index";

/// Environment variable forbidding host app launches / `/Applications` mutations in CI and tests.
pub const OWO_APP_LAUNCH_ENV: &str = "OWO_APP_LAUNCH";

/// GUI app binaries that MUST live exclusively inside `/Applications/OwO *.app/Contents/MacOS/`
/// and MUST NOT be hardlinked or copied into `releases/<id>/libexec/`.
pub const GUI_APP_BINARIES: &[&str] = &[
    "owo-mux",
    "owo-buddy-app",
    "owo-speak",
    "owo-macrosd",
    "owo-frame",
];

/// Canonical OwO macOS `.app` bundle names managed by One Canonical Version.
pub const MANAGED_APP_BUNDLES: &[&str] = &[
    "OwO Mux.app",
    "OwO Buddy.app",
    "OwO Speak.app",
    "OwO Macros.app",
    "OwO Frame.app",
];

const FLOCK_LOCK_EX: i32 = 0x02;
const FLOCK_LOCK_NB: i32 = 0x04;
const FLOCK_LOCK_UN: i32 = 0x08;
const ACCESS_W_OK: i32 = 0x02;
#[cfg(target_os = "macos")]
const DARWIN_RENAME_SWAP: u32 = 0x0000_0002;
const LSREGISTER_PATH: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

unsafe extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
    fn access(path: *const core::ffi::c_char, amode: i32) -> i32;
    #[cfg(target_os = "macos")]
    fn renamex_np(from: *const core::ffi::c_char, to: *const core::ffi::c_char, flags: u32) -> i32;
}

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
    owo_ctl::read_sqlite_header_user_version(path).map_err(|err| {
        RpcError::Protocol(format!(
            "SQLite header on '{}' is truncated, unreadable, or not a SQLite 3 file: {err}",
            path.display()
        ))
    })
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
            obj.insert(
                "pre_migration_backup".to_owned(),
                Value::String(bak.clone()),
            );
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
    let _activate_lock = acquire_activate_lock(&releases_dir)?;

    let current_link = releases_dir.join("current");
    let previous_target = read_release_symlink_or_reject_non_symlink(&current_link)?;

    let created_ms = now_unix_ms();
    let release_id = match &opts.release_id {
        Some(explicit) => {
            validate_release_id(explicit, "release_id")?;
            explicit.clone()
        }
        None => next_chronological_release_id(&releases_dir, created_ms, None),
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

    let previous_release_id = previous_target
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned);
    if !staging_guard
        .path()
        .join(RELEASE_METADATA_FILENAME)
        .exists()
    {
        let meta = ReleaseMetadata {
            schema_version: 1,
            release_id: release_id.clone(),
            created_unix_ms: created_ms,
            source: "update".to_owned(),
            previous_release_id,
            commits: BTreeMap::new(),
            apps: BTreeMap::new(),
            extra: Map::new(),
        };
        write_release_metadata(staging_guard.path(), &meta)?;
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

    // 1. Acquire shared `.activate.lock` when rolling back live releases, then pre-validate
    // release rollback target BEFORE touching any database.
    let _activate_lock = if !opts.dry_run {
        let releases_dir = owo_home.join("global").join("releases");
        check_no_symlink_components_under(owo_home, &releases_dir)?;
        if check_not_symlink(&releases_dir)?.is_some_and(|m| m.is_dir()) {
            Some(acquire_activate_lock(&releases_dir)?)
        } else {
            None
        }
    } else {
        None
    };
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
                    owo_ctl::refresh_lkg_from_db_file(&step.db_path).map_err(|err| {
                        RpcError::Protocol(format!(
                            "refresh {}.lkg after rollback: {err}",
                            step.db_path.display()
                        ))
                    })?;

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
        return Err(RpcError::Protocol(report.failure_reason.unwrap_or_else(
            || "update health check failed; rolled back".to_owned(),
        )));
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
            None => {
                find_pre_migration_backup_name(db_dir, db_name, live_version, record.user_version)?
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
    for entry_res in fs::read_dir(db_dir)
        .map_err(|err| io_err(format!("read_dir '{}'", db_dir.display()), err))?
    {
        let entry = entry_res
            .map_err(|err| io_err(format!("read_dir entry '{}'", db_dir.display()), err))?;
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
            let current_meta = current_name.as_deref().and_then(|name| {
                read_release_metadata(&releases_dir.join(name))
                    .ok()
                    .flatten()
            });

            // Prefer the recorded `previous_release_id` from `release.json` when it still exists.
            if let Some(ref meta) = current_meta {
                if let Some(ref prev_id) = meta.previous_release_id {
                    if Some(prev_id.as_str()) != current_name.as_deref()
                        && validate_release_id(prev_id, "previous_release_id").is_ok()
                    {
                        let prev_path = releases_dir.join(prev_id);
                        if let Ok(Some(m)) = check_not_symlink(&prev_path) {
                            if m.is_dir() {
                                return Ok(PlannedReleaseRollback {
                                    releases_dir: Some(releases_dir),
                                    previous,
                                    restored_to: Some(PathBuf::from(prev_id)),
                                });
                            }
                        }
                    }
                }
            }

            let cur_created_ms = current_meta.as_ref().map(|m| m.created_unix_ms);
            let mut ranked: Vec<(u8, u64, String)> = Vec::new();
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
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    continue;
                }
                let cand_meta = read_release_metadata(&path).ok().flatten();
                match (
                    cur_created_ms,
                    cand_meta.as_ref().map(|m| m.created_unix_ms),
                ) {
                    (Some(cur_ts), Some(cand_ts)) => {
                        if cand_ts > cur_ts
                            || (cand_ts == cur_ts
                                && current_name.as_deref().is_some_and(|c| name.as_str() >= c))
                        {
                            continue;
                        }
                        ranked.push((1, cand_ts, name));
                    }
                    (Some(_), None) => {
                        // Legacy directory without `release.json` is strictly older than a
                        // metadata-bearing current release.
                        ranked.push((0, 0, name));
                    }
                    (None, Some(_cand_ts)) => {
                        // Never roll forward from a legacy release (no `release.json`) into a
                        // newer chronological release carrying `release.json`.
                        continue;
                    }
                    (None, None) => {
                        // Legacy lexicographic ordering when neither release carries `release.json`.
                        if current_name.as_deref().is_some_and(|c| name.as_str() >= c) {
                            continue;
                        }
                        ranked.push((0, 0, name));
                    }
                }
            }
            ranked.sort();
            ranked.pop().map(|(_, _, name)| PathBuf::from(name))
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

fn copy_dir_tree_hardened(src_dir: &Path, dst_dir: &Path, depth: usize) -> Result<usize, RpcError> {
    copy_dir_tree(src_dir, dst_dir, depth, 0o700, 0o700, 0o600, None)
}

fn copy_dir_tree(
    src_dir: &Path,
    dst_dir: &Path,
    depth: usize,
    dir_mode: u32,
    exec_mode: u32,
    file_mode: u32,
    bundle_root: Option<&Path>,
) -> Result<usize, RpcError> {
    if depth > MAX_RELEASE_TREE_DEPTH {
        return Err(RpcError::InvalidArgument(format!(
            "directory '{}' exceeds max nesting depth ({MAX_RELEASE_TREE_DEPTH})",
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
        let dst_path = dst_dir.join(&name);
        if meta.file_type().is_symlink() {
            let Some(root) = bundle_root else {
                return Err(RpcError::Ctl(CtlError::SymlinkRefused(src_path)));
            };
            // Preserve bundle-internal relative symlinks (e.g. `.framework/Versions/Current -> A`)
            // while rejecting any absolute or bundle-escaping symlink.
            let link_target = fs::read_link(&src_path)
                .map_err(|err| io_err(format!("read_link '{}'", src_path.display()), err))?;
            if link_target.is_absolute() {
                return Err(RpcError::Ctl(CtlError::SymlinkRefused(src_path)));
            }
            let canon_root = fs::canonicalize(root)
                .map_err(|err| io_err(format!("canonicalize '{}'", root.display()), err))?;
            let canon_target = fs::canonicalize(&src_path).map_err(|err| {
                io_err(
                    format!("canonicalize symlink '{}'", src_path.display()),
                    err,
                )
            })?;
            if !canon_target.starts_with(&canon_root) {
                return Err(RpcError::Ctl(CtlError::SymlinkRefused(src_path)));
            }
            symlink(&link_target, &dst_path)
                .map_err(|err| io_err(format!("preserve symlink '{}'", dst_path.display()), err))?;
            count += 1;
            continue;
        }

        if meta.is_dir() {
            DirBuilder::new()
                .mode(dir_mode)
                .create(&dst_path)
                .map_err(|err| io_err(format!("mkdir '{}'", dst_path.display()), err))?;
            count += copy_dir_tree(
                &src_path,
                &dst_path,
                depth + 1,
                dir_mode,
                exec_mode,
                file_mode,
                bundle_root,
            )?;
        } else if meta.is_file() {
            let mut reader = open_regular_nofollow(&src_path)?;
            let fd_meta = reader
                .metadata()
                .map_err(|err| io_err(format!("fstat '{}'", src_path.display()), err))?;
            let target_mode = if (fd_meta.permissions().mode() & 0o111) != 0 {
                exec_mode
            } else {
                file_mode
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
                "refusing non-regular file '{}' inside directory tree",
                src_path.display()
            )));
        }
    }
    Ok(count)
}

// ============================================================================
// One Canonical Version (`owo activate`, `.activate.lock`, `release.json`,
// native Darwin `renamex_np(RENAME_SWAP)`, DR continuity, `lsregister`)
// ============================================================================

/// Exclusive advisory file lock guarding `$OWO_HOME/global/releases/.activate.lock`.
#[derive(Debug)]
pub struct ActivateLock {
    file: fs::File,
}

impl Drop for ActivateLock {
    fn drop(&mut self) {
        // Explicitly unlock the open file description before closing so a concurrent
        // `fork()` in another thread (prior to `exec()` closing `O_CLOEXEC` descriptors)
        // cannot hold the BSD `flock` past `ActivateLock::drop`.
        // SAFETY: `self.file.as_raw_fd()` is a live open file descriptor owned by `self`.
        let _ = unsafe { flock(self.file.as_raw_fd(), FLOCK_LOCK_UN) };
    }
}

/// Acquires an exclusive non-blocking `flock` on `$OWO_HOME/global/releases/.activate.lock`.
pub fn acquire_activate_lock(releases_dir: &Path) -> Result<ActivateLock, RpcError> {
    reject_traversal(releases_dir, "releases_dir")?;
    let _ = check_not_symlink(releases_dir)?;
    let lock_path = releases_dir.join(ACTIVATE_LOCK_FILENAME);
    let _ = check_not_symlink(&lock_path)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW)
        .open(&lock_path)
        .map_err(|err| io_err(format!("open activate lock '{}'", lock_path.display()), err))?;

    // SAFETY: `file.as_raw_fd()` is a live open file descriptor owned by `file`, and
    // `FLOCK_LOCK_EX | FLOCK_LOCK_NB` are valid `flock(2)` operation flags.
    let rc = unsafe { flock(file.as_raw_fd(), FLOCK_LOCK_EX | FLOCK_LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            return Err(RpcError::Protocol(format!(
                "another OwO activation, update, or rollback holds '{}' — wait for it to finish and retry",
                lock_path.display()
            )));
        }
        return Err(io_err(format!("flock '{}'", lock_path.display()), err));
    }
    Ok(ActivateLock { file })
}

/// Formats `unix_secs` as compact UTC `YYYYMMDDTHHMMSSZ` (pure integer civil-from-days math).
#[must_use]
pub fn format_utc_compact_timestamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let sod = unix_secs % 86_400;
    let hour = sod / 3_600;
    let minute = (sod % 3_600) / 60;
    let second = sod % 60;

    // Howard Hinnant's civil_from_days algorithm (exact Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

fn normalize_sha12(sha_hint: Option<&str>) -> String {
    let hex: String = sha_hint
        .unwrap_or("")
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(12)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex.is_empty() {
        "000000000000".to_owned()
    } else if hex.len() < 12 {
        format!("{hex:0<12}")
    } else {
        hex
    }
}

/// Allocates the next chronological release ID `YYYYMMDDTHHMMSSZ-<seq>-<sha12>` under `releases_dir`.
#[must_use]
pub fn next_chronological_release_id(
    releases_dir: &Path,
    now_ms: u64,
    sha_hint: Option<&str>,
) -> String {
    let ts = format_utc_compact_timestamp(now_ms / 1_000);
    let sha12 = normalize_sha12(sha_hint);
    let prefix = format!("{ts}-");
    let mut max_seq: u64 = 0;
    if let Ok(entries) = fs::read_dir(releases_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if let Some(rest) = name.strip_prefix(&prefix) {
                    if let Some((seq_str, _)) = rest.split_once('-') {
                        if let Ok(parsed) = seq_str.parse::<u64>() {
                            max_seq = max_seq.max(parsed);
                        }
                    }
                }
            }
        }
    }
    let mut seq = max_seq.saturating_add(1);
    loop {
        let candidate = format!("{ts}-{seq:04}-{sha12}");
        if !releases_dir.join(&candidate).exists() {
            return candidate;
        }
        seq = seq.saturating_add(1);
    }
}

/// Structured metadata written to `$OWO_HOME/global/releases/<id>/release.json` (`0600`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseMetadata {
    pub schema_version: u32,
    pub release_id: String,
    pub created_unix_ms: u64,
    pub source: String,
    pub previous_release_id: Option<String>,
    pub commits: BTreeMap<String, String>,
    pub apps: BTreeMap<String, Value>,
    pub extra: Map<String, Value>,
}

impl ReleaseMetadata {
    /// Serializes release metadata to JSON, preserving forward-tolerant `extra` keys.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let mut obj = self.extra.clone();
        obj.insert(
            "schema_version".to_owned(),
            Value::from(self.schema_version),
        );
        obj.insert(
            "release_id".to_owned(),
            Value::String(self.release_id.clone()),
        );
        obj.insert(
            "created_unix_ms".to_owned(),
            Value::from(self.created_unix_ms),
        );
        obj.insert("source".to_owned(), Value::String(self.source.clone()));
        if let Some(ref prev) = self.previous_release_id {
            obj.insert(
                "previous_release_id".to_owned(),
                Value::String(prev.clone()),
            );
        } else {
            obj.insert("previous_release_id".to_owned(), Value::Null);
        }
        let commits_map: Map<String, Value> = self
            .commits
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        obj.insert("commits".to_owned(), Value::Object(commits_map));
        let apps_map: Map<String, Value> = self
            .apps
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        obj.insert("apps".to_owned(), Value::Object(apps_map));
        Value::Object(obj)
    }
}

/// Reads and validates `<release_dir>/release.json` if present (`O_NOFOLLOW`, bounded size).
pub fn read_release_metadata(release_dir: &Path) -> Result<Option<ReleaseMetadata>, RpcError> {
    let path = release_dir.join(RELEASE_METADATA_FILENAME);
    if check_not_symlink(&path)?.is_none() {
        return Ok(None);
    }
    let mut obj = read_json_object_bounded(&path, MAX_RELEASE_METADATA_BYTES, "release.json")?;
    let schema_version = obj
        .remove("schema_version")
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(1);
    let release_id = obj
        .remove("release_id")
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| {
            release_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_owned()
        });
    let created_unix_ms = obj
        .remove("created_unix_ms")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let source = obj
        .remove("source")
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());
    let previous_release_id = match obj.remove("previous_release_id") {
        Some(Value::String(s)) if !s.is_empty() => Some(s),
        _ => None,
    };
    let mut commits = BTreeMap::new();
    if let Some(Value::Object(map)) = obj.remove("commits") {
        for (k, v) in map {
            if let Some(s) = v.as_str() {
                commits.insert(k, s.to_owned());
            }
        }
    }
    let mut apps = BTreeMap::new();
    if let Some(Value::Object(map)) = obj.remove("apps") {
        for (k, v) in map {
            apps.insert(k, v);
        }
    }
    Ok(Some(ReleaseMetadata {
        schema_version,
        release_id,
        created_unix_ms,
        source,
        previous_release_id,
        commits,
        apps,
        extra: obj,
    }))
}

/// Atomically writes `<release_dir>/release.json` with `0600` permissions.
pub fn write_release_metadata(release_dir: &Path, meta: &ReleaseMetadata) -> Result<(), RpcError> {
    let encoded = serde_json::to_vec_pretty(&meta.to_json_value())
        .map_err(|err| RpcError::Protocol(format!("serialize release.json: {err}")))?;
    write_atomic_0600(
        &release_dir.join(RELEASE_METADATA_FILENAME),
        &encoded,
        "release-meta",
    )
}

/// Injectable platform seam for `codesign` DR continuity checks and `lsregister` updates.
pub trait AppSwapSystem {
    fn verify_bundle_signature(&mut self, staged_app: &Path) -> Result<(), RpcError>;
    fn read_designated_requirement(
        &mut self,
        existing_app: &Path,
    ) -> Result<Option<String>, RpcError>;
    fn verify_dr_continuity(
        &mut self,
        staged_app: &Path,
        existing_dr: &str,
    ) -> Result<(), RpcError>;
    fn lsregister_unregister(&mut self, bundle_path: &Path) -> Result<(), RpcError>;
    fn lsregister_register(&mut self, bundle_path: &Path) -> Result<(), RpcError>;
}

/// Production macOS `codesign` + `lsregister` implementation.
#[derive(Debug, Default)]
pub struct SystemAppSwapper;

impl SystemAppSwapper {
    fn extract_dr_expression(raw: &str) -> Option<String> {
        for line in raw.lines() {
            if let Some((_, rhs)) = line.split_once("designated =>") {
                let expr = rhs.trim();
                // Skip ad-hoc cdhash requirements (with or without leading identifier) that never
                // preserve cross-build continuity.
                if expr.is_empty() || expr.starts_with("cdhash ") || expr.contains(" cdhash ") {
                    return None;
                }
                return Some(expr.to_owned());
            }
        }
        None
    }
}

/// Verifies that any `subject.OU` embedded in a bundle's Designated Requirement agrees with
/// `TeamIdentifier` from `codesign -dvv`. Fails closed on mismatched, malformed, or conflicting OU.
pub fn verify_bundle_dr_matches_team_id(
    staged_app: &Path,
    dvv_output: &str,
    dr_output: &str,
) -> Result<(), RpcError> {
    let info = crate::doctor_backup::parse_codesign_output(true, dvv_output, dr_output);
    let Some(dr) = info.designated_requirement.as_deref() else {
        return Ok(());
    };
    if !dr.contains("subject.OU") {
        return Ok(());
    }
    let Some(dr_ou) = crate::doctor_backup::extract_dr_subject_ou(dr) else {
        return Err(RpcError::Protocol(format!(
            "staged bundle '{}' has malformed or conflicting subject.OU in Designated Requirement",
            staged_app.display()
        )));
    };
    match info.team_id.as_deref() {
        Some(tid) if tid == dr_ou => Ok(()),
        Some(tid) => Err(RpcError::Protocol(format!(
            "staged bundle '{}' Designated Requirement subject.OU '{}' does not match TeamIdentifier '{}'",
            staged_app.display(),
            dr_ou,
            tid
        ))),
        None => Err(RpcError::Protocol(format!(
            "staged bundle '{}' Designated Requirement requires subject.OU '{}' but TeamIdentifier is unset",
            staged_app.display(),
            dr_ou
        ))),
    }
}

/// Selects the pre-swap Designated Requirement continuity constraint for an existing `.app` bundle.
///
/// Healthy installs preserve their exact existing DR. Legacy broken installs whose cryptographic
/// on-disk seal is intact (`strict_seal_ok`) but whose own DR fails `-v` (`!strict_v_ok`) solely
/// because `DR subject.OU != TeamIdentifier` synthesize a strict same-Identifier + same-TeamID
/// continuity requirement so a valid build from the same Apple Team heals the install in one shot
/// while still rejecting cross-team or wrong-identifier swaps.
#[must_use]
pub fn select_continuity_dr(
    existing_dr_raw: &str,
    existing_dvv: &str,
    strict_seal_ok: bool,
    strict_v_ok: bool,
) -> Option<String> {
    let expr = SystemAppSwapper::extract_dr_expression(existing_dr_raw)?;
    if !strict_v_ok && strict_seal_ok {
        let info =
            crate::doctor_backup::parse_codesign_output(false, existing_dvv, existing_dr_raw);
        if let (Some(dr_ou), Some(team_id), Some(identifier)) = (
            crate::doctor_backup::extract_dr_subject_ou(&expr),
            info.team_id.as_deref(),
            info.identifier.as_deref(),
        ) {
            let id_valid = !identifier.is_empty()
                && identifier
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
            let team_valid =
                !team_id.is_empty() && team_id.bytes().all(|b| b.is_ascii_alphanumeric());
            if !info.is_adhoc
                && expr.contains("anchor apple generic")
                && dr_ou != team_id
                && id_valid
                && team_valid
            {
                return Some(format!(
                    "identifier \"{identifier}\" and anchor apple generic and certificate leaf[subject.OU] = \"{team_id}\""
                ));
            }
        }
    }
    Some(expr)
}

impl AppSwapSystem for SystemAppSwapper {
    fn verify_bundle_signature(&mut self, staged_app: &Path) -> Result<(), RpcError> {
        let out = Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", "-v", "--"])
            .arg(staged_app)
            .output()
            .map_err(|err| io_err("run codesign --verify", err))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(RpcError::Protocol(format!(
                "staged bundle '{}' failed strict codesign verification: {stderr}",
                staged_app.display()
            )));
        }
        let dvv_out = Command::new("/usr/bin/codesign")
            .args(["-dvv", "--"])
            .arg(staged_app)
            .output()
            .map_err(|err| io_err("run codesign -dvv", err))?;
        if !dvv_out.status.success() {
            let stderr = String::from_utf8_lossy(&dvv_out.stderr).trim().to_owned();
            return Err(RpcError::Protocol(format!(
                "staged bundle '{}' failed codesign -dvv metadata inspection: {stderr}",
                staged_app.display()
            )));
        }
        let dr_out = Command::new("/usr/bin/codesign")
            .args(["-d", "-r-", "--"])
            .arg(staged_app)
            .output()
            .map_err(|err| io_err("run codesign -d -r-", err))?;
        if !dr_out.status.success() {
            let stderr = String::from_utf8_lossy(&dr_out.stderr).trim().to_owned();
            return Err(RpcError::Protocol(format!(
                "staged bundle '{}' failed codesign -d -r- DR inspection: {stderr}",
                staged_app.display()
            )));
        }
        let dvv_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&dvv_out.stdout),
            String::from_utf8_lossy(&dvv_out.stderr)
        );
        let dr_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&dr_out.stdout),
            String::from_utf8_lossy(&dr_out.stderr)
        );
        verify_bundle_dr_matches_team_id(staged_app, &dvv_text, &dr_text)?;
        Ok(())
    }

    fn read_designated_requirement(
        &mut self,
        existing_app: &Path,
    ) -> Result<Option<String>, RpcError> {
        let out = Command::new("/usr/bin/codesign")
            .args(["-d", "-r-", "--"])
            .arg(existing_app)
            .output()
            .map_err(|err| io_err("run codesign -d -r-", err))?;
        if !out.status.success() {
            // Unsigned existing app has no DR continuity requirement to preserve.
            return Ok(None);
        }
        let dr_raw = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let strict_v_out = Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", "-v", "--"])
            .arg(existing_app)
            .output()
            .map_err(|err| io_err("run codesign --verify -v", err))?;
        if strict_v_out.status.success() {
            return Ok(Self::extract_dr_expression(&dr_raw));
        }
        let strict_seal_out = Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", "--"])
            .arg(existing_app)
            .output()
            .map_err(|err| io_err("run codesign --verify", err))?;
        if !strict_seal_out.status.success() {
            return Ok(Self::extract_dr_expression(&dr_raw));
        }
        let dvv_out = Command::new("/usr/bin/codesign")
            .args(["-dvv", "--"])
            .arg(existing_app)
            .output()
            .map_err(|err| io_err("run codesign -dvv", err))?;
        if !dvv_out.status.success() {
            return Ok(Self::extract_dr_expression(&dr_raw));
        }
        let dvv_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&dvv_out.stdout),
            String::from_utf8_lossy(&dvv_out.stderr)
        );
        Ok(select_continuity_dr(&dr_raw, &dvv_text, true, false))
    }

    fn verify_dr_continuity(
        &mut self,
        staged_app: &Path,
        existing_dr: &str,
    ) -> Result<(), RpcError> {
        let req_flag = format!("-R={existing_dr}");
        let out = Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", "-v", &req_flag, "--"])
            .arg(staged_app)
            .output()
            .map_err(|err| io_err("run codesign --verify -R", err))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(RpcError::Protocol(format!(
                "pre-swap Designated Requirement continuity check failed for '{}' against '{}': {stderr}",
                staged_app.display(),
                existing_dr
            )));
        }
        Ok(())
    }

    fn lsregister_unregister(&mut self, bundle_path: &Path) -> Result<(), RpcError> {
        if !Path::new(LSREGISTER_PATH).is_file() {
            return Ok(());
        }
        let _ = Command::new(LSREGISTER_PATH)
            .arg("-u")
            .arg(bundle_path)
            .output();
        Ok(())
    }

    fn lsregister_register(&mut self, bundle_path: &Path) -> Result<(), RpcError> {
        if !Path::new(LSREGISTER_PATH).is_file() {
            return Ok(());
        }
        let out = Command::new(LSREGISTER_PATH)
            .arg("-f")
            .arg(bundle_path)
            .output()
            .map_err(|err| io_err("run lsregister -f", err))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(RpcError::Protocol(format!(
                "lsregister -f failed for '{}': {stderr}",
                bundle_path.display()
            )));
        }
        Ok(())
    }
}

/// Validates `OWO_APP_LAUNCH` fail-closed and resolves the single canonical applications directory
/// (`/Applications`, falling back to `~/Applications` only when `/Applications` is unwritable).
///
/// Returns `(canonical_dir, secondary_dir_to_clean)`.
pub fn resolve_canonical_apps_dir(
    explicit: Option<&Path>,
    home: Option<&Path>,
    app_launch_env: Option<&str>,
) -> Result<(PathBuf, Option<PathBuf>), RpcError> {
    if let Some(dir) = explicit {
        reject_traversal(dir, "--apps-dir")?;
        let _ = check_not_symlink(dir)?;
        return Ok((dir.to_path_buf(), None));
    }

    if let Some(raw) = app_launch_env.filter(|v| !v.is_empty()) {
        if raw == "forbid" {
            return Err(RpcError::Protocol(format!(
                "refusing to touch host /Applications: {OWO_APP_LAUNCH_ENV}=forbid is set (pass --apps-dir <temp> in tests)"
            )));
        }
        return Err(RpcError::Protocol(format!(
            "refusing to touch host /Applications: unsupported {OWO_APP_LAUNCH_ENV} value '{raw}' (expected unset/empty or 'forbid')"
        )));
    }

    let system_apps = PathBuf::from("/Applications");
    if is_dir_writable_access(&system_apps) {
        let user_apps = home.map(|h| h.join("Applications"));
        return Ok((system_apps, user_apps));
    }

    let Some(home_dir) = home else {
        return Err(RpcError::Protocol(
            "/Applications is not writable and HOME is unset; cannot determine canonical applications directory".to_owned(),
        ));
    };
    let user_apps = home_dir.join("Applications");
    reject_traversal(&user_apps, "user Applications dir")?;
    Ok((user_apps, None))
}

fn is_dir_writable_access(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated path string and `ACCESS_W_OK` is a valid mode.
    unsafe { access(c_path.as_ptr(), ACCESS_W_OK) == 0 }
}

/// Atomically swaps two directories on the same filesystem via Darwin `renamex_np(RENAME_SWAP)`.
pub fn atomic_swap_directories(a: &Path, b: &Path) -> Result<(), RpcError> {
    #[cfg(target_os = "macos")]
    {
        let c_a = CString::new(a.as_os_str().as_bytes()).map_err(|_| {
            RpcError::InvalidArgument(format!("path contains interior NUL: '{}'", a.display()))
        })?;
        let c_b = CString::new(b.as_os_str().as_bytes()).map_err(|_| {
            RpcError::InvalidArgument(format!("path contains interior NUL: '{}'", b.display()))
        })?;
        // SAFETY: Both `c_a` and `c_b` are valid NUL-terminated C strings live for the call,
        // and `DARWIN_RENAME_SWAP` (`RENAME_SWAP = 0x2`) is a valid `renamex_np` flag on macOS.
        let rc = unsafe { renamex_np(c_a.as_ptr(), c_b.as_ptr(), DARWIN_RENAME_SWAP) };
        if rc != 0 {
            return Err(io_err(
                format!(
                    "renamex_np(RENAME_SWAP) '{}' <-> '{}'",
                    a.display(),
                    b.display()
                ),
                io::Error::last_os_error(),
            ));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let parent = b.parent().ok_or_else(|| {
            RpcError::InvalidArgument(format!("'{}' has no parent directory", b.display()))
        })?;
        let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".owo-swap-old.{}.{seq}", std::process::id()));
        fs::rename(b, &tmp).map_err(|err| io_err(format!("stage old '{}'", b.display()), err))?;
        if let Err(err) = fs::rename(a, b) {
            let _ = fs::rename(&tmp, b);
            return Err(io_err(format!("swap into '{}'", b.display()), err));
        }
        fs::rename(&tmp, a).map_err(|err| io_err(format!("finish swap '{}'", a.display()), err))?;
        Ok(())
    }
}

/// Options for [`swap_app_bundle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapAppOptions {
    pub bundle_name: String,
    pub apps_dir: PathBuf,
    pub archive_dir: Option<PathBuf>,
    pub skip_dr_check: bool,
    pub skip_lsregister: bool,
    pub unregister_paths: Vec<PathBuf>,
}

/// Structured outcome from [`swap_app_bundle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSwapReport {
    pub bundle_name: String,
    pub canonical_path: PathBuf,
    pub archive_path: Option<PathBuf>,
    pub swapped_existing: bool,
    pub dr_verified: bool,
    pub unregistered_paths: Vec<PathBuf>,
}

impl AppSwapReport {
    /// Serializes this app swap report to JSON.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let unregistered: Vec<Value> = self
            .unregistered_paths
            .iter()
            .map(|p| Value::String(p.display().to_string()))
            .collect();
        json!({
            "bundle_name": self.bundle_name,
            "canonical_path": self.canonical_path.display().to_string(),
            "archive_path": self.archive_path.as_ref().map(|p| p.display().to_string()),
            "swapped_existing": self.swapped_existing,
            "dr_verified": self.dr_verified,
            "unregistered_paths": unregistered,
        })
    }
}

fn validate_app_bundle_name(name: &str) -> Result<&str, RpcError> {
    if name.is_empty()
        || name.len() > 128
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.starts_with('.')
        || !name.ends_with(".app")
    {
        return Err(RpcError::InvalidArgument(format!(
            "invalid .app bundle name '{name}'"
        )));
    }
    let stem = name.strip_suffix(".app").unwrap_or("");
    if stem.is_empty() || stem == "." || stem == ".." {
        return Err(RpcError::InvalidArgument(format!(
            "invalid .app bundle stem in '{name}'"
        )));
    }
    Ok(stem)
}

fn copy_app_bundle_tree(src_dir: &Path, dst_dir: &Path) -> Result<(), RpcError> {
    let _ = copy_dir_tree(src_dir, dst_dir, 0, 0o755, 0o755, 0o644, Some(src_dir))?;
    Ok(())
}

fn move_dir_cross_fs(src: &Path, dst: &Path) -> Result<(), RpcError> {
    if check_not_symlink(dst)?.is_some() {
        fs::remove_dir_all(dst)
            .map_err(|err| io_err(format!("remove old archive '{}'", dst.display()), err))?;
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(18) => {
            // EXDEV (cross-device link): stage a clean copy into destination then remove source.
            let mut guard = TempPathGuard::dir(dst.to_path_buf());
            DirBuilder::new()
                .mode(0o700)
                .create(dst)
                .map_err(|e| io_err(format!("mkdir archive '{}'", dst.display()), e))?;
            copy_app_bundle_tree(src, dst)?;
            guard.disarm();
            fs::remove_dir_all(src)
                .map_err(|e| io_err(format!("cleanup swapped dir '{}'", src.display()), e))?;
            Ok(())
        }
        Err(err) => Err(io_err(
            format!("move '{}' -> '{}'", src.display(), dst.display()),
            err,
        )),
    }
}

/// Atomically swaps `staged_app` into `<apps_dir>/<bundle_name>` via Darwin `renamex_np(RENAME_SWAP)`,
/// verifying strict signature + pre-swap DR continuity, refusing SystemExtensions replacement,
/// archiving any replaced bundle as non-`.app` (`<archive_dir>/<Stem>.archive` + `.metadata_never_index`),
/// and updating LaunchServices via `lsregister -u` / `lsregister -f`.
pub fn swap_app_bundle(
    staged_app: &Path,
    opts: &SwapAppOptions,
    sys: &mut dyn AppSwapSystem,
) -> Result<AppSwapReport, RpcError> {
    reject_traversal(staged_app, "staged app")?;
    reject_traversal(&opts.apps_dir, "--apps-dir")?;
    let stem = validate_app_bundle_name(&opts.bundle_name)?;

    let Some(staged_meta) = check_not_symlink(staged_app)? else {
        return Err(RpcError::InvalidArgument(format!(
            "staged bundle '{}' does not exist",
            staged_app.display()
        )));
    };
    if !staged_meta.is_dir() || !staged_app.join("Contents/Info.plist").is_file() {
        return Err(RpcError::InvalidArgument(format!(
            "staged bundle '{}' is not a valid macOS .app bundle (missing Contents/Info.plist)",
            staged_app.display()
        )));
    }
    if staged_app
        .join("Contents/Library/SystemExtensions")
        .exists()
    {
        return Err(RpcError::Protocol(format!(
            "refusing to swap bundle '{}' containing a SystemExtension",
            staged_app.display()
        )));
    }

    ensure_external_dir(&opts.apps_dir)?;
    let canonical_path = opts.apps_dir.join(&opts.bundle_name);
    let existing_meta = check_not_symlink(&canonical_path)?;
    let has_existing = existing_meta.is_some();
    if let Some(ref meta) = existing_meta {
        if !meta.is_dir() {
            return Err(RpcError::InvalidArgument(format!(
                "canonical app target '{}' exists and is not a directory",
                canonical_path.display()
            )));
        }
        if canonical_path
            .join("Contents/Library/SystemExtensions")
            .exists()
        {
            return Err(RpcError::Protocol(format!(
                "refusing to replace '{}' because it contains a SystemExtension",
                canonical_path.display()
            )));
        }
    }

    let mut dr_verified = false;
    if !opts.skip_dr_check {
        sys.verify_bundle_signature(staged_app)?;
        if has_existing {
            if let Some(existing_dr) = sys.read_designated_requirement(&canonical_path)? {
                sys.verify_dr_continuity(staged_app, &existing_dr)?;
                dr_verified = true;
            }
        }
    }

    // Stage into a hidden non-`.app` sibling in `apps_dir` so LaunchServices / Spotlight never
    // index the transient staging copy and `renamex_np(RENAME_SWAP)` runs on the same volume.
    let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging_sibling = opts
        .apps_dir
        .join(format!(".{stem}.swap.{}.{seq}", std::process::id()));
    let mut staging_guard = TempPathGuard::dir(staging_sibling);
    DirBuilder::new()
        .mode(0o755)
        .create(staging_guard.path())
        .map_err(|err| {
            io_err(
                format!(
                    "create app staging dir '{}'",
                    staging_guard.path().display()
                ),
                err,
            )
        })?;
    copy_app_bundle_tree(staged_app, staging_guard.path())?;

    let mut archive_path = None;
    if has_existing {
        atomic_swap_directories(staging_guard.path(), &canonical_path)?;
        // `staging_guard.path()` now contains the PREVIOUS bundle (already stripped of `.app`).
        if let Some(ref archive_dir) = opts.archive_dir {
            let archive_result: Result<PathBuf, RpcError> = (|| {
                reject_traversal(archive_dir, "--archive-dir")?;
                ensure_dir_0700(archive_dir)?;
                let sentinel = archive_dir.join(METADATA_NEVER_INDEX_FILENAME);
                if check_not_symlink(&sentinel)?.is_none() {
                    write_atomic_0600(&sentinel, b"", "never-index")?;
                }
                let target_archive = archive_dir.join(format!("{stem}.archive"));
                move_dir_cross_fs(staging_guard.path(), &target_archive)?;
                Ok(target_archive)
            })();
            match archive_result {
                Ok(target_archive) => {
                    staging_guard.disarm();
                    archive_path = Some(target_archive);
                }
                Err(err) => {
                    // Compensating swap-back so a failed archive write NEVER deletes the user's
                    // previous `.app` bundle when `staging_guard` drops.
                    if atomic_swap_directories(staging_guard.path(), &canonical_path).is_err() {
                        staging_guard.disarm();
                    }
                    return Err(err);
                }
            }
        }
    } else {
        fs::rename(staging_guard.path(), &canonical_path).map_err(|err| {
            io_err(
                format!(
                    "install canonical bundle '{}' -> '{}'",
                    staging_guard.path().display(),
                    canonical_path.display()
                ),
                err,
            )
        })?;
        staging_guard.disarm();
    }

    let mut unregistered_paths = Vec::new();
    if !opts.skip_lsregister {
        for legacy in &opts.unregister_paths {
            if legacy != &canonical_path {
                sys.lsregister_unregister(legacy)?;
                unregistered_paths.push(legacy.clone());
            }
        }
        sys.lsregister_register(&canonical_path)?;
    }

    Ok(AppSwapReport {
        bundle_name: opts.bundle_name.clone(),
        canonical_path,
        archive_path,
        swapped_existing: has_existing,
        dr_verified,
        unregistered_paths,
    })
}

/// Activation source mode for `owo activate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivateMode {
    FromHomebrew {
        prefix: Option<PathBuf>,
    },
    FromDir {
        from_dir: PathBuf,
    },
    SwapApp {
        staged_app: PathBuf,
        bundle_name: Option<String>,
    },
    ProbeHub,
}

/// Parsed CLI options for `owo activate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivateOptions {
    pub mode: ActivateMode,
    pub apps_dir: Option<PathBuf>,
    pub archive_dir: Option<PathBuf>,
    pub release_id: Option<String>,
    pub source: Option<String>,
    pub commits: BTreeMap<String, String>,
    pub skip_dr_check: bool,
    pub skip_lsregister: bool,
    pub dry_run: bool,
    pub lock_held: bool,
    pub unregister_paths: Vec<PathBuf>,
}

/// Structured report returned by [`execute_activate_with_swapper`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivateReport {
    pub ok: bool,
    pub dry_run: bool,
    pub source: String,
    pub release_id: String,
    pub release_dir: Option<PathBuf>,
    pub current_link: Option<PathBuf>,
    pub previous_release_id: Option<String>,
    pub materialized_files: usize,
    pub swapped_apps: Vec<AppSwapReport>,
}

impl ActivateReport {
    /// Serializes this activation report to JSON.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let apps: Vec<Value> = self
            .swapped_apps
            .iter()
            .map(AppSwapReport::to_json_value)
            .collect();
        json!({
            "ok": self.ok,
            "dry_run": self.dry_run,
            "source": self.source,
            "release_id": self.release_id,
            "release_dir": self.release_dir.as_ref().map(|p| p.display().to_string()),
            "current_link": self.current_link.as_ref().map(|p| p.display().to_string()),
            "previous_release_id": self.previous_release_id,
            "materialized_files": self.materialized_files,
            "swapped_apps": apps,
        })
    }
}

/// Parses `owo activate` CLI arguments.
pub fn parse_activate_args(args: &[String]) -> Result<ActivateOptions, RpcError> {
    let args = expand_eq_flags(args);
    let mut from_homebrew = false;
    let mut prefix: Option<PathBuf> = None;
    let mut from_dir: Option<PathBuf> = None;
    let mut swap_app: Option<PathBuf> = None;
    let mut bundle_name: Option<String> = None;
    let mut probe_hub = false;
    let mut apps_dir: Option<PathBuf> = None;
    let mut archive_dir: Option<PathBuf> = None;
    let mut release_id: Option<String> = None;
    let mut source: Option<String> = None;
    let mut commits: BTreeMap<String, String> = BTreeMap::new();
    let mut skip_dr_check = false;
    let mut skip_lsregister = false;
    let mut dry_run = false;
    let mut lock_held = false;
    let mut unregister_paths: Vec<PathBuf> = Vec::new();

    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--from-homebrew" => {
                from_homebrew = true;
                idx += 1;
            }
            "--prefix" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--prefix requires a directory path".to_owned())
                })?;
                let p = PathBuf::from(raw);
                reject_traversal(&p, "--prefix")?;
                prefix = Some(p);
                idx += 2;
            }
            "--from-dir" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--from-dir requires a directory path".to_owned())
                })?;
                let p = PathBuf::from(raw);
                reject_traversal(&p, "--from-dir")?;
                from_dir = Some(p);
                idx += 2;
            }
            "--swap-app" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--swap-app requires a .app bundle path".to_owned())
                })?;
                let p = PathBuf::from(raw);
                reject_traversal(&p, "--swap-app")?;
                swap_app = Some(p);
                idx += 2;
            }
            "--name" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--name requires a .app bundle name".to_owned())
                })?;
                let _ = validate_app_bundle_name(raw)?;
                bundle_name = Some(raw.clone());
                idx += 2;
            }
            "--probe-hub" => {
                probe_hub = true;
                idx += 1;
            }
            "--apps-dir" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--apps-dir requires a directory path".to_owned())
                })?;
                let p = PathBuf::from(raw);
                reject_traversal(&p, "--apps-dir")?;
                apps_dir = Some(p);
                idx += 2;
            }
            "--archive-dir" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--archive-dir requires a directory path".to_owned())
                })?;
                let p = PathBuf::from(raw);
                reject_traversal(&p, "--archive-dir")?;
                archive_dir = Some(p);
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
            "--source" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--source requires a label".to_owned())
                })?;
                let _ = validate_safe_filename(raw, "--source")?;
                source = Some(raw.clone());
                idx += 2;
            }
            "--commit" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument(
                        "--commit requires <product>=<sha> (e.g. core=<sha>)".to_owned(),
                    )
                })?;
                let Some((k, v)) = raw.split_once('=') else {
                    return Err(RpcError::InvalidArgument(format!(
                        "invalid --commit '{raw}' (expected <product>=<sha>)"
                    )));
                };
                let _ = validate_safe_filename(k, "--commit product")?;
                if v.is_empty() || !v.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err(RpcError::InvalidArgument(format!(
                        "invalid --commit sha '{v}'"
                    )));
                }
                commits.insert(k.to_owned(), v.to_ascii_lowercase());
                idx += 2;
            }
            "--unregister" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--unregister requires a path".to_owned())
                })?;
                let p = PathBuf::from(raw);
                reject_traversal(&p, "--unregister")?;
                unregister_paths.push(p);
                idx += 2;
            }
            "--no-dr-check" => {
                skip_dr_check = true;
                idx += 1;
            }
            "--no-lsregister" => {
                skip_lsregister = true;
                idx += 1;
            }
            "--dry-run" => {
                dry_run = true;
                idx += 1;
            }
            "--lock-held" => {
                lock_held = true;
                idx += 1;
            }
            other => {
                return Err(RpcError::InvalidArgument(format!(
                    "unknown activate option '{other}' (usage: owo activate <--from-homebrew | --from-dir <path> | --swap-app <bundle.app> | --probe-hub>)"
                )));
            }
        }
    }

    let mode_count = usize::from(from_homebrew)
        + usize::from(from_dir.is_some())
        + usize::from(swap_app.is_some())
        + usize::from(probe_hub);
    if mode_count != 1 {
        return Err(RpcError::InvalidArgument(
            "specify exactly one of --from-homebrew, --from-dir <path>, --swap-app <bundle.app>, or --probe-hub".to_owned(),
        ));
    }

    let mode = if from_homebrew {
        ActivateMode::FromHomebrew { prefix }
    } else if let Some(dir) = from_dir {
        ActivateMode::FromDir { from_dir: dir }
    } else if let Some(app) = swap_app {
        ActivateMode::SwapApp {
            staged_app: app,
            bundle_name,
        }
    } else {
        ActivateMode::ProbeHub
    };

    Ok(ActivateOptions {
        mode,
        apps_dir,
        archive_dir,
        release_id,
        source,
        commits,
        skip_dr_check,
        skip_lsregister,
        dry_run,
        lock_held,
        unregister_paths,
    })
}

fn infer_homebrew_prefix(explicit: Option<&Path>) -> Result<PathBuf, RpcError> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Some(env_prefix) = std::env::var_os("HOMEBREW_PREFIX").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_prefix);
        reject_traversal(&p, "HOMEBREW_PREFIX")?;
        return Ok(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cursor = exe.as_path();
        while let Some(parent) = cursor.parent() {
            if parent.file_name().and_then(|n| n.to_str()) == Some("bin") {
                if let Some(prefix) = parent.parent() {
                    if prefix.join("Cellar").is_dir() || prefix.join("libexec").is_dir() {
                        return Ok(prefix.to_path_buf());
                    }
                }
            }
            if parent.file_name().and_then(|n| n.to_str()) == Some("Cellar") {
                if let Some(prefix) = parent.parent() {
                    return Ok(prefix.to_path_buf());
                }
            }
            cursor = parent;
        }
    }
    Err(RpcError::InvalidArgument(
        "could not resolve Homebrew prefix; pass --prefix <dir> or set HOMEBREW_PREFIX".to_owned(),
    ))
}

fn copy_regular_file_materialized(
    src: &Path,
    dst: &Path,
    allowed_root: Option<&Path>,
    allow_deref_within_root: bool,
    executable: bool,
) -> Result<(), RpcError> {
    let resolved = if allow_deref_within_root {
        let canon = fs::canonicalize(src)
            .map_err(|err| io_err(format!("canonicalize '{}'", src.display()), err))?;
        if let Some(root) = allowed_root {
            let canon_root = fs::canonicalize(root)
                .map_err(|err| io_err(format!("canonicalize root '{}'", root.display()), err))?;
            if !canon.starts_with(&canon_root) {
                return Err(RpcError::Protocol(format!(
                    "refusing symlink '{}' escaping allowed prefix '{}'",
                    src.display(),
                    root.display()
                )));
            }
        }
        canon
    } else {
        let Some(meta) = check_not_symlink(src)? else {
            return Err(RpcError::InvalidArgument(format!(
                "source file '{}' does not exist",
                src.display()
            )));
        };
        if !meta.is_file() {
            return Err(RpcError::InvalidArgument(format!(
                "source '{}' is not a regular file",
                src.display()
            )));
        }
        src.to_path_buf()
    };

    let mut reader = open_regular_nofollow(&resolved)?;
    let mode = if executable { 0o700 } else { 0o600 };
    if let Some(parent) = dst.parent() {
        ensure_dir_0700(parent)?;
    }
    if check_not_symlink(dst)?.is_some() {
        fs::remove_file(dst).map_err(|err| io_err(format!("replace '{}'", dst.display()), err))?;
    }
    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(O_NOFOLLOW)
        .open(dst)
        .map_err(|err| io_err(format!("create '{}'", dst.display()), err))?;
    writer
        .set_permissions(fs::Permissions::from_mode(mode))
        .map_err(|err| io_err(format!("chmod '{}'", dst.display()), err))?;
    io::copy(&mut reader, &mut writer)
        .map_err(|err| io_err(format!("copy '{}'", resolved.display()), err))?;
    writer
        .sync_all()
        .map_err(|err| io_err(format!("fsync '{}'", dst.display()), err))?;
    Ok(())
}

fn copy_tree_materialized(
    src_dir: &Path,
    dst_dir: &Path,
    allowed_root: Option<&Path>,
    allow_deref: bool,
    depth: usize,
) -> Result<usize, RpcError> {
    if depth > MAX_RELEASE_TREE_DEPTH {
        return Err(RpcError::InvalidArgument(format!(
            "directory '{}' exceeds max nesting depth ({MAX_RELEASE_TREE_DEPTH})",
            src_dir.display()
        )));
    }
    ensure_dir_0700(dst_dir)?;
    let mut count = 0usize;
    for entry_res in fs::read_dir(src_dir)
        .map_err(|err| io_err(format!("read_dir '{}'", src_dir.display()), err))?
    {
        let entry = entry_res
            .map_err(|err| io_err(format!("read_dir entry '{}'", src_dir.display()), err))?;
        let src_path = entry.path();
        let name = entry.file_name();
        let meta = if allow_deref {
            fs::metadata(&src_path)
                .map_err(|err| io_err(format!("stat '{}'", src_path.display()), err))?
        } else {
            let sm = fs::symlink_metadata(&src_path)
                .map_err(|err| io_err(format!("lstat '{}'", src_path.display()), err))?;
            if sm.file_type().is_symlink() {
                return Err(RpcError::Ctl(CtlError::SymlinkRefused(src_path)));
            }
            sm
        };
        let dst_path = dst_dir.join(&name);
        if meta.is_dir() {
            if allow_deref {
                if let Some(root) = allowed_root {
                    let canon_root = fs::canonicalize(root).map_err(|err| {
                        io_err(format!("canonicalize root '{}'", root.display()), err)
                    })?;
                    let canon_dir = fs::canonicalize(&src_path).map_err(|err| {
                        io_err(format!("canonicalize dir '{}'", src_path.display()), err)
                    })?;
                    if !canon_dir.starts_with(&canon_root) {
                        return Err(RpcError::Protocol(format!(
                            "refusing directory symlink '{}' escaping allowed prefix '{}'",
                            src_path.display(),
                            root.display()
                        )));
                    }
                }
            }
            count +=
                copy_tree_materialized(&src_path, &dst_path, allowed_root, allow_deref, depth + 1)?;
        } else if meta.is_file() {
            let exec = (meta.permissions().mode() & 0o111) != 0;
            copy_regular_file_materialized(&src_path, &dst_path, allowed_root, allow_deref, exec)?;
            count += 1;
        }
    }
    Ok(count)
}

fn is_owo_libexec_entry(fname: &str) -> bool {
    fname.starts_with("owo") || matches!(fname, "cutting-edge-worker.sh" | "cutting_edge.py")
}

fn check_source_subdir(dir: &Path, from_homebrew: bool) -> Result<bool, RpcError> {
    if from_homebrew {
        Ok(dir.is_dir())
    } else {
        Ok(check_not_symlink(dir)?.is_some_and(|m| m.is_dir()))
    }
}

fn materialize_canonical_release(
    src_root: &Path,
    staging_dir: &Path,
    from_homebrew: bool,
) -> Result<(usize, Vec<(String, PathBuf)>), RpcError> {
    if !from_homebrew {
        let _ = check_not_symlink(src_root)?;
    }
    let bin_dst = staging_dir.join("bin");
    let libexec_dst = staging_dir.join("libexec");
    let components_dst = staging_dir.join("share").join("owo").join("components");
    ensure_dir_0700(&bin_dst)?;
    ensure_dir_0700(&libexec_dst)?;
    ensure_dir_0700(&components_dst)?;

    let allowed = if from_homebrew { Some(src_root) } else { None };
    let mut count = 0usize;

    // 1. Canonical CLI & hub binaries -> `bin/{owo,owod}` (zero symlinks).
    let bin_sub = src_root.join("bin");
    let has_bin_sub = check_source_subdir(&bin_sub, from_homebrew)?;
    for bin_name in ["owo", "owod"] {
        let mut candidates = Vec::new();
        if has_bin_sub {
            candidates.push(bin_sub.join(bin_name));
        }
        if from_homebrew {
            candidates.push(
                src_root
                    .join("opt")
                    .join("owo-core")
                    .join("bin")
                    .join(bin_name),
            );
        }
        candidates.push(src_root.join(bin_name));
        if let Some(found) = candidates.iter().find(|p| p.exists()) {
            copy_regular_file_materialized(
                found,
                &bin_dst.join(bin_name),
                allowed,
                from_homebrew,
                true,
            )?;
            count += 1;
        }
    }

    // 2. Canonical daemons & updater helpers -> `libexec/<daemon>` (STRICTLY omitting GUI app
    //    binaries `owo-mux`, `owo-buddy-app`, `owo-speak`, `owo-macrosd`, `owo-frame` and root-level dupes).
    let mut libexec_dirs: Vec<PathBuf> = Vec::new();
    let direct_libexec = src_root.join("libexec");
    if check_source_subdir(&direct_libexec, from_homebrew)? {
        libexec_dirs.push(direct_libexec);
    }
    if from_homebrew {
        for formula in ["owo-core", "owo-buddy"] {
            let opt_libexec = src_root.join("opt").join(formula).join("libexec");
            if opt_libexec.is_dir() {
                libexec_dirs.push(opt_libexec);
            }
        }
    }
    for dir in libexec_dirs {
        for entry_res in fs::read_dir(&dir)
            .map_err(|err| io_err(format!("read_dir '{}'", dir.display()), err))?
        {
            let entry = entry_res
                .map_err(|err| io_err(format!("read_dir entry '{}'", dir.display()), err))?;
            let Some(fname) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                continue;
            };
            if fname.starts_with('.') || GUI_APP_BINARIES.contains(&fname.as_str()) {
                continue;
            }
            if matches!(fname.as_str(), "owo" | "owod") {
                continue;
            }
            // Under shared `$HOMEBREW_PREFIX/libexec`, copy strictly OwO-owned executables so
            // unrelated third-party formula binaries or external symlinks are never touched.
            if from_homebrew && !is_owo_libexec_entry(&fname) {
                continue;
            }
            let src_path = entry.path();
            let is_file = if from_homebrew {
                fs::metadata(&src_path).is_ok_and(|m| m.is_file())
            } else {
                check_not_symlink(&src_path)?.is_some_and(|m| m.is_file())
            };
            if !is_file {
                continue;
            }
            copy_regular_file_materialized(
                &src_path,
                &libexec_dst.join(&fname),
                allowed,
                from_homebrew,
                true,
            )?;
            count += 1;
        }
    }
    // Copy updater worker helpers if present in root of `--from-dir` or `bin/`.
    for helper in ["cutting-edge-worker.sh", "cutting_edge.py"] {
        if !libexec_dst.join(helper).exists() {
            let src_helper = src_root.join(helper);
            if src_helper.exists() {
                copy_regular_file_materialized(
                    &src_helper,
                    &libexec_dst.join(helper),
                    allowed,
                    from_homebrew,
                    true,
                )?;
                count += 1;
            }
        }
    }

    // 3. Component manifests -> `share/owo/components/<service_id>.json`.
    let mut comp_dirs = Vec::new();
    let primary_comps = src_root.join("share").join("owo").join("components");
    if !from_homebrew {
        if check_source_subdir(&src_root.join("share"), false)?
            && check_source_subdir(&src_root.join("share").join("owo"), false)?
            && check_source_subdir(&primary_comps, false)?
        {
            comp_dirs.push(primary_comps);
        }
    } else if primary_comps.is_dir() {
        comp_dirs.push(primary_comps);
    }
    if from_homebrew {
        for formula in ["owo-core", "owo-buddy"] {
            let opt_comps = src_root
                .join("opt")
                .join(formula)
                .join("share")
                .join("owo")
                .join("components");
            if opt_comps.is_dir() {
                comp_dirs.push(opt_comps);
            }
        }
    }
    for dir in comp_dirs {
        for entry_res in fs::read_dir(&dir)
            .map_err(|err| io_err(format!("read_dir '{}'", dir.display()), err))?
        {
            let entry = entry_res
                .map_err(|err| io_err(format!("read_dir entry '{}'", dir.display()), err))?;
            let Some(fname) = entry.file_name().to_str().map(ToOwned::to_owned) else {
                continue;
            };
            if !fname.ends_with(".json") || fname.starts_with('.') {
                continue;
            }
            copy_regular_file_materialized(
                &entry.path(),
                &components_dst.join(&fname),
                allowed,
                from_homebrew,
                false,
            )?;
            count += 1;
        }
    }

    // 4. Optional biome & buddy packs -> `share/owo/{packs/biomes,buddies}`.
    let mut pack_roots = vec![src_root.join("share").join("owo")];
    if from_homebrew {
        pack_roots.push(
            src_root
                .join("opt")
                .join("owo-core")
                .join("share")
                .join("owo"),
        );
        pack_roots.push(
            src_root
                .join("opt")
                .join("owo-buddy")
                .join("share")
                .join("owo"),
        );
    }
    for proot in pack_roots {
        let biomes = proot.join("packs").join("biomes");
        if check_source_subdir(&biomes, from_homebrew)? {
            count += copy_tree_materialized(
                &biomes,
                &staging_dir
                    .join("share")
                    .join("owo")
                    .join("packs")
                    .join("biomes"),
                allowed,
                from_homebrew,
                0,
            )?;
        }
        let buddies = proot.join("buddies");
        if check_source_subdir(&buddies, from_homebrew)? {
            count += copy_tree_materialized(
                &buddies,
                &staging_dir.join("share").join("owo").join("buddies"),
                allowed,
                from_homebrew,
                0,
            )?;
        }
    }

    // 5. Discover any staged `OwO *.app` bundles in `src_root` (to swap into canonical `/Applications`,
    //    NEVER left as `.app` copies inside `releases/<id>/`).
    let mut staged_apps = Vec::new();
    for app_name in MANAGED_APP_BUNDLES {
        let candidate = src_root.join(app_name);
        if candidate.is_dir()
            && !candidate.is_symlink()
            && candidate.join("Contents/Info.plist").is_file()
        {
            staged_apps.push(((*app_name).to_owned(), candidate));
        }
    }

    Ok((count, staged_apps))
}

fn swap_and_dedupe_app(
    staged_app: &Path,
    bundle_name: &str,
    canonical_apps_dir: &Path,
    secondary_dir: Option<&Path>,
    archive_dir: Option<PathBuf>,
    opts: &ActivateOptions,
    swapper: &mut dyn AppSwapSystem,
) -> Result<AppSwapReport, RpcError> {
    let mut unregister_paths = opts.unregister_paths.clone();
    let mut safe_secondary_dup: Option<PathBuf> = None;
    if let Some(sec) = secondary_dir {
        let dup = sec.join(bundle_name);
        if let Some(meta) = check_not_symlink(&dup)? {
            if meta.is_dir() && dup != canonical_apps_dir.join(bundle_name) {
                if dup.join("Contents/Library/SystemExtensions").exists() {
                    return Err(RpcError::Protocol(format!(
                        "refusing to remove duplicate '{}' because it contains a SystemExtension",
                        dup.display()
                    )));
                }
                unregister_paths.push(dup.clone());
                safe_secondary_dup = Some(dup);
            }
        }
    }
    let report = swap_app_bundle(
        staged_app,
        &SwapAppOptions {
            bundle_name: bundle_name.to_owned(),
            apps_dir: canonical_apps_dir.to_path_buf(),
            archive_dir,
            skip_dr_check: opts.skip_dr_check,
            skip_lsregister: opts.skip_lsregister,
            unregister_paths,
        },
        swapper,
    )?;
    if let Some(dup) = safe_secondary_dup {
        let _ = fs::remove_dir_all(&dup);
    }
    Ok(report)
}

fn rollback_swapped_apps(
    swapped: &[AppSwapReport],
    opts: &ActivateOptions,
    swapper: &mut dyn AppSwapSystem,
) {
    for rep in swapped.iter().rev() {
        if let Some(ref archive_path) = rep.archive_path {
            if archive_path.is_dir() {
                if let Some(apps_dir) = rep.canonical_path.parent() {
                    let _ = swap_app_bundle(
                        archive_path,
                        &SwapAppOptions {
                            bundle_name: rep.bundle_name.clone(),
                            apps_dir: apps_dir.to_path_buf(),
                            archive_dir: None,
                            skip_dr_check: true,
                            skip_lsregister: opts.skip_lsregister,
                            unregister_paths: Vec::new(),
                        },
                        swapper,
                    );
                }
            }
        } else if !rep.swapped_existing && rep.canonical_path.is_dir() {
            let _ = swapper.lsregister_unregister(&rep.canonical_path);
            let _ = fs::remove_dir_all(&rep.canonical_path);
        }
    }
}

/// Executes `owo activate` (`--from-homebrew`, `--from-dir`, `--swap-app`, or `--probe-hub`).
pub fn execute_activate_with_swapper(
    owo_home: &Path,
    opts: &ActivateOptions,
    swapper: &mut dyn AppSwapSystem,
) -> Result<ActivateReport, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    let _ = check_not_symlink(owo_home)?;

    if let ActivateMode::SwapApp {
        ref staged_app,
        ref bundle_name,
    } = opts.mode
    {
        let resolved_name = match bundle_name {
            Some(name) => name.clone(),
            None => staged_app
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| {
                    RpcError::InvalidArgument(format!(
                        "cannot infer .app bundle name from '{}'",
                        staged_app.display()
                    ))
                })?
                .to_owned(),
        };
        let _ = validate_app_bundle_name(&resolved_name)?;
        let Some(staged_meta) = check_not_symlink(staged_app)? else {
            return Err(RpcError::InvalidArgument(format!(
                "staged bundle '{}' does not exist",
                staged_app.display()
            )));
        };
        if !staged_meta.is_dir() || !staged_app.join("Contents/Info.plist").is_file() {
            return Err(RpcError::InvalidArgument(format!(
                "staged bundle '{}' is not a valid macOS .app bundle (missing Contents/Info.plist)",
                staged_app.display()
            )));
        }
        let releases_dir = owo_home.join("global").join("releases");
        let _lock = if !opts.dry_run && !opts.lock_held {
            check_no_symlink_components_under(owo_home, &releases_dir)?;
            ensure_dir_0700(&releases_dir)?;
            Some(acquire_activate_lock(&releases_dir)?)
        } else {
            None
        };
        let home_env = std::env::var_os("HOME").map(PathBuf::from);
        let app_launch_env = std::env::var(OWO_APP_LAUNCH_ENV).ok();
        let (canonical_apps_dir, secondary_dir) = resolve_canonical_apps_dir(
            opts.apps_dir.as_deref(),
            home_env.as_deref(),
            app_launch_env.as_deref(),
        )?;
        if opts.dry_run {
            return Ok(ActivateReport {
                ok: true,
                dry_run: true,
                source: "swap-app".to_owned(),
                release_id: String::new(),
                release_dir: None,
                current_link: None,
                previous_release_id: None,
                materialized_files: 0,
                swapped_apps: Vec::new(),
            });
        }
        let swap_report = swap_and_dedupe_app(
            staged_app,
            &resolved_name,
            &canonical_apps_dir,
            secondary_dir.as_deref(),
            opts.archive_dir.clone(),
            opts,
            swapper,
        )?;
        return Ok(ActivateReport {
            ok: true,
            dry_run: false,
            source: "swap-app".to_owned(),
            release_id: String::new(),
            release_dir: None,
            current_link: None,
            previous_release_id: None,
            materialized_files: 0,
            swapped_apps: vec![swap_report],
        });
    }

    let (src_root, from_homebrew, default_source) = match &opts.mode {
        ActivateMode::FromHomebrew { prefix } => {
            (infer_homebrew_prefix(prefix.as_deref())?, true, "homebrew")
        }
        ActivateMode::FromDir { from_dir } => (from_dir.clone(), false, "dir"),
        ActivateMode::SwapApp { .. } | ActivateMode::ProbeHub => {
            return Err(RpcError::InvalidArgument(
                "unsupported activate mode in execute_activate_with_swapper".to_owned(),
            ));
        }
    };
    if !src_root.is_dir() {
        return Err(RpcError::InvalidArgument(format!(
            "activation source '{}' is not an existing directory",
            src_root.display()
        )));
    }

    let releases_dir = owo_home.join("global").join("releases");
    check_no_symlink_components_under(owo_home, &releases_dir)?;
    if !opts.dry_run {
        ensure_dir_0700(&releases_dir)?;
    }
    let _activate_lock = if !opts.dry_run && !opts.lock_held {
        Some(acquire_activate_lock(&releases_dir)?)
    } else {
        None
    };

    let current_link = releases_dir.join("current");
    let previous_target = read_release_symlink_or_reject_non_symlink(&current_link)?;
    let previous_release_id = previous_target
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned);

    let created_ms = now_unix_ms();
    let sha_hint = opts.commits.get("core").map(String::as_str);
    let release_id = match &opts.release_id {
        Some(explicit) => {
            validate_release_id(explicit, "--release-id")?;
            explicit.clone()
        }
        None => next_chronological_release_id(&releases_dir, created_ms, sha_hint),
    };
    let source_label = opts
        .source
        .clone()
        .unwrap_or_else(|| default_source.to_owned());
    let final_release_dir = releases_dir.join(&release_id);

    if opts.dry_run {
        return Ok(ActivateReport {
            ok: true,
            dry_run: true,
            source: source_label,
            release_id,
            release_dir: Some(final_release_dir),
            current_link: Some(current_link),
            previous_release_id,
            materialized_files: 0,
            swapped_apps: Vec::new(),
        });
    }

    if check_not_symlink(&final_release_dir)?.is_some() {
        return Err(RpcError::InvalidArgument(format!(
            "release directory '{}' already exists",
            final_release_dir.display()
        )));
    }

    let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging_path = releases_dir.join(format!(".activate.{}.{seq}", std::process::id()));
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

    let (materialized_files, staged_apps) =
        materialize_canonical_release(&src_root, staging_guard.path(), from_homebrew)?;
    if materialized_files == 0 && staged_apps.is_empty() {
        return Err(RpcError::InvalidArgument(format!(
            "activation source '{}' contained zero canonical OwO artifacts to materialize",
            src_root.display()
        )));
    }

    // Commit staged files into `final_release_dir` BEFORE swapping `.app` bundles so `apps-archive/`
    // paths persisted in `release.json` are permanent and never point at a transient `.activate.*` dir.
    fs::rename(staging_guard.path(), &final_release_dir).map_err(|err| {
        io_err(
            format!(
                "commit activated release '{}' -> '{}'",
                staging_guard.path().display(),
                final_release_dir.display()
            ),
            err,
        )
    })?;
    staging_guard.disarm();
    fsync_dir(&releases_dir)?;

    let mut swapped_apps: Vec<AppSwapReport> = Vec::new();
    let mut apps_meta = BTreeMap::new();
    let commit_result: Result<(), RpcError> = (|| {
        if !staged_apps.is_empty() {
            let home_env = std::env::var_os("HOME").map(PathBuf::from);
            let app_launch_env = std::env::var(OWO_APP_LAUNCH_ENV).ok();
            let (canonical_apps_dir, secondary_dir) = resolve_canonical_apps_dir(
                opts.apps_dir.as_deref(),
                home_env.as_deref(),
                app_launch_env.as_deref(),
            )?;
            let archive_dir = opts
                .archive_dir
                .clone()
                .unwrap_or_else(|| final_release_dir.join(APPS_ARCHIVE_DIRNAME));
            for (app_name, app_src) in staged_apps {
                let report = swap_and_dedupe_app(
                    &app_src,
                    &app_name,
                    &canonical_apps_dir,
                    secondary_dir.as_deref(),
                    Some(archive_dir.clone()),
                    opts,
                    swapper,
                )?;
                apps_meta.insert(app_name, report.to_json_value());
                swapped_apps.push(report);
            }
        }

        let meta = ReleaseMetadata {
            schema_version: 1,
            release_id: release_id.clone(),
            created_unix_ms: created_ms,
            source: source_label.clone(),
            previous_release_id: previous_release_id.clone(),
            commits: opts.commits.clone(),
            apps: apps_meta,
            extra: Map::new(),
        };
        write_release_metadata(&final_release_dir, &meta)?;
        atomic_swap_symlink(&releases_dir, &current_link, Path::new(&release_id))?;
        Ok(())
    })();

    if let Err(err) = commit_result {
        // Restore any already-swapped `.app` bundles BEFORE removing `final_release_dir`
        // (and its `apps-archive/`).
        rollback_swapped_apps(&swapped_apps, opts, swapper);
        let _ = fs::remove_dir_all(&final_release_dir);
        return Err(err);
    }

    Ok(ActivateReport {
        ok: true,
        dry_run: false,
        source: source_label,
        release_id,
        release_dir: Some(final_release_dir),
        current_link: Some(current_link),
        previous_release_id,
        materialized_files,
        swapped_apps,
    })
}

/// CLI entrypoint for `owo activate`.
pub fn run_activate_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let opts = parse_activate_args(args)?;
    if matches!(opts.mode, ActivateMode::ProbeHub) {
        let socket_path = resolve_socket_path()?;
        let mut checker = SocketHealthChecker::new(socket_path);
        match checker.check_health(Duration::from_secs(3))? {
            HealthProbe::Healthy { detail } => {
                let ident = extract_hub_identity(&detail);
                return write_pretty_json(
                    stdout,
                    &json!({
                        "healthy": true,
                        "hub_pid": ident.and_then(|i| i.hub_pid),
                        "hub_epoch": ident.and_then(|i| i.hub_epoch),
                        "detail": detail,
                    }),
                );
            }
            HealthProbe::Pending { reason } => {
                return Err(RpcError::Protocol(format!("hub health pending: {reason}")));
            }
            HealthProbe::Unhealthy { reason } => {
                return Err(RpcError::Protocol(format!("hub unhealthy: {reason}")));
            }
        }
    }

    let owo_home = resolve_owo_home()?;
    let mut swapper = SystemAppSwapper;
    let report = execute_activate_with_swapper(&owo_home, &opts, &mut swapper)?;
    write_pretty_json(stdout, &report.to_json_value())
}
