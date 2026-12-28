//! Read-only, TOCTOU-safe `owo-component.json` discovery, schema validation, and bundle-aware
//! target path resolution shared across `owod` and `owo-cli`.
//!
//! Security invariants:
//! - Zone B1 compliant: zero network crates, zero std network APIs, zero new dependencies.
//! - Zero `unwrap`/`expect`/`panic` (`RULE-025`).
//! - `O_NOFOLLOW | O_NONBLOCK` + `fstat` regular-file verification + `<= 64 KiB` FD read + JSON
//!   depth limit.
//! - Lexical trailing-`/` and `/.` normalization before `lstat`/`read_link` to prevent symlink
//!   refusal bypasses on boundary dirs (`global/components`), `.app`/`Contents`/`Resources`
//!   chains, `releases/current`, and target resolution paths.
//! - Strict UID / `0o022` permission checks with `/Applications` root-owner rule.
//! - Fail-closed on same-root duplicate `service_id`; first-wins across distinct roots.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::MAX_JSON_DEPTH;
use crate::codec::check_json_depth;
use crate::error::CtlError;
use crate::model::{
    is_valid_config_key, is_valid_service_id, ComponentInfo, ComponentState, JournalPolicy,
    MAX_REDACT_ARGS,
};
use crate::transport::current_euid;

/// Canonical filename for component manifests inside `.app/Contents/Resources/`.
pub const COMPONENT_MANIFEST_FILENAME: &str = "owo-component.json";

/// Canonical v2 component manifest schema version.
pub const COMPONENT_MANIFEST_SCHEMA_VERSION: u64 = 2;

/// Hard maximum size accepted for a component manifest (`64 KiB`).
pub const MAX_COMPONENT_MANIFEST_BYTES: u64 = 64 * 1024;

/// Environment variable overriding `.app` bundle discovery directories (`""` disables `.app`
/// scanning; colon-separated absolute paths override `/Applications` + `$HOME/Applications`).
pub const ENV_APP_BUNDLE_DIRS: &str = "OWO_APP_BUNDLE_DIRS";

/// Environment variable specifying an explicit install prefix.
pub const ENV_OWO_PREFIX: &str = "OWO_PREFIX";

const MAX_LAUNCH_ARGS: usize = 32;
const MAX_LAUNCH_ENV_ENTRIES: usize = 32;
const MAX_LAUNCH_STRING_BYTES: usize = 256;
const MAX_ASSOCIATED_BUNDLE_IDS: usize = 16;
const MAX_REL_PATH_BYTES: usize = 256;
const MAX_DISPLAY_NAME_CHARS: usize = 64;

/// Controls strictness of top-level required fields during component manifest parsing.
///
/// Security checks (forbidden side-socket fields, path traversal, bundle/label/arg/env
/// validation, size cap, JSON depth, `O_NOFOLLOW`, UID/mode) are enforced identically in both
/// modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ManifestParseMode {
    /// Strict v2 validation (`owo-cli`): requires `schema_version == 2`, `service_id`,
    /// non-empty `version`, and a `launch` object.
    #[default]
    StrictV2,
    /// Optional-field mode (`owod` legacy test fixtures): requires valid `service_id`, while
    /// allowing `schema_version`, `version`, and `launch` to be omitted (still strictly validated
    /// whenever present).
    OptionalFields,
}

/// Parsed `launch.keep_alive` policy supporting both booleans and `launchd`-style
/// `{"SuccessfulExit": <bool>}` dictionaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeepAlivePolicy {
    Bool(bool),
    SuccessfulExit(bool),
}

impl Default for KeepAlivePolicy {
    fn default() -> Self {
        Self::Bool(false)
    }
}

impl KeepAlivePolicy {
    /// Returns `true` when supervision should restart the component on unexpected exit
    /// (`true` for `Bool(true)` and `SuccessfulExit(false)`).
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        match self {
            Self::Bool(b) => b,
            Self::SuccessfulExit(successful_exit) => !successful_exit,
        }
    }
}

/// Parsed macOS `launchd` `ProcessType` scheduling hint (`launch.process_type`).
///
/// Defaults to [`ProcessType::Background`] when omitted from a component manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ProcessType {
    Interactive,
    Standard,
    Adaptive,
    #[default]
    Background,
}

impl ProcessType {
    /// Parses a case-sensitive `launch.process_type` string, failing closed on unknown values.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "Interactive" => Some(Self::Interactive),
            "Standard" => Some(Self::Standard),
            "Adaptive" => Some(Self::Adaptive),
            "Background" => Some(Self::Background),
            _ => None,
        }
    }

    /// Returns the canonical macOS `launchd` plist value for this `ProcessType`.
    #[must_use]
    pub const fn as_plist_str(self) -> &'static str {
        match self {
            Self::Interactive => "Interactive",
            Self::Standard => "Standard",
            Self::Adaptive => "Adaptive",
            Self::Background => "Background",
        }
    }
}

/// Typed, validated `launch` specification parsed from `owo-component.json` alongside its
/// resolved owning root and optional `.app` bundle path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentLaunchSpec {
    pub label: Option<String>,
    pub bin_rel: Option<String>,
    pub executable_rel: Option<String>,
    pub bundle_name: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub keep_alive: KeepAlivePolicy,
    pub run_at_load: bool,
    pub on_demand: bool,
    pub process_type: ProcessType,
    pub associated_bundle_identifiers: Vec<String>,
    pub owning_root: PathBuf,
    pub app_bundle_path: Option<PathBuf>,
}

impl ComponentLaunchSpec {
    /// Returns `true` when this component declares at least one cold-startable target
    /// (`launch.label`, prefix-relative binary, or `.app` bundle).
    #[must_use]
    pub fn is_launchable(&self) -> bool {
        self.label.is_some()
            || self.bin_rel.is_some()
            || self.executable_rel.is_some()
            || self.app_bundle_path.is_some()
            || self.bundle_name.is_some()
    }

    /// Returns `true` when this component is launchable and requests supervision
    /// (`keep_alive` or `run_at_load`).
    #[must_use]
    pub fn is_supervisable(&self) -> bool {
        self.is_launchable() && (self.keep_alive.is_enabled() || self.run_at_load)
    }

    /// Returns the preferred prefix-relative executable target (`launch.bin_rel` over
    /// `launch.executable_rel` / top-level `executable_rel`).
    #[must_use]
    pub fn target_rel(&self) -> Option<&str> {
        self.bin_rel.as_deref().or(self.executable_rel.as_deref())
    }

    /// Resolves `rel` against this launch spec's `owning_root`, `app_bundle_path`, and
    /// `bundle_name` across `app_bundle_dirs`, handling `releases/current` and shadowed `.app`
    /// bundles fail-closed.
    pub fn resolve_target_path(
        &self,
        rel: &str,
        app_bundle_dirs: &[PathBuf],
    ) -> Result<ResolvedTargetPath, CtlError> {
        resolve_target_path(
            &self.owning_root,
            self.app_bundle_path.as_deref(),
            self.bundle_name.as_deref(),
            rel,
            app_bundle_dirs,
        )
    }

    /// Resolves the executable path (`bin_rel` or `executable_rel`) using the unified
    /// bundle-aware target resolver.
    pub fn resolved_executable_with(
        &self,
        app_bundle_dirs: &[PathBuf],
    ) -> Result<Option<PathBuf>, CtlError> {
        let Some(rel) = self.target_rel() else {
            return Ok(None);
        };
        let resolved = self.resolve_target_path(rel, app_bundle_dirs)?;
        Ok(Some(resolved.path))
    }

    /// Resolves the `.app` bundle path when discovered from an `.app` bundle or named via
    /// `bundle_name` across `app_bundle_dirs` (refusing symlinks and untrusted owners/modes).
    pub fn resolved_bundle_path_with(
        &self,
        app_bundle_dirs: &[PathBuf],
    ) -> Result<Option<PathBuf>, CtlError> {
        resolved_bundle_path_with_uid(
            self.app_bundle_path.as_deref(),
            self.bundle_name.as_deref(),
            app_bundle_dirs,
            current_euid(),
        )
    }
}

/// Parsed `storage.sqlite_dbs[]` entry from an `owo-component.json` manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentSqliteDbSpec {
    pub name: String,
    pub rel_path: String,
    pub schema_version: u32,
    pub backup: bool,
    pub rollback: bool,
}

/// Parsed declarative `doctor.checks[]` probe from an `owo-component.json` manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentDoctorCheckSpec {
    pub id: String,
    pub kind: String,
    pub target_rel: Option<String>,
    pub fix_hint: Option<String>,
}

/// Validated `owo-component.json` record unifying `owod` and `owo-cli` needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentManifest {
    pub service_id: String,
    pub display_name: String,
    pub name: Option<String>,
    pub version: Option<String>,
    pub manifest_path: PathBuf,
    pub owning_root: PathBuf,
    pub app_bundle_path: Option<PathBuf>,
    pub executable_rel: Option<String>,
    pub bundle_name: Option<String>,
    pub icon_rel: Option<String>,
    pub config_schema_rel: Option<String>,
    pub abilities_seed_rel: Option<String>,
    pub launch: Option<ComponentLaunchSpec>,
    /// Raw `storage` JSON object retained for unknown-key inspection.
    pub storage: Option<Map<String, Value>>,
    /// Raw `doctor` JSON object retained for unknown-key inspection.
    pub doctor: Option<Map<String, Value>>,
    /// Typed `storage.sqlite_dbs[]` entries.
    pub sqlite_dbs: Vec<ComponentSqliteDbSpec>,
    /// Prefix-relative doctor binary (`doctor.bin_rel`).
    pub doctor_bin_rel: Option<String>,
    /// Doctor probe argv (`doctor.args`).
    pub doctor_args: Vec<String>,
    /// When `true`, `owo doctor --fix` may invoke the component doctor binary.
    pub doctor_supports_fix: bool,
    /// Typed `doctor.checks[]` probes.
    pub doctor_checks: Vec<ComponentDoctorCheckSpec>,
    /// Config key that autostarts this component when flipped to boolean `true`.
    pub autostart_on_config_key: Option<String>,
    /// Prefix-relative private data directory under `$OWO_HOME`.
    pub data_dir_rel: Option<String>,
    /// When `true`, `owo doctor` includes this service in core version/commit alignment.
    pub doctor_core_alignment: bool,
    /// Declarative per-action kernel policy keyed by action name (`draw`, `session_send`, …).
    pub kernel_commands: BTreeMap<String, KernelCommandPolicy>,
    /// Optional Mux surface adapter metadata declared beside the component manifest.
    pub surfaces: Vec<ComponentSurfacePolicy>,
}

/// Declarative kernel policy for one component action.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KernelCommandPolicy {
    /// Journal policy (`default` or `skip`).
    pub journal_policy: JournalPolicy,
    /// Argument names replaced with `<name>_bytes` in the RPC journal.
    pub redact_args: Vec<String>,
    /// Forward the verified caller PID to this action.
    pub forward_caller_pid: bool,
}

/// Declarative Mux surface adapter metadata from `owo-component.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComponentSurfacePolicy {
    /// Surface identifier.
    pub surface: String,
    /// Adapter kind (`print`, `external_app`, …).
    pub surface_kind: Option<String>,
    /// `StateTable` key prefix routed to this surface.
    pub state_key_prefix: Option<String>,
    /// Session-picker launch action.
    pub launch_action: Option<String>,
    /// Session-picker icon key.
    pub icon_key: Option<String>,
    /// When `true`, a stopped component starts with `service.start` and no launch action.
    pub start_without_launch_action: bool,
}

impl ComponentManifest {
    /// Builds and validates the wire-level [`ComponentInfo`] summary for `service.component.list`.
    pub fn to_component_info(&self) -> Result<ComponentInfo, CtlError> {
        let manifest_rel = self
            .manifest_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned);
        let cold_start_supported = self
            .launch
            .as_ref()
            .is_some_and(ComponentLaunchSpec::is_launchable);
        let info = ComponentInfo {
            service_id: self.service_id.clone(),
            display_name: self.display_name.clone(),
            state: ComponentState::Stopped,
            version: self.version.clone(),
            pid: None,
            cold_start_supported,
            manifest_path: manifest_rel,
            kernel_trust: crate::model::KernelTrust::ThirdParty,
        };
        info.validate()?;
        Ok(info)
    }

    /// Resolves `rel` using the unified bundle-aware target resolver, handling `releases/current`
    /// and `Contents/*` via `bundle_name` across `app_bundle_dirs` when a flat manifest shadows
    /// an `.app` bundle.
    pub fn resolve_target_path(
        &self,
        rel: &str,
        app_bundle_dirs: &[PathBuf],
    ) -> Result<ResolvedTargetPath, CtlError> {
        resolve_target_path(
            &self.owning_root,
            self.app_bundle_path.as_deref(),
            self.bundle_name.as_deref(),
            rel,
            app_bundle_dirs,
        )
    }

    /// Resolves the preferred daemon/component binary (`launch.bin_rel`, `launch.executable_rel`,
    /// or top-level `executable_rel`) using the unified bundle-aware target resolver.
    ///
    /// Note: Dereferences `releases/current` for live execution/probing; LaunchAgent plist
    /// rendering should keep `owning_root.join(rel)` so plists follow atomic release swaps.
    pub fn resolved_executable_with(
        &self,
        app_bundle_dirs: &[PathBuf],
    ) -> Result<Option<PathBuf>, CtlError> {
        let rel = self
            .launch
            .as_ref()
            .and_then(ComponentLaunchSpec::target_rel)
            .or(self.executable_rel.as_deref());
        let Some(rel) = rel else {
            return Ok(None);
        };
        let resolved = self.resolve_target_path(rel, app_bundle_dirs)?;
        Ok(Some(resolved.path))
    }

    /// LaunchAgent label from `launch.label`.
    #[must_use]
    pub fn launch_label(&self) -> Option<&str> {
        self.launch.as_ref().and_then(|launch| launch.label.as_deref())
    }

    /// Prefix-relative `launch.bin_rel`.
    #[must_use]
    pub fn launch_bin_rel(&self) -> Option<&str> {
        self.launch
            .as_ref()
            .and_then(|launch| launch.bin_rel.as_deref())
    }

    /// Prefix-relative `launch.executable_rel`.
    #[must_use]
    pub fn launch_executable_rel(&self) -> Option<&str> {
        self.launch
            .as_ref()
            .and_then(|launch| launch.executable_rel.as_deref())
    }

    /// Launch argv, or an empty slice when `launch` is absent.
    #[must_use]
    pub fn launch_args(&self) -> &[String] {
        self.launch
            .as_ref()
            .map(|launch| launch.args.as_slice())
            .unwrap_or(&[])
    }

    /// Launch environment, or an empty map when `launch` is absent.
    #[must_use]
    pub fn launch_env(&self) -> &BTreeMap<String, String> {
        static EMPTY: BTreeMap<String, String> = BTreeMap::new();
        self.launch
            .as_ref()
            .map(|launch| &launch.env)
            .unwrap_or(&EMPTY)
    }

    /// `launch.keep_alive`, defaulting to disabled.
    #[must_use]
    pub fn launch_keep_alive(&self) -> KeepAlivePolicy {
        self.launch
            .as_ref()
            .map(|launch| launch.keep_alive)
            .unwrap_or_default()
    }

    /// `launch.run_at_load`, defaulting to `false`.
    #[must_use]
    pub fn launch_run_at_load(&self) -> bool {
        self.launch
            .as_ref()
            .is_some_and(|launch| launch.run_at_load)
    }

    /// `launch.on_demand`, defaulting to `false`.
    #[must_use]
    pub fn launch_on_demand(&self) -> bool {
        self.launch.as_ref().is_some_and(|launch| launch.on_demand)
    }

    /// `launch.process_type`, defaulting to [`ProcessType::Background`].
    #[must_use]
    pub fn launch_process_type(&self) -> ProcessType {
        self.launch
            .as_ref()
            .map(|launch| launch.process_type)
            .unwrap_or_default()
    }

    /// `launch.associated_bundle_identifiers`, or an empty slice.
    #[must_use]
    pub fn launch_associated_bundle_identifiers(&self) -> &[String] {
        self.launch
            .as_ref()
            .map(|launch| launch.associated_bundle_identifiers.as_slice())
            .unwrap_or(&[])
    }

    /// Resolves the prefix-relative daemon binary (`launch.bin_rel`, `launch.executable_rel`,
    /// or top-level `executable_rel`) against `owning_root`.
    #[must_use]
    pub fn resolved_daemon_bin(&self) -> Option<PathBuf> {
        let rel = self
            .launch_bin_rel()
            .or(self.launch_executable_rel())
            .or(self.executable_rel.as_deref())?;
        Some(self.owning_root.join(rel))
    }

    /// Returns `true` when this manifest declares a background daemon LaunchAgent (`launch.label`
    /// plus a prefix-relative binary) rather than an interactive `.app` bundle.
    #[must_use]
    pub fn is_daemon_launch_agent(&self) -> bool {
        self.launch_label().is_some()
            && self.resolved_daemon_bin().is_some()
            && self.bundle_name.is_none()
            && self.app_bundle_path.is_none()
    }
}

