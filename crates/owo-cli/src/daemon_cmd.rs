//! macOS LaunchAgent lifecycle management (`owo daemon <install|start|stop|restart|status>`).
//!
//! Uses injectable [`DaemonEnv`] and [`LaunchctlRunner`] seams so unit and integration tests
//! execute deterministically without touching the user's live `~/Library/LaunchAgents`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use owo_ctl::resolve_socket_path;
use serde_json::{Value, json};

use crate::rpc_client::RpcError;
use crate::{
    check_not_symlink, ensure_external_dir, io_err, reject_traversal, resolve_owo_home,
    write_atomic_0600_external, write_pretty_json,
};

/// Canonical `launchd` LaunchAgent label for `owod`.
pub const OWOD_LAUNCHD_LABEL: &str = "dev.owo.owod";

/// Legacy v1 `launchd` LaunchAgent label cleaned up automatically on `owo daemon install`.
pub const LEGACY_CONTROL_UI_LABEL: &str = "dev.owo.control-ui";

/// Parsed subcommand for `owo daemon`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonAction {
    Install { dry_run: bool },
    Start,
    Stop,
    Restart,
    Status,
}

/// Environment and paths governing LaunchAgent installation and control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonEnv {
    pub owo_home: PathBuf,
    pub plist_dir: PathBuf,
    pub uid: u32,
    pub owod_bin: PathBuf,
    pub socket_path: PathBuf,
    pub label: String,
}

impl DaemonEnv {
    /// Resolves the live macOS user LaunchAgent environment from `$OWO_HOME` and `$HOME`.
    pub fn from_system_env() -> Result<Self, RpcError> {
        let owo_home = resolve_owo_home()?;
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                RpcError::InvalidArgument("HOME is unset or empty in environment".to_owned())
            })?;
        reject_traversal(&home, "HOME")?;

        let plist_dir = home.join("Library").join("LaunchAgents");
        let socket_path = resolve_socket_path()?;
        let owod_bin = resolve_default_owod_bin(&owo_home);
        let uid = resolve_current_uid()?;

        Ok(Self {
            owo_home,
            plist_dir,
            uid,
            owod_bin,
            socket_path,
            label: OWOD_LAUNCHD_LABEL.to_owned(),
        })
    }

    /// Returns the plist path for this daemon's label (`<plist_dir>/<label>.plist`).
    #[must_use]
    pub fn plist_path(&self) -> PathBuf {
        self.plist_dir.join(format!("{}.plist", self.label))
    }

    /// Returns the legacy v1 control-ui plist path (`<plist_dir>/dev.owo.control-ui.plist`).
    #[must_use]
    pub fn legacy_control_ui_plist_path(&self) -> PathBuf {
        self.plist_dir
            .join(format!("{LEGACY_CONTROL_UI_LABEL}.plist"))
    }

    /// Returns the macOS `launchctl` GUI domain (`gui/<uid>`).
    #[must_use]
    pub fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    /// Returns the macOS `launchctl` service target (`gui/<uid>/<label>`).
    #[must_use]
    pub fn service_target(&self) -> String {
        format!("gui/{}/{}", self.uid, self.label)
    }
}

/// Captured output of a `launchctl` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    /// Returns `true` when the command exited with code `0`.
    #[must_use]
    pub const fn success(&self) -> bool {
        self.exit_code == 0
    }
}

/// Injectable `launchctl` runner seam for deterministic testing.
pub trait LaunchctlRunner {
    fn run(&mut self, args: &[String]) -> Result<CommandOutput, RpcError>;
}

/// Production `launchctl` runner invoking `/bin/launchctl`.
#[derive(Debug, Default)]
pub struct SystemLaunchctlRunner;

