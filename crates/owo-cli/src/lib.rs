//! Thin `owo` CLI library over `owod.sock` (zero `rusqlite` dependency).
//!
//! Modules:
//! - [`rpc_client`]: thin `AF_UNIX` `owo-ctl` v2 wrapper (`service.discover`, `service.call`,
//!   dynamic dispatch, and plugin opt-in config helpers).
//! - [`capture`]: capability-driven `owo capture <svc|all>` discovery & invocation.
//! - [`mcp`]: sanitized stdio MCP server (`owo mcp`) with third-party plugin gating.
//! - [`daemon_cmd`]: macOS LaunchAgent lifecycle (`owo daemon <install|start|stop|restart|status>`).
//! - [`lifecycle`]: atomic `owo update --from-dir` (`<= 5s` health check + auto-rollback) and
//!   offline `owo rollback` via direct SQLite header `[60..64]` inspection.
//! - [`doctor_backup`]: `owo doctor [--fix]` and manifest-driven `owo backup` / `owo restore`.

pub mod capture;
pub mod daemon_cmd;
pub mod doctor_backup;
pub mod lifecycle;
pub mod mcp;
pub mod rpc_client;

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use owo_ctl::is_valid_service_id;
use serde_json::{Value, json};

use crate::capture::{execute_capture, parse_capture_options};
use crate::mcp::{McpServer, is_third_party_plugin};
use crate::rpc_client::{RpcClient, RpcError, parse_cli_arguments, validate_plugin_id};

/// Local bootstrap commands allowed before dialing `owod.sock` (safe even when `owod` is offline).
pub const LOCAL_BOOTSTRAP_COMMANDS: &[&str] = &[
    "daemon", "doctor", "update", "rollback", "backup", "restore", "mcp",
];

/// Platform `O_NOFOLLOW` flag for symlink-safe file opens without a direct `libc` dependency.
#[cfg(target_os = "macos")]
pub(crate) const O_NOFOLLOW: i32 = 0x0100;
#[cfg(target_os = "linux")]
pub(crate) const O_NOFOLLOW: i32 = 0x20000;

/// Platform `ELOOP` errno indicating `O_NOFOLLOW` encountered a symbolic link.
#[cfg(target_os = "macos")]
pub(crate) const ELOOP_ERRNO: i32 = 62;
#[cfg(target_os = "linux")]
pub(crate) const ELOOP_ERRNO: i32 = 40;

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Top-level CLI route parsed from command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Version,
    Help,
    Unknown(String),
    LocalBootstrap {
        command: String,
        args: Vec<String>,
    },
    Capture {
        target: String,
        args: Vec<String>,
    },
    Plugin {
        action: String,
        plugin_id: Option<String>,
        args: Vec<String>,
    },
    ServiceCall {
        service: String,
        action: String,
        args: Vec<String>,
    },
}

/// Pure route parser for `owo` CLI arguments.
#[must_use]
pub fn parse_route(args: &[&str]) -> Route {
    match args {
        [] | ["--help" | "-h" | "help", ..] => Route::Help,
        ["--version" | "-V" | "version"] => Route::Version,
        ["capture"] => Route::Capture {
            target: String::new(),
            args: Vec::new(),
        },
        ["capture", target, rest @ ..] => Route::Capture {
            target: (*target).to_owned(),
            args: rest.iter().map(|s| (*s).to_owned()).collect(),
        },
        ["plugin"] => Route::Plugin {
            action: "list".to_owned(),
            plugin_id: None,
            args: Vec::new(),
        },
        ["plugin", action] => Route::Plugin {
            action: (*action).to_owned(),
            plugin_id: None,
            args: Vec::new(),
        },
        ["plugin", action, id, rest @ ..] => Route::Plugin {
            action: (*action).to_owned(),
            plugin_id: Some((*id).to_owned()),
            args: rest.iter().map(|s| (*s).to_owned()).collect(),
        },
        [cmd, rest @ ..] if LOCAL_BOOTSTRAP_COMMANDS.contains(cmd) => Route::LocalBootstrap {
            command: (*cmd).to_owned(),
            args: rest.iter().map(|s| (*s).to_owned()).collect(),
        },
        [service, action, rest @ ..] => Route::ServiceCall {
            service: (*service).to_owned(),
            action: (*action).to_owned(),
            args: rest.iter().map(|s| (*s).to_owned()).collect(),
        },
        [single] => Route::Unknown((*single).to_owned()),
    }
}