/// Priority-ordered root scanned during multi-root `owo-component.json` discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentScanRoot {
    /// Flat directory of `*.json` component manifests with an explicit owning prefix/root and an
    /// optional ancestor `symlink_boundary` (e.g. `$OWO_HOME` for `$OWO_HOME/global/components`)
    /// under which every intermediate path segment must be a non-symlink.
    ComponentsDir {
        dir: PathBuf,
        owning_root: PathBuf,
        symlink_boundary: Option<PathBuf>,
    },
    /// Application directory scanned for `OwO *.app/Contents/Resources/owo-component.json`.
    AppBundlesDir(PathBuf),
}

impl ComponentScanRoot {
    /// Constructs a flat `*.json` component scan root without an ancestor symlink boundary.
    #[must_use]
    pub fn components_dir(dir: PathBuf, owning_root: PathBuf) -> Self {
        Self::ComponentsDir {
            dir,
            owning_root,
            symlink_boundary: None,
        }
    }

    /// Constructs a flat `*.json` component scan root enforcing non-symlink intermediate
    /// components from `symlink_boundary` down to `dir` (e.g. `$OWO_HOME` -> `global/components`).
    #[must_use]
    pub fn components_dir_under(
        symlink_boundary: PathBuf,
        dir: PathBuf,
        owning_root: PathBuf,
    ) -> Self {
        Self::ComponentsDir {
            dir,
            owning_root,
            symlink_boundary: Some(symlink_boundary),
        }
    }
}

/// Result of unified bundle-aware target resolution ([`resolve_target_path`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTargetPath {
    /// Trust boundary root checked for intermediate symlinks.
    pub check_root: PathBuf,
    /// Owning `.app` bundle directory when targeting a bundle (direct or shadowed via `bundle_name`).
    pub bundle_root: Option<PathBuf>,
    /// Final resolved target path.
    pub path: PathBuf,
    /// `true` when `path` currently exists on disk and passed all symlink/UID/mode checks.
    pub exists: bool,
}

/// Lexically strips trailing `/` and redundant `.` segments so POSIX `lstat`/`read_link`
/// cannot follow a symlink via `/path/to/link/` or `/path/to/link/.`.
fn normalize_lexical(path: &Path) -> PathBuf {
    path.components().collect()
}

/// Rejects empty paths, NUL/control bytes, and `..` (`ParentDir`) components.
pub fn reject_path_traversal(path: &Path, label: &str) -> Result<(), CtlError> {
    let raw = path.as_os_str().as_bytes();
    if raw.is_empty() {
        return Err(CtlError::InvalidParams(format!(
            "{label} must not be empty"
        )));
    }
    if raw.iter().any(|&b| b == 0 || b < 0x20) {
        return Err(CtlError::InvalidParams(format!(
            "{label} contains NUL or control bytes"
        )));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(CtlError::InvalidParams(format!(
                "{label} '{}' contains disallowed '..' traversal",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Validates a normalized prefix-relative manifest path (`owo-component.schema.json#/$defs/safeRelPath`):
/// `1..=256` bytes, `^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$`, banning `.` and `..` segments.
pub fn validate_relative_manifest_path(rel: &str) -> Result<(), CtlError> {
    if rel.is_empty() || rel.len() > MAX_REL_PATH_BYTES {
        return Err(CtlError::InvalidParams(format!(
            "manifest path '{rel}' must be 1..={MAX_REL_PATH_BYTES} bytes"
        )));
    }
    if rel.starts_with('/')
        || rel.ends_with('/')
        || rel.contains("//")
        || rel.contains('\\')
        || rel.contains('\0')
    {
        return Err(CtlError::InvalidParams(format!(
            "manifest path '{rel}' must be a normalized prefix-relative path"
        )));
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(CtlError::InvalidParams(format!(
                "manifest path '{rel}' contains disallowed path segment '{seg}'"
            )));
        }
        if !seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return Err(CtlError::InvalidParams(format!(
                "manifest path '{rel}' contains disallowed characters"
            )));
        }
    }
    Ok(())
}

fn validate_icon_rel_path(rel: &str) -> Result<(), CtlError> {
    validate_relative_manifest_path(rel)?;
    if rel.len() < 5 || !(rel.ends_with(".svg") || rel.ends_with(".png")) {
        return Err(CtlError::InvalidParams(format!(
            "manifest icon_rel '{rel}' must end with .svg or .png"
        )));
    }
    Ok(())
}

/// Validates a macOS `.app` bundle name matching `^[A-Za-z0-9][A-Za-z0-9 ._()-]{0,63}\.app$`
/// (and rejecting `..`, `/`, `\`, and NUL).
pub fn validate_bundle_name(bundle: &str) -> Result<(), CtlError> {
    let bytes = bundle.as_bytes();
    if bytes.len() < 5
        || bytes.len() > 68
        || !bundle.ends_with(".app")
        || !bytes[0].is_ascii_alphanumeric()
        || bundle.contains('/')
        || bundle.contains('\\')
        || bundle.contains("..")
        || bundle.contains('\0')
        || !bytes.iter().all(|&b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'_' | b'(' | b')' | b'-')
        })
    {
        return Err(CtlError::InvalidParams(format!(
            "invalid component bundle_name '{bundle}'"
        )));
    }
    Ok(())
}

/// Validates a LaunchAgent label matching `^[a-z0-9][a-z0-9.-]{1,63}$` with no `..`.
pub fn validate_launch_label(label: &str) -> Result<(), CtlError> {
    let bytes = label.as_bytes();
    if bytes.len() < 2
        || bytes.len() > 64
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || label.contains("..")
        || !bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
    {
        return Err(CtlError::InvalidParams(format!(
            "invalid component launch.label '{label}'"
        )));
    }
    Ok(())
}

/// Validates a single manifest argument string (`owo-component.schema.json#/$defs/safeArgString`):
/// `1..=256` bytes, no ASCII control characters, no `(^|[/=\s])\.\.(/|$)` traversal segments,
/// and no `(^|[=\s])https?://` URLs (reusable for both `launch.args` and `doctor.args`).
pub fn validate_launch_arg(arg: &str) -> Result<(), CtlError> {
    if arg.is_empty()
        || arg.len() > MAX_LAUNCH_STRING_BYTES
        || arg.bytes().any(|b| b < 0x20 || b == 0x7f)
        || contains_bounded_parent_dir(arg)
        || contains_http_url(arg)
    {
        return Err(CtlError::InvalidParams(format!(
            "invalid component manifest argument '{arg}'"
        )));
    }
    Ok(())
}

fn contains_bounded_parent_dir(arg: &str) -> bool {
    let bytes = arg.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == b'.' && bytes[i + 1] == b'.' {
            let left_ok =
                i == 0 || matches!(bytes[i - 1], b'/' | b'=') || bytes[i - 1].is_ascii_whitespace();
            let right_ok = i + 2 == bytes.len() || bytes[i + 2] == b'/';
            if left_ok && right_ok {
                return true;
            }
        }
    }
    false
}

fn contains_http_url(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for scheme in ["http://", "https://"] {
        let mut search_from = 0usize;
        while let Some(rel_pos) = lower[search_from..].find(scheme) {
            let idx = search_from + rel_pos;
            if idx == 0 || bytes[idx - 1] == b'=' || bytes[idx - 1].is_ascii_whitespace() {
                return true;
            }
            search_from = idx + scheme.len();
        }
    }
    false
}

/// Validates a single `launch.env` entry (`^[A-Za-z_][A-Za-z0-9_]{0,63}$`, value `<= 256` bytes,
/// no NUL). Error messages intentionally omit the env value to avoid leaking secrets.
fn validate_launch_env_entry(key: &str, value: &str) -> Result<(), CtlError> {
    let kb = key.as_bytes();
    if kb.is_empty()
        || kb.len() > 64
        || !(kb[0].is_ascii_alphabetic() || kb[0] == b'_')
        || !kb.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(CtlError::InvalidParams(format!(
            "invalid component launch.env key '{key}'"
        )));
    }
    if value.len() > MAX_LAUNCH_STRING_BYTES || value.contains('\0') {
        return Err(CtlError::InvalidParams(format!(
            "invalid component launch.env value for '{key}'"
        )));
    }
    Ok(())
}

/// Validates a macOS `AssociatedBundleIdentifiers` entry (`^[A-Za-z0-9][A-Za-z0-9.-]{1,127}$`,
/// no `..`).
fn validate_associated_bundle_identifier(bundle_id: &str) -> Result<(), CtlError> {
    let bb = bundle_id.as_bytes();
    if bb.len() < 2
        || bb.len() > 128
        || !bb[0].is_ascii_alphanumeric()
        || bundle_id.contains("..")
        || !bb
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return Err(CtlError::InvalidParams(format!(
            "invalid component associated_bundle_identifier '{bundle_id}'"
        )));
    }
    Ok(())
}

fn validate_display_string(val: &str, field: &str, path: &Path) -> Result<(), CtlError> {
    let count = val.chars().count();
    if count == 0 || count > MAX_DISPLAY_NAME_CHARS || val.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' field '{field}' must be 1..={MAX_DISPLAY_NAME_CHARS} printable chars",
            path.display()
        )));
    }
    Ok(())
}

/// Pure fail-closed helper deriving `<install_prefix>` from an executable path by walking up
/// `bin/` or `libexec/`, or recognizing `releases/<rev>/<exe>`.
///
/// Rejects empty, relative, NUL/control-bearing, or `..`-containing executable paths.
#[must_use]
pub fn derive_install_prefix_from_exe(exe: &Path) -> Option<PathBuf> {
    if reject_path_traversal(exe, "exe").is_err() || !exe.is_absolute() {
        return None;
    }
    let normalized = normalize_lexical(exe);
    let parent = normalized.parent()?;
    let dir_name = parent.file_name().and_then(|n| n.to_str())?;
    if matches!(dir_name, "bin" | "libexec") {
        let prefix = parent.parent()?;
        if prefix.as_os_str().is_empty() {
            return None;
        }
        return Some(prefix.to_path_buf());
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

/// Pure fail-closed install prefix resolver checking an explicit `OWO_PREFIX` override first, then
/// falling back to [`derive_install_prefix_from_exe`].
pub fn derive_install_prefix_with(
    owo_prefix_env: Option<&OsStr>,
    current_exe: Option<&Path>,
) -> Result<Option<PathBuf>, CtlError> {
    if let Some(raw) = owo_prefix_env.filter(|v| !v.is_empty()) {
        let path = PathBuf::from(raw);
        reject_path_traversal(&path, ENV_OWO_PREFIX)?;
        if !path.is_absolute() {
            return Err(CtlError::InvalidParams(format!(
                "{ENV_OWO_PREFIX} '{}' must be an absolute path",
                path.display()
            )));
        }
        return Ok(Some(normalize_lexical(&path)));
    }
    Ok(current_exe.and_then(derive_install_prefix_from_exe))
}

/// Resolves `<install_prefix>` from `OWO_PREFIX` (fail-closed) or `std::env::current_exe()`.
pub fn derive_install_prefix() -> Result<Option<PathBuf>, CtlError> {
    let env_prefix = std::env::var_os(ENV_OWO_PREFIX);
    let exe = std::env::current_exe().ok();
    derive_install_prefix_with(env_prefix.as_deref(), exe.as_deref())
}

/// Infers the owning root prefix for a flat `components` directory:
/// - `<prefix>/share/owo/components` -> `<prefix>`
/// - otherwise `install_prefix` if provided, else `dir.parent().unwrap_or(dir)`.
#[must_use]
pub fn infer_owning_root_for_component_dir(dir: &Path, install_prefix: Option<&Path>) -> PathBuf {
    let is_share_owo_components = dir.file_name().and_then(|n| n.to_str()) == Some("components")
        && dir
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            == Some("owo")
        && dir
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            == Some("share");
    if is_share_owo_components
        && let Some(prefix) = dir.parent().and_then(Path::parent).and_then(Path::parent)
        && !prefix.as_os_str().is_empty()
    {
        return prefix.to_path_buf();
    }
    if let Some(prefix) = install_prefix {
        return prefix.to_path_buf();
    }
    dir.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(dir)
        .to_path_buf()
}

/// Fail-closed parser for `OWO_APP_BUNDLE_DIRS` and default `/Applications` + `$HOME/Applications`.
///
/// - `env_override = Some("")` -> `Ok(Vec::new())` (disables `.app` scanning completely).
/// - `env_override = Some(raw)` -> colon-separated absolute paths, normalized and deduplicated in
///   order; fails closed on `..`, NUL/control bytes, or relative paths.
/// - `env_override = None` -> `["/Applications"]` plus `$HOME/Applications` when `home` is
///   non-empty (fails closed if `home` contains `..` or NUL/control bytes, skips non-absolute).
pub fn parse_app_bundle_dirs(
    env_override: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<Vec<PathBuf>, CtlError> {
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();

    if let Some(raw) = env_override {
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        for dir in std::env::split_paths(raw) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            reject_path_traversal(&dir, ENV_APP_BUNDLE_DIRS)?;
            if !dir.is_absolute() {
                return Err(CtlError::InvalidParams(format!(
                    "{ENV_APP_BUNDLE_DIRS} entry '{}' must be an absolute path",
                    dir.display()
                )));
            }
            let normalized = normalize_lexical(&dir);
            if seen.insert(normalized.clone()) {
                dirs.push(normalized);
            }
        }
        return Ok(dirs);
    }

    let sys_apps = PathBuf::from("/Applications");
    seen.insert(sys_apps.clone());
    dirs.push(sys_apps);
    if let Some(home_os) = home.filter(|h| !h.is_empty()) {
        let home_path = PathBuf::from(home_os);
        reject_path_traversal(&home_path, "HOME")?;
        if home_path.is_absolute() {
            let user_apps = normalize_lexical(&home_path).join("Applications");
            if seen.insert(user_apps.clone()) {
                dirs.push(user_apps);
            }
        }
    }
    Ok(dirs)
}

/// Returns the `.app` scan directories in priority order, honoring `OWO_APP_BUNDLE_DIRS`
/// fail-closed or defaulting to `/Applications` and `$HOME/Applications`.
pub fn default_app_bundle_dirs() -> Result<Vec<PathBuf>, CtlError> {
    let env_override = std::env::var_os(ENV_APP_BUNDLE_DIRS);
    let home = std::env::var_os("HOME");
    parse_app_bundle_dirs(env_override.as_deref(), home.as_deref())
}

/// Returns `true` iff `app_path` is a direct non-traversal child of system `/Applications`
/// (e.g. `/Applications/OwO Mux.app`).
#[must_use]
pub fn is_system_applications_bundle(app_path: &Path) -> bool {
    if app_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return false;
    }
    let normalized = normalize_lexical(app_path);
    normalized.parent() == Some(Path::new("/Applications")) && normalized.file_name().is_some()
}

/// Pure UID and mode policy check for bundle directories, manifests, and executables:
/// - Owner must match `expected_uid`, or `0` (`root`) when `allow_root_owner` is `true`
///   (exclusively for direct `/Applications/<Name>.app` bundles).
/// - Group and world write bits (`0o022`) must both be clear.
#[must_use]
pub const fn is_trusted_bundle_owner_and_mode(
    uid: u32,
    mode: u32,
    expected_uid: u32,
    allow_root_owner: bool,
) -> bool {
    let owner_ok = uid == expected_uid || (allow_root_owner && uid == 0);
    owner_ok && (mode & 0o022) == 0
}

/// Pure UID and mode policy check for an app-bundles container directory:
/// - System `/Applications` (macOS `root:admin 0775`) requires root or same-UID ownership and
///   non-world-writable `(mode & 0o002) == 0`.
/// - All user/custom app directories require `uid == expected_uid && (mode & 0o022) == 0`.
fn is_trusted_app_bundles_dir_owner_and_mode(
    dir: &Path,
    uid: u32,
    mode: u32,
    expected_uid: u32,
) -> bool {
    if normalize_lexical(dir) == Path::new("/Applications") {
        (uid == 0 || uid == expected_uid) && (mode & 0o002) == 0
    } else {
        uid == expected_uid && (mode & 0o022) == 0
    }
}

fn verify_owner_and_mode(
    path: &Path,
    meta: &fs::Metadata,
    allow_root_owner: bool,
    expected_uid: u32,
    noun: &str,
) -> Result<(), CtlError> {
    let mode = meta.permissions().mode() & 0o7777;
    if !is_trusted_bundle_owner_and_mode(meta.uid(), mode, expected_uid, allow_root_owner) {
        return Err(CtlError::InsecurePermissions {
            path: path.to_path_buf(),
            mode,
            uid: meta.uid(),
            expected_uid,
            reason: if allow_root_owner {
                format!(
                    "system /Applications {noun} must be same-UID or root-owned and not group/world writable"
                )
            } else {
                format!("{noun} must be same-UID and not group/world writable")
            },
        });
    }
    Ok(())
}

/// Checks `symlink_metadata` on lexically normalized `path` (stripping trailing `/` and `/.` so
/// POSIX `lstat` cannot follow a directory symlink). Returns `Ok(None)` if absent or
/// `Err(SymlinkRefused)` if a symlink.
pub fn check_not_symlink(path: &Path) -> Result<Option<fs::Metadata>, CtlError> {
    let normalized = normalize_lexical(path);
    match fs::symlink_metadata(&normalized) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(CtlError::SymlinkRefused(normalized));
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CtlError::io(
            format!("stat '{}'", normalized.display()),
            err,
        )),
    }
}

