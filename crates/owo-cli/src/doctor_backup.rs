//! Self-healing `owo doctor [--fix]` and manifest-driven `owo backup` / `owo restore`
//! (`CHARTER.md` §§4, 7, 10.1).
//!
//! Discovers component SQLite databases dynamically from `owo-component.json` manifests'
//! `storage.sqlite_dbs[]` list (zero hardcoded DB list, zero `rusqlite` dependency).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub use owo_ctl::manifest::{KeepAlivePolicy, ProcessType};
use owo_ctl::{
    is_valid_service_id, parse_legacy_owo_toml, resolve_socket_path, validate_socket_path,
    CtlError, ErrorCode, ServiceCallParams, LEGACY_TOML_IMPORT_TAG,
};
use serde_json::{json, Map, Value};

use crate::daemon_cmd::{
    check_launch_agents_full, check_launchctl_env, DaemonEnv, LaunchctlRunner,
    SystemLaunchctlRunner, OWO_LAUNCHCTL_ENV,
};
use crate::lifecycle::{
    atomic_restore_db_from_snapshot, read_db_versions_file, read_sqlite_header_user_version,
    write_db_versions_file, DbVersionRecord, DB_VERSIONS_FILENAME,
};
use crate::rpc_client::{RpcClient, RpcError};
use crate::{
    append_suffix, check_no_symlink_components_under, check_not_symlink, copy_atomic_0600,
    ensure_dir_0700, ensure_external_dir, harden_regular_file_0600, io_err,
    is_socket_actively_listening, now_unix_ms, open_regular_nofollow, read_json_object_bounded,
    reject_traversal, resolve_owo_home, validate_safe_filename, validate_safe_rel_path,
    validate_safe_rel_path_max, write_atomic_0600_external, write_pretty_json,
};

/// Maximum `Info.plist` or backup manifest size accepted (`64 KiB`).
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

/// Maximum legacy v1 `~/.config/owo/owo.toml` size accepted for migration (`256 KiB`).
const MAX_LEGACY_TOML_BYTES: u64 = 256 * 1024;

/// RPC timeout for `config.import_batch` during `owo doctor --fix` legacy `owo.toml` migration.
const LEGACY_MIGRATION_RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded read timeout when probing `service.health` from `owo doctor`.
const DOCTOR_HEALTH_RPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Extended RPC timeout used only when `owo doctor --fix` invokes `service.start`.
const DOCTOR_START_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Extended RPC timeout used for sequential TCC `request_permission` calls (`15 s`).
const DOCTOR_TCC_RPC_TIMEOUT: Duration = Duration::from_secs(15);

/// Hard timeout for executing a `kind: "command"` doctor probe (`5 s`).
const DOCTOR_COMMAND_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Hard stdout/stderr capture cap for `kind: "command"` doctor probes (`64 KiB`).
const DOCTOR_COMMAND_PROBE_MAX_BYTES: usize = 64 * 1024;

/// Environment variable forbidding GUI app / System Settings launches in tests.
const OWO_APP_LAUNCH_ENV: &str = "OWO_APP_LAUNCH";

/// Monotonic counter for unique atomic shim symlink staging names.
static SHIM_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// First-party `owo-core` service IDs expected to share the same release version and `build_commit`.
/// Companion repos (`speak`, `macros`, `harness`, `frame`) and third-party plugins version independently.
const CORE_ALIGNMENT_SERVICE_IDS: &[&str] =
    &["ptyd", "auth", "buddy", "hw", "stats", "mux", "updater"];

/// Known OwO daemon and companion executable basenames tracked for duplicate-process detection.
const KNOWN_OWO_PROCESS_NAMES: &[&str] = &[
    "owod",
    "owo-ptyd",
    "owo-authd",
    "owo-buddyd",
    "owo-hw-broker",
    "owo-stats",
    "owo-updater",
    "owo-mux",
    "owo-buddy-app",
    "owo-speak",
    "owo-speakd",
    "owo-macrosd",
    "owo-frame",
    "owo-printd",
    "owo-osrsd",
];

/// Maximum `archive_rel_path` length (`"dbs/"` + `service_id` (<=32) + `"/"` + `rel_path` (<=256)).
const MAX_ARCHIVE_REL_PATH_BYTES: usize = 320;

/// Filename for backup archive metadata written inside each backup directory.
pub const BACKUP_MANIFEST_FILENAME: &str = "backup-manifest.json";

/// Required canonical subdirectories under `$OWO_HOME` (`CHARTER.md` §4).
const REQUIRED_LAYOUT_DIRS: &[&str] = &[
    "global",
    "global/db",
    "global/components",
    "global/captures",
    "global/run",
    "global/releases",
    "products",
];

/// Parsed `storage.sqlite_dbs[]` entry from an `owo-component.json` manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentSqliteDbSpec {
    pub name: String,
    pub rel_path: String,
    pub schema_version: u32,
    pub backup: bool,
    pub rollback: bool,
}

/// Parsed declarative `doctor.checks[]` probe from an `owo-component.json` manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentDoctorCheckSpec {
    pub id: String,
    pub kind: String,
    pub target_rel: Option<String>,
    pub fix_hint: Option<String>,
}

/// Validated `owo-component.json` v2 manifest subset needed for doctor, rollback, backup,
/// and declarative LaunchAgent bootstrap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentManifest {
    pub service_id: String,
    pub version: String,
    pub manifest_path: PathBuf,
    pub owning_root: PathBuf,
    pub app_bundle_path: Option<PathBuf>,
    pub executable_rel: Option<String>,
    pub launch_label: Option<String>,
    pub launch_bin_rel: Option<String>,
    pub launch_executable_rel: Option<String>,
    pub launch_args: Vec<String>,
    pub launch_env: BTreeMap<String, String>,
    pub launch_keep_alive: KeepAlivePolicy,
    pub launch_run_at_load: bool,
    pub launch_on_demand: bool,
    pub launch_process_type: ProcessType,
    pub launch_associated_bundle_identifiers: Vec<String>,
    pub bundle_name: Option<String>,
    pub sqlite_dbs: Vec<ComponentSqliteDbSpec>,
    pub doctor_bin_rel: Option<String>,
    pub doctor_args: Vec<String>,
    pub doctor_supports_fix: bool,
    pub doctor_checks: Vec<ComponentDoctorCheckSpec>,
    /// Prefix-relative private data directory under `$OWO_HOME`.
    pub data_dir_rel: Option<String>,
    /// When `true`, include this service in core version/commit alignment.
    pub doctor_core_alignment: bool,
}

impl ComponentManifest {
    /// Resolves the prefix-relative daemon binary path (`launch.bin_rel`, `launch.executable_rel`,
    /// or top-level `executable_rel`) against `owning_root`.
    #[must_use]
    pub fn resolved_daemon_bin(&self) -> Option<PathBuf> {
        let rel = self
            .launch_bin_rel
            .as_deref()
            .or(self.launch_executable_rel.as_deref())
            .or(self.executable_rel.as_deref())?;
        Some(self.owning_root.join(rel))
    }

    /// Returns `true` when this manifest declares a background daemon LaunchAgent (`launch.label`
    /// plus a prefix-relative binary) rather than an interactive `.app` bundle.
    #[must_use]
    pub fn is_daemon_launch_agent(&self) -> bool {
        self.launch_label.is_some()
            && self.resolved_daemon_bin().is_some()
            && self.bundle_name.is_none()
            && self.app_bundle_path.is_none()
    }
}

/// Priority-ordered roots scanned during multi-root `owo-component.json` discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManifestDiscoveryRoots {
    pub install_prefix: Option<PathBuf>,
    pub owo_home: PathBuf,
    pub app_bundle_dirs: Vec<PathBuf>,
    /// Optional legacy v1 `~/.config/owo/owo.toml` path inspected by `run_doctor_with_roots`.
    /// Set to `None` in explicit test roots so tests never touch the live user's `$HOME`.
    pub legacy_toml_path: Option<PathBuf>,
}

/// Optional colon-separated override for app bundle discovery directories (`/Applications`,
/// `~/Applications`). An explicitly set empty value (`OWO_APP_BUNDLE_DIRS=""`) disables host
/// `.app` bundle scanning for hermetic tests and CI.
pub const OWO_APP_BUNDLE_DIRS_ENV: &str = owo_ctl::manifest::ENV_APP_BUNDLE_DIRS;

fn map_manifest_err(err: CtlError) -> RpcError {
    match err {
        CtlError::InvalidParams(msg) => RpcError::InvalidArgument(msg),
        other => RpcError::Ctl(other),
    }
}

fn manifest_error_target(err: &CtlError, fallback: PathBuf) -> String {
    match err {
        CtlError::SymlinkRefused(path) | CtlError::InsecurePermissions { path, .. } => {
            path.display().to_string()
        }
        _ => fallback.display().to_string(),
    }
}

/// Builds the canonical priority-ordered multi-root discovery configuration:
/// 1. `<install_prefix>/share/owo/components/`
/// 2. `$OWO_HOME/global/components/`
/// 3. `/Applications/OwO *.app/Contents/Resources/owo-component.json`
/// 4. `~/Applications/OwO *.app/Contents/Resources/owo-component.json`
///
/// When `OWO_APP_BUNDLE_DIRS` is set, steps 3–4 are replaced by its colon-separated absolute
/// paths (or skipped entirely when `OWO_APP_BUNDLE_DIRS=""`).
pub fn default_manifest_discovery_roots(
    owo_home: &Path,
    explicit_prefix: Option<&Path>,
) -> Result<ManifestDiscoveryRoots, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    let install_prefix = resolve_install_prefix_opt(owo_home, explicit_prefix)?;
    let app_bundle_dirs = owo_ctl::manifest::parse_app_bundle_dirs(
        std::env::var_os(OWO_APP_BUNDLE_DIRS_ENV).as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
    .map_err(map_manifest_err)?;
    Ok(ManifestDiscoveryRoots {
        install_prefix,
        owo_home: owo_home.to_path_buf(),
        app_bundle_dirs,
        legacy_toml_path: default_legacy_owo_toml_path(),
    })
}

/// Options controlling [`run_doctor_with_options`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoctorOptions {
    pub fix: bool,
    pub strict: bool,
    pub prefix: Option<PathBuf>,
}

/// Parsed macOS `codesign` inspection summary for a binary or `.app` bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodesignInfo {
    pub valid: bool,
    pub is_adhoc: bool,
    pub identifier: Option<String>,
    pub team_id: Option<String>,
    pub hardened_runtime: bool,
    pub designated_requirement: Option<String>,
    pub detail: String,
}

/// Running host process record returned by [`HostInspector::list_processes`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunningProcess {
    pub pid: u32,
    pub executable: PathBuf,
    pub live_executable: Option<PathBuf>,
    pub executable_unlinked: bool,
}

impl RunningProcess {
    /// Returns the kernel-resolved live executable path when available, falling back to `ps` `comm`.
    #[must_use]
    pub fn effective_executable(&self) -> &Path {
        self.live_executable.as_deref().unwrap_or(&self.executable)
    }
}

/// Kernel-resolved live executable path state returned by [`resolve_live_pid_executable`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveExecutablePath {
    /// Kernel returned a live path for the process executable vnode.
    Path(PathBuf),
    /// `proc_pidpath` failed with `ENOENT`: the executable (or an ancestor) was unlinked.
    Unlinked,
    /// Non-macOS or transient/inaccessible error (`ESRCH`, `EPERM`, `EACCES`, invalid PID).
    Unavailable,
}

#[cfg(target_os = "macos")]
const DARWIN_PROC_PIDPATHINFO_MAXSIZE: usize = 4096;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn __error() -> *mut core::ffi::c_int;
    fn proc_pidpath(pid: i32, buffer: *mut core::ffi::c_void, buffersize: u32) -> i32;
}

/// Resolves the live kernel executable path for `pid` via Darwin `proc_pidpath` (zero dependencies).
#[must_use]
pub fn resolve_live_pid_executable(pid: u32) -> LiveExecutablePath {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let Ok(pid_i32) = i32::try_from(pid) else {
            return LiveExecutablePath::Unavailable;
        };
        if pid_i32 <= 0 {
            return LiveExecutablePath::Unavailable;
        }
        let mut buf = [0u8; DARWIN_PROC_PIDPATHINFO_MAXSIZE];
        let buf_len = u32::try_from(buf.len()).unwrap_or(4096);
        // SAFETY: `__error()` returns a valid thread-local `errno` pointer on macOS; clearing it
        // prevents a prior `ENOENT` from leaking if `proc_pidpath` returns `0` without setting it.
        // `buf` is a writable `4096`-byte stack buffer matching `buf_len`.
        let rc = unsafe {
            let err_ptr = __error();
            if !err_ptr.is_null() {
                *err_ptr = 0;
            }
            proc_pidpath(pid_i32, buf.as_mut_ptr().cast::<core::ffi::c_void>(), buf_len)
        };
        if rc > 0 {
            let len = usize::try_from(rc).unwrap_or(0).min(buf.len());
            let slice = &buf[..len];
            let trimmed = slice
                .iter()
                .position(|&b| b == 0)
                .map_or(slice, |nul| &slice[..nul]);
            if !trimmed.is_empty() {
                return LiveExecutablePath::Path(PathBuf::from(OsString::from_vec(
                    trimmed.to_vec(),
                )));
            }
            return LiveExecutablePath::Unavailable;
        }
        if io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
            LiveExecutablePath::Unlinked
        } else {
            LiveExecutablePath::Unavailable
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        LiveExecutablePath::Unavailable
    }
}

/// Bounded output from executing a component `kind: "command"` doctor probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandProbeOutput {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

/// Injectable host inspection and remediation seam for `owo doctor [--fix]`.
pub trait HostInspector {
    fn inspect_codesign(&mut self, target: &Path) -> Result<CodesignInfo, RpcError>;
    fn list_processes(&mut self) -> Result<Vec<RunningProcess>, RpcError>;
    fn read_bundle_version(&mut self, app_bundle: &Path) -> Result<Option<String>, RpcError>;
    fn open_settings_url(&mut self, url: &str) -> Result<(), RpcError>;
    fn run_command_probe(
        &mut self,
        bin_path: &Path,
        args: &[String],
        timeout: Duration,
        max_output_bytes: usize,
    ) -> Result<CommandProbeOutput, RpcError>;
}

/// Production macOS [`HostInspector`] invoking system `/usr/bin/codesign`, `/bin/ps`, and
/// `/usr/bin/open` without touching the network.
#[derive(Debug, Clone)]
pub struct SystemHostInspector {
    pub owo_home: PathBuf,
    pub socket_path: PathBuf,
}

impl SystemHostInspector {
    #[must_use]
    pub fn new(owo_home: PathBuf, socket_path: PathBuf) -> Self {
        Self {
            owo_home,
            socket_path,
        }
    }
}

impl HostInspector for SystemHostInspector {
    fn inspect_codesign(&mut self, target: &Path) -> Result<CodesignInfo, RpcError> {
        let verify_out = Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", "-v", "--"])
            .arg(target)
            .stdin(Stdio::null())
            .output()
            .map_err(|err| io_err("execute /usr/bin/codesign --verify", err))?;
        let dvv_out = Command::new("/usr/bin/codesign")
            .args(["-dvv", "--"])
            .arg(target)
            .stdin(Stdio::null())
            .output()
            .map_err(|err| io_err("execute /usr/bin/codesign -dvv", err))?;
        let dr_out = Command::new("/usr/bin/codesign")
            .args(["-d", "-r-", "--"])
            .arg(target)
            .stdin(Stdio::null())
            .output()
            .map_err(|err| io_err("execute /usr/bin/codesign -d -r-", err))?;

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
        let mut info = parse_codesign_output(verify_out.status.success(), &dvv_text, &dr_text);
        if !verify_out.status.success() {
            let err_msg = String::from_utf8_lossy(&verify_out.stderr)
                .trim()
                .to_owned();
            if !err_msg.is_empty() {
                info.detail = err_msg;
            }
        }
        Ok(info)
    }

    fn list_processes(&mut self) -> Result<Vec<RunningProcess>, RpcError> {
        let uid = owo_ctl::transport::current_euid().to_string();
        let out = Command::new("/bin/ps")
            .args(["-x", "-U", &uid, "-o", "pid=,comm="])
            .stdin(Stdio::null())
            .output()
            .map_err(|err| io_err("execute /bin/ps", err))?;
        if !out.status.success() {
            return Err(RpcError::Protocol(format!(
                "/bin/ps failed with exit {}",
                out.status.code().unwrap_or(1)
            )));
        }
        let mut procs = parse_ps_output(&String::from_utf8_lossy(&out.stdout));
        for proc_rec in &mut procs {
            match resolve_live_pid_executable(proc_rec.pid) {
                LiveExecutablePath::Path(live) => {
                    proc_rec.live_executable = Some(live);
                }
                LiveExecutablePath::Unlinked => {
                    proc_rec.executable_unlinked = true;
                }
                LiveExecutablePath::Unavailable => {}
            }
        }
        Ok(procs)
    }

    fn read_bundle_version(&mut self, app_bundle: &Path) -> Result<Option<String>, RpcError> {
        let plist = app_bundle.join("Contents").join("Info.plist");
        check_no_symlink_components_under(app_bundle, &plist)?;
        if check_not_symlink(&plist)?.is_none() {
            return Ok(None);
        }
        let mut raw = String::new();
        if open_regular_nofollow(&plist)?
            .take(MAX_MANIFEST_BYTES)
            .read_to_string(&mut raw)
            .is_ok()
        {
            if let Some(ver) = extract_plist_string_key(&raw, "CFBundleVersion")
                .or_else(|| extract_plist_string_key(&raw, "CFBundleShortVersionString"))
            {
                return Ok(Some(ver));
            }
        }
        Ok(None)
    }

