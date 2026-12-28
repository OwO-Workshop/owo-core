//! Thin `owo` CLI library over `owod.sock` (zero `rusqlite` dependency).
//!
//! Modules:
//! - [`rpc_client`]: single-connection `AF_UNIX` `owo-ctl` v2 transport ([`rpc_client::RpcClient`])
//!   and unified [`rpc_client::ControlSession`] retry/reconnect/security-halt state machine.
//! - [`control`]: shared CLI and MCP kernel operations (`discover`, `state`, `config`, `service`,
//!   `log`) and unified dynamic `service.call` cold-start dispatch.
//! - [`capture`]: capability-driven `owo capture <svc|all>` discovery & invocation.
//! - [`mcp`]: sanitized stdio MCP server (`owo mcp`) with third-party plugin gating.
//! - [`daemon_cmd`]: macOS LaunchAgent lifecycle (`owo daemon <install|start|stop|restart|status>`).
//! - [`lifecycle`]: atomic `owo update --from-dir` (`<= 5s` health check + auto-rollback) and
//!   offline `owo rollback` via direct SQLite header `[60..64]` inspection.
//! - [`doctor_backup`]: `owo doctor [--fix] [--strict]` and manifest-driven `owo backup` / `owo restore`.
//! - [`replay`]: deterministic `owo replay` event-stream reducer matching the `Cmd+M x2` Wire Inspector.
//! - [`bridge_cmd`]: signed Zone B2 `owo bridge-stdio` entrypoint for `ssh <host> owo bridge-stdio`.

pub mod bridge_cmd;
pub mod capture;
pub mod control;
pub mod daemon_cmd;
pub mod doctor_backup;
pub mod lifecycle;
pub mod mcp;
pub mod replay;
pub mod rpc_client;

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use owo_ctl::keychain::{
    contains_raw_credential, CredentialBlob, KeychainBackend, MacOsKeychainBackend,
};
use owo_ctl::{
    is_valid_config_key, is_valid_service_id, validate_host_id, ConfigSetEntry, ConfigSetParams,
    CtlError, RESERVED_HOST_ALL, RESERVED_HOST_LOCAL,
};
use serde_json::{json, Map, Value};

use crate::capture::{execute_capture_session, parse_capture_options};
use crate::control::{
    validate_log_emit_params, validate_log_kind, validate_log_level, validate_log_query_params,
    CallerSurface, ConfigGetRequest, ConfigSetRequest, ServiceListRequest, ServiceStartRequest,
    MAX_LOG_QUERY_LIMIT,
};
use crate::mcp::is_third_party_plugin;
use crate::rpc_client::{
    parse_scalar_or_json, parse_service_call_options, try_consume_approval_token,
    validate_plugin_id, ControlSession, ParsedServiceCall, RetryPolicy, RpcClient, RpcError,
};

/// Local bootstrap commands allowed before dialing `owod.sock` (safe even when `owod` is offline).
pub const LOCAL_BOOTSTRAP_COMMANDS: &[&str] = &[
    "activate",
    "daemon",
    "doctor",
    "update",
    "rollback",
    "backup",
    "restore",
    "replay",
    "mcp",
    "bridge-stdio",
    "pack",
];

