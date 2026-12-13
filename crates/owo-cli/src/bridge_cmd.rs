//! `owo bridge-stdio` subcommand wiring for `ssh <host> owo bridge-stdio`.
//!
//! Preserves zero `rusqlite` dependency in `owo-cli` while enforcing local `owod.sock`
//! `audit_token_t` + Apple Developer ID `Team-ID` peer authentication, `scm_rights` stripping,
//! `inband` + `stream.credit` backpressure, and `origin_host` / `hop_count <= 1` loop prevention.

use std::io::{self, Read, Write};
use std::path::PathBuf;

use owo_ctl::resolve_socket_path;
use owo_ssh_bridge::{
    connect_authenticated_owod, default_local_host_id, run_sequential_bridge,
    run_stdio_bridge_on_socket, BridgeAuthConfig, BridgeConfig, BridgeError,
    DEFAULT_CONNECT_TIMEOUT,
};

use crate::rpc_client::RpcError;
use crate::write_line;

/// Environment variable allowing a host to enforce a default Apple Developer ID Team ID on
/// `owo bridge-stdio` connections to local `owod.sock`.
pub const ENV_BRIDGE_REQUIRED_TEAM_ID: &str = "OWO_BRIDGE_REQUIRED_TEAM_ID";

const BRIDGE_STDIO_USAGE: &str = "\
owo bridge-stdio — signed Zone B2 stdio peer-OwO bridge endpoint

Usage:
  ssh <host> owo bridge-stdio [options]

Options:
  --host-id <id>                Concrete non-reserved host_id for this machine (not 'local'/'all')
  --peer-host-id <id>           Optional concrete remote peer host_id on the far end of stdio
  --socket <path>               Explicit local owod.sock path (default: resolved owod.sock)
  --require-team-id <team_id>   Enforce Apple Developer ID Team-ID on local owod.sock peer auth
  --verify-code-signing         Enforce macOS Security.framework code-signing on local owod.sock
  --initial-credit-bytes <N>    Initial stream.credit window in bytes (1..=4194304)
  --max-frame-bytes <N>         Maximum wire frame size in bytes (4096..=262144)
  --help, -h                    Show this help message";

/// Parsed action for `owo bridge-stdio`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeStdioAction {
    Help,
    Run {
        socket: Option<PathBuf>,
        config: BridgeConfig,
    },
}

/// Pure, testable argument parser for `owo bridge-stdio`.
pub fn parse_bridge_stdio_args(
    args: &[String],
    env_required_team_id: Option<&str>,
) -> Result<BridgeStdioAction, RpcError> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(BridgeStdioAction::Help);
    }

    let mut host_id: Option<String> = None;
    let mut peer_host_id: Option<String> = None;
    let mut socket: Option<PathBuf> = None;
    let mut require_team_id: Option<String> = env_required_team_id
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut verify_code_signing = false;
    let mut initial_credit_bytes: Option<u64> = None;
    let mut max_frame_bytes: Option<usize> = None;

    let mut idx = 0;
    while idx < args.len() {
        let flag = args[idx].as_str();
        match flag {
            "--verify-code-signing" => {
                verify_code_signing = true;
                idx += 1;
            }
            "--host-id"
            | "--peer-host-id"
            | "--socket"
            | "--require-team-id"
            | "--initial-credit-bytes"
            | "--max-frame-bytes" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err(RpcError::InvalidArgument(format!(
                        "missing value for {flag} (run `owo bridge-stdio --help`)"
                    )));
                };
                match flag {
                    "--host-id" => host_id = Some(val.clone()),
                    "--peer-host-id" => peer_host_id = Some(val.clone()),
                    "--socket" => socket = Some(PathBuf::from(val)),
                    "--require-team-id" => require_team_id = Some(val.clone()),
                    "--initial-credit-bytes" => {
                        let parsed = val.parse::<u64>().map_err(|err| {
                            RpcError::InvalidArgument(format!(
                                "invalid --initial-credit-bytes '{val}': {err}"
                            ))
                        })?;
                        initial_credit_bytes = Some(parsed);
                    }
                    "--max-frame-bytes" => {
                        let parsed = val.parse::<usize>().map_err(|err| {
                            RpcError::InvalidArgument(format!(
                                "invalid --max-frame-bytes '{val}': {err}"
                            ))
                        })?;
                        max_frame_bytes = Some(parsed);
                    }
                    _ => {}
                }
                idx += 2;
            }
            other => {
                return Err(RpcError::InvalidArgument(format!(
                    "unknown argument '{other}' for `owo bridge-stdio` (run `owo bridge-stdio --help`)"
                )));
            }
        }
    }

    let resolved_host = host_id.unwrap_or_else(default_local_host_id);
    let mut config = BridgeConfig::new(resolved_host).map_err(map_bridge_error)?;
    if let Some(peer) = peer_host_id {
        config = config.with_peer_host_id(peer).map_err(map_bridge_error)?;
    }

    let auth = match require_team_id {
        Some(team) => BridgeAuthConfig::with_team_id(team).map_err(map_bridge_error)?,
        None => BridgeAuthConfig {
            verify_code_signing,
            required_team_id: None,
            mux_pids: Vec::new(),
            reject_pty_descendants: false,
        },
    };
    config = config.with_auth(auth).map_err(map_bridge_error)?;

    if let Some(credit) = initial_credit_bytes {
        config.initial_credit_bytes = credit;
    }
    if let Some(cap) = max_frame_bytes {
        config.max_frame_bytes = cap;
    }
    config.validate().map_err(map_bridge_error)?;

    Ok(BridgeStdioAction::Run { socket, config })
}