    fn open_settings_url(&mut self, url: &str) -> Result<(), RpcError> {
        if !is_valid_settings_url(url) {
            return Err(RpcError::InvalidArgument(format!(
                "refusing invalid System Settings URL '{url}'"
            )));
        }
        check_app_launch_env(std::env::var_os(OWO_APP_LAUNCH_ENV).as_deref())?;
        let out = Command::new("/usr/bin/open")
            .args(["--", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .output()
            .map_err(|err| io_err("execute /usr/bin/open", err))?;
        if !out.status.success() {
            return Err(RpcError::Protocol(format!(
                "/usr/bin/open failed (exit {}): {}",
                out.status.code().unwrap_or(1),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }

    fn run_command_probe(
        &mut self,
        bin_path: &Path,
        args: &[String],
        timeout: Duration,
        max_output_bytes: usize,
    ) -> Result<CommandProbeOutput, RpcError> {
        run_command_probe_bounded(
            bin_path,
            args,
            &self.owo_home,
            &self.socket_path,
            timeout,
            max_output_bytes,
        )
    }
}

/// Optional host environment & injectable seams passed to [`run_doctor_with_host`].
pub struct DoctorHostContext<'a> {
    pub home: Option<PathBuf>,
    pub homebrew_prefix: Option<PathBuf>,
    pub daemon_env: Option<DaemonEnv>,
    pub launchctl: Option<&'a mut dyn LaunchctlRunner>,
    pub check_launchd_loaded: bool,
    pub inspect_live_processes: bool,
    pub run_codesign: bool,
    pub inspector: &'a mut dyn HostInspector,
}

/// Minimal fallback inspector used by [`run_doctor_with_roots`] so offline library callers run
/// `kind: "command"` probes hermetically without touching live host `codesign`, `ps`, or `open`.
struct LocalOnlyHostInspector {
    owo_home: PathBuf,
    socket_path: PathBuf,
}

impl HostInspector for LocalOnlyHostInspector {
    fn inspect_codesign(&mut self, _target: &Path) -> Result<CodesignInfo, RpcError> {
        Err(RpcError::Protocol(
            "codesign inspection unavailable in offline library mode".to_owned(),
        ))
    }

    fn list_processes(&mut self) -> Result<Vec<RunningProcess>, RpcError> {
        Ok(Vec::new())
    }

    fn read_bundle_version(&mut self, _app_bundle: &Path) -> Result<Option<String>, RpcError> {
        Ok(None)
    }

    fn open_settings_url(&mut self, _url: &str) -> Result<(), RpcError> {
        Err(RpcError::Protocol(
            "System Settings open unavailable in offline library mode".to_owned(),
        ))
    }

    fn run_command_probe(
        &mut self,
        bin_path: &Path,
        args: &[String],
        timeout: Duration,
        max_output_bytes: usize,
    ) -> Result<CommandProbeOutput, RpcError> {
        run_command_probe_bounded(
            bin_path,
            args,
            &self.owo_home,
            &self.socket_path,
            timeout,
            max_output_bytes,
        )
    }
}

/// Validates the `OWO_APP_LAUNCH` policy env var fail-closed.
///
/// Unset or empty allows opening System Settings / apps; `"forbid"` or any unrecognized value refuses.
pub fn check_app_launch_env(app_launch_env: Option<&OsStr>) -> Result<(), RpcError> {
    match app_launch_env {
        None => Ok(()),
        Some(val) if val.is_empty() => Ok(()),
        Some(val) if val == OsStr::new("forbid") => Err(RpcError::Protocol(format!(
            "refusing to open System Settings: {OWO_APP_LAUNCH_ENV}=forbid is set"
        ))),
        Some(other) => Err(RpcError::InvalidArgument(format!(
            "refusing to open System Settings: unsupported {OWO_APP_LAUNCH_ENV} value '{}' (expected unset/empty or 'forbid')",
            other.to_string_lossy()
        ))),
    }
}

/// Validates a macOS System Settings deep link fail-closed (`x-apple.systempreferences:` only).
#[must_use]
pub fn is_valid_settings_url(url: &str) -> bool {
    const PREFIX: &str = "x-apple.systempreferences:";
    let Some(rest) = url.strip_prefix(PREFIX) else {
        return false;
    };
    if rest.is_empty() || url.len() > 256 || rest.contains("..") {
        return false;
    }
    let bytes = rest.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes.iter().all(|&b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'?' | b'=' | b'&')
    })
}

/// Pure parser turning `codesign --verify`, `codesign -dvv`, and `codesign -d -r-` outputs into a
/// structured [`CodesignInfo`].
#[must_use]
pub fn parse_codesign_output(verify_ok: bool, dvv_output: &str, dr_output: &str) -> CodesignInfo {
    let mut identifier: Option<String> = None;
    let mut team_id: Option<String> = None;
    let mut is_adhoc = false;
    let mut hardened_runtime = false;

    for raw_line in dvv_output.lines() {
        let line = raw_line.trim();
        if let Some(val) = line.strip_prefix("Identifier=") {
            if !val.is_empty() {
                identifier = Some(val.to_owned());
            }
        } else if let Some(val) = line.strip_prefix("TeamIdentifier=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() && trimmed != "not set" {
                team_id = Some(trimmed.to_owned());
            }
        } else if line == "Signature=adhoc" {
            is_adhoc = true;
        } else if line.starts_with("CodeDirectory ") {
            if let Some(flags_idx) = line.find("flags=") {
                let after_flags = &line[flags_idx..];
                if let (Some(lp), Some(rp)) = (after_flags.find('('), after_flags.find(')')) {
                    if rp > lp {
                        for flag in after_flags[lp + 1..rp].split(',') {
                            match flag.trim() {
                                "runtime" => hardened_runtime = true,
                                "adhoc" => is_adhoc = true,
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }

    let designated_requirement = dr_output.lines().find_map(|line| {
        let trimmed = line.trim();
        trimmed
            .strip_prefix("designated =>")
            .map(|rhs| rhs.trim().to_owned())
            .filter(|rhs| !rhs.is_empty())
    });

    if team_id.is_none() && !is_adhoc && dvv_output.contains("Signature=adhoc") {
        is_adhoc = true;
    }

    let detail = if verify_ok {
        "codesign --verify --deep --strict -v passed".to_owned()
    } else {
        "codesign --verify --deep --strict -v failed".to_owned()
    };

    CodesignInfo {
        valid: verify_ok,
        is_adhoc,
        identifier,
        team_id,
        hardened_runtime,
        designated_requirement,
        detail,
    }
}

/// Extracts a single consistent `subject.OU` value from a macOS Designated Requirement string.
///
/// Accepts both quoted (`certificate leaf[subject.OU] = "TEAM123456"`) and unquoted
/// (`certificate leaf[subject.OU] = TEAM123456`) forms produced by `codesign -d -r-`.
/// Skips quoted string literals and `/* ... */` comments so embedded text cannot spoof a clause,
/// and fails closed (`None`) if any `subject.OU` clause is malformed or if clauses disagree.
#[must_use]
pub fn extract_dr_subject_ou(dr: &str) -> Option<String> {
    const KEY: &[u8] = b"subject.OU";
    let bytes = dr.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut found: Option<String> = None;

    while i < len {
        let b = bytes[i];
        if b == b'"' {
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let close = dr[i + 2..].find("*/")?;
            i = i + 2 + close + 2;
            continue;
        }
        if bytes[i..].starts_with(KEY) {
            if i == 0 || bytes[i - 1] != b'[' {
                return None;
            }
            let after_key = i + KEY.len();
            if bytes.get(after_key) != Some(&b']') {
                return None;
            }
            let mut j = after_key + 1;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) != Some(&b'=') {
                return None;
            }
            j += 1;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let token = if bytes.get(j) == Some(&b'"') {
                j += 1;
                let start = j;
                let end_rel = dr[start..].find('"')?;
                let tok = &dr[start..start + end_rel];
                j = start + end_rel + 1;
                tok
            } else {
                let start = j;
                while j < len && bytes[j].is_ascii_alphanumeric() {
                    j += 1;
                }
                let tok = &dr[start..j];
                if j < len
                    && !(bytes[j].is_ascii_whitespace()
                        || bytes[j] == b')'
                        || dr[j..].starts_with("/*"))
                {
                    return None;
                }
                tok
            };
            if token.is_empty() || !token.bytes().all(|c| c.is_ascii_alphanumeric()) {
                return None;
            }
            match &found {
                Some(prev) if prev != token => return None,
                None => found = Some(token.to_owned()),
                Some(_) => {}
            }
            i = j;
            continue;
        }
        i += 1;
    }

    found
}

/// Pure parser for `/bin/ps -x -U <uid> -o pid=,comm=` (and `pid=,command=` fallback).
#[must_use]
pub fn parse_ps_output(raw: &str) -> Vec<RunningProcess> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut split_iter = trimmed.splitn(2, char::is_whitespace);
        let Some(pid_str) = split_iter.next() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        let rest = split_iter.next().unwrap_or("").trim_start();
        if rest.is_empty() {
            continue;
        }
        // Only treat `.app/Contents/MacOS/` as part of the executable path when it belongs to the
        // command path itself (not an argument after a flag or non-bundle executable).
        let exe_str = if let Some(idx) = rest.find(".app/Contents/MacOS/") {
            let prefix_before_app = &rest[..idx];
            let first_token = rest.split_whitespace().next().unwrap_or("");
            let is_bundle_exe = !prefix_before_app.contains(" -")
                && (prefix_before_app.starts_with('/')
                    || prefix_before_app.ends_with(".app")
                    || !first_token.starts_with('/')
                    || first_token.ends_with(".app")
                    || prefix_before_app.starts_with("/Applications/")
                    || prefix_before_app.contains("/Applications/"));
            if is_bundle_exe && !first_token.starts_with("/usr/") && !first_token.starts_with("/bin/") {
                let after_macos = idx + ".app/Contents/MacOS/".len();
                match rest[after_macos..].find(char::is_whitespace) {
                    Some(rel_ws) => &rest[..after_macos + rel_ws],
                    None => rest,
                }
            } else {
                first_token
            }
        } else {
            match rest.find(char::is_whitespace) {
                Some(ws) => &rest[..ws],
                None => rest,
            }
        };
        out.push(RunningProcess {
            pid,
            executable: PathBuf::from(exe_str),
            live_executable: None,
            executable_unlinked: false,
        });
    }
    out
}

/// Extracts the `<string>` value of a top-level plist `<dict>` key (nesting depth 1).
///
/// Ignores nested `<dict>` entries (e.g. `EnvironmentVariables`) and requires `<string>` to
/// immediately follow `</key>` so malformed or shadowed keys never mask plist drift.
pub(crate) fn extract_plist_string_key(xml: &str, key: &str) -> Option<String> {
    let target_tag = format!("<key>{key}</key>");
    let mut dict_depth: usize = 0;
    let mut rest = xml;
    while let Some(lt) = rest.find('<') {
        let after_lt = &rest[lt..];
        if let Some(after) = after_lt.strip_prefix("<dict>") {
            dict_depth = dict_depth.saturating_add(1);
            rest = after;
        } else if let Some(after) = after_lt.strip_prefix("</dict>") {
            dict_depth = dict_depth.saturating_sub(1);
            rest = after;
        } else if dict_depth == 1 {
            if let Some(after_key) = after_lt.strip_prefix(&target_tag) {
                let after_open = after_key.trim_start().strip_prefix("<string>")?;
                let close_idx = after_open.find("</string>")?;
                let val = crate::daemon_cmd::xml_unescape(&after_open[..close_idx]);
                return (!val.is_empty()).then_some(val);
            }
            rest = &after_lt[1..];
        } else {
            rest = &after_lt[1..];
        }
    }
    None
}

/// Executes a validated `kind: "command"` probe binary directly (never via shell) with `O_NOFOLLOW`
/// metadata validation, a hard monotonic timeout (killing the entire process group on timeout), and
/// bounded stdout/stderr pipes that drain excess output without deadlocking.
pub fn run_command_probe_bounded(
    bin_path: &Path,
    args: &[String],
    owo_home: &Path,
    socket_path: &Path,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<CommandProbeOutput, RpcError> {
    reject_traversal(bin_path, "doctor command probe binary")?;
    let file = owo_ctl::manifest::open_regular_nofollow(bin_path).map_err(map_manifest_err)?;
    let meta = file.metadata().map_err(|err| {
        io_err(
            format!("fstat doctor command probe '{}'", bin_path.display()),
            err,
        )
    })?;
    let expected_uid = owo_ctl::transport::current_euid();
    let mode = meta.permissions().mode() & 0o7777;
    let allow_root = bin_path
        .strip_prefix(Path::new("/Applications"))
        .ok()
        .and_then(|rel| {
            let mut comps = rel.components();
            let first = match comps.next()? {
                Component::Normal(name) => Path::new("/Applications").join(name),
                _ => return None,
            };
            comps.next().is_some().then_some(first)
        })
        .is_some_and(|bundle| {
            owo_ctl::manifest::is_system_applications_bundle(&bundle)
                && bundle
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|n| n.starts_with("OwO ") && n.ends_with(".app"))
        });
    if !owo_ctl::manifest::is_trusted_bundle_owner_and_mode(
        meta.uid(),
        mode,
        expected_uid,
        allow_root,
    ) {
        return Err(RpcError::Ctl(owo_ctl::CtlError::InsecurePermissions {
            path: bin_path.to_path_buf(),
            mode,
            uid: meta.uid(),
            expected_uid,
            reason: "doctor command probe binary must be trusted-UID and not group/world writable"
                .into(),
        }));
    }
    if (mode & 0o111) == 0 {
        return Err(RpcError::InvalidArgument(format!(
            "doctor command probe '{}' is not executable (mode {mode:04o})",
            bin_path.display()
        )));
    }
    drop(file);

    let mut child = Command::new(bin_path)
        .args(args)
        .env("OWO_HOME", owo_home)
        .env("OWO_CTL_SOCK", socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|err| io_err(format!("spawn doctor probe '{}'", bin_path.display()), err))?;

    let child_pid = child.id();
    let stdout_reader = child.stdout.take().map(|pipe| {
        thread::spawn(move || read_bounded_and_drain(pipe, max_output_bytes))
    });
    let stderr_reader = child.stderr.take().map(|pipe| {
        thread::spawn(move || read_bounded_and_drain(pipe, max_output_bytes))
    });

    let deadline = Instant::now() + timeout;
    let mut exit_code: Option<i32> = None;
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = Some(status.code().unwrap_or(1));
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    // Kill the entire process group so grandchildren holding pipe FDs exit immediately.
                    let _ = Command::new("/bin/kill")
                        .args(["-KILL", "--", &format!("-{child_pid}")])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = Command::new("/bin/kill")
                    .args(["-KILL", "--", &format!("-{child_pid}")])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = child.kill();
                let _ = child.wait();
                return Err(io_err(
                    format!("wait for doctor probe '{}'", bin_path.display()),
                    err,
                ));
            }
        }
    }

    // On timeout, detach reader threads rather than blocking indefinitely if an orphan kept an FD open.
    let (stdout_bytes, stdout_trunc, stderr_bytes, stderr_trunc) = if timed_out {
        (Vec::new(), false, Vec::new(), false)
    } else {
        let (so, st) = stdout_reader
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let (eo, et) = stderr_reader
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        (so, st, eo, et)
    };

    Ok(CommandProbeOutput {
        exit_code,
        timed_out,
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        truncated: stdout_trunc || stderr_trunc,
    })
}

fn read_bounded_and_drain<R: Read>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
            Ok(n) => {
                if captured.len() < limit {
                    let take = n.min(limit - captured.len());
                    captured.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    (captured, truncated)
}

/// Resolved component SQLite database discovered dynamically from `storage.sqlite_dbs[]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredComponentDb {
    pub service_id: String,
    pub name: String,
    pub rel_path: String,
    pub full_path: PathBuf,
    pub schema_version: u32,
    pub backup: bool,
    pub rollback: bool,
}

/// Outcome of one `owo doctor` diagnostic check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheckResult {
    pub id: String,
    pub status: String,
    pub target: Option<String>,
    pub message: String,
    pub fix_hint: Option<String>,
}

/// Structured report returned by [`run_doctor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    pub ok: bool,
    pub fix_mode: bool,
    pub strict_mode: bool,
    pub components_scanned: usize,
    pub fixed_count: usize,
    pub warn_count: usize,
    pub failed_count: usize,
    pub checks: Vec<DoctorCheckResult>,
}

impl DoctorReport {
    /// Serializes this doctor report to structured JSON.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let checks: Vec<Value> = self
            .checks
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "status": c.status,
                    "target": c.target,
                    "message": c.message,
                    "fix_hint": c.fix_hint,
                })
            })
            .collect();
        json!({
            "ok": self.ok,
            "fix_mode": self.fix_mode,
            "strict_mode": self.strict_mode,
            "components_scanned": self.components_scanned,
            "fixed_count": self.fixed_count,
            "warn_count": self.warn_count,
            "failed_count": self.failed_count,
            "checks": checks,
        })
    }

    /// Appends `extra` checks and recomputes the counts and `ok`.
    pub fn push_checks(&mut self, extra: Vec<DoctorCheckResult>) {
        self.checks.extend(extra);
        let count = |status: &str| self.checks.iter().filter(|c| c.status == status).count();
        self.fixed_count = count("fixed");
        self.warn_count = count("warn");
        self.failed_count = count("failed");
        self.ok = self.failed_count == 0 && (!self.strict_mode || self.warn_count == 0);
    }
}

/// Metadata recorded for one database inside `backup-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupDbRecord {
    pub service_id: String,
    pub name: String,
    pub rel_path: String,
    pub archive_rel_path: String,
    pub user_version: u32,
    pub size_bytes: u64,
}

/// Structured report returned by [`execute_backup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    pub backup_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub databases: Vec<BackupDbRecord>,
}

impl BackupReport {
    /// Serializes this backup report to structured JSON.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        json!({
            "backup_dir": self.backup_dir.display().to_string(),
            "manifest_path": self.manifest_path.display().to_string(),
            "databases": backup_records_to_json(&self.databases),
        })
    }
}

/// Structured report returned by [`execute_restore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub backup_dir: PathBuf,
    pub restored: Vec<BackupDbRecord>,
}

impl RestoreReport {
    /// Serializes this restore report to structured JSON.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        json!({
            "backup_dir": self.backup_dir.display().to_string(),
            "restored": backup_records_to_json(&self.restored),
        })
    }
}

/// Resolves the private data directory for `service_id` strictly under `owo_home` (`CHARTER.md` §4).
pub fn resolve_component_data_dir(owo_home: &Path, service_id: &str) -> Result<PathBuf, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    if !is_valid_service_id(service_id) {
        return Err(RpcError::InvalidArgument(format!(
            "invalid component service_id '{service_id}'"
        )));
    }
    if let Ok(manifests) = discover_component_manifests(owo_home) {
        if let Some(rel) = manifests
            .iter()
            .find(|manifest| manifest.service_id == service_id)
            .and_then(|manifest| manifest.data_dir_rel.as_deref())
        {
            let dir = owo_home.join(rel);
            check_no_symlink_components_under(owo_home, &dir)?;
            return Ok(dir);
        }
    }
    let dir = match service_id {
        "buddy" => {
            let canonical = owo_home.join("buddy");
            let alt = owo_home.join("products").join("buddy");
            if check_not_symlink(&canonical)?.is_none() && check_not_symlink(&alt)?.is_some() {
                alt
            } else {
                canonical
            }
        }
        "auth" => {
            let canonical = owo_home.join("products").join("authd");
            let alt = owo_home.join("products").join("auth");
            if check_not_symlink(&canonical)?.is_none() && check_not_symlink(&alt)?.is_some() {
                alt
            } else {
                canonical
            }
        }
        "owod" | "global" => owo_home.join("global").join("db"),
        other => {
            let products = owo_home.join("products").join(other);
            let services = owo_home.join("services").join(other);
            if check_not_symlink(&products)?.is_none() && check_not_symlink(&services)?.is_some() {
                services
            } else {
                products
            }
        }
    };
    check_no_symlink_components_under(owo_home, &dir)?;
    Ok(dir)
}

/// Scans all canonical priority-ordered component roots (`<prefix>/share/owo/components/`,
/// `$OWO_HOME/global/components/`, `/Applications/OwO *.app`, `~/Applications/OwO *.app`) and
/// parses v2 `owo-component.json` manifests fail-closed.
pub fn discover_component_manifests(owo_home: &Path) -> Result<Vec<ComponentManifest>, RpcError> {
    let roots = default_manifest_discovery_roots(owo_home, None)?;
    discover_component_manifests_in_roots(&roots)
}

/// Scans explicit priority-ordered [`ManifestDiscoveryRoots`], deduplicating by `service_id`
/// across roots (first root wins) while failing closed on duplicates within the same root,
/// symlinks (`O_NOFOLLOW`), foreign UID, group/world-writable dirs/manifests (`0o022`), and
/// path traversal.
pub fn discover_component_manifests_in_roots(
    roots: &ManifestDiscoveryRoots,
) -> Result<Vec<ComponentManifest>, RpcError> {
    let mut scan_roots = Vec::with_capacity(roots.app_bundle_dirs.len().saturating_add(2));

    // 1. Priority 1: <install_prefix>/share/owo/components/*.json
    if let Some(ref prefix) = roots.install_prefix {
        scan_roots.push(owo_ctl::manifest::ComponentScanRoot::components_dir(
            prefix.join("share").join("owo").join("components"),
            prefix.clone(),
        ));
    }

    // 2. Priority 2: $OWO_HOME/global/components/*.json
    let global_comp_dir = roots.owo_home.join("global").join("components");
    let owning_root = roots
        .install_prefix
        .clone()
        .unwrap_or_else(|| roots.owo_home.join("global"));
    scan_roots.push(owo_ctl::manifest::ComponentScanRoot::components_dir_under(
        roots.owo_home.clone(),
        global_comp_dir,
        owning_root,
    ));

    // 3 & 4. Priority 3+: <apps_dir>/OwO *.app/Contents/Resources/owo-component.json
    for apps_dir in &roots.app_bundle_dirs {
        scan_roots.push(owo_ctl::manifest::ComponentScanRoot::AppBundlesDir(
            apps_dir.clone(),
        ));
    }

    let discovered = owo_ctl::manifest::scan_component_roots(
        &scan_roots,
        owo_ctl::manifest::ManifestParseMode::StrictV2,
    )
    .map_err(map_manifest_err)?;
    discovered
        .into_values()
        .map(component_manifest_from_ctl)
        .collect()
}

/// Resolves every component SQLite database declared in installed `owo-component.json` manifests.
pub fn discover_component_dbs(owo_home: &Path) -> Result<Vec<DiscoveredComponentDb>, RpcError> {
    let manifests = discover_component_manifests(owo_home)?;
    let mut out = Vec::new();
    for manifest in manifests {
        let base_dir = resolve_component_data_dir(owo_home, &manifest.service_id)?;
        for db in manifest.sqlite_dbs {
            let rel = validate_safe_rel_path(&db.rel_path, "storage.sqlite_dbs[].rel_path")?;
            let full_path = base_dir.join(rel);
            check_no_symlink_components_under(owo_home, &full_path)?;
            out.push(DiscoveredComponentDb {
                service_id: manifest.service_id.clone(),
                name: db.name,
                rel_path: db.rel_path,
                full_path,
                schema_version: db.schema_version,
                backup: db.backup,
                rollback: db.rollback,
            });
        }
    }
    Ok(out)
}

/// Validates (and with `fix = true`, repairs) `$OWO_HOME` layout, `0700`/`0600` permissions,
/// `owod.sock`, discovered SQLite DB headers, and component manifest `doctor` probes.
pub fn run_doctor(
    owo_home: &Path,
    socket_path: &Path,
    fix: bool,
) -> Result<DoctorReport, RpcError> {
    run_doctor_with_options(
        owo_home,
        socket_path,
        DoctorOptions {
            fix,
            strict: false,
            prefix: None,
        },
    )
}

/// Runs [`run_doctor`] with explicit `--fix`, `--strict`, and install-prefix resolution options.
pub fn run_doctor_with_options(
    owo_home: &Path,
    socket_path: &Path,
    options: DoctorOptions,
) -> Result<DoctorReport, RpcError> {
    let discovery_roots = default_manifest_discovery_roots(owo_home, options.prefix.as_deref())?;
    run_doctor_with_roots(&discovery_roots, socket_path, options.fix, options.strict)
}

/// Runs [`run_doctor`] against explicit [`ManifestDiscoveryRoots`] for deterministic testing.
pub fn run_doctor_with_roots(
    discovery_roots: &ManifestDiscoveryRoots,
    socket_path: &Path,
    fix: bool,
    strict: bool,
) -> Result<DoctorReport, RpcError> {
    run_doctor_core(discovery_roots, socket_path, fix, strict, None)
}

/// Runs the full self-healing `owo doctor [--fix]` suite with injectable [`DoctorHostContext`]
/// seams (`path.owo_shim`, `codesign.*` & `codesign.team_alignment`, full `launchd.*` health +
/// retired plist sweep, `process.duplicates.*` & `version.alignment`, real `rpc.owod.handshake` /
/// `rpc.owod.health`, safe `kind: "command"` probes, decoupled `.app` bundle checks, and
/// `tcc.<svc>.<perm>` aggregation/remediation).
pub fn run_doctor_with_host(
    discovery_roots: &ManifestDiscoveryRoots,
    socket_path: &Path,
    fix: bool,
    strict: bool,
    host: &mut DoctorHostContext<'_>,
) -> Result<DoctorReport, RpcError> {
    run_doctor_core(discovery_roots, socket_path, fix, strict, Some(host))
}