/// Verifies `target` stays lexically under `root` and that neither `root` nor any existing
/// intermediate component down to `target` is a symlink.
pub fn check_no_symlink_components_under(root: &Path, target: &Path) -> Result<(), CtlError> {
    let norm_root = normalize_lexical(root);
    let norm_target = normalize_lexical(target);
    let rel = norm_target.strip_prefix(&norm_root).map_err(|_| {
        CtlError::InvalidParams(format!(
            "path '{}' escapes root '{}'",
            norm_target.display(),
            norm_root.display()
        ))
    })?;
    let _ = check_not_symlink(&norm_root)?;
    let mut cursor = norm_root;
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                cursor.push(part);
                let _ = check_not_symlink(&cursor)?;
            }
            Component::CurDir => {}
            _ => {
                return Err(CtlError::InvalidParams(format!(
                    "disallowed path component in '{}'",
                    norm_target.display()
                )));
            }
        }
    }
    Ok(())
}

/// Opens an existing regular file with `O_NOFOLLOW | O_NONBLOCK`, verifying `fstat` regular-file
/// status so symlinks fail with `SymlinkRefused` and FIFOs/devices fail closed immediately
/// without blocking.
pub fn open_regular_nofollow(path: &Path) -> Result<File, CtlError> {
    let normalized = normalize_lexical(path);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&normalized)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                CtlError::SymlinkRefused(normalized.clone())
            } else {
                CtlError::io(format!("open '{}'", normalized.display()), err)
            }
        })?;
    let meta = file
        .metadata()
        .map_err(|err| CtlError::io(format!("fstat '{}'", normalized.display()), err))?;
    if !meta.file_type().is_file() {
        return Err(CtlError::InvalidParams(format!(
            "'{}' must be a regular file",
            normalized.display()
        )));
    }
    Ok(file)
}

fn list_sorted_dir_entries(dir: &Path, ext: Option<&str>) -> Result<Vec<PathBuf>, CtlError> {
    let entries = fs::read_dir(dir)
        .map_err(|err| CtlError::io(format!("read_dir '{}'", dir.display()), err))?;
    let mut paths = Vec::new();
    for entry_res in entries {
        let entry = entry_res
            .map_err(|err| CtlError::io(format!("read_dir entry '{}'", dir.display()), err))?;
        let path = entry.path();
        if ext.is_none_or(|wanted| path.extension().and_then(|e| e.to_str()) == Some(wanted)) {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

fn verify_app_bundles_dir(dir: &Path, expected_uid: u32) -> Result<Option<fs::Metadata>, CtlError> {
    reject_path_traversal(dir, "app bundles directory")?;
    let norm = normalize_lexical(dir);
    let Some(dir_meta) = check_not_symlink(&norm)? else {
        return Ok(None);
    };
    if !dir_meta.is_dir() {
        return Err(CtlError::InvalidParams(format!(
            "app bundles path '{}' is not a directory",
            norm.display()
        )));
    }
    let mode = dir_meta.permissions().mode() & 0o7777;
    if !is_trusted_app_bundles_dir_owner_and_mode(&norm, dir_meta.uid(), mode, expected_uid) {
        return Err(CtlError::InsecurePermissions {
            path: norm,
            mode,
            uid: dir_meta.uid(),
            expected_uid,
            reason: "app bundles directory must not be insecurely writable or foreign-owned".into(),
        });
    }
    Ok(Some(dir_meta))
}

/// Verifies a flat component directory (non-symlink, optional intermediate symlink check under
/// `symlink_boundary`, directory type, `uid == expected_uid && (mode & 0o022) == 0`) and returns
/// sorted `*.json` file paths, or `Ok(None)` if the directory does not exist.
pub fn verify_and_list_components_dir(
    dir: &Path,
    symlink_boundary: Option<&Path>,
    expected_uid: u32,
) -> Result<Option<Vec<PathBuf>>, CtlError> {
    reject_path_traversal(dir, "component directory")?;
    let norm = normalize_lexical(dir);
    if let Some(boundary) = symlink_boundary {
        reject_path_traversal(boundary, "component directory boundary")?;
        check_no_symlink_components_under(boundary, &norm)?;
    }
    let Some(dir_meta) = check_not_symlink(&norm)? else {
        return Ok(None);
    };
    if !dir_meta.is_dir() {
        return Err(CtlError::InvalidParams(format!(
            "component directory '{}' is not a directory",
            norm.display()
        )));
    }
    verify_owner_and_mode(&norm, &dir_meta, false, expected_uid, "component directory")?;
    list_sorted_dir_entries(&norm, Some("json")).map(Some)
}

/// Verifies an app-bundles directory (non-symlink, directory type, `/Applications` root/same-UID
/// and `(mode & 0o002) == 0`, or user `uid == expected_uid && (mode & 0o022) == 0`) and returns
/// sorted child paths, or `Ok(None)` if absent.
pub fn verify_and_list_app_bundles_dir(
    dir: &Path,
    expected_uid: u32,
) -> Result<Option<Vec<PathBuf>>, CtlError> {
    let norm = normalize_lexical(dir);
    if verify_app_bundles_dir(&norm, expected_uid)?.is_none() {
        return Ok(None);
    }
    list_sorted_dir_entries(&norm, None).map(Some)
}

/// Verifies the `.app`, `.app/Contents`, and `.app/Contents/Resources` directory chain against
/// symlinks, non-directory entries, foreign owners, and `0o022` writability (honoring the
/// `/Applications` root-owner rule).
pub fn verify_bundle_dir_chain(app_path: &Path, expected_uid: u32) -> Result<(), CtlError> {
    reject_path_traversal(app_path, "app bundle")?;
    let norm = normalize_lexical(app_path);
    verify_bundle_target_ancestors(
        &norm,
        &norm
            .join("Contents")
            .join("Resources")
            .join(COMPONENT_MANIFEST_FILENAME),
        expected_uid,
    )
}

/// Verifies `bundle_root` and every existing ancestor directory between `bundle_root` and `target`
/// (e.g. `Contents`, `Contents/MacOS`) for non-symlink directory type and trusted owner/mode.
fn verify_bundle_target_ancestors(
    bundle_root: &Path,
    target: &Path,
    expected_uid: u32,
) -> Result<(), CtlError> {
    let norm_bundle = normalize_lexical(bundle_root);
    let norm_target = normalize_lexical(target);
    let rel = norm_target.strip_prefix(&norm_bundle).map_err(|_| {
        CtlError::InvalidParams(format!(
            "target '{}' escapes bundle '{}'",
            norm_target.display(),
            norm_bundle.display()
        ))
    })?;
    let allow_root_owner = is_system_applications_bundle(&norm_bundle);

    let mut dirs_to_check = vec![norm_bundle.clone()];
    if let Some(parent_rel) = rel.parent() {
        let mut cursor = norm_bundle;
        for comp in parent_rel.components() {
            match comp {
                Component::Normal(part) => {
                    cursor.push(part);
                    dirs_to_check.push(cursor.clone());
                }
                Component::CurDir => {}
                _ => {
                    return Err(CtlError::InvalidParams(format!(
                        "disallowed bundle ancestor component in '{}'",
                        norm_target.display()
                    )));
                }
            }
        }
    }

    for dir in dirs_to_check {
        let Some(meta) = check_not_symlink(&dir)? else {
            return Ok(());
        };
        if !meta.is_dir() {
            return Err(CtlError::InvalidParams(format!(
                "bundle path '{}' is not a directory",
                dir.display()
            )));
        }
        verify_owner_and_mode(
            &dir,
            &meta,
            allow_root_owner,
            expected_uid,
            "bundle directory",
        )?;
    }
    Ok(())
}

fn record_root_manifest(
    manifest: ComponentManifest,
    manifest_path: PathBuf,
    seen_in_root: &mut BTreeMap<String, PathBuf>,
    discovered: &mut BTreeMap<String, ComponentManifest>,
) -> Result<(), CtlError> {
    if let Some(prev) = seen_in_root.get(&manifest.service_id) {
        return Err(CtlError::InvalidParams(format!(
            "duplicate component manifest for service_id '{}' ('{}' conflicts with '{}')",
            manifest.service_id,
            manifest_path.display(),
            prev.display()
        )));
    }
    seen_in_root.insert(manifest.service_id.clone(), manifest_path);
    discovered
        .entry(manifest.service_id.clone())
        .or_insert(manifest);
    Ok(())
}

/// Scans priority-ordered component roots (`*.json` directories and `OwO *.app` bundle
/// directories), enforcing fail-closed security on every root and manifest:
/// - Same-root duplicate `service_id` fails closed (`CtlError::InvalidParams`).
/// - Cross-root duplicate `service_id` uses first-root-wins precedence.
pub fn scan_component_roots(
    roots: &[ComponentScanRoot],
    mode: ManifestParseMode,
) -> Result<BTreeMap<String, ComponentManifest>, CtlError> {
    scan_component_roots_with_uid(roots, mode, current_euid())
}

fn scan_component_roots_with_uid(
    roots: &[ComponentScanRoot],
    mode: ManifestParseMode,
    expected_uid: u32,
) -> Result<BTreeMap<String, ComponentManifest>, CtlError> {
    let mut discovered: BTreeMap<String, ComponentManifest> = BTreeMap::new();

    for root in roots {
        match root {
            ComponentScanRoot::ComponentsDir {
                dir,
                owning_root,
                symlink_boundary,
            } => {
                reject_path_traversal(owning_root, "owning_root")?;
                let Some(entries) =
                    verify_and_list_components_dir(dir, symlink_boundary.as_deref(), expected_uid)?
                else {
                    continue;
                };
                let mut seen_in_root: BTreeMap<String, PathBuf> = BTreeMap::new();
                for path in entries {
                    let manifest =
                        load_component_manifest(&path, owning_root, None, expected_uid, mode)?;
                    record_root_manifest(manifest, path, &mut seen_in_root, &mut discovered)?;
                }
            }
            ComponentScanRoot::AppBundlesDir(apps_dir) => {
                let Some(entries) = verify_and_list_app_bundles_dir(apps_dir, expected_uid)? else {
                    continue;
                };
                let mut seen_in_root: BTreeMap<String, PathBuf> = BTreeMap::new();
                for app_path in entries {
                    let Some(name) = app_path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if !name.starts_with("OwO ") || !name.ends_with(".app") {
                        continue;
                    }
                    verify_bundle_dir_chain(&app_path, expected_uid)?;
                    let manifest_path = app_path
                        .join("Contents")
                        .join("Resources")
                        .join(COMPONENT_MANIFEST_FILENAME);
                    if check_not_symlink(&manifest_path)?.is_none() {
                        continue;
                    }
                    let manifest = load_component_manifest(
                        &manifest_path,
                        &app_path,
                        Some(app_path.clone()),
                        expected_uid,
                        mode,
                    )?;
                    record_root_manifest(
                        manifest,
                        manifest_path,
                        &mut seen_in_root,
                        &mut discovered,
                    )?;
                }
            }
        }
    }

    Ok(discovered)
}

/// Opens a single component manifest TOCTOU-free (`O_NOFOLLOW | O_NONBLOCK`, `fstat` regular-file,
/// UID/mode, `<= 64 KiB` FD read, and JSON depth limit) and parses/validates it under `mode`.
pub fn load_component_manifest(
    path: &Path,
    owning_root: &Path,
    app_bundle_path: Option<PathBuf>,
    expected_uid: u32,
    mode: ManifestParseMode,
) -> Result<ComponentManifest, CtlError> {
    reject_path_traversal(path, "component manifest")?;
    reject_path_traversal(owning_root, "owning_root")?;
    let norm_path = normalize_lexical(path);
    let norm_bundle = match app_bundle_path {
        Some(bundle) => {
            reject_path_traversal(&bundle, "app_bundle_path")?;
            let nb = normalize_lexical(&bundle);
            if !norm_path.starts_with(&nb) {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' escapes app_bundle_path '{}'",
                    norm_path.display(),
                    nb.display()
                )));
            }
            Some(nb)
        }
        None => None,
    };

    let file = open_regular_nofollow(&norm_path)?;
    let meta = file.metadata().map_err(|err| {
        CtlError::io(
            format!("fstat component manifest '{}'", norm_path.display()),
            err,
        )
    })?;
    let allow_root_owner = norm_bundle
        .as_deref()
        .is_some_and(is_system_applications_bundle);
    verify_owner_and_mode(
        &norm_path,
        &meta,
        allow_root_owner,
        expected_uid,
        if allow_root_owner {
            "bundle manifest"
        } else {
            "component manifest"
        },
    )?;
    if meta.len() > MAX_COMPONENT_MANIFEST_BYTES {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' exceeds {MAX_COMPONENT_MANIFEST_BYTES} bytes",
            norm_path.display()
        )));
    }

    // Read directly from the already-verified `O_NOFOLLOW` FD with a hard byte bound so swapping
    // `path` after `fstat` cannot bypass symlink, permission, or size checks.
    let mut buf = Vec::new();
    file.take(MAX_COMPONENT_MANIFEST_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| {
            CtlError::io(
                format!("read component manifest '{}'", norm_path.display()),
                err,
            )
        })?;

    parse_component_manifest_bytes(&buf, &norm_path, owning_root, norm_bundle, mode)
}