impl LaunchctlRunner for SystemLaunchctlRunner {
    fn run(&mut self, args: &[String]) -> Result<CommandOutput, RpcError> {
        let output = Command::new("/bin/launchctl")
            .args(args)
            .output()
            .map_err(|err| io_err("execute /bin/launchctl", err))?;
        Ok(CommandOutput {
            exit_code: output.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// Structured outcome returned by [`execute_daemon`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonReport {
    pub action: String,
    pub label: String,
    pub plist_path: PathBuf,
    pub dry_run: bool,
    pub plist_installed: bool,
    pub loaded: Option<bool>,
    pub legacy_removed: bool,
    pub socket_present: bool,
    pub commands_run: Vec<Vec<String>>,
    pub detail: String,
}

impl DaemonReport {
    /// Serializes this report to structured JSON for CLI output.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        json!({
            "action": self.action,
            "label": self.label,
            "plist_path": self.plist_path.display().to_string(),
            "dry_run": self.dry_run,
            "plist_installed": self.plist_installed,
            "loaded": self.loaded,
            "legacy_removed": self.legacy_removed,
            "socket_present": self.socket_present,
            "commands_run": self.commands_run,
            "detail": self.detail,
        })
    }
}

/// Parses `owo daemon <install|start|stop|restart|status>` CLI arguments.
pub fn parse_daemon_args(args: &[String]) -> Result<DaemonAction, RpcError> {
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    match borrowed.as_slice() {
        ["install"] => Ok(DaemonAction::Install { dry_run: false }),
        ["install", "--dry-run"] => Ok(DaemonAction::Install { dry_run: true }),
        ["start"] => Ok(DaemonAction::Start),
        ["stop"] => Ok(DaemonAction::Stop),
        ["restart"] => Ok(DaemonAction::Restart),
        ["status"] => Ok(DaemonAction::Status),
        [] => Err(RpcError::InvalidArgument(
            "usage: owo daemon <install [--dry-run]|start|stop|restart|status>".to_owned(),
        )),
        other => Err(RpcError::InvalidArgument(format!(
            "invalid daemon arguments '{}' (expected install [--dry-run], start, stop, restart, or status)",
            other.join(" ")
        ))),
    }
}

/// Renders the canonical macOS LaunchAgent plist XML for `owod serve --socket <sock>`.
///
/// Emits `ProgramArguments` matching `crates/owod/src/main.rs::parse_args` (`serve --socket`)
/// and omits a pre-bound `Sockets` stanza because `owod` binds `owod.sock` directly unless an
/// explicit `--launchd-fd <N>` is passed.
pub fn render_owod_plist(env: &DaemonEnv) -> Result<String, RpcError> {
    validate_label(&env.label)?;
    reject_traversal(&env.owo_home, "OWO_HOME")?;
    reject_traversal(&env.owod_bin, "owod binary path")?;
    reject_traversal(&env.socket_path, "owod socket path")?;

    let label = xml_escape(&env.label);
    let bin = xml_escape(&env.owod_bin.display().to_string());
    let sock = xml_escape(&env.socket_path.display().to_string());
    let owo_home = xml_escape(&env.owo_home.display().to_string());

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>serve</string>
    <string>--socket</string>
    <string>{sock}</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>OWO_HOME</key>
    <string>{owo_home}</string>
  </dict>
  <key>KeepAlive</key>
  <true/>
  <key>RunAtLoad</key>
  <true/>
  <key>ProcessType</key>
  <string>Background</string>
</dict>
</plist>
"#
    ))
}

