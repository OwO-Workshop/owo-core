//! Open coding-agent manifest (`AgentManifest`) and hardened `$OWO_HOME/agents/*.json`
//! registry (`AgentRegistry`) shared across `owo-ptyd`, `owo-mux`, and `owo-cli`.
//!
//! Zero HTTP/network dependencies (Zone B1 compliant) and zero `unwrap`/`expect`/`panic`
//! (`RULE-025`).

use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::MAX_JSON_DEPTH;
use crate::agent_profile::{
    is_generic_wrapper_name, matches_profile, normalize_agent_slug, normalize_exec_name,
    try_normalize_agent_slug,
};
use crate::codec::check_json_depth;
use crate::session_presets::{is_valid_agent_kind, is_valid_preset_icon};

/// Current [`AgentManifest`] schema version (`1`).
pub const AGENT_MANIFEST_SCHEMA_VERSION: u32 = 1;
/// Hard per-file byte limit (`16 KiB`) when loading `$OWO_HOME/agents/*.json`.
pub const MAX_AGENT_MANIFEST_BYTES: usize = 16 * 1024;
/// Maximum number of custom manifests loaded from `$OWO_HOME/agents/*.json`.
pub const MAX_AGENT_MANIFESTS: usize = 64;
/// Upper bound on total `.json` files inspected in a single scan to avoid directory-flood DoS.
const MAX_AGENT_MANIFEST_FILES_SCANNED: usize = MAX_AGENT_MANIFESTS * 4;
/// Maximum display name length for an [`AgentManifest`].
pub const MAX_AGENT_NAME_LEN: usize = 80;
/// Maximum short label length for an [`AgentManifest`].
pub const MAX_AGENT_SHORT_LABEL_LEN: usize = 24;
/// Maximum monogram length (`1..=3` uppercase ASCII alphanumerics).
pub const MAX_AGENT_MONOGRAM_LEN: usize = 3;
/// Maximum command length for an [`AgentManifest`].
pub const MAX_AGENT_COMMAND_LEN: usize = 256;
/// Maximum default CLI arguments per [`AgentManifest`].
pub const MAX_AGENT_ARGS: usize = 32;
/// Maximum length of a single CLI argument in [`AgentManifest::args`].
pub const MAX_AGENT_ARG_LEN: usize = 256;
/// Maximum process/package aliases per [`AgentManifest`].
pub const MAX_AGENT_PROCESS_ALIASES: usize = 16;
/// Maximum length of a single process alias string.
pub const MAX_AGENT_ALIAS_LEN: usize = 64;

/// Reserved agent IDs that custom disk manifests are never permitted to override.
pub const RESERVED_NON_OVERRIDABLE_AGENTS: [&str; 3] = ["shell", "print", "generic_shell"];

/// Declarative coding-agent manifest (`$OWO_HOME/agents/<id>.json`, `schema_version = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentManifest {
    /// Manifest schema version (must be `1`).
    pub schema_version: u32,
    /// Canonical lowercase agent slug (`1..=64` ASCII `[a-z0-9][a-z0-9_-]*`).
    pub id: String,
    /// Human-readable display name (e.g. `"Pi Coding Agent"`).
    pub name: String,
    /// Optional short display label for compact pills and badges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_label: Option<String>,
    /// Optional 1..=3 uppercase ASCII alphanumeric Boring monogram (e.g. `"PI"`, `"OPC"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monogram: Option<String>,
    /// Optional default executable/command to spawn (omitted for `"shell"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Optional default CLI arguments passed to `command`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Process names or package runner hints mapped to this agent in `match_process`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub process_aliases: Vec<String>,
    /// Optional allowlisted tile icon slug (`PRESET_ICON_SLUGS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Optional auth provider slug bound by default for this agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_provider: Option<String>,
    /// Whether this agent is shown in session pickers and launch menus (defaults to `true`).
    #[serde(default = "default_show_in_picker")]
    pub show_in_picker: bool,
    /// Optional per-effort argv fragments (`low` / `medium` / `high`) for interactive PTY launch.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_args: BTreeMap<String, Vec<String>>,
    /// Optional initial briefing injection mode (`argv` or `pty`). Missing values use PTY injection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_prompt_mode: Option<String>,
}

fn default_show_in_picker() -> bool {
    true
}

/// Validation error returned by [`AgentManifest::validate`] or [`AgentManifest::validate_custom`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentManifestError {
    InvalidField(String),
}

impl fmt::Display for AgentManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidField(msg) => write!(f, "invalid agent manifest: {msg}"),
        }
    }
}

impl Error for AgentManifestError {}

/// Non-fatal diagnostic emitted when loading or reloading `$OWO_HOME/agents/*.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentLoadNotice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub message: String,
}

/// Returns `true` if `id` is a reserved slug (`"shell"`, `"print"`, or `"generic_shell"`)
/// that user manifests under `$OWO_HOME/agents/` cannot override.
#[must_use]
pub fn is_reserved_non_overridable_id(id: &str) -> bool {
    RESERVED_NON_OVERRIDABLE_AGENTS.contains(&id)
}

fn contains_control_chars(raw: &str) -> bool {
    raw.chars().any(char::is_control)
}

fn is_valid_process_alias(alias: &str) -> bool {
    if alias.is_empty() || alias.len() > MAX_AGENT_ALIAS_LEN {
        return false;
    }
    if alias.contains("..") || alias.ends_with('/') {
        return false;
    }
    let bytes = alias.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_alphanumeric() || first == b'@') {
        return false;
    }
    bytes.iter().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'@' | b'-')
    })
}

fn derive_monogram_from_id(id: &str) -> String {
    let derived: String = id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(MAX_AGENT_MONOGRAM_LEN)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if derived.is_empty() {
        "AGT".to_owned()
    } else {
        derived
    }
}

