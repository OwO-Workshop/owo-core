//! macOS LaunchAgent lifecycle management (`owo daemon <install|start|stop|restart|status>`).
//!
//! Uses injectable [`DaemonEnv`] and [`LaunchctlRunner`] seams so unit and integration tests
//! execute deterministically without touching the user's live `~/Library/LaunchAgents`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use owo_ctl::{ensure_socket_dir, resolve_socket_path};
use serde_json::{json, Value};

use crate::doctor_backup::{
    default_manifest_discovery_roots, discover_component_manifests_in_roots, ComponentManifest,
    DoctorCheckResult, ManifestDiscoveryRoots,
};
use crate::rpc_client::RpcError;
use crate::{
    check_no_symlink_components_under, check_not_symlink, ensure_external_dir,
    harden_regular_file_0600, io_err, open_regular_nofollow, reject_traversal, resolve_owo_home,
    write_atomic_0600_external, write_pretty_json,
};

/// Canonical `launchd` LaunchAgent label for `owod`.
pub const OWOD_LAUNCHD_LABEL: &str = "dev.owo.owod";

/// Canonical `launchd` LaunchAgent label for `owo-ptyd`.
pub const PTYD_LAUNCHD_LABEL: &str = "dev.owo.ptyd";

/// Canonical `launchd` LaunchAgent label for `owo-buddyd`.
pub const BUDDYD_LAUNCHD_LABEL: &str = "dev.owo.buddyd";

/// Canonical `launchd` LaunchAgent label for the cutting-edge updater daemon.
pub const UPDATER_LAUNCHD_LABEL: &str = "dev.owo.updater";

/// Companion scheduled trigger LaunchAgent installed by `scripts/install-updater.sh`.
pub const UPDATER_CHECK_LAUNCHD_LABEL: &str = "dev.owo.updater.check";

/// Canonical macOS app bundle identifier for OwO Mux (Login Items attribution).
pub const MUX_BUNDLE_ID: &str = "dev.owo.mux";

/// Canonical macOS app bundle identifier for OwO Buddy (Login Items attribution).
pub const BUDDY_BUNDLE_ID: &str = "dev.owo.buddy";

/// Canonical macOS app bundle identifier for the nested `OwO Pty.app` helper bundle.
pub const PTY_HELPER_BUNDLE_ID: &str = "dev.owo.ptyd";

/// Canonical macOS app bundle name hosting the nested `OwO Pty.app` helper bundle.
pub const MUX_APP_BUNDLE_NAME: &str = "OwO Mux.app";

/// Canonical nested helper `.app` bundle name for `owo-ptyd` inside `OwO Mux.app/Contents/Helpers/`.
pub const PTY_HELPER_APP_NAME: &str = "OwO Pty.app";

/// Filename under `$OWO_HOME/global/` preserving `dev.owo.updater` signing & toolchain env.
pub const UPDATER_ENV_FILENAME: &str = "updater-env.json";

/// Prefix matching OwO v2 LaunchAgent labels managed by `owo daemon stop`.
const DEV_OWO_LABEL_PREFIX: &str = "dev.owo.";

/// Signing/toolchain env keys preserved from an existing `dev.owo.updater.plist` when
/// `$OWO_HOME/global/updater-env.json` has not yet been written.
const UPDATER_PRESERVED_ENV_KEYS: &[&str] = &[
    "OWO_CODESIGN_IDENTITY",
    "OWO_DEV_CERT",
    "OWO_TEAM_ID",
    "CARGO_HOME",
    "RUSTUP_HOME",
];

/// Maximum env value length for `PATH` in `$OWO_HOME/global/updater-env.json` (`16 KiB`).
const MAX_UPDATER_PATH_VALUE_BYTES: usize = 16 * 1024;

/// Maximum env value length for non-`PATH` keys in `$OWO_HOME/global/updater-env.json` (`1 KiB`).
const MAX_UPDATER_ENV_VALUE_BYTES: usize = 1024;

/// Environment variable forbidding live `launchctl` and LaunchAgent mutations in tests.
pub const OWO_LAUNCHCTL_ENV: &str = "OWO_LAUNCHCTL";

/// Legacy v1 `launchd` LaunchAgent label cleaned up automatically on `owo daemon install`.
pub const LEGACY_CONTROL_UI_LABEL: &str = "dev.owo.control-ui";

/// Legacy `com.owo.*` LaunchAgent prefix swept during `owo daemon install`.
const LEGACY_COM_OWO_PREFIX: &str = "com.owo.";

/// Maximum size inspected when scanning existing plists for conflicting socket claims (`64 KiB`).
const MAX_PLIST_INSPECT_BYTES: u64 = 64 * 1024;

/// Bootstrap attempts after a reload's `bootout`, which can return before the old job is gone.
const RELOAD_BOOTSTRAP_ATTEMPTS: u32 = 5;

/// Delay between those attempts.
const RELOAD_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(200);

/// Decimal equivalent of `0600` octal permissions for `launchd` `SockPathMode`.
const SOCK_PATH_MODE_0600_DEC: u32 = 0o600;

