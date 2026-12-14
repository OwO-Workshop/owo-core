//! Named Session Launch Presets for configurable `⌘N` single-tap and `⌘N×2` modal workflows
//! (`OwO-Workshop/owo-core#245`).
//!
//! Pure data model, validation, POSIX shell quoting, safe unique workspace folder creation, and
//! PTY launch argv construction. Zero panics/unwraps (`RULE-025`).

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Maximum number of user-defined custom session presets stored in `owod` config.
pub const MAX_CUSTOM_SESSION_PRESETS: usize = 32;
/// Maximum number of sequential setup commands permitted per preset.
pub const MAX_PRESET_SETUP_COMMANDS: usize = 8;
/// Maximum number of CLI arguments permitted per preset command.
pub const MAX_PRESET_ARGS: usize = 32;
/// Maximum length of a preset slug ID.
pub const MAX_PRESET_ID_LEN: usize = 64;
/// Maximum length of a preset display name.
pub const MAX_PRESET_NAME_LEN: usize = 80;
/// Maximum length of a single setup command string.
pub const MAX_SETUP_CMD_LEN: usize = 1024;

/// Built-in preset IDs selectable as `mux.default_session_preset`.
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

/// User-defined named session launch preset persisted under `owod` key `"mux.session_presets"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomSessionPreset {
    /// Stable lowercase slug identifier (e.g. `"agy-matt-pocock"`).
    pub id: String,
    /// Human-readable display name (e.g. `"Agy + Matt Pocock Skills"`).
    pub name: String,
    /// Canonical agent category (`shell|agy|claude|codex|gemini|opencode|aider|kimi|grok`).
    #[serde(default = "default_agent_kind")]
    pub agent_kind: String,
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

/// Returns the human display name for a built-in preset ID, if any.
#[must_use]
pub fn builtin_preset_display_name(id: &str) -> Option<&'static str> {
    BUILTIN_SESSION_PRESETS
        .iter()
        .find(|(slug, _)| *slug == id)
        .map(|(_, label)| *label)
}

/// Returns `true` if `agent_kind` is a supported built-in agent kind.
#[must_use]
pub fn is_valid_agent_kind(agent_kind: &str) -> bool {
    is_builtin_preset_id(agent_kind)
}

