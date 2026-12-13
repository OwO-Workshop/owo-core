//! macOS LaunchAgent lifecycle management (`owo daemon <install|start|stop|restart|status>`).
//!
//! Uses injectable [`DaemonEnv`] and [`LaunchctlRunner`] seams so unit and integration tests
//! execute deterministically without touching the user's live `~/Library/LaunchAgents`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use owo_ctl::resolve_socket_path;
use serde_json::{json, Value};

use crate::doctor_backup::{
    default_manifest_discovery_roots, discover_component_manifests_in_roots, ComponentManifest,
    ManifestDiscoveryRoots,
};
use crate::rpc_client::RpcError;
use crate::{
    check_not_symlink, ensure_external_dir, io_err, open_regular_nofollow, reject_traversal,
    resolve_owo_home, write_atomic_0600_external, write_pretty_json,
};

/// Canonical `launchd` LaunchAgent label for `owod`.
pub const OWOD_LAUNCHD_LABEL: &str = "dev.owo.owod";

/// Legacy v1 `launchd` LaunchAgent label cleaned up automatically on `owo daemon install`.
pub const LEGACY_CONTROL_UI_LABEL: &str = "dev.owo.control-ui";

/// Legacy `com.owo.*` LaunchAgent prefix swept during `owo daemon install`.
const LEGACY_COM_OWO_PREFIX: &str = "com.owo.";

/// Maximum size inspected when scanning existing plists for conflicting socket claims (`64 KiB`).
const MAX_PLIST_INSPECT_BYTES: u64 = 64 * 1024;

/// Decimal equivalent of `0600` octal permissions for `launchd` `SockPathMode`.
const SOCK_PATH_MODE_0600_DEC: u32 = 0o600;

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
    pub component_plists: Vec<PathBuf>,
    pub swept_plists: Vec<PathBuf>,
    pub commands_run: Vec<Vec<String>>,
    pub detail: String,
}

impl DaemonReport {
    /// Serializes this report to structured JSON for CLI output.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let component_plists: Vec<String> = self
            .component_plists
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let swept_plists: Vec<String> = self
            .swept_plists
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        json!({
            "action": self.action,
            "label": self.label,
            "plist_path": self.plist_path.display().to_string(),
            "dry_run": self.dry_run,
            "plist_installed": self.plist_installed,
            "loaded": self.loaded,
            "legacy_removed": self.legacy_removed,
            "socket_present": self.socket_present,
            "component_plists": component_plists,
            "swept_plists": swept_plists,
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

/// Renders the canonical macOS socket-activated LaunchAgent plist XML for
/// `owod serve --socket <sock>` (`KeepAlive=false`, `Sockets.owod` at `0600`).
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
    <key>OWO_CTL_SOCK</key>
    <string>{sock}</string>
  </dict>
  <key>Sockets</key>
  <dict>
    <key>owod</key>
    <dict>
      <key>SockPathName</key>
      <string>{sock}</string>
      <key>SockPathMode</key>
      <integer>{SOCK_PATH_MODE_0600_DEC}</integer>
    </dict>
  </dict>
  <key>KeepAlive</key>
  <false/>
  <key>RunAtLoad</key>
  <false/>
  <key>ProcessType</key>
  <string>Background</string>
</dict>
</plist>
"#
    ))
}

/// Declaratively renders a macOS LaunchAgent plist XML for a discovered component manifest
/// declaring a daemon `launch` stanza (`label` + prefix-relative binary path).
pub fn render_component_plist(
    env: &DaemonEnv,
    manifest: &ComponentManifest,
    resolved_bin: &Path,
) -> Result<String, RpcError> {
    let label_raw = manifest.launch_label.as_deref().ok_or_else(|| {
        RpcError::InvalidArgument(format!(
            "component '{}' manifest missing launch.label",
            manifest.service_id
        ))
    })?;
    validate_label(label_raw)?;
    if label_raw == env.label {
        return Err(RpcError::InvalidArgument(format!(
            "component '{}' launch.label conflicts with hub label '{}'",
            manifest.service_id, env.label
        )));
    }
    reject_traversal(&env.owo_home, "OWO_HOME")?;
    reject_traversal(&env.socket_path, "owod socket path")?;
    reject_traversal(resolved_bin, "component binary path")?;

    let owo_home_raw = env.owo_home.display().to_string();
    let label = xml_escape(label_raw);
    let bin = xml_escape(&resolved_bin.display().to_string());

    let mut prog_args = String::new();
    prog_args.push_str(&format!("    <string>{bin}</string>\n"));
    for arg in &manifest.launch_args {
        let expanded = arg.replace("${OWO_HOME}", &owo_home_raw);
        prog_args.push_str(&format!("    <string>{}</string>\n", xml_escape(&expanded)));
    }

    let mut env_vars: BTreeMap<String, String> = BTreeMap::new();
    env_vars.insert("OWO_HOME".to_owned(), owo_home_raw.clone());
    env_vars.insert(
        "OWO_CTL_SOCK".to_owned(),
        env.socket_path.display().to_string(),
    );
    for (k, v) in &manifest.launch_env {
        env_vars.insert(k.clone(), v.replace("${OWO_HOME}", &owo_home_raw));
    }
    let mut env_xml = String::new();
    for (k, v) in &env_vars {
        env_xml.push_str(&format!(
            "    <key>{}</key>\n    <string>{}</string>\n",
            xml_escape(k),
            xml_escape(v)
        ));
    }
    let keep_alive = if manifest.launch_keep_alive {
        "<true/>"
    } else {
        "<false/>"
    };
    let run_at_load = if manifest.launch_run_at_load {
        "<true/>"
    } else {
        "<false/>"
    };

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{prog_args}  </array>
  <key>EnvironmentVariables</key>
  <dict>
{env_xml}  </dict>
  <key>KeepAlive</key>
  {keep_alive}
  <key>RunAtLoad</key>
  {run_at_load}
  <key>ProcessType</key>
  <string>Background</string>
</dict>
</plist>
"#
    ))
}