/// Parsed subcommand for `owo daemon`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonAction {
    Install { dry_run: bool },
    Start,
    Stop { keep_ptyd: bool },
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
    /// `PATH` written into every rendered plist (see [`resolve_launchd_path`]).
    pub path: String,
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
        let path = resolve_launchd_path_with_owo_home(
            std::env::var_os("PATH").as_deref(),
            std::env::var_os("HOMEBREW_PREFIX").as_deref(),
            &home,
            &owo_home,
        );

        Ok(Self {
            owo_home,
            plist_dir,
            uid,
            owod_bin,
            socket_path,
            label: OWOD_LAUNCHD_LABEL.to_owned(),
            path,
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

/// Resolves the `PATH` for rendered LaunchAgents using `$HOME/.owo` as the OwO home root.
///
/// Always merges `$OWO_HOME/global/releases/current/bin`, the installing user's absolute `PATH`
/// entries, `$HOMEBREW_PREFIX/bin` (when absolute), `/usr/local/bin`, `$HOME/.local/bin`, and the
/// standard system directories without duplicates. Homebrew's prefix comes from the environment,
/// not a literal, per `ADR-0002`.
#[must_use]
pub fn resolve_launchd_path(
    user_path: Option<&OsStr>,
    homebrew_prefix: Option<&OsStr>,
    home: &Path,
) -> String {
    resolve_launchd_path_with_owo_home(user_path, homebrew_prefix, home, &home.join(".owo"))
}

/// Resolves the `PATH` for rendered LaunchAgents with an explicit `owo_home`, always merging
/// `$OWO_HOME/global/releases/current/bin`, user absolute `PATH` entries, `$HOMEBREW_PREFIX/bin`,
/// `/usr/local/bin`, `$HOME/.local/bin`, and standard system directories without duplicates.
#[must_use]
pub fn resolve_launchd_path_with_owo_home(
    user_path: Option<&OsStr>,
    homebrew_prefix: Option<&OsStr>,
    home: &Path,
    owo_home: &Path,
) -> String {
    let user_entries: Vec<PathBuf> = user_path
        .map(|raw| std::env::split_paths(raw).collect())
        .unwrap_or_default();
    let owo_bin = owo_home
        .join("global")
        .join("releases")
        .join("current")
        .join("bin");
    let brew_bin = homebrew_prefix
        .filter(|p| !p.is_empty())
        .map(Path::new)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("bin"));
    let candidates = std::iter::once(owo_bin)
        .chain(user_entries)
        .chain(brew_bin)
        .chain([
            PathBuf::from("/usr/local/bin"),
            home.join(".local").join("bin"),
        ])
        .chain(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(PathBuf::from));

    dedup_absolute_path_entries(candidates)
}

fn dedup_absolute_path_entries<I>(entries: I) -> String
where
    I: IntoIterator<Item = PathBuf>,
{
    let mut seen = BTreeSet::new();
    entries
        .into_iter()
        .filter(|p| p.is_absolute() && !p.components().any(|c| c == Component::ParentDir))
        .filter_map(|p| p.to_str().map(str::to_owned))
        .filter(|p| !p.chars().any(char::is_control))
        .filter(|p| seen.insert(p.clone()))
        .collect::<Vec<_>>()
        .join(":")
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

/// Validates the `OWO_LAUNCHCTL` policy env var fail-closed.
///
/// Unset or empty allows live `launchctl`; `"forbid"` or any unrecognized value refuses.
pub fn check_launchctl_env(launchctl_env: Option<&OsStr>) -> Result<(), RpcError> {
    match launchctl_env {
        None => Ok(()),
        Some(val) if val.is_empty() => Ok(()),
        Some(val) if val == OsStr::new("forbid") => Err(RpcError::Protocol(format!(
            "refusing launchd operation: {OWO_LAUNCHCTL_ENV}=forbid is set"
        ))),
        Some(other) => Err(RpcError::InvalidArgument(format!(
            "refusing launchd operation: unsupported {OWO_LAUNCHCTL_ENV} value '{}' (expected unset/empty or 'forbid')",
            other.to_string_lossy()
        ))),
    }
}

/// Fail-closed host-safety guard for LaunchAgent plist writes and `launchctl` operations.
///
/// Refuses whenever `OWO_LAUNCHCTL` is `"forbid"` (or any unrecognized non-empty value),
/// when `HOME` is unset/empty/relative, or when `plist_dir` is not under `HOME`.
pub fn check_launchd_allowed(
    plist_dir: &Path,
    launchctl_env: Option<&OsStr>,
    home_env: Option<&OsStr>,
) -> Result<(), RpcError> {
    check_launchctl_env(launchctl_env)?;
    let home_raw = home_env.filter(|h| !h.is_empty()).ok_or_else(|| {
        RpcError::InvalidArgument(
            "refusing LaunchAgent operation: HOME is unset or empty".to_owned(),
        )
    })?;
    let home_path = PathBuf::from(home_raw);
    reject_traversal(&home_path, "HOME")?;
    reject_traversal(plist_dir, "LaunchAgents directory")?;
    if !home_path.is_absolute() {
        return Err(RpcError::InvalidArgument(format!(
            "refusing LaunchAgent operation: HOME '{}' must be an absolute path",
            home_path.display()
        )));
    }
    if !plist_dir.is_absolute() || !plist_dir.starts_with(&home_path) {
        return Err(RpcError::Protocol(format!(
            "refusing LaunchAgent operation: plist directory '{}' is outside HOME '{}'",
            plist_dir.display(),
            home_path.display()
        )));
    }
    check_no_symlink_components_under(&home_path, plist_dir)?;
    Ok(())
}

/// Injectable `launchctl` runner seam for deterministic testing.
pub trait LaunchctlRunner {
    fn run(&mut self, args: &[String]) -> Result<CommandOutput, RpcError>;

    /// Fail-closed host guard checked before writing or deleting any LaunchAgent plist.
    fn check_host_write(&self, plist_dir: &Path) -> Result<(), RpcError> {
        check_launchd_allowed(
            plist_dir,
            std::env::var_os(OWO_LAUNCHCTL_ENV).as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
    }
}

/// Production `launchctl` runner invoking `/bin/launchctl`.
#[derive(Debug, Default)]
pub struct SystemLaunchctlRunner;

impl LaunchctlRunner for SystemLaunchctlRunner {
    fn run(&mut self, args: &[String]) -> Result<CommandOutput, RpcError> {
        check_launchctl_env(std::env::var_os(OWO_LAUNCHCTL_ENV).as_deref())?;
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

/// Parses `owo daemon <install [--dry-run]|start|stop [--keep-ptyd]|restart|status>` CLI arguments.
pub fn parse_daemon_args(args: &[String]) -> Result<DaemonAction, RpcError> {
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    match borrowed.as_slice() {
        ["install"] => Ok(DaemonAction::Install { dry_run: false }),
        ["install", "--dry-run"] => Ok(DaemonAction::Install { dry_run: true }),
        ["start"] => Ok(DaemonAction::Start),
        ["stop"] => Ok(DaemonAction::Stop { keep_ptyd: false }),
        ["stop", "--keep-ptyd"] => Ok(DaemonAction::Stop { keep_ptyd: true }),
        ["restart"] => Ok(DaemonAction::Restart),
        ["status"] => Ok(DaemonAction::Status),
        [] => Err(RpcError::InvalidArgument(
            "usage: owo daemon <install [--dry-run]|start|stop [--keep-ptyd]|restart|status>"
                .to_owned(),
        )),
        other => Err(RpcError::InvalidArgument(format!(
            "invalid daemon arguments '{}' (expected install [--dry-run], start, stop [--keep-ptyd], restart, or status)",
            other.join(" ")
        ))),
    }
}

fn render_associated_bundle_ids_xml(label: &str, declared: &[String]) -> String {
    let mut ids: Vec<&str> = Vec::with_capacity(declared.len() + 2);
    ids.push(MUX_BUNDLE_ID);
    if label == BUDDYD_LAUNCHD_LABEL {
        ids.push(BUDDY_BUNDLE_ID);
    }
    for id in declared {
        if !ids.contains(&id.as_str()) {
            ids.push(id.as_str());
        }
    }
    let mut out = String::from("  <key>AssociatedBundleIdentifiers</key>\n  <array>\n");
    for id in ids {
        out.push_str(&format!("    <string>{}</string>\n", xml_escape(id)));
    }
    out.push_str("  </array>\n");
    out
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
    let path = xml_escape(&env.path);
    let assoc_xml = render_associated_bundle_ids_xml(&env.label, &[]);

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
{assoc_xml}  <key>ProgramArguments</key>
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
    <key>PATH</key>
    <string>{path}</string>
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
  <string>Standard</string>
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
    let assoc_xml = render_associated_bundle_ids_xml(
        label_raw,
        &manifest.launch_associated_bundle_identifiers,
    );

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
    // Inserted before the manifest env so a manifest `launch.env.PATH` wins.
    env_vars.insert("PATH".to_owned(), env.path.clone());
    // Preserve `OWO_UPDATER_EXEC`, `AbandonProcessGroup`, and signing/toolchain env from
    // `$OWO_HOME/global/updater-env.json` on `dev.owo.updater` so `owo daemon install` never
    // clobbers updater signing or Rust toolchain settings.
    let is_updater = label_raw == UPDATER_LAUNCHD_LABEL;
    if is_updater {
        env_vars.insert(
            "OWO_UPDATER_EXEC".to_owned(),
            resolved_bin.display().to_string(),
        );
        apply_updater_env_overrides(env, &mut env_vars)?;
    }
    for (k, v) in &manifest.launch_env {
        env_vars.insert(k.clone(), v.replace("${OWO_HOME}", &owo_home_raw));
    }
    let env_xml = render_env_vars_xml(&env_vars);
    let keep_alive = match manifest.launch_keep_alive {
        crate::doctor_backup::KeepAlivePolicy::Bool(true) => "<true/>".to_owned(),
        crate::doctor_backup::KeepAlivePolicy::Bool(false) => "<false/>".to_owned(),
        crate::doctor_backup::KeepAlivePolicy::SuccessfulExit(val) => {
            let flag = if val { "<true/>" } else { "<false/>" };
            format!("<dict>\n    <key>SuccessfulExit</key>\n    {flag}\n  </dict>")
        }
    };
    let run_at_load = if manifest.launch_run_at_load || is_updater {
        "<true/>"
    } else {
        "<false/>"
    };
    let abandon_process_group_xml = if is_updater {
        "  <key>AbandonProcessGroup</key>\n  <true/>\n"
    } else {
        ""
    };
    let process_type = manifest.launch_process_type.as_plist_str();

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
{assoc_xml}  <key>ProgramArguments</key>
  <array>
{prog_args}  </array>
  <key>EnvironmentVariables</key>
  <dict>
{env_xml}  </dict>
  <key>KeepAlive</key>
  {keep_alive}
  <key>RunAtLoad</key>
  {run_at_load}
{abandon_process_group_xml}  <key>ProcessType</key>
  <string>{process_type}</string>
</dict>
</plist>
"#
    ))
}

fn load_updater_env_overrides(
    owo_home: &Path,
    plist_dir: &Path,
) -> Result<BTreeMap<String, String>, RpcError> {
    let env_path = owo_home.join("global").join(UPDATER_ENV_FILENAME);
    check_no_symlink_components_under(owo_home, &env_path)?;
    if check_not_symlink(&env_path)?.is_some() {
        let file = open_regular_nofollow(&env_path)?;
        let meta = file.metadata().map_err(|err| {
            io_err(format!("fstat updater env '{}'", env_path.display()), err)
        })?;
        let expected_uid = owo_ctl::transport::current_euid();
        let mode = meta.permissions().mode() & 0o7777;
        if meta.uid() != expected_uid || (mode & 0o022) != 0 {
            return Err(RpcError::Ctl(owo_ctl::CtlError::InsecurePermissions {
                path: env_path,
                mode,
                uid: meta.uid(),
                expected_uid,
                reason: "updater-env.json must be same-UID and not group/world writable".into(),
            }));
        }
        let mut buf = Vec::new();
        file.take(MAX_PLIST_INSPECT_BYTES.saturating_add(1))
            .read_to_end(&mut buf)
            .map_err(|err| io_err(format!("read updater env '{}'", env_path.display()), err))?;
        if buf.len() as u64 > MAX_PLIST_INSPECT_BYTES {
            return Err(RpcError::Protocol(format!(
                "updater env '{}' exceeds {MAX_PLIST_INSPECT_BYTES}-byte limit",
                env_path.display()
            )));
        }
        let parsed: Value = serde_json::from_slice(&buf).map_err(|err| {
            RpcError::InvalidArgument(format!(
                "invalid JSON in '{}': {err}",
                env_path.display()
            ))
        })?;
        let Some(top_obj) = parsed.as_object() else {
            return Err(RpcError::InvalidArgument(format!(
                "updater env '{}' must be a JSON object",
                env_path.display()
            )));
        };
        let env_map = match top_obj.get("env") {
            Some(Value::Object(inner)) => inner,
            Some(_) => {
                return Err(RpcError::InvalidArgument(format!(
                    "updater env '{}' field 'env' must be a JSON object",
                    env_path.display()
                )));
            }
            None => top_obj,
        };
        let mut out = BTreeMap::new();
        for (k, v) in env_map {
            let Some(vs) = v.as_str() else {
                // Skip non-string metadata fields (e.g. schema_version) in flat objects.
                if top_obj.get("env").is_none()
                    && matches!(k.as_str(), "schema_version" | "updated_at_unix_ms")
                {
                    continue;
                }
                return Err(RpcError::InvalidArgument(format!(
                    "updater env '{}' value for '{k}' must be a string",
                    env_path.display()
                )));
            };
            validate_env_kv(k, vs, &env_path)?;
            if !vs.is_empty() {
                out.insert(k.clone(), vs.to_owned());
            }
        }
        return Ok(out);
    }

    // Fallback: preserve signing/toolchain keys from an existing dev.owo.updater.plist if present.
    // Fail closed if dev.owo.updater.plist is a symlink.
    let existing_plist = plist_dir.join(format!("{UPDATER_LAUNCHD_LABEL}.plist"));
    let mut fallback = BTreeMap::new();
    if check_not_symlink(&existing_plist)?.is_some() {
        let file = open_regular_nofollow(&existing_plist)?;
        let meta = file.metadata().map_err(|err| {
            io_err(
                format!("fstat existing updater plist '{}'", existing_plist.display()),
                err,
            )
        })?;
        let expected_uid = owo_ctl::transport::current_euid();
        let mode = meta.permissions().mode() & 0o7777;
        if meta.uid() == expected_uid && (mode & 0o022) == 0 {
            let mut raw = String::new();
            if file
                .take(MAX_PLIST_INSPECT_BYTES)
                .read_to_string(&mut raw)
                .is_ok()
            {
                for (k, v) in extract_plist_env_vars(&raw) {
                    if UPDATER_PRESERVED_ENV_KEYS.contains(&k.as_str())
                        && validate_env_kv(&k, &v, &existing_plist).is_ok()
                        && !v.is_empty()
                    {
                        fallback.insert(k, v);
                    }
                }
            }
        }
    }
    Ok(fallback)
}

fn validate_env_kv(key: &str, val: &str, path: &Path) -> Result<(), RpcError> {
    let kb = key.as_bytes();
    if kb.is_empty()
        || kb.len() > 64
        || !(kb[0].is_ascii_alphabetic() || kb[0] == b'_')
        || !kb.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(RpcError::InvalidArgument(format!(
            "invalid env key '{key}' in '{}'",
            path.display()
        )));
    }
    let max_len = if key == "PATH" {
        MAX_UPDATER_PATH_VALUE_BYTES
    } else {
        MAX_UPDATER_ENV_VALUE_BYTES
    };
    if val.len() > max_len || val.chars().any(char::is_control) {
        return Err(RpcError::InvalidArgument(format!(
            "invalid env value for '{key}' in '{}'",
            path.display()
        )));
    }
    Ok(())
}

pub(crate) fn extract_plist_env_vars(xml: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(env_idx) = xml.find("<key>EnvironmentVariables</key>") else {
        return out;
    };
    let after_env = &xml[env_idx + "<key>EnvironmentVariables</key>".len()..];
    let Some(dict_open) = after_env.find("<dict>") else {
        return out;
    };
    // Guard against `<key>EnvironmentVariables</key><dict/>` skipping into a later `<dict>`.
    if !after_env[..dict_open].trim().is_empty() {
        return out;
    }
    let inside = &after_env[dict_open + "<dict>".len()..];
    let Some(dict_close) = inside.find("</dict>") else {
        return out;
    };
    let mut rest = &inside[..dict_close];
    while let Some(k_open) = rest.find("<key>") {
        let after_k = &rest[k_open + "<key>".len()..];
        let Some(k_close) = after_k.find("</key>") else {
            break;
        };
        let key = xml_unescape(after_k[..k_close].trim());
        let after_key_end = &after_k[k_close + "</key>".len()..];
        let Some(v_open) = after_key_end.find("<string>") else {
            break;
        };
        if after_key_end[..v_open].contains("<key>") {
            rest = after_key_end;
            continue;
        }
        let after_v = &after_key_end[v_open + "<string>".len()..];
        let Some(v_close) = after_v.find("</string>") else {
            break;
        };
        let val = xml_unescape(after_v[..v_close].trim());
        out.insert(key, val);
        rest = &after_v[v_close + "</string>".len()..];
    }
    out
}

pub(crate) fn xml_unescape(input: &str) -> String {
    input
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn extract_plist_string_array(xml: &str, key: &str) -> Vec<String> {
    let tag = format!("<key>{key}</key>");
    let Some(key_idx) = xml.find(&tag) else {
        return Vec::new();
    };
    let after_key = &xml[key_idx + tag.len()..];
    let Some(arr_open) = after_key.find("<array>") else {
        return Vec::new();
    };
    if !after_key[..arr_open].trim().is_empty() {
        return Vec::new();
    }
    let inside = &after_key[arr_open + "<array>".len()..];
    let Some(arr_close) = inside.find("</array>") else {
        return Vec::new();
    };
    let mut rest = &inside[..arr_close];
    let mut out = Vec::new();
    while let Some(s_open) = rest.find("<string>") {
        let after_s = &rest[s_open + "<string>".len()..];
        let Some(s_close) = after_s.find("</string>") else {
            break;
        };
        out.push(xml_unescape(after_s[..s_close].trim()));
        rest = &after_s[s_close + "</string>".len()..];
    }
    out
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
            let mut planned_components = plan_component_plists_with_bins(env, roots)?;
            // If `dev.owo.updater.check.plist` is installed, re-render it alongside component
            // plists so legacy `current/owo` paths migrate to `current/bin/owo` and carry
            // `AssociatedBundleIdentifiers` (`#452`).
            let updater_check_path = env
                .plist_dir
                .join(format!("{UPDATER_CHECK_LAUNCHD_LABEL}.plist"));
            if check_not_symlink(&updater_check_path)?.is_some() {
                let (owo_bin, check_xml) = render_updater_check_plist(env)?;
                planned_components.push((
                    UPDATER_CHECK_LAUNCHD_LABEL.to_owned(),
                    updater_check_path,
                    check_xml,
                    owo_bin,
                ));
            }
            let active_labels: BTreeSet<String> = std::iter::once(env.label.clone())
                .chain(
                    planned_components
                        .iter()
                        .map(|(label, _, _, _)| label.clone()),
                )
                .collect();

            let sweep_targets = find_retired_or_conflicting_plists(&env.plist_dir, &active_labels)?;
            let mut swept_plists: Vec<PathBuf> =
                sweep_targets.iter().map(|(_, p)| p.clone()).collect();
            let mut legacy_removed = false;
            let mut loaded = None;

            if !dry_run {
                runner.check_host_write(&env.plist_dir)?;
                ensure_external_dir(&env.plist_dir)?;
                // Write canonical `dev.owo.owod.plist` first so a write failure never orphans
                // legacy plists.
                write_atomic_0600_external(&plist_path, xml.as_bytes(), "plist")?;

                // (a) Sweep retired (`dev.owo.control-ui`, `com.owo.*`) and socket-conflicting plists.
                swept_plists.clear();
                for (retired_label, retired_path) in sweep_targets {
                    if bootout_and_remove_plist(
                        runner,
                        &env.domain(),
                        &retired_label,
                        &retired_path,
                        &mut commands_run,
                    )? {
                        swept_plists.push(retired_path);
                        legacy_removed = true;
                    }
                }

                // (b) Prepare `0700` socket parent dir and clear any stale `ECONNREFUSED` socket
                // before `launchd` binds `SockPathName`, then bootstrap/reload `dev.owo.owod`.
                prepare_owod_socket_for_launchd(&env.socket_path)?;
                bootstrap_or_reload(
                    runner,
                    &env.domain(),
                    &env.service_target(),
                    &plist_path,
                    &mut commands_run,
                )?;
                loaded = Some(true);

                // (c) Write (0600) and bootstrap every discovered daemon component LaunchAgent.
                for (comp_label, comp_plist_path, comp_xml, _) in &planned_components {
                    write_and_reload_plist(
                        env,
                        comp_label,
                        comp_plist_path,
                        comp_xml,
                        runner,
                        &mut commands_run,
                    )?;
                }
            }

            let component_plists: Vec<PathBuf> = planned_components
                .into_iter()
                .map(|(_, path, _, _)| path)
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
        DaemonAction::Stop { keep_ptyd } => {
            let stop_labels = collect_dev_owo_stop_labels(env, roots, keep_ptyd)?;
            let mut stopped_any = false;
            let mut stopped_component_plists = Vec::new();
            for lbl in &stop_labels {
                let target = format!("{}/{lbl}", env.domain());
                let args = vec!["bootout".to_owned(), target];
                let out = invoke(runner, &args, &mut commands_run)?;
                if out.success() {
                    stopped_any = true;
                } else if !is_launchd_not_loaded(&out) {
                    return Err(RpcError::Protocol(format!(
                        "launchctl bootout {lbl} failed (exit {}): {}",
                        out.exit_code,
                        out.stderr.trim()
                    )));
                }
                if lbl != &env.label {
                    stopped_component_plists.push(env.plist_dir.join(format!("{lbl}.plist")));
                }
            }
            let detail = if stopped_any {
                if keep_ptyd {
                    format!(
                        "stopped {} dev.owo.* LaunchAgent(s) via launchctl bootout (kept {PTYD_LAUNCHD_LABEL})",
                        stop_labels.len()
                    )
                } else {
                    format!(
                        "stopped {} dev.owo.* LaunchAgent(s) via launchctl bootout",
                        stop_labels.len()
                    )
                }
            } else {
                "daemons were already stopped".to_owned()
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
                component_plists: stopped_component_plists,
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

/// Bootstraps `plist_path`. If the service is already loaded, boots it out and bootstraps again
/// so launchd reads the freshly written plist (`kickstart -k` would keep the cached one).
fn bootstrap_or_reload(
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
    if invoke(runner, &args, commands_run)?.success() {
        return Ok(());
    }
    let bootout_args = vec!["bootout".to_owned(), service_target.to_owned()];
    let bootout = invoke(runner, &bootout_args, commands_run)?;
    if !bootout.success() && !is_launchd_not_loaded(&bootout) {
        return Err(RpcError::Protocol(format!(
            "launchctl bootout {service_target} failed (exit {}): {}",
            bootout.exit_code,
            bootout.stderr.trim()
        )));
    }
    let mut last = None;
    for attempt in 0..RELOAD_BOOTSTRAP_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(RELOAD_RETRY_DELAY);
        }
        let retry = invoke(runner, &args, commands_run)?;
        if retry.success() {
            return Ok(());
        }
        last = Some(retry);
    }
    let (code, stderr) = last.map_or((0, String::new()), |o| (o.exit_code, o.stderr));
    Err(RpcError::Protocol(format!(
        "launchctl bootstrap {} failed after bootout (exit {code}): {}; {service_target} is now \
         unloaded, rerun `owo daemon install` to load it",
        plist_path.display(),
        stderr.trim()
    )))
}

fn write_and_reload_plist(
    env: &DaemonEnv,
    label: &str,
    path: &Path,
    xml: &str,
    runner: &mut dyn LaunchctlRunner,
    commands_run: &mut Vec<Vec<String>>,
) -> Result<(), RpcError> {
    write_atomic_0600_external(path, xml.as_bytes(), "plist")?;
    if label == env.label {
        prepare_owod_socket_for_launchd(&env.socket_path)?;
    }
    bootstrap_or_reload(
        runner,
        &env.domain(),
        &format!("{}/{label}", env.domain()),
        path,
        commands_run,
    )
}

fn bootout_and_remove_plist(
    runner: &mut dyn LaunchctlRunner,
    domain: &str,
    label: &str,
    path: &Path,
    commands_run: &mut Vec<Vec<String>>,
) -> Result<bool, RpcError> {
    let bootout_args = vec!["bootout".to_owned(), format!("{domain}/{label}")];
    let _ = invoke(runner, &bootout_args, commands_run)?;
    if check_not_symlink(path)?.is_some() {
        fs::remove_file(path)
            .map_err(|err| io_err(format!("remove retired plist '{}'", path.display()), err))?;
        return Ok(true);
    }
    Ok(false)
}

/// Resolves the canonical `owo` CLI path (`<owo_home>/global/releases/current/bin/owo`)
/// used by `dev.owo.updater.check.plist`, falling back to legacy `releases/current/owo`
/// only when `bin/owo` is absent and the legacy binary exists.
#[must_use]
pub fn resolve_canonical_owo_bin(owo_home: &Path) -> PathBuf {
    let current = owo_home.join("global").join("releases").join("current");
    let canonical = current.join("bin").join("owo");
    if canonical.exists() {
        return canonical;
    }
    let legacy = current.join("owo");
    if legacy.exists() {
        return legacy;
    }
    canonical
}

fn is_trusted_helper_entry(allow_root: bool, expected_uid: u32, uid: u32, mode: u32) -> bool {
    (mode & 0o022) == 0 && (uid == expected_uid || (allow_root && uid == 0))
}

fn apply_updater_env_overrides(
    env: &DaemonEnv,
    env_vars: &mut BTreeMap<String, String>,
) -> Result<(), RpcError> {
    let overrides = load_updater_env_overrides(&env.owo_home, &env.plist_dir)?;
    for (k, v) in overrides {
        if k == "PATH" {
            let merged = dedup_absolute_path_entries(
                std::env::split_paths(&v).chain(std::env::split_paths(
                    env_vars.get("PATH").map_or("", String::as_str),
                )),
            );
            if !merged.is_empty() {
                env_vars.insert("PATH".to_owned(), merged);
            }
        } else if !matches!(k.as_str(), "OWO_HOME" | "OWO_CTL_SOCK" | "OWO_UPDATER_EXEC") {
            env_vars.insert(k, v);
        }
    }
    Ok(())
}

fn render_env_vars_xml(env_vars: &BTreeMap<String, String>) -> String {
    let mut env_xml = String::new();
    for (k, v) in env_vars {
        env_xml.push_str(&format!(
            "    <key>{}</key>\n    <string>{}</string>\n",
            xml_escape(k),
            xml_escape(v)
        ));
    }
    env_xml
}

/// Resolves an installed, symlink-free `OwO Mux.app/Contents/Helpers/OwO Pty.app/Contents/MacOS/owo-ptyd`
/// executable from `roots.app_bundle_dirs` (fail-closed on traversal, symlinks, group/world-writable
/// bundle directories or files, setuid/setgid, untrusted UIDs, non-executable binaries, or
/// missing/mismatched `CFBundleIdentifier`).
#[must_use]
pub fn resolve_ptyd_helper_bundle_bin(roots: &ManifestDiscoveryRoots) -> Option<PathBuf> {
    let expected_uid = owo_ctl::transport::current_euid();
    for app_dir in &roots.app_bundle_dirs {
        if !app_dir.is_absolute() || reject_traversal(app_dir, "app_bundle_dir").is_err() {
            continue;
        }
        let allow_root = app_dir == Path::new("/Applications");
        let mux_app = app_dir.join(MUX_APP_BUNDLE_NAME);
        let mux_contents = mux_app.join("Contents");
        let helpers_dir = mux_contents.join("Helpers");
        let pty_app = helpers_dir.join(PTY_HELPER_APP_NAME);
        let pty_contents = pty_app.join("Contents");
        let pty_macos = pty_contents.join("MacOS");
        let info_plist = pty_contents.join("Info.plist");
        let exec_path = pty_macos.join("owo-ptyd");

        if check_no_symlink_components_under(app_dir, &info_plist).is_err()
            || check_no_symlink_components_under(app_dir, &exec_path).is_err()
        {
            continue;
        }
        let dir_chain_ok = [
            &mux_app,
            &mux_contents,
            &helpers_dir,
            &pty_app,
            &pty_contents,
            &pty_macos,
        ]
        .into_iter()
        .all(|dir| {
            fs::symlink_metadata(dir).ok().is_some_and(|meta| {
                !meta.file_type().is_symlink()
                    && meta.is_dir()
                    && is_trusted_helper_entry(
                        allow_root,
                        expected_uid,
                        meta.uid(),
                        meta.permissions().mode() & 0o7777,
                    )
            })
        });
        if !dir_chain_ok {
            continue;
        }
        let Ok(exec_file) = open_regular_nofollow(&exec_path) else {
            continue;
        };
        let Ok(exec_meta) = exec_file.metadata() else {
            continue;
        };
        let exec_uid = exec_meta.uid();
        let exec_mode = exec_meta.permissions().mode() & 0o7777;
        let required_exec_bit = if exec_uid == expected_uid { 0o100 } else { 0o001 };
        if !exec_meta.is_file()
            || (exec_mode & 0o6000) != 0
            || (exec_mode & required_exec_bit) == 0
            || !is_trusted_helper_entry(allow_root, expected_uid, exec_uid, exec_mode)
        {
            continue;
        }
        let Ok(plist_file) = open_regular_nofollow(&info_plist) else {
            continue;
        };
        let Ok(plist_meta) = plist_file.metadata() else {
            continue;
        };
        if !is_trusted_helper_entry(
            allow_root,
            expected_uid,
            plist_meta.uid(),
            plist_meta.permissions().mode() & 0o7777,
        ) {
            continue;
        }
        let mut raw_plist = String::new();
        if plist_file
            .take(MAX_PLIST_INSPECT_BYTES)
            .read_to_string(&mut raw_plist)
            .is_err()
        {
            continue;
        }
        if crate::doctor_backup::extract_plist_string_key(&raw_plist, "CFBundleIdentifier")
            .as_deref()
            != Some(PTY_HELPER_BUNDLE_ID)
        {
            continue;
        }
        return Some(exec_path);
    }
    None
}

/// Renders the canonical macOS scheduled `dev.owo.updater.check.plist` pointing at
/// `<owo_home>/global/releases/current/bin/owo updater check` with `AssociatedBundleIdentifiers`.
pub fn render_updater_check_plist(env: &DaemonEnv) -> Result<(PathBuf, String), RpcError> {
    reject_traversal(&env.owo_home, "OWO_HOME")?;
    reject_traversal(&env.socket_path, "owod socket path")?;

    let owo_bin = resolve_canonical_owo_bin(&env.owo_home);
    reject_traversal(&owo_bin, "owo binary path")?;
    let label = xml_escape(UPDATER_CHECK_LAUNCHD_LABEL);
    let bin = xml_escape(&owo_bin.display().to_string());
    let assoc_xml = render_associated_bundle_ids_xml(UPDATER_CHECK_LAUNCHD_LABEL, &[]);

    let mut env_vars: BTreeMap<String, String> = BTreeMap::new();
    env_vars.insert("OWO_HOME".to_owned(), env.owo_home.display().to_string());
    env_vars.insert(
        "OWO_CTL_SOCK".to_owned(),
        env.socket_path.display().to_string(),
    );
    env_vars.insert("PATH".to_owned(), env.path.clone());
    apply_updater_env_overrides(env, &mut env_vars)?;
    let env_xml = render_env_vars_xml(&env_vars);

    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
{assoc_xml}  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>updater</string>
    <string>check</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
{env_xml}  </dict>
  <key>StartCalendarInterval</key>
  <dict>
    <key>Minute</key>
    <integer>0</integer>
  </dict>
  <key>ProcessType</key>
  <string>Background</string>
</dict>
</plist>
"#
    );
    Ok((owo_bin, xml))
}

fn plan_component_plists_with_bins(
    env: &DaemonEnv,
    roots: &ManifestDiscoveryRoots,
) -> Result<Vec<(String, PathBuf, String, PathBuf)>, RpcError> {
    let mut labels: BTreeSet<String> = BTreeSet::from([env.label.clone()]);
    let mut planned = Vec::new();
    for manifest in discover_component_manifests_in_roots(roots)? {
        if !manifest.is_daemon_launch_agent() {
            continue;
        }
        let (Some(label), Some(mut bin_path)) = (
            manifest.launch_label.clone(),
            manifest.resolved_daemon_bin(),
        ) else {
            continue;
        };
        // Prefer the stable non-versioned `OwO Mux.app/Contents/Helpers/OwO Pty.app` helper bundle
        // when installed so macOS TCC keys `dev.owo.ptyd` by BundleID + unified DR instead of
        // versioned release paths (`#452`).
        if label == PTYD_LAUNCHD_LABEL {
            if let Some(helper_bin) = resolve_ptyd_helper_bundle_bin(roots) {
                bin_path = helper_bin;
            }
        }
        // Forward-compatible with #383 canonical `libexec/owo-updater` when manifest still says `owo-updater`.
        if label == UPDATER_LAUNCHD_LABEL && !bin_path.exists() {
            let libexec_alt = manifest.owning_root.join("libexec").join("owo-updater");
            if libexec_alt.exists() {
                bin_path = libexec_alt;
            }
        }
        if !labels.insert(label.clone()) {
            return Err(RpcError::InvalidArgument(format!(
                "duplicate LaunchAgent label '{label}' across discovered component manifests"
            )));
        }
        let xml = render_component_plist(env, &manifest, &bin_path)?;
        let path = env.plist_dir.join(format!("{label}.plist"));
        planned.push((label, path, xml, bin_path));
    }
    Ok(planned)
}

/// Collects all `dev.owo.*` LaunchAgent labels to boot out during `owo daemon stop`,
/// placing `env.label` (`dev.owo.owod`) last so dependent daemons disconnect cleanly first.
fn collect_dev_owo_stop_labels(
    env: &DaemonEnv,
    roots: &ManifestDiscoveryRoots,
    keep_ptyd: bool,
) -> Result<Vec<String>, RpcError> {
    let mut others: BTreeSet<String> = BTreeSet::new();

    if let Some(meta) = check_not_symlink(&env.plist_dir)? {
        if meta.is_dir() {
            for entry_res in fs::read_dir(&env.plist_dir)
                .map_err(|err| io_err(format!("read_dir '{}'", env.plist_dir.display()), err))?
            {
                let entry = entry_res.map_err(|err| {
                    io_err(format!("read_dir entry '{}'", env.plist_dir.display()), err)
                })?;
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("plist") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !stem.starts_with(DEV_OWO_LABEL_PREFIX) {
                    continue;
                }
                let extracted = open_regular_nofollow(&path).ok().and_then(|f| {
                    let mut raw = String::new();
                    f.take(MAX_PLIST_INSPECT_BYTES)
                        .read_to_string(&mut raw)
                        .ok()?;
                    extract_plist_label(&raw)
                });
                let candidate = extracted
                    .filter(|l| l.starts_with(DEV_OWO_LABEL_PREFIX) && validate_label(l).is_ok())
                    .or_else(|| validate_label(stem).ok().map(|()| stem.to_owned()));
                let Some(lbl) = candidate else {
                    continue;
                };
                if lbl != env.label && (!keep_ptyd || lbl != PTYD_LAUNCHD_LABEL) {
                    others.insert(lbl);
                }
            }
        }
    }

    if let Ok(manifests) = discover_component_manifests_in_roots(roots) {
        for manifest in manifests {
            if let Some(lbl) = manifest.launch_label {
                if lbl.starts_with(DEV_OWO_LABEL_PREFIX)
                    && lbl != env.label
                    && (!keep_ptyd || lbl != PTYD_LAUNCHD_LABEL)
                    && validate_label(&lbl).is_ok()
                {
                    others.insert(lbl);
                }
            }
        }
    }

    let mut ordered: Vec<String> = others.into_iter().collect();
    if !keep_ptyd || env.label != PTYD_LAUNCHD_LABEL {
        ordered.push(env.label.clone());
    }
    Ok(ordered)
}

/// Structurally checks whether an installed plist matches the rendered canonical plist without
/// triggering false drift (or killing live `owo-ptyd` terminals) when the calling shell has a
/// slightly different transient `$PATH`.
fn plist_drift_reasons(
    env: &DaemonEnv,
    label: &str,
    raw: &str,
    canonical_xml: &str,
    expected_bin: &Path,
) -> (Vec<String>, bool) {
    let mut reasons = Vec::new();
    let mut bin_changed = false;

    if extract_plist_label(raw).as_deref() != Some(label) {
        reasons.push("Label does not match expected service".to_owned());
    }
    let cur_prog = extract_plist_string_array(raw, "ProgramArguments");
    let expected_bin_str = expected_bin.display().to_string();
    if cur_prog.first().map(String::as_str) != Some(expected_bin_str.as_str()) {
        reasons.push(format!(
            "ProgramArguments binary differs from '{}'",
            expected_bin.display()
        ));
        bin_changed = true;
    } else if label == UPDATER_CHECK_LAUNCHD_LABEL {
        let expected_prog = extract_plist_string_array(canonical_xml, "ProgramArguments");
        if cur_prog != expected_prog {
            reasons.push("dev.owo.updater.check ProgramArguments drifted".to_owned());
        }
    }
    if label == UPDATER_CHECK_LAUNCHD_LABEL && !raw.contains("<key>StartCalendarInterval</key>") {
        reasons.push("dev.owo.updater.check missing StartCalendarInterval".to_owned());
    }

    let expected_assoc = extract_plist_string_array(canonical_xml, "AssociatedBundleIdentifiers");
    let cur_assoc = extract_plist_string_array(raw, "AssociatedBundleIdentifiers");
    if cur_assoc.is_empty() {
        reasons.push("missing AssociatedBundleIdentifiers".to_owned());
    } else if !expected_assoc.iter().all(|id| cur_assoc.contains(id)) {
        reasons.push("AssociatedBundleIdentifiers missing required bundle ID(s)".to_owned());
    }

    let cur_env = extract_plist_env_vars(raw);
    let expected_env = extract_plist_env_vars(canonical_xml);
    let expected_owo_bin = env
        .owo_home
        .join("global")
        .join("releases")
        .join("current")
        .join("bin")
        .display()
        .to_string();
    match cur_env.get("PATH") {
        None => reasons.push("missing EnvironmentVariables.PATH".to_owned()),
        Some(path_val) => {
            let entries: Vec<&str> = path_val.split(':').collect();
            let has_usr_bin = entries.contains(&"/usr/bin");
            let has_owo_or_exact =
                entries.contains(&expected_owo_bin.as_str()) || expected_env.get("PATH") == Some(path_val);
            if !has_usr_bin || !has_owo_or_exact {
                reasons.push("EnvironmentVariables.PATH is incomplete or stale".to_owned());
            }
        }
    }
    if cur_env.get("OWO_HOME") != expected_env.get("OWO_HOME")
        || cur_env.get("OWO_CTL_SOCK") != expected_env.get("OWO_CTL_SOCK")
    {
        reasons.push("EnvironmentVariables OWO_HOME/OWO_CTL_SOCK drifted".to_owned());
    }
    if label == UPDATER_LAUNCHD_LABEL {
        for (k, v) in &expected_env {
            if k != "PATH" && cur_env.get(k) != Some(v) {
                reasons.push(format!("dev.owo.updater env '{k}' drifted"));
                break;
            }
        }
        if !raw.contains("<key>AbandonProcessGroup</key>") {
            reasons.push("dev.owo.updater missing AbandonProcessGroup".to_owned());
        }
    }
    if label == env.label {
        let sock_str = env.socket_path.display().to_string();
        if !raw.contains("<key>SockPathName</key>") || !raw.contains(&sock_str) {
            reasons.push("Sockets.owod.SockPathName drifted".to_owned());
        }
    }
    let expected_process_type =
        crate::doctor_backup::extract_plist_string_key(canonical_xml, "ProcessType");
    let cur_process_type = crate::doctor_backup::extract_plist_string_key(raw, "ProcessType");
    if cur_process_type != expected_process_type {
        reasons.push(format!(
            "ProcessType drifted (found {}, expected {})",
            cur_process_type.as_deref().unwrap_or("missing"),
            expected_process_type.as_deref().unwrap_or("missing")
        ));
    }
    (reasons, bin_changed)
}

/// Comprehensive `owo doctor` LaunchAgent health check and `--fix` remediation:
/// - Verifies missing, stale, or drifted plists (structurally checking `Label`, binary path,
///   `PATH`, `ProcessType`, `AssociatedBundleIdentifiers`, and `updater-env.json` preservation)
///   and `0600` mode.
/// - Protects active `dev.owo.ptyd` terminal sessions from unnecessary `bootout` when only
///   non-binary plist metadata changes.
/// - Optionally checks `launchctl print gui/<uid>/<label>` loaded state (`check_loaded`).
/// - Sweeps retired/conflicting plists (`dev.owo.control-ui`, `com.owo.*`, socket conflicts).
pub fn check_launch_agents_full(
    env: &DaemonEnv,
    roots: &ManifestDiscoveryRoots,
    fix: bool,
    runner: &mut dyn LaunchctlRunner,
    check_loaded: bool,
) -> Vec<DoctorCheckResult> {
    if let Err(err) = reject_traversal(&env.plist_dir, "LaunchAgents directory")
        .and_then(|()| check_not_symlink(&env.plist_dir).map(|_| ()))
    {
        return vec![DoctorCheckResult {
            id: "launchd.dir".to_owned(),
            status: "failed".to_owned(),
            target: Some(env.plist_dir.display().to_string()),
            message: format!("LaunchAgents directory rejected: {err}"),
            fix_hint: Some("Replace symlinked ~/Library/LaunchAgents with a real directory".to_owned()),
        }];
    }

    let planned = render_owod_plist(env).and_then(|hub| {
        let mut all = vec![(env.label.clone(), env.plist_path(), hub, env.owod_bin.clone())];
        all.extend(plan_component_plists_with_bins(env, roots)?);
        let updater_check_path = env
            .plist_dir
            .join(format!("{UPDATER_CHECK_LAUNCHD_LABEL}.plist"));
        // Include installed (or symlinked) `dev.owo.updater.check.plist` so `owo doctor`
        // catches legacy `current/owo` paths, missing `AssociatedBundleIdentifiers`, or symlinks.
        let updater_check_present_or_symlink = match check_not_symlink(&updater_check_path) {
            Ok(Some(_)) | Err(_) => true,
            Ok(None) => false,
        };
        if updater_check_present_or_symlink {
            let (owo_bin, check_xml) = render_updater_check_plist(env)?;
            all.push((
                UPDATER_CHECK_LAUNCHD_LABEL.to_owned(),
                updater_check_path,
                check_xml,
                owo_bin,
            ));
        }
        Ok(all)
    });
    let planned = match planned {
        Ok(planned) => planned,
        Err(err) => {
            return vec![DoctorCheckResult {
                id: "launchd.render".to_owned(),
                status: "failed".to_owned(),
                target: Some(env.plist_dir.display().to_string()),
                message: format!("could not render LaunchAgent plists: {err}"),
                fix_hint: Some("Fix the reported manifest, then rerun `owo doctor`".to_owned()),
            }];
        }
    };

    let active_labels: BTreeSet<String> = planned.iter().map(|(l, _, _, _)| l.clone()).collect();
    let mut checks = Vec::new();
    let expected_uid = owo_ctl::transport::current_euid();

    for (label, path, xml, bin_path) in &planned {
        let plist_check_id = format!("launchd.{label}.plist");
        let target_str = Some(path.display().to_string());
        let plist_present: bool;

        match check_not_symlink(path) {
            Err(err) => {
                checks.push(DoctorCheckResult {
                    id: plist_check_id,
                    status: "failed".to_owned(),
                    target: target_str,
                    message: format!("LaunchAgent plist symlink rejected: {err}"),
                    fix_hint: Some(
                        "Remove the symlinked plist and run `owo daemon install`".to_owned(),
                    ),
                });
                continue;
            }
            Ok(None) => {
                if !bin_path.exists() {
                    checks.push(DoctorCheckResult {
                        id: plist_check_id,
                        status: "warn".to_owned(),
                        target: target_str,
                        message: format!(
                            "LaunchAgent plist not installed and binary '{}' is not staged yet",
                            bin_path.display()
                        ),
                        fix_hint: Some(
                            "Stage binaries and run `owo daemon install` or `owo doctor --fix`"
                                .to_owned(),
                        ),
                    });
                    continue;
                }
                if fix {
                    let install_res = runner.check_host_write(&env.plist_dir).and_then(|()| {
                        let mut cmds = Vec::new();
                        write_and_reload_plist(env, label, path, xml, runner, &mut cmds)
                    });
                    match install_res {
                        Ok(()) => {
                            plist_present = true;
                            checks.push(DoctorCheckResult {
                                id: plist_check_id,
                                status: "fixed".to_owned(),
                                target: target_str,
                                message: "installed missing LaunchAgent plist at 0600 and bootstrapped"
                                    .to_owned(),
                                fix_hint: None,
                            });
                        }
                        Err(err) => {
                            checks.push(DoctorCheckResult {
                                id: plist_check_id,
                                status: "failed".to_owned(),
                                target: target_str,
                                message: format!("failed to install missing LaunchAgent plist: {err}"),
                                fix_hint: Some("Run `owo daemon install`".to_owned()),
                            });
                            continue;
                        }
                    }
                } else {
                    checks.push(DoctorCheckResult {
                        id: plist_check_id,
                        status: "failed".to_owned(),
                        target: target_str,
                        message: "LaunchAgent plist is missing".to_owned(),
                        fix_hint: Some("Run `owo doctor --fix` or `owo daemon install`".to_owned()),
                    });
                    continue;
                }
            }
            Ok(Some(_)) => {
                plist_present = true;
                let file = match open_regular_nofollow(path) {
                    Ok(f) => f,
                    Err(err) => {
                        checks.push(DoctorCheckResult {
                            id: plist_check_id,
                            status: "failed".to_owned(),
                            target: target_str,
                            message: format!("failed to open LaunchAgent plist: {err}"),
                            fix_hint: Some("Run `owo daemon install`".to_owned()),
                        });
                        continue;
                    }
                };
                let meta = match file.metadata() {
                    Ok(m) => m,
                    Err(err) => {
                        checks.push(DoctorCheckResult {
                            id: plist_check_id,
                            status: "failed".to_owned(),
                            target: target_str,
                            message: format!("failed to fstat LaunchAgent plist: {err}"),
                            fix_hint: Some("Run `owo daemon install`".to_owned()),
                        });
                        continue;
                    }
                };
                let uid = meta.uid();
                let mode = meta.permissions().mode() & 0o7777;
                if uid != expected_uid || (mode & 0o022) != 0 {
                    checks.push(DoctorCheckResult {
                        id: plist_check_id,
                        status: "failed".to_owned(),
                        target: target_str,
                        message: format!(
                            "LaunchAgent plist has insecure ownership/mode (uid={uid}, expected={expected_uid}, mode={mode:04o})"
                        ),
                        fix_hint: Some(
                            "Inspect plist for tampering, fix ownership/mode manually, then rerun `owo doctor`"
                                .to_owned(),
                        ),
                    });
                    continue;
                }
                let mut raw = String::new();
                if let Err(err) = file
                    .take(MAX_PLIST_INSPECT_BYTES)
                    .read_to_string(&mut raw)
                    .map_err(|err| io_err(format!("read plist '{}'", path.display()), err))
                {
                    checks.push(DoctorCheckResult {
                        id: plist_check_id,
                        status: "failed".to_owned(),
                        target: target_str,
                        message: format!("failed to read LaunchAgent plist: {err}"),
                        fix_hint: Some("Run `owo daemon install`".to_owned()),
                    });
                    continue;
                }

                let (mut drift_reasons, bin_changed) =
                    plist_drift_reasons(env, label, &raw, xml, bin_path);
                let content_current = drift_reasons.is_empty();
                let mode_ok = mode == 0o600;
                if content_current && mode_ok {
                    checks.push(DoctorCheckResult {
                        id: plist_check_id,
                        status: "ok".to_owned(),
                        target: target_str,
                        message: "LaunchAgent plist is current at 0600 with PATH and AssociatedBundleIdentifiers"
                            .to_owned(),
                        fix_hint: None,
                    });
                } else if fix {
                    if !content_current && bin_changed && !bin_path.exists() {
                        checks.push(DoctorCheckResult {
                            id: plist_check_id,
                            status: "failed".to_owned(),
                            target: target_str,
                            message: format!(
                                "refusing to overwrite LaunchAgent plist with nonexistent binary '{}'",
                                bin_path.display()
                            ),
                            fix_hint: Some(
                                "Stage the target binary first, then rerun `owo doctor --fix`"
                                    .to_owned(),
                            ),
                        });
                        continue;
                    }
                    let repair_res = runner.check_host_write(&env.plist_dir).and_then(|()| {
                        if !content_current {
                            if label == PTYD_LAUNCHD_LABEL {
                                // Never boot out a live `owo-ptyd` inside `owo doctor --fix`
                                // (which would kill active terminal sessions and could terminate
                                // `owo doctor --fix` itself if invoked from inside OwO Mux);
                                // update disk atomically at 0600 so the next idle reload or
                                // explicit `owo daemon install` activates the updated plist.
                                write_atomic_0600_external(path, xml.as_bytes(), "plist")
                            } else {
                                let mut cmds = Vec::new();
                                write_and_reload_plist(env, label, path, xml, runner, &mut cmds)
                            }
                        } else {
                            harden_regular_file_0600(path)
                        }
                    });
                    match repair_res {
                        Ok(()) => checks.push(DoctorCheckResult {
                            id: plist_check_id,
                            status: "fixed".to_owned(),
                            target: target_str,
                            message: if !content_current {
                                if label == PTYD_LAUNCHD_LABEL {
                                    if bin_changed {
                                        format!(
                                            "updated dev.owo.ptyd plist at 0600 to '{}' (kept live PTY sessions running; run `owo daemon install` from outside Mux or restart when idle to activate)",
                                            bin_path.display()
                                        )
                                    } else {
                                        "updated dev.owo.ptyd plist at 0600 (kept live PTY sessions running)"
                                            .to_owned()
                                    }
                                } else {
                                    "re-rendered stale LaunchAgent plist at 0600 and reloaded"
                                        .to_owned()
                                }
                            } else {
                                format!("tightened LaunchAgent plist mode from {mode:04o} to 0600")
                            },
                            fix_hint: None,
                        }),
                        Err(err) => {
                            checks.push(DoctorCheckResult {
                                id: plist_check_id,
                                status: "failed".to_owned(),
                                target: target_str,
                                message: format!("failed to repair LaunchAgent plist: {err}"),
                                fix_hint: Some("Run `owo daemon install`".to_owned()),
                            });
                            continue;
                        }
                    }
                } else {
                    if !mode_ok {
                        drift_reasons.insert(0, format!("mode is {mode:04o}, expected 0600"));
                    }
                    checks.push(DoctorCheckResult {
                        id: plist_check_id,
                        status: "failed".to_owned(),
                        target: target_str,
                        message: format!(
                            "LaunchAgent plist needs repair: {}",
                            drift_reasons.join("; ")
                        ),
                        fix_hint: Some("Run `owo doctor --fix` or `owo daemon install`".to_owned()),
                    });
                }
            }
        }

        if check_loaded && plist_present {
            let loaded_id = format!("launchd.{label}.loaded");
            let service_target = format!("{}/{label}", env.domain());
            let mut cmds = Vec::new();
            match invoke(runner, &["print".to_owned(), service_target.clone()], &mut cmds) {
                Ok(out) if out.success() => checks.push(DoctorCheckResult {
                    id: loaded_id,
                    status: "ok".to_owned(),
                    target: Some(service_target),
                    message: first_non_empty_line(&out.stdout)
                        .unwrap_or("loaded in launchd")
                        .to_owned(),
                    fix_hint: None,
                }),
                Ok(_) if fix => {
                    let boot_res = runner.check_host_write(&env.plist_dir).and_then(|()| {
                        if label == &env.label {
                            prepare_owod_socket_for_launchd(&env.socket_path)?;
                        }
                        bootstrap_or_reload(runner, &env.domain(), &service_target, path, &mut cmds)
                    });
                    match boot_res {
                        Ok(()) => checks.push(DoctorCheckResult {
                            id: loaded_id,
                            status: "fixed".to_owned(),
                            target: Some(service_target),
                            message: "bootstrapped unloaded LaunchAgent into launchd".to_owned(),
                            fix_hint: None,
                        }),
                        Err(err) => checks.push(DoctorCheckResult {
                            id: loaded_id,
                            status: "failed".to_owned(),
                            target: Some(service_target),
                            message: format!("failed to bootstrap LaunchAgent: {err}"),
                            fix_hint: Some("Run `owo daemon install`".to_owned()),
                        }),
                    }
                }
                Ok(out) => checks.push(DoctorCheckResult {
                    id: loaded_id,
                    status: "failed".to_owned(),
                    target: Some(service_target),
                    message: format!(
                        "LaunchAgent is not loaded in launchd (exit {}): {}",
                        out.exit_code,
                        out.stderr.trim()
                    ),
                    fix_hint: Some("Run `owo doctor --fix` or `owo daemon start`".to_owned()),
                }),
                Err(err) => checks.push(DoctorCheckResult {
                    id: loaded_id,
                    status: "failed".to_owned(),
                    target: Some(service_target),
                    message: format!("launchctl print failed: {err}"),
                    fix_hint: Some("Check launchctl access and rerun `owo doctor`".to_owned()),
                }),
            }
        }
    }

    // Sweep retired/conflicting plists (`dev.owo.control-ui`, `com.owo.*`, socket conflicts).
    match find_retired_or_conflicting_plists(&env.plist_dir, &active_labels) {
        Err(err) => checks.push(DoctorCheckResult {
            id: "launchd.retired".to_owned(),
            status: "failed".to_owned(),
            target: Some(env.plist_dir.display().to_string()),
            message: format!("failed to scan for retired LaunchAgent plists: {err}"),
            fix_hint: Some("Inspect ~/Library/LaunchAgents permissions".to_owned()),
        }),
        Ok(retired) if retired.is_empty() => checks.push(DoctorCheckResult {
            id: "launchd.retired".to_owned(),
            status: "ok".to_owned(),
            target: Some(env.plist_dir.display().to_string()),
            message: "no retired or conflicting LaunchAgent plists found".to_owned(),
            fix_hint: None,
        }),
        Ok(retired) => {
            for (retired_label, retired_path) in retired {
                let check_id = format!("launchd.retired.{retired_label}");
                let target_str = Some(retired_path.display().to_string());
                if !fix {
                    checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: target_str,
                        message: format!(
                            "retired or conflicting LaunchAgent plist '{retired_label}' present"
                        ),
                        fix_hint: Some(
                            "Run `owo doctor --fix` or `owo daemon install` to boot out and remove it"
                                .to_owned(),
                        ),
                    });
                    continue;
                }
                let sweep_res = runner.check_host_write(&env.plist_dir).and_then(|()| {
                    let mut cmds = Vec::new();
                    bootout_and_remove_plist(
                        runner,
                        &env.domain(),
                        &retired_label,
                        &retired_path,
                        &mut cmds,
                    )
                    .map(|_| ())
                });
                match sweep_res {
                    Ok(()) => checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "fixed".to_owned(),
                        target: target_str,
                        message: format!(
                            "booted out and removed retired LaunchAgent plist '{retired_label}'"
                        ),
                        fix_hint: None,
                    }),
                    Err(err) => checks.push(DoctorCheckResult {
                        id: check_id,
                        status: "failed".to_owned(),
                        target: target_str,
                        message: format!(
                            "failed to remove retired LaunchAgent plist '{retired_label}': {err}"
                        ),
                        fix_hint: Some(format!(
                            "Manually boot out and remove '{}'",
                            retired_path.display()
                        )),
                    }),
                }
            }
        }
    }

    checks
}