/// Pure parser & validator for raw `owo-component.json` bytes (enforces `<= 64 KiB` cap, JSON
/// nesting depth `<= 64`, forbidden side-socket fields, and all schema invariants).
pub fn parse_component_manifest_bytes(
    raw: &[u8],
    manifest_path: &Path,
    owning_root: &Path,
    app_bundle_path: Option<PathBuf>,
    mode: ManifestParseMode,
) -> Result<ComponentManifest, CtlError> {
    if (raw.len() as u64) > MAX_COMPONENT_MANIFEST_BYTES {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' exceeds {MAX_COMPONENT_MANIFEST_BYTES} bytes",
            manifest_path.display()
        )));
    }
    check_json_depth(raw, MAX_JSON_DEPTH)?;

    let parsed: Value = serde_json::from_slice(raw).map_err(|err| {
        CtlError::InvalidParams(format!(
            "invalid JSON in component manifest '{}': {err}",
            manifest_path.display()
        ))
    })?;
    let obj = match parsed {
        Value::Object(map) => map,
        _ => {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' must be a JSON object",
                manifest_path.display()
            )));
        }
    };

    if obj.contains_key("direct_socket_path") || obj.contains_key("unix_path") {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' forbids legacy direct_socket_path/unix_path fields",
            manifest_path.display()
        )));
    }

    match obj.get("schema_version") {
        Some(v) if v.as_u64() == Some(COMPONENT_MANIFEST_SCHEMA_VERSION) => {}
        None | Some(Value::Null) if mode == ManifestParseMode::OptionalFields => {}
        _ => {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' must declare schema_version = {COMPONENT_MANIFEST_SCHEMA_VERSION}",
                manifest_path.display()
            )));
        }
    }

    let service_id = obj
        .get("service_id")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            CtlError::InvalidParams(format!(
                "component manifest '{}' missing string 'service_id'",
                manifest_path.display()
            ))
        })?
        .to_owned();
    if !is_valid_service_id(&service_id) {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' has invalid service_id '{service_id}'",
            manifest_path.display()
        )));
    }

    let version = match obj.get("version") {
        Some(Value::String(s))
            if !s.is_empty() && s.len() <= 64 && !s.bytes().any(|b| b < 0x20 || b == 0x7f) =>
        {
            Some(s.clone())
        }
        None | Some(Value::Null) if mode == ManifestParseMode::OptionalFields => None,
        _ => {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' missing or invalid string 'version'",
                manifest_path.display()
            )));
        }
    };

    let parsed_display_name =
        parse_optional_string(obj.get("display_name"), "display_name", manifest_path)?;
    if let Some(ref dn) = parsed_display_name {
        validate_display_string(dn, "display_name", manifest_path)?;
    }
    let parsed_name = parse_optional_string(obj.get("name"), "name", manifest_path)?;
    if let Some(ref n) = parsed_name {
        validate_display_string(n, "name", manifest_path)?;
    }

    let executable_rel = parse_optional_validated_string(
        obj.get("executable_rel"),
        "executable_rel",
        manifest_path,
        validate_relative_manifest_path,
    )?;
    let icon_rel = parse_optional_validated_string(
        obj.get("icon_rel"),
        "icon_rel",
        manifest_path,
        validate_icon_rel_path,
    )?;
    let config_schema_rel = parse_optional_validated_string(
        obj.get("config_schema_rel"),
        "config_schema_rel",
        manifest_path,
        validate_relative_manifest_path,
    )?;
    let abilities_seed_rel = parse_optional_validated_string(
        obj.get("abilities_seed_rel"),
        "abilities_seed_rel",
        manifest_path,
        validate_relative_manifest_path,
    )?;
    let top_bundle_name = parse_optional_validated_string(
        obj.get("bundle_name"),
        "bundle_name",
        manifest_path,
        validate_bundle_name,
    )?;

    let storage = parse_optional_object_map(obj.get("storage"), "storage", manifest_path)?;
    let doctor = parse_optional_object_map(obj.get("doctor"), "doctor", manifest_path)?;
    let sqlite_dbs = parse_storage_sqlite_dbs(storage.as_ref(), manifest_path)?;
    let (doctor_bin_rel, doctor_args, doctor_supports_fix, doctor_checks) =
        parse_doctor_section(doctor.as_ref(), manifest_path)?;
    let data_dir_rel = storage
        .as_ref()
        .and_then(|m| m.get("data_dir_rel"))
        .map(|v| {
            let Some(rel) = v.as_str() else {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' storage.data_dir_rel must be a string",
                    manifest_path.display()
                )));
            };
            validate_relative_manifest_path(rel)?;
            Ok(rel.to_owned())
        })
        .transpose()?;
    let doctor_core_alignment = doctor
        .as_ref()
        .and_then(|m| m.get("core_alignment"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let kernel_commands = parse_kernel_commands(obj.get("kernel"), manifest_path)?;
    let surfaces = parse_component_surfaces(obj.get("surfaces"), manifest_path)?;

    let launch = match obj.get("launch") {
        Some(Value::Object(launch_obj)) => Some(parse_launch_spec(
            launch_obj,
            manifest_path,
            owning_root,
            app_bundle_path.clone(),
            executable_rel.as_deref(),
            top_bundle_name.as_deref(),
        )?),
        None | Some(Value::Null) if mode == ManifestParseMode::OptionalFields => None,
        _ => {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' missing object 'launch'",
                manifest_path.display()
            )));
        }
    };
    let autostart_on_config_key = match obj.get("launch") {
        Some(Value::Object(launch_obj)) => parse_autostart_on_config_key(
            launch_obj.get("autostart_on_config_key"),
            manifest_path,
        )?,
        _ => None,
    };

    // Unified bundle_name precedence: specific `launch.bundle_name` overrides top-level
    // `bundle_name` (both are validated when present), falling back to top-level `bundle_name`.
    let bundle_name = launch
        .as_ref()
        .and_then(|l| l.bundle_name.clone())
        .or(top_bundle_name);

    let display_name = parsed_display_name
        .or_else(|| parsed_name.clone())
        .unwrap_or_else(|| service_id.clone());

    Ok(ComponentManifest {
        service_id,
        display_name,
        name: parsed_name,
        version,
        manifest_path: manifest_path.to_path_buf(),
        owning_root: owning_root.to_path_buf(),
        app_bundle_path,
        executable_rel,
        bundle_name,
        icon_rel,
        config_schema_rel,
        abilities_seed_rel,
        launch,
        storage,
        doctor,
        sqlite_dbs,
        doctor_bin_rel,
        doctor_args,
        doctor_supports_fix,
        doctor_checks,
        autostart_on_config_key,
        data_dir_rel,
        doctor_core_alignment,
        kernel_commands,
        surfaces,
    })
}

fn parse_autostart_on_config_key(
    raw: Option<&Value>,
    manifest_path: &Path,
) -> Result<Option<String>, CtlError> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(key)) if is_valid_config_key(key) => Ok(Some(key.clone())),
        Some(_) => Err(CtlError::InvalidParams(format!(
            "component manifest '{}' launch.autostart_on_config_key must be a valid config key",
            manifest_path.display()
        ))),
    }
}

fn parse_kernel_commands(
    raw: Option<&Value>,
    manifest_path: &Path,
) -> Result<BTreeMap<String, KernelCommandPolicy>, CtlError> {
    let Some(raw) = raw else {
        return Ok(BTreeMap::new());
    };
    if raw.is_null() {
        return Ok(BTreeMap::new());
    }
    let Some(obj) = raw.as_object() else {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' kernel must be an object",
            manifest_path.display()
        )));
    };
    let Some(commands) = obj.get("commands") else {
        return Ok(BTreeMap::new());
    };
    let Some(cmd_obj) = commands.as_object() else {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' kernel.commands must be an object",
            manifest_path.display()
        )));
    };
    if cmd_obj.len() > 256 {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' kernel.commands exceeds maxItems 256",
            manifest_path.display()
        )));
    }
    let mut out = BTreeMap::new();
    for (action, spec) in cmd_obj {
        if action.is_empty() || action.len() > 64 {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' has invalid kernel.commands action",
                manifest_path.display()
            )));
        }
        let Some(spec_obj) = spec.as_object() else {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' kernel.commands.{action} must be an object",
                manifest_path.display()
            )));
        };
        let journal_policy = match spec_obj.get("journal_policy").and_then(Value::as_str) {
            None | Some("default") => JournalPolicy::Default,
            Some("skip") => JournalPolicy::Skip,
            Some(other) => JournalPolicy::Unknown(other.to_owned()),
        };
        journal_policy.validate()?;
        let mut redact_args = Vec::new();
        if let Some(raw_args) = spec_obj.get("redact_args") {
            let Some(items) = raw_args.as_array() else {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' kernel.commands.{action}.redact_args must be an array",
                    manifest_path.display()
                )));
            };
            if items.len() > MAX_REDACT_ARGS {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' kernel.commands.{action}.redact_args exceeds maxItems {MAX_REDACT_ARGS}",
                    manifest_path.display()
                )));
            }
            for item in items {
                let Some(name) = item.as_str() else {
                    return Err(CtlError::InvalidParams(format!(
                        "component manifest '{}' kernel.commands.{action}.redact_args entries must be strings",
                        manifest_path.display()
                    )));
                };
                redact_args.push(name.to_owned());
            }
        }
        let forward_caller_pid = spec_obj
            .get("forward_caller_pid")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.insert(
            action.clone(),
            KernelCommandPolicy {
                journal_policy,
                redact_args,
                forward_caller_pid,
            },
        );
    }
    Ok(out)
}

fn parse_component_surfaces(
    raw: Option<&Value>,
    manifest_path: &Path,
) -> Result<Vec<ComponentSurfacePolicy>, CtlError> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let Some(items) = raw.as_array() else {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' surfaces must be an array",
            manifest_path.display()
        )));
    };
    if items.len() > 64 {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' surfaces exceeds maxItems 64",
            manifest_path.display()
        )));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' surfaces entries must be objects",
                manifest_path.display()
            )));
        };
        let Some(surface) = obj.get("surface").and_then(Value::as_str) else {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' surfaces[].surface must be a string",
                manifest_path.display()
            )));
        };
        out.push(ComponentSurfacePolicy {
            surface: surface.to_owned(),
            surface_kind: obj
                .get("surface_kind")
                .and_then(Value::as_str)
                .map(str::to_owned),
            state_key_prefix: obj
                .get("state_key_prefix")
                .and_then(Value::as_str)
                .map(str::to_owned),
            launch_action: obj
                .get("launch_action")
                .and_then(Value::as_str)
                .map(str::to_owned),
            icon_key: obj
                .get("icon_key")
                .and_then(Value::as_str)
                .map(str::to_owned),
            start_without_launch_action: obj
                .get("start_without_launch_action")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    Ok(out)
}

fn parse_launch_spec(
    launch_obj: &Map<String, Value>,
    manifest_path: &Path,
    owning_root: &Path,
    app_bundle_path: Option<PathBuf>,
    top_executable_rel: Option<&str>,
    top_bundle_name: Option<&str>,
) -> Result<ComponentLaunchSpec, CtlError> {
    if launch_obj.contains_key("direct_socket_path") || launch_obj.contains_key("unix_path") {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' forbids legacy direct_socket_path/unix_path fields in launch",
            manifest_path.display()
        )));
    }

    let label = parse_optional_validated_string(
        launch_obj.get("label"),
        "launch.label",
        manifest_path,
        validate_launch_label,
    )?;
    let bin_rel = parse_optional_validated_string(
        launch_obj.get("bin_rel"),
        "launch.bin_rel",
        manifest_path,
        validate_relative_manifest_path,
    )?;
    let launch_executable_rel = parse_optional_validated_string(
        launch_obj.get("executable_rel"),
        "launch.executable_rel",
        manifest_path,
        validate_relative_manifest_path,
    )?;
    let launch_bundle_name = parse_optional_validated_string(
        launch_obj.get("bundle_name"),
        "launch.bundle_name",
        manifest_path,
        validate_bundle_name,
    )?;
    let bundle_name = launch_bundle_name.or_else(|| top_bundle_name.map(str::to_owned));

    let mut args = Vec::new();
    if let Some(args_val) = launch_obj.get("args") {
        let Some(arr) = args_val.as_array() else {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' field 'launch.args' must be an array",
                manifest_path.display()
            )));
        };
        if arr.len() > MAX_LAUNCH_ARGS {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' exceeds {MAX_LAUNCH_ARGS} launch.args entries",
                manifest_path.display()
            )));
        }
        for item in arr {
            let Some(arg) = item.as_str() else {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' launch.args entries must be strings",
                    manifest_path.display()
                )));
            };
            validate_launch_arg(arg)?;
            args.push(arg.to_owned());
        }
    }

    let mut env = BTreeMap::new();
    if let Some(env_val) = launch_obj.get("env") {
        let Some(map) = env_val.as_object() else {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' field 'launch.env' must be an object",
                manifest_path.display()
            )));
        };
        if map.len() > MAX_LAUNCH_ENV_ENTRIES {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' exceeds {MAX_LAUNCH_ENV_ENTRIES} launch.env entries",
                manifest_path.display()
            )));
        }
        for (k, v) in map {
            let Some(vs) = v.as_str() else {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' launch.env value for '{k}' must be a string",
                    manifest_path.display()
                )));
            };
            validate_launch_env_entry(k, vs)?;
            env.insert(k.clone(), vs.to_owned());
        }
    }

    // Fail closed on explicit `null` for schema-typed `keep_alive` and `process_type`.
    let keep_alive = match launch_obj.get("keep_alive") {
        None => KeepAlivePolicy::Bool(false),
        Some(Value::Bool(b)) => KeepAlivePolicy::Bool(*b),
        Some(Value::Object(map)) if map.len() == 1 => {
            let Some(val) = map.get("SuccessfulExit").and_then(Value::as_bool) else {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' launch.keep_alive object must be {{\"SuccessfulExit\": <bool>}}",
                    manifest_path.display()
                )));
            };
            KeepAlivePolicy::SuccessfulExit(val)
        }
        Some(_) => {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' launch.keep_alive must be a boolean or {{\"SuccessfulExit\": <bool>}}",
                manifest_path.display()
            )));
        }
    };

    let run_at_load = parse_optional_bool(
        launch_obj.get("run_at_load"),
        "launch.run_at_load",
        manifest_path,
    )?;
    let on_demand = parse_optional_bool(
        launch_obj.get("on_demand"),
        "launch.on_demand",
        manifest_path,
    )?;

    let process_type = match launch_obj.get("process_type") {
        None => ProcessType::Background,
        Some(Value::String(s)) => ProcessType::parse(s).ok_or_else(|| {
            CtlError::InvalidParams(format!(
                "component manifest '{}' has invalid launch.process_type '{s}' (expected Interactive, Standard, Adaptive, or Background)",
                manifest_path.display()
            ))
        })?,
        Some(_) => {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' field 'launch.process_type' must be a string",
                manifest_path.display()
            )));
        }
    };

    let mut associated_bundle_identifiers = Vec::new();
    if let Some(assoc_val) = launch_obj.get("associated_bundle_identifiers") {
        let Some(arr) = assoc_val.as_array() else {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' field 'launch.associated_bundle_identifiers' must be an array",
                manifest_path.display()
            )));
        };
        if arr.len() > MAX_ASSOCIATED_BUNDLE_IDS {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' exceeds {MAX_ASSOCIATED_BUNDLE_IDS} launch.associated_bundle_identifiers entries",
                manifest_path.display()
            )));
        }
        let mut seen = BTreeSet::new();
        for item in arr {
            let Some(bundle_id) = item.as_str() else {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' launch.associated_bundle_identifiers entries must be strings",
                    manifest_path.display()
                )));
            };
            validate_associated_bundle_identifier(bundle_id)?;
            if seen.insert(bundle_id.to_owned()) {
                associated_bundle_identifiers.push(bundle_id.to_owned());
            }
        }
    }

    Ok(ComponentLaunchSpec {
        label,
        bin_rel,
        executable_rel: launch_executable_rel.or_else(|| top_executable_rel.map(str::to_owned)),
        bundle_name,
        args,
        env,
        keep_alive,
        run_at_load,
        on_demand,
        process_type,
        associated_bundle_identifiers,
        owning_root: owning_root.to_path_buf(),
        app_bundle_path,
    })
}