/// Platform `O_NOFOLLOW` flag for symlink-safe opens without a direct `libc` dependency.
#[cfg(target_os = "macos")]
pub(crate) const O_NOFOLLOW: i32 = 0x0100;
#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
pub(crate) const O_NOFOLLOW: i32 = 0x10000;
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "aarch64", target_arch = "arm"))
))]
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
    ControlRead { action: String, args: Vec<String> },
    Service {
        action: String,
        args: Vec<String>,
    },
    Config {
        action: String,
        args: Vec<String>,
    },
    Capture {
        target: String,
        args: Vec<String>,
    },
    Log {
        action: String,
        args: Vec<String>,
    },
    Plugin {
        action: String,
        plugin_id: Option<String>,
        args: Vec<String>,
    },
    Pack {
        action: String,
        target: Option<String>,
        strict: bool,
    },
    /// Local CLI-only Keychain delivery commands (`owo auth key`, `owo auth exec`).
    /// Explicitly excluded from `owo mcp` per `CHARTER.md` §10.6.
    AuthLocal {
        action: String,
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
        [flag @ ("--discover" | "--state"), rest @ ..] => Route::ControlRead {
            action: flag.trim_start_matches("--").to_owned(),
            args: rest.iter().map(|s| (*s).to_owned()).collect(),
        },
        ["service"] => Route::Service {
            action: String::new(),
            args: Vec::new(),
        },
        ["service", action, rest @ ..] => Route::Service {
            action: (*action).to_owned(),
            args: rest.iter().map(|s| (*s).to_owned()).collect(),
        },
        ["config"] => Route::Config {
            action: String::new(),
            args: Vec::new(),
        },
        ["config", action, rest @ ..] => Route::Config {
            action: (*action).to_owned(),
            args: rest.iter().map(|s| (*s).to_owned()).collect(),
        },
        ["capture"] => Route::Capture {
            target: String::new(),
            args: Vec::new(),
        },
        ["capture", target, rest @ ..] => Route::Capture {
            target: (*target).to_owned(),
            args: rest.iter().map(|s| (*s).to_owned()).collect(),
        },
        ["log"] => Route::Log {
            action: String::new(),
            args: Vec::new(),
        },
        ["log", action, rest @ ..] => Route::Log {
            action: (*action).to_owned(),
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
        ["pack"] => Route::Pack {
            action: String::new(),
            target: None,
            strict: false,
        },
        ["pack", action, rest @ ..] => {
            let mut strict = false;
            let mut target: Option<String> = None;
            for &tok in rest {
                if tok == "--strict" {
                    strict = true;
                } else if !tok.starts_with('-') && target.is_none() {
                    target = Some(tok.to_owned());
                } else {
                    return Route::Unknown(format!("pack {action} {tok}"));
                }
            }
            Route::Pack {
                action: (*action).to_owned(),
                target,
                strict,
            }
        }
        [cmd, rest @ ..] if LOCAL_BOOTSTRAP_COMMANDS.contains(cmd) => Route::LocalBootstrap {
            command: (*cmd).to_owned(),
            args: rest.iter().map(|s| (*s).to_owned()).collect(),
        },
        ["auth", action @ ("key" | "exec"), rest @ ..] => Route::AuthLocal {
            action: (*action).to_owned(),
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
        Route::ControlRead { action, args } => control::execute_session(
            &mut ControlSession::connect_default(),
            &action,
            &args,
            &mut stdout,
        ),
        Route::Service { action, args } => run_service_cmd(&action, &args, &mut stdout),
        Route::Config { action, args } => run_config_cmd(&action, &args, &mut stdout),
        Route::Capture { target, args } => run_capture_cmd(&target, &args, &mut stdout),
        Route::Log { action, args } => run_log_cmd(&action, &args, &mut stdout),
        Route::Plugin {
            action,
            plugin_id,
            args,
        } => run_plugin_cmd(&action, plugin_id.as_deref(), &args, &mut stdout),
        Route::Pack {
            action,
            target,
            strict,
        } => run_pack_cmd(&action, target.as_deref(), strict, &mut stdout),
        Route::LocalBootstrap { command, args } => {
            run_local_bootstrap(&command, &args, stdin, &mut stdout)
        }
        Route::AuthLocal { action, args } => run_auth_local_cmd(&action, &args, &mut stdout),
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
  owo --discover [service_id]    List live actions and owner-declared schemas
  owo --state <service_id> [key] Read published state with timestamps
  owo --version                         Show CLI and owo-ctl protocol version
  owo service list [--running-only]     List installed components via owod service.component.list
  owo service start <service_id>        Launch an installed component via owod service.start
  owo <service> <action> [--approval-token <apr_id>] [args...]
                                        Discover and invoke a service action via owod.sock
  owo auth key <provider> [--profile <p>] [--host local]
                                        Read Keychain secret in-process to stdout without newline (CLI-only, never MCP)
  owo auth exec --providers p1,p2 [--host local] -- <cmd...>
                                        Exec command with Keychain + non-secret env vars injected directly (CLI-only, never MCP)
  owo config get [key]                  Read current config or a single key via owod.sock
  owo config set [--expected-rev <rev>] [--dry-run] [--approval-token <apr_id>] key=value [key=value ...]
                                        Write one or more config keys via owod.sock
  owo capture <service|surface|all>     Capture one or all advertised *.capture surfaces
  owo log <query|search|tail|export|emit> [options]
                                        Query, search, tail, export, or emit owo-log.db records via owod.sock
  owo plugin enable <id>                Opt in a third-party plugin for owo mcp
  owo plugin disable <id>               Disable a third-party plugin for owo mcp
  owo plugin list                       List discovered third-party plugins and opt-in state
  owo pack validate <path> [--strict]   Validate an OwO v2 pack directory offline via owo-packs
  owo mcp [--list-tools]                Run sanitized stdio MCP server (or print tool catalog)
  owo daemon <install|start|stop|restart|status>
                                        Manage macOS LaunchAgent lifecycle
  owo activate <--from-homebrew | --from-dir <path> | --swap-app <bundle.app> | --probe-hub>
                                        Materialize canonical release and atomically swap /Applications/OwO *.app
  owo update --from-dir <path>          Atomically swap releases/current with <=5s health rollback
  owo rollback [--to-release <id>] [--dry-run]
                                        Offline release + SQLite header [60..64] rollback
  owo doctor [--fix] [--strict]         Validate and repair ~/.owo/ layout, perms, sockets & manifests
  owo backup [--out <dir>]              Back up component SQLite DBs declared in storage.sqlite_dbs[]
  owo restore --from <dir>              Restore component SQLite DBs safely with 0600 perms
  owo replay [--input <jsonl|->] [--from-seq <seq>] [--until-seq <seq>] [--limit <n>]
                                        Deterministically reduce recorded wire/log events
  owo bridge-stdio [options]            Run signed stdio peer-OwO bridge (`ssh <host> owo bridge-stdio`)";

/// Output encoding for `owo log export`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogExportFormat {
    Jsonl,
    Json,
}

fn parse_u64_flag(flag: &str, val: &str) -> Result<u64, RpcError> {
    val.parse::<u64>().map_err(|_| {
        RpcError::InvalidArgument(format!(
            "flag '{flag}' expects an unsigned integer, got '{val}'"
        ))
    })
}

fn parse_limit_flag(flag: &str, val: &str) -> Result<usize, RpcError> {
    let parsed = val.parse::<usize>().map_err(|_| {
        RpcError::InvalidArgument(format!(
            "flag '{flag}' expects a positive integer, got '{val}'"
        ))
    })?;
    if parsed == 0 || parsed > MAX_LOG_QUERY_LIMIT {
        return Err(RpcError::InvalidArgument(format!(
            "flag '{flag}' must be in 1..={MAX_LOG_QUERY_LIMIT}, got {parsed}"
        )));
    }
    Ok(parsed)
}

pub(crate) fn expand_eq_flags(args: &[String]) -> Vec<String> {
    let mut expanded = Vec::with_capacity(args.len());
    for arg in args {
        if arg.starts_with("--") {
            if let Some((flag, val)) = arg.split_once('=') {
                expanded.push(flag.to_owned());
                expanded.push(val.to_owned());
                continue;
            }
        }
        expanded.push(arg.clone());
    }
    expanded
}

/// Parsed CLI flags for `owo log <query|search|tail|export>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLogQuery {
    pub params: Map<String, Value>,
    pub format: LogExportFormat,
    pub out_path: Option<PathBuf>,
}

/// Parses `owo log <query|search|tail|export>` flags into `owod` `LogQueryFilter` JSON params
/// plus optional export format and `--out` destination path.
pub fn parse_log_query_options(action: &str, args: &[String]) -> Result<ParsedLogQuery, RpcError> {
    let args = expand_eq_flags(args);
    let mut params = Map::new();
    let mut format = LogExportFormat::Jsonl;
    let mut out_path: Option<PathBuf> = None;
    let mut idx = 0usize;

    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--json" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--json requires a JSON object argument".to_owned())
                })?;
                let parsed: Value = serde_json::from_str(raw).map_err(|err| {
                    RpcError::InvalidArgument(format!("invalid JSON passed to --json: {err}"))
                })?;
                let Value::Object(obj) = parsed else {
                    return Err(RpcError::InvalidArgument(
                        "--json payload must be a JSON object".to_owned(),
                    ));
                };
                for (k, v) in obj {
                    params.insert(k, v);
                }
                idx += 2;
            }
            "--fts" | "--fts-query" | "--query" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument(format!("{arg} requires a search query value"))
                })?;
                params.insert("fts_query".into(), Value::String(val.clone()));
                idx += 2;
            }
            "--service" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--service requires a service name".to_owned())
                })?;
                params.insert("service".into(), Value::String(val.clone()));
                idx += 2;
            }
            "--session" | "--session-id" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument(format!("{arg} requires a session_id value"))
                })?;
                params.insert("session_id".into(), Value::String(val.clone()));
                idx += 2;
            }
            "--op-id" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--op-id requires an operation id".to_owned())
                })?;
                params.insert("op_id".into(), Value::String(val.clone()));
                idx += 2;
            }
            "--kind" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--kind requires a log kind".to_owned())
                })?;
                params.insert("kind".into(), Value::String(validate_log_kind(val)?));
                idx += 2;
            }
            "--min-level" | "--level" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument(format!("{arg} requires a log level"))
                })?;
                params.insert("min_level".into(), Value::String(validate_log_level(val)?));
                idx += 2;
            }
            "--since-ts-ms" | "--since" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument(format!("{arg} requires a millisecond timestamp"))
                })?;
                params.insert("since_ts_ms".into(), Value::from(parse_u64_flag(arg, val)?));
                idx += 2;
            }
            "--until-ts-ms" | "--until" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument(format!("{arg} requires a millisecond timestamp"))
                })?;
                params.insert("until_ts_ms".into(), Value::from(parse_u64_flag(arg, val)?));
                idx += 2;
            }
            "--since-seq" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--since-seq requires a sequence number".to_owned())
                })?;
                params.insert("since_seq".into(), Value::from(parse_u64_flag(arg, val)?));
                idx += 2;
            }
            "--limit" | "-n" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument(format!("{arg} requires an integer limit"))
                })?;
                params.insert("limit".into(), Value::from(parse_limit_flag(arg, val)?));
                idx += 2;
            }
            "--descending" | "--desc" => {
                params.insert("descending".into(), Value::Bool(true));
                idx += 1;
            }
            "--ascending" | "--asc" => {
                params.insert("descending".into(), Value::Bool(false));
                idx += 1;
            }
            "--format" if action == "export" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--format requires 'jsonl' or 'json'".to_owned())
                })?;
                format = match val.as_str() {
                    "jsonl" => LogExportFormat::Jsonl,
                    "json" => LogExportFormat::Json,
                    other => {
                        return Err(RpcError::InvalidArgument(format!(
                            "unsupported export format '{other}' (expected 'jsonl' or 'json')"
                        )));
                    }
                };
                idx += 2;
            }
            "--out" if action == "export" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--out requires a destination file path".to_owned())
                })?;
                let path = PathBuf::from(val);
                reject_traversal(&path, "--out")?;
                out_path = Some(path);
                idx += 2;
            }
            other
                if !other.starts_with('-')
                    && action == "search"
                    && !params.contains_key("fts_query") =>
            {
                params.insert("fts_query".into(), Value::String(other.to_owned()));
                idx += 1;
            }
            other => {
                return Err(RpcError::InvalidArgument(format!(
                    "unexpected argument '{other}' for 'owo log {action}'"
                )));
            }
        }
    }

    match action {
        "tail" => {
            params
                .entry("descending".to_owned())
                .or_insert(Value::Bool(true));
            params
                .entry("limit".to_owned())
                .or_insert(Value::from(50_u64));
        }
        "export" => {
            params
                .entry("limit".to_owned())
                .or_insert(Value::from(1_000_u64));
        }
        "search" if !params.contains_key("fts_query") => {
            return Err(RpcError::InvalidArgument(
                "usage: owo log search <fts_query> [--session <id>] [--service <svc>] [--kind <kind>] [--limit <n>]"
                    .to_owned(),
            ));
        }
        _ => {}
    }

    let params = validate_log_query_params(&params)?;
    Ok(ParsedLogQuery {
        params,
        format,
        out_path,
    })
}