/// Executes a LaunchAgent lifecycle action against `env` using `runner` and default multi-root
/// component discovery derived from `env`.
pub fn execute_daemon(
    action: &DaemonAction,
    env: &DaemonEnv,
    runner: &mut dyn LaunchctlRunner,
) -> Result<DaemonReport, RpcError> {
    let explicit_prefix = derive_prefix_from_bin(&env.owod_bin);
    let roots = default_manifest_discovery_roots(&env.owo_home, explicit_prefix.as_deref())?;
    execute_daemon_with_roots(action, env, &roots, runner)
}

/// Executes a LaunchAgent lifecycle action with explicit [`ManifestDiscoveryRoots`] for
/// deterministic testing of multi-root declarative LaunchAgent bootstrap.
pub fn execute_daemon_with_roots(
    action: &DaemonAction,
    env: &DaemonEnv,
    roots: &ManifestDiscoveryRoots,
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
            let manifests = discover_component_manifests_in_roots(roots)?;
            let mut planned_components: Vec<(String, PathBuf, String)> = Vec::new();
            let mut active_labels: BTreeSet<String> = BTreeSet::new();
            active_labels.insert(env.label.clone());

            for manifest in &manifests {
                if !manifest.is_daemon_launch_agent() {
                    continue;
                }
                let Some(label) = manifest.launch_label.clone() else {
                    continue;
                };
                let Some(bin_path) = manifest.resolved_daemon_bin() else {
                    continue;
                };
                if !active_labels.insert(label.clone()) {
                    return Err(RpcError::InvalidArgument(format!(
                        "duplicate LaunchAgent label '{label}' across discovered component manifests"
                    )));
                }
                let comp_xml = render_component_plist(env, manifest, &bin_path)?;
                let comp_plist_path = env.plist_dir.join(format!("{label}.plist"));
                planned_components.push((label, comp_plist_path, comp_xml));
            }

            let sweep_targets = find_retired_or_conflicting_plists(&env.plist_dir, &active_labels)?;
            let mut swept_plists: Vec<PathBuf> =
                sweep_targets.iter().map(|(_, p)| p.clone()).collect();
            let mut legacy_removed = false;
            let mut loaded = None;

            if !dry_run {
                ensure_external_dir(&env.plist_dir)?;
                // Write canonical `dev.owo.owod.plist` first so a write failure never orphans
                // legacy plists.
                write_atomic_0600_external(&plist_path, xml.as_bytes(), "plist")?;

                // (a) Sweep retired (`dev.owo.control-ui`, `com.owo.*`) and socket-conflicting plists.
                swept_plists.clear();
                for (retired_label, retired_path) in sweep_targets {
                    let bootout_args = vec![
                        "bootout".to_owned(),
                        format!("gui/{}/{retired_label}", env.uid),
                    ];
                    let _ = invoke(runner, &bootout_args, &mut commands_run)?;
                    if check_not_symlink(&retired_path)?.is_some() {
                        fs::remove_file(&retired_path).map_err(|err| {
                            io_err(
                                format!("remove legacy plist '{}'", retired_path.display()),
                                err,
                            )
                        })?;
                        swept_plists.push(retired_path);
                        legacy_removed = true;
                    }
                }

                // (b) Bootstrap (or kickstart if already loaded) `dev.owo.owod`.
                bootstrap_or_kickstart(
                    runner,
                    &env.domain(),
                    &env.service_target(),
                    &plist_path,
                    &mut commands_run,
                )?;
                loaded = Some(true);

                // (c) Write (0600) and bootstrap every discovered daemon component LaunchAgent.
                for (comp_label, comp_plist_path, comp_xml) in &planned_components {
                    write_atomic_0600_external(comp_plist_path, comp_xml.as_bytes(), "plist")?;
                    let target = format!("gui/{}/{comp_label}", env.uid);
                    bootstrap_or_kickstart(
                        runner,
                        &env.domain(),
                        &target,
                        comp_plist_path,
                        &mut commands_run,
                    )?;
                }
            }

            let component_plists: Vec<PathBuf> = planned_components
                .into_iter()
                .map(|(_, path, _)| path)
                .collect();
            let plist_installed = check_not_symlink(&plist_path)?.is_some();
            Ok(DaemonReport {
                action: "install".to_owned(),
                label: env.label.clone(),
                plist_path,
                dry_run,
                plist_installed,
                loaded,
                legacy_removed,
                socket_present,
                component_plists,
                swept_plists,
                commands_run,
                detail: if dry_run {
                    "rendered LaunchAgent plists (dry-run; no files written)".to_owned()
                } else {
                    "installed and bootstrapped owod + component LaunchAgent plists at 0600"
                        .to_owned()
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
            bootstrap_or_kickstart(
                runner,
                &env.domain(),
                &env.service_target(),
                &plist_path,
                &mut commands_run,
            )?;
            Ok(DaemonReport {
                action: "start".to_owned(),
                label: env.label.clone(),
                plist_path,
                dry_run: false,
                plist_installed: true,
                loaded: Some(true),
                legacy_removed: false,
                socket_present,
                component_plists: Vec::new(),
                swept_plists: Vec::new(),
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
                component_plists: Vec::new(),
                swept_plists: Vec::new(),
                commands_run,
                detail,
            })
        }
        DaemonAction::Restart => {
            let kick_args = vec![
                "kickstart".to_owned(),
                "-k".to_owned(),
                env.service_target(),
            ];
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
                component_plists: Vec::new(),
                swept_plists: Vec::new(),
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
                component_plists: Vec::new(),
                swept_plists: Vec::new(),
                commands_run,
                detail,
            })
        }
    }
}