fn parse_optional_string(
    raw: Option<&Value>,
    field: &str,
    path: &Path,
) -> Result<Option<String>, CtlError> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(CtlError::InvalidParams(format!(
            "component manifest '{}' field '{field}' must be a string",
            path.display()
        ))),
    }
}

fn parse_optional_validated_string(
    raw: Option<&Value>,
    field: &str,
    path: &Path,
    validate: fn(&str) -> Result<(), CtlError>,
) -> Result<Option<String>, CtlError> {
    let Some(s) = parse_optional_string(raw, field, path)? else {
        return Ok(None);
    };
    validate(&s)?;
    Ok(Some(s))
}

fn parse_optional_bool(raw: Option<&Value>, field: &str, path: &Path) -> Result<bool, CtlError> {
    match raw {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(CtlError::InvalidParams(format!(
            "component manifest '{}' field '{field}' must be a boolean",
            path.display()
        ))),
    }
}

fn parse_optional_object_map(
    raw: Option<&Value>,
    field: &str,
    path: &Path,
) -> Result<Option<Map<String, Value>>, CtlError> {
    match raw {
        None => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map.clone())),
        Some(_) => Err(CtlError::InvalidParams(format!(
            "component manifest '{}' field '{field}' must be an object",
            path.display()
        ))),
    }
}

const MAX_SQLITE_DBS: usize = 16;
const MAX_DOCTOR_ARGS: usize = 16;
const MAX_DOCTOR_CHECKS: usize = 32;
const MAX_SQLITE_DB_NAME_BYTES: usize = 128;
const ALLOWED_DOCTOR_CHECK_KINDS: &[&str] = &[
    "path_exists",
    "mode_check",
    "sqlite_header",
    "socket_dial",
    "command",
];

fn validate_sqlite_db_name(name: &str, manifest_path: &Path) -> Result<(), CtlError> {
    if name.is_empty()
        || name.len() > MAX_SQLITE_DB_NAME_BYTES
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' storage.sqlite_dbs[].name '{name}' is not a valid filename",
            manifest_path.display()
        )));
    }
    Ok(())
}

fn parse_storage_sqlite_dbs(
    storage: Option<&Map<String, Value>>,
    manifest_path: &Path,
) -> Result<Vec<ComponentSqliteDbSpec>, CtlError> {
    let Some(storage) = storage else {
        return Ok(Vec::new());
    };
    let Some(dbs_val) = storage.get("sqlite_dbs") else {
        return Ok(Vec::new());
    };
    let Some(items) = dbs_val.as_array() else {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' field 'storage.sqlite_dbs' must be an array",
            manifest_path.display()
        )));
    };
    if items.len() > MAX_SQLITE_DBS {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' exceeds {MAX_SQLITE_DBS} storage.sqlite_dbs entries",
            manifest_path.display()
        )));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(rec) = item.as_object() else {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' storage.sqlite_dbs entry must be an object",
                manifest_path.display()
            )));
        };
        let name = rec.get("name").and_then(Value::as_str).ok_or_else(|| {
            CtlError::InvalidParams(format!(
                "component manifest '{}' storage.sqlite_dbs entry missing 'name'",
                manifest_path.display()
            ))
        })?;
        validate_sqlite_db_name(name, manifest_path)?;
        let rel_path = rec.get("rel_path").and_then(Value::as_str).ok_or_else(|| {
            CtlError::InvalidParams(format!(
                "component manifest '{}' storage.sqlite_dbs entry missing 'rel_path'",
                manifest_path.display()
            ))
        })?;
        validate_relative_manifest_path(rel_path)?;
        let schema_v64 = rec
            .get("schema_version")
            .and_then(Value::as_u64)
            .filter(|&v| v >= 1)
            .ok_or_else(|| {
                CtlError::InvalidParams(format!(
                    "component manifest '{}' storage.sqlite_dbs entry missing integer schema_version >= 1",
                    manifest_path.display()
                ))
            })?;
        let schema_version = u32::try_from(schema_v64).map_err(|_| {
            CtlError::InvalidParams(format!(
                "component manifest '{}' schema_version {schema_v64} exceeds u32",
                manifest_path.display()
            ))
        })?;
        let backup = rec.get("backup").and_then(Value::as_bool).unwrap_or(true);
        let rollback = rec.get("rollback").and_then(Value::as_bool).unwrap_or(true);
        out.push(ComponentSqliteDbSpec {
            name: name.to_owned(),
            rel_path: rel_path.to_owned(),
            schema_version,
            backup,
            rollback,
        });
    }
    Ok(out)
}

type ParsedDoctorSection = (
    Option<String>,
    Vec<String>,
    bool,
    Vec<ComponentDoctorCheckSpec>,
);

fn parse_doctor_section(
    doctor: Option<&Map<String, Value>>,
    manifest_path: &Path,
) -> Result<ParsedDoctorSection, CtlError> {
    let Some(doc_obj) = doctor else {
        return Ok((None, Vec::new(), false, Vec::new()));
    };
    let bin_rel = match doc_obj.get("bin_rel") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            validate_relative_manifest_path(s)?;
            Some(s.clone())
        }
        Some(_) => {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' field 'doctor.bin_rel' must be a string",
                manifest_path.display()
            )));
        }
    };
    let mut doctor_args = Vec::new();
    if let Some(args_val) = doc_obj.get("args") {
        let Some(arr) = args_val.as_array() else {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' field 'doctor.args' must be an array",
                manifest_path.display()
            )));
        };
        if arr.len() > MAX_DOCTOR_ARGS {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' exceeds {MAX_DOCTOR_ARGS} doctor.args entries",
                manifest_path.display()
            )));
        }
        for item in arr {
            let Some(arg) = item.as_str() else {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' doctor.args entries must be strings",
                    manifest_path.display()
                )));
            };
            validate_launch_arg(arg)?;
            doctor_args.push(arg.to_owned());
        }
    }
    let supports_fix = doc_obj
        .get("supports_fix")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut checks = Vec::new();
    if let Some(checks_val) = doc_obj.get("checks") {
        let Some(arr) = checks_val.as_array() else {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' field 'doctor.checks' must be an array",
                manifest_path.display()
            )));
        };
        if arr.len() > MAX_DOCTOR_CHECKS {
            return Err(CtlError::InvalidParams(format!(
                "component manifest '{}' exceeds {MAX_DOCTOR_CHECKS} doctor.checks entries",
                manifest_path.display()
            )));
        }
        for item in arr {
            let Some(rec) = item.as_object() else {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' doctor.checks entry must be an object",
                    manifest_path.display()
                )));
            };
            let id = rec
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    CtlError::InvalidParams(format!(
                        "component manifest '{}' doctor.checks entry missing 'id'",
                        manifest_path.display()
                    ))
                })?
                .to_owned();
            let kind = rec
                .get("kind")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    CtlError::InvalidParams(format!(
                        "component manifest '{}' doctor.checks entry missing 'kind'",
                        manifest_path.display()
                    ))
                })?
                .to_owned();
            if !ALLOWED_DOCTOR_CHECK_KINDS.contains(&kind.as_str()) {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' doctor check '{id}' has unsupported kind '{kind}'",
                    manifest_path.display()
                )));
            }
            let target_rel = match rec.get("target_rel") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    validate_relative_manifest_path(s)?;
                    Some(s.clone())
                }
                Some(_) => {
                    return Err(CtlError::InvalidParams(format!(
                        "component manifest '{}' doctor check '{id}' target_rel must be string",
                        manifest_path.display()
                    )));
                }
            };
            let fix_hint = rec
                .get("fix_hint")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            checks.push(ComponentDoctorCheckSpec {
                id,
                kind,
                target_rel,
                fix_hint,
            });
        }
    }
    Ok((bin_rel, doctor_args, supports_fix, checks))
}

/// Safely dereferences a `.../releases/current` symlink while guaranteeing the resolved target
/// stays strictly inside `.../releases/` and is itself not a symlink.
pub fn resolve_releases_current_root(owning_root: &Path) -> Result<PathBuf, CtlError> {
    reject_path_traversal(owning_root, "owning_root")?;
    let norm_root = normalize_lexical(owning_root);
    let is_releases_current = norm_root.file_name() == Some(OsStr::new("current"))
        && norm_root.parent().and_then(Path::file_name) == Some(OsStr::new("releases"));
    if !is_releases_current {
        return Ok(norm_root);
    }
    let Some(releases_dir) = norm_root.parent() else {
        return Ok(norm_root);
    };
    let _ = check_not_symlink(releases_dir)?;
    let meta = match fs::symlink_metadata(&norm_root) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(norm_root),
        Err(err) => {
            return Err(CtlError::io(format!("stat '{}'", norm_root.display()), err));
        }
    };
    if !meta.file_type().is_symlink() {
        return Ok(norm_root);
    }

    let link_target = fs::read_link(&norm_root)
        .map_err(|err| CtlError::io(format!("read_link '{}'", norm_root.display()), err))?;
    reject_path_traversal(&link_target, "releases/current")?;
    let raw_resolved = if link_target.is_absolute() {
        link_target
    } else {
        releases_dir.join(link_target)
    };
    reject_path_traversal(&raw_resolved, "releases/current")?;
    let resolved = normalize_lexical(&raw_resolved);
    if !resolved.starts_with(releases_dir) || resolved == releases_dir {
        return Err(CtlError::InvalidParams(format!(
            "releases/current target '{}' escapes '{}'",
            resolved.display(),
            releases_dir.display()
        )));
    }
    check_no_symlink_components_under(releases_dir, &resolved)?;
    Ok(resolved)
}

/// Unified bundle-aware target resolver handling `releases/current` and `Contents/*` via
/// `bundle_name` across `app_bundle_dirs` (e.g. when `~/.owo/global/components/*.json` shadows
/// `/Applications/OwO Print.app`).
///
/// Fails closed on path traversal, intermediate or leaf symlinks, escaping `releases/current`
/// symlinks, and untrusted container/bundle/target owner/mode (`0o022`, `/Applications`
/// root-owner rule).
pub fn resolve_target_path(
    owning_root: &Path,
    app_bundle_path: Option<&Path>,
    bundle_name: Option<&str>,
    rel: &str,
    app_bundle_dirs: &[PathBuf],
) -> Result<ResolvedTargetPath, CtlError> {
    resolve_target_path_with_uid(
        owning_root,
        app_bundle_path,
        bundle_name,
        rel,
        app_bundle_dirs,
        current_euid(),
    )
}

fn resolve_target_path_with_uid(
    owning_root: &Path,
    app_bundle_path: Option<&Path>,
    bundle_name: Option<&str>,
    rel: &str,
    app_bundle_dirs: &[PathBuf],
    expected_uid: u32,
) -> Result<ResolvedTargetPath, CtlError> {
    validate_relative_manifest_path(rel)?;
    reject_path_traversal(owning_root, "owning_root")?;
    if let Some(bundle) = bundle_name {
        validate_bundle_name(bundle)?;
    }

    if let Some(bundle_root) = app_bundle_path {
        reject_path_traversal(bundle_root, "app_bundle_path")?;
        let norm_bundle = normalize_lexical(bundle_root);
        let target = norm_bundle.join(rel);
        check_no_symlink_components_under(&norm_bundle, &target)?;
        verify_bundle_target_ancestors(&norm_bundle, &target, expected_uid)?;
        let exists = match check_not_symlink(&target)? {
            Some(meta) => {
                verify_target_owner_and_mode(&target, &meta, Some(&norm_bundle), expected_uid)?;
                true
            }
            None => false,
        };
        return Ok(ResolvedTargetPath {
            check_root: norm_bundle.clone(),
            bundle_root: Some(norm_bundle),
            path: target,
            exists,
        });
    }

    let effective_root = resolve_releases_current_root(owning_root)?;

    if rel.starts_with("Contents/")
        && let Some(bundle_name) = bundle_name
    {
        let mut candidates: Vec<(PathBuf, PathBuf, PathBuf, bool)> =
            Vec::with_capacity(app_bundle_dirs.len().saturating_add(2));
        let mut push_unique =
            |check_root: PathBuf, bundle_root: PathBuf, target: PathBuf, check_parent_dir: bool| {
                if !candidates
                    .iter()
                    .any(|(_, _, existing, _)| existing == &target)
                {
                    candidates.push((check_root, bundle_root, target, check_parent_dir));
                }
            };

        let direct_bundle = effective_root.join(bundle_name);
        push_unique(
            effective_root.clone(),
            direct_bundle.clone(),
            direct_bundle.join(rel),
            false,
        );

        let prefix_apps_bundle = effective_root.join("Applications").join(bundle_name);
        push_unique(
            effective_root.clone(),
            prefix_apps_bundle.clone(),
            prefix_apps_bundle.join(rel),
            true,
        );

        for apps_dir in app_bundle_dirs {
            reject_path_traversal(apps_dir, "app_bundle_dir")?;
            let norm_apps = normalize_lexical(apps_dir);
            let apps_bundle = norm_apps.join(bundle_name);
            push_unique(norm_apps, apps_bundle.clone(), apps_bundle.join(rel), true);
        }

        for (check_root, bundle_root, target, check_parent_dir) in &candidates {
            if *check_parent_dir && let Some(parent_dir) = bundle_root.parent() {
                let _ = verify_app_bundles_dir(parent_dir, expected_uid)?;
            }

            check_no_symlink_components_under(check_root, target)?;
            if check_not_symlink(bundle_root)?.is_none() {
                continue;
            }
            verify_bundle_target_ancestors(bundle_root, target, expected_uid)?;
            if let Some(meta) = check_not_symlink(target)? {
                verify_target_owner_and_mode(target, &meta, Some(bundle_root), expected_uid)?;
                return Ok(ResolvedTargetPath {
                    check_root: check_root.clone(),
                    bundle_root: Some(bundle_root.clone()),
                    path: target.clone(),
                    exists: true,
                });
            }
        }

        let (fb_check_root, fb_bundle_root) = app_bundle_dirs
            .last()
            .map(|dir| {
                let norm = normalize_lexical(dir);
                let bundle = norm.join(bundle_name);
                (norm, bundle)
            })
            .unwrap_or_else(|| (effective_root.clone(), effective_root.join(bundle_name)));
        let fb_path = fb_bundle_root.join(rel);
        return Ok(ResolvedTargetPath {
            check_root: fb_check_root,
            bundle_root: Some(fb_bundle_root),
            path: fb_path,
            exists: false,
        });
    }

    let target = effective_root.join(rel);
    check_no_symlink_components_under(&effective_root, &target)?;
    let exists = match check_not_symlink(&target)? {
        Some(meta) => {
            verify_target_owner_and_mode(&target, &meta, None, expected_uid)?;
            true
        }
        None => false,
    };
    Ok(ResolvedTargetPath {
        check_root: effective_root,
        bundle_root: None,
        path: target,
        exists,
    })
}

/// Opens a resolved target file TOCTOU-free (`O_NOFOLLOW | O_NONBLOCK`, `fstat` regular-file,
/// and UID/mode check honoring the `/Applications` root-owner rule when `resolved.bundle_root`
/// is a direct system bundle).
pub fn open_verified_target_file(resolved: &ResolvedTargetPath) -> Result<File, CtlError> {
    open_verified_target_file_with_uid(resolved, current_euid())
}