/// Parses `owo log emit` flags into `owod` `LogEmitInput` JSON params.
pub fn parse_log_emit_options(args: &[String]) -> Result<Map<String, Value>, RpcError> {
    let args = expand_eq_flags(args);
    let mut params = Map::new();
    let mut idx = 0usize;

    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--json" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--json requires a JSON object argument".to_owned())
                })?;
                let parsed: Value = serde_json::from_str(raw).map_err(|err| {
                    RpcError::InvalidArgument(format!("invalid JSON passed to --json: {err}"))
                })?;
                let Value::Object(obj) = parsed else {
                    return Err(RpcError::InvalidArgument(
                        "--json payload must be a JSON object".to_owned(),
                    ));
                };
                for (k, v) in obj {
                    params.insert(k, v);
                }
                idx += 2;
            }
            "--service" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--service requires a service name".to_owned())
                })?;
                params.insert("service".into(), Value::String(val.clone()));
                idx += 2;
            }
            "--kind" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--kind requires a log kind".to_owned())
                })?;
                params.insert("kind".into(), Value::String(validate_log_kind(val)?));
                idx += 2;
            }
            "--message" | "-m" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument(format!("{arg} requires a message string"))
                })?;
                params.insert("message".into(), Value::String(val.clone()));
                idx += 2;
            }
            "--session" | "--session-id" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument(format!("{arg} requires a session_id value"))
                })?;
                params.insert("session_id".into(), Value::String(val.clone()));
                idx += 2;
            }
            "--op-id" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--op-id requires an operation id".to_owned())
                })?;
                params.insert("op_id".into(), Value::String(val.clone()));
                idx += 2;
            }
            "--level" => {
                let val = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--level requires a log level".to_owned())
                })?;
                params.insert("level".into(), Value::String(validate_log_level(val)?));
                idx += 2;
            }
            "--payload" => {
                let raw = args.get(idx + 1).ok_or_else(|| {
                    RpcError::InvalidArgument("--payload requires a JSON value".to_owned())
                })?;
                let parsed: Value = serde_json::from_str(raw).map_err(|err| {
                    RpcError::InvalidArgument(format!("invalid JSON passed to --payload: {err}"))
                })?;
                params.insert("payload".into(), parsed);
                idx += 2;
            }
            other if !other.starts_with('-') && !params.contains_key("message") => {
                params.insert("message".into(), Value::String(other.to_owned()));
                idx += 1;
            }
            other => {
                return Err(RpcError::InvalidArgument(format!(
                    "unexpected argument '{other}' for 'owo log emit'"
                )));
            }
        }
    }

    params
        .entry("service".to_owned())
        .or_insert_with(|| Value::String("cli".to_owned()));
    params
        .entry("kind".to_owned())
        .or_insert_with(|| Value::String("event".to_owned()));

    validate_log_emit_params(&params)
}

fn render_log_export<W: Write>(
    parsed: &ParsedLogQuery,
    result: Map<String, Value>,
    stdout: &mut W,
) -> Result<(), RpcError> {
    let records = result
        .get("records")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let rendered = match parsed.format {
        LogExportFormat::Jsonl => {
            let mut buf = String::new();
            for rec in &records {
                let line = serde_json::to_string(rec)
                    .map_err(|err| RpcError::Protocol(format!("serialize log export line: {err}")))?;
                buf.push_str(&line);
                buf.push('\n');
            }
            buf
        }
        LogExportFormat::Json => {
            let mut pretty = serde_json::to_string_pretty(&Value::Object(result))
                .map_err(|err| RpcError::Protocol(format!("serialize log export JSON: {err}")))?;
            pretty.push('\n');
            pretty
        }
    };
    if let Some(ref dest) = parsed.out_path {
        write_export_file_atomic_0600(dest, rendered.as_bytes())?;
        write_pretty_json(
            stdout,
            &json!({
                "exported": records.len(),
                "format": match parsed.format {
                    LogExportFormat::Jsonl => "jsonl",
                    LogExportFormat::Json => "json",
                },
                "out": dest.display().to_string(),
            }),
        )?;
    } else {
        stdout
            .write_all(rendered.as_bytes())
            .and_then(|()| stdout.flush())
            .map_err(|source| io_err("write log export output", source))?;
    }
    Ok(())
}

/// Executes `owo log <query|search|tail|export|emit>` against an already-connected `owod.sock`
/// [`RpcClient`] (zero `rusqlite`).
pub fn execute_log_cmd<S: Read + Write, W: Write>(
    rpc: &mut RpcClient<S>,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    match action {
        "query" | "search" | "tail" => {
            let parsed = parse_log_query_options(action, args)?;
            let result = control::log_query_rpc(rpc, &parsed.params)?;
            write_pretty_json(stdout, &Value::Object(result))
        }
        "export" => {
            let parsed = parse_log_query_options(action, args)?;
            let result = control::log_query_rpc(rpc, &parsed.params)?;
            render_log_export(&parsed, result, stdout)
        }
        "emit" => {
            let params = parse_log_emit_options(args)?;
            let result = control::log_emit_rpc(rpc, &params)?;
            write_pretty_json(stdout, &Value::Object(result))
        }
        "" => Err(RpcError::InvalidArgument(
            "usage: owo log <query|search|tail|export|emit> [options]".to_owned(),
        )),
        other => Err(RpcError::InvalidArgument(format!(
            "unknown log subcommand '{other}' (expected query, search, tail, export, or emit)"
        ))),
    }
}

/// Executes `owo log <query|search|tail|export|emit>` via a unified [`ControlSession`].
pub fn execute_log_cmd_session<S: Read + Write, W: Write>(
    session: &mut ControlSession<S>,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    match action {
        "query" | "search" | "tail" => {
            let parsed = parse_log_query_options(action, args)?;
            let result = control::log_query(session, &parsed.params)?;
            write_pretty_json(stdout, &Value::Object(result))
        }
        "export" => {
            let parsed = parse_log_query_options(action, args)?;
            let result = control::log_query(session, &parsed.params)?;
            render_log_export(&parsed, result, stdout)
        }
        "emit" => {
            let params = parse_log_emit_options(args)?;
            let result = control::log_emit(session, &params)?;
            write_pretty_json(stdout, &Value::Object(result))
        }
        "" => Err(RpcError::InvalidArgument(
            "usage: owo log <query|search|tail|export|emit> [options]".to_owned(),
        )),
        other => Err(RpcError::InvalidArgument(format!(
            "unknown log subcommand '{other}' (expected query, search, tail, export, or emit)"
        ))),
    }
}

fn run_log_cmd<W: Write>(action: &str, args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let mut session = ControlSession::connect_default();
    execute_log_cmd_session(&mut session, action, args, stdout)
}

fn write_export_file_atomic_0600(dest: &Path, bytes: &[u8]) -> Result<(), RpcError> {
    reject_traversal(dest, "--out")?;
    let _ = check_not_symlink(dest)?;
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_external_dir(parent)?;
    let tmp = unique_tmp_path(dest, "logexport");
    let mut guard = TempPathGuard::file(tmp.clone());
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(&tmp)
            .map_err(|source| io_err(format!("create temp export '{}'", tmp.display()), source))?;
        f.write_all(bytes)
            .and_then(|()| f.sync_all())
            .map_err(|source| io_err(format!("write temp export '{}'", tmp.display()), source))?;
    }
    fs::rename(&tmp, dest)
        .map_err(|source| io_err(format!("rename export to '{}'", dest.display()), source))?;
    guard.disarm();
    let _ = fsync_dir(parent);
    Ok(())
}

/// Parses `owo config get [key]` arguments, validating optional key syntax offline.
pub fn parse_config_get_key(args: &[String]) -> Result<Option<String>, RpcError> {
    match args {
        [] => Ok(None),
        [key] => {
            if !is_valid_config_key(key) {
                return Err(RpcError::InvalidArgument(format!(
                    "invalid config key '{key}'"
                )));
            }
            Ok(Some(key.clone()))
        }
        _ => Err(RpcError::InvalidArgument(
            "usage: owo config get [key]".to_owned(),
        )),
    }
}