/// Resolves the canonical OwO data root (`$OWO_HOME` or `$HOME/.owo`), rejecting traversal.
pub fn resolve_owo_home() -> Result<PathBuf, RpcError> {
    let owo_home = std::env::var_os("OWO_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    resolve_owo_home_with(owo_home.as_deref(), home.as_deref())
}

/// Pure, testable `$OWO_HOME` resolver.
pub fn resolve_owo_home_with(
    owo_home_env: Option<&Path>,
    home_env: Option<&Path>,
) -> Result<PathBuf, RpcError> {
    let candidate = match owo_home_env.filter(|p| !p.as_os_str().is_empty()) {
        Some(path) => path.to_path_buf(),
        None => match home_env.filter(|p| !p.as_os_str().is_empty()) {
            Some(home) => home.join(".owo"),
            None => {
                return Err(RpcError::InvalidArgument(
                    "neither OWO_HOME nor non-empty HOME is set in environment".to_owned(),
                ));
            }
        },
    };
    reject_traversal(&candidate, "OWO_HOME")?;
    Ok(candidate)
}

/// Executes a parsed CLI command using explicit stdio streams (for binary entrypoint and tests).
pub fn run_cli_with_io<R: BufRead, W: Write>(
    args: &[String],
    stdin: R,
    mut stdout: W,
) -> Result<(), RpcError> {
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    match parse_route(&borrowed) {
        Route::Version => {
            write_line(
                &mut stdout,
                &format!(
                    "owo {} (protocol {})",
                    env!("CARGO_PKG_VERSION"),
                    owo_ctl::PROTOCOL_VERSION
                ),
            )?;
            Ok(())
        }
        Route::Help => {
            write_line(&mut stdout, USAGE_TEXT)?;
            Ok(())
        }
        Route::Unknown(cmd) => Err(RpcError::InvalidArgument(format!(
            "unknown or incomplete command '{cmd}' (expected 'owo <service> <action>' or 'owo --help')"
        ))),
        Route::Capture { target, args } => run_capture_cmd(&target, &args, &mut stdout),
        Route::Plugin {
            action,
            plugin_id,
            args,
        } => run_plugin_cmd(&action, plugin_id.as_deref(), &args, &mut stdout),
        Route::LocalBootstrap { command, args } => {
            run_local_bootstrap(&command, &args, stdin, &mut stdout)
        }
        Route::ServiceCall {
            service,
            action,
            args,
        } => run_dynamic_service_call(&service, &action, &args, &mut stdout),
    }
}

const USAGE_TEXT: &str = "\
owo — thin RPC CLI over owod.sock

Usage:
  owo --version                         Show CLI and owo-ctl protocol version
  owo <service> <action> [args...]      Discover and invoke a service action via owod.sock
  owo capture <service|surface|all>     Capture one or all advertised *.capture surfaces
  owo plugin enable <id>                Opt in a third-party plugin for owo mcp
  owo plugin disable <id>               Disable a third-party plugin for owo mcp
  owo plugin list                       List discovered third-party plugins and opt-in state
  owo mcp [--list-tools]                Run sanitized stdio MCP server (or print tool catalog)
  owo daemon <install|start|stop|restart|status>
                                        Manage macOS LaunchAgent lifecycle
  owo update --from-dir <path>          Atomically swap releases/current with <=5s health rollback
  owo rollback [--to-release <id>] [--dry-run]
                                        Offline release + SQLite header [60..64] rollback
  owo doctor [--fix]                    Validate and repair ~/.owo/ layout, perms, sockets & manifests
  owo backup [--out <dir>]              Back up component SQLite DBs declared in storage.sqlite_dbs[]
  owo restore --from <dir>              Restore component SQLite DBs safely with 0600 perms";

fn run_capture_cmd<W: Write>(
    target: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    if target.is_empty() {
        return Err(RpcError::InvalidArgument(
            "usage: owo capture <service|surface|all> [--out <path>] [--width N] [--height N] [--scale F] [--layout-rects]"
                .to_owned(),
        ));
    }
    let req = parse_capture_options(args)?;
    let mut rpc = RpcClient::connect_default()?;
    let report = execute_capture(&mut rpc, target, &req)?;
    write_pretty_json(stdout, &report.to_json_value())?;
    if !report.all_succeeded() {
        return Err(RpcError::Protocol(
            "one or more surface captures failed".to_owned(),
        ));
    }
    Ok(())
}

fn run_plugin_cmd<W: Write>(
    action: &str,
    plugin_id: Option<&str>,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    if !args.is_empty() {
        return Err(RpcError::InvalidArgument(format!(
            "unexpected extra arguments for 'owo plugin {action}'"
        )));
    }
    match action {
        "enable" | "disable" => {
            let Some(id) = plugin_id else {
                return Err(RpcError::InvalidArgument(format!(
                    "usage: owo plugin {action} <plugin_id>"
                )));
            };
            validate_plugin_id(id)?;
            let enabled = action == "enable";
            let mut rpc = RpcClient::connect_default()?;
            let _ = rpc.set_plugin_enabled(id, enabled)?;
            write_pretty_json(
                stdout,
                &json!({
                    "plugin_id": id,
                    "enabled": enabled,
                }),
            )?;
            Ok(())
        }
        "list" => {
            if plugin_id.is_some() {
                return Err(RpcError::InvalidArgument(
                    "usage: owo plugin list".to_owned(),
                ));
            }
            let mut rpc = RpcClient::connect_default()?;
            let discovered = rpc.service_discover(None, true)?;
            let enabled = rpc.get_enabled_plugins()?;
            let plugins: Vec<Value> = discovered
                .products
                .iter()
                .filter(|p| is_third_party_plugin(p))
                .map(|p| {
                    json!({
                        "plugin_id": p.service_id,
                        "online": p.online,
                        "enabled": enabled.contains(&p.service_id),
                    })
                })
                .collect();
            write_pretty_json(stdout, &json!({ "plugins": plugins }))?;
            Ok(())
        }
        other => Err(RpcError::InvalidArgument(format!(
            "unknown plugin subcommand '{other}' (expected enable, disable, or list)"
        ))),
    }
}

fn run_local_bootstrap<R: BufRead, W: Write>(
    command: &str,
    args: &[String],
    stdin: R,
    stdout: &mut W,
) -> Result<(), RpcError> {
    match command {
        "mcp" => {
            let list_only = match args {
                [] => false,
                [flag] if flag == "--list-tools" => true,
                _ => {
                    return Err(RpcError::InvalidArgument(
                        "usage: owo mcp [--list-tools]".to_owned(),
                    ));
                }
            };
            let rpc = RpcClient::connect_default()?;
            let mut server = McpServer::new(rpc);
            if list_only {
                let catalog = server.list_tools()?;
                write_pretty_json(stdout, &catalog.to_list_json())?;
                return Ok(());
            }
            server.serve_stdio(stdin, stdout)
        }
        "daemon" => daemon_cmd::run_daemon_cli(args, stdout),
        "update" => lifecycle::run_update_cli(args, stdout),
        "rollback" => lifecycle::run_rollback_cli(args, stdout),
        "doctor" => doctor_backup::run_doctor_cli(args, stdout),
        "backup" => doctor_backup::run_backup_cli(args, stdout),
        "restore" => doctor_backup::run_restore_cli(args, stdout),
        other => Err(RpcError::InvalidArgument(format!(
            "unsupported local bootstrap command '{other}'"
        ))),
    }
}

fn run_dynamic_service_call<W: Write>(
    service: &str,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    if !is_valid_service_id(service) {
        return Err(RpcError::InvalidArgument(format!(
            "invalid service_id '{service}'"
        )));
    }
    let arguments = parse_cli_arguments(args)?;
    let mut rpc = RpcClient::connect_default()?;
    let result = rpc.dispatch_dynamic(service, action, arguments, None)?;
    write_pretty_json(stdout, &Value::Object(result))?;
    Ok(())
}

pub(crate) fn write_pretty_json<W: Write>(writer: &mut W, value: &Value) -> Result<(), RpcError> {
    let encoded = serde_json::to_string_pretty(value)
        .map_err(|err| RpcError::Protocol(format!("serialize CLI JSON output: {err}")))?;
    write_line(writer, &encoded)
}

pub(crate) fn write_line<W: Write>(writer: &mut W, text: &str) -> Result<(), RpcError> {
    writer
        .write_all(text.as_bytes())
        .and_then(|()| writer.write_all(b"\n"))
        .and_then(|()| writer.flush())
        .map_err(|source| io_err("write CLI output", source))
}

pub(crate) fn io_err(context: impl Into<String>, source: io::Error) -> RpcError {
    RpcError::Ctl(owo_ctl::CtlError::Io {
        context: context.into(),
        source,
    })
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(crate) fn reject_traversal(path: &Path, label: &str) -> Result<(), RpcError> {
    let raw = path.as_os_str().as_bytes();
    if raw.is_empty() {
        return Err(RpcError::InvalidArgument(format!("{label} must not be empty")));
    }
    if raw.iter().any(|&b| b == 0 || b < 0x20) {
        return Err(RpcError::InvalidArgument(format!(
            "{label} contains NUL or control bytes"
        )));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(RpcError::InvalidArgument(format!(
                "{label} '{}' contains disallowed '..' traversal",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Validates a manifest relative path matching `owo-component.schema.json#/$defs/safeRelPath`.
pub(crate) fn validate_safe_rel_path(raw: &str, label: &str) -> Result<PathBuf, RpcError> {
    if raw.is_empty() || raw.len() > 256 {
        return Err(RpcError::InvalidArgument(format!(
            "{label} '{raw}' must be 1..=256 bytes"
        )));
    }
    if raw.starts_with('/') || raw.ends_with('/') || raw.contains("//") || raw.contains('\\') {
        return Err(RpcError::InvalidArgument(format!(
            "{label} '{raw}' must be a normalized relative path"
        )));
    }
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(RpcError::InvalidArgument(format!(
                "{label} '{raw}' contains disallowed path segment '{seg}'"
            )));
        }
        if !seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(RpcError::InvalidArgument(format!(
                "{label} '{raw}' contains disallowed characters"
            )));
        }
    }
    Ok(PathBuf::from(raw))
}

/// Validates a single filename (no directory separators, `.` or `..`, or control bytes).
pub(crate) fn validate_safe_filename<'a>(raw: &'a str, label: &str) -> Result<&'a str, RpcError> {
    if raw.is_empty() || raw.len() > 128 || raw == "." || raw == ".." {
        return Err(RpcError::InvalidArgument(format!(
            "{label} '{raw}' is not a valid filename"
        )));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(RpcError::InvalidArgument(format!(
            "{label} '{raw}' contains disallowed filename characters"
        )));
    }
    Ok(raw)
}

/// Checks `symlink_metadata` on `path`, returning `Ok(None)` if absent and failing closed on symlinks.
pub(crate) fn check_not_symlink(path: &Path) -> Result<Option<fs::Metadata>, RpcError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(RpcError::Ctl(owo_ctl::CtlError::SymlinkRefused(
                    path.to_path_buf(),
                )));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_err(format!("stat '{}'", path.display()), err)),
    }
}