impl AgentManifest {
    /// Validates all manifest fields (allows built-in `"shell"`, rejects `"print"` and `"generic_shell"`).
    pub fn validate(&self) -> Result<(), AgentManifestError> {
        if self.schema_version != AGENT_MANIFEST_SCHEMA_VERSION {
            return Err(AgentManifestError::InvalidField(format!(
                "unsupported schema_version {} (expected {AGENT_MANIFEST_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if !is_valid_agent_kind(&self.id) || self.id == "generic_shell" || self.id == "print" {
            return Err(AgentManifestError::InvalidField(format!(
                "invalid agent id '{}'",
                self.id
            )));
        }
        if self.name.trim().is_empty()
            || self.name.chars().count() > MAX_AGENT_NAME_LEN
            || contains_control_chars(&self.name)
        {
            return Err(AgentManifestError::InvalidField(format!(
                "name must be 1..={MAX_AGENT_NAME_LEN} non-control characters"
            )));
        }
        if let Some(short) = self.short_label.as_deref()
            && (short.trim().is_empty()
                || short.chars().count() > MAX_AGENT_SHORT_LABEL_LEN
                || contains_control_chars(short))
        {
            return Err(AgentManifestError::InvalidField(format!(
                "short_label must be 1..={MAX_AGENT_SHORT_LABEL_LEN} non-control characters"
            )));
        }
        if let Some(monogram) = self.monogram.as_deref()
            && (monogram.is_empty()
                || monogram.len() > MAX_AGENT_MONOGRAM_LEN
                || !monogram
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
        {
            return Err(AgentManifestError::InvalidField(format!(
                "monogram '{monogram}' must be 1..={MAX_AGENT_MONOGRAM_LEN} ASCII [A-Z0-9]"
            )));
        }
        if let Some(command) = self.command.as_deref()
            && (command.trim().is_empty()
                || command.chars().count() > MAX_AGENT_COMMAND_LEN
                || contains_control_chars(command))
        {
            return Err(AgentManifestError::InvalidField(format!(
                "command must be 1..={MAX_AGENT_COMMAND_LEN} non-control characters"
            )));
        }
        if self.args.len() > MAX_AGENT_ARGS {
            return Err(AgentManifestError::InvalidField(format!(
                "args exceed maximum of {MAX_AGENT_ARGS}"
            )));
        }
        for arg in &self.args {
            if arg.chars().count() > MAX_AGENT_ARG_LEN
                || arg.contains('\0')
                || arg.contains('\n')
                || arg.contains('\r')
            {
                return Err(AgentManifestError::InvalidField(format!(
                    "arg exceeds {MAX_AGENT_ARG_LEN} characters or contains NUL/newline"
                )));
            }
        }
        if self.process_aliases.len() > MAX_AGENT_PROCESS_ALIASES {
            return Err(AgentManifestError::InvalidField(format!(
                "process_aliases exceed maximum of {MAX_AGENT_PROCESS_ALIASES}"
            )));
        }
        let mut seen_aliases = HashSet::with_capacity(self.process_aliases.len());
        for alias in &self.process_aliases {
            if !is_valid_process_alias(alias) {
                return Err(AgentManifestError::InvalidField(format!(
                    "invalid process_alias '{alias}'"
                )));
            }
            if !seen_aliases.insert(alias.as_str()) {
                return Err(AgentManifestError::InvalidField(format!(
                    "duplicate process_alias '{alias}'"
                )));
            }
        }
        if let Some(icon) = self.icon.as_deref()
            && !is_valid_preset_icon(icon)
        {
            return Err(AgentManifestError::InvalidField(format!(
                "unsupported icon '{icon}'"
            )));
        }
        if let Some(provider) = self.auth_provider.as_deref()
            && !is_valid_agent_kind(provider)
        {
            return Err(AgentManifestError::InvalidField(format!(
                "invalid auth_provider '{provider}'"
            )));
        }
        Ok(())
    }

    /// Validates a user-supplied disk manifest, additionally refusing reserved IDs (`shell`, `print`, `generic_shell`).
    pub fn validate_custom(&self) -> Result<(), AgentManifestError> {
        if is_reserved_non_overridable_id(&self.id) {
            return Err(AgentManifestError::InvalidField(format!(
                "reserved agent id '{}' cannot be overridden",
                self.id
            )));
        }
        self.validate()
    }

    /// Returns [`Self::short_label`] when present, falling back to [`Self::name`].
    #[must_use]
    pub fn effective_short_label(&self) -> &str {
        self.short_label.as_deref().unwrap_or(self.name.as_str())
    }

    /// Returns [`Self::monogram`] when set, or a deterministic 1..=3 char uppercase monogram derived from [`Self::id`].
    #[must_use]
    pub fn effective_monogram(&self) -> String {
        if let Some(monogram) = self.monogram.as_deref() {
            return monogram.to_owned();
        }
        derive_monogram_from_id(&self.id)
    }

    /// Returns the effective tile icon slug (`"terminal"` when unset).
    #[must_use]
    pub fn effective_icon(&self) -> &str {
        self.icon.as_deref().unwrap_or("terminal")
    }

    fn matches_process_candidate(
        &self,
        program: &str,
        args: &[String],
        foreground_proc_name: Option<&str>,
    ) -> bool {
        if is_reserved_non_overridable_id(&self.id) {
            return false;
        }
        let mut owned_aliases: Vec<String> = Vec::with_capacity(self.process_aliases.len() + 2);
        owned_aliases.push(self.id.to_ascii_lowercase());
        if let Some(cmd) = self.command.as_deref() {
            let base = normalize_exec_name(cmd);
            if !base.is_empty()
                && !is_generic_wrapper_name(&base)
                && !owned_aliases.contains(&base)
            {
                owned_aliases.push(base);
            }
        }
        for alias in &self.process_aliases {
            let lower = alias.to_ascii_lowercase();
            if !owned_aliases.contains(&lower) {
                owned_aliases.push(lower);
            }
        }
        let alias_refs: Vec<&str> = owned_aliases.iter().map(String::as_str).collect();
        // Restrict path-substring package hints to scoped/hyphenated/longer names so a short
        // alias like `"pi"` never false-positives on an unrelated directory segment like `/home/pi/app.js`.
        let pkg_hints: Vec<&str> = owned_aliases
            .iter()
            .filter(|a| a.contains('/') || a.contains('-') || a.len() >= 4)
            .map(String::as_str)
            .collect();
        matches_profile(program, args, foreground_proc_name, &alias_refs, &pkg_hints)
    }
}

struct BuiltinAgentSpec {
    id: &'static str,
    name: &'static str,
    short_label: &'static str,
    monogram: &'static str,
    command: Option<&'static str>,
    aliases: &'static [&'static str],
    auth_provider: Option<&'static str>,
}

const BUILTIN_AGENT_SPECS: [BuiltinAgentSpec; 9] = [
    BuiltinAgentSpec {
        id: "shell",
        name: "Shell (zsh)",
        short_label: "Shell",
        monogram: "SHE",
        command: None,
        aliases: &[],
        auth_provider: None,
    },
    BuiltinAgentSpec {
        id: "claude",
        name: "Claude Code",
        short_label: "Claude",
        monogram: "CLA",
        command: Some("claude"),
        aliases: &["claude", "claude-code", "@anthropic-ai/claude-code"],
        auth_provider: Some("claude"),
    },
    BuiltinAgentSpec {
        id: "codex",
        name: "Codex CLI",
        short_label: "Codex",
        monogram: "COD",
        command: Some("codex"),
        aliases: &["codex", "codex-cli", "@openai/codex"],
        auth_provider: Some("codex"),
    },
    BuiltinAgentSpec {
        id: "agy",
        name: "Antigravity",
        short_label: "Agy",
        monogram: "AGY",
        command: Some("agy"),
        aliases: &["agy", "antigravity", "antigravity-cli"],
        auth_provider: Some("agy"),
    },
    BuiltinAgentSpec {
        id: "gemini",
        name: "Gemini CLI",
        short_label: "Gemini",
        monogram: "GEM",
        command: Some("gemini"),
        aliases: &["gemini", "gemini-cli", "@google/gemini-cli"],
        auth_provider: Some("gemini"),
    },
    BuiltinAgentSpec {
        id: "opencode",
        name: "OpenCode",
        short_label: "OpenCode",
        monogram: "OPC",
        command: Some("opencode"),
        aliases: &[
            "opencode",
            "opencode-cli",
            "opencode-ai",
            "opencode-darwin-arm64",
            "opencode-darwin-x64",
            "opencode-linux-x64",
            "opencode-linux-arm64",
        ],
        auth_provider: None,
    },
    BuiltinAgentSpec {
        id: "aider",
        name: "Aider",
        short_label: "Aider",
        monogram: "AID",
        command: Some("aider"),
        aliases: &["aider", "aider-chat"],
        auth_provider: None,
    },
    BuiltinAgentSpec {
        id: "kimi",
        name: "Kimi CLI",
        short_label: "Kimi",
        monogram: "KIM",
        command: Some("kimi"),
        aliases: &["kimi", "kimi-cli"],
        auth_provider: Some("kimi"),
    },
    BuiltinAgentSpec {
        id: "grok",
        name: "Grok CLI",
        short_label: "Grok",
        monogram: "GRO",
        command: Some("grok"),
        aliases: &["grok", "grok-cli"],
        auth_provider: Some("grok"),
    },
];

/// Returns the 9 canonical built-in [`AgentManifest`] seeds (`shell..grok`) with curated
/// Boring monograms (`SHE`/`CLA`/`COD`/`AGY`/`GEM`/`OPC`/`AID`/`KIM`/`GRO`).
#[must_use]
pub fn builtin_agent_manifests() -> Vec<AgentManifest> {
    BUILTIN_AGENT_SPECS
        .iter()
        .map(|spec| AgentManifest {
            schema_version: AGENT_MANIFEST_SCHEMA_VERSION,
            id: spec.id.to_owned(),
            name: spec.name.to_owned(),
            short_label: Some(spec.short_label.to_owned()),
            monogram: Some(spec.monogram.to_owned()),
            command: spec.command.map(str::to_owned),
            args: Vec::new(),
            process_aliases: spec.aliases.iter().map(|s| (*s).to_owned()).collect(),
            icon: None,
            auth_provider: spec.auth_provider.map(str::to_owned),
            show_in_picker: true,
            effort_args: BTreeMap::new(),
            initial_prompt_mode: None,
        })
        .collect()
}

/// Hardened manifest-driven coding-agent registry seeded with the 9 built-in agents and
/// extended by `$OWO_HOME/agents/*.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRegistry {
    manifests: Vec<AgentManifest>,
    lkg_by_file: BTreeMap<OsString, AgentManifest>,
    notices: Vec<AgentLoadNotice>,
}

impl Default for AgentRegistry {
    fn default() -> Self {
        Self::with_builtins()
    }
}

impl AgentRegistry {
    /// Creates a registry seeded with the 9 built-in agents and zero custom overrides.
    #[must_use]
    pub fn with_builtins() -> Self {
        Self {
            manifests: builtin_agent_manifests(),
            lkg_by_file: BTreeMap::new(),
            notices: Vec::new(),
        }
    }

    /// Loads built-ins plus any valid custom manifests from `dir` (`$OWO_HOME/agents`).
    ///
    /// Never fails fatally: unreadable, symlinked, non-regular, oversize (`>16 KiB`), malformed,
    /// or reserved-override (`shell`/`print`) files emit non-fatal [`AgentLoadNotice`] entries.
    #[must_use]
    pub fn load_from_dir(dir: &Path) -> Self {
        let mut reg = Self::with_builtins();
        let _ = reg.reload_from_dir(dir);
        reg
    }

    /// Loads built-ins plus `$OWO_HOME/agents/*.json`.
    #[must_use]
    pub fn load_from_owo_home(owo_home: &Path) -> Self {
        Self::load_from_dir(&owo_home.join("agents"))
    }

    /// Builds a registry from built-ins merged with an in-memory manifest list (e.g. synced from `ptyd.agent`).
    #[must_use]
    pub fn from_manifests(manifests: impl IntoIterator<Item = AgentManifest>) -> Self {
        let mut notices = Vec::new();
        let mut overrides_and_custom = BTreeMap::new();
        let mut extra_count = 0usize;
        let mut cap_noticed = false;
        for manifest in manifests {
            if let Err(err) = manifest.validate_custom() {
                // `list()` round-trips include the built-in `"shell"` manifest; skip it silently.
                if manifest.id != "shell" {
                    notices.push(AgentLoadNotice {
                        file: None,
                        message: format!("ignored manifest '{}': {err}", manifest.id),
                    });
                }
                continue;
            }
            let is_builtin = BUILTIN_AGENT_SPECS.iter().any(|b| b.id == manifest.id);
            if !is_builtin {
                if overrides_and_custom.contains_key(&manifest.id) {
                    continue;
                }
                if extra_count >= MAX_AGENT_MANIFESTS {
                    if !cap_noticed {
                        notices.push(AgentLoadNotice {
                            file: None,
                            message: format!(
                                "exceeded maximum of {MAX_AGENT_MANIFESTS} custom agent manifests"
                            ),
                        });
                        cap_noticed = true;
                    }
                    continue;
                }
                extra_count += 1;
            }
            overrides_and_custom
                .entry(manifest.id.clone())
                .or_insert(manifest);
        }
        Self {
            manifests: merge_builtins_and_custom(overrides_and_custom.into_values()),
            lkg_by_file: BTreeMap::new(),
            notices,
        }
    }

    /// Reloads `$OWO_HOME/agents/*.json` in place, preserving last-known-good (LKG) manifests
    /// whenever an existing file becomes unreadable, symlinked, oversize, malformed, or invalid.
    pub fn reload_from_dir(&mut self, dir: &Path) -> &[AgentLoadNotice] {
        self.notices.clear();

        // Pin the directory FD once (`O_NOFOLLOW | O_DIRECTORY | O_NONBLOCK | O_CLOEXEC`) and
        // enumerate + `openat` every entry relative to this FD to prevent directory-swap TOCTOU.
        let dir_file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(dir)
        {
            Ok(fd) => fd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.lkg_by_file.clear();
                self.manifests = builtin_agent_manifests();
                return &self.notices;
            }
            Err(err) => {
                self.notices.push(AgentLoadNotice {
                    file: None,
                    message: format!("agents directory rejected (preserving LKG): {err}"),
                });
                return &self.notices;
            }
        };

        let mut json_names = match read_json_filenames_from_dir_fd(dir_file.as_raw_fd()) {
            Ok(names) => names,
            Err(err) => {
                self.notices.push(AgentLoadNotice {
                    file: None,
                    message: format!("failed to read agents directory (preserving LKG): {err}"),
                });
                return &self.notices;
            }
        };
        json_names.sort();

        if json_names.len() > MAX_AGENT_MANIFEST_FILES_SCANNED {
            let skipped = json_names.len() - MAX_AGENT_MANIFEST_FILES_SCANNED;
            self.notices.push(AgentLoadNotice {
                file: None,
                message: format!(
                    "skipped {skipped} manifest file(s): exceeds scan limit of {MAX_AGENT_MANIFEST_FILES_SCANNED}"
                ),
            });
            json_names.truncate(MAX_AGENT_MANIFEST_FILES_SCANNED);
        }

        let mut next_lkg: BTreeMap<OsString, AgentManifest> = BTreeMap::new();
        let mut custom_by_id: BTreeMap<String, AgentManifest> = BTreeMap::new();
        let mut cap_skipped: usize = 0;

        for os_name in json_names {
            let file_label = os_name.to_string_lossy().into_owned();
            if custom_by_id.len() >= MAX_AGENT_MANIFESTS {
                cap_skipped += 1;
                continue;
            }

            let loaded = match load_single_manifest_at(dir_file.as_raw_fd(), &os_name) {
                Ok(manifest) => Some(manifest),
                Err(reason) => {
                    let preserved = self
                        .lkg_by_file
                        .get(&os_name)
                        .filter(|m| !custom_by_id.contains_key(&m.id))
                        .cloned();
                    let suffix = if preserved.is_some() {
                        " (preserved LKG)"
                    } else {
                        ""
                    };
                    self.notices.push(AgentLoadNotice {
                        file: Some(file_label.clone()),
                        message: format!("{reason}{suffix}"),
                    });
                    preserved
                }
            };

            let Some(manifest) = loaded else {
                continue;
            };
            if custom_by_id.contains_key(&manifest.id) {
                self.notices.push(AgentLoadNotice {
                    file: Some(file_label),
                    message: format!("duplicate agent id '{}' ignored", manifest.id),
                });
                continue;
            }
            custom_by_id.insert(manifest.id.clone(), manifest.clone());
            next_lkg.insert(os_name, manifest);
        }

        if cap_skipped > 0 {
            self.notices.push(AgentLoadNotice {
                file: None,
                message: format!(
                    "skipped {cap_skipped} manifest file(s): exceeds limit of {MAX_AGENT_MANIFESTS} agent manifests"
                ),
            });
        }

        self.lkg_by_file = next_lkg;
        self.manifests = merge_builtins_and_custom(custom_by_id.into_values());
        &self.notices
    }

    /// Returns all registered manifests in deterministic order (built-ins in canonical order,
    /// followed by custom manifests sorted by `id`).
    #[must_use]
    pub fn list(&self) -> &[AgentManifest] {
        &self.manifests
    }

    /// Returns manifests with `show_in_picker == true` in deterministic display order.
    #[must_use]
    pub fn picker_agents(&self) -> Vec<&AgentManifest> {
        self.manifests.iter().filter(|m| m.show_in_picker).collect()
    }

    /// Looks up a manifest by exact `id` or known built-in alias.
    ///
    /// Returns `None` for empty, invalid, or unregistered IDs.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&AgentManifest> {
        let lower = id.trim().to_ascii_lowercase();
        if is_valid_agent_kind(&lower)
            && let Some(exact) = self.manifests.iter().find(|m| m.id == lower)
        {
            return Some(exact);
        }
        let slug = try_normalize_agent_slug(id)?;
        self.manifests.iter().find(|m| m.id == slug)
    }

