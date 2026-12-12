//! Thin `owo` CLI library over `owod.sock` (zero `rusqlite` dependency).
//!
//! Modules:
//! - [`rpc_client`]: thin `AF_UNIX` `owo-ctl` v2 wrapper (`service.discover`, `service.call`,
//!   dynamic dispatch, and plugin opt-in config helpers).
//! - [`capture`]: capability-driven `owo capture <svc|all>` discovery & invocation.
//! - [`mcp`]: sanitized stdio MCP server (`owo mcp`) with third-party plugin gating.

pub mod capture;
pub mod mcp;
pub mod rpc_client;

use std::io::{BufRead, Write};

use owo_ctl::is_valid_service_id;
use serde_json::{Value, json};

use crate::capture::{execute_capture, parse_capture_options};
use crate::mcp::{McpServer, is_third_party_plugin};
use crate::rpc_client::{RpcClient, RpcError, parse_cli_arguments, validate_plugin_id};

/// Local bootstrap commands allowed before dialing `owod.sock` (`#15` extends with `"rollback"`).
pub const LOCAL_BOOTSTRAP_COMMANDS: &[&str] = &["daemon", "doctor", "update", "mcp"];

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
  owo <daemon|doctor|update> [...]      Local bootstrap lifecycle commands";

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
    if command == "mcp" {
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
        return server.serve_stdio(stdin, stdout);
    }

    write_line(
        stdout,
        &format!("owo: local bootstrap command '{command}' (handled by lifecycle module)"),
    )?;
    Ok(())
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
        .map_err(|source| {
            RpcError::Ctl(owo_ctl::CtlError::Io {
                context: "write CLI output".to_owned(),
                source,
            })
        })
}