fn open_verified_target_file_with_uid(
    resolved: &ResolvedTargetPath,
    expected_uid: u32,
) -> Result<File, CtlError> {
    reject_path_traversal(&resolved.check_root, "resolved.check_root")?;
    reject_path_traversal(&resolved.path, "resolved.path")?;
    if let Some(ref bundle_root) = resolved.bundle_root {
        reject_path_traversal(bundle_root, "resolved.bundle_root")?;
    }
    check_no_symlink_components_under(&resolved.check_root, &resolved.path)?;
    if let Some(ref bundle_root) = resolved.bundle_root {
        verify_bundle_target_ancestors(bundle_root, &resolved.path, expected_uid)?;
    }
    let file = open_regular_nofollow(&resolved.path)?;
    let meta = file
        .metadata()
        .map_err(|err| CtlError::io(format!("fstat target '{}'", resolved.path.display()), err))?;
    verify_target_owner_and_mode(
        &resolved.path,
        &meta,
        resolved.bundle_root.as_deref(),
        expected_uid,
    )?;
    Ok(file)
}

fn verify_target_owner_and_mode(
    target: &Path,
    meta: &fs::Metadata,
    bundle_root: Option<&Path>,
    expected_uid: u32,
) -> Result<(), CtlError> {
    let allow_root_owner = bundle_root.is_some_and(is_system_applications_bundle);
    verify_owner_and_mode(
        target,
        meta,
        allow_root_owner,
        expected_uid,
        if allow_root_owner {
            "bundle target"
        } else {
            "component target"
        },
    )
}