fn run_doctor_core(
    discovery_roots: &ManifestDiscoveryRoots,
    socket_path: &Path,
    fix: bool,
    strict: bool,
    mut host: Option<&mut DoctorHostContext<'_>>,
) -> Result<DoctorReport, RpcError> {
    let mut local_inspector = LocalOnlyHostInspector {
        owo_home: discovery_roots.owo_home.clone(),
        socket_path: socket_path.to_path_buf(),
    };
    let owo_home = &discovery_roots.owo_home;
    reject_traversal(owo_home, "OWO_HOME")?;
    for apps_dir in &discovery_roots.app_bundle_dirs {
        reject_traversal(apps_dir, "app_bundle_dir")?;
    }
    let install_prefix =
        resolve_install_prefix(owo_home, discovery_roots.install_prefix.as_deref())?;
    let mut checks = Vec::new();

    // 1. Validate root and canonical layout directories (0700, zero intermediate or leaf symlinks).
    check_or_fix_dir_0700("layout.root", owo_home, owo_home, fix, &mut checks);
    for rel in REQUIRED_LAYOUT_DIRS {
        let dir = owo_home.join(rel);
        let id = format!("layout.{}", rel.replace('/', "."));
        check_or_fix_dir_0700(&id, owo_home, &dir, fix, &mut checks);
    }

    // 2. Validate owod.sock path, permissions, and stale-socket status.
    check_or_fix_socket(owo_home, socket_path, fix, &mut checks);

    // 3. Scan component manifests across multi-roots & evaluate storage.sqlite_dbs[] + doctor.checks[].
    //    Flat manifests and `.app` bundle manifests use decoupled dedup sets so `OwO Buddy.app`
    //    is never shadowed by flat `buddy.json` (`owo-buddyd`).
    let mut components_scanned = 0usize;
    let mut checked_dbs: BTreeSet<PathBuf> = BTreeSet::new();
    let expected_uid = owo_ctl::transport::current_euid();
    let mut seen_flat_services: BTreeSet<String> = BTreeSet::new();
    let mut seen_bundle_names: BTreeSet<String> = BTreeSet::new();
    let mut discovered_manifests: Vec<ComponentManifest> = Vec::new();
    let mut discovered_bundles_by_name: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();

    let mut flat_roots: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    if let Some(ref prefix) = discovery_roots.install_prefix {
        flat_roots.push((
            prefix.join("share").join("owo").join("components"),
            prefix.clone(),
            false,
        ));
    }
    flat_roots.push((
        owo_home.join("global").join("components"),
        install_prefix.clone(),
        true,
    ));

    for (comp_dir, owning_root, under_owo_home) in flat_roots {
        let files = match owo_ctl::manifest::verify_and_list_components_dir(
            &comp_dir,
            under_owo_home.then_some(owo_home),
            expected_uid,
        ) {
            Ok(Some(files)) => files,
            Ok(None) => continue,
            Err(err) => {
                let id = if matches!(err, CtlError::SymlinkRefused(_)) {
                    "components.dir"
                } else {
                    "components.dir.read"
                };
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(manifest_error_target(&err, comp_dir)),
                    message: format!("failed to scan component manifests: {err}"),
                    fix_hint: Some(
                        "Verify permissions and replace any symlinks in components directory"
                            .to_owned(),
                    ),
                });
                continue;
            }
        };
        for path in files {
            match load_component_manifest(&path, &owning_root, None, expected_uid) {
                Ok(manifest) => {
                    if !seen_flat_services.insert(manifest.service_id.clone()) {
                        continue;
                    }
                    components_scanned += 1;
                    checks.push(DoctorCheckResult {
                        id: format!("component.{}.manifest", manifest.service_id),
                        status: "ok".to_owned(),
                        target: Some(path.display().to_string()),
                        message: format!(
                            "valid v2 manifest for '{}' (v{})",
                            manifest.service_id, manifest.version
                        ),
                        fix_hint: None,
                    });
                    let check_prefix = format!("component.{}", manifest.service_id);
                    let check_env = ComponentCheckEnv {
                        owo_home,
                        app_bundle_dirs: &discovery_roots.app_bundle_dirs,
                        socket_path,
                        check_prefix: &check_prefix,
                        fix,
                    };
                    let inspector: &mut dyn HostInspector = match host.as_deref_mut() {
                        Some(h) => h.inspector,
                        None => &mut local_inspector,
                    };
                    run_component_checks(
                        &check_env,
                        &manifest,
                        inspector,
                        &mut checked_dbs,
                        &mut checks,
                    );
                    discovered_manifests.push(manifest);
                }
                Err(err) => {
                    components_scanned += 1;
                    checks.push(DoctorCheckResult {
                        id: format!(
                            "component.manifest.{}",
                            path.file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("unknown")
                        ),
                        status: "failed".to_owned(),
                        target: Some(path.display().to_string()),
                        message: format!("invalid component manifest: {err}"),
                        fix_hint: Some(
                            "Fix or remove the invalid owo-component.json manifest".to_owned(),
                        ),
                    });
                }
            }
        }
    }

    for apps_dir in &discovery_roots.app_bundle_dirs {
        let entries = match owo_ctl::manifest::verify_and_list_app_bundles_dir(apps_dir, expected_uid)
            .map_err(map_manifest_err)
        {
            Ok(Some(entries)) => entries,
            Ok(None) => continue,
            Err(err) => {
                let (offending, fix_hint) = describe_bundle_error(apps_dir, &err, None);
                checks.push(DoctorCheckResult {
                    id: format!(
                        "component.bundle_dir.{}",
                        apps_dir
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("apps")
                    ),
                    status: "failed".to_owned(),
                    target: Some(offending.display().to_string()),
                    message: format!("app bundle directory verification failed: {err}"),
                    fix_hint: Some(fix_hint),
                });
                continue;
            }
        };
        for app_path in entries {
            let Some(name) = app_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("OwO ") || !name.ends_with(".app") {
                continue;
            }
            discovered_bundles_by_name
                .entry(name.to_owned())
                .or_default()
                .push(app_path.clone());
            if let Err(err) =
                owo_ctl::manifest::verify_bundle_dir_chain(&app_path, expected_uid)
                    .map_err(map_manifest_err)
            {
                components_scanned += 1;
                let (offending, fix_hint) = describe_bundle_error(&app_path, &err, Some(name));
                checks.push(DoctorCheckResult {
                    id: format!("component.bundle.{name}"),
                    status: "failed".to_owned(),
                    target: Some(offending.display().to_string()),
                    message: format!("app bundle verification failed: {err}"),
                    fix_hint: Some(fix_hint),
                });
                continue;
            }
            let manifest_path = app_path
                .join("Contents")
                .join("Resources")
                .join("owo-component.json");
            match check_not_symlink(&manifest_path) {
                Ok(Some(_)) => {}
                Ok(None) => continue,
                Err(err) => {
                    components_scanned += 1;
                    let (offending, fix_hint) =
                        describe_bundle_error(&manifest_path, &err, Some(name));
                    checks.push(DoctorCheckResult {
                        id: format!("component.bundle.{name}.manifest"),
                        status: "failed".to_owned(),
                        target: Some(offending.display().to_string()),
                        message: format!("bundle component manifest rejected: {err}"),
                        fix_hint: Some(fix_hint),
                    });
                    continue;
                }
            }
            match load_component_manifest(
                &manifest_path,
                &app_path,
                Some(app_path.clone()),
                expected_uid,
            ) {
                Ok(manifest) => {
                    if !seen_bundle_names.insert(name.to_owned()) {
                        continue;
                    }
                    components_scanned += 1;
                    let check_prefix = if seen_flat_services.contains(&manifest.service_id) {
                        format!("component.{}.bundle", manifest.service_id)
                    } else {
                        format!("component.{}", manifest.service_id)
                    };
                    checks.push(DoctorCheckResult {
                        id: format!("{check_prefix}.manifest"),
                        status: "ok".to_owned(),
                        target: Some(manifest_path.display().to_string()),
                        message: format!(
                            "valid v2 bundle manifest for '{}' (v{})",
                            manifest.service_id, manifest.version
                        ),
                        fix_hint: None,
                    });
                    let check_env = ComponentCheckEnv {
                        owo_home,
                        app_bundle_dirs: &discovery_roots.app_bundle_dirs,
                        socket_path,
                        check_prefix: &check_prefix,
                        fix,
                    };
                    let inspector: &mut dyn HostInspector = match host.as_deref_mut() {
                        Some(h) => h.inspector,
                        None => &mut local_inspector,
                    };
                    run_component_checks(
                        &check_env,
                        &manifest,
                        inspector,
                        &mut checked_dbs,
                        &mut checks,
                    );
                    discovered_manifests.push(manifest);
                }
                Err(err) => {
                    components_scanned += 1;
                    checks.push(DoctorCheckResult {
                        id: format!("component.bundle.{name}"),
                        status: "failed".to_owned(),
                        target: Some(manifest_path.display().to_string()),
                        message: format!("invalid bundle component manifest: {err}"),
                        fix_hint: Some("Reinstall the OwO app bundle".to_owned()),
                    });
                }
            }
        }
    }

    // 4. Inspect any existing *.db files under global/db/ dynamically (zero hardcoded DB names).
    let global_db_dir = owo_home.join("global").join("db");
    match check_no_symlink_components_under(owo_home, &global_db_dir) {
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "global.db.dir".to_owned(),
                status: "failed".to_owned(),
                target: Some(global_db_dir.display().to_string()),
                message: format!("global/db symlink rejected: {err}"),
                fix_hint: Some("Replace symlinked global/db with a real 0700 directory".to_owned()),
            });
        }
        Ok(()) => {
            if matches!(check_not_symlink(&global_db_dir), Ok(Some(ref m)) if m.is_dir()) {
                match list_sorted_with_ext(&global_db_dir, "db") {
                    Err(err) => {
                        checks.push(DoctorCheckResult {
                            id: "global.db.dir.read".to_owned(),
                            status: "failed".to_owned(),
                            target: Some(global_db_dir.display().to_string()),
                            message: format!("failed to scan global/db: {err}"),
                            fix_hint: Some("Verify read permissions on global/db".to_owned()),
                        });
                    }
                    Ok(db_paths) => {
                        for db_path in db_paths {
                            if checked_dbs.insert(db_path.clone()) {
                                let name =
                                    db_path.file_name().and_then(|n| n.to_str()).unwrap_or("db");
                                check_or_fix_sqlite_db(
                                    &format!("global.db.{name}"),
                                    owo_home,
                                    &db_path,
                                    fix,
                                    &mut checks,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // 5. Detect (and with `--fix`, migrate) legacy v1 `~/.config/owo/owo.toml` into `owo.db`.
    if let Some(ref legacy_path) = discovery_roots.legacy_toml_path {
        check_or_migrate_legacy_owo_toml(legacy_path, socket_path, fix, &mut checks);
    }

    // 6. Real `rpc.owod.handshake`, `rpc.owod.health`, supervision, and `tcc.<svc>.<perm>`
    //    aggregation (never swallowing RPC failures).
    let live_health = {
        let inspector: &mut dyn HostInspector = match host.as_deref_mut() {
            Some(h) => h.inspector,
            None => &mut local_inspector,
        };
        check_or_fix_live_owod(socket_path, fix, inspector, &mut checks)
    };

    // 7. Host-scoped checks (`path.owo_shim`, `codesign.*`, full `launchd.*`, `process.duplicates.*`,
    //    `version.alignment`).
    if let Some(host) = host {
        if host.home.is_some() || host.homebrew_prefix.is_some() {
            check_or_fix_path_owo_shim(
                owo_home,
                host.home.as_deref(),
                host.homebrew_prefix.as_deref(),
                fix,
                &mut checks,
            );
        }
        if host.run_codesign {
            check_codesign_and_team_alignment(
                &install_prefix,
                &discovered_manifests,
                &discovered_bundles_by_name,
                host.inspector,
                &mut checks,
            );
        }
        if let (Some(ref daemon_env), Some(ref mut launchctl)) =
            (&host.daemon_env, &mut host.launchctl)
        {
            checks.extend(check_launch_agents_full(
                daemon_env,
                discovery_roots,
                fix,
                *launchctl,
                host.check_launchd_loaded,
            ));
        }
        check_processes_and_version_alignment(
            owo_home,
            &discovered_bundles_by_name,
            live_health.as_ref(),
            host.inspect_live_processes,
            host.inspector,
            &mut checks,
        );
    } else if !discovered_bundles_by_name.is_empty() || live_health.is_some() {
        check_processes_and_version_alignment(
            owo_home,
            &discovered_bundles_by_name,
            live_health.as_ref(),
            false,
            &mut local_inspector,
            &mut checks,
        );
    }

    let mut report = DoctorReport {
        ok: true,
        fix_mode: fix,
        strict_mode: strict,
        components_scanned,
        fixed_count: 0,
        warn_count: 0,
        failed_count: 0,
        checks: Vec::new(),
    };
    report.push_checks(checks);
    Ok(report)
}

fn describe_bundle_error(
    fallback_path: &Path,
    err: &RpcError,
    bundle_name: Option<&str>,
) -> (PathBuf, String) {
    let reinstall_suffix = bundle_name
        .map(|name| format!(" or reinstall '{name}'"))
        .unwrap_or_default();
    match err {
        RpcError::Ctl(owo_ctl::CtlError::SymlinkRefused(path)) => (
            path.clone(),
            format!(
                "Remove symlink '{}'{} and rerun `owo doctor`",
                path.display(),
                reinstall_suffix
            ),
        ),
        RpcError::Ctl(owo_ctl::CtlError::InsecurePermissions { path, .. }) => (
            path.clone(),
            format!(
                "Run `chmod go-w '{}'` and verify ownership{} then rerun `owo doctor`",
                path.display(),
                reinstall_suffix
            ),
        ),
        _ => (
            fallback_path.to_path_buf(),
            format!(
                "Verify directory structure and permissions of '{}'{}",
                fallback_path.display(),
                reinstall_suffix
            ),
        ),
    }
}

fn default_legacy_owo_toml_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    let home_path = PathBuf::from(home);
    reject_traversal(&home_path, "HOME").ok()?;
    Some(home_path.join(".config").join("owo").join("owo.toml"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SupervisedHealthEntry {
    service_id: String,
    status: String,
    recent_launches: usize,
}

fn parse_supervised_health(health: &Map<String, Value>) -> Vec<SupervisedHealthEntry> {
    let Some(Value::Array(items)) = health.get("supervised") else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let service_id = obj.get("service_id")?.as_str()?.to_owned();
            let status = obj.get("status")?.as_str()?.to_owned();
            let recent_launches = obj
                .get("recent_launches")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0);
            Some(SupervisedHealthEntry {
                service_id,
                status,
                recent_launches,
            })
        })
        .collect()
}

fn supervision_checks<F>(
    health: &Map<String, Value>,
    fix: bool,
    mut start_service: F,
) -> Vec<DoctorCheckResult>
where
    F: FnMut(&str) -> Result<(), String>,
{
    let mut checks = Vec::new();
    for entry in parse_supervised_health(health) {
        let check_id = format!("supervision.{}", entry.service_id);
        match entry.status.as_str() {
            "online" => checks.push(DoctorCheckResult {
                id: check_id,
                status: "ok".to_owned(),
                target: Some(entry.service_id),
                message: "supervised component is online".to_owned(),
                fix_hint: None,
            }),
            "stopped" => checks.push(DoctorCheckResult {
                id: check_id,
                status: "ok".to_owned(),
                target: Some(entry.service_id),
                message: "supervised component is intentionally stopped".to_owned(),
                fix_hint: None,
            }),
            "pending" => checks.push(DoctorCheckResult {
                id: check_id,
                status: "warn".to_owned(),
                target: Some(entry.service_id),
                message: format!(
                    "supervised component relaunch is pending ({} recent launch(es))",
                    entry.recent_launches
                ),
                fix_hint: Some(
                    "Wait for owod's grace/backoff timer or inspect `owod` logs".to_owned(),
                ),
            }),
            "degraded" | "missing" => {
                let state = entry.status.as_str();
                if fix {
                    match start_service(&entry.service_id) {
                        Ok(()) => checks.push(DoctorCheckResult {
                            id: check_id,
                            status: "fixed".to_owned(),
                            target: Some(entry.service_id),
                            message: format!(
                                "restarted {state} supervised component via service.start"
                            ),
                            fix_hint: None,
                        }),
                        Err(err) => checks.push(DoctorCheckResult {
                            id: check_id,
                            status: "failed".to_owned(),
                            target: Some(entry.service_id.clone()),
                            message: format!(
                                "failed to restart {state} supervised component: {err}"
                            ),
                            fix_hint: Some(format!(
                                "Inspect owod logs and try `owo component start {}`",
                                entry.service_id
                            )),
                        }),
                    }
                } else {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: Some(entry.service_id.clone()),
                        message: format!(
                            "supervised component is {state} ({} recent launch(es))",
                            entry.recent_launches
                        ),
                        fix_hint: Some(format!(
                            "Run `owo doctor --fix` or `owo component start {}`",
                            entry.service_id
                        )),
                    });
                }
            }
            other => checks.push(DoctorCheckResult {
                id: check_id,
                status: "warn".to_owned(),
                target: Some(entry.service_id),
                message: format!("supervised component reported unknown status '{other}'"),
                fix_hint: None,
            }),
        }
    }
    checks
}

fn check_or_fix_live_owod(
    socket_path: &Path,
    fix: bool,
    inspector: &mut dyn HostInspector,
    checks: &mut Vec<DoctorCheckResult>,
) -> Option<Map<String, Value>> {
    let socket_listening = checks
        .iter()
        .any(|c| c.id == "socket.owod" && c.status == "ok");
    if !socket_listening {
        return None;
    }

    let target_str = Some(socket_path.display().to_string());
    let mut rpc = match RpcClient::connect(socket_path, DOCTOR_HEALTH_RPC_TIMEOUT) {
        Ok(client) => {
            checks.push(DoctorCheckResult {
                id: "rpc.owod.handshake".to_owned(),
                status: "ok".to_owned(),
                target: target_str.clone(),
                message: "completed owo-ctl v2 handshake with owod".to_owned(),
                fix_hint: None,
            });
            client
        }
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "rpc.owod.handshake".to_owned(),
                status: "failed".to_owned(),
                target: target_str,
                message: format!("owod.sock accepted connect but owo-ctl handshake failed: {err}"),
                fix_hint: Some(
                    "Restart owod via `owo daemon restart` and inspect owod logs".to_owned(),
                ),
            });
            return None;
        }
    };

    let health = match rpc.call_raw("service.health", Map::new()) {
        Ok(map) => {
            let ver = map
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let commit_suffix = map
                .get("build_commit")
                .and_then(Value::as_str)
                .map(|c| format!(" ({c})"))
                .unwrap_or_default();
            let svc_count = map
                .get("services")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            checks.push(DoctorCheckResult {
                id: "rpc.owod.health".to_owned(),
                status: "ok".to_owned(),
                target: target_str,
                message: format!(
                    "owod healthy (v{ver}{commit_suffix}, {svc_count} registered service(s))"
                ),
                fix_hint: None,
            });
            map
        }
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "rpc.owod.health".to_owned(),
                status: "failed".to_owned(),
                target: target_str,
                message: format!("owod service.health RPC failed: {err}"),
                fix_hint: Some(
                    "Restart owod via `owo daemon restart` and inspect owod logs".to_owned(),
                ),
            });
            return None;
        }
    };

    // Query TCC permission projections on the health connection, then close `rpc` before opening
    // dedicated sequential remediation connections (`tcc_rpc` / `start_rpc`).
    let mut perm_query = Map::new();
    perm_query.insert("key".to_owned(), Value::String("permissions".to_owned()));
    let perm_state_res = rpc.call_raw("state.get", perm_query);
    drop(rpc);

    check_or_fix_tcc_permissions(perm_state_res, socket_path, fix, inspector, checks);

    let mut start_rpc: Option<RpcClient<UnixStream>> = None;
    let results = supervision_checks(&health, fix, |service_id| {
        let client = match start_rpc.as_mut() {
            Some(c) => c,
            None => {
                let c = RpcClient::connect(socket_path, DOCTOR_START_RPC_TIMEOUT)
                    .map_err(|err| err.to_string())?;
                start_rpc.insert(c)
            }
        };
        let mut params = Map::new();
        params.insert("service_id".to_owned(), Value::String(service_id.to_owned()));
        let res = client.call_raw("service.start", params);
        if res.is_err() {
            start_rpc = None;
        }
        res.map(|_| ()).map_err(|err| err.to_string())
    });
    checks.extend(results);
    Some(health)
}

#[derive(Debug, Clone)]
struct ParsedPermissionItem {
    service_id: String,
    id: String,
    label: String,
    required: bool,
    status: String,
    settings_url: String,
    requires_restart: bool,
}