/// Parsed `owo config set [--expected-rev <rev>] [--dry-run] [--approval-token <apr_id>] key=value ...` options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedConfigSet {
    pub entries: Vec<ConfigSetEntry>,
    pub expected_rev: Option<u64>,
    pub dry_run: bool,
    pub approval_token: Option<String>,
}

/// Parses `owo config set [--expected-rev <rev>] [--dry-run] [--approval-token <apr_id>] key=value [key=value ...]`
/// options offline, failing closed on malformed keys, flags, or approval tokens before dialing `owod.sock`.
pub fn parse_config_set_options(args: &[String]) -> Result<ParsedConfigSet, RpcError> {
    let mut approval_token: Option<String> = None;
    let mut expected_rev: Option<u64> = None;
    let mut dry_run = false;
    let mut dry_run_seen = false;
    let mut remaining = Vec::with_capacity(args.len());
    let mut idx = 0usize;

    while let Some(arg) = args.get(idx) {
        if try_consume_approval_token(args, &mut idx, &mut approval_token)? {
            continue;
        }
        if arg == "--expected-rev" {
            let Some(val) = args.get(idx + 1) else {
                return Err(RpcError::InvalidArgument(
                    "--expected-rev requires an unsigned integer revision".to_owned(),
                ));
            };
            if expected_rev.is_some() {
                return Err(RpcError::InvalidArgument(
                    "--expected-rev may only be specified once".to_owned(),
                ));
            }
            expected_rev = Some(parse_u64_flag("--expected-rev", val)?);
            idx += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--expected-rev=") {
            if expected_rev.is_some() {
                return Err(RpcError::InvalidArgument(
                    "--expected-rev may only be specified once".to_owned(),
                ));
            }
            expected_rev = Some(parse_u64_flag("--expected-rev", val)?);
            idx += 1;
            continue;
        }
        if arg == "--dry-run" {
            if dry_run_seen {
                return Err(RpcError::InvalidArgument(
                    "--dry-run may only be specified once".to_owned(),
                ));
            }
            dry_run = true;
            dry_run_seen = true;
            idx += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--dry-run=") {
            if dry_run_seen {
                return Err(RpcError::InvalidArgument(
                    "--dry-run may only be specified once".to_owned(),
                ));
            }
            dry_run = match val {
                "true" => true,
                "false" => false,
                other => {
                    return Err(RpcError::InvalidArgument(format!(
                        "flag '--dry-run' expects 'true' or 'false', got '{other}'"
                    )));
                }
            };
            dry_run_seen = true;
            idx += 1;
            continue;
        }
        remaining.push(arg.clone());
        idx += 1;
    }

    let entries = parse_config_set_entries(&remaining)?;
    Ok(ParsedConfigSet {
        entries,
        expected_rev,
        dry_run,
        approval_token,
    })
}

/// Parses `owo config set key=value [key=value ...]` arguments into validated `ConfigSetEntry` items.
pub fn parse_config_set_entries(args: &[String]) -> Result<Vec<ConfigSetEntry>, RpcError> {
    if args.is_empty() {
        return Err(RpcError::InvalidArgument(
            "usage: owo config set [--expected-rev <rev>] [--dry-run] [--approval-token <apr_id>] key=value [key=value ...]".to_owned(),
        ));
    }
    let mut entries = Vec::with_capacity(args.len());
    for arg in args {
        let Some((key, raw_val)) = arg.split_once('=') else {
            return Err(RpcError::InvalidArgument(format!(
                "invalid config assignment '{arg}' (expected key=value)"
            )));
        };
        entries.push(ConfigSetEntry {
            key: key.to_owned(),
            value: parse_scalar_or_json(raw_val),
            extra: Map::new(),
        });
    }
    let params = ConfigSetParams {
        entries,
        ..Default::default()
    };
    params.validate()?;
    Ok(params.entries)
}

enum ParsedConfigCmd {
    Get(ConfigGetRequest),
    Set(ConfigSetRequest),
}

fn parse_config_cmd(action: &str, args: &[String]) -> Result<ParsedConfigCmd, RpcError> {
    match action {
        "get" => Ok(ParsedConfigCmd::Get(ConfigGetRequest {
            key: parse_config_get_key(args)?,
        })),
        "set" => {
            let parsed = parse_config_set_options(args)?;
            Ok(ParsedConfigCmd::Set(ConfigSetRequest {
                entries: parsed.entries,
                expected_rev: parsed.expected_rev,
                dry_run: parsed.dry_run,
                approval_token: parsed.approval_token,
            }))
        }
        "" => Err(RpcError::InvalidArgument(
            "usage: owo config <get [key] | set [--expected-rev <rev>] [--dry-run] [--approval-token <apr_id>] key=value [key=value ...]>"
                .to_owned(),
        )),
        other => Err(RpcError::InvalidArgument(format!(
            "unknown config subcommand '{other}' (expected get or set)"
        ))),
    }
}

/// Executes `owo config <get|set>` against an already-connected `owod.sock` [`RpcClient`].
pub fn execute_config_cmd<S: Read + Write, W: Write>(
    rpc: &mut RpcClient<S>,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    let result = match parse_config_cmd(action, args)? {
        ParsedConfigCmd::Get(req) => control::config_get_rpc(rpc, &req)?,
        ParsedConfigCmd::Set(req) => control::config_set_rpc(rpc, &req)?,
    };
    write_pretty_json(stdout, &Value::Object(result))
}

/// Executes `owo config <get|set>` via a unified [`ControlSession`].
pub fn execute_config_cmd_session<S: Read + Write, W: Write>(
    session: &mut ControlSession<S>,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    let result = match parse_config_cmd(action, args)? {
        ParsedConfigCmd::Get(req) => control::config_get(session, &req)?,
        ParsedConfigCmd::Set(req) => control::config_set(session, &req)?,
    };
    write_pretty_json(stdout, &Value::Object(result))
}

fn run_config_cmd<W: Write>(action: &str, args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let mut session = ControlSession::connect_default();
    execute_config_cmd_session(&mut session, action, args, stdout)
}

enum ParsedServiceCmd {
    List(ServiceListRequest),
    Start(ServiceStartRequest),
}

fn parse_service_cmd(action: &str, args: &[String]) -> Result<ParsedServiceCmd, RpcError> {
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    match (action, borrowed.as_slice()) {
        ("list", []) => Ok(ParsedServiceCmd::List(ServiceListRequest {
            include_stopped: true,
        })),
        ("list", ["--running-only"]) => Ok(ParsedServiceCmd::List(ServiceListRequest {
            include_stopped: false,
        })),
        ("list", _) => Err(RpcError::InvalidArgument(
            "usage: owo service list [--running-only]".to_owned(),
        )),
        ("start", [service_id]) if !service_id.starts_with('-') => {
            if !is_valid_service_id(service_id) {
                return Err(RpcError::InvalidArgument(format!(
                    "invalid service_id '{service_id}' (expected lowercase letters, digits, or '-')"
                )));
            }
            Ok(ParsedServiceCmd::Start(ServiceStartRequest {
                service_id: (*service_id).to_owned(),
            }))
        }
        ("start", _) => Err(RpcError::InvalidArgument(
            "usage: owo service start <service_id>".to_owned(),
        )),
        ("", _) => Err(RpcError::InvalidArgument(
            "usage: owo service <list [--running-only] | start <service_id>>".to_owned(),
        )),
        (other, _) => Err(RpcError::InvalidArgument(format!(
            "unknown service subcommand '{other}' (expected list or start)"
        ))),
    }
}

/// Executes `owo service <list|start>` against an already-connected `owod.sock` [`RpcClient`].
pub fn execute_service_cmd<S: Read + Write, W: Write>(
    rpc: &mut RpcClient<S>,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    let map = match parse_service_cmd(action, args)? {
        ParsedServiceCmd::List(req) => control::service_list_rpc(rpc, &req, CallerSurface::Cli)?,
        ParsedServiceCmd::Start(req) => control::service_start_rpc(rpc, &req, CallerSurface::Cli)?,
    };
    write_pretty_json(stdout, &Value::Object(map))
}

/// Executes `owo service <list|start>` via a unified [`ControlSession`].
pub fn execute_service_cmd_session<S: Read + Write, W: Write>(
    session: &mut ControlSession<S>,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    let map = match parse_service_cmd(action, args)? {
        ParsedServiceCmd::List(req) => control::service_list(session, &req, CallerSurface::Cli)?,
        ParsedServiceCmd::Start(req) => control::service_start(session, &req, CallerSurface::Cli)?,
    };
    write_pretty_json(stdout, &Value::Object(map))
}

