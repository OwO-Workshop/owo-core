//! Signed Zone B2 `libexec/owo-ssh-bridge` binary entrypoint.

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use owo_ctl::resolve_socket_path;
use owo_ssh_bridge::{
    default_local_host_id, run_stdio_bridge_on_socket, spawn_and_run_ssh_bridge, BridgeAuthConfig,
    BridgeConfig, BridgeError, SshBridgeSpec, DEFAULT_CONNECT_TIMEOUT,
};

const USAGE: &str = "\
owo-ssh-bridge — signed Zone B2 stdio peer-OwO bridge

Usage:
  owo-ssh-bridge --stdio [--host-id <id>] [--peer-host-id <id>] [--socket <path>]
                         [--require-team-id <team>] [--verify-code-signing]
                         [--initial-credit-bytes <N>] [--max-frame-bytes <N>]
  owo-ssh-bridge --target <[user@]host> --remote-host-id <id> [--host-id <id>]
                         [--socket <path>] [--remote-binary <owo>]
                         [--require-team-id <team>] [--remote-require-team-id <team>]
                         [--verify-code-signing] [--initial-credit-bytes <N>]
  owo-ssh-bridge --version | --help";

enum CliMode {
    Help,
    Version,
    Stdio {
        socket: Option<PathBuf>,
        config: BridgeConfig,
    },
    SshClient {
        socket: Option<PathBuf>,
        config: BridgeConfig,
        spec: SshBridgeSpec,
    },
}

fn parse_args(args: &[String]) -> Result<CliMode, BridgeError> {
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(CliMode::Help);
    }
    if args.len() == 1 && (args[0] == "--version" || args[0] == "-V") {
        return Ok(CliMode::Version);
    }

    let mut stdio_mode = false;
    let mut ssh_target: Option<String> = None;
    let mut local_host_id: Option<String> = None;
    let mut remote_host_id: Option<String> = None;
    let mut peer_host_id: Option<String> = None;
    let mut socket: Option<PathBuf> = None;
    let mut remote_binary = "owo".to_owned();
    let mut local_team_id: Option<String> = None;
    let mut remote_team_id: Option<String> = None;
    let mut verify_code_signing = false;
    let mut initial_credit_bytes: Option<u64> = None;
    let mut max_frame_bytes: Option<usize> = None;

    let mut idx = 0;
    while idx < args.len() {
        let flag = args[idx].as_str();
        match flag {
            "--stdio" => {
                stdio_mode = true;
                idx += 1;
            }
            "--verify-code-signing" => {
                verify_code_signing = true;
                idx += 1;
            }
            "--target"
            | "--host-id"
            | "--remote-host-id"
            | "--peer-host-id"
            | "--socket"
            | "--remote-binary"
            | "--require-team-id"
            | "--remote-require-team-id"
            | "--initial-credit-bytes"
            | "--max-frame-bytes" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err(BridgeError::InvalidConfig(format!(
                        "missing value for {flag}"
                    )));
                };
                match flag {
                    "--target" => ssh_target = Some(val.clone()),
                    "--host-id" => local_host_id = Some(val.clone()),
                    "--remote-host-id" => remote_host_id = Some(val.clone()),
                    "--peer-host-id" => peer_host_id = Some(val.clone()),
                    "--socket" => socket = Some(PathBuf::from(val)),
                    "--remote-binary" => remote_binary = val.clone(),
                    "--require-team-id" => local_team_id = Some(val.clone()),
                    "--remote-require-team-id" => remote_team_id = Some(val.clone()),
                    "--initial-credit-bytes" => {
                        let parsed = val.parse::<u64>().map_err(|err| {
                            BridgeError::InvalidConfig(format!(
                                "invalid --initial-credit-bytes '{val}': {err}"
                            ))
                        })?;
                        initial_credit_bytes = Some(parsed);
                    }
                    "--max-frame-bytes" => {
                        let parsed = val.parse::<usize>().map_err(|err| {
                            BridgeError::InvalidConfig(format!(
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
                return Err(BridgeError::InvalidConfig(format!(
                    "unknown argument '{other}' (run with --help)"
                )));
            }
        }
    }

    let host_id = local_host_id.unwrap_or_else(default_local_host_id);
    let mut config = BridgeConfig::new(host_id.clone())?;
    let auth = match local_team_id {
        Some(team) => BridgeAuthConfig::with_team_id(team)?,
        None => BridgeAuthConfig {
            verify_code_signing,
            required_team_id: None,
            mux_pids: Vec::new(),
            reject_pty_descendants: false,
        },
    };
    config = config.with_auth(auth)?;
    if let Some(credit) = initial_credit_bytes {
        config.initial_credit_bytes = credit;
    }
    if let Some(cap) = max_frame_bytes {
        config.max_frame_bytes = cap;
    }

    if stdio_mode && ssh_target.is_some() {
        return Err(BridgeError::InvalidConfig(
            "--stdio and --target are mutually exclusive".into(),
        ));
    }

    if stdio_mode {
        if let Some(peer) = peer_host_id {
            config = config.with_peer_host_id(peer)?;
        }
        config.validate()?;
        return Ok(CliMode::Stdio { socket, config });
    }

    let Some(target) = ssh_target else {
        return Err(BridgeError::InvalidConfig(
            "expected either --stdio or --target <[user@]host>".into(),
        ));
    };
    let Some(remote_id) = remote_host_id else {
        return Err(BridgeError::InvalidConfig(
            "--target requires --remote-host-id <id>".into(),
        ));
    };
    config = config.with_peer_host_id(remote_id.clone())?;
    config.validate()?;

    let mut spec = SshBridgeSpec::new(target, host_id, remote_id)?;
    spec.remote_binary = remote_binary;
    spec.remote_team_id = remote_team_id;
    spec.remote_verify_code_signing = verify_code_signing;
    spec.initial_credit_bytes = initial_credit_bytes;
    spec.validate()?;

    Ok(CliMode::SshClient {
        socket,
        config,
        spec,
    })
}

fn run(args: &[String]) -> Result<(), BridgeError> {
    match parse_args(args)? {
        CliMode::Help => {
            println!("{USAGE}");
            Ok(())
        }
        CliMode::Version => {
            println!(
                "owo-ssh-bridge {} (protocol {})",
                env!("CARGO_PKG_VERSION"),
                owo_ctl::PROTOCOL_VERSION
            );
            Ok(())
        }
        CliMode::Stdio { socket, config } => {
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
            )?;
            Ok(())
        }
        CliMode::SshClient {
            socket,
            config,
            spec,
        } => {
            let path = match socket {
                Some(p) => p,
                None => resolve_socket_path()?,
            };
            let _ = spawn_and_run_ssh_bridge(&path, DEFAULT_CONNECT_TIMEOUT, config, &spec)?;
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!(
                "Error: SSH bridge failed.\nCause: {err}\nFix: Verify local/remote `owod.sock` permissions, Team-ID signing policy, and host arguments."
            );
            ExitCode::FAILURE
        }
    }
}