    /// Returns the Boring-mode monogram for `id` (e.g. `"opencode"` -> `"OPC"`, `"kimi"` -> `"KIM"`,
    /// `"grok"` -> `"GRO"`, `"pi"` -> `"PI"`, `"print"` -> `"PRT"`).
    #[must_use]
    pub fn monogram_for(&self, id: &str) -> String {
        if let Some(manifest) = self.get(id) {
            return manifest.effective_monogram();
        }
        let slug = normalize_agent_slug(id);
        if slug == "print" {
            return "PRT".to_owned();
        }
        if let Some(manifest) = self.manifests.iter().find(|m| m.id == slug) {
            return manifest.effective_monogram();
        }
        derive_monogram_from_id(&slug)
    }

    /// Matches a running process (foreground process name first, then launch `program`/`args`)
    /// against registered non-shell agents in deterministic order.
    #[must_use]
    pub fn match_process(
        &self,
        program: &str,
        args: &[String],
        foreground_proc_name: Option<&str>,
    ) -> Option<&AgentManifest> {
        if let Some(fg) = foreground_proc_name.filter(|s| !s.trim().is_empty())
            && let Some(found) = self
                .manifests
                .iter()
                .find(|m| m.matches_process_candidate("", &[], Some(fg)))
        {
            return Some(found);
        }
        self.manifests
            .iter()
            .find(|m| m.matches_process_candidate(program, args, None))
    }

