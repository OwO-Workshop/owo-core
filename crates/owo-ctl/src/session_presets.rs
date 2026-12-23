//! Named Session Launch Presets for configurable `⌘N` single-tap and `⌘N×2` modal workflows
//! (`OwO-Workshop/owo-core#245`).
//!
//! Pure data model, validation, POSIX shell quoting, and
//! PTY launch argv construction. Zero panics/unwraps (`RULE-025`).

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum number of user-defined custom session presets managed by `ptyd`.
pub const MAX_CUSTOM_SESSION_PRESETS: usize = 32;
/// Maximum number of sequential setup commands permitted per preset.
pub const MAX_PRESET_SETUP_COMMANDS: usize = 8;
/// Maximum number of CLI arguments permitted per preset command.
pub const MAX_PRESET_ARGS: usize = 32;
/// Maximum number of decoupled auth providers bound per preset.
pub const MAX_PRESET_AUTH_PROVIDERS: usize = 16;
/// Maximum length of a preset slug ID.
pub const MAX_PRESET_ID_LEN: usize = 64;
/// Maximum length of a preset display name.
pub const MAX_PRESET_NAME_LEN: usize = 80;
/// Maximum length of a single setup command string.
pub const MAX_SETUP_CMD_LEN: usize = 1024;

/// Reserved built-in session/agent IDs (disallowed as custom preset IDs).
pub const BUILTIN_SESSION_PRESETS: [(&str, &str); 9] = [
    ("shell", "Shell (zsh)"),
    ("claude", "Claude Code"),
    ("codex", "Codex CLI"),
    ("agy", "Antigravity"),
    ("gemini", "Gemini CLI"),
    ("opencode", "OpenCode"),
    ("aider", "Aider"),
    ("kimi", "Kimi CLI"),
    ("grok", "Grok CLI"),
];

/// Canonical allowlisted tile icon slugs for [`CustomSessionPreset::icon`].
pub const PRESET_ICON_SLUGS: [&str; 10] = [
    "terminal",
    "helper",
    "buddy",
    "folder",
    "files",
    "ticket",
    "gear",
    "hardware",
    "macros",
    "plug",
];

/// Workspace directory strategy when launching a [`CustomSessionPreset`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionWorkspaceMode {
    /// Launch in the active session's current working directory.
    #[default]
    Current,
    /// Launch in a fixed directory path (supports leading `~` / `~/`).
    FixedPath(String),
    /// Create a fresh unique workspace folder under `parent_dir` with `prefix` and launch inside it.
    NewFolder { parent_dir: String, prefix: String },
}

/// User-defined named session launch preset shared by the PTY owner and clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomSessionPreset {
    /// Stable lowercase slug identifier (e.g. `"agy-matt-pocock"`).
    pub id: String,
    /// Human-readable display name (e.g. `"Agy + Matt Pocock Skills"`).
    pub name: String,
    /// Open lowercase agent slug (`1..=64` ASCII `[a-z0-9][a-z0-9_-]*`, e.g. `"shell"`, `"agy"`, `"pi"`).
    #[serde(default = "default_agent_kind")]
    pub agent_kind: String,
    /// Optional allowlisted tile icon slug (`PRESET_ICON_SLUGS`; `None` renders `"terminal"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Working directory resolution strategy.
    #[serde(default)]
    pub workspace_mode: SessionWorkspaceMode,
    /// Optional sequential setup commands executed in the target directory before `exec <command>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub setup_commands: Vec<String>,
    /// Primary program/command to launch (e.g. `"agy"`, `"zsh"`, `"claude"`).
    pub command: String,
    /// Arguments passed to `command` (e.g. `["--dangerously-skip-permissions"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Optional decoupled model/cloud auth provider slugs bound on launch (e.g. `["anthropic", "openai"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_providers: Vec<String>,
}

fn default_agent_kind() -> String {
    "shell".to_owned()
}