/// `owo doctor` check: flags each installed OwO LaunchAgent plist whose `EnvironmentVariables`
/// lacks `PATH`. With `fix`, re-renders it at `0600` and reloads it. Skips plists that are not
/// installed. Every problem becomes a failed check, so doctor itself never aborts here.
pub fn check_launch_agent_paths(
    env: &DaemonEnv,
    roots: &ManifestDiscoveryRoots,
    fix: bool,
    runner: &mut dyn LaunchctlRunner,
) -> Vec<DoctorCheckResult> {
    let planned = render_owod_plist(env).and_then(|hub| {
        let mut all = vec![(env.label.clone(), env.plist_path(), hub)];
        all.extend(
            plan_component_plists_with_bins(env, roots)?
                .into_iter()
                .map(|(l, p, x, _)| (l, p, x)),
        );
        Ok(all)
    });
    let planned = match planned {
        Ok(planned) => planned,
        Err(err) => {
            return vec![DoctorCheckResult {
                id: "launchd.render".to_owned(),
                status: "failed".to_owned(),
                target: Some(env.plist_dir.display().to_string()),
                message: format!("could not render LaunchAgent plists: {err}"),
                fix_hint: Some("Fix the reported manifest, then rerun `owo doctor`".to_owned()),
            }];
        }
    };
    planned
        .into_iter()
        .filter_map(|(label, path, xml)| {
            let (status, message) = match check_plist_path(env, &label, &path, &xml, fix, runner) {
                Ok(None) => return None,
                Ok(Some(outcome)) => outcome,
                Err(err) => ("failed", err.to_string()),
            };
            Some(DoctorCheckResult {
                id: format!("launchd.{label}.path"),
                status: status.to_owned(),
                target: Some(path.display().to_string()),
                message,
                fix_hint: (status == "failed").then(|| {
                    "Run `owo doctor --fix`, or `owo daemon install` if the plist drifted in other fields"
                        .to_owned()
                }),
            })
        })
        .collect()
}