fn check_or_fix_tcc_permissions(
    perm_state_res: Result<Map<String, Value>, RpcError>,
    socket_path: &Path,
    fix: bool,
    inspector: &mut dyn HostInspector,
    checks: &mut Vec<DoctorCheckResult>,
) {
    let state_res = match perm_state_res {
        Ok(res) => res,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "tcc.permissions.query".to_owned(),
                status: "failed".to_owned(),
                target: Some("state.get(key=permissions)".to_owned()),
                message: format!("failed to query TCC permissions from owod StateTable: {err}"),
                fix_hint: Some("Check owod health and rerun `owo doctor`".to_owned()),
            });
            return;
        }
    };

    let Some(entries) = state_res.get("entries").and_then(Value::as_array) else {
        return;
    };
    let mut items: Vec<ParsedPermissionItem> = Vec::new();
    for entry in entries {
        let Some(entry_obj) = entry.as_object() else {
            continue;
        };
        let Some(service_id) = entry_obj.get("service_id").and_then(Value::as_str) else {
            continue;
        };
        if !is_valid_service_id(service_id) {
            continue;
        }
        let Some(payload) = entry_obj.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let Some(perm_items) = payload.get("items").and_then(Value::as_array) else {
            continue;
        };
        for item in perm_items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let label = obj
                .get("label")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(id)
                .to_owned();
            let required = obj.get("required").and_then(Value::as_bool).unwrap_or(true);
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            let settings_url = obj
                .get("settings_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let requires_restart = obj
                .get("requires_restart")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            items.push(ParsedPermissionItem {
                service_id: service_id.to_owned(),
                id: id.to_owned(),
                label,
                required,
                status,
                settings_url,
                requires_restart,
            });
        }
    }
    items.sort_by(|a, b| (&a.service_id, &a.id).cmp(&(&b.service_id, &b.id)));

    let mut tcc_rpc: Option<RpcClient<UnixStream>> = None;

    for item in items {
        let check_id = format!(
            "tcc.{}.{}",
            item.service_id,
            sanitize_check_token(&item.id)
        );
        let target = Some(format!("{}:{}", item.service_id, item.id));
        if item.status == "granted" && !item.requires_restart {
            checks.push(DoctorCheckResult {
                id: check_id,
                status: "ok".to_owned(),
                target,
                message: format!("{} permission is granted", item.label),
                fix_hint: None,
            });
            continue;
        }
        if item.status == "granted" && item.requires_restart {
            checks.push(DoctorCheckResult {
                id: check_id,
                status: "warn".to_owned(),
                target,
                message: format!(
                    "{} permission is granted but '{}' requires restart to take effect",
                    item.label, item.service_id
                ),
                fix_hint: Some(format!(
                    "Restart '{}' (e.g. `owo component start {}` or `owo daemon install`)",
                    item.service_id, item.service_id
                )),
            });
            continue;
        }

        if !item.required {
            checks.push(DoctorCheckResult {
                id: check_id,
                status: "warn".to_owned(),
                target,
                message: format!(
                    "optional {} permission status is '{}' (not auto-prompted by doctor)",
                    item.label, item.status
                ),
                fix_hint: Some(format!(
                    "Optional: run `owo {} request_permission permission={}` if you use this feature",
                    item.service_id, item.id
                )),
            });
            continue;
        }

        let fail_status = "failed";
        if !fix {
            checks.push(DoctorCheckResult {
                id: check_id,
                status: fail_status.to_owned(),
                target,
                message: format!("{} permission status is '{}'", item.label, item.status),
                fix_hint: Some(format!(
                    "Run `owo doctor --fix` or `owo {} request_permission permission={}`",
                    item.service_id, item.id
                )),
            });
            continue;
        }

        // Sequentially invoke `<svc>.request_permission` via typed `ServiceCallParams`
        // (`action: "request_permission"`, `arguments: {"permission": ..., "mode": "auto"}`),
        // reconnecting if a previous call timed out or poisoned the stream.
        let mut arguments = Map::new();
        arguments.insert("permission".to_owned(), Value::String(item.id.clone()));
        arguments.insert("mode".to_owned(), Value::String("auto".to_owned()));
        let call = ServiceCallParams {
            service_id: item.service_id.clone(),
            action: "request_permission".to_owned(),
            arguments,
            timeout_ms: Some(15_000),
            call_stack: Vec::new(),
            deadline_unix_ms: None,
            idempotency_key: None,
            target_host: None,
            approval_token: None,
        };

        if tcc_rpc.as_ref().is_some_and(RpcClient::is_poisoned) {
            tcc_rpc = None;
        }
        let rpc_res = match tcc_rpc.as_mut() {
            Some(c) => c.service_call(&call),
            None => match RpcClient::connect(socket_path, DOCTOR_TCC_RPC_TIMEOUT) {
                Ok(c) => {
                    let client = tcc_rpc.insert(c);
                    client.service_call(&call)
                }
                Err(err) => Err(err),
            },
        };
        if rpc_res.is_err() && tcc_rpc.as_ref().is_some_and(RpcClient::is_poisoned) {
            tcc_rpc = None;
        }

        let mut fallback_settings_url = item.settings_url.clone();
        match rpc_res {
            Ok(resp) => {
                let inner = resp
                    .get("result")
                    .and_then(Value::as_object)
                    .unwrap_or(&resp);
                let new_status = inner.get("status").and_then(Value::as_str).unwrap_or("");
                let action_taken = inner
                    .get("action_taken")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let restart_needed = inner
                    .get("requires_restart")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(url) = inner
                    .get("settings_url")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    fallback_settings_url = url.to_owned();
                }

                if new_status == "granted" && !restart_needed {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "fixed".to_owned(),
                        target,
                        message: format!(
                            "granted {} permission via {}.request_permission",
                            item.label, item.service_id
                        ),
                        fix_hint: None,
                    });
                    continue;
                }
                if matches!(
                    action_taken,
                    "already_granted" | "prompted" | "opened_settings"
                ) || new_status == "granted"
                {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "warn".to_owned(),
                        target,
                        message: format!(
                            "requested {} permission via {}.request_permission (action='{}', status='{}'); approve in System Settings and rerun `owo doctor`",
                            item.label,
                            item.service_id,
                            if action_taken.is_empty() { "requested" } else { action_taken },
                            if new_status.is_empty() { item.status.as_str() } else { new_status }
                        ),
                        fix_hint: Some("Approve the macOS permission prompt or System Settings toggle, then rerun `owo doctor`".to_owned()),
                    });
                    continue;
                }
                // `returned_settings_url` / `rechecked` falls through to open validated `fallback_settings_url`.
            }
            Err(RpcError::Ctl(CtlError::Remote(ref remote)))
                if matches!(
                    remote.code,
                    ErrorCode::MethodNotFound | ErrorCode::Unavailable
                ) =>
            {
                // Service does not expose request_permission or is offline; fall back to validated settings_url.
            }
            Err(err) => {
                // Surface unexpected RPC/transport errors rather than silently swallowing them;
                // still fall back to System Settings only when a validated settings_url is present.
                if fallback_settings_url.is_empty() {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: fail_status.to_owned(),
                        target,
                        message: format!(
                            "{}.request_permission failed ({err}) and no settings_url is available",
                            item.service_id
                        ),
                        fix_hint: Some(
                            "Grant permission in macOS System Settings -> Privacy & Security"
                                .to_owned(),
                        ),
                    });
                    continue;
                }
                if !is_valid_settings_url(&fallback_settings_url) {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target,
                        message: format!(
                            "{}.request_permission failed ({err}) and refused non-System-Settings URL '{}'",
                            item.service_id, fallback_settings_url
                        ),
                        fix_hint: Some(
                            "Grant permission manually in macOS System Settings -> Privacy & Security"
                                .to_owned(),
                        ),
                    });
                    continue;
                }
                match inspector.open_settings_url(&fallback_settings_url) {
                    Ok(()) => checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "warn".to_owned(),
                        target,
                        message: format!(
                            "{}.request_permission failed ({err}); opened System Settings for {} permission",
                            item.service_id, item.label
                        ),
                        fix_hint: Some(
                            "Approve the toggle in System Settings, then rerun `owo doctor`"
                                .to_owned(),
                        ),
                    }),
                    Err(open_err) => checks.push(DoctorCheckResult {
                        id: check_id,
                        status: fail_status.to_owned(),
                        target,
                        message: format!(
                            "{}.request_permission failed ({err}) and opening System Settings failed ({open_err})",
                            item.service_id
                        ),
                        fix_hint: Some(format!(
                            "Open '{}' manually and rerun `owo doctor`",
                            fallback_settings_url
                        )),
                    }),
                }
                continue;
            }
        }

        if fallback_settings_url.is_empty() {
            checks.push(DoctorCheckResult {
                id: check_id,
                status: fail_status.to_owned(),
                target,
                message: format!(
                    "{} permission is '{}' and service provided no settings_url",
                    item.label, item.status
                ),
                fix_hint: Some(
                    "Grant permission in macOS System Settings -> Privacy & Security".to_owned(),
                ),
            });
            continue;
        }
        if !is_valid_settings_url(&fallback_settings_url) {
            checks.push(DoctorCheckResult {
                id: check_id,
                status: "failed".to_owned(),
                target,
                message: format!(
                    "refused non-System-Settings URL '{}' for {} permission",
                    fallback_settings_url, item.label
                ),
                fix_hint: Some(
                    "Grant permission manually in macOS System Settings -> Privacy & Security"
                        .to_owned(),
                ),
            });
            continue;
        }
        match inspector.open_settings_url(&fallback_settings_url) {
            Ok(()) => checks.push(DoctorCheckResult {
                id: check_id,
                status: "warn".to_owned(),
                target,
                message: format!(
                    "opened System Settings for {} permission; grant access and rerun `owo doctor`",
                    item.label
                ),
                fix_hint: Some(
                    "Approve the toggle in System Settings, then rerun `owo doctor`".to_owned(),
                ),
            }),
            Err(err) => checks.push(DoctorCheckResult {
                id: check_id,
                status: fail_status.to_owned(),
                target,
                message: format!(
                    "failed to open System Settings for {} permission: {err}",
                    item.label
                ),
                fix_hint: Some(format!(
                    "Open '{}' manually and rerun `owo doctor`",
                    fallback_settings_url
                )),
            }),
        }
    }
}

fn sanitize_check_token(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn resolve_active_owo_cli_target(owo_home: &Path) -> Option<PathBuf> {
    let current = owo_home.join("global").join("releases").join("current");
    let canonical = current.join("bin").join("owo");
    if canonical.is_file() {
        return Some(canonical);
    }
    let legacy = current.join("owo");
    if legacy.is_file() {
        return Some(legacy);
    }
    None
}

fn is_writable_same_uid_dir(dir: &Path, expected_uid: u32) -> bool {
    let Ok(Some(meta)) = check_not_symlink(dir) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let mode = meta.permissions().mode() & 0o7777;
    meta.uid() == expected_uid && (mode & 0o200) != 0 && (mode & 0o002) == 0
}

fn is_homebrew_cellar_symlink(link_target: &Path) -> bool {
    link_target.to_string_lossy().contains("Cellar/")
}

fn atomic_install_symlink(target: &Path, link_path: &Path) -> Result<(), RpcError> {
    let parent = link_path.parent().ok_or_else(|| {
        RpcError::InvalidArgument(format!("shim path '{}' has no parent", link_path.display()))
    })?;
    let seq = SHIM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".owo-shim-{}-{seq}.tmp", std::process::id());
    let tmp_link = parent.join(tmp_name);
    let _ = fs::remove_file(&tmp_link);
    symlink(target, &tmp_link).map_err(|err| {
        io_err(
            format!(
                "create temporary symlink '{}' -> '{}'",
                tmp_link.display(),
                target.display()
            ),
            err,
        )
    })?;
    if let Err(err) = fs::rename(&tmp_link, link_path) {
        let _ = fs::remove_file(&tmp_link);
        return Err(io_err(
            format!("atomically install shim '{}'", link_path.display()),
            err,
        ));
    }
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn check_or_fix_path_owo_shim(
    owo_home: &Path,
    home: Option<&Path>,
    homebrew_prefix: Option<&Path>,
    fix: bool,
    checks: &mut Vec<DoctorCheckResult>,
) {
    let Some(expected_target) = resolve_active_owo_cli_target(owo_home) else {
        checks.push(DoctorCheckResult {
            id: "path.owo_shim".to_owned(),
            status: "warn".to_owned(),
            target: Some(
                owo_home
                    .join("global/releases/current/bin/owo")
                    .display()
                    .to_string(),
            ),
            message: "no active releases/current owo binary staged yet".to_owned(),
            fix_hint: Some("Stage a release via `scripts/dev-swap.sh` or `owo update`, then run `owo doctor --fix`".to_owned()),
        });
        return;
    };

    let expected_uid = owo_ctl::transport::current_euid();
    let mut candidate_dirs: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    if let Some(brew) = homebrew_prefix
        .filter(|p| p.is_absolute() && reject_traversal(p, "HOMEBREW_PREFIX").is_ok())
    {
        let brew_bin = brew.join("bin");
        if check_no_symlink_components_under(brew, &brew_bin).is_ok()
            && is_writable_same_uid_dir(&brew_bin, expected_uid)
        {
            let brew_shim = brew_bin.join("owo");
            // Never clobber a Homebrew Cellar-managed symlink (`../Cellar/...`).
            let is_cellar = fs::symlink_metadata(&brew_shim)
                .ok()
                .filter(|m| m.file_type().is_symlink())
                .and_then(|_| fs::read_link(&brew_shim).ok())
                .is_some_and(|t| is_homebrew_cellar_symlink(&t));
            if !is_cellar {
                candidate_dirs.push((brew_bin, Some(brew.to_path_buf())));
            }
        }
    }
    if let Some(h) = home.filter(|p| p.is_absolute() && reject_traversal(p, "HOME").is_ok()) {
        candidate_dirs.push((h.join(".local").join("bin"), Some(h.to_path_buf())));
    }

    // Check highest-precedence candidate first so a stale higher-precedence shim is never masked
    // by a healthy lower-precedence shim.
    for (dir, _) in &candidate_dirs {
        let shim = dir.join("owo");
        if let Ok(meta) = fs::symlink_metadata(&shim) {
            if meta.file_type().is_symlink() {
                if let Ok(link_target) = fs::read_link(&shim) {
                    if link_target == expected_target {
                        checks.push(DoctorCheckResult {
                            id: "path.owo_shim".to_owned(),
                            status: "ok".to_owned(),
                            target: Some(shim.display().to_string()),
                            message: format!(
                                "owo PATH shim points to '{}'",
                                expected_target.display()
                            ),
                            fix_hint: None,
                        });
                        return;
                    }
                    // Higher-precedence stale symlink exists: break so we repair this exact slot.
                    break;
                }
            } else {
                // Non-symlink regular file at higher-precedence slot: break so refusal fires.
                break;
            }
        }
    }

    let Some((dest_dir, anchor_root)) = candidate_dirs.first() else {
        checks.push(DoctorCheckResult {
            id: "path.owo_shim".to_owned(),
            status: "warn".to_owned(),
            target: None,
            message: "no writable PATH shim directory available (HOME and HOMEBREW_PREFIX unavailable)".to_owned(),
            fix_hint: Some("Set HOME or add $OWO_HOME/global/releases/current/bin to PATH".to_owned()),
        });
        return;
    };
    let shim_path = dest_dir.join("owo");

    // Refuse to overwrite a non-symlink regular file or directory at the shim path.
    if let Ok(meta) = fs::symlink_metadata(&shim_path) {
        if !meta.file_type().is_symlink() {
            checks.push(DoctorCheckResult {
                id: "path.owo_shim".to_owned(),
                status: "failed".to_owned(),
                target: Some(shim_path.display().to_string()),
                message: "refusing to overwrite non-symlink file at owo PATH shim location"
                    .to_owned(),
                fix_hint: Some(format!(
                    "Remove or move '{}' manually, then rerun `owo doctor --fix`",
                    shim_path.display()
                )),
            });
            return;
        }
    }

    if !fix {
        checks.push(DoctorCheckResult {
            id: "path.owo_shim".to_owned(),
            status: "failed".to_owned(),
            target: Some(shim_path.display().to_string()),
            message: format!(
                "owo PATH shim missing or stale (expected symlink -> '{}')",
                expected_target.display()
            ),
            fix_hint: Some("Run `owo doctor --fix` to install the atomic owo PATH shim".to_owned()),
        });
        return;
    }

    if let Some(root) = anchor_root {
        if dest_dir.starts_with(root) {
            if let Err(err) = check_no_symlink_components_under(root, dest_dir) {
                checks.push(DoctorCheckResult {
                    id: "path.owo_shim".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(dest_dir.display().to_string()),
                    message: format!("refused symlink component in PATH shim parent: {err}"),
                    fix_hint: Some(
                        "Replace symlinked PATH shim directory with a real directory".to_owned(),
                    ),
                });
                return;
            }
        }
    }
    if let Err(err) = ensure_external_dir(dest_dir) {
        checks.push(DoctorCheckResult {
            id: "path.owo_shim".to_owned(),
            status: "failed".to_owned(),
            target: Some(dest_dir.display().to_string()),
            message: format!("failed to create PATH shim directory: {err}"),
            fix_hint: Some(format!(
                "mkdir -p '{}' and rerun `owo doctor --fix`",
                dest_dir.display()
            )),
        });
        return;
    }
    match atomic_install_symlink(&expected_target, &shim_path) {
        Ok(()) => checks.push(DoctorCheckResult {
            id: "path.owo_shim".to_owned(),
            status: "fixed".to_owned(),
            target: Some(shim_path.display().to_string()),
            message: format!(
                "installed atomic owo PATH shim -> '{}'",
                expected_target.display()
            ),
            fix_hint: None,
        }),
        Err(err) => checks.push(DoctorCheckResult {
            id: "path.owo_shim".to_owned(),
            status: "failed".to_owned(),
            target: Some(shim_path.display().to_string()),
            message: format!("failed to install owo PATH shim: {err}"),
            fix_hint: Some(format!(
                "ln -sf '{}' '{}'",
                expected_target.display(),
                shim_path.display()
            )),
        }),
    }
}

fn check_codesign_and_team_alignment(
    install_prefix: &Path,
    manifests: &[ComponentManifest],
    discovered_bundles: &BTreeMap<String, Vec<PathBuf>>,
    inspector: &mut dyn HostInspector,
    checks: &mut Vec<DoctorCheckResult>,
) {
    let mut targets: BTreeSet<PathBuf> = BTreeSet::new();
    let mut maybe_add_bin = |p: PathBuf| {
        if let Ok(meta) = fs::metadata(&p) {
            if meta.is_file() {
                targets.insert(p);
            }
        }
    };
    for rel in ["bin/owo", "bin/owod", "owo", "owod"] {
        maybe_add_bin(install_prefix.join(rel));
    }
    for manifest in manifests {
        if let Some(bin) = manifest.resolved_daemon_bin() {
            maybe_add_bin(bin);
        }
    }
    for paths in discovered_bundles.values() {
        for app_path in paths {
            if matches!(check_not_symlink(app_path), Ok(Some(ref m)) if m.is_dir()) {
                targets.insert(app_path.clone());
            }
        }
    }

    if targets.is_empty() {
        return;
    }

    let mut teams: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut missing_team: Vec<String> = Vec::new();
    let mut seen_check_ids: BTreeMap<String, usize> = BTreeMap::new();

    for target in &targets {
        let label = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("binary");
        let base_id = format!("codesign.{}", sanitize_check_token(label));
        let count = seen_check_ids.entry(base_id.clone()).or_insert(0);
        *count += 1;
        let check_id = if *count == 1 {
            base_id
        } else {
            format!("{base_id}.{count}")
        };
        let target_str = Some(target.display().to_string());

        match inspector.inspect_codesign(target) {
            Err(err) => {
                missing_team.push(label.to_owned());
                checks.push(DoctorCheckResult {
                    id: check_id,
                    status: "failed".to_owned(),
                    target: target_str,
                    message: format!("codesign inspection failed: {err}"),
                    fix_hint: Some("Re-sign via `scripts/codesign-owo.sh`".to_owned()),
                });
            }
            Ok(info) => {
                if let Some(ref tid) = info.team_id {
                    teams.entry(tid.clone()).or_default().push(label.to_owned());
                } else {
                    missing_team.push(label.to_owned());
                }

                let mut problems = Vec::new();
                if !info.valid {
                    problems.push(format!("invalid signature ({})", info.detail));
                }
                if info.is_adhoc || info.team_id.is_none() {
                    problems.push("ad-hoc or missing Apple Team ID breaks TCC/Keychain stability".to_owned());
                }
                if !info.hardened_runtime {
                    problems.push("missing Hardened Runtime flag".to_owned());
                }
                match info.designated_requirement.as_deref() {
                    Some(dr) => {
                        if dr.contains("cdhash") {
                            problems.push("Designated Requirement uses fragile cdhash".to_owned());
                        }
                        let dr_ou = extract_dr_subject_ou(dr);
                        if !dr.contains("identifier") || dr_ou.is_none() {
                            problems.push(
                                "Designated Requirement missing stable identifier + subject.OU"
                                    .to_owned(),
                            );
                        } else if let (Some(ref tid), Some(ref ou)) = (&info.team_id, &dr_ou) {
                            if ou != tid {
                                problems.push(format!(
                                    "Designated Requirement subject.OU '{ou}' does not match TeamIdentifier '{tid}'"
                                ));
                            }
                        }
                    }
                    None => problems.push("missing Designated Requirement".to_owned()),
                }

                if problems.is_empty() {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "ok".to_owned(),
                        target: target_str,
                        message: format!(
                            "valid Apple signature (id={}, team={}, hardened runtime + stable DR)",
                            info.identifier.as_deref().unwrap_or("unknown"),
                            info.team_id.as_deref().unwrap_or("none")
                        ),
                        fix_hint: None,
                    });
                } else {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: target_str,
                        message: problems.join("; "),
                        fix_hint: Some(
                            "Re-sign all OwO binaries and .app bundles via `scripts/codesign-owo.sh`"
                                .to_owned(),
                        ),
                    });
                }
            }
        }
    }

    if teams.len() == 1 && missing_team.is_empty() {
        let team = teams.keys().next().map_or("unknown", String::as_str);
        checks.push(DoctorCheckResult {
            id: "codesign.team_alignment".to_owned(),
            status: "ok".to_owned(),
            target: None,
            message: format!(
                "all {} binary/bundle artifact(s) share Apple Team ID '{team}'",
                targets.len()
            ),
            fix_hint: None,
        });
    } else {
        let mut detail_parts = Vec::new();
        for (tid, items) in &teams {
            detail_parts.push(format!("{tid}=[{}]", items.join(", ")));
        }
        if !missing_team.is_empty() {
            detail_parts.push(format!("missing_team=[{}]", missing_team.join(", ")));
        }
        checks.push(DoctorCheckResult {
            id: "codesign.team_alignment".to_owned(),
            status: "failed".to_owned(),
            target: None,
            message: format!(
                "code-signing Team ID mismatch across OwO artifacts: {}",
                detail_parts.join("; ")
            ),
            fix_hint: Some(
                "Re-sign all OwO binaries and .app bundles with one Apple Team ID via `scripts/codesign-owo.sh`"
                    .to_owned(),
            ),
        });
    }
}