/// Validation or filesystem error when creating, validating, or launching a session preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPresetError {
    InvalidField(String),
    InvalidCommand(String),
    PathRejected(String),
    IoFailed(String),
}

impl fmt::Display for SessionPresetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidField(msg) => write!(f, "invalid session preset: {msg}"),
            Self::InvalidCommand(msg) => write!(f, "invalid preset command: {msg}"),
            Self::PathRejected(msg) => write!(f, "unsafe preset path: {msg}"),
            Self::IoFailed(msg) => write!(f, "preset workspace io failed: {msg}"),
        }
    }
}

impl Error for SessionPresetError {}

/// Returns `true` if `id` is one of the canonical built-in preset identifiers.
#[must_use]
pub fn is_builtin_preset_id(id: &str) -> bool {
    BUILTIN_SESSION_PRESETS.iter().any(|(slug, _)| *slug == id)
}

/// Validates and normalizes an open `agent_kind` slug:
/// - Accepts `1..=64` ASCII `[a-z0-9][a-z0-9_-]*`.
/// - Normalizes `"generic_shell"` to `"shell"`.
/// - Rejects uppercase, path traversal, whitespace, and control characters.
pub fn validate_agent_kind(raw: &str) -> Result<String, SessionPresetError> {
    let Some((&first, rest)) = raw
        .as_bytes()
        .split_first()
        .filter(|_| raw.len() <= MAX_PRESET_ID_LEN)
    else {
        return Err(SessionPresetError::InvalidField(
            "agent_kind must be 1..=64 characters".into(),
        ));
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(SessionPresetError::InvalidField(format!(
            "invalid agent_kind '{raw}': must start with ASCII [a-z0-9]"
        )));
    }
    if !rest
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err(SessionPresetError::InvalidField(format!(
            "invalid agent_kind '{raw}': must use ASCII [a-z0-9_-]"
        )));
    }
    if raw == "generic_shell" {
        Ok("shell".to_owned())
    } else {
        Ok(raw.to_owned())
    }
}

/// Returns `true` if `agent_kind` is a valid open agent slug (`1..=64` ASCII `[a-z0-9][a-z0-9_-]*`).
#[must_use]
pub fn is_valid_agent_kind(agent_kind: &str) -> bool {
    validate_agent_kind(agent_kind).is_ok()
}

/// Returns `true` if `icon` is an allowlisted session tile icon slug.
#[must_use]
pub fn is_valid_preset_icon(icon: &str) -> bool {
    PRESET_ICON_SLUGS.contains(&icon)
}

/// Returns `true` if `id` is a valid custom preset slug (lowercase ASCII `[a-z0-9_-]`,
/// `1..=MAX_PRESET_ID_LEN`, and not colliding with `"default"` or built-in preset IDs).
#[must_use]
pub fn is_valid_custom_preset_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_PRESET_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        && !is_builtin_preset_id(id)
        && id != "default"
}

/// Returns `true` if `raw` contains disallowed control characters (NUL, CR, LF, or non-tab controls).
#[must_use]
pub fn contains_disallowed_control_chars(raw: &str) -> bool {
    raw.chars()
        .any(|c| c == '\0' || c == '\n' || c == '\r' || (c.is_control() && c != '\t'))
}