/// Returns `None` when the plist is not installed, else the check status and message.
fn check_plist_path(
    env: &DaemonEnv,
    label: &str,
    path: &Path,
    xml: &str,
    fix: bool,
    runner: &mut dyn LaunchctlRunner,
) -> Result<Option<(&'static str, String)>, RpcError> {
    if check_not_symlink(path)?.is_none() {
        return Ok(None);
    }
    let mut raw = String::new();
    open_regular_nofollow(path)?
        .take(MAX_PLIST_INSPECT_BYTES)
        .read_to_string(&mut raw)
        .map_err(|err| io_err(format!("read plist '{}'", path.display()), err))?;
    if raw.contains("<key>PATH</key>") {
        return Ok(Some((
            "ok",
            "LaunchAgent sets EnvironmentVariables.PATH".to_owned(),
        )));
    }
    // Only a plist whose sole drift is the missing PATH is safe to re-render: anything else was
    // installed from a different environment (another OWO_HOME, binary or manifest).
    let path_entry = format!(
        "    <key>PATH</key>\n    <string>{}</string>\n",
        xml_escape(&env.path)
    );
    if raw != xml.replacen(&path_entry, "", 1) {
        return Ok(Some((
            "failed",
            "LaunchAgent has no EnvironmentVariables.PATH and differs from this environment's \
             rendering in other fields; run `owo daemon install` to re-render it deliberately"
                .to_owned(),
        )));
    }
    if !fix {
        return Ok(Some((
            "failed",
            "LaunchAgent has no EnvironmentVariables.PATH, so launchd's bare PATH hides user CLIs"
                .to_owned(),
        )));
    }
    runner.check_host_write(&env.plist_dir)?;
    write_atomic_0600_external(path, xml.as_bytes(), "plist")?;
    let mut commands_run = Vec::new();
    bootstrap_or_reload(
        runner,
        &env.domain(),
        &format!("{}/{label}", env.domain()),
        path,
        &mut commands_run,
    )?;
    Ok(Some((
        "fixed",
        format!(
            "re-rendered and reloaded LaunchAgent with PATH={}",
            env.path
        ),
    )))
}