fn run_service_cmd<W: Write>(
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    let mut session = ControlSession::connect_default();
    execute_service_cmd_session(&mut session, action, args, stdout)
}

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
    let mut session = ControlSession::connect_default();
    let report = execute_capture_session(&mut session, target, &req)?;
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
            let mut session = ControlSession::connect_default();
            let _ = session.execute(RetryPolicy::AtMostOnce, |rpc| {
                rpc.set_plugin_enabled(id, enabled)
            })?;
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
            let mut session = ControlSession::connect_default();
            let (discovered, enabled) = session.execute(RetryPolicy::Idempotent, |rpc| {
                Ok((rpc.service_discover(None, true)?, rpc.get_enabled_plugins()?))
            })?;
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

fn run_pack_cmd<W: Write>(
    action: &str,
    target: Option<&str>,
    strict: bool,
    stdout: &mut W,
) -> Result<(), RpcError> {
    match action {
        "validate" => {
            let Some(path_str) = target.filter(|s| !s.is_empty()) else {
                return Err(RpcError::InvalidArgument(
                    "usage: owo pack validate <path> [--strict]".to_owned(),
                ));
            };
            let validated = owo_packs::validate_pack(Path::new(path_str), strict).map_err(|err| {
                RpcError::InvalidArgument(format!(
                    "pack validation failed for '{path_str}': {err}"
                ))
            })?;
            write_pretty_json(
                stdout,
                &json!({
                    "ok": true,
                    "strict": strict,
                    "kind": validated.kind,
                    "id": validated.manifest.pack_id(),
                    "manifest_file": validated.manifest_file,
                    "validated_assets": validated.validated_assets,
                }),
            )?;
            Ok(())
        }
        "" => Err(RpcError::InvalidArgument(
            "usage: owo pack validate <path> [--strict]".to_owned(),
        )),
        other => Err(RpcError::InvalidArgument(format!(
            "unknown pack subcommand '{other}' (expected validate)"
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
        "activate" => lifecycle::run_activate_cli(args, stdout),
        "mcp" => mcp::run_mcp_with_io(args, stdin, stdout),
        "daemon" => daemon_cmd::run_daemon_cli(args, stdout),
        "update" => lifecycle::run_update_cli(args, stdout),
        "rollback" => lifecycle::run_rollback_cli(args, stdout),
        "doctor" => doctor_backup::run_doctor_cli(args, stdout),
        "backup" => doctor_backup::run_backup_cli(args, stdout),
        "restore" => doctor_backup::run_restore_cli(args, stdout),
        "replay" => replay::run_replay_cli(args, stdin, stdout),
        "bridge-stdio" => bridge_cmd::run_bridge_stdio_with_io(args, stdout),
        other => Err(RpcError::InvalidArgument(format!(
            "unsupported local bootstrap command '{other}'"
        ))),
    }
}

const MAX_AUTH_EXEC_PROVIDERS: usize = 16;

/// Parsed CLI options for local CLI-only `owo auth key <provider> [--profile <p>] [--host <h>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAuthKeyOptions {
    pub provider: String,
    pub profile: Option<String>,
    pub host_id: String,
}

/// Single provider/optional-profile binding parsed from `owo auth exec --providers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthExecProviderSpec {
    pub provider: String,
    pub profile: Option<String>,
}

/// Parsed CLI options for local CLI-only `owo auth exec --providers p1,p2 [--host <h>] -- <cmd...>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAuthExecOptions {
    pub providers: Vec<AuthExecProviderSpec>,
    pub host_id: String,
    pub program: String,
    pub cmd_args: Vec<String>,
}

fn validate_auth_cli_provider_slug(raw: &str) -> Result<String, RpcError> {
    if contains_raw_credential(raw) {
        return Err(RpcError::InvalidArgument(
            "raw credential material is forbidden in provider argument".to_owned(),
        ));
    }
    let normalized = owo_ctl::session_presets::validate_agent_kind(raw).map_err(|_| {
        RpcError::InvalidArgument(
            "invalid provider slug (expected lowercase ASCII [a-z0-9][a-z0-9_-]*)".to_owned(),
        )
    })?;
    if normalized == "shell" {
        return Err(RpcError::InvalidArgument(
            "invalid provider slug 'shell'".to_owned(),
        ));
    }
    Ok(normalized)
}

fn validate_auth_cli_profile_slug(raw: &str) -> Result<String, RpcError> {
    if contains_raw_credential(raw) {
        return Err(RpcError::InvalidArgument(
            "raw credential material is forbidden in profile argument".to_owned(),
        ));
    }
    let bytes = raw.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 64
        || !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b':'))
    {
        return Err(RpcError::InvalidArgument(
            "invalid profile slug".to_owned(),
        ));
    }
    Ok(raw.to_owned())
}

fn validate_auth_cli_host_id(raw: &str) -> Result<String, RpcError> {
    if contains_raw_credential(raw) {
        return Err(RpcError::InvalidArgument(
            "raw credential material is forbidden in --host argument".to_owned(),
        ));
    }
    if raw == RESERVED_HOST_ALL {
        return Err(RpcError::InvalidArgument(
            "host_id 'all' is forbidden; specify a concrete host (e.g. 'local')".to_owned(),
        ));
    }
    validate_host_id(raw, true)?;
    Ok(raw.to_owned())
}

fn try_consume_host_flag(
    args: &[String],
    idx: &mut usize,
    slot: &mut Option<String>,
) -> Result<bool, RpcError> {
    let Some(arg) = args.get(*idx) else {
        return Ok(false);
    };
    let raw_val = if arg == "--host" || arg == "--host-id" {
        let val = args.get(*idx + 1).ok_or_else(|| {
            RpcError::InvalidArgument(format!("{arg} requires a concrete host_id"))
        })?;
        *idx += 2;
        val.as_str()
    } else if let Some(val) = arg
        .strip_prefix("--host=")
        .or_else(|| arg.strip_prefix("--host-id="))
    {
        *idx += 1;
        val
    } else {
        return Ok(false);
    };
    if slot.is_some() {
        return Err(RpcError::InvalidArgument(
            "--host may only be specified once".to_owned(),
        ));
    }
    *slot = Some(validate_auth_cli_host_id(raw_val)?);
    Ok(true)
}

fn unexpected_auth_arg_error(arg: &str, context: &str) -> RpcError {
    if contains_raw_credential(arg) {
        RpcError::InvalidArgument(format!(
            "unexpected argument ([REDACTED]) for '{context}'"
        ))
    } else {
        RpcError::InvalidArgument(format!("unexpected argument '{arg}' for '{context}'"))
    }
}

/// Parses and validates `owo auth key <provider> [--profile <p>] [--host local]` offline.
pub fn parse_auth_key_options(args: &[String]) -> Result<ParsedAuthKeyOptions, RpcError> {
    let mut provider: Option<String> = None;
    let mut profile: Option<String> = None;
    let mut host_id: Option<String> = None;
    let mut idx = 0usize;

    while let Some(arg) = args.get(idx) {
        if arg.bytes().any(|b| b == 0) {
            return Err(RpcError::InvalidArgument(
                "arguments must not contain NUL bytes".to_owned(),
            ));
        }
        if try_consume_host_flag(args, &mut idx, &mut host_id)? {
            continue;
        }
        if arg == "--profile" {
            let val = args.get(idx + 1).ok_or_else(|| {
                RpcError::InvalidArgument("--profile requires a profile slug".to_owned())
            })?;
            if profile.is_some() {
                return Err(RpcError::InvalidArgument(
                    "--profile may only be specified once".to_owned(),
                ));
            }
            profile = Some(validate_auth_cli_profile_slug(val)?);
            idx += 2;
        } else if let Some(val) = arg.strip_prefix("--profile=") {
            if profile.is_some() {
                return Err(RpcError::InvalidArgument(
                    "--profile may only be specified once".to_owned(),
                ));
            }
            profile = Some(validate_auth_cli_profile_slug(val)?);
            idx += 1;
        } else if arg.starts_with('-') {
            return Err(unexpected_auth_arg_error(arg, "owo auth key"));
        } else if provider.is_none() {
            provider = Some(validate_auth_cli_provider_slug(arg)?);
            idx += 1;
        } else {
            return Err(unexpected_auth_arg_error(arg, "owo auth key"));
        }
    }

    let Some(provider) = provider else {
        return Err(RpcError::InvalidArgument(
            "usage: owo auth key <provider> [--profile <p>] [--host local]".to_owned(),
        ));
    };

    Ok(ParsedAuthKeyOptions {
        provider,
        profile,
        host_id: host_id.unwrap_or_else(|| RESERVED_HOST_LOCAL.to_owned()),
    })
}