fn check_processes_and_version_alignment(
    owo_home: &Path,
    discovered_bundles: &BTreeMap<String, Vec<PathBuf>>,
    live_health: Option<&Map<String, Value>>,
    inspect_live_processes: bool,
    inspector: &mut dyn HostInspector,
    checks: &mut Vec<DoctorCheckResult>,
) {
    let mut alignment_issues = 0usize;

    // 1. Live process duplicate + stale-release PID checks.
    if inspect_live_processes {
        match inspector.list_processes() {
            Err(err) => {
                checks.push(DoctorCheckResult {
                    id: "process.duplicates".to_owned(),
                    status: "warn".to_owned(),
                    target: None,
                    message: format!("failed to inspect running processes: {err}"),
                    fix_hint: Some("Check `ps` access and rerun `owo doctor`".to_owned()),
                });
            }
            Ok(procs) => {
                let mut by_name: BTreeMap<String, Vec<&RunningProcess>> = BTreeMap::new();
                for proc_rec in &procs {
                    let Some(base) = proc_rec
                        .effective_executable()
                        .file_name()
                        .and_then(|n| n.to_str())
                    else {
                        continue;
                    };
                    if KNOWN_OWO_PROCESS_NAMES.contains(&base) {
                        by_name.entry(base.to_owned()).or_default().push(proc_rec);
                    }
                }

                let mut dupes_found = false;
                for (name, list) in &by_name {
                    if list.len() > 1 {
                        dupes_found = true;
                        let pids: Vec<String> = list
                            .iter()
                            .map(|p| format!("{} ({})", p.pid, p.effective_executable().display()))
                            .collect();
                        checks.push(DoctorCheckResult {
                            id: format!("process.duplicates.{}", sanitize_check_token(name)),
                            status: "failed".to_owned(),
                            target: Some(name.clone()),
                            message: format!(
                                "detected {} concurrent '{}' processes: {}",
                                list.len(),
                                name,
                                pids.join(", ")
                            ),
                            fix_hint: Some(
                                "Run `owo daemon stop && owo daemon install` to eliminate duplicate daemons"
                                    .to_owned(),
                            ),
                        });
                    }
                }
                if !dupes_found {
                    checks.push(DoctorCheckResult {
                        id: "process.duplicates".to_owned(),
                        status: "ok".to_owned(),
                        target: None,
                        message: "no duplicate OwO daemon processes running".to_owned(),
                        fix_hint: None,
                    });
                }

                // Stale, archived, and unlinked PID detection via live kernel executable paths.
                let releases_dir = owo_home.join("global").join("releases");
                let current_link = releases_dir.join("current");
                let active_rev = fs::read_link(&current_link).ok().and_then(|active_target| {
                    let active_dir = if active_target.is_absolute() {
                        active_target
                    } else {
                        releases_dir.join(active_target)
                    };
                    active_dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(ToOwned::to_owned)
                });
                let canonical_releases =
                    fs::canonicalize(&releases_dir).unwrap_or_else(|_| releases_dir.clone());

                for (name, list) in &by_name {
                    for proc_rec in list {
                        let effective = proc_rec.effective_executable();
                        let stale_msg = if proc_rec.executable_unlinked {
                            Some(if name == "owo-ptyd" {
                                format!(
                                    "PID {} ('owo-ptyd') is running from an unlinked executable ({}); macOS TCC/Sandbox fails proc_pidpath with ENOENT and denies ~/Documents reads in OwO Mux shells",
                                    proc_rec.pid,
                                    effective.display()
                                )
                            } else {
                                format!(
                                    "PID {} ('{}') is running from an unlinked executable ({})",
                                    proc_rec.pid,
                                    name,
                                    effective.display()
                                )
                            })
                        } else if let Some(rel_tail) =
                            strip_releases_rel_tail(effective, &releases_dir, &canonical_releases)
                        {
                            let mut comps = rel_tail.components();
                            match comps.next() {
                                Some(Component::Normal(rev_os)) => {
                                    let rev = rev_os.to_string_lossy();
                                    if matches!(
                                        comps.next(),
                                        Some(Component::Normal(sub))
                                            if sub == crate::lifecycle::APPS_ARCHIVE_DIRNAME
                                    ) {
                                        Some(format!(
                                            "PID {} ('{}') is running from archived bundle under releases/{}/{} ({})",
                                            proc_rec.pid,
                                            name,
                                            rev,
                                            crate::lifecycle::APPS_ARCHIVE_DIRNAME,
                                            effective.display()
                                        ))
                                    } else {
                                        active_rev
                                            .as_deref()
                                            .filter(|&a| rev != "current" && rev != a)
                                            .map(|active| {
                                                format!(
                                                    "PID {} ('{}') is running stale release '{}' while current is '{}'",
                                                    proc_rec.pid, name, rev, active
                                                )
                                            })
                                    }
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };

                        if let Some(message) = stale_msg {
                            alignment_issues += 1;
                            checks.push(DoctorCheckResult {
                                id: format!(
                                    "version.alignment.stale_pid.{}",
                                    sanitize_check_token(name)
                                ),
                                status: "failed".to_owned(),
                                target: Some(effective.display().to_string()),
                                message,
                                fix_hint: Some(stale_pid_fix_hint(name)),
                            });
                        }
                    }
                }
            }
        }
    }

    // 2. Dual `/Applications` vs `~/Applications` (or multi-dir) bundle detection.
    for (bundle_name, paths) in discovered_bundles {
        if paths.len() > 1 {
            alignment_issues += 1;
            let mut rendered = Vec::with_capacity(paths.len());
            for p in paths {
                let ver = inspector
                    .read_bundle_version(p)
                    .ok()
                    .flatten()
                    .map(|v| format!(" (v{v})"))
                    .unwrap_or_default();
                rendered.push(format!("{}{ver}", p.display()));
            }
            checks.push(DoctorCheckResult {
                id: format!(
                    "version.alignment.dual_bundle.{}",
                    sanitize_check_token(bundle_name)
                ),
                status: "failed".to_owned(),
                target: Some(bundle_name.clone()),
                message: format!(
                    "duplicate '{}' bundles found across app directories: {}",
                    bundle_name,
                    rendered.join(", ")
                ),
                fix_hint: Some(format!(
                    "Remove the duplicate '{}' copy (keep one canonical /Applications bundle)",
                    bundle_name
                )),
            });
        }
    }

    // 3. Live `service.health` version and `build_commit` alignment.
    if let Some(health) = live_health {
        let mut commits: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut versions: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Some(v) = health.get("version").and_then(Value::as_str) {
            versions.entry(v.to_owned()).or_default().push("owod".to_owned());
        }
        if let Some(c) = health.get("build_commit").and_then(Value::as_str) {
            commits.entry(c.to_owned()).or_default().push("owod".to_owned());
        }
        if let Some(cli_commit) = owo_ctl::compiled_build_commit() {
            commits
                .entry(cli_commit.to_owned())
                .or_default()
                .push("owo".to_owned());
        }
        if let Some(services) = health.get("services").and_then(Value::as_array) {
            let manifest_aligned: BTreeSet<String> = discover_component_manifests(owo_home)
                .unwrap_or_default()
                .into_iter()
                .filter(|manifest| manifest.doctor_core_alignment)
                .map(|manifest| manifest.service_id)
                .collect();
            for svc in services {
                let Some(obj) = svc.as_object() else {
                    continue;
                };
                if !obj.get("online").and_then(Value::as_bool).unwrap_or(false) {
                    continue;
                }
                let sid = obj
                    .get("service_id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                // Only align core workspace services; companion repos (`speak`, `macros`, `harness`, `frame`)
                // and third-party plugins carry independent repo versions and commits.
                if !CORE_ALIGNMENT_SERVICE_IDS.contains(&sid) && !manifest_aligned.contains(sid) {
                    continue;
                }
                if let Some(v) = obj.get("version").and_then(Value::as_str) {
                    if !v.is_empty() {
                        versions.entry(v.to_owned()).or_default().push(sid.to_owned());
                    }
                }
                if let Some(c) = obj.get("build_commit").and_then(Value::as_str) {
                    if !c.is_empty() {
                        commits.entry(c.to_owned()).or_default().push(sid.to_owned());
                    }
                }
            }
        }
        if commits.len() > 1 || versions.len() > 1 {
            alignment_issues += 1;
            let mut parts = Vec::new();
            if commits.len() > 1 {
                let list: Vec<String> = commits
                    .iter()
                    .map(|(c, svcs)| format!("{c}=[{}]", svcs.join(",")))
                    .collect();
                parts.push(format!("build_commit skew: {}", list.join("; ")));
            }
            if versions.len() > 1 {
                let list: Vec<String> = versions
                    .iter()
                    .map(|(v, svcs)| format!("{v}=[{}]", svcs.join(",")))
                    .collect();
                parts.push(format!("version skew: {}", list.join("; ")));
            }
            checks.push(DoctorCheckResult {
                id: "version.alignment.commits".to_owned(),
                status: "failed".to_owned(),
                target: None,
                message: parts.join(" | "),
                fix_hint: Some(
                    "Run `scripts/dev-swap.sh` or `owo daemon install` to align all running daemons"
                        .to_owned(),
                ),
            });
        }
    }

    if alignment_issues == 0 {
        checks.push(DoctorCheckResult {
            id: "version.alignment".to_owned(),
            status: "ok".to_owned(),
            target: None,
            message: "installed bundles and running services are version-aligned".to_owned(),
            fix_hint: None,
        });
    }
}

fn strip_releases_rel_tail(
    path: &Path,
    releases_dir: &Path,
    canonical_releases: &Path,
) -> Option<PathBuf> {
    if let Ok(tail) = path.strip_prefix(canonical_releases) {
        return Some(tail.to_path_buf());
    }
    if let Ok(tail) = path.strip_prefix(releases_dir) {
        return Some(tail.to_path_buf());
    }
    if let Ok(without_private) = path.strip_prefix("/private") {
        let rooted = Path::new("/").join(without_private);
        if let Ok(tail) = rooted.strip_prefix(releases_dir) {
            return Some(tail.to_path_buf());
        }
    }
    if let Ok(without_private) = canonical_releases.strip_prefix("/private") {
        let rooted_releases = Path::new("/").join(without_private);
        if let Ok(tail) = path.strip_prefix(&rooted_releases) {
            return Some(tail.to_path_buf());
        }
    }
    None
}

fn stale_pid_fix_hint(name: &str) -> String {
    match name {
        "owo-ptyd" => "When safe to close live PTY sessions, restart owo-ptyd via `launchctl kickstart -k gui/$UID/dev.owo.ptyd` (or close all OwO Mux tabs and run `owo updater check`)".to_owned(),
        "owod" => "Restart owod via `owo daemon restart` or `launchctl kickstart -k gui/$UID/dev.owo.owod`".to_owned(),
        "owo-authd" | "owo-buddyd" | "owo-hw-broker" | "owo-stats" | "owo-updater"
        | "owo-printd" | "owo-osrsd" | "owo-frame" => {
            let suffix = name.strip_prefix("owo-").unwrap_or(name);
            format!(
                "Restart {name} via `owo daemon install` or `launchctl kickstart -k gui/$UID/dev.owo.{suffix}`"
            )
        }
        other => format!(
            "Quit and relaunch '{other}' (or run `owo daemon install` for LaunchAgent-managed daemons)"
        ),
    }
}

/// Validates and (when `fix = true`) migrates a legacy v1 `~/.config/owo/owo.toml` file into
/// `owod`'s `owo.db` via `config.import_batch` (`tag: "legacy-owo-toml"`), rejecting secret-typed
/// keys with macOS Keychain guidance and archiving the migrated file to `.migrated` for idempotency.
pub fn check_or_migrate_legacy_owo_toml(
    legacy_path: &Path,
    socket_path: &Path,
    fix: bool,
    checks: &mut Vec<DoctorCheckResult>,
) {
    let target_str = legacy_path.display().to_string();
    if let Some(parent) = legacy_path.parent() {
        if let Err(err) = check_not_symlink(parent) {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("refused symlinked legacy config directory: {err}"),
                fix_hint: Some("Replace symlinked ~/.config/owo with a real directory".to_owned()),
            });
            return;
        }
    }
    let meta = match check_not_symlink(legacy_path) {
        Ok(Some(m)) => m,
        Ok(None) => return,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("refused symlinked legacy owo.toml: {err}"),
                fix_hint: Some(
                    "Remove the symlink or replace it with a regular 0600 file before migrating"
                        .to_owned(),
                ),
            });
            return;
        }
    };
    if !meta.is_file() {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: "legacy owo.toml path is not a regular file".to_owned(),
            fix_hint: Some(
                "Remove or replace the non-regular entry at ~/.config/owo/owo.toml".to_owned(),
            ),
        });
        return;
    }
    let expected_uid = owo_ctl::transport::current_euid();
    let mode = meta.permissions().mode() & 0o7777;
    if meta.uid() != expected_uid || (mode & 0o022) != 0 {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: format!(
                "refused insecure legacy owo.toml (uid={}, expected_uid={expected_uid}, mode={mode:04o}); must be same-UID and 0600/0644",
                meta.uid()
            ),
            fix_hint: Some("Run `chmod 0600 ~/.config/owo/owo.toml` and retry `owo doctor --fix`".to_owned()),
        });
        return;
    }
    if meta.len() > MAX_LEGACY_TOML_BYTES {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: format!(
                "legacy owo.toml exceeds {MAX_LEGACY_TOML_BYTES}-byte safety cap ({} bytes)",
                meta.len()
            ),
            fix_hint: Some("Inspect ~/.config/owo/owo.toml for unintended large data".to_owned()),
        });
        return;
    }

    let file = match open_regular_nofollow(legacy_path) {
        Ok(f) => f,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("failed to open legacy owo.toml: {err}"),
                fix_hint: Some("Verify read permissions on ~/.config/owo/owo.toml".to_owned()),
            });
            return;
        }
    };
    let mut raw = Vec::new();
    if let Err(err) = Read::take(file, MAX_LEGACY_TOML_BYTES + 1).read_to_end(&mut raw) {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: format!("failed to read legacy owo.toml: {err}"),
            fix_hint: None,
        });
        return;
    }
    if raw.len() as u64 > MAX_LEGACY_TOML_BYTES {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: format!(
                "legacy owo.toml exceeded {MAX_LEGACY_TOML_BYTES}-byte limit while reading"
            ),
            fix_hint: None,
        });
        return;
    }
    let content = match String::from_utf8(raw) {
        Ok(s) => s,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("legacy owo.toml is not valid UTF-8: {err}"),
                fix_hint: None,
            });
            return;
        }
    };

    let parsed = match parse_legacy_owo_toml(&content) {
        Ok(p) => p,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("failed to parse legacy owo.toml: {err}"),
                fix_hint: Some("Fix syntax errors in ~/.config/owo/owo.toml and retry".to_owned()),
            });
            return;
        }
    };

    if !fix {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "warn".to_owned(),
            target: Some(target_str),
            message: format!(
                "legacy v1 owo.toml detected ({} non-secret key(s) ready to migrate, {} secret key(s) require Keychain)",
                parsed.entries.len(),
                parsed.rejected_secrets.len()
            ),
            fix_hint: Some(
                "Run `owo doctor --fix` while `owod` is running to import non-secret keys into owo.db"
                    .to_owned(),
            ),
        });
        return;
    }

    if !parsed.entries.is_empty() {
        let mut rpc = match RpcClient::connect(socket_path, LEGACY_MIGRATION_RPC_TIMEOUT) {
            Ok(client) => client,
            Err(err) => {
                checks.push(DoctorCheckResult {
                    id: "legacy.owo_toml".to_owned(),
                    status: "warn".to_owned(),
                    target: Some(target_str),
                    message: format!(
                        "cannot migrate legacy owo.toml while owod is offline at {}: {err}",
                        socket_path.display()
                    ),
                    fix_hint: Some(
                        "Start `owod` (`owo daemon start`) and re-run `owo doctor --fix`"
                            .to_owned(),
                    ),
                });
                return;
            }
        };
        let entries_val = match serde_json::to_value(&parsed.entries) {
            Ok(v) => v,
            Err(err) => {
                checks.push(DoctorCheckResult {
                    id: "legacy.owo_toml".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(target_str),
                    message: format!("failed to encode legacy owo.toml entries: {err}"),
                    fix_hint: None,
                });
                return;
            }
        };
        let mut params = Map::new();
        params.insert("entries".to_owned(), entries_val);
        params.insert(
            "tag".to_owned(),
            Value::String(LEGACY_TOML_IMPORT_TAG.to_owned()),
        );
        if let Err(err) = rpc.call_raw("config.import_batch", params) {
            checks.push(DoctorCheckResult {
                id: "legacy.owo_toml".to_owned(),
                status: "failed".to_owned(),
                target: Some(target_str),
                message: format!("config.import_batch rejected legacy owo.toml: {err}"),
                fix_hint: Some(
                    "Inspect invalid keys in ~/.config/owo/owo.toml and retry".to_owned(),
                ),
            });
            return;
        }
    }

    let archive_path = append_suffix(legacy_path, ".migrated");
    if let Err(err) = check_not_symlink(&archive_path) {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(archive_path.display().to_string()),
            message: format!("refused symlink at legacy archive destination: {err}"),
            fix_hint: Some("Remove the symlink at ~/.config/owo/owo.toml.migrated".to_owned()),
        });
        return;
    }
    if let Err(err) = fs::rename(legacy_path, &archive_path) {
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml".to_owned(),
            status: "failed".to_owned(),
            target: Some(target_str),
            message: format!(
                "imported legacy owo.toml into owo.db but failed to archive to '{}': {err}",
                archive_path.display()
            ),
            fix_hint: Some(
                "Manually rename ~/.config/owo/owo.toml to ~/.config/owo/owo.toml.migrated"
                    .to_owned(),
            ),
        });
        return;
    }
    let _ = fs::set_permissions(&archive_path, fs::Permissions::from_mode(0o600));

    checks.push(DoctorCheckResult {
        id: "legacy.owo_toml".to_owned(),
        status: "fixed".to_owned(),
        target: Some(archive_path.display().to_string()),
        message: format!(
            "migrated {} non-secret key(s) from legacy owo.toml into owo.db (tag '{}') and archived file",
            parsed.entries.len(),
            LEGACY_TOML_IMPORT_TAG
        ),
        fix_hint: None,
    });

    if !parsed.rejected_secrets.is_empty() {
        let key_names: Vec<&str> = parsed
            .rejected_secrets
            .iter()
            .map(|r| r.key.as_str())
            .collect();
        checks.push(DoctorCheckResult {
            id: "legacy.owo_toml.secrets".to_owned(),
            status: "warn".to_owned(),
            target: Some(archive_path.display().to_string()),
            message: format!(
                "rejected {} secret key(s) [{}] — plaintext secrets are never stored in owo.db",
                key_names.len(),
                key_names.join(", ")
            ),
            fix_hint: Some(
                "Store secret values in macOS Keychain and configure 'keychain://<service>/<account>' references via `owo config set`"
                    .to_owned(),
            ),
        });
    }
}

/// Backs up all SQLite databases discovered dynamically via component `storage.sqlite_dbs[]`
/// (plus any existing `*.db` files in `$OWO_HOME/global/db/`) at `0600` permissions.
pub fn execute_backup(owo_home: &Path, out_dir: Option<&Path>) -> Result<BackupReport, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    let _ = check_not_symlink(owo_home)?;

    let (backup_dir, enforce_out_0700) = match out_dir {
        Some(dir) => {
            reject_traversal(dir, "--out")?;
            let _ = check_not_symlink(dir)?;
            ensure_external_dir(dir)?;
            (dir.to_path_buf(), false)
        }
        None => {
            let backups_root = owo_home.join("global").join("backups");
            check_no_symlink_components_under(owo_home, &backups_root)?;
            ensure_dir_0700(&backups_root)?;
            let dir = backups_root.join(format!("backup-{}", now_unix_ms()));
            ensure_dir_0700(&dir)?;
            (dir, true)
        }
    };

    let mut targets: Vec<(String, String, String, PathBuf)> = Vec::new();
    let mut seen_paths: BTreeSet<PathBuf> = BTreeSet::new();

    for db in discover_component_dbs(owo_home)? {
        if !db.backup {
            continue;
        }
        if check_not_symlink(&db.full_path)?.is_none() {
            continue;
        }
        if seen_paths.insert(db.full_path.clone()) {
            targets.push((db.service_id, db.name, db.rel_path, db.full_path));
        }
    }

    // Dynamically discover any existing *.db files under global/db not already covered by a manifest.
    let global_db_dir = owo_home.join("global").join("db");
    check_no_symlink_components_under(owo_home, &global_db_dir)?;
    if let Some(meta) = check_not_symlink(&global_db_dir)? {
        if meta.is_dir() {
            for p in list_sorted_with_ext(&global_db_dir, "db")? {
                let _ = check_not_symlink(&p)?;
                if seen_paths.insert(p.clone()) {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        let _ = validate_safe_filename(name, "global db filename")?;
                        targets.push(("global".to_owned(), name.to_owned(), name.to_owned(), p));
                    }
                }
            }
        }
    }

    let mut databases = Vec::with_capacity(targets.len());
    for (service_id, name, rel_path, src_path) in targets {
        check_no_symlink_components_under(owo_home, &src_path)?;
        ensure_no_uncheckpointed_wal(&src_path)?;

        let archive_rel_path = format!("dbs/{service_id}/{rel_path}");
        let rel_buf = validate_safe_rel_path_max(
            &archive_rel_path,
            MAX_ARCHIVE_REL_PATH_BYTES,
            "backup archive path",
        )?;
        let dest_path = backup_dir.join(rel_buf);
        check_no_symlink_components_under(&backup_dir, &dest_path)?;

        let size_bytes = copy_atomic_0600(&src_path, &dest_path, "backup", true)?;
        // Read user_version from the copied archive file (zero TOCTOU between read and copy).
        let user_version = read_sqlite_header_user_version(&dest_path)?;
        databases.push(BackupDbRecord {
            service_id,
            name,
            rel_path,
            archive_rel_path,
            user_version,
            size_bytes,
        });
    }

    let manifest_path = backup_dir.join(BACKUP_MANIFEST_FILENAME);
    let manifest_json = json!({
        "schema_version": 1,
        "created_ts_ms": now_unix_ms(),
        "databases": backup_records_to_json(&databases),
    });
    let encoded = serde_json::to_vec_pretty(&manifest_json)
        .map_err(|err| RpcError::Protocol(format!("serialize backup manifest: {err}")))?;
    if enforce_out_0700 {
        crate::write_atomic_0600(&manifest_path, &encoded, "backup-manifest")?;
    } else {
        write_atomic_0600_external(&manifest_path, &encoded, "backup-manifest")?;
    }

    Ok(BackupReport {
        backup_dir,
        manifest_path,
        databases,
    })
}