/// Finds retired (`dev.owo.control-ui`, `com.owo.*`) or socket-conflicting plists in `plist_dir`.
pub fn find_retired_or_conflicting_plists(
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
        if active_labels.contains(stem) || stem == UPDATER_CHECK_LAUNCHD_LABEL {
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
                claims_owo_socket = plist_claims_owo_socket(&raw);
            }
        }
        if let Some(ref lbl) = extracted_label {
            if active_labels.contains(lbl) || lbl == UPDATER_CHECK_LAUNCHD_LABEL {
                continue;
            }
        }
        if is_legacy_name || claims_owo_socket {
            let label = extracted_label
                .filter(|l| validate_label(l).is_ok())
                .or_else(|| validate_label(stem).ok().map(|()| stem.to_owned()));
            if let Some(label) = label {
                retired.push((label, path));
            }
        }
    }
    Ok(retired)
}

/// Returns `true` only when a plist declares a `launchd` `SockPathName` entry
/// claiming `owod.sock` or `broker.sock` (never matching `OWO_CTL_SOCK` environment variables).
fn plist_claims_owo_socket(xml: &str) -> bool {
    let mut rest = xml;
    while let Some(idx) = rest.find("<key>SockPathName</key>") {
        rest = &rest[idx + "<key>SockPathName</key>".len()..];
        let Some(open_idx) = rest.find("<string>") else {
            break;
        };
        if rest[..open_idx].contains("<key>") {
            continue;
        }
        let after_open = &rest[open_idx + "<string>".len()..];
        let Some(close_idx) = after_open.find("</string>") else {
            break;
        };
        let sock_path = after_open[..close_idx].trim();
        if sock_path.contains("owod.sock") || sock_path.contains("broker.sock") {
            return true;
        }
        rest = &after_open[close_idx + "</string>".len()..];
    }
    false
}