/// Parses and validates `owo auth exec --providers p1,p2 [--host local] -- <cmd...>` offline.
///
/// Requires an explicit `--` separator before `<cmd...>`, rejects leading-dash executable names,
/// rejects NUL bytes anywhere in options or child argv, and rejects duplicate or empty providers.
pub fn parse_auth_exec_options(args: &[String]) -> Result<ParsedAuthExecOptions, RpcError> {
    if args.iter().any(|a| a.bytes().any(|b| b == 0)) {
        return Err(RpcError::InvalidArgument(
            "arguments must not contain NUL bytes".to_owned(),
        ));
    }
    let Some(sep_idx) = args.iter().position(|a| a == "--") else {
        return Err(RpcError::InvalidArgument(
            "missing '--' separator; usage: owo auth exec --providers p1,p2 [--host local] -- <cmd...>"
                .to_owned(),
        ));
    };
    let opt_args = &args[..sep_idx];
    let cmd_slice = &args[(sep_idx + 1)..];
    if cmd_slice.is_empty() {
        return Err(RpcError::InvalidArgument(
            "missing child command after '--'; usage: owo auth exec --providers p1,p2 -- <cmd...>"
                .to_owned(),
        ));
    }

    let program = &cmd_slice[0];
    if program.is_empty()
        || program.starts_with('-')
        || program.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
    {
        return Err(RpcError::InvalidArgument(
            "child command after '--' must be non-empty and must not start with '-' or contain control characters"
                .to_owned(),
        ));
    }

    let mut raw_providers: Option<String> = None;
    let mut host_id: Option<String> = None;
    let mut idx = 0usize;
    while let Some(arg) = opt_args.get(idx) {
        if try_consume_host_flag(opt_args, &mut idx, &mut host_id)? {
            continue;
        }
        if arg == "--providers" {
            let val = opt_args.get(idx + 1).ok_or_else(|| {
                RpcError::InvalidArgument(
                    "--providers requires a comma-separated provider list".to_owned(),
                )
            })?;
            if raw_providers.is_some() {
                return Err(RpcError::InvalidArgument(
                    "--providers may only be specified once".to_owned(),
                ));
            }
            raw_providers = Some(val.clone());
            idx += 2;
        } else if let Some(val) = arg.strip_prefix("--providers=") {
            if raw_providers.is_some() {
                return Err(RpcError::InvalidArgument(
                    "--providers may only be specified once".to_owned(),
                ));
            }
            raw_providers = Some(val.to_owned());
            idx += 1;
        } else {
            return Err(unexpected_auth_arg_error(arg, "owo auth exec"));
        }
    }

    let Some(csv) = raw_providers else {
        return Err(RpcError::InvalidArgument(
            "missing required --providers flag; usage: owo auth exec --providers p1,p2 -- <cmd...>"
                .to_owned(),
        ));
    };
    if csv.is_empty() || csv.starts_with('-') {
        return Err(RpcError::InvalidArgument(
            "--providers must be a non-empty comma-separated list of provider slugs".to_owned(),
        ));
    }

    let mut providers = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for part in csv.split(',') {
        if part.is_empty() {
            return Err(RpcError::InvalidArgument(
                "--providers contains an empty entry".to_owned(),
            ));
        }
        let (raw_prov, raw_prof) = match part.split_once(':') {
            Some((p, prof)) => (p, Some(prof)),
            None => (part, None),
        };
        let prov = validate_auth_cli_provider_slug(raw_prov)?;
        let prof = match raw_prof {
            Some(p) => Some(validate_auth_cli_profile_slug(p)?),
            None => None,
        };
        if !seen.insert(prov.clone()) {
            return Err(RpcError::InvalidArgument(format!(
                "duplicate provider '{prov}' in --providers"
            )));
        }
        providers.push(AuthExecProviderSpec {
            provider: prov,
            profile: prof,
        });
        if providers.len() > MAX_AUTH_EXEC_PROVIDERS {
            return Err(RpcError::InvalidArgument(format!(
                "--providers exceeds maximum of {MAX_AUTH_EXEC_PROVIDERS}"
            )));
        }
    }

    Ok(ParsedAuthExecOptions {
        providers,
        host_id: host_id.unwrap_or_else(|| RESERVED_HOST_LOCAL.to_owned()),
        program: program.clone(),
        cmd_args: cmd_slice[1..].to_vec(),
    })
}

fn write_resolved_auth_key<W: Write, K: KeychainBackend>(
    keychain: &K,
    resolved: &crate::rpc_client::ResolvedAuthRef,
    stdout: &mut W,
) -> Result<(), RpcError> {
    let Some(ref kref) = resolved.keychain_ref else {
        return Err(RpcError::InvalidArgument(format!(
            "provider '{}' profile '{}' on host '{}' has no Keychain credential",
            resolved.provider, resolved.profile, resolved.host_id
        )));
    };
    let Some(cred_blob) = keychain.load_credential(kref)? else {
        return Err(RpcError::InvalidArgument(format!(
            "Keychain item missing for provider '{}' profile '{}'",
            resolved.provider, resolved.profile
        )));
    };
    let write_res = stdout
        .write_all(cred_blob.as_bytes())
        .and_then(|()| stdout.flush());
    drop(cred_blob);
    write_res.map_err(|source| io_err("write auth key output", source))
}

/// Executes local CLI-only `owo auth key <provider> [--profile <p>] [--host local]`:
/// queries metadata-only `auth.resolve_ref` over `owod.sock`, reads the Keychain item
/// directly in-process via `keychain`, writes the raw bytes to `stdout` with NO trailing
/// newline, and immediately drops/zeroizes the [`CredentialBlob`].
pub fn execute_auth_key_cmd<S: Read + Write, W: Write, K: KeychainBackend>(
    rpc: &mut RpcClient<S>,
    keychain: &K,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    let opts = parse_auth_key_options(args)?;
    let resolved = rpc.resolve_auth_ref(&opts.host_id, &opts.provider, opts.profile.as_deref())?;
    write_resolved_auth_key(keychain, &resolved, stdout)
}

fn spawn_auth_exec_with_refs<K: KeychainBackend>(
    keychain: &K,
    opts: &ParsedAuthExecOptions,
    resolved_refs: &[crate::rpc_client::ResolvedAuthRef],
) -> Result<i32, RpcError> {
    use std::os::unix::process::ExitStatusExt;

    let mut non_secret_env: Vec<(String, String)> = Vec::new();
    let mut staged_creds: Vec<(String, CredentialBlob)> = Vec::new();

    for resolved in resolved_refs {
        for (env_name, env_val) in &resolved.non_secret_env {
            non_secret_env.retain(|(k, _)| k != env_name);
            non_secret_env.push((env_name.clone(), env_val.clone()));
        }
        if let Some(ref kref) = resolved.keychain_ref {
            let Some(cred_blob) = keychain.load_credential(kref)? else {
                return Err(RpcError::InvalidArgument(format!(
                    "Keychain item missing for provider '{}' profile '{}'",
                    resolved.provider, resolved.profile
                )));
            };
            staged_creds.retain(|(k, _)| k != &resolved.env_var);
            staged_creds.push((resolved.env_var.clone(), cred_blob));
        }
    }

    let mut cmd = std::process::Command::new(&opts.program);
    cmd.args(&opts.cmd_args);
    for (env_name, env_val) in &non_secret_env {
        cmd.env(env_name, env_val);
    }
    for (env_name, cred_blob) in &staged_creds {
        let val = cred_blob.as_str()?;
        cmd.env(env_name, val);
    }

    let spawn_res = cmd.spawn();
    // Free `Command` env copies and volatile-zeroize all Keychain blobs immediately after fork/exec.
    drop(cmd);
    drop(staged_creds);

    let mut child = spawn_res.map_err(|source| io_err("spawn auth exec child", source))?;
    let status = child
        .wait()
        .map_err(|source| io_err("wait for auth exec child", source))?;
    let exit_code = status
        .code()
        .or_else(|| status.signal().map(|sig| 128 + sig))
        .unwrap_or(1);
    Ok(exit_code)
}