fn resolved_bundle_path_with_uid(
    app_bundle_path: Option<&Path>,
    bundle_name: Option<&str>,
    app_bundle_dirs: &[PathBuf],
    expected_uid: u32,
) -> Result<Option<PathBuf>, CtlError> {
    if let Some(path) = app_bundle_path {
        reject_path_traversal(path, "app_bundle_path")?;
        let norm = normalize_lexical(path);
        if check_not_symlink(&norm)?.is_none() {
            return Ok(None);
        }
        verify_bundle_dir_chain(&norm, expected_uid)?;
        return Ok(Some(norm));
    }
    let Some(name) = bundle_name else {
        return Ok(None);
    };
    validate_bundle_name(name)?;
    for dir in app_bundle_dirs {
        let norm_dir = normalize_lexical(dir);
        if verify_app_bundles_dir(&norm_dir, expected_uid)?.is_none() {
            continue;
        }
        let candidate = norm_dir.join(name);
        if check_not_symlink(&candidate)?.is_none() {
            continue;
        }
        verify_bundle_dir_chain(&candidate, expected_uid)?;
        return Ok(Some(candidate));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    struct ScopedTempDir(PathBuf);

    impl ScopedTempDir {
        fn new(tag: &str) -> Result<Self, io::Error> {
            let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "owo-ctl-manifest-test-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir)?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
            Ok(Self(dir))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScopedTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn mkdir_mode(path: &Path, mode: u32) -> TestResult {
        fs::create_dir_all(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    fn write_file_mode(path: &Path, bytes: &[u8], mode: u32) -> TestResult {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
            let mut cur = parent.to_path_buf();
            // Ensure freshly created parents aren't 0o022 under permissive umask.
            while cur.exists() {
                let m = fs::symlink_metadata(&cur)?.permissions().mode() & 0o7777;
                if (m & 0o022) != 0 {
                    let _ = fs::set_permissions(&cur, fs::Permissions::from_mode(0o700));
                }
                if cur == std::env::temp_dir() {
                    break;
                }
                let Some(next) = cur.parent() else {
                    break;
                };
                cur = next.to_path_buf();
            }
        }
        fs::write(path, bytes)?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(())
    }

    fn write_json_0600(path: &Path, val: &Value) -> TestResult {
        let bytes = serde_json::to_vec_pretty(val)?;
        write_file_mode(path, &bytes, 0o600)
    }

    #[test]
    fn strict_validators_accept_valid_and_reject_malicious_inputs() -> TestResult {
        // validate_bundle_name
        assert!(validate_bundle_name("OwO Mux.app").is_ok());
        assert!(validate_bundle_name("OwO Buddy (Dev).app").is_ok());
        assert!(validate_bundle_name("a.app").is_ok());
        for bad in [
            "",
            ".app",
            "OwO Mux",
            "../OwO Mux.app",
            "sub/OwO Mux.app",
            "sub\\OwO Mux.app",
            "OwO..Mux.app",
            "OwO\0Mux.app",
            " OwO.app",
            "-OwO.app",
            "OwO;rm.app",
            &format!("{}.app", "a".repeat(65)),
        ] {
            assert!(
                validate_bundle_name(bad).is_err(),
                "expected bundle_name '{bad}' to fail"
            );
        }

        // validate_launch_label
        assert!(validate_launch_label("dev.owo.ptyd").is_ok());
        assert!(validate_launch_label("dev.owo.hw-broker").is_ok());
        for bad in [
            "",
            "a",
            "Dev.owo.ptyd",
            ".dev.owo",
            "-dev.owo",
            "dev..owo",
            "dev_owo",
            "dev/owo",
            &"a".repeat(65),
        ] {
            assert!(
                validate_launch_label(bad).is_err(),
                "expected launch.label '{bad}' to fail"
            );
        }

        // validate_relative_manifest_path & validate_icon_rel_path
        assert!(validate_relative_manifest_path("libexec/owo-ptyd").is_ok());
        assert!(validate_relative_manifest_path("Contents/MacOS/owo-printd").is_ok());
        assert!(validate_icon_rel_path("assets/icon.svg").is_ok());
        assert!(validate_icon_rel_path("a.png").is_ok());
        assert!(validate_icon_rel_path(".png").is_err());
        assert!(validate_icon_rel_path("assets/evil.sh").is_err());
        for bad in [
            "",
            "/etc/passwd",
            "libexec/owo-ptyd/",
            "libexec//owo-ptyd",
            "libexec\\owo-ptyd",
            ".",
            "..",
            "../evil",
            "libexec/../evil",
            "libexec/./evil",
            "libexec/owo ptyd",
            "libexec/owo\0ptyd",
            &"a".repeat(257),
        ] {
            assert!(
                validate_relative_manifest_path(bad).is_err(),
                "expected rel path '{bad}' to fail"
            );
        }

        // validate_launch_arg (safeArgString) & validate_launch_env_entry
        assert!(validate_launch_arg("serve").is_ok());
        assert!(validate_launch_arg("${OWO_HOME}/global/run/owod.sock").is_ok());
        assert!(validate_launch_arg("--range=1..5").is_ok());
        for bad in [
            "",
            "..",
            "../escape",
            "a/..",
            "--config=..",
            "--config=../secret",
            "foo ..",
            "http://evil.example",
            "--url=HTTPS://evil.example/payload",
            "foo http://evil.example",
            "bad\0arg",
            "bad\narg",
            &"a".repeat(257),
        ] {
            assert!(
                validate_launch_arg(bad).is_err(),
                "expected launch.arg '{bad}' to fail"
            );
        }
        assert!(validate_launch_env_entry("OWO_MODE", "prefix").is_ok());
        assert!(validate_launch_env_entry("_PRIVATE_1", "").is_ok());
        assert!(validate_launch_env_entry("1BAD", "x").is_err());
        assert!(validate_launch_env_entry("BAD-KEY", "x").is_err());
        assert!(validate_launch_env_entry("OK_KEY", "bad\0val").is_err());
        assert!(validate_launch_env_entry("OK_KEY", &"v".repeat(257)).is_err());

        // Ensure error message for env value does not leak the value itself.
        let env_err = validate_launch_env_entry("API_SECRET", "super-secret\0token")
            .err()
            .ok_or("expected env value error")?;
        assert!(!env_err.to_string().contains("super-secret"));

        Ok(())
    }

    #[test]
    fn parse_app_bundle_dirs_and_derive_install_prefix_fail_closed() -> TestResult {
        // OWO_APP_BUNDLE_DIRS="" disables scanning completely.
        assert_eq!(
            parse_app_bundle_dirs(Some(OsStr::new("")), Some(OsStr::new("/home/example")))?,
            Vec::<PathBuf>::new()
        );

        // Explicit colon-separated absolute paths normalize trailing `/` and deduplicate in order.
        assert_eq!(
            parse_app_bundle_dirs(Some(OsStr::new("/opt/apps/::/tmp/apps/.:/opt/apps")), None)?,
            vec![PathBuf::from("/opt/apps"), PathBuf::from("/tmp/apps")]
        );

        // Fail-closed on traversal or relative entries.
        assert!(parse_app_bundle_dirs(Some(OsStr::new("/tmp/a/../b")), None).is_err());
        assert!(parse_app_bundle_dirs(Some(OsStr::new("relative/apps")), None).is_err());
        assert!(parse_app_bundle_dirs(Some(OsStr::new("/tmp/ok:rel")), None).is_err());

        // Default includes /Applications and $HOME/Applications.
        assert_eq!(
            parse_app_bundle_dirs(None, Some(OsStr::new("/tmp/test-home")))?,
            vec![
                PathBuf::from("/Applications"),
                PathBuf::from("/tmp/test-home/Applications")
            ]
        );
        // Traversal in HOME fails closed.
        assert!(parse_app_bundle_dirs(None, Some(OsStr::new("/tmp/../escape"))).is_err());

        // derive_install_prefix_from_exe
        assert_eq!(
            derive_install_prefix_from_exe(Path::new("/opt/owo/bin/owo")),
            Some(PathBuf::from("/opt/owo"))
        );
        assert_eq!(
            derive_install_prefix_from_exe(Path::new("/opt/owo/libexec/owod")),
            Some(PathBuf::from("/opt/owo"))
        );
        assert_eq!(
            derive_install_prefix_from_exe(Path::new("/var/owo/releases/rev-42/owod")),
            Some(PathBuf::from("/var/owo/releases/rev-42"))
        );
        assert_eq!(
            derive_install_prefix_from_exe(Path::new("relative/bin/owo")),
            None
        );
        assert_eq!(
            derive_install_prefix_from_exe(Path::new("/opt/owo/../evil/bin/owo")),
            None
        );

        // derive_install_prefix_with fails closed on relative/traversal OWO_PREFIX.
        assert!(derive_install_prefix_with(Some(OsStr::new("rel/prefix")), None).is_err());
        assert!(derive_install_prefix_with(Some(OsStr::new("/opt/../evil")), None).is_err());
        assert_eq!(
            derive_install_prefix_with(Some(OsStr::new("/opt/owo/")), None)?,
            Some(PathBuf::from("/opt/owo"))
        );

        Ok(())
    }

    #[test]
    fn parse_modes_keep_alive_process_type_bundle_precedence_and_raw_maps() -> TestResult {
        let manifest_path = Path::new("/tmp/ptyd.json");
        let owning_root = Path::new("/opt/owo");

        let full_raw = serde_json::to_vec(&json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.0.0",
            "name": "OwO PTY Host",
            "bundle_name": "OwO Top.app",
            "executable_rel": "libexec/owo-ptyd-top",
            "launch": {
                "label": "dev.owo.ptyd",
                "bin_rel": "libexec/owo-ptyd",
                "bundle_name": "OwO Launch.app",
                "args": ["serve"],
                "env": { "OWO_MODE": "v2" },
                "keep_alive": { "SuccessfulExit": false },
                "run_at_load": true,
                "on_demand": false,
                "process_type": "Interactive",
                "associated_bundle_identifiers": ["dev.owo.mux", "dev.owo.mux", "dev.owo.pty"]
            },
            "storage": {
                "sqlite_dbs": [{ "name": "ptyd.db", "rel_path": "ptyd.db", "schema_version": 1 }]
            },
            "doctor": {
                "supports_fix": true,
                "checks": [{ "id": "ptyd-mode", "kind": "mode_check", "target_rel": "ptyd.db" }]
            }
        }))?;

        let parsed = parse_component_manifest_bytes(
            &full_raw,
            manifest_path,
            owning_root,
            None,
            ManifestParseMode::StrictV2,
        )?;
        assert_eq!(parsed.service_id, "ptyd");
        assert_eq!(parsed.version.as_deref(), Some("2.0.0"));
        assert_eq!(parsed.display_name, "OwO PTY Host");
        // Unified bundle_name precedence: launch.bundle_name overrides top-level bundle_name.
        assert_eq!(parsed.bundle_name.as_deref(), Some("OwO Launch.app"));
        let launch = parsed.launch.as_ref().ok_or("missing launch")?;
        assert_eq!(launch.bundle_name.as_deref(), Some("OwO Launch.app"));
        assert_eq!(launch.keep_alive, KeepAlivePolicy::SuccessfulExit(false));
        assert!(launch.keep_alive.is_enabled());
        assert!(!KeepAlivePolicy::SuccessfulExit(true).is_enabled());
        assert_eq!(launch.process_type, ProcessType::Interactive);
        assert_eq!(launch.process_type.as_plist_str(), "Interactive");
        assert_eq!(
            launch.associated_bundle_identifiers,
            vec!["dev.owo.mux".to_owned(), "dev.owo.pty".to_owned()]
        );
        assert!(
            parsed
                .storage
                .as_ref()
                .is_some_and(|m| m.contains_key("sqlite_dbs"))
        );
        assert!(
            parsed
                .doctor
                .as_ref()
                .is_some_and(|m| m.contains_key("checks"))
        );
        assert_eq!(parsed.sqlite_dbs.len(), 1);
        assert_eq!(parsed.sqlite_dbs[0].name, "ptyd.db");
        assert_eq!(parsed.doctor_checks.len(), 1);
        assert_eq!(parsed.doctor_checks[0].kind, "mode_check");
        assert!(parsed.doctor_supports_fix);

        // Top-level bundle_name still fails closed even when launch.bundle_name is valid.
        let bad_top_bundle = serde_json::to_vec(&json!({
            "schema_version": 2,
            "service_id": "mux",
            "version": "2.0.0",
            "bundle_name": "../Evil.app",
            "launch": { "bundle_name": "OwO Mux.app" }
        }))?;
        assert!(
            parse_component_manifest_bytes(
                &bad_top_bundle,
                manifest_path,
                owning_root,
                None,
                ManifestParseMode::StrictV2,
            )
            .is_err()
        );

        // Explicit `null` for `launch.process_type` and `launch.keep_alive` fails closed in both modes.
        for bad_launch in [
            json!({ "bin_rel": "libexec/owo-ptyd", "process_type": null }),
            json!({ "bin_rel": "libexec/owo-ptyd", "process_type": "Realtime" }),
            json!({ "bin_rel": "libexec/owo-ptyd", "keep_alive": null }),
            json!({ "bin_rel": "libexec/owo-ptyd", "keep_alive": {} }),
        ] {
            let raw = serde_json::to_vec(&json!({
                "schema_version": 2,
                "service_id": "ptyd",
                "version": "2.0.0",
                "launch": bad_launch
            }))?;
            for mode in [
                ManifestParseMode::StrictV2,
                ManifestParseMode::OptionalFields,
            ] {
                assert!(
                    parse_component_manifest_bytes(&raw, manifest_path, owning_root, None, mode)
                        .is_err()
                );
            }
        }

        // Empty, oversized (> 64 chars), or control-char name/display_name fail closed.
        for bad_name in ["", &"x".repeat(65), "bad\nname"] {
            let raw = serde_json::to_vec(&json!({
                "schema_version": 2,
                "service_id": "ptyd",
                "version": "2.0.0",
                "display_name": bad_name,
                "launch": { "bin_rel": "libexec/owo-ptyd" }
            }))?;
            assert!(
                parse_component_manifest_bytes(
                    &raw,
                    manifest_path,
                    owning_root,
                    None,
                    ManifestParseMode::StrictV2,
                )
                .is_err()
            );
        }

        // Forbidden direct_socket_path and unix_path fail closed in both modes.
        for key in ["direct_socket_path", "unix_path"] {
            let forbidden = serde_json::to_vec(&json!({
                "schema_version": 2,
                "service_id": "bad",
                "version": "2.0.0",
                key: "/tmp/side.sock",
                "launch": { "bin_rel": "bin/bad" }
            }))?;
            for mode in [
                ManifestParseMode::StrictV2,
                ManifestParseMode::OptionalFields,
            ] {
                assert!(
                    parse_component_manifest_bytes(
                        &forbidden,
                        manifest_path,
                        owning_root,
                        None,
                        mode,
                    )
                    .is_err()
                );
            }
        }

        // Legacy optional-field fixture (omits schema_version, version, launch):
        // rejected in StrictV2, accepted in OptionalFields.
        let legacy = br#"{"service_id":"passive"}"#;
        assert!(
            parse_component_manifest_bytes(
                legacy,
                manifest_path,
                owning_root,
                None,
                ManifestParseMode::StrictV2,
            )
            .is_err()
        );
        let legacy_ok = parse_component_manifest_bytes(
            legacy,
            manifest_path,
            owning_root,
            None,
            ManifestParseMode::OptionalFields,
        )?;
        assert_eq!(legacy_ok.service_id, "passive");
        assert_eq!(legacy_ok.display_name, "passive");
        assert!(legacy_ok.version.is_none());
        assert!(legacy_ok.launch.is_none());
        let info = legacy_ok.to_component_info()?;
        assert!(!info.cold_start_supported);

        Ok(())
    }

    #[test]
    fn system_applications_and_uid_mode_policies() {
        let user_uid = 501;

        assert!(is_system_applications_bundle(Path::new(
            "/Applications/OwO Print.app"
        )));
        assert!(is_system_applications_bundle(Path::new(
            "/Applications/OwO Print.app/"
        )));
        assert!(!is_system_applications_bundle(Path::new(
            "/home/test/Applications/OwO Print.app"
        )));
        assert!(!is_system_applications_bundle(Path::new(
            "/Applications/Nested/OwO Print.app"
        )));
        assert!(!is_system_applications_bundle(Path::new(
            "/Applications/.."
        )));

        // Direct /Applications/<Name>.app allows root or same-UID, never 0o022.
        assert!(is_trusted_bundle_owner_and_mode(0, 0o755, user_uid, true));
        assert!(is_trusted_bundle_owner_and_mode(0, 0o644, user_uid, true));
        assert!(is_trusted_bundle_owner_and_mode(
            user_uid, 0o755, user_uid, true
        ));
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o775, user_uid, true));
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o757, user_uid, true));
        assert!(!is_trusted_bundle_owner_and_mode(
            999, 0o755, user_uid, true
        ));

        // Non-/Applications bundles disallow root when running as non-root.
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o755, user_uid, false));
        assert!(is_trusted_bundle_owner_and_mode(
            user_uid, 0o700, user_uid, false
        ));

        // /Applications container allows root:admin 0775 (`(mode & 0o002) == 0`), refuses 0777 & foreign UID.
        assert!(is_trusted_app_bundles_dir_owner_and_mode(
            Path::new("/Applications"),
            0,
            0o775,
            user_uid
        ));
        assert!(!is_trusted_app_bundles_dir_owner_and_mode(
            Path::new("/Applications"),
            0,
            0o777,
            user_uid
        ));
        assert!(!is_trusted_app_bundles_dir_owner_and_mode(
            Path::new("/Applications"),
            999,
            0o755,
            user_uid
        ));
        // User app dir refuses 0775 and foreign UID.
        assert!(!is_trusted_app_bundles_dir_owner_and_mode(
            Path::new("/tmp/user-apps"),
            user_uid,
            0o775,
            user_uid
        ));
        assert!(!is_trusted_app_bundles_dir_owner_and_mode(
            Path::new("/tmp/user-apps"),
            0,
            0o755,
            user_uid
        ));
    }

    #[test]
    fn symlink_trailing_slash_fifo_uid_mode_and_64kib_cap_enforced_fail_closed() -> TestResult {
        let uid = current_euid();
        let foreign_uid = uid.wrapping_add(1);

        // 1. Intermediate symlink on global/components under $OWO_HOME is refused.
        let tmp_inter = ScopedTempDir::new("inter-sym")?;
        let owo_home = tmp_inter.path().join("owo-home");
        mkdir_mode(&owo_home, 0o700)?;
        let real_global = tmp_inter.path().join("real-global");
        mkdir_mode(&real_global.join("components"), 0o700)?;
        symlink(&real_global, owo_home.join("global"))?;
        let err = scan_component_roots_with_uid(
            &[ComponentScanRoot::components_dir_under(
                owo_home.clone(),
                owo_home.join("global/components"),
                owo_home.clone(),
            )],
            ManifestParseMode::StrictV2,
            uid,
        )
        .err()
        .ok_or("expected intermediate symlink refusal")?;
        assert!(matches!(err, CtlError::SymlinkRefused(_)));

        // 2. Trailing `/` and `/.` on symlinked components_dir and apps_dir cannot bypass lstat.
        let tmp_slash = ScopedTempDir::new("trailing-slash")?;
        let real_dir = tmp_slash.path().join("real");
        mkdir_mode(&real_dir, 0o700)?;
        let link_dir = tmp_slash.path().join("sym");
        symlink(&real_dir, &link_dir)?;
        for suffix in ["/", "/."] {
            let tricked = PathBuf::from(format!("{}{suffix}", link_dir.display()));
            assert!(matches!(
                check_not_symlink(&tricked),
                Err(CtlError::SymlinkRefused(_))
            ));
            assert!(matches!(
                verify_and_list_components_dir(&tricked, None, uid),
                Err(CtlError::SymlinkRefused(_))
            ));
            assert!(matches!(
                verify_and_list_app_bundles_dir(&tricked, uid),
                Err(CtlError::SymlinkRefused(_))
            ));
        }

        // 3. Symlinked manifest file (`O_NOFOLLOW` / `ELOOP`) is refused.
        let tmp_sym_file = ScopedTempDir::new("sym-file")?;
        let comp_dir = tmp_sym_file.path().join("components");
        mkdir_mode(&comp_dir, 0o700)?;
        let target_json = tmp_sym_file.path().join("real.json");
        write_json_0600(
            &target_json,
            &json!({ "schema_version": 2, "service_id": "sym", "version": "2.0.0", "launch": { "bin_rel": "bin/sym" } }),
        )?;
        symlink(&target_json, comp_dir.join("sym.json"))?;
        let err = scan_component_roots_with_uid(
            &[ComponentScanRoot::components_dir(
                comp_dir,
                tmp_sym_file.path().to_path_buf(),
            )],
            ManifestParseMode::StrictV2,
            uid,
        )
        .err()
        .ok_or("expected manifest file ELOOP refusal")?;
        assert!(matches!(err, CtlError::SymlinkRefused(_)));

        // 4. Named pipe (FIFO) fails closed immediately without blocking (`O_NONBLOCK`).
        let tmp_fifo = ScopedTempDir::new("fifo")?;
        let fifo_path = tmp_fifo.path().join("pipe.json");
        let c_fifo = CString::new(fifo_path.as_os_str().as_bytes())?;
        // SAFETY: `c_fifo` is a valid NUL-terminated path with mode 0o600.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo must succeed");
        let fifo_err = open_regular_nofollow(&fifo_path)
            .err()
            .ok_or("expected FIFO refusal")?;
        assert!(matches!(fifo_err, CtlError::InvalidParams(_)));

        // 5. Symlinked .app, Contents, and Resources chain links are refused.
        for link_segment in ["app", "contents", "resources"] {
            let tmp_b = ScopedTempDir::new(&format!("bundle-sym-{link_segment}"))?;
            let apps = tmp_b.path().join("Apps");
            mkdir_mode(&apps, 0o700)?;
            let decoy = tmp_b.path().join("decoy");
            mkdir_mode(&decoy.join("Contents/Resources"), 0o700)?;
            let app = apps.join("OwO Sym.app");
            match link_segment {
                "app" => symlink(&decoy, &app)?,
                "contents" => {
                    mkdir_mode(&app, 0o700)?;
                    symlink(decoy.join("Contents"), app.join("Contents"))?;
                }
                _ => {
                    mkdir_mode(&app.join("Contents"), 0o700)?;
                    symlink(
                        decoy.join("Contents/Resources"),
                        app.join("Contents/Resources"),
                    )?;
                }
            }
            let err = scan_component_roots_with_uid(
                &[ComponentScanRoot::AppBundlesDir(apps)],
                ManifestParseMode::StrictV2,
                uid,
            )
            .err()
            .ok_or("expected bundle chain symlink refusal")?;
            assert!(
                matches!(err, CtlError::SymlinkRefused(_)),
                "segment={link_segment}, got={err:?}"
            );
        }

        // 6. Group-writable (0o620), foreign UID, and mismatched app_bundle_path fail closed.
        let tmp_perm = ScopedTempDir::new("perm")?;
        let comp_perm = tmp_perm.path().join("components");
        mkdir_mode(&comp_perm, 0o700)?;
        let mpath = comp_perm.join("a.json");
        write_json_0600(
            &mpath,
            &json!({ "schema_version": 2, "service_id": "alpha", "version": "2.0.0", "launch": { "bin_rel": "bin/a" } }),
        )?;
        fs::set_permissions(&mpath, fs::Permissions::from_mode(0o620))?;
        assert!(matches!(
            load_component_manifest(
                &mpath,
                tmp_perm.path(),
                None,
                uid,
                ManifestParseMode::StrictV2
            ),
            Err(CtlError::InsecurePermissions { .. })
        ));
        fs::set_permissions(&mpath, fs::Permissions::from_mode(0o600))?;
        assert!(matches!(
            load_component_manifest(
                &mpath,
                tmp_perm.path(),
                None,
                foreign_uid,
                ManifestParseMode::StrictV2,
            ),
            Err(CtlError::InsecurePermissions { .. })
        ));
        // Passing `/Applications/OwO Fake.app` for a manifest outside that bundle fails closed.
        assert!(matches!(
            load_component_manifest(
                &mpath,
                tmp_perm.path(),
                Some(PathBuf::from("/Applications/OwO Fake.app")),
                uid,
                ManifestParseMode::StrictV2,
            ),
            Err(CtlError::InvalidParams(_))
        ));

        // 7. > 64 KiB manifest is refused fail-closed.
        let tmp_big = ScopedTempDir::new("big")?;
        let big_path = tmp_big.path().join("big.json");
        let pad = "a".repeat((MAX_COMPONENT_MANIFEST_BYTES as usize) + 16);
        write_file_mode(&big_path, pad.as_bytes(), 0o600)?;
        assert!(matches!(
            load_component_manifest(
                &big_path,
                tmp_big.path(),
                None,
                uid,
                ManifestParseMode::StrictV2
            ),
            Err(CtlError::InvalidParams(_))
        ));

        Ok(())
    }

    #[test]
    fn duplicate_service_ids_fail_closed_same_root_and_first_wins_cross_root() -> TestResult {
        let uid = current_euid();

        // Same-root duplicate fails closed (flat dir).
        let tmp_same = ScopedTempDir::new("dup-same")?;
        let comp = tmp_same.path().join("components");
        mkdir_mode(&comp, 0o700)?;
        write_json_0600(
            &comp.join("a.json"),
            &json!({ "schema_version": 2, "service_id": "dup", "version": "2.0.0", "launch": { "bin_rel": "bin/a" } }),
        )?;
        write_json_0600(
            &comp.join("b.json"),
            &json!({ "schema_version": 2, "service_id": "dup", "version": "2.0.1", "launch": { "bin_rel": "bin/b" } }),
        )?;
        assert!(matches!(
            scan_component_roots_with_uid(
                &[ComponentScanRoot::components_dir(
                    comp,
                    tmp_same.path().to_path_buf(),
                )],
                ManifestParseMode::StrictV2,
                uid,
            ),
            Err(CtlError::InvalidParams(_))
        ));

        // Same-root duplicate fails closed (.app bundles dir).
        let tmp_same_app = ScopedTempDir::new("dup-same-app")?;
        let apps = tmp_same_app.path().join("Apps");
        mkdir_mode(&apps, 0o700)?;
        write_json_0600(
            &apps.join("OwO One.app/Contents/Resources/owo-component.json"),
            &json!({ "schema_version": 2, "service_id": "print", "version": "2.0.0", "launch": { "bundle_name": "OwO One.app" } }),
        )?;
        write_json_0600(
            &apps.join("OwO Two.app/Contents/Resources/owo-component.json"),
            &json!({ "schema_version": 2, "service_id": "print", "version": "2.0.0", "launch": { "bundle_name": "OwO Two.app" } }),
        )?;
        assert!(matches!(
            scan_component_roots_with_uid(
                &[ComponentScanRoot::AppBundlesDir(apps)],
                ManifestParseMode::StrictV2,
                uid,
            ),
            Err(CtlError::InvalidParams(_))
        ));

        // Cross-root duplicate uses first-root-wins.
        let tmp_cross = ScopedTempDir::new("dup-cross")?;
        let root1 = tmp_cross.path().join("r1/components");
        let root2 = tmp_cross.path().join("r2/components");
        let apps3 = tmp_cross.path().join("Apps");
        mkdir_mode(&root1, 0o700)?;
        mkdir_mode(&root2, 0o700)?;
        mkdir_mode(&apps3, 0o700)?;
        write_json_0600(
            &root1.join("print.json"),
            &json!({ "schema_version": 2, "service_id": "print", "version": "2.1.0", "display_name": "Root1 Print", "launch": { "bundle_name": "OwO Print.app" } }),
        )?;
        write_json_0600(
            &root2.join("print.json"),
            &json!({ "schema_version": 2, "service_id": "print", "version": "2.0.0", "display_name": "Root2 Print", "launch": { "bundle_name": "OwO Print.app" } }),
        )?;
        write_json_0600(
            &apps3.join("OwO Print.app/Contents/Resources/owo-component.json"),
            &json!({ "schema_version": 2, "service_id": "print", "version": "1.9.0", "display_name": "Bundle Print", "launch": { "bundle_name": "OwO Print.app" } }),
        )?;
        let map = scan_component_roots_with_uid(
            &[
                ComponentScanRoot::components_dir(root1, tmp_cross.path().join("r1")),
                ComponentScanRoot::components_dir(root2, tmp_cross.path().join("r2")),
                ComponentScanRoot::AppBundlesDir(apps3),
            ],
            ManifestParseMode::StrictV2,
            uid,
        )?;
        assert_eq!(map.len(), 1);
        assert_eq!(
            map.get("print").map(|m| m.display_name.as_str()),
            Some("Root1 Print")
        );

        Ok(())
    }

    #[test]
    fn resolve_target_path_handles_releases_current_and_shadowed_app_bundles() -> TestResult {
        let uid = current_euid();
        let tmp = ScopedTempDir::new("target-resolve")?;

        // 1. Valid releases/current symlink resolves safely inside releases/.
        let releases = tmp.path().join("global/releases");
        let rev = releases.join("2026-01-01");
        let daemon_bin = rev.join("libexec/owo-ptyd");
        write_file_mode(&daemon_bin, b"#!/bin/sh\nexit 0\n", 0o755)?;
        let current_link = releases.join("current");
        symlink("2026-01-01", &current_link)?;

        let resolved_daemon =
            resolve_target_path_with_uid(&current_link, None, None, "libexec/owo-ptyd", &[], uid)?;
        assert!(resolved_daemon.exists);
        assert_eq!(resolved_daemon.path, daemon_bin);
        assert_eq!(resolved_daemon.check_root, rev);
        let _verified_fd = open_verified_target_file_with_uid(&resolved_daemon, uid)?;

        // 1b. Group-writable non-bundle binary (0o775) fails closed in resolve_target_path.
        fs::set_permissions(&daemon_bin, fs::Permissions::from_mode(0o775))?;
        assert!(matches!(
            resolve_target_path_with_uid(&current_link, None, None, "libexec/owo-ptyd", &[], uid),
            Err(CtlError::InsecurePermissions { .. })
        ));
        fs::set_permissions(&daemon_bin, fs::Permissions::from_mode(0o755))?;

        // 2. Escaping releases/current symlink fails closed (even with trailing `/` or `/.`).
        let escape_tmp = ScopedTempDir::new("release-escape")?;
        let esc_releases = escape_tmp.path().join("releases");
        mkdir_mode(&esc_releases, 0o700)?;
        let outside = escape_tmp.path().join("outside");
        mkdir_mode(&outside, 0o700)?;
        let esc_current = esc_releases.join("current");
        symlink(&outside, &esc_current)?;
        for suffix in ["", "/", "/."] {
            let esc_candidate = PathBuf::from(format!("{}{suffix}", esc_current.display()));
            assert!(
                matches!(
                    resolve_target_path_with_uid(
                        &esc_candidate,
                        None,
                        None,
                        "libexec/owo-ptyd",
                        &[],
                        uid,
                    ),
                    Err(CtlError::InvalidParams(_))
                ),
                "expected escaping releases/current{suffix} to fail closed"
            );
        }

        // 3. Shadowed .app bundle: flat ~/.owo/global/components/owo-print.json (app_bundle_path=None,
        //    owning_root=releases/current, bundle_name="OwO Print.app") resolves Contents/MacOS/owo-printd
        //    inside app_bundle_dirs cleanly and passes O_NOFOLLOW + UID/mode verification.
        let apps_dir = tmp.path().join("Applications");
        let print_app = apps_dir.join("OwO Print.app");
        let print_bin = print_app.join("Contents/MacOS/owo-printd");
        write_file_mode(&print_bin, b"#!/bin/sh\nexit 0\n", 0o755)?;
        for d in [
            &apps_dir,
            &print_app,
            &print_app.join("Contents"),
            &print_app.join("Contents/MacOS"),
        ] {
            fs::set_permissions(d, fs::Permissions::from_mode(0o755))?;
        }

        let resolved_print = resolve_target_path_with_uid(
            &current_link,
            None,
            Some("OwO Print.app"),
            "Contents/MacOS/owo-printd",
            std::slice::from_ref(&apps_dir),
            uid,
        )?;
        assert!(resolved_print.exists);
        assert_eq!(resolved_print.path, print_bin);
        assert_eq!(
            resolved_print.bundle_root.as_deref(),
            Some(print_app.as_path())
        );
        let _verified_print_fd = open_verified_target_file_with_uid(&resolved_print, uid)?;

        // 4. Shadowed bundle target with group-writable binary (0o775) fails closed.
        fs::set_permissions(&print_bin, fs::Permissions::from_mode(0o775))?;
        assert!(matches!(
            resolve_target_path_with_uid(
                &current_link,
                None,
                Some("OwO Print.app"),
                "Contents/MacOS/owo-printd",
                std::slice::from_ref(&apps_dir),
                uid,
            ),
            Err(CtlError::InsecurePermissions { .. })
        ));
        fs::set_permissions(&print_bin, fs::Permissions::from_mode(0o755))?;

        // 4b. Group-writable (0o775) app_bundle_dir fails closed in BOTH resolve_target_path
        //     (including when effective_root/Applications == apps_dir) AND resolved_bundle_path_with.
        fs::set_permissions(&apps_dir, fs::Permissions::from_mode(0o775))?;
        assert!(matches!(
            resolve_target_path_with_uid(
                tmp.path(),
                None,
                Some("OwO Print.app"),
                "Contents/MacOS/owo-printd",
                std::slice::from_ref(&apps_dir),
                uid,
            ),
            Err(CtlError::InsecurePermissions { .. })
        ));
        assert!(matches!(
            resolved_bundle_path_with_uid(
                None,
                Some("OwO Print.app"),
                std::slice::from_ref(&apps_dir),
                uid,
            ),
            Err(CtlError::InsecurePermissions { .. })
        ));
        fs::set_permissions(&apps_dir, fs::Permissions::from_mode(0o755))?;

        // 5. Shadowed bundle replaced by a symlink fails closed.
        let sym_apps = tmp.path().join("SymApps");
        mkdir_mode(&sym_apps, 0o700)?;
        symlink(&print_app, sym_apps.join("OwO Print.app"))?;
        assert!(matches!(
            resolve_target_path_with_uid(
                &current_link,
                None,
                Some("OwO Print.app"),
                "Contents/MacOS/owo-printd",
                std::slice::from_ref(&sym_apps),
                uid,
            ),
            Err(CtlError::SymlinkRefused(_))
        ));

        // 6. Missing shadowed bundle returns exists=false with expected fallback path.
        let empty_apps = tmp.path().join("EmptyApps");
        mkdir_mode(&empty_apps, 0o700)?;
        let missing = resolve_target_path_with_uid(
            &current_link,
            None,
            Some("OwO Print.app"),
            "Contents/MacOS/owo-printd",
            std::slice::from_ref(&empty_apps),
            uid,
        )?;
        assert!(!missing.exists);
        assert_eq!(
            missing.path,
            empty_apps.join("OwO Print.app/Contents/MacOS/owo-printd")
        );

        // 7. Chained releases/current symlink (`current -> hop -> rev`) fails closed.
        let hop_link = releases.join("hop");
        symlink("2026-01-01", &hop_link)?;
        fs::remove_file(&current_link)?;
        symlink("hop", &current_link)?;
        assert!(matches!(
            resolve_target_path_with_uid(&current_link, None, None, "libexec/owo-ptyd", &[], uid),
            Err(CtlError::SymlinkRefused(_))
        ));

        // 8. Manifest & LaunchSpec helper methods delegate cleanly to resolve_target_path.
        let print_manifest = parse_component_manifest_bytes(
            &serde_json::to_vec(&json!({
                "schema_version": 2,
                "service_id": "print",
                "version": "2.0.0",
                "bundle_name": "OwO Print.app",
                "launch": {
                    "bin_rel": "Contents/MacOS/owo-printd",
                    "bundle_name": "OwO Print.app",
                    "keep_alive": { "SuccessfulExit": false }
                }
            }))?,
            Path::new("/tmp/owo-print.json"),
            &rev,
            None,
            ManifestParseMode::StrictV2,
        )?;
        let via_manifest = print_manifest
            .resolve_target_path("Contents/MacOS/owo-printd", std::slice::from_ref(&apps_dir))?;
        assert!(via_manifest.exists);
        assert_eq!(via_manifest.path, print_bin);
        assert_eq!(
            print_manifest.resolved_executable_with(std::slice::from_ref(&apps_dir))?,
            Some(print_bin)
        );
        let launch_spec = print_manifest
            .launch
            .as_ref()
            .ok_or("missing launch spec")?;
        assert!(launch_spec.is_supervisable());
        assert_eq!(
            launch_spec.resolved_bundle_path_with(std::slice::from_ref(&apps_dir))?,
            Some(print_app)
        );

        Ok(())
    }

    #[test]
    fn schema_fixtures_workspace_manifests_json_depth_and_exact_size_boundary() -> TestResult {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let fixtures_root = workspace_root.join("spec/schemas/v2/fixtures");
        let valid_dir = fixtures_root.join("valid");
        let invalid_dir = fixtures_root.join("invalid");

        let mut valid_count = 0usize;
        for entry in fs::read_dir(&valid_dir)? {
            let path = entry?.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("owo-component-") && n.ends_with(".json"))
            {
                let raw = fs::read(&path)?;
                let parsed = parse_component_manifest_bytes(
                    &raw,
                    &path,
                    Path::new("/opt/owo"),
                    None,
                    ManifestParseMode::StrictV2,
                )?;
                let _ = parsed.to_component_info()?;
                valid_count += 1;
            }
        }
        assert!(
            valid_count >= 2,
            "expected >= 2 valid owo-component fixtures"
        );

        let mut invalid_count = 0usize;
        for entry in fs::read_dir(&invalid_dir)? {
            let path = entry?.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("owo-component-") && n.ends_with(".json"))
            {
                let raw = fs::read(&path)?;
                assert!(
                    parse_component_manifest_bytes(
                        &raw,
                        &path,
                        Path::new("/opt/owo"),
                        None,
                        ManifestParseMode::StrictV2,
                    )
                    .is_err(),
                    "expected invalid fixture '{}' to fail closed",
                    path.display()
                );
                invalid_count += 1;
            }
        }
        assert!(
            invalid_count >= 3,
            "expected >= 3 invalid owo-component fixtures"
        );

        // All live workspace crates/*, apps/*, and swift/* owo-component.json manifests
        // must parse cleanly under StrictV2, including typed storage and doctor sections.
        let mut live_count = 0usize;
        for root_name in ["crates", "apps", "swift"] {
            let root = workspace_root.join(root_name);
            if !root.is_dir() {
                continue;
            }
            for entry in fs::read_dir(&root)? {
                let manifest_path = entry?.path().join(COMPONENT_MANIFEST_FILENAME);
                if manifest_path.is_file() {
                    let raw = fs::read(&manifest_path)?;
                    let parsed = parse_component_manifest_bytes(
                        &raw,
                        &manifest_path,
                        Path::new("/opt/owo"),
                        None,
                        ManifestParseMode::StrictV2,
                    )?;
                    let _ = parsed.to_component_info()?;
                    live_count += 1;
                }
            }
        }
        assert!(
            live_count >= 12,
            "expected >= 12 workspace owo-component.json manifests, found {live_count}"
        );

        // Deeply nested JSON (> MAX_JSON_DEPTH) fails closed.
        let mut deep = String::from(
            r#"{"schema_version":2,"service_id":"deep","version":"2.0.0","launch":{"bin_rel":"bin/a"},"x":"#,
        );
        for _ in 0..70 {
            deep.push('[');
        }
        for _ in 0..70 {
            deep.push(']');
        }
        deep.push('}');
        let depth_err = parse_component_manifest_bytes(
            deep.as_bytes(),
            Path::new("/tmp/deep.json"),
            Path::new("/opt/owo"),
            None,
            ManifestParseMode::StrictV2,
        )
        .err()
        .ok_or("expected JSON depth error")?;
        assert!(matches!(depth_err, CtlError::JsonDepthExceeded { .. }));

        // Exact 64 KiB payload succeeds; 64 KiB + 1 byte fails closed.
        let prefix = br#"{"schema_version":2,"service_id":"exact","version":"2.0.0","launch":{"bin_rel":"bin/a"},"pad":""#;
        let suffix = br#""}"#;
        let pad_len = (MAX_COMPONENT_MANIFEST_BYTES as usize) - prefix.len() - suffix.len();
        let mut exact = Vec::with_capacity(MAX_COMPONENT_MANIFEST_BYTES as usize);
        exact.extend_from_slice(prefix);
        exact.extend(std::iter::repeat_n(b'p', pad_len));
        exact.extend_from_slice(suffix);
        assert_eq!(exact.len() as u64, MAX_COMPONENT_MANIFEST_BYTES);
        assert!(
            parse_component_manifest_bytes(
                &exact,
                Path::new("/tmp/exact.json"),
                Path::new("/opt/owo"),
                None,
                ManifestParseMode::StrictV2,
            )
            .is_ok()
        );

        let mut over = Vec::with_capacity((MAX_COMPONENT_MANIFEST_BYTES as usize) + 1);
        over.extend_from_slice(prefix);
        over.extend(std::iter::repeat_n(b'p', pad_len + 1));
        over.extend_from_slice(suffix);
        assert_eq!(over.len() as u64, MAX_COMPONENT_MANIFEST_BYTES + 1);
        assert!(
            parse_component_manifest_bytes(
                &over,
                Path::new("/tmp/over.json"),
                Path::new("/opt/owo"),
                None,
                ManifestParseMode::StrictV2,
            )
            .is_err()
        );

        // infer_owning_root_for_component_dir (including relative `share/owo/components` guard)
        assert_eq!(
            infer_owning_root_for_component_dir(
                Path::new("/opt/owo/share/owo/components"),
                Some(Path::new("/ignored"))
            ),
            PathBuf::from("/opt/owo")
        );
        assert_eq!(
            infer_owning_root_for_component_dir(
                Path::new("share/owo/components"),
                Some(Path::new("/opt/owo"))
            ),
            PathBuf::from("/opt/owo")
        );
        assert_eq!(
            infer_owning_root_for_component_dir(
                Path::new("/tmp/home/global/components"),
                Some(Path::new("/opt/owo"))
            ),
            PathBuf::from("/opt/owo")
        );
        assert_eq!(
            infer_owning_root_for_component_dir(Path::new("/tmp/home/global/components"), None),
            PathBuf::from("/tmp/home/global")
        );

        Ok(())
    }

    #[test]
    fn typed_storage_and_doctor_fail_closed_on_kind_and_traversal() -> TestResult {
        let manifest_path = Path::new("/tmp/typed-storage.json");
        let owning_root = Path::new("/opt/owo");
        let valid = serde_json::to_vec(&json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.0.0",
            "launch": { "bin_rel": "libexec/owo-ptyd" },
            "storage": {
                "sqlite_dbs": [{
                    "name": "ptyd.db",
                    "rel_path": "dbs/ptyd.db",
                    "schema_version": 1,
                    "backup": true,
                    "rollback": false
                }]
            },
            "doctor": {
                "bin_rel": "libexec/owo-ptyd",
                "args": ["--doctor"],
                "supports_fix": false,
                "checks": [{
                    "id": "ptyd-mode",
                    "kind": "mode_check",
                    "target_rel": "ptyd.db",
                    "fix_hint": "tighten mode"
                }]
            }
        }))?;
        let parsed = parse_component_manifest_bytes(
            &valid,
            manifest_path,
            owning_root,
            None,
            ManifestParseMode::StrictV2,
        )?;
        assert_eq!(parsed.sqlite_dbs.len(), 1);
        assert_eq!(parsed.sqlite_dbs[0].rel_path, "dbs/ptyd.db");
        assert!(!parsed.sqlite_dbs[0].rollback);
        assert_eq!(parsed.doctor_bin_rel.as_deref(), Some("libexec/owo-ptyd"));
        assert_eq!(parsed.doctor_args, vec!["--doctor".to_owned()]);
        assert_eq!(parsed.doctor_checks[0].id, "ptyd-mode");

        let bad_kind = serde_json::to_vec(&json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.0.0",
            "launch": { "bin_rel": "libexec/owo-ptyd" },
            "doctor": {
                "checks": [{ "id": "bad", "kind": "shell_eval" }]
            }
        }))?;
        let kind_err = parse_component_manifest_bytes(
            &bad_kind,
            manifest_path,
            owning_root,
            None,
            ManifestParseMode::StrictV2,
        )
        .err()
        .ok_or("expected invalid doctor.checks[].kind to fail")?;
        assert!(
            kind_err.to_string().contains("unsupported kind"),
            "got {kind_err}"
        );

        let traversal = serde_json::to_vec(&json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.0.0",
            "launch": { "bin_rel": "libexec/owo-ptyd" },
            "storage": {
                "sqlite_dbs": [{
                    "name": "ptyd.db",
                    "rel_path": "../escape.db",
                    "schema_version": 1
                }]
            }
        }))?;
        assert!(
            parse_component_manifest_bytes(
                &traversal,
                manifest_path,
                owning_root,
                None,
                ManifestParseMode::StrictV2,
            )
            .is_err(),
            "sqlite rel_path traversal must fail closed"
        );

        let oversized = serde_json::to_vec(&json!({
            "schema_version": 2,
            "service_id": "ptyd",
            "version": "2.0.0",
            "launch": { "bin_rel": "libexec/owo-ptyd" },
            "storage": {
                "sqlite_dbs": (0..17).map(|i| json!({
                    "name": format!("db{i}.db"),
                    "rel_path": format!("db{i}.db"),
                    "schema_version": 1
                })).collect::<Vec<_>>()
            }
        }))?;
        let oversized_err = parse_component_manifest_bytes(
            &oversized,
            manifest_path,
            owning_root,
            None,
            ManifestParseMode::StrictV2,
        )
        .err()
        .ok_or("expected oversized storage.sqlite_dbs to fail")?;
        assert!(
            oversized_err.to_string().contains("exceeds"),
            "got {oversized_err}"
        );
        Ok(())
    }
}