/// Ensures no existing intermediate component from `root` down to `target` is a symlink.
pub(crate) fn check_no_symlink_components_under(root: &Path, target: &Path) -> Result<(), RpcError> {
    let rel = target.strip_prefix(root).map_err(|_| {
        RpcError::InvalidArgument(format!(
            "path '{}' escapes root '{}'",
            target.display(),
            root.display()
        ))
    })?;
    let _ = check_not_symlink(root)?;
    let mut cursor = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                cursor.push(part);
                let _ = check_not_symlink(&cursor)?;
            }
            Component::CurDir => {}
            _ => {
                return Err(RpcError::InvalidArgument(format!(
                    "disallowed path component in '{}'",
                    target.display()
                )));
            }
        }
    }
    Ok(())
}

/// Opens an existing regular file with `O_NOFOLLOW`, rejecting symlinks and non-regular files.
pub(crate) fn open_regular_nofollow(path: &Path) -> Result<File, RpcError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(ELOOP_ERRNO) {
                RpcError::Ctl(owo_ctl::CtlError::SymlinkRefused(path.to_path_buf()))
            } else {
                io_err(format!("open '{}'", path.display()), err)
            }
        })?;
    let meta = file
        .metadata()
        .map_err(|err| io_err(format!("fstat '{}'", path.display()), err))?;
    if !meta.file_type().is_file() {
        return Err(RpcError::InvalidArgument(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

/// Creates `dir` (recursively) at `0700` if missing, refusing symlinks and tightening drifted perms.
pub(crate) fn ensure_dir_0700(dir: &Path) -> Result<(), RpcError> {
    reject_traversal(dir, "directory path")?;
    if check_not_symlink(dir)?.is_none() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|err| io_err(format!("mkdir 0700 '{}'", dir.display()), err))?;
    }
    let Some(meta) = check_not_symlink(dir)? else {
        return Err(RpcError::Protocol(format!(
            "directory '{}' vanished after creation",
            dir.display()
        )));
    };
    if !meta.is_dir() {
        return Err(RpcError::InvalidArgument(format!(
            "'{}' exists and is not a directory",
            dir.display()
        )));
    }
    if (meta.permissions().mode() & 0o777) != 0o700 {
        let dir_fd = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW)
            .open(dir)
            .map_err(|err| {
                if err.raw_os_error() == Some(ELOOP_ERRNO) {
                    RpcError::Ctl(owo_ctl::CtlError::SymlinkRefused(dir.to_path_buf()))
                } else {
                    io_err(format!("open dir '{}'", dir.display()), err)
                }
            })?;
        dir_fd
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|err| io_err(format!("chmod 0700 '{}'", dir.display()), err))?;
    }
    Ok(())
}