/// Executes local CLI-only `owo auth exec --providers p1,p2 [--host local] -- <cmd...>`:
/// resolves each bound provider via `auth.resolve_ref`, loads Keychain items in-process,
/// injects resolved secrets + `non_secret_env` directly into `Command::env` with zero shell
/// interpolation or stdout leak, drops/zeroizes all [`CredentialBlob`]s immediately after
/// spawn, and returns the child process exit code.
pub fn execute_auth_exec_cmd<S: Read + Write, K: KeychainBackend>(
    rpc: &mut RpcClient<S>,
    keychain: &K,
    args: &[String],
) -> Result<i32, RpcError> {
    let opts = parse_auth_exec_options(args)?;
    let mut resolved_refs = Vec::with_capacity(opts.providers.len());
    for spec in &opts.providers {
        resolved_refs.push(rpc.resolve_auth_ref(
            &opts.host_id,
            &spec.provider,
            spec.profile.as_deref(),
        )?);
    }
    spawn_auth_exec_with_refs(keychain, &opts, &resolved_refs)
}

fn run_auth_local_cmd<W: Write>(
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    match action {
        "key" => {
            let opts = parse_auth_key_options(args)?;
            let mut session = ControlSession::connect_default();
            let keychain = MacOsKeychainBackend::new();
            let resolved = session.execute(RetryPolicy::Idempotent, |rpc| {
                rpc.resolve_auth_ref(&opts.host_id, &opts.provider, opts.profile.as_deref())
            })?;
            write_resolved_auth_key(&keychain, &resolved, stdout)
        }
        "exec" => {
            let opts = parse_auth_exec_options(args)?;
            let mut session = ControlSession::connect_default();
            let keychain = MacOsKeychainBackend::new();
            let mut resolved_refs = Vec::with_capacity(opts.providers.len());
            for spec in &opts.providers {
                let resolved = session.execute(RetryPolicy::Idempotent, |rpc| {
                    rpc.resolve_auth_ref(&opts.host_id, &spec.provider, spec.profile.as_deref())
                })?;
                resolved_refs.push(resolved);
            }
            let code = spawn_auth_exec_with_refs(&keychain, &opts, &resolved_refs)?;
            if code == 0 {
                Ok(())
            } else {
                Err(RpcError::ChildExited(u8::try_from(code).unwrap_or(1)))
            }
        }
        other => Err(RpcError::InvalidArgument(format!(
            "unsupported local auth subcommand '{other}'"
        ))),
    }
}

fn parse_dynamic_service_call(
    service: &str,
    action: &str,
    args: &[String],
) -> Result<ParsedServiceCall, RpcError> {
    if !is_valid_service_id(service) {
        return Err(RpcError::InvalidArgument(format!(
            "invalid service_id '{service}'"
        )));
    }
    parse_service_call_options(service, action, args)
}

/// Executes `owo <service> <action> [--approval-token <apr_id>] [args...]` against an
/// already-connected `owod.sock` [`RpcClient`].
pub fn execute_dynamic_service_call<S: Read + Write, W: Write>(
    rpc: &mut RpcClient<S>,
    service: &str,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    let parsed = parse_dynamic_service_call(service, action, args)?;
    let result = rpc.dispatch_dynamic_with_approval_token(
        service,
        action,
        parsed.arguments,
        None,
        parsed.approval_token,
    )?;
    write_pretty_json(stdout, &Value::Object(result))
}

/// Executes `owo <service> <action> [--approval-token <apr_id>] [args...]` via a unified
/// [`ControlSession`] with `hub.draining` / restart recovery and `AtMostOnce` non-duplication.
pub fn execute_dynamic_service_call_session<S: Read + Write, W: Write>(
    session: &mut ControlSession<S>,
    service: &str,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    let parsed = parse_dynamic_service_call(service, action, args)?;
    let result = control::dispatch_dynamic(
        session,
        CallerSurface::Cli,
        service,
        action,
        parsed.arguments,
        None,
        parsed.approval_token,
    )?;
    write_pretty_json(stdout, &Value::Object(result))
}

fn run_dynamic_service_call<W: Write>(
    service: &str,
    action: &str,
    args: &[String],
    stdout: &mut W,
) -> Result<(), RpcError> {
    let mut session = ControlSession::connect_default();
    execute_dynamic_service_call_session(&mut session, service, action, args, stdout)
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
    RpcError::Ctl(CtlError::Io {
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
        return Err(RpcError::InvalidArgument(format!(
            "{label} must not be empty"
        )));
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
    validate_safe_rel_path_max(raw, 256, label)
}

/// Validates a normalized relative path up to `max_len` bytes with no traversal or special chars.
pub(crate) fn validate_safe_rel_path_max(
    raw: &str,
    max_len: usize,
    label: &str,
) -> Result<PathBuf, RpcError> {
    if raw.is_empty() || raw.len() > max_len {
        return Err(RpcError::InvalidArgument(format!(
            "{label} '{raw}' must be 1..={max_len} bytes"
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
                return Err(RpcError::Ctl(CtlError::SymlinkRefused(path.to_path_buf())));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_err(format!("stat '{}'", path.display()), err)),
    }
}

/// Ensures no existing intermediate component from `root` down to `target` is a symlink.
pub(crate) fn check_no_symlink_components_under(
    root: &Path,
    target: &Path,
) -> Result<(), RpcError> {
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
                RpcError::Ctl(CtlError::SymlinkRefused(path.to_path_buf()))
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

/// Reads a bounded JSON object from a regular `O_NOFOLLOW` file.
pub(crate) fn read_json_object_bounded(
    path: &Path,
    max_bytes: u64,
    label: &str,
) -> Result<Map<String, Value>, RpcError> {
    reject_traversal(path, label)?;
    let file = open_regular_nofollow(path)?;
    let mut buf = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|err| io_err(format!("read {label} '{}'", path.display()), err))?;
    if buf.len() as u64 > max_bytes {
        return Err(RpcError::Protocol(format!(
            "{label} '{}' exceeds {max_bytes}-byte limit",
            path.display()
        )));
    }
    let parsed: Value = serde_json::from_slice(&buf).map_err(|err| {
        RpcError::InvalidArgument(format!(
            "invalid JSON in {label} '{}': {err}",
            path.display()
        ))
    })?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(RpcError::InvalidArgument(format!(
            "{label} '{}' must be a JSON object",
            path.display()
        ))),
    }
}

/// Fsyncs a directory via `O_NOFOLLOW` FD after atomic renames or sidecar unlinks.
pub(crate) fn fsync_dir(dir: &Path) -> Result<(), RpcError> {
    let dir_fd = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(dir)
        .map_err(|err| {
            if err.raw_os_error() == Some(ELOOP_ERRNO) {
                RpcError::Ctl(CtlError::SymlinkRefused(dir.to_path_buf()))
            } else {
                io_err(format!("open dir for fsync '{}'", dir.display()), err)
            }
        })?;
    let meta = dir_fd
        .metadata()
        .map_err(|err| io_err(format!("fstat dir '{}'", dir.display()), err))?;
    if !meta.is_dir() {
        return Err(RpcError::InvalidArgument(format!(
            "'{}' is not a directory",
            dir.display()
        )));
    }
    dir_fd
        .sync_all()
        .map_err(|err| io_err(format!("fsync dir '{}'", dir.display()), err))
}

/// Creates `dir` (recursively) at `0700` if missing, refusing symlinks, failing closed on wrong
/// owner UID or group/world-writable modes (`mode & 0o022 != 0`), and tightening safe drifted
/// read/exec-excessive perms to `0700`.
pub(crate) fn ensure_dir_0700(dir: &Path) -> Result<(), RpcError> {
    ensure_dir_internal(dir, true)
}

/// Creates an external directory (`~/Library/LaunchAgents`, `--out`) at `0700` only if absent,
/// refusing symlinks without `chmod`ing an already-existing system or user directory.
pub(crate) fn ensure_external_dir(dir: &Path) -> Result<(), RpcError> {
    ensure_dir_internal(dir, false)
}

fn ensure_dir_internal(dir: &Path, tighten_existing: bool) -> Result<(), RpcError> {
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
    if tighten_existing {
        let dir_fd = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW)
            .open(dir)
            .map_err(|err| {
                if err.raw_os_error() == Some(ELOOP_ERRNO) {
                    RpcError::Ctl(CtlError::SymlinkRefused(dir.to_path_buf()))
                } else {
                    io_err(format!("open dir '{}'", dir.display()), err)
                }
            })?;
        let fd_meta = dir_fd
            .metadata()
            .map_err(|err| io_err(format!("fstat dir '{}'", dir.display()), err))?;
        if !fd_meta.is_dir() {
            return Err(RpcError::InvalidArgument(format!(
                "'{}' ceased to be a directory before permission check",
                dir.display()
            )));
        }
        let expected_uid = owo_ctl::transport::current_euid();
        let uid = fd_meta.uid();
        let mode = fd_meta.permissions().mode() & 0o777;
        if uid != expected_uid {
            return Err(RpcError::Ctl(CtlError::InsecurePermissions {
                path: dir.to_path_buf(),
                mode,
                uid,
                expected_uid,
                reason: "directory is not owned by the current effective user".into(),
            }));
        }
        if (mode & 0o022) != 0 {
            return Err(RpcError::Ctl(CtlError::InsecurePermissions {
                path: dir.to_path_buf(),
                mode,
                uid,
                expected_uid,
                reason: format!(
                    "refusing group/world-writable directory (mode {mode:04o}, possible tampering); inspect contents and run `chmod 0700 '{}'` or remove it manually",
                    dir.display()
                ),
            }));
        }
        if mode != 0o700 {
            dir_fd
                .set_permissions(fs::Permissions::from_mode(0o700))
                .map_err(|err| io_err(format!("chmod 0700 '{}'", dir.display()), err))?;
        }
    }
    Ok(())
}

/// Hardens an existing regular file to `0600` via `O_NOFOLLOW` FD (immune to symlink races),
/// failing closed on wrong owner UID or group/world-writable modes (`mode & 0o022 != 0`).
pub(crate) fn harden_regular_file_0600(path: &Path) -> Result<(), RpcError> {
    let file = open_regular_nofollow(path)?;
    let meta = file
        .metadata()
        .map_err(|err| io_err(format!("fstat '{}'", path.display()), err))?;
    let expected_uid = owo_ctl::transport::current_euid();
    let uid = meta.uid();
    let mode = meta.permissions().mode() & 0o777;
    if uid != expected_uid {
        return Err(RpcError::Ctl(CtlError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: "file is not owned by the current effective user".into(),
        }));
    }
    if (mode & 0o022) != 0 {
        return Err(RpcError::Ctl(CtlError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
            uid,
            expected_uid,
            reason: format!(
                "refusing group/world-writable file (mode {mode:04o}, possible tampering); inspect contents and run `chmod 0600 '{}'` or remove it manually",
                path.display()
            ),
        }));
    }
    if mode != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|err| io_err(format!("chmod 0600 '{}'", path.display()), err))?;
    }
    Ok(())
}