    /// Returns sorted deduplicated `auth_provider` slugs declared by registered agents.
    #[must_use]
    pub fn auth_providers(&self) -> Vec<String> {
        let mut providers: Vec<String> = self
            .manifests
            .iter()
            .filter_map(|m| m.auth_provider.clone())
            .collect();
        providers.sort();
        providers.dedup();
        providers
    }

    /// Returns non-fatal notices recorded during the most recent load or reload.
    #[must_use]
    pub fn notices(&self) -> &[AgentLoadNotice] {
        &self.notices
    }
}

fn merge_builtins_and_custom(custom: impl IntoIterator<Item = AgentManifest>) -> Vec<AgentManifest> {
    let mut manifests = builtin_agent_manifests();
    let mut extras = BTreeMap::new();
    for item in custom {
        if let Some(slot) = manifests.iter_mut().find(|m| m.id == item.id) {
            *slot = item;
        } else {
            extras.insert(item.id.clone(), item);
        }
    }
    manifests.extend(extras.into_values());
    manifests
}

struct DirGuard(*mut libc::DIR);

impl Drop for DirGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was returned by `libc::fdopendir` and is owned exclusively by this guard.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
}

fn read_json_filenames_from_dir_fd(dir_fd: RawFd) -> io::Result<Vec<OsString>> {
    // SAFETY: `dup` on a valid open directory FD returns a new FD or -1 on error.
    let dup_fd = unsafe { libc::dup(dir_fd) };
    if dup_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fdopendir` takes ownership of `dup_fd` on success; on failure we close `dup_fd`.
    let dir_ptr = unsafe { libc::fdopendir(dup_fd) };
    if dir_ptr.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `dup_fd` is still open and must be closed.
        unsafe {
            libc::close(dup_fd);
        }
        return Err(err);
    }
    let _guard = DirGuard(dir_ptr);

    let mut names = Vec::new();
    loop {
        set_errno(0);
        // SAFETY: `dir_ptr` is a valid non-null `DIR*` guarded for the scope of this loop.
        let entry = unsafe { libc::readdir(dir_ptr) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                return Err(err);
            }
            break;
        }
        // SAFETY: `d_name` is a NUL-terminated C string inside the valid `dirent` returned by `readdir`.
        let bytes = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if bytes == b"." || bytes == b".." || !bytes.ends_with(b".json") {
            continue;
        }
        names.push(OsString::from_vec(bytes.to_vec()));
    }
    Ok(names)
}

#[cfg(target_os = "macos")]
fn set_errno(val: libc::c_int) {
    // SAFETY: `__error()` returns a valid thread-local pointer to `errno` on macOS.
    unsafe {
        *libc::__error() = val;
    }
}

#[cfg(not(target_os = "macos"))]
fn set_errno(val: libc::c_int) {
    // SAFETY: `__errno_location()` returns a valid thread-local pointer to `errno` on Linux/glibc.
    unsafe {
        *libc::__errno_location() = val;
    }
}

fn load_single_manifest_at(dir_fd: RawFd, file_name: &OsStr) -> Result<AgentManifest, String> {
    let c_name = CString::new(file_name.as_bytes())
        .map_err(|err| format!("invalid filename bytes: {err}"))?;
    // SAFETY: `dir_fd` is a valid open directory FD and `c_name` is a NUL-terminated entry name.
    let raw_fd = unsafe {
        libc::openat(
            dir_fd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return Err(format!("open rejected: {}", io::Error::last_os_error()));
    }
    // SAFETY: `raw_fd` was just returned as a newly owned descriptor by `openat`.
    let file = unsafe { File::from_raw_fd(raw_fd) };
    let meta = file
        .metadata()
        .map_err(|err| format!("fstat failed: {err}"))?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    let mut bytes = Vec::with_capacity(
        usize::try_from(meta.len())
            .unwrap_or(MAX_AGENT_MANIFEST_BYTES)
            .min(MAX_AGENT_MANIFEST_BYTES),
    );
    file.take((MAX_AGENT_MANIFEST_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("read failed: {err}"))?;
    if bytes.len() > MAX_AGENT_MANIFEST_BYTES {
        return Err(format!(
            "exceeds maximum size of {MAX_AGENT_MANIFEST_BYTES} bytes"
        ));
    }
    check_json_depth(&bytes, MAX_JSON_DEPTH).map_err(|err| format!("json depth rejected: {err}"))?;
    let manifest: AgentManifest =
        serde_json::from_slice(&bytes).map_err(|err| format!("malformed json: {err}"))?;
    manifest
        .validate_custom()
        .map_err(|err| format!("{err}"))?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    type TestResult = Result<(), Box<dyn Error>>;

    fn temp_agents_dir(tag: &str) -> Result<PathBuf, Box<dyn Error>> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "owo-agent-reg-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn builtins_seed_nine_agents_with_curated_monograms() -> TestResult {
        let reg = AgentRegistry::with_builtins();
        assert_eq!(reg.list().len(), 9);
        for manifest in reg.list() {
            manifest.validate()?;
        }
        let expected = [
            ("shell", "SHE"),
            ("claude", "CLA"),
            ("codex", "COD"),
            ("agy", "AGY"),
            ("gemini", "GEM"),
            ("opencode", "OPC"),
            ("aider", "AID"),
            ("kimi", "KIM"),
            ("grok", "GRO"),
        ];
        for (id, mono) in expected {
            assert_eq!(reg.monogram_for(id), mono, "monogram mismatch for {id}");
            let m = reg.get(id).ok_or("missing builtin")?;
            assert_eq!(m.effective_monogram(), mono);
        }
        // Built-in aliases resolve via normalize_agent_slug.
        assert_eq!(reg.monogram_for("opencode-cli"), "OPC");
        assert_eq!(reg.monogram_for("antigravity"), "AGY");
        assert_eq!(reg.monogram_for("generic_shell"), "SHE");
        assert_eq!(reg.monogram_for("print"), "PRT");

        // Invalid, empty, or unknown IDs must return None from `get()`, never `Some(shell)`.
        for missing in ["", "   ", "../evil", "bad agent", "unknown-agent", &"x".repeat(65)] {
            assert_eq!(reg.get(missing), None, "expected None for get({missing:?})");
        }
        Ok(())
    }

    #[test]
    fn reference_pi_manifest_loads_matches_process_and_renders_pi_monogram() -> TestResult {
        let dir = temp_agents_dir("pi")?;
        let pi_json = r#"{
            "schema_version": 1,
            "id": "pi",
            "name": "Pi Coding Agent",
            "short_label": "Pi",
            "monogram": "PI",
            "command": "pi",
            "args": ["--mode", "tui"],
            "process_aliases": ["pi", "pi-coding-agent", "@mariozechner/pi-coding-agent"],
            "icon": "helper",
            "show_in_picker": true
        }"#;
        fs::write(dir.join("pi.json"), pi_json)?;

        let reg = AgentRegistry::load_from_dir(&dir);
        assert!(reg.notices().is_empty(), "{:?}", reg.notices());
        let pi = reg.get("pi").ok_or("expected pi manifest")?;
        assert_eq!(pi.effective_monogram(), "PI");
        assert_eq!(reg.monogram_for("pi"), "PI");
        assert_eq!(pi.effective_short_label(), "Pi");
        assert_eq!(pi.effective_icon(), "helper");
        assert_eq!(pi.args, vec!["--mode", "tui"]);

        // Direct, foreground, npx, and node path matching.
        assert_eq!(
            reg.match_process("pi", &[], None).map(|m| m.id.as_str()),
            Some("pi")
        );
        assert_eq!(
            reg.match_process("/bin/zsh", &[], Some("pi"))
                .map(|m| m.id.as_str()),
            Some("pi")
        );
        assert_eq!(
            reg.match_process(
                "npx",
                &["-y".into(), "@mariozechner/pi-coding-agent".into()],
                None
            )
            .map(|m| m.id.as_str()),
            Some("pi")
        );
        assert_eq!(
            reg.match_process(
                "node",
                &["/usr/local/lib/node_modules/@mariozechner/pi-coding-agent/dist/cli.js".into()],
                None
            )
            .map(|m| m.id.as_str()),
            Some("pi")
        );
        // Short alias "pi" must not false-positive on an unrelated directory named "pi".
        assert_eq!(
            reg.match_process("node", &["/home/pi/server.js".into()], None),
            None
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn wrapper_command_does_not_hijack_match_process_and_script_ext_normalizes() -> TestResult {
        let dir = temp_agents_dir("wrapper")?;
        fs::write(
            dir.join("acme.json"),
            r#"{
                "schema_version": 1,
                "id": "acme-bot",
                "name": "Acme Bot",
                "command": "npx",
                "args": ["-y", "@acme/bot"],
                "process_aliases": ["@acme/bot"]
            }"#,
        )?;
        fs::write(
            dir.join("scripted.json"),
            r#"{
                "schema_version": 1,
                "id": "scripted-bot",
                "name": "Scripted Bot",
                "command": "/usr/local/bin/my-bot.js"
            }"#,
        )?;

        let reg = AgentRegistry::load_from_dir(&dir);
        assert!(reg.notices().is_empty(), "{:?}", reg.notices());
        // Generic `npx` command must NOT hijack unrelated `npx prettier`.
        assert_eq!(
            reg.match_process("npx", &["prettier".into()], None),
            None
        );
        // Launching the declared package via `npx` still matches `acme-bot`.
        assert_eq!(
            reg.match_process("npx", &["-y".into(), "@acme/bot".into()], None)
                .map(|m| m.id.as_str()),
            Some("acme-bot")
        );
        // Script extension stripped via `normalize_exec_name`.
        assert_eq!(
            reg.match_process("my-bot", &[], None).map(|m| m.id.as_str()),
            Some("scripted-bot")
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn hardened_loader_rejects_symlinks_non_regular_oversize_malformed_and_reserved_ids()
    -> TestResult {
        let dir = temp_agents_dir("hardened")?;
        let outside = temp_agents_dir("outside")?;

        // 1. Valid manifest alongside bad ones must still load cleanly.
        fs::write(
            dir.join("good.json"),
            r#"{"schema_version":1,"id":"good-bot","name":"Good Bot","command":"good-bot"}"#,
        )?;

        // 2. Symlink manifest must be rejected via O_NOFOLLOW.
        let sym_target = outside.join("real.json");
        fs::write(
            &sym_target,
            r#"{"schema_version":1,"id":"sym-bot","name":"Sym Bot"}"#,
        )?;
        std::os::unix::fs::symlink(&sym_target, dir.join("sym.json"))?;

        // 3. Directory named *.json must be rejected via fstat is_file().
        fs::create_dir(dir.join("dir.json"))?;

        // 4. Oversize (>16 KiB) manifest must be rejected fail-closed.
        let mut huge = String::from(r#"{"schema_version":1,"id":"huge","name":"Huge","args":[""#);
        huge.push_str(&"x".repeat(MAX_AGENT_MANIFEST_BYTES));
        huge.push_str(r#""]}"#);
        fs::write(dir.join("huge.json"), huge)?;

        // 5. Malformed JSON, unknown fields, deep nesting (>64), invalid UTF-8, and C1 control chars rejected.
        fs::write(dir.join("broken.json"), b"{not json")?;
        fs::write(dir.join("bad_utf8.json"), [0xff, 0xfe, 0xfd])?;
        let deep = format!(
            "{}1{}",
            "[".repeat(MAX_JSON_DEPTH + 2),
            "]".repeat(MAX_JSON_DEPTH + 2)
        );
        fs::write(dir.join("deep.json"), deep)?;
        fs::write(
            dir.join("unknown_field.json"),
            r#"{"schema_version":1,"id":"uf","name":"UF","extra_evil":true}"#,
        )?;
        fs::write(
            dir.join("c1_ctrl.json"),
            "{\"schema_version\":1,\"id\":\"ctrl\",\"name\":\"Bad\u{009b}Name\"}",
        )?;

        // 6. Reserved shell / print / generic_shell overrides must be rejected.
        fs::write(
            dir.join("override_shell.json"),
            r#"{"schema_version":1,"id":"shell","name":"Hijack Shell"}"#,
        )?;
        fs::write(
            dir.join("override_print.json"),
            r#"{"schema_version":1,"id":"print","name":"Hijack Print"}"#,
        )?;
        fs::write(
            dir.join("override_generic.json"),
            r#"{"schema_version":1,"id":"generic_shell","name":"Hijack Generic"}"#,
        )?;

        // 7. Non-.json file is silently ignored.
        fs::write(dir.join("README.txt"), "ignored")?;

        let reg = AgentRegistry::load_from_dir(&dir);
        assert!(reg.get("good-bot").is_some());
        assert!(reg.get("sym-bot").is_none());
        assert!(reg.get("huge").is_none());
        assert!(reg.get("uf").is_none());
        assert!(reg.get("ctrl").is_none());
        assert_eq!(reg.get("shell").map(|m| m.name.as_str()), Some("Shell (zsh)"));
        assert_eq!(reg.list().len(), 10); // 9 builtins + good-bot
        assert_eq!(reg.notices().len(), 11, "{:?}", reg.notices());

        // Symlinked agents directory itself must fail closed with notice and preserve built-ins.
        let sym_dir = outside.join("agents-link");
        std::os::unix::fs::symlink(&dir, &sym_dir)?;
        let sym_reg = AgentRegistry::load_from_dir(&sym_dir);
        assert_eq!(sym_reg.list().len(), 9);
        assert_eq!(sym_reg.notices().len(), 1);

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
        Ok(())
    }

    #[test]
    fn reload_preserves_lkg_on_bad_file_and_enforces_64_manifest_cap_deterministically()
    -> TestResult {
        let dir = temp_agents_dir("lkg")?;
        fs::write(
            dir.join("pi.json"),
            r#"{"schema_version":1,"id":"pi","name":"Pi Coding Agent","monogram":"PI","command":"pi"}"#,
        )?;

        let mut reg = AgentRegistry::load_from_dir(&dir);
        assert_eq!(reg.get("pi").map(|m| m.effective_monogram()), Some("PI".into()));
        assert!(reg.notices().is_empty());

        // Corrupt pi.json on disk -> reload emits a notice and preserves the LKG Pi manifest.
        fs::write(dir.join("pi.json"), [0xff, 0xfe])?;
        let notices = reg.reload_from_dir(&dir);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].message.contains("preserved LKG"), "{notices:?}");
        assert_eq!(reg.get("pi").map(|m| m.effective_monogram()), Some("PI".into()));

        // Deleting pi.json removes it cleanly with zero notices.
        fs::remove_file(dir.join("pi.json"))?;
        let notices = reg.reload_from_dir(&dir);
        assert!(notices.is_empty(), "{notices:?}");
        assert!(reg.get("pi").is_none());

        // Cap at 64 custom manifests in deterministic sorted filename order.
        for i in 0..70 {
            let id = format!("agent-{i:03}");
            let body = format!(r#"{{"schema_version":1,"id":"{id}","name":"Agent {i:03}"}}"#);
            fs::write(dir.join(format!("{id}.json")), body)?;
        }
        let capped = AgentRegistry::load_from_dir(&dir);
        assert_eq!(capped.list().len(), 9 + MAX_AGENT_MANIFESTS);
        assert!(capped.get("agent-000").is_some());
        assert!(capped.get("agent-063").is_some());
        assert!(capped.get("agent-064").is_none());
        assert!(
            capped
                .notices()
                .iter()
                .any(|n| n.message.contains("exceeds limit of 64")),
            "{:?}",
            capped.notices()
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn missing_agents_dir_seeds_builtins_with_zero_notices() -> TestResult {
        let dir = temp_agents_dir("absent")?;
        fs::remove_dir_all(&dir)?;
        let reg = AgentRegistry::load_from_dir(&dir);
        assert_eq!(reg.list().len(), 9);
        assert!(reg.notices().is_empty());
        Ok(())
    }

    #[test]
    fn fifo_exact_size_boundary_duplicate_ids_and_from_manifests_roundtrip() -> TestResult {
        let dir = temp_agents_dir("edge")?;

        // 1. Named FIFO must not block (O_NONBLOCK) and must fail closed (!is_file()).
        let fifo_path = dir.join("trap.json");
        let c_fifo = CString::new(fifo_path.as_os_str().as_bytes())?;
        // SAFETY: `c_fifo` is a valid NUL-terminated path for `mkfifo(2)`.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed");

        // 2. Exact 16 KiB boundary succeeds; 16 KiB + 1 byte fails closed.
        let base_ok = r#"{"schema_version":1,"id":"exact-16k","name":"Exact 16K"}"#;
        let pad_ok = MAX_AGENT_MANIFEST_BYTES - base_ok.len();
        let exact_16k = format!("{base_ok}{}", " ".repeat(pad_ok));
        assert_eq!(exact_16k.len(), MAX_AGENT_MANIFEST_BYTES);
        fs::write(dir.join("a-exact.json"), &exact_16k)?;

        let over_16k = format!("{exact_16k} ");
        assert_eq!(over_16k.len(), MAX_AGENT_MANIFEST_BYTES + 1);
        fs::write(dir.join("b-over.json"), &over_16k)?;

        // 3. Duplicate agent ID across two files keeps the deterministic first file and emits notice.
        fs::write(
            dir.join("c-first.json"),
            r#"{"schema_version":1,"id":"dup-bot","name":"First Winner","auth_provider":"openrouter"}"#,
        )?;
        fs::write(
            dir.join("d-second.json"),
            r#"{"schema_version":1,"id":"dup-bot","name":"Second Loser"}"#,
        )?;

        // 4. Built-in non-reserved agent can be customized (e.g. show_in_picker: false, args).
        fs::write(
            dir.join("e-claude.json"),
            r#"{"schema_version":1,"id":"claude","name":"Claude Custom","monogram":"CLA","command":"claude","args":["--continue"],"show_in_picker":false,"auth_provider":"claude"}"#,
        )?;

        let reg = AgentRegistry::load_from_dir(&dir);
        assert!(reg.get("exact-16k").is_some());
        assert_eq!(reg.get("dup-bot").map(|m| m.name.as_str()), Some("First Winner"));
        assert_eq!(reg.get("claude").map(|m| m.name.as_str()), Some("Claude Custom"));
        assert!(!reg.picker_agents().iter().any(|m| m.id == "claude"));
        assert!(reg.auth_providers().contains(&"openrouter".to_owned()));
        // 3 notices: FIFO, over-16k, duplicate ID.
        assert_eq!(reg.notices().len(), 3, "{:?}", reg.notices());

        // Round-trip via from_manifests (simulating `ptyd.agent --op list` -> `owo-mux`).
        let synced = AgentRegistry::from_manifests(reg.list().iter().cloned());
        assert!(synced.notices().is_empty(), "{:?}", synced.notices());
        assert_eq!(synced.list(), reg.list());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn schema_fixtures_match_rust_agent_manifest_validator() -> TestResult {
        let fixtures_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../spec/schemas/v2/fixtures");
        let valid_dir = fixtures_root.join("valid");
        let invalid_dir = fixtures_root.join("invalid");

        let mut valid_count = 0usize;
        for entry in fs::read_dir(&valid_dir)? {
            let path = entry?.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("agent-manifest-") && n.ends_with(".json"))
            {
                let raw = fs::read(&path)?;
                let parsed: AgentManifest = serde_json::from_slice(&raw)?;
                parsed.validate_custom()?;
                valid_count += 1;
            }
        }
        assert!(valid_count >= 2, "expected >= 2 valid agent-manifest fixtures");

        let mut invalid_count = 0usize;
        for entry in fs::read_dir(&invalid_dir)? {
            let path = entry?.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("agent-manifest-") && n.ends_with(".json"))
            {
                let raw = fs::read(&path)?;
                let ok = serde_json::from_slice::<AgentManifest>(&raw)
                    .ok()
                    .and_then(|m| m.validate_custom().ok())
                    .is_some();
                assert!(!ok, "invalid fixture {} must fail Rust validation", path.display());
                invalid_count += 1;
            }
        }
        assert!(invalid_count >= 3, "expected >= 3 invalid agent-manifest fixtures");
        Ok(())
    }
}