fn contains_disallowed_control_chars(raw: &str) -> bool {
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

        if !is_valid_agent_kind(&self.agent_kind) {
            return Err(SessionPresetError::InvalidField(format!(
                "unsupported agent_kind '{}'",
                self.agent_kind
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
        if let Ok(preset) = serde_json::from_value::<CustomSessionPreset>(item.clone()) {
            if preset.validate().is_ok() && seen.insert(preset.id.clone()) {
                out.push(preset);
            }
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
/// - When `setup_commands` is non-empty, returns `("/bin/zsh", ["-ilc", "<setup>; exec '<cmd>' '<arg1>' ..."])`
///   with `command` and every arg POSIX single-quote escaped to prevent shell injection.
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
    let script = format!("{}; exec {}", clean_setup.join("; "), exec_parts.join(" "));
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

fn utc_stamp_from_ms(now_ms: u64) -> String {
    let secs = if now_ms >= 946_684_800_000 {
        now_ms / 1000
    } else {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(now_ms / 1000)
    };
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC, zero external chrono dep).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// Atomically creates a unique non-symlink workspace directory under `parent_dir`.
///
/// - Creates `parent_dir` if absent, then canonicalizes it and verifies it is a directory.
/// - Refuses symlinks at the final parent leaf (`symlink_metadata` check when `parent_dir`
///   already existed as a symlink).
/// - Uses atomic `fs::create_dir` (`mkdir(2)`) so existing directories or symlinks are never
///   clobbered, appending `-2`, `-3`, ... on collision.
pub fn create_unique_workspace_dir(
    parent_dir: &Path,
    prefix: &str,
    now_ms: u64,
) -> Result<PathBuf, SessionPresetError> {
    let clean_prefix = validate_folder_prefix(prefix)?;
    if let Ok(meta) = fs::symlink_metadata(parent_dir) {
        if meta.file_type().is_symlink() {
            return Err(SessionPresetError::PathRejected(
                "parent workspace directory cannot be a symlink".into(),
            ));
        }
        if !meta.is_dir() {
            return Err(SessionPresetError::PathRejected(
                "parent workspace path exists and is not a directory".into(),
            ));
        }
    } else {
        fs::create_dir_all(parent_dir)
            .map_err(|err| SessionPresetError::IoFailed(format!("create parent dir: {err}")))?;
    }

    let canon_parent = fs::canonicalize(parent_dir)
        .map_err(|err| SessionPresetError::IoFailed(format!("canonicalize parent dir: {err}")))?;
    let canon_meta = fs::symlink_metadata(&canon_parent)
        .map_err(|err| SessionPresetError::IoFailed(format!("stat parent dir: {err}")))?;
    if canon_meta.file_type().is_symlink() || !canon_meta.is_dir() {
        return Err(SessionPresetError::PathRejected(
            "canonical parent path is not a real directory".into(),
        ));
    }

    let stamp = utc_stamp_from_ms(now_ms);
    for attempt in 0u32..1000 {
        let leaf = if attempt == 0 {
            format!("{clean_prefix}-{stamp}")
        } else {
            format!("{clean_prefix}-{stamp}-{}", attempt + 1)
        };
        let candidate = canon_parent.join(leaf);
        match fs::create_dir(&candidate) {
            Ok(()) => {
                let created_meta = fs::symlink_metadata(&candidate).map_err(|err| {
                    SessionPresetError::IoFailed(format!("stat created workspace dir: {err}"))
                })?;
                if created_meta.file_type().is_symlink() || !created_meta.is_dir() {
                    return Err(SessionPresetError::PathRejected(
                        "created workspace target is not a real directory".into(),
                    ));
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(SessionPresetError::IoFailed(format!(
                    "create workspace dir: {err}"
                )));
            }
        }
    }
    Err(SessionPresetError::IoFailed(
        "exhausted unique workspace folder attempts".into(),
    ))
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
        }
    }

    #[test]
    fn preset_validation_and_json_roundtrip() -> TestResult {
        let preset = sample_agy_preset();
        preset.validate()?;
        validate_preset_list(std::slice::from_ref(&preset))?;

        let raw = serde_json::to_value(vec![preset.clone()])?;
        let parsed = parse_presets_json(&raw);
        assert_eq!(parsed, vec![preset]);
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

        let mut bad_agent = sample_agy_preset();
        bad_agent.agent_kind = "unknown-agent".into();
        assert!(bad_agent.validate().is_err());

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

        // With setup_commands: /bin/zsh -ilc '<setup>; exec <quoted cmd> <quoted args>'.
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
            "mkdir -p .skills; echo ready; exec 'agy' '--dangerously-skip-permissions' '--prompt' '$(touch /tmp/pwn); '\\''hi'\\'''"
        );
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
    fn create_unique_workspace_dir_never_clobbers_and_refuses_symlinks() -> TestResult {
        let root = std::env::temp_dir().join(format!(
            "owo-preset-ws-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir_all(&root)?;

        // Same timestamp creates two distinct directories without clobbering.
        let ts_ms = 1_770_000_000_000_u64;
        let d1 = create_unique_workspace_dir(&root, "agy-ws", ts_ms)?;
        let d2 = create_unique_workspace_dir(&root, "agy-ws", ts_ms)?;
        assert!(d1.is_dir());
        assert!(d2.is_dir());
        assert_ne!(d1, d2);

        // Pre-existing symlink as parent_dir is rejected.
        let link_parent = root.join("symlink-parent");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&d1, &link_parent)?;
            assert!(create_unique_workspace_dir(&link_parent, "agy-ws", ts_ms).is_err());

            // Pre-existing symlink at the next candidate leaf is never followed/clobbered.
            let next_stamp = utc_stamp_from_ms(ts_ms + 5_000);
            let trap_leaf = fs::canonicalize(&root)?.join(format!("trap-{next_stamp}"));
            std::os::unix::fs::symlink(&d1, &trap_leaf)?;
            let d3 = create_unique_workspace_dir(&root, "trap", ts_ms + 5_000)?;
            assert_ne!(d3, trap_leaf);
            assert!(d3.is_dir());
            assert!(!fs::symlink_metadata(&d3)?.file_type().is_symlink());
        }

        let _ = fs::remove_dir_all(&root);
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
