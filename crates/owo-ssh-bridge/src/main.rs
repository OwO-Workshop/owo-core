//! Signed Zone B2 `libexec/owo-ssh-bridge` binary entrypoint.

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use owo_ctl::resolve_socket_path;
use owo_ssh_bridge::{
    parse_stdio_cli_args, read_required_team_id_env, run_stdio_bridge_on_socket,
    spawn_and_run_ssh_bridge, BridgeError, ProcessStdoutWriter, SshBridgeSpec, StdioCliAction,
    DEFAULT_CONNECT_TIMEOUT,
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
                         [--max-frame-bytes <N>]
  owo-ssh-bridge --version | --help";

enum CliMode {
    Help,
    Version,
    Stdio {
        socket: Option<PathBuf>,
        config: owo_ssh_bridge::BridgeConfig,
    },
    SshClient {
        socket: Option<PathBuf>,
        config: owo_ssh_bridge::BridgeConfig,
        spec: SshBridgeSpec,
    },
}

fn parse_args(args: &[String], env_required_team_id: Option<&str>) -> Result<CliMode, BridgeError> {
    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(CliMode::Help);
    }
    if args.len() == 1 && (args[0] == "--version" || args[0] == "-V") {
        return Ok(CliMode::Version);
    }

    let mut stdio_mode = false;
    let mut ssh_target: Option<String> = None;
    let mut remote_host_id: Option<String> = None;
    let mut remote_binary = "owo".to_owned();
    let mut remote_team_id: Option<String> = None;
    let mut shared_args: Vec<String> = Vec::with_capacity(args.len());

    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--stdio" => {
                stdio_mode = true;
                idx += 1;
            }
            flag @ ("--target"
            | "--remote-host-id"
            | "--remote-binary"
            | "--remote-require-team-id") => {
                let Some(val) = args.get(idx + 1) else {
                    return Err(BridgeError::InvalidConfig(format!(
                        "missing value for {flag}"
                    )));
                };
                match flag {
                    "--target" => ssh_target = Some(val.clone()),
                    "--remote-host-id" => remote_host_id = Some(val.clone()),
                    "--remote-binary" => remote_binary = val.clone(),
                    "--remote-require-team-id" => remote_team_id = Some(val.clone()),
                    _ => {}
                }
                idx += 2;
            }
            _ => {
                shared_args.push(args[idx].clone());
                idx += 1;
            }
        }
    }

    if stdio_mode && ssh_target.is_some() {
        return Err(BridgeError::InvalidConfig(
            "--stdio and --target are mutually exclusive".into(),
        ));
    }

    let (socket, mut config) = match parse_stdio_cli_args(&shared_args, env_required_team_id)? {
        StdioCliAction::Help => return Ok(CliMode::Help),
        StdioCliAction::Run { socket, config } => (socket, config),
    };

    if stdio_mode {
        if remote_host_id.is_some() || remote_team_id.is_some() {
            return Err(BridgeError::InvalidConfig(
                "--remote-host-id and --remote-require-team-id are only valid with --target".into(),
            ));
        }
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

    let mut spec = SshBridgeSpec::new(target, config.local_host_id.clone(), remote_id)?;
    spec.remote_binary = remote_binary;
    spec.remote_team_id = remote_team_id.or_else(|| config.auth.required_team_id.clone());
    spec.remote_verify_code_signing = config.auth.enforces_code_signing();
    spec.initial_credit_bytes = Some(config.initial_credit_bytes);
    spec.max_frame_bytes = Some(config.max_frame_bytes);
    spec.validate()?;

    Ok(CliMode::SshClient {
        socket,
        config,
        spec,
    })
}

fn run(args: &[String]) -> Result<(), BridgeError> {
    let env_team = read_required_team_id_env()?;
    match parse_args(args, env_team.as_deref())? {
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
                ProcessStdoutWriter::default(),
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