/// Restores SQLite databases from `from_dir/backup-manifest.json` strictly into authorized paths
/// declared by installed component manifests' `storage.sqlite_dbs[]` (or `$OWO_HOME/global/db/`),
/// enforcing `0600` permissions, SQLite header `[60..64]` match, and symlink/traversal rejection.
pub fn execute_restore(owo_home: &Path, from_dir: &Path) -> Result<RestoreReport, RpcError> {
    reject_traversal(owo_home, "OWO_HOME")?;
    reject_traversal(from_dir, "--from")?;
    let _ = check_not_symlink(owo_home)?;
    let Some(from_meta) = check_not_symlink(from_dir)? else {
        return Err(RpcError::InvalidArgument(format!(
            "backup directory '{}' does not exist",
            from_dir.display()
        )));
    };
    if !from_meta.is_dir() {
        return Err(RpcError::InvalidArgument(format!(
            "backup path '{}' is not a directory",
            from_dir.display()
        )));
    }

    let manifest_path = from_dir.join(BACKUP_MANIFEST_FILENAME);
    let records = read_backup_manifest(&manifest_path)?;

    // Build authorized destination map strictly from discovered storage.sqlite_dbs[].
    let mut authorized: BTreeMap<(String, String), PathBuf> = BTreeMap::new();
    for db in discover_component_dbs(owo_home)? {
        authorized.insert((db.service_id, db.rel_path), db.full_path);
    }

    // Pre-validate every archive, destination, and sibling db-versions.json before mutating disk.
    let mut plan: Vec<(BackupDbRecord, PathBuf, PathBuf)> = Vec::with_capacity(records.len());
    let mut validated_ledgers: BTreeSet<PathBuf> = BTreeSet::new();

    for rec in records {
        let archive_rel = validate_safe_rel_path_max(
            &rec.archive_rel_path,
            MAX_ARCHIVE_REL_PATH_BYTES,
            "archive_rel_path",
        )?;
        let src_path = from_dir.join(archive_rel);
        check_no_symlink_components_under(from_dir, &src_path)?;

        let dest_path = if let Some(path) =
            authorized.get(&(rec.service_id.clone(), rec.rel_path.clone()))
        {
            path.clone()
        } else if rec.service_id == "global" {
            let safe_name = validate_safe_filename(&rec.rel_path, "global restore filename")?;
            if !safe_name.ends_with(".db") {
                return Err(RpcError::InvalidArgument(format!(
                    "refusing non-.db global restore target '{safe_name}'"
                )));
            }
            owo_home.join("global").join("db").join(safe_name)
        } else {
            return Err(RpcError::InvalidArgument(format!(
                "refusing restore of undeclared database '{}:{}' (not listed in any installed component storage.sqlite_dbs[])",
                rec.service_id, rec.rel_path
            )));
        };

        check_no_symlink_components_under(owo_home, &dest_path)?;
        if let Some(dest_meta) = check_not_symlink(&dest_path)? {
            if dest_meta.is_dir() {
                return Err(RpcError::InvalidArgument(format!(
                    "refusing to overwrite directory '{}' during restore",
                    dest_path.display()
                )));
            }
        }

        if let Some(parent) = dest_path.parent() {
            let versions_path = parent.join(DB_VERSIONS_FILENAME);
            if validated_ledgers.insert(versions_path.clone())
                && check_not_symlink(&versions_path)?.is_some()
            {
                let _ = read_db_versions_file(&versions_path)?;
            }
        }

        let archived_ver = read_sqlite_header_user_version(&src_path)?;
        if archived_ver != rec.user_version {
            return Err(RpcError::Protocol(format!(
                "backup archive '{}' header user_version ({archived_ver}) does not match manifest ({})",
                src_path.display(),
                rec.user_version
            )));
        }
        plan.push((rec, src_path, dest_path));
    }

    let mut restored = Vec::with_capacity(plan.len());
    for (mut rec, src_path, dest_path) in plan {
        let copied =
            atomic_restore_db_from_snapshot(&src_path, &dest_path, Some(rec.user_version))?;
        rec.size_bytes = copied;

        if let Some(parent) = dest_path.parent() {
            let versions_path = parent.join(DB_VERSIONS_FILENAME);
            if check_not_symlink(&versions_path)?.is_some() {
                if let Some(db_name) = dest_path.file_name().and_then(|n| n.to_str()) {
                    let mut ledger = read_db_versions_file(&versions_path)?;
                    let extra = ledger
                        .get(db_name)
                        .map(|r| r.extra.clone())
                        .unwrap_or_default();
                    ledger.insert(
                        db_name.to_owned(),
                        DbVersionRecord {
                            user_version: rec.user_version,
                            pre_migration_backup: None,
                            updated_ts_ms: now_unix_ms(),
                            extra,
                        },
                    );
                    write_db_versions_file(&versions_path, &ledger)?;
                }
            }
        }
        restored.push(rec);
    }

    Ok(RestoreReport {
        backup_dir: from_dir.to_path_buf(),
        restored,
    })
}

/// CLI entrypoint for `owo doctor [--fix] [--strict]`.
pub fn run_doctor_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let mut fix = false;
    let mut strict = false;
    for arg in args {
        match arg.as_str() {
            "--fix" if !fix => fix = true,
            "--strict" if !strict => strict = true,
            _ => {
                return Err(RpcError::InvalidArgument(
                    "usage: owo doctor [--fix] [--strict]".to_owned(),
                ));
            }
        }
    }
    let owo_home = resolve_owo_home()?;
    let socket_path = resolve_socket_path()?;
    let launchctl_allowed =
        check_launchctl_env(std::env::var_os(OWO_LAUNCHCTL_ENV).as_deref()).is_ok();
    let check_shim = launchctl_allowed || resolve_active_owo_cli_target(&owo_home).is_some();
    let home = if check_shim {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .filter(|p| reject_traversal(p, "HOME").is_ok())
    } else {
        None
    };
    // Never let `OWO_LAUNCHCTL=forbid` sandboxes mutate a live `HOMEBREW_PREFIX` outside `HOME`.
    let homebrew_prefix = if check_shim {
        std::env::var_os("HOMEBREW_PREFIX")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .filter(|p| {
                reject_traversal(p, "HOMEBREW_PREFIX").is_ok()
                    && (launchctl_allowed
                        || home.as_deref().is_some_and(|h| p.starts_with(h)))
            })
    } else {
        None
    };
    let (daemon_env, daemon_env_err) = match DaemonEnv::from_system_env() {
        Ok(env) => (
            (launchctl_allowed || env.plist_dir.exists()).then_some(env),
            None,
        ),
        Err(err) => (None, launchctl_allowed.then(|| err.to_string())),
    };
    let discovery_roots = default_manifest_discovery_roots(&owo_home, None)?;
    let mut launchctl = SystemLaunchctlRunner;
    let mut inspector = SystemHostInspector::new(owo_home, socket_path.clone());
    let mut host = DoctorHostContext {
        home,
        homebrew_prefix,
        daemon_env,
        launchctl: Some(&mut launchctl),
        check_launchd_loaded: launchctl_allowed,
        inspect_live_processes: launchctl_allowed,
        run_codesign: launchctl_allowed,
        inspector: &mut inspector,
    };
    let mut report = run_doctor_with_host(&discovery_roots, &socket_path, fix, strict, &mut host)?;
    if let Some(err) = daemon_env_err {
        report.push_checks(vec![DoctorCheckResult {
            id: "launchd.env".to_owned(),
            status: "warn".to_owned(),
            target: None,
            message: format!("could not resolve the LaunchAgent environment: {err}"),
            fix_hint: Some("Check HOME and OWO_HOME, then rerun `owo doctor`".to_owned()),
        }]);
    }
    write_pretty_json(stdout, &report.to_json_value())?;
    if !report.ok {
        if report.failed_count > 0 {
            return Err(RpcError::DoctorFailed {
                cause: format!("`owo doctor` found {} failing check(s).", report.failed_count),
                fix: "Inspect the failing checks above and rerun with `owo doctor --fix`."
                    .to_owned(),
            });
        }
        return Err(RpcError::DoctorFailed {
            cause: format!("`owo doctor --strict` found {} warning(s).", report.warn_count),
            fix: "Resolve the warnings above or rerun without `--strict`.".to_owned(),
        });
    }
    Ok(())
}

/// CLI entrypoint for `owo backup [--out <dir>]`.
pub fn run_backup_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let out_dir = match args {
        [] => None,
        [flag, dir] if flag == "--out" => {
            let p = PathBuf::from(dir);
            reject_traversal(&p, "--out")?;
            Some(p)
        }
        _ => {
            return Err(RpcError::InvalidArgument(
                "usage: owo backup [--out <dir>]".to_owned(),
            ));
        }
    };
    let owo_home = resolve_owo_home()?;
    if let Ok(sock) = resolve_socket_path() {
        if is_socket_actively_listening(&sock) {
            return Err(RpcError::Protocol(
                "refusing offline backup while owod is running; stop the daemon first (`owo daemon stop`)"
                    .to_owned(),
            ));
        }
    }
    let report = execute_backup(&owo_home, out_dir.as_deref())?;
    write_pretty_json(stdout, &report.to_json_value())
}

/// CLI entrypoint for `owo restore --from <dir>`.
pub fn run_restore_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let from_dir = match args {
        [flag, dir] if flag == "--from" => {
            let p = PathBuf::from(dir);
            reject_traversal(&p, "--from")?;
            p
        }
        _ => {
            return Err(RpcError::InvalidArgument(
                "usage: owo restore --from <dir>".to_owned(),
            ));
        }
    };
    let owo_home = resolve_owo_home()?;
    if let Ok(sock) = resolve_socket_path() {
        if is_socket_actively_listening(&sock) {
            return Err(RpcError::Protocol(
                "refusing offline restore while owod is running; stop the daemon first (`owo daemon stop`)"
                    .to_owned(),
            ));
        }
    }
    let report = execute_restore(&owo_home, &from_dir)?;
    write_pretty_json(stdout, &report.to_json_value())
}

fn ensure_no_uncheckpointed_wal(db_path: &Path) -> Result<(), RpcError> {
    let wal_path = append_suffix(db_path, "-wal");
    if let Some(meta) = check_not_symlink(&wal_path)? {
        if meta.len() > 0 {
            return Err(RpcError::Protocol(format!(
                "refusing raw copy of '{}' while non-empty WAL '{}' ({} bytes) is present; stop daemon and checkpoint WAL first",
                db_path.display(),
                wal_path.display(),
                meta.len()
            )));
        }
    }
    Ok(())
}

fn list_sorted_with_ext(dir: &Path, ext: &str) -> Result<Vec<PathBuf>, RpcError> {
    let mut out = Vec::new();
    for entry_res in
        fs::read_dir(dir).map_err(|err| io_err(format!("read_dir '{}'", dir.display()), err))?
    {
        let entry =
            entry_res.map_err(|err| io_err(format!("read_dir entry '{}'", dir.display()), err))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

fn component_manifest_from_ctl(
    ctl: owo_ctl::manifest::ComponentManifest,
) -> Result<ComponentManifest, RpcError> {
    let version = ctl.version.ok_or_else(|| {
        RpcError::InvalidArgument(format!(
            "component manifest '{}' missing string 'version'",
            ctl.manifest_path.display()
        ))
    })?;
    let launch = ctl.launch.ok_or_else(|| {
        RpcError::InvalidArgument(format!(
            "component manifest '{}' missing object 'launch'",
            ctl.manifest_path.display()
        ))
    })?;
    let sqlite_dbs = parse_storage_sqlite_dbs(ctl.storage.as_ref(), &ctl.manifest_path)?;
    let parsed_doc = parse_doctor_section(ctl.doctor.as_ref(), &ctl.manifest_path)?;

    Ok(ComponentManifest {
        service_id: ctl.service_id,
        version,
        manifest_path: ctl.manifest_path,
        owning_root: ctl.owning_root,
        app_bundle_path: ctl.app_bundle_path,
        executable_rel: ctl.executable_rel,
        launch_label: launch.label,
        launch_bin_rel: launch.bin_rel,
        launch_executable_rel: launch.executable_rel,
        launch_args: launch.args,
        launch_env: launch.env,
        launch_keep_alive: launch.keep_alive,
        launch_run_at_load: launch.run_at_load,
        launch_on_demand: launch.on_demand,
        launch_process_type: launch.process_type,
        launch_associated_bundle_identifiers: launch.associated_bundle_identifiers,
        bundle_name: ctl.bundle_name,
        sqlite_dbs,
        doctor_bin_rel: parsed_doc.bin_rel,
        doctor_args: parsed_doc.args,
        doctor_supports_fix: parsed_doc.supports_fix,
        doctor_checks: parsed_doc.checks,
        data_dir_rel: ctl.data_dir_rel,
        doctor_core_alignment: ctl.doctor_core_alignment,
    })
}

fn load_component_manifest(
    path: &Path,
    owning_root: &Path,
    app_bundle_path: Option<PathBuf>,
    expected_uid: u32,
) -> Result<ComponentManifest, RpcError> {
    let ctl = owo_ctl::manifest::load_component_manifest(
        path,
        owning_root,
        app_bundle_path,
        expected_uid,
        owo_ctl::manifest::ManifestParseMode::StrictV2,
    )
    .map_err(map_manifest_err)?;
    component_manifest_from_ctl(ctl)
}

fn parse_storage_sqlite_dbs(
    storage_obj: Option<&Map<String, Value>>,
    path: &Path,
) -> Result<Vec<ComponentSqliteDbSpec>, RpcError> {
    let Some(storage_obj) = storage_obj else {
        return Ok(Vec::new());
    };
    let Some(dbs_val) = storage_obj.get("sqlite_dbs") else {
        return Ok(Vec::new());
    };
    let Some(items) = dbs_val.as_array() else {
        return Err(RpcError::InvalidArgument(format!(
            "manifest '{}' field 'storage.sqlite_dbs' must be an array",
            path.display()
        )));
    };
    if items.len() > 16 {
        return Err(RpcError::InvalidArgument(format!(
            "manifest '{}' exceeds 16 storage.sqlite_dbs entries",
            path.display()
        )));
    }

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(rec) = item.as_object() else {
            return Err(RpcError::InvalidArgument(format!(
                "manifest '{}' storage.sqlite_dbs entry must be an object",
                path.display()
            )));
        };
        let name = rec.get("name").and_then(Value::as_str).ok_or_else(|| {
            RpcError::InvalidArgument(format!(
                "manifest '{}' storage.sqlite_dbs entry missing 'name'",
                path.display()
            ))
        })?;
        let _ = validate_safe_filename(name, "storage.sqlite_dbs[].name")?;

        let rel_path = rec.get("rel_path").and_then(Value::as_str).ok_or_else(|| {
            RpcError::InvalidArgument(format!(
                "manifest '{}' storage.sqlite_dbs entry missing 'rel_path'",
                path.display()
            ))
        })?;
        owo_ctl::manifest::validate_relative_manifest_path(rel_path).map_err(map_manifest_err)?;

        let schema_v64 = rec
            .get("schema_version")
            .and_then(Value::as_u64)
            .filter(|&v| v >= 1)
            .ok_or_else(|| {
                RpcError::InvalidArgument(format!(
                    "manifest '{}' storage.sqlite_dbs entry missing integer schema_version >= 1",
                    path.display()
                ))
            })?;
        let schema_version = u32::try_from(schema_v64).map_err(|_| {
            RpcError::InvalidArgument(format!(
                "manifest '{}' schema_version {schema_v64} exceeds u32",
                path.display()
            ))
        })?;

        let backup = rec.get("backup").and_then(Value::as_bool).unwrap_or(true);
        let rollback = rec.get("rollback").and_then(Value::as_bool).unwrap_or(true);

        out.push(ComponentSqliteDbSpec {
            name: name.to_owned(),
            rel_path: rel_path.to_owned(),
            schema_version,
            backup,
            rollback,
        });
    }
    Ok(out)
}

#[derive(Default)]
struct ParsedDoctorSection {
    bin_rel: Option<String>,
    args: Vec<String>,
    supports_fix: bool,
    checks: Vec<ComponentDoctorCheckSpec>,
}

fn parse_doctor_section(
    doc_obj: Option<&Map<String, Value>>,
    path: &Path,
) -> Result<ParsedDoctorSection, RpcError> {
    let Some(doc_obj) = doc_obj else {
        return Ok(ParsedDoctorSection::default());
    };
    let bin_rel = match doc_obj.get("bin_rel") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            owo_ctl::manifest::validate_relative_manifest_path(s).map_err(map_manifest_err)?;
            Some(s.clone())
        }
        Some(_) => {
            return Err(RpcError::InvalidArgument(format!(
                "manifest '{}' field 'doctor.bin_rel' must be a string",
                path.display()
            )));
        }
    };
    let mut doctor_args = Vec::new();
    if let Some(args_val) = doc_obj.get("args") {
        let Some(arr) = args_val.as_array() else {
            return Err(RpcError::InvalidArgument(format!(
                "manifest '{}' field 'doctor.args' must be an array",
                path.display()
            )));
        };
        if arr.len() > 16 {
            return Err(RpcError::InvalidArgument(format!(
                "manifest '{}' exceeds 16 doctor.args entries",
                path.display()
            )));
        }
        for item in arr {
            let Some(arg) = item.as_str() else {
                return Err(RpcError::InvalidArgument(format!(
                    "manifest '{}' doctor.args entries must be strings",
                    path.display()
                )));
            };
            owo_ctl::manifest::validate_launch_arg(arg).map_err(map_manifest_err)?;
            doctor_args.push(arg.to_owned());
        }
    }
    let supports_fix = doc_obj
        .get("supports_fix")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut checks = Vec::new();
    if let Some(checks_val) = doc_obj.get("checks") {
        let Some(arr) = checks_val.as_array() else {
            return Err(RpcError::InvalidArgument(format!(
                "manifest '{}' field 'doctor.checks' must be an array",
                path.display()
            )));
        };
        if arr.len() > 32 {
            return Err(RpcError::InvalidArgument(format!(
                "manifest '{}' exceeds 32 doctor.checks entries",
                path.display()
            )));
        }
        for item in arr {
            let Some(rec) = item.as_object() else {
                return Err(RpcError::InvalidArgument(format!(
                    "manifest '{}' doctor.checks entry must be an object",
                    path.display()
                )));
            };
            let id = rec
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::InvalidArgument(format!(
                        "manifest '{}' doctor.checks entry missing 'id'",
                        path.display()
                    ))
                })?
                .to_owned();
            let kind = rec
                .get("kind")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::InvalidArgument(format!(
                        "manifest '{}' doctor.checks entry missing 'kind'",
                        path.display()
                    ))
                })?
                .to_owned();
            if !matches!(
                kind.as_str(),
                "path_exists" | "mode_check" | "sqlite_header" | "socket_dial" | "command"
            ) {
                return Err(RpcError::InvalidArgument(format!(
                    "manifest '{}' doctor check '{id}' has unsupported kind '{kind}'",
                    path.display()
                )));
            }
            let target_rel = match rec.get("target_rel") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    owo_ctl::manifest::validate_relative_manifest_path(s)
                        .map_err(map_manifest_err)?;
                    Some(s.clone())
                }
                Some(_) => {
                    return Err(RpcError::InvalidArgument(format!(
                        "manifest '{}' doctor check '{id}' target_rel must be string",
                        path.display()
                    )));
                }
            };
            let fix_hint = rec
                .get("fix_hint")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            checks.push(ComponentDoctorCheckSpec {
                id,
                kind,
                target_rel,
                fix_hint,
            });
        }
    }

    Ok(ParsedDoctorSection {
        bin_rel,
        args: doctor_args,
        supports_fix,
        checks,
    })
}