/// Process-level entrypoint for `owo bridge-stdio` using owned `io::stdin()` / `io::stdout()`
/// for full-duplex concurrent SSH piping against the authenticated local `owod.sock`.
pub fn run_bridge_stdio_process(args: &[String]) -> Result<(), RpcError> {
    let env_team = std::env::var(ENV_BRIDGE_REQUIRED_TEAM_ID).ok();
    match parse_bridge_stdio_args(args, env_team.as_deref())? {
        BridgeStdioAction::Help => {
            let mut stdout = io::stdout().lock();
            write_line(&mut stdout, BRIDGE_STDIO_USAGE)
        }
        BridgeStdioAction::Run { socket, config } => {
            let path = match socket {
                Some(p) => p,
                None => resolve_socket_path()?,
            };
            let _ = run_stdio_bridge_on_socket(
                &path,
                DEFAULT_CONNECT_TIMEOUT,
                config,
                io::stdin(),
                io::stdout(),
            )
            .map_err(map_bridge_error)?;
            Ok(())
        }
    }
}

/// Generic `Read`/`Write` entrypoint for `run_cli_with_io` (handles `--help`, argument
/// validation, authenticated `owod.sock` connect, and deterministic sequential stdio framing).
pub fn run_bridge_stdio_with_io<R: Read, W: Write>(
    args: &[String],
    stdin: R,
    stdout: &mut W,
) -> Result<(), RpcError> {
    let env_team = std::env::var(ENV_BRIDGE_REQUIRED_TEAM_ID).ok();
    match parse_bridge_stdio_args(args, env_team.as_deref())? {
        BridgeStdioAction::Help => write_line(stdout, BRIDGE_STDIO_USAGE),
        BridgeStdioAction::Run { socket, config } => {
            let path = match socket {
                Some(p) => p,
                None => resolve_socket_path()?,
            };
            let (stream, _peer) =
                connect_authenticated_owod(&path, DEFAULT_CONNECT_TIMEOUT, &config.auth)
                    .map_err(map_bridge_error)?;
            let _ =
                run_sequential_bridge(config, stream, stdin, stdout).map_err(map_bridge_error)?;
            Ok(())
        }
    }
}

fn map_bridge_error(err: BridgeError) -> RpcError {
    match err {
        BridgeError::InvalidConfig(msg) => RpcError::InvalidArgument(msg),
        BridgeError::Ctl(ctl) => RpcError::Ctl(ctl),
        other => RpcError::Protocol(other.to_string()),
    }
}
