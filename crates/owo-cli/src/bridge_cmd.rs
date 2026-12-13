//! `owo bridge-stdio` subcommand wiring for `ssh <host> owo bridge-stdio`.
//!
//! Preserves zero `rusqlite` dependency in `owo-cli` while enforcing local `owod.sock`
//! `audit_token_t` + Apple Developer ID `Team-ID` peer authentication, `scm_rights` stripping,
//! `inband` + `stream.credit` backpressure, and `origin_host` / `hop_count <= 1` loop prevention.

use std::io::{self, Write};

use owo_ctl::resolve_socket_path;
use owo_ssh_bridge::{
    parse_stdio_cli_args, read_required_team_id_env, run_stdio_bridge_on_socket, BridgeError,
    ProcessStdoutWriter, StdioCliAction, DEFAULT_CONNECT_TIMEOUT,
};

pub use owo_ssh_bridge::{StdioCliAction as BridgeStdioAction, ENV_BRIDGE_REQUIRED_TEAM_ID};

use crate::rpc_client::RpcError;
use crate::write_line;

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

/// Pure, testable argument parser for `owo bridge-stdio` backed by `owo_ssh_bridge`.
pub fn parse_bridge_stdio_args(
    args: &[String],
    env_required_team_id: Option<&str>,
) -> Result<BridgeStdioAction, RpcError> {
    parse_stdio_cli_args(args, env_required_team_id).map_err(map_bridge_error)
}

/// Process-level entrypoint for `owo bridge-stdio` using owned `io::stdin()` and
/// [`ProcessStdoutWriter`] for full-duplex concurrent SSH piping against `owod.sock`.
pub fn run_bridge_stdio_process(args: &[String]) -> Result<(), RpcError> {
    let env_team = read_required_team_id_env().map_err(map_bridge_error)?;
    match parse_bridge_stdio_args(args, env_team.as_deref())? {
        StdioCliAction::Help => {
            let mut stdout = io::stdout().lock();
            write_line(&mut stdout, BRIDGE_STDIO_USAGE)
        }
        StdioCliAction::Run { socket, config } => {
            let path = match socket {
                Some(p) => p,
                None => resolve_socket_path()?,
            };
            let _ = run_stdio_bridge_on_socket(
                &path,
                DEFAULT_CONNECT_TIMEOUT,
                config,
                io::stdin(),
                ProcessStdoutWriter::default(),
            )
            .map_err(map_bridge_error)?;
            Ok(())
        }
    }
}

/// Handles `owo bridge-stdio` when called through `run_cli_with_io` (`--help` and fail-closed
/// arg validation; live full-duplex stdio bridging runs via [`run_bridge_stdio_process`]).
pub fn run_bridge_stdio_with_io<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let env_team = read_required_team_id_env().map_err(map_bridge_error)?;
    match parse_bridge_stdio_args(args, env_team.as_deref())? {
        StdioCliAction::Help => write_line(stdout, BRIDGE_STDIO_USAGE),
        StdioCliAction::Run { .. } => Err(RpcError::InvalidArgument(
            "`owo bridge-stdio` requires full-duplex process stdio (invoke the `owo` binary directly)"
                .to_owned(),
        )),
    }
}

fn map_bridge_error(err: BridgeError) -> RpcError {
    match err {
        BridgeError::InvalidConfig(msg) => RpcError::InvalidArgument(msg),
        BridgeError::Ctl(ctl) => RpcError::Ctl(ctl),
        other => RpcError::Protocol(other.to_string()),
    }
}