/// Hardens an existing regular file to `0600` via `O_NOFOLLOW` FD (immune to symlink races).
pub(crate) fn harden_regular_file_0600(path: &Path) -> Result<(), RpcError> {
    let file = open_regular_nofollow(path)?;
    let meta = file
        .metadata()
        .map_err(|err| io_err(format!("fstat '{}'", path.display()), err))?;
    if (meta.permissions().mode() & 0o777) != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| io_err(format!("chmod 0600 '{}'", path.display()), err))?;
    }
    Ok(())
}

pub(crate) fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn unique_tmp_path(base: &Path, tag: &str) -> PathBuf {
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    append_suffix(base, &format!(".{tag}.{}.{seq}.tmp", std::process::id()))
}

pub(crate) struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    pub(crate) fn path(&self) -> &Path {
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

/// Atomically writes `bytes` to `dest` with `0600` permissions via `O_NOFOLLOW` temp file + `rename`.
pub(crate) fn write_atomic_0600(dest: &Path, bytes: &[u8], tag: &str) -> Result<(), RpcError> {
    reject_traversal(dest, "destination file")?;
    let _ = check_not_symlink(dest)?;
    let parent = dest.parent().ok_or_else(|| {
        RpcError::InvalidArgument(format!("'{}' has no parent directory", dest.display()))
    })?;
    ensure_dir_0700(parent)?;

    let mut tmp = TempFileGuard::new(unique_tmp_path(dest, tag));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(tmp.path())
            .map_err(|err| io_err(format!("create '{}'", tmp.path().display()), err))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| io_err(format!("chmod 0600 '{}'", tmp.path().display()), err))?;
        file.write_all(bytes)
            .map_err(|err| io_err(format!("write '{}'", tmp.path().display()), err))?;
        file.sync_all()
            .map_err(|err| io_err(format!("fsync '{}'", tmp.path().display()), err))?;
    }
    fs::rename(tmp.path(), dest).map_err(|err| {
        io_err(
            format!("rename '{}' -> '{}'", tmp.path().display(), dest.display()),
            err,
        )
    })?;
    tmp.disarm();
    Ok(())
}