/// Validates a folder prefix slug (`NewFolder { prefix, .. }`): non-empty, ASCII safe,
/// no path separators or traversal segments.
pub fn validate_folder_prefix(prefix: &str) -> Result<String, SessionPresetError> {
    let trimmed = prefix.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PRESET_ID_LEN {
        return Err(SessionPresetError::InvalidField(
            "folder prefix must be 1..=64 characters".into(),
        ));
    }
    if trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(SessionPresetError::PathRejected(
            "folder prefix cannot contain '.', '..', '/', '\\', or NUL".into(),
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(SessionPresetError::InvalidField(
            "folder prefix must use ASCII letters, digits, '-' or '_'".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Sanitizes an arbitrary display name into a valid folder prefix slug.
#[must_use]
pub fn sanitize_folder_prefix(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '_' {
            out.push(lower);
            prev_dash = false;
        } else if (lower == '-' || lower.is_whitespace() || lower == '+' || lower == '.')
            && !out.is_empty()
            && !prev_dash
        {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        let clean_fb = fallback.trim();
        if validate_folder_prefix(clean_fb).is_ok() {
            return clean_fb.to_owned();
        }
        return "workspace".to_owned();
    }
    out
}

/// Generates a unique valid custom preset slug ID from a display name.
#[must_use]
pub fn slugify_preset_id(name: &str, existing: &[CustomSessionPreset]) -> String {
    let mut base = sanitize_folder_prefix(name, "preset");
    if is_builtin_preset_id(&base) || base == "default" {
        base = format!("custom-{base}");
    }
    if base.len() > MAX_PRESET_ID_LEN {
        base.truncate(MAX_PRESET_ID_LEN);
        while base.ends_with('-') {
            base.pop();
        }
    }
    if base.is_empty() {
        base = "custom-preset".to_owned();
    }
    if !existing.iter().any(|p| p.id == base) {
        return base;
    }
    for n in 2..=9999 {
        let suffix = format!("-{n}");
        let max_base = MAX_PRESET_ID_LEN.saturating_sub(suffix.len());
        let prefix = if base.len() > max_base {
            &base[..max_base]
        } else {
            &base
        };
        let candidate = format!("{prefix}{suffix}");
        if !existing.iter().any(|p| p.id == candidate) {
            return candidate;
        }
    }
    format!("custom-{}", existing.len().saturating_add(1))
}

impl CustomSessionPreset {
    /// Validates all preset fields without performing I/O or panicking.
    pub fn validate(&self) -> Result<(), SessionPresetError> {
        let id = self.id.trim();
        if id.is_empty() || id.len() > MAX_PRESET_ID_LEN {
            return Err(SessionPresetError::InvalidField(
                "preset id must be 1..=64 characters".into(),
            ));
        }
        if !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        {
            return Err(SessionPresetError::InvalidField(
                "preset id must be lowercase ASCII [a-z0-9_-]".into(),
            ));
        }
        if is_builtin_preset_id(id) || id == "default" {
            return Err(SessionPresetError::InvalidField(format!(
                "preset id '{id}' collides with a built-in preset"
            )));
        }

        let name = self.name.trim();
        if name.is_empty() || name.len() > MAX_PRESET_NAME_LEN {
            return Err(SessionPresetError::InvalidField(
                "preset name must be 1..=80 characters".into(),
            ));
        }
        if contains_disallowed_control_chars(name) {
            return Err(SessionPresetError::InvalidField(
                "preset name cannot contain control characters".into(),
            ));
        }

        if crate::logging::contains_raw_secret(&self.agent_kind) {
            return Err(SessionPresetError::InvalidField(
                "raw credential material is forbidden in agent_kind".into(),
            ));
        }
        let _ = validate_agent_kind(&self.agent_kind)?;

        if let Some(icon) = self.icon.as_deref()
            && !is_valid_preset_icon(icon)
        {
            return Err(SessionPresetError::InvalidField(format!(
                "unsupported preset icon '{icon}'"
            )));
        }

        let cmd = self.command.trim();
        if cmd.is_empty() || cmd.len() > 256 || contains_disallowed_control_chars(cmd) {
            return Err(SessionPresetError::InvalidCommand(
                "command must be 1..=256 characters with no control characters".into(),
            ));
        }

        if self.args.len() > MAX_PRESET_ARGS {
            return Err(SessionPresetError::InvalidCommand(format!(
                "args exceed maximum of {MAX_PRESET_ARGS}"
            )));
        }
        for arg in &self.args {
            if arg.contains('\0') || arg.contains('\n') || arg.contains('\r') {
                return Err(SessionPresetError::InvalidCommand(
                    "command arguments cannot contain NUL or newline characters".into(),
                ));
            }
        }

        if self.auth_providers.len() > MAX_PRESET_AUTH_PROVIDERS {
            return Err(SessionPresetError::InvalidField(format!(
                "auth_providers exceed maximum of {MAX_PRESET_AUTH_PROVIDERS}"
            )));
        }
        let mut seen_providers = HashSet::with_capacity(self.auth_providers.len());
        for provider in &self.auth_providers {
            if crate::logging::contains_raw_secret(provider) {
                return Err(SessionPresetError::InvalidField(
                    "raw credential material is forbidden in auth_providers".into(),
                ));
            }
            let normalized = validate_agent_kind(provider).map_err(|_| {
                SessionPresetError::InvalidField(
                    "invalid auth_provider slug (expected lowercase ASCII [a-z0-9][a-z0-9_-]*)"
                        .into(),
                )
            })?;
            if normalized == "shell" {
                return Err(SessionPresetError::InvalidField(
                    "invalid auth_provider slug 'shell'".into(),
                ));
            }
            if !seen_providers.insert(normalized.clone()) {
                return Err(SessionPresetError::InvalidField(format!(
                    "duplicate auth_provider '{normalized}'"
                )));
            }
        }

        if self.setup_commands.len() > MAX_PRESET_SETUP_COMMANDS {
            return Err(SessionPresetError::InvalidField(format!(
                "setup_commands exceed maximum of {MAX_PRESET_SETUP_COMMANDS}"
            )));
        }
        for step in &self.setup_commands {
            let trimmed = step.trim();
            if trimmed.is_empty() || trimmed.len() > MAX_SETUP_CMD_LEN {
                return Err(SessionPresetError::InvalidField(format!(
                    "each setup command must be 1..={MAX_SETUP_CMD_LEN} characters"
                )));
            }
            if step.contains('\0') || step.contains('\n') || step.contains('\r') {
                return Err(SessionPresetError::InvalidField(
                    "setup commands cannot contain NUL or newline characters".into(),
                ));
            }
        }

        match &self.workspace_mode {
            SessionWorkspaceMode::Current => {}
            SessionWorkspaceMode::FixedPath(path) => {
                let p = path.trim();
                if p.is_empty() || contains_disallowed_control_chars(p) {
                    return Err(SessionPresetError::PathRejected(
                        "fixed_path must be non-empty without control characters".into(),
                    ));
                }
            }
            SessionWorkspaceMode::NewFolder { parent_dir, prefix } => {
                let parent = parent_dir.trim();
                if parent.is_empty() || contains_disallowed_control_chars(parent) {
                    return Err(SessionPresetError::PathRejected(
                        "new_folder parent_dir must be non-empty without control characters".into(),
                    ));
                }
                let _ = validate_folder_prefix(prefix)?;
            }
        }

        Ok(())
    }

    /// Returns the effective tile icon slug (`"terminal"` when unset).
    #[must_use]
    pub fn effective_icon(&self) -> &str {
        self.icon.as_deref().unwrap_or("terminal")
    }

    /// Returns a compact human subtitle for cards/lists (e.g. `"agy · new folder · +1 setup"`).
    #[must_use]
    pub fn summary_subtitle(&self) -> String {
        let ws = match &self.workspace_mode {
            SessionWorkspaceMode::Current => "cwd",
            SessionWorkspaceMode::FixedPath(_) => "path",
            SessionWorkspaceMode::NewFolder { .. } => "new folder",
        };
        if self.setup_commands.is_empty() {
            format!("{} · {ws}", self.agent_kind)
        } else {
            format!(
                "{} · {ws} · +{} setup",
                self.agent_kind,
                self.setup_commands.len()
            )
        }
    }
}

/// Validates a full preset list (bounded length, valid items, unique IDs).
pub fn validate_preset_list(presets: &[CustomSessionPreset]) -> Result<(), SessionPresetError> {
    if presets.len() > MAX_CUSTOM_SESSION_PRESETS {
        return Err(SessionPresetError::InvalidField(format!(
            "cannot store more than {MAX_CUSTOM_SESSION_PRESETS} custom presets"
        )));
    }
    let mut seen = HashSet::with_capacity(presets.len());
    for preset in presets {
        preset.validate()?;
        if !seen.insert(preset.id.as_str()) {
            return Err(SessionPresetError::InvalidField(format!(
                "duplicate preset id '{}'",
                preset.id
            )));
        }
    }
    Ok(())
}

/// Leniently parses a JSON value from `owod` `"mux.session_presets"`, keeping valid deduplicated
/// presets up to [`MAX_CUSTOM_SESSION_PRESETS`].
#[must_use]
pub fn parse_presets_json(val: &Value) -> Vec<CustomSessionPreset> {
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in arr {
        if out.len() >= MAX_CUSTOM_SESSION_PRESETS {
            break;
        }
        if let Ok(mut preset) = serde_json::from_value::<CustomSessionPreset>(item.clone())
            && let Ok(normalized_agent) = validate_agent_kind(&preset.agent_kind)
            && preset.validate().is_ok()
            && seen.insert(preset.id.clone())
        {
            preset.agent_kind = normalized_agent;
            out.push(preset);
        }
    }
    out
}

/// Splits a simple command line (e.g. `agy --dangerously-skip-permissions --model "pro"`) into
/// `(command, args)` without invoking a shell.
pub fn split_command_args(raw: &str) -> Result<(String, Vec<String>), SessionPresetError> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut token_started = false;

    for ch in raw.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            token_started = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => escape = true,
                _ => cur.push(ch),
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                token_started = true;
            }
            '"' => {
                in_double = true;
                token_started = true;
            }
            '\\' => {
                escape = true;
                token_started = true;
            }
            c if c.is_whitespace() => {
                if token_started {
                    tokens.push(std::mem::take(&mut cur));
                    token_started = false;
                }
            }
            c => {
                cur.push(c);
                token_started = true;
            }
        }
    }
    if in_single || in_double || escape {
        return Err(SessionPresetError::InvalidCommand(
            "unterminated quote or escape in command line".into(),
        ));
    }
    if token_started {
        tokens.push(cur);
    }
    let mut iter = tokens.into_iter();
    let Some(cmd) = iter.next().filter(|s| !s.is_empty()) else {
        return Err(SessionPresetError::InvalidCommand(
            "command line cannot be empty".into(),
        ));
    };
    Ok((cmd, iter.collect()))
}

/// Wraps an argument in POSIX single quotes (`'...'`), escaping embedded single quotes as `'\''`.
///
/// Guarantees zero variable expansion, command substitution, globbing, or word splitting in `sh`/`zsh`.
#[must_use]
pub fn shell_single_quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Builds `(program, args)` for `ptyd.session_create`.
///
/// - When `setup_commands` is empty, returns `(command, args)` directly without a shell wrapper.
/// - When `setup_commands` is non-empty, returns `("/bin/zsh", ["-ilc", "<setup1> && <setup2> && exec '<cmd>' '<arg1>' ..."])`
///   with fail-fast `&&` chaining and `command`/args POSIX single-quote escaped to prevent shell injection.
#[must_use]
pub fn build_launch_program_and_args(
    command: &str,
    args: &[String],
    setup_commands: &[String],
) -> (String, Vec<String>) {
    let clean_setup: Vec<&str> = setup_commands
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if clean_setup.is_empty() {
        return (command.trim().to_owned(), args.to_vec());
    }
    let mut exec_parts = Vec::with_capacity(1 + args.len());
    exec_parts.push(shell_single_quote(command.trim()));
    for arg in args {
        exec_parts.push(shell_single_quote(arg));
    }
    let script = format!("{} && exec {}", clean_setup.join(" && "), exec_parts.join(" "));
    ("/bin/zsh".to_owned(), vec!["-ilc".to_owned(), script])
}

/// Safely expands leading `~` or `~/` using `home_dir`. Rejects `~otheruser` and NUL bytes.
pub fn expand_tilde_path(raw: &str, home_dir: Option<&Path>) -> Result<PathBuf, SessionPresetError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || contains_disallowed_control_chars(trimmed) {
        return Err(SessionPresetError::PathRejected(
            "path must be non-empty without control characters".into(),
        ));
    }
    if trimmed == "~" {
        return home_dir
            .map(Path::to_path_buf)
            .ok_or_else(|| SessionPresetError::PathRejected("home directory unavailable".into()));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = home_dir
            .ok_or_else(|| SessionPresetError::PathRejected("home directory unavailable".into()))?;
        return Ok(home.join(rest));
    }
    if trimmed.starts_with('~') {
        return Err(SessionPresetError::PathRejected(
            "only '~' or '~/...' tilde expansion is supported".into(),
        ));
    }
    Ok(PathBuf::from(trimmed))
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn Error>>;

    fn sample_agy_preset() -> CustomSessionPreset {
        CustomSessionPreset {
            id: "agy-matt-pocock".into(),
            name: "Agy + Matt Pocock Skills".into(),
            agent_kind: "agy".into(),
            icon: Some("helper".into()),
            workspace_mode: SessionWorkspaceMode::NewFolder {
                parent_dir: "~/Documents/workspace".into(),
                prefix: "agy-ws".into(),
            },
            setup_commands: vec![
                "mkdir -p .skills".into(),
                "ln -sfn ~/.owo/skills/matt-pocock .skills/matt-pocock".into(),
            ],
            command: "agy".into(),
            args: vec!["--dangerously-skip-permissions".into()],
            auth_providers: Vec::new(),
        }
    }

    #[test]
    fn preset_validation_and_json_roundtrip() -> TestResult {
        let preset = sample_agy_preset();
        preset.validate()?;
        validate_preset_list(std::slice::from_ref(&preset))?;
        assert_eq!(preset.effective_icon(), "helper");

        let raw = serde_json::to_value(vec![preset.clone()])?;
        assert_eq!(raw[0]["icon"], "helper");
        let parsed = parse_presets_json(&raw);
        assert_eq!(parsed, vec![preset]);

        // Legacy preset JSON without `icon` deserializes cleanly with `None` -> `"terminal"`.
        let legacy = serde_json::json!([{
            "id": "legacy-shell",
            "name": "Legacy Shell",
            "command": "zsh"
        }]);
        let legacy_parsed = parse_presets_json(&legacy);
        assert_eq!(legacy_parsed.len(), 1);
        assert_eq!(legacy_parsed[0].icon, None);
        assert_eq!(legacy_parsed[0].effective_icon(), "terminal");
        assert!(serde_json::to_value(&legacy_parsed[0])?.get("icon").is_none());
        Ok(())
    }

    #[test]
    fn preset_validation_rejects_invalid_fields() {
        let mut empty_id = sample_agy_preset();
        empty_id.id = String::new();
        assert!(empty_id.validate().is_err());

        let mut reserved_id = sample_agy_preset();
        reserved_id.id = "agy".into();
        assert!(reserved_id.validate().is_err());

        for valid_agent in ["shell", "pi", "custom-agent_2", "generic_shell"] {
            let mut ok_agent = sample_agy_preset();
            ok_agent.agent_kind = valid_agent.into();
            assert!(
                ok_agent.validate().is_ok(),
                "expected open slug '{valid_agent}' accepted"
            );
        }

        for bad_agent_slug in [
            "",
            "Pi",
            "UPPER",
            "-leading-dash",
            "_leading_under",
            "../evil",
            "a/b",
            "bad agent",
            " pi",
            "pi ",
            "pi\n",
            "pi\0",
            "pi\t",
            &"a".repeat(MAX_PRESET_ID_LEN + 1),
        ] {
            let mut bad_agent = sample_agy_preset();
            bad_agent.agent_kind = bad_agent_slug.into();
            assert!(
                bad_agent.validate().is_err(),
                "expected invalid slug '{bad_agent_slug:?}' rejected"
            );
        }

        for bad_icon in ["", " ", "unknown", "../evil", "TERMINAL"] {
            let mut invalid_icon = sample_agy_preset();
            invalid_icon.icon = Some(bad_icon.into());
            assert!(invalid_icon.validate().is_err(), "expected '{bad_icon}' rejected");
        }

        let mut too_many_setup = sample_agy_preset();
        too_many_setup.setup_commands = (0..9).map(|i| format!("echo {i}")).collect();
        assert!(too_many_setup.validate().is_err());

        let mut traversal_prefix = sample_agy_preset();
        traversal_prefix.workspace_mode = SessionWorkspaceMode::NewFolder {
            parent_dir: "~/Documents/workspace".into(),
            prefix: "../escape".into(),
        };
        assert!(traversal_prefix.validate().is_err());

        let mut nul_arg = sample_agy_preset();
        nul_arg.args = vec!["bad\0arg".into()];
        assert!(nul_arg.validate().is_err());

        let dup = sample_agy_preset();
        assert!(validate_preset_list(&[dup.clone(), dup]).is_err());

        let mut valid_providers = sample_agy_preset();
        valid_providers.auth_providers = vec!["anthropic".into(), "openai".into(), "bedrock".into()];
        assert!(valid_providers.validate().is_ok());

        let mut dup_providers = sample_agy_preset();
        dup_providers.auth_providers = vec!["anthropic".into(), "anthropic".into()];
        assert!(dup_providers.validate().is_err());

        let mut bad_provider = sample_agy_preset();
        bad_provider.auth_providers = vec!["-anthropic".into()];
        assert!(bad_provider.validate().is_err());

        let mut shell_provider = sample_agy_preset();
        shell_provider.auth_providers = vec!["shell".into()];
        assert!(shell_provider.validate().is_err());

        let mut too_many_providers = sample_agy_preset();
        too_many_providers.auth_providers = (0..=MAX_PRESET_AUTH_PROVIDERS)
            .map(|i| format!("p{i}"))
            .collect();
        assert!(too_many_providers.validate().is_err());

        // Lowercase and mixed-case synthetic credentials in auth_providers must fail closed
        // and NEVER be echoed in the error message.
        let lower_cred = format!(
            "{}03-abcdef0123456789",
            ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat()
        );
        let mixed_cred = format!(
            "{}03-Work0123456789ab",
            ["s", "k", "-", "a", "n", "t", "-", "a", "p", "i"].concat()
        );
        for candidate in [&lower_cred, &mixed_cred] {
            let mut raw_cred_preset = sample_agy_preset();
            raw_cred_preset.auth_providers = vec![candidate.clone()];
            let err_msg = match raw_cred_preset.validate() {
                Ok(()) => String::new(),
                Err(err) => err.to_string(),
            };
            assert!(
                !err_msg.is_empty() && !err_msg.contains(candidate.as_str()),
                "raw credential in auth_providers must be rejected without echoing"
            );
        }
    }

    #[test]
    fn shell_single_quote_and_launch_argv_prevent_injection() {
        assert_eq!(shell_single_quote("agy"), "'agy'");
        assert_eq!(
            shell_single_quote("foo'bar $(rm -rf /) `id`"),
            "'foo'\\''bar $(rm -rf /) `id`'"
        );

        // Without setup_commands: direct program/args without shell wrapper.
        let (prog, args) = build_launch_program_and_args(
            "agy",
            &["--dangerously-skip-permissions".into()],
            &[],
        );
        assert_eq!(prog, "agy");
        assert_eq!(args, vec!["--dangerously-skip-permissions"]);

        // With setup_commands: /bin/zsh -ilc '<setup1> && <setup2> && exec <quoted cmd> <quoted args>'.
        let (prog2, args2) = build_launch_program_and_args(
            "agy",
            &[
                "--dangerously-skip-permissions".into(),
                "--prompt".into(),
                "$(touch /tmp/pwn); 'hi'".into(),
            ],
            &["mkdir -p .skills".into(), "echo ready".into()],
        );
        assert_eq!(prog2, "/bin/zsh");
        assert_eq!(args2.len(), 2);
        assert_eq!(args2[0], "-ilc");
        assert_eq!(
            args2[1],
            "mkdir -p .skills && echo ready && exec 'agy' '--dangerously-skip-permissions' '--prompt' '$(touch /tmp/pwn); '\\''hi'\\'''"
        );
    }

    #[test]
    fn validate_agent_kind_opens_slugs_and_normalizes_generic_shell() -> TestResult {
        assert_eq!(validate_agent_kind("pi")?, "pi");
        assert_eq!(validate_agent_kind("my-agent_01")?, "my-agent_01");
        assert_eq!(validate_agent_kind("0agent")?, "0agent");
        assert_eq!(validate_agent_kind("generic_shell")?, "shell");
        let max_len_slug = "a".repeat(MAX_PRESET_ID_LEN);
        assert_eq!(validate_agent_kind(&max_len_slug)?, max_len_slug);
        assert!(is_valid_agent_kind("pi"));
        assert!(is_valid_agent_kind("generic_shell"));

        for invalid in [
            "",
            "Pi",
            "CLAUDE",
            "-pi",
            "_pi",
            ".pi",
            "../pi",
            "foo/bar",
            "foo\\bar",
            "pi agent",
            " pi",
            "pi ",
            "pi\r",
            "pi\n",
            "pi\0",
            "pï",
            &"a".repeat(MAX_PRESET_ID_LEN + 1),
        ] {
            assert!(
                validate_agent_kind(invalid).is_err(),
                "expected '{invalid:?}' rejected"
            );
            assert!(!is_valid_agent_kind(invalid));
        }
        Ok(())
    }

    #[test]
    fn split_command_args_parses_quotes_and_rejects_unterminated() -> TestResult {
        let (cmd, args) = split_command_args("agy --dangerously-skip-permissions --tag \"hello world\" 'a b'")?;
        assert_eq!(cmd, "agy");
        assert_eq!(
            args,
            vec!["--dangerously-skip-permissions", "--tag", "hello world", "a b"]
        );
        assert!(split_command_args("   ").is_err());
        assert!(split_command_args("agy 'unterminated").is_err());
        Ok(())
    }

    #[test]
    fn expand_tilde_path_handles_home_and_rejects_other_users() -> TestResult {
        let home = PathBuf::from("/tmp/owo-test-home");
        assert_eq!(expand_tilde_path("~", Some(&home))?, home);
        assert_eq!(
            expand_tilde_path("~/Documents/workspace", Some(&home))?,
            home.join("Documents/workspace")
        );
        assert_eq!(
            expand_tilde_path("/tmp/abs-dir", Some(&home))?,
            PathBuf::from("/tmp/abs-dir")
        );
        assert!(expand_tilde_path("~other/dir", Some(&home)).is_err());
        assert!(expand_tilde_path("", Some(&home)).is_err());
        Ok(())
    }

    #[test]
    fn slugify_preset_id_avoids_builtins_and_duplicates() {
        let existing = vec![sample_agy_preset()];
        assert_eq!(slugify_preset_id("agy", &existing), "custom-agy");
        assert_eq!(
            slugify_preset_id("Agy + Matt Pocock", &existing),
            "agy-matt-pocock-2"
        );
    }
}