/// Ensures `socket_path.parent()` exists with `0700` permissions and unlinks any stale
/// `ECONNREFUSED` socket at `socket_path` before `launchd` bootstraps `dev.owo.owod.plist`.
fn prepare_owod_socket_for_launchd(socket_path: &Path) -> Result<(), RpcError> {
    reject_traversal(socket_path, "owod socket path")?;
    if let Some(parent) = socket_path.parent() {
        ensure_socket_dir(parent).map_err(RpcError::Ctl)?;
    }
    if let Some(meta) = check_not_symlink(socket_path)? {
        if meta.file_type().is_socket()
            && matches!(
                UnixStream::connect(socket_path),
                Err(err) if err.kind() == io::ErrorKind::ConnectionRefused
            )
        {
            match fs::remove_file(socket_path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(io_err(
                        format!("remove stale socket '{}'", socket_path.display()),
                        err,
                    ));
                }
            }
        }
    }
    Ok(())
}

fn extract_plist_label(xml: &str) -> Option<String> {
    crate::doctor_backup::extract_plist_string_key(xml, "Label")
}

/// Derives `<install_prefix>` from a binary path under `bin/`, `libexec/`, or `releases/<rev>/`.
#[must_use]
pub fn derive_prefix_from_bin(bin_path: &Path) -> Option<PathBuf> {
    let parent = bin_path.parent()?;
    let name = parent.file_name().and_then(|n| n.to_str())?;
    if matches!(name, "bin" | "libexec") {
        return parent.parent().map(Path::to_path_buf);
    }
    let grandparent_name = parent
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str());
    if grandparent_name == Some("releases") {
        return Some(parent.to_path_buf());
    }
    None
}

/// CLI entrypoint for `owo daemon <install|start|stop|restart|status>`.
pub fn run_daemon_cli<W: Write>(args: &[String], stdout: &mut W) -> Result<(), RpcError> {
    let action = parse_daemon_args(args)?;
    let env = DaemonEnv::from_system_env()?;
    if !matches!(action, DaemonAction::Install { dry_run: true }) {
        check_launchd_allowed(
            &env.plist_dir,
            std::env::var_os(OWO_LAUNCHCTL_ENV).as_deref(),
            std::env::var_os("HOME").as_deref(),
        )?;
    }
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
    matches!(out.exit_code, 3 | 113)
        || out.stderr.contains("Could not find service")
        || out.stderr.contains("Could not find specified service")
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
    let release_current = owo_home.join("global").join("releases").join("current");
    let canonical_bin = release_current.join("bin").join("owod");
    if canonical_bin.exists() {
        return canonical_bin;
    }
    let legacy_release_bin = release_current.join("owod");
    if legacy_release_bin.exists() {
        return legacy_release_bin;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("owod");
            if sibling.exists() {
                return sibling;
            }
        }
    }
    canonical_bin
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