/// Atomically copies regular file `src` to `dest` with `0600` permissions (`O_NOFOLLOW` on both).
pub(crate) fn copy_atomic_0600(src: &Path, dest: &Path, tag: &str) -> Result<u64, RpcError> {
    reject_traversal(src, "source file")?;
    reject_traversal(dest, "destination file")?;
    let mut reader = open_regular_nofollow(src)?;
    let _ = check_not_symlink(dest)?;
    let parent = dest.parent().ok_or_else(|| {
        RpcError::InvalidArgument(format!("'{}' has no parent directory", dest.display()))
    })?;
    ensure_dir_0700(parent)?;

    let mut tmp = TempFileGuard::new(unique_tmp_path(dest, tag));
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
        let n = io::copy(&mut reader, &mut writer)
            .map_err(|err| io_err(format!("copy '{}' -> '{}'", src.display(), dest.display()), err))?;
        writer
            .sync_all()
            .map_err(|err| io_err(format!("fsync '{}'", tmp.path().display()), err))?;
        n
    };
    fs::rename(tmp.path(), dest).map_err(|err| {
        io_err(
            format!("rename '{}' -> '{}'", tmp.path().display(), dest.display()),
            err,
        )
    })?;
    tmp.disarm();
    Ok(copied)
}

/// Removes stale SQLite `-wal` and `-shm` sidecar files for `db_path`, refusing symlinks.
pub(crate) fn remove_sqlite_sidecars(db_path: &Path) -> Result<(), RpcError> {
    for suffix in ["-wal", "-shm"] {
        let sidecar = append_suffix(db_path, suffix);
        if check_not_symlink(&sidecar)?.is_some() {
            fs::remove_file(&sidecar)
                .map_err(|err| io_err(format!("remove stale '{}'", sidecar.display()), err))?;
        }
    }
    Ok(())
}

/// Validates a `service_id` strictly matching `CHARTER.md` §10.1 (`^[a-z0-9][a-z0-9-]{0,31}$`, no `_`).
pub(crate) fn is_strict_v2_service_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 32 {
        return false;
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