/// Executes a LaunchAgent lifecycle action against `env` using `runner`.
pub fn execute_daemon(
    action: &DaemonAction,
    env: &DaemonEnv,
    runner: &mut dyn LaunchctlRunner,
) -> Result<DaemonReport, RpcError> {
    validate_label(&env.label)?;
    reject_traversal(&env.plist_dir, "LaunchAgents directory")?;
    let _ = check_not_symlink(&env.plist_dir)?;

    let plist_path = env.plist_path();
    let socket_present = check_not_symlink(&env.socket_path)?.is_some();
    let mut commands_run = Vec::new();

    match *action {
        DaemonAction::Install { dry_run } => {
            let xml = render_owod_plist(env)?;
            let legacy_path = env.legacy_control_ui_plist_path();
            let legacy_exists = check_not_symlink(&legacy_path)?.is_some();
            let mut legacy_removed = false;

            if !dry_run {
                ensure_external_dir(&env.plist_dir)?;
                // Write the canonical plist first so a write failure never orphans the legacy one.
                write_atomic_0600_external(&plist_path, xml.as_bytes(), "plist")?;
                if legacy_exists {
                    let bootout_args = vec![
                        "bootout".to_owned(),
                        format!("gui/{}/{LEGACY_CONTROL_UI_LABEL}", env.uid),
                    ];
                    let _ = invoke(runner, &bootout_args, &mut commands_run)?;
                    fs::remove_file(&legacy_path).map_err(|err| {
                        io_err(
                            format!("remove legacy plist '{}'", legacy_path.display()),
                            err,
                        )
                    })?;
                    legacy_removed = true;
                }
            }

            let plist_installed = check_not_symlink(&plist_path)?.is_some();
            Ok(DaemonReport {
                action: "install".to_owned(),
                label: env.label.clone(),
                plist_path,
                dry_run,
                plist_installed,
                loaded: None,
                legacy_removed,
                socket_present,
                commands_run,
                detail: if dry_run {
                    "rendered LaunchAgent plist (dry-run; no files written)".to_owned()
                } else {
                    "installed LaunchAgent plist at 0600".to_owned()
                },
            })
        }
        DaemonAction::Start => {
            if check_not_symlink(&plist_path)?.is_none() {
                return Err(RpcError::InvalidArgument(format!(
                    "LaunchAgent plist '{}' is not installed (run `owo daemon install` first)",
                    plist_path.display()
                )));
            }
            let args = vec![
                "bootstrap".to_owned(),
                env.domain(),
                plist_path.display().to_string(),
            ];
            let out = invoke(runner, &args, &mut commands_run)?;
            if !out.success() {
                // If already bootstrapped, kickstart the existing service cleanly.
                let kick_args = vec!["kickstart".to_owned(), "-k".to_owned(), env.service_target()];
                let kick_out = invoke(runner, &kick_args, &mut commands_run)?;
                if !kick_out.success() {
                    return Err(RpcError::Protocol(format!(
                        "launchctl bootstrap failed ({}) and kickstart failed ({}): {}",
                        out.exit_code,
                        kick_out.exit_code,
                        kick_out.stderr.trim()
                    )));
                }
            }
            Ok(DaemonReport {
                action: "start".to_owned(),
                label: env.label.clone(),
                plist_path,
                dry_run: false,
                plist_installed: true,
                loaded: Some(true),
                legacy_removed: false,
                socket_present,
                commands_run,
                detail: "daemon started via launchctl".to_owned(),
            })
        }
        DaemonAction::Stop => {
            let args = vec!["bootout".to_owned(), env.service_target()];
            let out = invoke(runner, &args, &mut commands_run)?;
            let detail = if out.success() {
                "daemon stopped via launchctl bootout".to_owned()
            } else if is_launchd_not_loaded(&out) {
                "daemon was already stopped".to_owned()
            } else {
                return Err(RpcError::Protocol(format!(
                    "launchctl bootout failed (exit {}): {}",
                    out.exit_code,
                    out.stderr.trim()
                )));
            };
            Ok(DaemonReport {
                action: "stop".to_owned(),
                label: env.label.clone(),
                plist_path: plist_path.clone(),
                dry_run: false,
                plist_installed: check_not_symlink(&plist_path)?.is_some(),
                loaded: Some(false),
                legacy_removed: false,
                socket_present,
                commands_run,
                detail,
            })
        }
        DaemonAction::Restart => {
            let kick_args = vec!["kickstart".to_owned(), "-k".to_owned(), env.service_target()];
            let out = invoke(runner, &kick_args, &mut commands_run)?;
            if !out.success() {
                if check_not_symlink(&plist_path)?.is_none() {
                    return Err(RpcError::Protocol(format!(
                        "launchctl kickstart failed ({}) and plist '{}' is missing",
                        out.exit_code,
                        plist_path.display()
                    )));
                }
                let boot_args = vec![
                    "bootstrap".to_owned(),
                    env.domain(),
                    plist_path.display().to_string(),
                ];
                let boot_out = invoke(runner, &boot_args, &mut commands_run)?;
                if !boot_out.success() {
                    return Err(RpcError::Protocol(format!(
                        "launchctl restart failed (bootstrap exit {}): {}",
                        boot_out.exit_code,
                        boot_out.stderr.trim()
                    )));
                }
            }
            Ok(DaemonReport {
                action: "restart".to_owned(),
                label: env.label.clone(),
                plist_path: plist_path.clone(),
                dry_run: false,
                plist_installed: check_not_symlink(&plist_path)?.is_some(),
                loaded: Some(true),
                legacy_removed: false,
                socket_present,
                commands_run,
                detail: "daemon restarted via launchctl".to_owned(),
            })
        }
        DaemonAction::Status => {
            let plist_installed = check_not_symlink(&plist_path)?.is_some();
            let args = vec!["print".to_owned(), env.service_target()];
            let out = invoke(runner, &args, &mut commands_run)?;
            let loaded = out.success();
            let detail = if loaded {
                first_non_empty_line(&out.stdout)
                    .unwrap_or("loaded in launchd")
                    .to_owned()
            } else {
                "not loaded in launchd".to_owned()
            };
            Ok(DaemonReport {
                action: "status".to_owned(),
                label: env.label.clone(),
                plist_path,
                dry_run: false,
                plist_installed,
                loaded: Some(loaded),
                legacy_removed: false,
                socket_present,
                commands_run,
                detail,
            })
        }
    }
}