fn check_or_fix_dir_0700(
    id: &str,
    owo_home: &Path,
    dir: &Path,
    fix: bool,
    checks: &mut Vec<DoctorCheckResult>,
) {
    if let Err(err) = check_no_symlink_components_under(owo_home, dir) {
        checks.push(DoctorCheckResult {
            id: id.to_owned(),
            status: "failed".to_owned(),
            target: Some(dir.display().to_string()),
            message: format!("directory symlink rejected: {err}"),
            fix_hint: Some("Replace symlink with a real 0700 directory".to_owned()),
        });
        return;
    }

    match check_not_symlink(dir) {
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: id.to_owned(),
                status: "failed".to_owned(),
                target: Some(dir.display().to_string()),
                message: format!("directory check failed: {err}"),
                fix_hint: Some("Replace symlink with a real 0700 directory".to_owned()),
            });
        }
        Ok(None) => {
            if fix {
                match ensure_dir_0700(dir) {
                    Ok(()) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "fixed".to_owned(),
                        target: Some(dir.display().to_string()),
                        message: "created missing directory with 0700 permissions".to_owned(),
                        fix_hint: None,
                    }),
                    Err(err) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "failed".to_owned(),
                        target: Some(dir.display().to_string()),
                        message: format!("failed to create directory: {err}"),
                        fix_hint: Some(format!("mkdir -m 0700 '{}'", dir.display())),
                    }),
                }
            } else {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: "required directory is missing".to_owned(),
                    fix_hint: Some("Run `owo doctor --fix` to create directory at 0700".to_owned()),
                });
            }
        }
        Ok(Some(meta)) => {
            if !meta.is_dir() {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: "expected directory, found non-directory".to_owned(),
                    fix_hint: Some(
                        "Move conflicting file out of the way and re-run `owo doctor --fix`"
                            .to_owned(),
                    ),
                });
                return;
            }
            let expected_uid = owo_ctl::transport::current_euid();
            let uid = meta.uid();
            let mode = meta.permissions().mode() & 0o777;
            if uid != expected_uid {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: format!(
                        "directory owned by uid {uid}, expected {expected_uid} (mode {mode:04o})"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering and fix ownership/permissions manually (not auto-fixed by `owo doctor --fix`)",
                        dir.display()
                    )),
                });
            } else if (mode & 0o022) != 0 {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: format!(
                        "refusing group/world-writable directory (mode {mode:04o}, possible tampering)"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering, then remove it or run `chmod 0700 '{}'` manually (not auto-fixed by `owo doctor --fix`)",
                        dir.display(),
                        dir.display()
                    )),
                });
            } else if mode == 0o700 {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "ok".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: "directory exists with 0700 permissions".to_owned(),
                    fix_hint: None,
                });
            } else if fix {
                match ensure_dir_0700(dir) {
                    Ok(()) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "fixed".to_owned(),
                        target: Some(dir.display().to_string()),
                        message: format!("tightened directory permissions from {mode:04o} to 0700"),
                        fix_hint: None,
                    }),
                    Err(err) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "failed".to_owned(),
                        target: Some(dir.display().to_string()),
                        message: format!("failed to tighten permissions from {mode:04o}: {err}"),
                        fix_hint: Some(format!(
                            "Inspect '{}' for tampering, then run `chmod 0700 '{}'` manually",
                            dir.display(),
                            dir.display()
                        )),
                    }),
                }
            } else {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(dir.display().to_string()),
                    message: format!("directory mode is {mode:04o}, expected 0700"),
                    fix_hint: Some(
                        "Run `owo doctor --fix` to tighten permissions to 0700".to_owned(),
                    ),
                });
            }
        }
    }
}

fn check_or_fix_socket(
    owo_home: &Path,
    socket_path: &Path,
    fix: bool,
    checks: &mut Vec<DoctorCheckResult>,
) {
    if let Err(err) = validate_socket_path(socket_path) {
        checks.push(DoctorCheckResult {
            id: "socket.path".to_owned(),
            status: "failed".to_owned(),
            target: Some(socket_path.display().to_string()),
            message: format!("invalid socket path: {err}"),
            fix_hint: Some(
                "Ensure OWO_HOME or OWO_CTL_SOCK keeps owod.sock <= 103 bytes".to_owned(),
            ),
        });
        return;
    }

    if socket_path.starts_with(owo_home) {
        if let Err(err) = check_no_symlink_components_under(owo_home, socket_path) {
            checks.push(DoctorCheckResult {
                id: "socket.owod".to_owned(),
                status: "failed".to_owned(),
                target: Some(socket_path.display().to_string()),
                message: format!("socket path symlink refused: {err}"),
                fix_hint: Some("Remove symlink in socket path and restart owod".to_owned()),
            });
            return;
        }
    }

    match check_not_symlink(socket_path) {
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: "socket.owod".to_owned(),
                status: "failed".to_owned(),
                target: Some(socket_path.display().to_string()),
                message: format!("socket symlink refused: {err}"),
                fix_hint: Some("Remove symlink at owod.sock and restart owod".to_owned()),
            });
        }
        Ok(None) => {
            checks.push(DoctorCheckResult {
                id: "socket.owod".to_owned(),
                status: "warn".to_owned(),
                target: Some(socket_path.display().to_string()),
                message: "owod.sock is not present (daemon appears offline)".to_owned(),
                fix_hint: Some("Start owod via `owo daemon start`".to_owned()),
            });
        }
        Ok(Some(meta)) => {
            if !meta.file_type().is_socket() {
                checks.push(DoctorCheckResult {
                    id: "socket.owod".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: "owod.sock exists but is not a Unix domain socket".to_owned(),
                    fix_hint: Some(
                        "Remove non-socket file at owod.sock and restart owod".to_owned(),
                    ),
                });
                return;
            }
            let expected_uid = owo_ctl::transport::current_euid();
            let uid = meta.uid();
            let mode = meta.permissions().mode() & 0o777;
            if uid != expected_uid {
                checks.push(DoctorCheckResult {
                    id: "socket.owod.mode".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: format!(
                        "owod.sock owned by uid {uid}, expected {expected_uid} (mode {mode:04o})"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering, remove it manually, and restart owod",
                        socket_path.display()
                    )),
                });
                return;
            }
            if (mode & 0o022) != 0 {
                checks.push(DoctorCheckResult {
                    id: "socket.owod.mode".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: format!(
                        "refusing group/world-writable owod.sock (mode {mode:04o}, possible tampering)"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering, remove it or run `chmod 0600 '{}'` manually, and restart owod",
                        socket_path.display(),
                        socket_path.display()
                    )),
                });
                return;
            }
            if mode != 0o600 {
                checks.push(DoctorCheckResult {
                    id: "socket.owod.mode".to_owned(),
                    status: "failed".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: format!("owod.sock mode is {mode:04o}, expected 0600"),
                    fix_hint: Some(
                        "Restart owod to recreate owod.sock with 0600 permissions".to_owned(),
                    ),
                });
                return;
            }
            match UnixStream::connect(socket_path) {
                Ok(_stream) => checks.push(DoctorCheckResult {
                    id: "socket.owod".to_owned(),
                    status: "ok".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: "owod.sock is listening with 0600 permissions".to_owned(),
                    fix_hint: None,
                }),
                Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
                    if fix {
                        match fs::remove_file(socket_path) {
                            Ok(()) => checks.push(DoctorCheckResult {
                                id: "socket.owod".to_owned(),
                                status: "fixed".to_owned(),
                                target: Some(socket_path.display().to_string()),
                                message: "removed stale disconnected owod.sock".to_owned(),
                                fix_hint: None,
                            }),
                            Err(rm_err) => checks.push(DoctorCheckResult {
                                id: "socket.owod".to_owned(),
                                status: "failed".to_owned(),
                                target: Some(socket_path.display().to_string()),
                                message: format!("failed to remove stale socket: {rm_err}"),
                                fix_hint: Some(
                                    "Remove stale owod.sock manually and restart owod".to_owned(),
                                ),
                            }),
                        }
                    } else {
                        checks.push(DoctorCheckResult {
                            id: "socket.owod".to_owned(),
                            status: "failed".to_owned(),
                            target: Some(socket_path.display().to_string()),
                            message: "owod.sock is stale (connection refused)".to_owned(),
                            fix_hint: Some(
                                "Run `owo doctor --fix` to remove stale socket".to_owned(),
                            ),
                        });
                    }
                }
                Err(err) => checks.push(DoctorCheckResult {
                    id: "socket.owod".to_owned(),
                    status: "warn".to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: format!("could not probe owod.sock: {err}"),
                    fix_hint: Some("Check `owo daemon status`".to_owned()),
                }),
            }
        }
    }
}

/// Resolves an optional install prefix from explicit override, `OWO_PREFIX`, `releases/current`,
/// or `current_exe()` walking up `bin/`/`libexec/`.
fn resolve_install_prefix_opt(
    owo_home: &Path,
    explicit_prefix: Option<&Path>,
) -> Result<Option<PathBuf>, RpcError> {
    if let Some(prefix) = explicit_prefix {
        reject_traversal(prefix, owo_ctl::manifest::ENV_OWO_PREFIX)?;
        return Ok(Some(prefix.to_path_buf()));
    }
    if let Some(env_prefix) =
        std::env::var_os(owo_ctl::manifest::ENV_OWO_PREFIX).filter(|v| !v.is_empty())
    {
        let path = PathBuf::from(env_prefix);
        reject_traversal(&path, owo_ctl::manifest::ENV_OWO_PREFIX)?;
        return Ok(Some(path));
    }
    let current_link = owo_home.join("global").join("releases").join("current");
    // Return the stable `releases/current` path (verified bounded inside `releases/`) rather than
    // the dereferenced `<rev>` directory so installed LaunchAgents follow atomic release swaps.
    if owo_ctl::manifest::resolve_releases_current_root(&current_link).is_ok_and(|p| p.is_dir()) {
        return Ok(Some(current_link));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(prefix) = owo_ctl::manifest::derive_install_prefix_from_exe(&exe) {
            return Ok(Some(prefix));
        }
    }
    Ok(None)
}

/// Resolves the active install prefix for prefix-relative `path_exists` probes (`libexec/*`, `bin/*`).
fn resolve_install_prefix(
    owo_home: &Path,
    explicit_prefix: Option<&Path>,
) -> Result<PathBuf, RpcError> {
    if let Some(prefix) = resolve_install_prefix_opt(owo_home, explicit_prefix)? {
        return Ok(prefix);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            return Ok(parent.to_path_buf());
        }
    }
    Ok(owo_home.join("global").join("releases").join("current"))
}

fn is_prefix_relative_probe_target(manifest: &ComponentManifest, rel: &str) -> bool {
    rel.starts_with("libexec/")
        || rel.starts_with("bin/")
        || rel.starts_with("share/")
        || rel.starts_with("Applications/")
        || rel.starts_with("Contents/")
        || manifest.executable_rel.as_deref() == Some(rel)
        || manifest.launch_bin_rel.as_deref() == Some(rel)
        || manifest.launch_executable_rel.as_deref() == Some(rel)
}

fn check_path_exists_probe(
    check_id: String,
    owo_home: &Path,
    app_bundle_dirs: &[PathBuf],
    base_dir: &Path,
    manifest: &ComponentManifest,
    probe: &ComponentDoctorCheckSpec,
) -> DoctorCheckResult {
    let Some(ref rel) = probe.target_rel else {
        return DoctorCheckResult {
            id: check_id,
            status: "failed".to_owned(),
            target: None,
            message: "path_exists probe missing target_rel".to_owned(),
            fix_hint: probe.fix_hint.clone(),
        };
    };

    if is_prefix_relative_probe_target(manifest, rel) {
        return match owo_ctl::manifest::resolve_target_path(
            &manifest.owning_root,
            manifest.app_bundle_path.as_deref(),
            manifest.bundle_name.as_deref(),
            rel,
            app_bundle_dirs,
        ) {
            Ok(resolved) if resolved.exists => DoctorCheckResult {
                id: check_id,
                status: "ok".to_owned(),
                target: Some(resolved.path.display().to_string()),
                message: "target path exists".to_owned(),
                fix_hint: None,
            },
            Ok(resolved) => DoctorCheckResult {
                id: check_id,
                status: "failed".to_owned(),
                target: Some(resolved.path.display().to_string()),
                message: "expected target path does not exist".to_owned(),
                fix_hint: probe.fix_hint.clone(),
            },
            Err(err) => DoctorCheckResult {
                id: check_id,
                status: "failed".to_owned(),
                target: Some(manifest_error_target(&err, manifest.owning_root.join(rel))),
                message: format!("target path rejected: {err}"),
                fix_hint: probe.fix_hint.clone(),
            },
        };
    }

    let target = base_dir.join(rel);
    if let Err(err) = check_no_symlink_components_under(owo_home, &target) {
        return DoctorCheckResult {
            id: check_id,
            status: "failed".to_owned(),
            target: Some(target.display().to_string()),
            message: format!("target path symlink rejected: {err}"),
            fix_hint: probe.fix_hint.clone(),
        };
    }
    match check_not_symlink(&target) {
        Ok(Some(_)) => DoctorCheckResult {
            id: check_id,
            status: "ok".to_owned(),
            target: Some(target.display().to_string()),
            message: "target path exists".to_owned(),
            fix_hint: None,
        },
        Ok(None) => DoctorCheckResult {
            id: check_id,
            status: "failed".to_owned(),
            target: Some(target.display().to_string()),
            message: "expected target path does not exist".to_owned(),
            fix_hint: probe.fix_hint.clone(),
        },
        Err(err) => DoctorCheckResult {
            id: check_id,
            status: "failed".to_owned(),
            target: Some(target.display().to_string()),
            message: format!("target path rejected: {err}"),
            fix_hint: probe.fix_hint.clone(),
        },
    }
}

struct ComponentCheckEnv<'a> {
    owo_home: &'a Path,
    app_bundle_dirs: &'a [PathBuf],
    socket_path: &'a Path,
    check_prefix: &'a str,
    fix: bool,
}

fn run_component_checks(
    env: &ComponentCheckEnv<'_>,
    manifest: &ComponentManifest,
    inspector: &mut dyn HostInspector,
    checked_dbs: &mut BTreeSet<PathBuf>,
    checks: &mut Vec<DoctorCheckResult>,
) {
    let owo_home = env.owo_home;
    let app_bundle_dirs = env.app_bundle_dirs;
    let socket_path = env.socket_path;
    let check_prefix = env.check_prefix;
    let fix = env.fix;
    let base_dir = match resolve_component_data_dir(owo_home, &manifest.service_id) {
        Ok(dir) => dir,
        Err(err) => {
            checks.push(DoctorCheckResult {
                id: format!("{check_prefix}.data_dir"),
                status: "failed".to_owned(),
                target: None,
                message: format!("failed to resolve component data dir: {err}"),
                fix_hint: None,
            });
            return;
        }
    };

    for db in &manifest.sqlite_dbs {
        let db_path = base_dir.join(&db.rel_path);
        let db_id = format!("{check_prefix}.db.{}", db.name);
        if let Err(err) = check_no_symlink_components_under(owo_home, &db_path) {
            checks.push(DoctorCheckResult {
                id: db_id,
                status: "failed".to_owned(),
                target: Some(db_path.display().to_string()),
                message: format!("component database symlink refused: {err}"),
                fix_hint: Some(
                    "Replace symlinked path with a real 0700 dir / 0600 SQLite file".to_owned(),
                ),
            });
            continue;
        }
        match check_not_symlink(&db_path) {
            Ok(Some(_)) => {
                if checked_dbs.insert(db_path.clone()) {
                    check_or_fix_sqlite_db(&db_id, owo_home, &db_path, fix, checks);
                }
            }
            Ok(None) => {}
            Err(err) => checks.push(DoctorCheckResult {
                id: db_id,
                status: "failed".to_owned(),
                target: Some(db_path.display().to_string()),
                message: format!("component database check failed: {err}"),
                fix_hint: Some("Replace symlinked DB with a real 0600 SQLite file".to_owned()),
            }),
        }
    }

    for probe in &manifest.doctor_checks {
        let check_id = format!("{check_prefix}.probe.{}", probe.id);
        match probe.kind.as_str() {
            "path_exists" => {
                checks.push(check_path_exists_probe(
                    check_id,
                    owo_home,
                    app_bundle_dirs,
                    &base_dir,
                    manifest,
                    probe,
                ));
            }
            "mode_check" => {
                let Some(ref rel) = probe.target_rel else {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: None,
                        message: "mode_check probe missing target_rel".to_owned(),
                        fix_hint: probe.fix_hint.clone(),
                    });
                    continue;
                };
                let target = base_dir.join(rel);
                check_or_fix_target_mode(
                    &check_id,
                    owo_home,
                    &target,
                    fix,
                    probe.fix_hint.as_deref(),
                    checks,
                );
            }
            "sqlite_header" => {
                let Some(ref rel) = probe.target_rel else {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: None,
                        message: "sqlite_header probe missing target_rel".to_owned(),
                        fix_hint: probe.fix_hint.clone(),
                    });
                    continue;
                };
                let target = base_dir.join(rel);
                if let Err(err) = check_no_symlink_components_under(owo_home, &target) {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("SQLite header path symlink rejected: {err}"),
                        fix_hint: probe.fix_hint.clone(),
                    });
                    continue;
                }
                match check_not_symlink(&target) {
                    Ok(None) => {
                        checks.push(DoctorCheckResult {
                            id: check_id,
                            status: "warn".to_owned(),
                            target: Some(target.display().to_string()),
                            message: "SQLite database does not exist yet (fresh or inactive install)"
                                .to_owned(),
                            fix_hint: probe.fix_hint.clone(),
                        });
                        continue;
                    }
                    Err(err) => {
                        checks.push(DoctorCheckResult {
                            id: check_id,
                            status: "failed".to_owned(),
                            target: Some(target.display().to_string()),
                            message: format!("SQLite header path rejected: {err}"),
                            fix_hint: probe.fix_hint.clone(),
                        });
                        continue;
                    }
                    Ok(Some(_)) => {}
                }
                match read_sqlite_header_user_version(&target) {
                    Ok(ver) => checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "ok".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("valid SQLite 3 header (user_version={ver})"),
                        fix_hint: None,
                    }),
                    Err(err) => checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("SQLite header check failed: {err}"),
                        fix_hint: probe.fix_hint.clone(),
                    }),
                }
            }
            "socket_dial" => {
                if socket_path.starts_with(owo_home)
                    && check_no_symlink_components_under(owo_home, socket_path).is_err()
                    || check_not_symlink(socket_path).is_err()
                {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: Some(socket_path.display().to_string()),
                        message: "socket_dial refused symlinked socket path".to_owned(),
                        fix_hint: probe.fix_hint.clone(),
                    });
                    continue;
                }
                let status = if is_socket_actively_listening(socket_path) {
                    "ok"
                } else {
                    "warn"
                };
                checks.push(DoctorCheckResult {
                    id: check_id,
                    status: status.to_owned(),
                    target: Some(socket_path.display().to_string()),
                    message: if status == "ok" {
                        "owod.sock reachable".to_owned()
                    } else {
                        "owod.sock offline".to_owned()
                    },
                    fix_hint: probe.fix_hint.clone(),
                });
            }
            "command" => {
                checks.push(run_command_doctor_probe(
                    check_id,
                    owo_home,
                    app_bundle_dirs,
                    manifest,
                    probe,
                    fix,
                    inspector,
                ));
            }
            other => {
                checks.push(DoctorCheckResult {
                    id: check_id,
                    status: "warn".to_owned(),
                    target: manifest.doctor_bin_rel.clone(),
                    message: format!("unsupported doctor probe kind '{other}'"),
                    fix_hint: probe.fix_hint.clone(),
                });
            }
        }
    }
}

fn format_command_probe_outcome(
    check_id: String,
    target_str: Option<String>,
    out: &CommandProbeOutput,
    success_status: &'static str,
    phase_label: &str,
    fix_hint: Option<String>,
) -> DoctorCheckResult {
    if out.timed_out {
        return DoctorCheckResult {
            id: check_id,
            status: "failed".to_owned(),
            target: target_str,
            message: format!(
                "{phase_label} timed out after {}s",
                DOCTOR_COMMAND_PROBE_TIMEOUT.as_secs()
            ),
            fix_hint,
        };
    }
    if out.exit_code == Some(0) {
        let fallback = if success_status == "fixed" {
            "command doctor probe repaired issue"
        } else {
            "command doctor probe passed"
        };
        return DoctorCheckResult {
            id: check_id,
            status: success_status.to_owned(),
            target: target_str,
            message: summarize_probe_output(out, fallback),
            fix_hint: None,
        };
    }
    let fallback = format!(
        "{phase_label} exited {}",
        out.exit_code.unwrap_or(1)
    );
    DoctorCheckResult {
        id: check_id,
        status: "failed".to_owned(),
        target: target_str,
        message: summarize_probe_output(out, &fallback),
        fix_hint,
    }
}