fn bootstrap_or_kickstart(
    runner: &mut dyn LaunchctlRunner,
    domain: &str,
    service_target: &str,
    plist_path: &Path,
    commands_run: &mut Vec<Vec<String>>,
) -> Result<(), RpcError> {
    let args = vec![
        "bootstrap".to_owned(),
        domain.to_owned(),
        plist_path.display().to_string(),
    ];
    let out = invoke(runner, &args, commands_run)?;
    if !out.success() {
        let kick_args = vec![
            "kickstart".to_owned(),
            "-k".to_owned(),
            service_target.to_owned(),
        ];
        let kick_out = invoke(runner, &kick_args, commands_run)?;
        if !kick_out.success() {
            return Err(RpcError::Protocol(format!(
                "launchctl bootstrap failed ({}) and kickstart failed ({}): {}",
                out.exit_code,
                kick_out.exit_code,
                kick_out.stderr.trim()
            )));
        }
    }
    Ok(())
}

fn find_retired_or_conflicting_plists(
    plist_dir: &Path,
    active_labels: &BTreeSet<String>,
) -> Result<Vec<(String, PathBuf)>, RpcError> {
    let Some(meta) = check_not_symlink(plist_dir)? else {
        return Ok(Vec::new());
    };
    if !meta.is_dir() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for entry_res in fs::read_dir(plist_dir)
        .map_err(|err| io_err(format!("read_dir '{}'", plist_dir.display()), err))?
    {
        let entry = entry_res
            .map_err(|err| io_err(format!("read_dir entry '{}'", plist_dir.display()), err))?;
        entries.push(entry.path());
    }
    entries.sort();

    let mut retired = Vec::new();
    for path in entries {
        if path.extension().and_then(|e| e.to_str()) != Some("plist") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if active_labels.contains(stem) {
            continue;
        }
        let is_legacy_name =
            stem == LEGACY_CONTROL_UI_LABEL || stem.starts_with(LEGACY_COM_OWO_PREFIX);
        let mut extracted_label: Option<String> = None;
        let mut claims_owo_socket = false;

        if let Ok(file) = open_regular_nofollow(&path) {
            let mut raw = String::new();
            if file
                .take(MAX_PLIST_INSPECT_BYTES)
                .read_to_string(&mut raw)
                .is_ok()
            {
                extracted_label = extract_plist_label(&raw);
                claims_owo_socket = raw.contains("owod.sock") || raw.contains("broker.sock");
            }
        }
        if let Some(ref lbl) = extracted_label {
            if active_labels.contains(lbl) {
                continue;
            }
        }
        if is_legacy_name || claims_owo_socket {
            let label = extracted_label
                .filter(|l| validate_label(l).is_ok())
                .unwrap_or_else(|| stem.to_owned());
            retired.push((label, path));
        }
    }
    Ok(retired)
}

fn extract_plist_label(xml: &str) -> Option<String> {
    let key_idx = xml.find("<key>Label</key>")?;
    let after_key = &xml[key_idx + "<key>Label</key>".len()..];
    let open_idx = after_key.find("<string>")?;
    let after_open = &after_key[open_idx + "<string>".len()..];
    let close_idx = after_open.find("</string>")?;
    let candidate = after_open[..close_idx].trim();
    (!candidate.is_empty()).then(|| candidate.to_owned())
}

fn derive_prefix_from_bin(bin_path: &Path) -> Option<PathBuf> {
    let parent = bin_path.parent()?;
    let name = parent.file_name().and_then(|n| n.to_str())?;
    if matches!(name, "bin" | "libexec") {
        return parent.parent().map(Path::to_path_buf);
    }
    None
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