/// Returns `true` when `socket_path` exists (non-symlink) and accepts a Unix stream connection.
pub(crate) fn is_socket_actively_listening(socket_path: &Path) -> bool {
    matches!(check_not_symlink(socket_path), Ok(Some(_)))
        && UnixStream::connect(socket_path).is_ok()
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

/// RAII cleanup guard removing an uncommitted temp file or staging directory on error.
pub(crate) struct TempPathGuard {
    path: PathBuf,
    is_dir: bool,
    armed: bool,
}

impl TempPathGuard {
    pub(crate) fn file(path: PathBuf) -> Self {
        Self {
            path,
            is_dir: false,
            armed: true,
        }
    }

    pub(crate) fn dir(path: PathBuf) -> Self {
        Self {
            path,
            is_dir: true,
            armed: true,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if self.armed {
            if self.is_dir {
                let _ = fs::remove_dir_all(&self.path);
            } else {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Shared atomic `0600` file staging, pre-rename hook, `rename`, and parent directory `fsync`.
pub(crate) fn stage_and_commit_0600<T, W, B>(
    dest: &Path,
    tag: &str,
    enforce_parent_0700: bool,
    write_fn: W,
    before_rename: B,
) -> Result<T, RpcError>
where
    W: FnOnce(&mut File) -> Result<T, RpcError>,
    B: FnOnce(&Path) -> Result<(), RpcError>,
{
    reject_traversal(dest, "destination file")?;
    if let Some(meta) = check_not_symlink(dest)? {
        if meta.is_dir() {
            return Err(RpcError::InvalidArgument(format!(
                "refusing to overwrite directory '{}' with a file",
                dest.display()
            )));
        }
    }
    let parent = dest.parent().ok_or_else(|| {
        RpcError::InvalidArgument(format!("'{}' has no parent directory", dest.display()))
    })?;
    if enforce_parent_0700 {
        ensure_dir_0700(parent)?;
    } else {
        ensure_external_dir(parent)?;
    }

    let mut tmp = TempPathGuard::file(unique_tmp_path(dest, tag));
    let outcome = {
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
        let res = write_fn(&mut writer)?;
        writer
            .sync_all()
            .map_err(|err| io_err(format!("fsync '{}'", tmp.path().display()), err))?;
        res
    };

    before_rename(tmp.path())?;

    fs::rename(tmp.path(), dest).map_err(|err| {
        io_err(
            format!("rename '{}' -> '{}'", tmp.path().display(), dest.display()),
            err,
        )
    })?;
    tmp.disarm();
    fsync_dir(parent)?;
    Ok(outcome)
}

/// Atomically writes `bytes` to `dest` with `0600` perms and `0700` parent enforcement.
pub(crate) fn write_atomic_0600(dest: &Path, bytes: &[u8], tag: &str) -> Result<(), RpcError> {
    stage_and_commit_0600(
        dest,
        tag,
        true,
        |file| {
            file.write_all(bytes)
                .map_err(|err| io_err(format!("write '{}'", dest.display()), err))
        },
        |_| Ok(()),
    )
}

/// Atomically writes `bytes` to `dest` at `0600` without mutating an existing external parent's mode.
pub(crate) fn write_atomic_0600_external(
    dest: &Path,
    bytes: &[u8],
    tag: &str,
) -> Result<(), RpcError> {
    stage_and_commit_0600(
        dest,
        tag,
        false,
        |file| {
            file.write_all(bytes)
                .map_err(|err| io_err(format!("write '{}'", dest.display()), err))
        },
        |_| Ok(()),
    )
}

/// Atomically copies regular file `src` to `dest` with `0600` permissions (`O_NOFOLLOW` on both).
pub(crate) fn copy_atomic_0600(
    src: &Path,
    dest: &Path,
    tag: &str,
    enforce_parent_0700: bool,
) -> Result<u64, RpcError> {
    reject_traversal(src, "source file")?;
    let mut reader = open_regular_nofollow(src)?;
    stage_and_commit_0600(
        dest,
        tag,
        enforce_parent_0700,
        |writer| {
            io::copy(&mut reader, writer).map_err(|err| {
                io_err(
                    format!("copy '{}' -> '{}'", src.display(), dest.display()),
                    err,
                )
            })
        },
        |_| Ok(()),
    )
}

/// Removes stale SQLite `-wal` and `-shm` sidecar files for `db_path`, refusing symlinks.
/// Returns `true` if any sidecar was removed.
pub(crate) fn remove_sqlite_sidecars(db_path: &Path) -> Result<bool, RpcError> {
    let mut removed = false;
    for suffix in ["-wal", "-shm"] {
        let sidecar = append_suffix(db_path, suffix);
        if check_not_symlink(&sidecar)?.is_some() {
            fs::remove_file(&sidecar)
                .map_err(|err| io_err(format!("remove stale '{}'", sidecar.display()), err))?;
            removed = true;
        }
    }
    if removed {
        if let Some(parent) = db_path.parent() {
            fsync_dir(parent)?;
        }
    }
    Ok(removed)
}