fn run_command_doctor_probe(
    check_id: String,
    owo_home: &Path,
    app_bundle_dirs: &[PathBuf],
    manifest: &ComponentManifest,
    probe: &ComponentDoctorCheckSpec,
    fix: bool,
    inspector: &mut dyn HostInspector,
) -> DoctorCheckResult {
    let Some(rel) = probe
        .target_rel
        .as_deref()
        .or(manifest.doctor_bin_rel.as_deref())
    else {
        return DoctorCheckResult {
            id: check_id,
            status: "failed".to_owned(),
            target: None,
            message: "command doctor probe missing doctor.bin_rel or target_rel".to_owned(),
            fix_hint: probe.fix_hint.clone(),
        };
    };

    let resolved = match owo_ctl::manifest::resolve_target_path(
        &manifest.owning_root,
        manifest.app_bundle_path.as_deref(),
        manifest.bundle_name.as_deref(),
        rel,
        app_bundle_dirs,
    ) {
        Ok(resolved) => resolved,
        Err(err) => {
            return DoctorCheckResult {
                id: check_id,
                status: "failed".to_owned(),
                target: Some(manifest_error_target(&err, manifest.owning_root.join(rel))),
                message: format!("command probe path rejected: {err}"),
                fix_hint: probe.fix_hint.clone(),
            };
        }
    };
    let bin_path = resolved.path.clone();
    let target_str = Some(bin_path.display().to_string());
    if let Err(err) = owo_ctl::manifest::open_verified_target_file(&resolved) {
        return DoctorCheckResult {
            id: check_id,
            status: "failed".to_owned(),
            target: target_str,
            message: format!("command probe binary rejected (O_NOFOLLOW): {err}"),
            fix_hint: probe.fix_hint.clone(),
        };
    }

    let owo_home_str = owo_home.display().to_string();
    let base_args: Vec<String> = manifest
        .doctor_args
        .iter()
        .map(|a| a.replace("${OWO_HOME}", &owo_home_str))
        .collect();

    let first_out = match inspector.run_command_probe(
        &bin_path,
        &base_args,
        DOCTOR_COMMAND_PROBE_TIMEOUT,
        DOCTOR_COMMAND_PROBE_MAX_BYTES,
    ) {
        Ok(out) => out,
        Err(err) => {
            return DoctorCheckResult {
                id: check_id,
                status: "failed".to_owned(),
                target: target_str,
                message: format!("command probe failed to run: {err}"),
                fix_hint: probe.fix_hint.clone(),
            };
        }
    };

    if first_out.timed_out || first_out.exit_code == Some(0) || !(fix && manifest.doctor_supports_fix)
    {
        return format_command_probe_outcome(
            check_id,
            target_str,
            &first_out,
            "ok",
            "command doctor probe",
            probe.fix_hint.clone(),
        );
    }

    let mut fix_args = base_args;
    if !fix_args.iter().any(|a| a == "--fix") {
        fix_args.push("--fix".to_owned());
    }
    match inspector.run_command_probe(
        &bin_path,
        &fix_args,
        DOCTOR_COMMAND_PROBE_TIMEOUT,
        DOCTOR_COMMAND_PROBE_MAX_BYTES,
    ) {
        Ok(fix_out) => format_command_probe_outcome(
            check_id,
            target_str,
            &fix_out,
            "fixed",
            "command doctor probe --fix",
            probe.fix_hint.clone(),
        ),
        Err(err) => DoctorCheckResult {
            id: check_id,
            status: "failed".to_owned(),
            target: target_str,
            message: format!("command doctor probe --fix failed to run: {err}"),
            fix_hint: probe.fix_hint.clone(),
        },
    }
}

fn summarize_probe_output(out: &CommandProbeOutput, fallback: &str) -> String {
    let raw = if !out.stderr.trim().is_empty() && out.exit_code != Some(0) {
        out.stderr.trim()
    } else if !out.stdout.trim().is_empty() {
        out.stdout.trim()
    } else if !out.stderr.trim().is_empty() {
        out.stderr.trim()
    } else {
        return fallback.to_owned();
    };
    let first_line = raw.lines().next().unwrap_or(fallback).trim();
    let snippet: String = first_line.chars().take(240).collect();
    if out.truncated {
        format!("{snippet} [output truncated at 64 KiB]")
    } else {
        snippet
    }
}

fn check_or_fix_target_mode(
    id: &str,
    owo_home: &Path,
    target: &Path,
    fix: bool,
    fix_hint: Option<&str>,
    checks: &mut Vec<DoctorCheckResult>,
) {
    if let Err(err) = check_no_symlink_components_under(owo_home, target) {
        checks.push(DoctorCheckResult {
            id: id.to_owned(),
            status: "failed".to_owned(),
            target: Some(target.display().to_string()),
            message: format!("symlink refused: {err}"),
            fix_hint: fix_hint.map(ToOwned::to_owned),
        });
        return;
    }

    match check_not_symlink(target) {
        Err(err) => checks.push(DoctorCheckResult {
            id: id.to_owned(),
            status: "failed".to_owned(),
            target: Some(target.display().to_string()),
            message: format!("symlink refused: {err}"),
            fix_hint: fix_hint.map(ToOwned::to_owned),
        }),
        Ok(None) => checks.push(DoctorCheckResult {
            id: id.to_owned(),
            status: "warn".to_owned(),
            target: Some(target.display().to_string()),
            message: "target path does not exist yet".to_owned(),
            fix_hint: fix_hint.map(ToOwned::to_owned),
        }),
        Ok(Some(meta)) => {
            let expected = if meta.is_dir() { 0o700 } else { 0o600 };
            let expected_uid = owo_ctl::transport::current_euid();
            let uid = meta.uid();
            let mode = meta.permissions().mode() & 0o777;
            if uid != expected_uid {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(target.display().to_string()),
                    message: format!(
                        "path owned by uid {uid}, expected {expected_uid} (mode {mode:04o})"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering and fix ownership/permissions manually (not auto-fixed by `owo doctor --fix`)",
                        target.display()
                    )),
                });
            } else if (mode & 0o022) != 0 {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(target.display().to_string()),
                    message: format!(
                        "refusing group/world-writable path (mode {mode:04o}, possible tampering)"
                    ),
                    fix_hint: Some(format!(
                        "Inspect '{}' for tampering, then remove it or run `chmod {expected:04o} '{}'` manually (not auto-fixed by `owo doctor --fix`)",
                        target.display(),
                        target.display()
                    )),
                });
            } else if mode == expected {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "ok".to_owned(),
                    target: Some(target.display().to_string()),
                    message: format!("permissions are {expected:04o}"),
                    fix_hint: None,
                });
            } else if fix {
                let res = if meta.is_dir() {
                    ensure_dir_0700(target)
                } else {
                    harden_regular_file_0600(target)
                };
                match res {
                    Ok(()) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "fixed".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("tightened permissions from {mode:04o} to {expected:04o}"),
                        fix_hint: None,
                    }),
                    Err(err) => checks.push(DoctorCheckResult {
                        id: id.to_owned(),
                        status: "failed".to_owned(),
                        target: Some(target.display().to_string()),
                        message: format!("failed to tighten permissions: {err}"),
                        fix_hint: Some(format!(
                            "Inspect '{}' for tampering, then run `chmod {expected:04o} '{}'` manually",
                            target.display(),
                            target.display()
                        )),
                    }),
                }
            } else {
                checks.push(DoctorCheckResult {
                    id: id.to_owned(),
                    status: "failed".to_owned(),
                    target: Some(target.display().to_string()),
                    message: format!("permissions are {mode:04o}, expected {expected:04o}"),
                    fix_hint: fix_hint
                        .map(ToOwned::to_owned)
                        .or_else(|| Some("Run `owo doctor --fix`".to_owned())),
                });
            }
        }
    }
}

fn check_or_fix_sqlite_db(
    id: &str,
    owo_home: &Path,
    db_path: &Path,
    fix: bool,
    checks: &mut Vec<DoctorCheckResult>,
) {
    check_or_fix_target_mode(&format!("{id}.mode"), owo_home, db_path, fix, None, checks);
    if check_no_symlink_components_under(owo_home, db_path).is_err() {
        return;
    }
    match read_sqlite_header_user_version(db_path) {
        Ok(ver) => checks.push(DoctorCheckResult {
            id: format!("{id}.header"),
            status: "ok".to_owned(),
            target: Some(db_path.display().to_string()),
            message: format!("valid SQLite 3 header (user_version={ver})"),
            fix_hint: None,
        }),
        Err(err) => checks.push(DoctorCheckResult {
            id: format!("{id}.header"),
            status: "failed".to_owned(),
            target: Some(db_path.display().to_string()),
            message: format!("invalid SQLite header: {err}"),
            fix_hint: Some(
                "Restore from backup (`owo restore`) or run offline `owo rollback`".to_owned(),
            ),
        }),
    }
}

fn read_backup_manifest(manifest_path: &Path) -> Result<Vec<BackupDbRecord>, RpcError> {
    let obj = read_json_object_bounded(manifest_path, MAX_MANIFEST_BYTES, "backup manifest")?;
    if obj.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err(RpcError::Protocol(
            "unsupported backup-manifest.json schema_version (expected 1)".to_owned(),
        ));
    }
    let Some(items) = obj.get("databases").and_then(Value::as_array) else {
        return Err(RpcError::Protocol(
            "backup-manifest.json missing 'databases' array".to_owned(),
        ));
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(rec) = item.as_object() else {
            return Err(RpcError::Protocol(
                "backup-manifest.json database entry must be an object".to_owned(),
            ));
        };
        let service_id = req_str(rec, "service_id")?;
        if service_id != "global" && !is_valid_service_id(service_id) {
            return Err(RpcError::InvalidArgument(format!(
                "invalid service_id '{service_id}' in backup manifest"
            )));
        }
        let name = validate_safe_filename(req_str(rec, "name")?, "backup name")?.to_owned();
        let rel_path = req_str(rec, "rel_path")?.to_owned();
        let _ = validate_safe_rel_path(&rel_path, "backup rel_path")?;
        let archive_rel_path = req_str(rec, "archive_rel_path")?.to_owned();
        let _ = validate_safe_rel_path_max(
            &archive_rel_path,
            MAX_ARCHIVE_REL_PATH_BYTES,
            "backup archive_rel_path",
        )?;
        let user_version_u64 =
            rec.get("user_version")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    RpcError::Protocol("backup entry missing integer 'user_version'".to_owned())
                })?;
        let user_version = u32::try_from(user_version_u64).map_err(|_| {
            RpcError::Protocol(format!(
                "backup user_version {user_version_u64} exceeds u32"
            ))
        })?;
        let size_bytes = rec.get("size_bytes").and_then(Value::as_u64).unwrap_or(0);
        out.push(BackupDbRecord {
            service_id: service_id.to_owned(),
            name,
            rel_path,
            archive_rel_path,
            user_version,
            size_bytes,
        });
    }
    Ok(out)
}

fn req_str<'a>(obj: &'a Map<String, Value>, field: &str) -> Result<&'a str, RpcError> {
    obj.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::Protocol(format!("backup entry missing string '{field}'")))
}

fn backup_records_to_json(records: &[BackupDbRecord]) -> Vec<Value> {
    records
        .iter()
        .map(|rec| {
            json!({
                "service_id": rec.service_id,
                "name": rec.name,
                "rel_path": rec.rel_path,
                "archive_rel_path": rec.archive_rel_path,
                "user_version": rec.user_version,
                "size_bytes": rec.size_bytes,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct ScopedTempDir(PathBuf);

    impl ScopedTempDir {
        fn new(tag: &str) -> Result<Self, io::Error> {
            let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "owo-cli-doctor-test-{tag}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for ScopedTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn bundle_doctor_probe_resolves_contents_macos_against_app_bundle_root(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = ScopedTempDir::new("bundle-probe")?;
        let owo_home = tmp.0.join("owo-home");
        fs::create_dir_all(&owo_home)?;
        let app = tmp.0.join("OwO Mux.app");
        let macos = app.join("Contents").join("MacOS");
        let resources = app.join("Contents").join("Resources");
        fs::create_dir_all(&macos)?;
        fs::create_dir_all(&resources)?;
        let bin = macos.join("owo-mux");
        fs::write(&bin, b"#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;

        let manifest_path = resources.join("owo-component.json");
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&json!({
                "schema_version": 2,
                "service_id": "mux",
                "version": "2.0.0",
                "executable_rel": "Contents/MacOS/owo-mux",
                "bundle_name": "OwO Mux.app",
                "launch": {
                    "bin_rel": "Contents/MacOS/owo-mux",
                    "bundle_name": "OwO Mux.app",
                    "label": "dev.owo.mux",
                    "on_demand": true
                },
                "doctor": {
                    "supports_fix": false,
                    "checks": [{
                        "id": "mux-bin",
                        "kind": "path_exists",
                        "target_rel": "Contents/MacOS/owo-mux",
                        "fix_hint": "Reinstall OwO Mux.app"
                    }]
                }
            }))?,
        )?;
        fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o644))?;

        let uid = owo_ctl::transport::current_euid();
        let manifest = load_component_manifest(&manifest_path, &app, Some(app.clone()), uid)?;
        let mut checked_dbs = BTreeSet::new();
        let mut checks = Vec::new();
        let sock_path = owo_home.join("global/run/owod.sock");
        let mut local_inspector = LocalOnlyHostInspector {
            owo_home: owo_home.clone(),
            socket_path: sock_path.clone(),
        };
        let check_env = ComponentCheckEnv {
            owo_home: &owo_home,
            app_bundle_dirs: &[],
            socket_path: &sock_path,
            check_prefix: "component.mux",
            fix: false,
        };
        run_component_checks(
            &check_env,
            &manifest,
            &mut local_inspector,
            &mut checked_dbs,
            &mut checks,
        );
        let probe = checks
            .iter()
            .find(|c| c.id == "component.mux.probe.mux-bin")
            .ok_or("missing mux-bin probe")?;
        assert_eq!(probe.status, "ok", "unexpected probe result: {probe:?}");
        assert_eq!(
            probe.target.as_deref(),
            Some(bin.to_string_lossy().as_ref())
        );

        Ok(())
    }

    #[test]
    fn supervision_checks_reports_degraded_missing_pending_and_healthy() -> Result<(), &'static str> {
        let health = json!({
            "supervised": [
                { "service_id": "ptyd", "status": "online", "recent_launches": 0 },
                { "service_id": "buddy", "status": "stopped", "recent_launches": 0 },
                { "service_id": "booting", "status": "pending", "recent_launches": 1 },
                { "service_id": "flaky", "status": "degraded", "recent_launches": 5 },
                { "service_id": "gone", "status": "missing", "recent_launches": 0 }
            ]
        });
        let health_map = health.as_object().ok_or("expected JSON object")?;
        let mut started = Vec::new();
        let checks = supervision_checks(health_map, false, |id| {
            started.push(id.to_owned());
            Ok(())
        });

        assert!(started.is_empty(), "non-fix mode must never start services");
        let statuses: Vec<(&str, &str)> = checks
            .iter()
            .map(|c| (c.id.as_str(), c.status.as_str()))
            .collect();
        assert_eq!(
            statuses,
            vec![
                ("supervision.ptyd", "ok"),
                ("supervision.buddy", "ok"),
                ("supervision.booting", "warn"),
                ("supervision.flaky", "failed"),
                ("supervision.gone", "failed"),
            ]
        );
        Ok(())
    }

    #[test]
    fn supervision_checks_fix_restarts_degraded_and_missing_only() -> Result<(), &'static str> {
        let health = json!({
            "supervised": [
                { "service_id": "ptyd", "status": "online", "recent_launches": 0 },
                { "service_id": "buddy", "status": "stopped", "recent_launches": 0 },
                { "service_id": "booting", "status": "pending", "recent_launches": 2 },
                { "service_id": "flaky", "status": "degraded", "recent_launches": 5 },
                { "service_id": "gone", "status": "missing", "recent_launches": 0 }
            ]
        });
        let health_map = health.as_object().ok_or("expected JSON object")?;
        let mut started = Vec::new();
        let checks = supervision_checks(health_map, true, |id| {
            started.push(id.to_owned());
            if id == "gone" {
                Err("start failed".to_owned())
            } else {
                Ok(())
            }
        });

        assert_eq!(started, vec!["flaky".to_owned(), "gone".to_owned()]);
        let statuses: Vec<(&str, &str)> = checks
            .iter()
            .map(|c| (c.id.as_str(), c.status.as_str()))
            .collect();
        assert_eq!(
            statuses,
            vec![
                ("supervision.ptyd", "ok"),
                ("supervision.buddy", "ok"),
                ("supervision.booting", "warn"),
                ("supervision.flaky", "fixed"),
                ("supervision.gone", "failed"),
            ]
        );
        Ok(())
    }

    #[test]
    fn supervision_checks_handles_missing_field_for_older_owod() {
        let health = Map::new();
        let checks = supervision_checks(&health, true, |_| Ok(()));
        assert!(checks.is_empty());
    }

    #[test]
    fn bundle_path_exists_probe_routes_data_dir_targets_under_base_dir(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = ScopedTempDir::new("bundle-data-probe")?;
        let owo_home = tmp.0.join("owo-home");
        let base_dir = owo_home.join("products/mux");
        fs::create_dir_all(&base_dir)?;
        let state_file = base_dir.join("state.json");
        fs::write(&state_file, b"{}")?;

        let app = tmp.0.join("OwO Mux.app");
        fs::create_dir_all(app.join("Contents/MacOS"))?;
        let manifest = ComponentManifest {
            service_id: "mux".to_owned(),
            version: "2.0.0".to_owned(),
            manifest_path: app.join("Contents/Resources/owo-component.json"),
            owning_root: app.clone(),
            app_bundle_path: Some(app),
            executable_rel: Some("Contents/MacOS/owo-mux".to_owned()),
            launch_label: None,
            launch_bin_rel: None,
            launch_executable_rel: None,
            launch_args: Vec::new(),
            launch_env: BTreeMap::new(),
            launch_keep_alive: KeepAlivePolicy::default(),
            launch_run_at_load: false,
            launch_on_demand: false,
            launch_process_type: ProcessType::default(),
            launch_associated_bundle_identifiers: Vec::new(),
            bundle_name: Some("OwO Mux.app".to_owned()),
            sqlite_dbs: Vec::new(),
            doctor_bin_rel: None,
            doctor_args: Vec::new(),
            doctor_supports_fix: false,
            doctor_checks: Vec::new(),
            data_dir_rel: None,
            doctor_core_alignment: false,
        };
        let probe = ComponentDoctorCheckSpec {
            id: "mux-state".to_owned(),
            kind: "path_exists".to_owned(),
            target_rel: Some("state.json".to_owned()),
            fix_hint: None,
        };
        let result = check_path_exists_probe(
            "component.mux.probe.mux-state".to_owned(),
            &owo_home,
            &[],
            &base_dir,
            &manifest,
            &probe,
        );
        assert_eq!(result.status, "ok", "unexpected probe failure: {result:?}");
        assert_eq!(
            result.target.as_deref(),
            Some(state_file.to_string_lossy().as_ref())
        );
        Ok(())
    }

    #[test]
    fn run_command_probe_bounded_refuses_fifo_without_blocking(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = ScopedTempDir::new("cmd-fifo")?;
        let fifo = tmp.0.join("probe.fifo");
        let status = Command::new("/usr/bin/mkfifo")
            .args(["-m", "0700"])
            .arg(&fifo)
            .status()?;
        assert!(status.success(), "mkfifo failed");

        let started = Instant::now();
        let err = run_command_probe_bounded(
            &fifo,
            &[],
            &tmp.0,
            &tmp.0.join("owod.sock"),
            Duration::from_secs(5),
            1024,
        )
        .err()
        .ok_or("expected FIFO rejection")?;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "FIFO open blocked: {:?}",
            started.elapsed()
        );
        assert!(matches!(err, RpcError::InvalidArgument(_)), "got: {err:?}");
        Ok(())
    }

    #[test]
    fn doctor_failed_error_formats_as_health_check_failure_not_protocol_violation() {
        let err = RpcError::DoctorFailed {
            cause: "`owo doctor` found 3 failing check(s).".to_owned(),
            fix: "Inspect the failing checks above and rerun with `owo doctor --fix`.".to_owned(),
        };
        let rendered = err.format_three_part();
        assert!(rendered.contains("Error: Health check failed."));
        assert!(rendered.contains("`owo doctor` found 3 failing check(s)."));
        assert!(!rendered.contains("Control-plane protocol violation"));
    }

    #[test]
    fn path_exists_probe_resolves_canonical_releases_current_symlink(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = ScopedTempDir::new("path-exists-releases-current")?;
        let owo_home = root.0.join("owo");
        let release_dir = owo_home.join("global").join("releases").join("v2.0.0");
        let bin_dir = release_dir.join("bin");
        fs::create_dir_all(&bin_dir)?;
        fs::write(bin_dir.join("owo-hw-broker"), b"bin")?;

        let current_link = owo_home.join("global").join("releases").join("current");
        symlink(&release_dir, &current_link)?;

        let manifest = ComponentManifest {
            service_id: "hw".to_owned(),
            version: "2.0.0".to_owned(),
            manifest_path: current_link.join("share/owo/components/hw.json"),
            owning_root: current_link.clone(),
            app_bundle_path: None,
            executable_rel: Some("bin/owo-hw-broker".to_owned()),
            launch_label: None,
            launch_bin_rel: None,
            launch_executable_rel: None,
            launch_args: Vec::new(),
            launch_env: BTreeMap::new(),
            launch_keep_alive: KeepAlivePolicy::default(),
            launch_run_at_load: false,
            launch_on_demand: false,
            launch_process_type: ProcessType::default(),
            launch_associated_bundle_identifiers: Vec::new(),
            bundle_name: None,
            sqlite_dbs: Vec::new(),
            doctor_bin_rel: None,
            doctor_args: Vec::new(),
            doctor_supports_fix: false,
            doctor_checks: Vec::new(),
            data_dir_rel: None,
            doctor_core_alignment: false,
        };
        let probe = ComponentDoctorCheckSpec {
            id: "hw-broker-bin".to_owned(),
            kind: "path_exists".to_owned(),
            target_rel: Some("bin/owo-hw-broker".to_owned()),
            fix_hint: None,
        };

        let result = check_path_exists_probe(
            "component.hw.probe.hw-broker-bin".to_owned(),
            &owo_home,
            &[],
            &owo_home.join("hw"),
            &manifest,
            &probe,
        );
        assert_eq!(result.status, "ok", "unexpected probe failure: {result:?}");
        Ok(())
    }

    #[test]
    fn resolve_component_data_dir_reads_manifest_data_dir_rel(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = ScopedTempDir::new("demo-tool-data-dir")?;
        let owo_home = tmp.0.join("owo-home");
        let components = owo_home.join("global").join("components");
        fs::create_dir_all(&components)?;
        fs::set_permissions(&owo_home, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(owo_home.join("global"), fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&components, fs::Permissions::from_mode(0o700))?;
        let manifest_path = components.join("demo-tool.json");
        fs::write(
            &manifest_path,
            r#"{
              "schema_version": 2,
              "service_id": "demo-tool",
              "version": "2.0.0",
              "launch": { "bin_rel": "libexec/demo-tool" },
              "storage": { "data_dir_rel": "products/demo-tool" }
            }"#,
        )?;
        fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600))?;
        let resolved = resolve_component_data_dir(&owo_home, "demo-tool")?;
        assert_eq!(resolved, owo_home.join("products").join("demo-tool"));
        Ok(())
    }
}