/// CLI entrypoint for `owo daemon <install|start|stop|restart|status>`.
pub fn run_daemon_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let action = parse_daemon_args(args)?;
    let env = DaemonEnv::from_system_env()?;
    let mut runner = SystemLaunchctlRunner;
    let report = execute_daemon(&action, &env, &mut runner)?;
    write_pretty_json(stdout, &report.to_json_value())
}

fn invoke(
    runner: &mut dyn LaunchctlRunner,
    args: &[String],
    log: &mut Vec<Vec<String>>,
) -> Result<CommandOutput, RpcError> {
    log.push(args.to_vec());
    runner.run(args)
}

fn is_launchd_not_loaded(out: &CommandOutput) -> bool {
    out.exit_code == 3
        || out.stderr.contains("Could not find service")
        || out.stderr.contains("No such process")
}

/// Validates a LaunchAgent label matching `owo-component.schema.json` (`^[a-z0-9][a-z0-9.-]{1,63}$`,
/// no `..`).
fn validate_label(label: &str) -> Result<(), RpcError> {
    let bytes = label.as_bytes();
    if bytes.len() < 2 || bytes.len() > 64 {
        return Err(RpcError::InvalidArgument(format!(
            "invalid LaunchAgent label '{label}'"
        )));
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) || label.contains("..") {
        return Err(RpcError::InvalidArgument(format!(
            "invalid LaunchAgent label '{label}'"
        )));
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
    {
        return Err(RpcError::InvalidArgument(format!(
            "LaunchAgent label '{label}' contains disallowed characters"
        )));
    }
    Ok(())
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

fn first_non_empty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|l| !l.is_empty())
}

fn resolve_default_owod_bin(owo_home: &Path) -> PathBuf {
    let release_bin = owo_home
        .join("global")
        .join("releases")
        .join("current")
        .join("owod");
    if release_bin.exists() {
        return release_bin;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("owod");
            if sibling.exists() {
                return sibling;
            }
        }
    }
    release_bin
}

fn resolve_current_uid() -> Result<u32, RpcError> {
    let out = Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .map_err(|err| io_err("resolve current UID via /usr/bin/id -u", err))?;
    if !out.status.success() {
        return Err(RpcError::Protocol(
            "failed to determine current UID".to_owned(),
        ));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    raw.trim()
        .parse::<u32>()
        .map_err(|err| RpcError::Protocol(format!("parse UID '{}': {err}", raw.trim())))
}
