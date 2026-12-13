//! Modular [`AgentProfile`] and [`AgentCapabilities`] auto-detection for `owo-ptyd`.
//!
//! Detects built-in coding-agent CLIs (`claude`, `codex`, `agy`/`gemini`, `kimi`, `grok`)
//! from either the live PTY foreground process group (`tcgetpgrp` + `proc_name`) or the
//! initial command/arguments, falling back cleanly to `generic_shell`.

use std::os::fd::RawFd;

use serde::{Deserialize, Serialize};

use crate::multibox::AuthSwitchTier;

/// Where an agent profile stores local artifacts / transcripts for optional remote pull.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactStorageKind {
    TranscriptDir,
    BrainDir,
    WorkspaceFiles,
    None,
}

/// Feature and integration capability matrix advertised per detected [`AgentProfile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCapabilities {
    pub supports_ctx: bool,
    pub supports_5h_pace: bool,
    pub supports_7d_pace: bool,
    pub supports_limits: bool,
    pub supports_slash_catalog: bool,
    pub supports_session_resume: bool,
    pub auth_switch_tier: AuthSwitchTier,
    pub artifact_storage: ArtifactStorageKind,
    pub supports_remote_artifact_pull: bool,
}

impl Default for AgentCapabilities {
    fn default() -> Self {
        GENERIC_SHELL_PROFILE.capabilities()
    }
}

/// Pluggable coding-agent profile contract implemented by built-in adapters.
pub trait AgentProfile: Send + Sync {
    /// Canonical lowercase profile slug (`claude`, `codex`, `agy`, `kimi`, `grok`, `generic_shell`).
    fn id(&self) -> &'static str;

    /// Human-readable display label.
    fn display_name(&self) -> &'static str;

    /// Returns `true` when this profile matches the foreground process name or launch argv.
    fn matches(&self, program: &str, args: &[String], foreground_proc_name: Option<&str>) -> bool;

    /// Returns the static capability matrix for this agent profile.
    fn capabilities(&self) -> AgentCapabilities;
}

/// Built-in adapter for Anthropic Claude Code (`claude`, `claude-code`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeProfile;

impl AgentProfile for ClaudeProfile {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn display_name(&self) -> &'static str {
        "Claude Code"
    }

    fn matches(&self, program: &str, args: &[String], foreground_proc_name: Option<&str>) -> bool {
        const ALIASES: &[&str] = &["claude", "claude-code"];
        matches_profile(program, args, foreground_proc_name, ALIASES)
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            supports_ctx: true,
            supports_5h_pace: true,
            supports_7d_pace: true,
            supports_limits: true,
            supports_slash_catalog: true,
            supports_session_resume: true,
            auth_switch_tier: AuthSwitchTier::Tier2Handoff,
            artifact_storage: ArtifactStorageKind::TranscriptDir,
            supports_remote_artifact_pull: true,
        }
    }
}

/// Built-in adapter for OpenAI Codex CLI (`codex`, `codex-cli`).
#[derive(Debug, Clone, Copy, Default)]
pub struct CodexProfile;

impl AgentProfile for CodexProfile {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "Codex CLI"
    }

    fn matches(&self, program: &str, args: &[String], foreground_proc_name: Option<&str>) -> bool {
        const ALIASES: &[&str] = &["codex", "codex-cli"];
        matches_profile(program, args, foreground_proc_name, ALIASES)
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            supports_ctx: true,
            supports_5h_pace: true,
            supports_7d_pace: true,
            supports_limits: true,
            supports_slash_catalog: true,
            supports_session_resume: true,
            auth_switch_tier: AuthSwitchTier::Tier2Handoff,
            artifact_storage: ArtifactStorageKind::WorkspaceFiles,
            supports_remote_artifact_pull: true,
        }
    }
}

/// Built-in adapter for Antigravity / Gemini CLI (`agy`, `antigravity`, `gemini`, `gemini-cli`).
#[derive(Debug, Clone, Copy, Default)]
pub struct AgyProfile;

impl AgentProfile for AgyProfile {
    fn id(&self) -> &'static str {
        "agy"
    }

    fn display_name(&self) -> &'static str {
        "Antigravity / Gemini"
    }

    fn matches(&self, program: &str, args: &[String], foreground_proc_name: Option<&str>) -> bool {
        const ALIASES: &[&str] = &["agy", "antigravity", "gemini", "gemini-cli"];
        matches_profile(program, args, foreground_proc_name, ALIASES)
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            supports_ctx: true,
            supports_5h_pace: false,
            supports_7d_pace: false,
            supports_limits: true,
            supports_slash_catalog: true,
            supports_session_resume: true,
            auth_switch_tier: AuthSwitchTier::Tier2Handoff,
            artifact_storage: ArtifactStorageKind::BrainDir,
            supports_remote_artifact_pull: true,
        }
    }
}

/// Built-in adapter for Moonshot Kimi CLI (`kimi`, `kimi-cli`).
#[derive(Debug, Clone, Copy, Default)]
pub struct KimiProfile;

impl AgentProfile for KimiProfile {
    fn id(&self) -> &'static str {
        "kimi"
    }

    fn display_name(&self) -> &'static str {
        "Kimi CLI"
    }

    fn matches(&self, program: &str, args: &[String], foreground_proc_name: Option<&str>) -> bool {
        const ALIASES: &[&str] = &["kimi", "kimi-cli"];
        matches_profile(program, args, foreground_proc_name, ALIASES)
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            supports_ctx: true,
            supports_5h_pace: false,
            supports_7d_pace: false,
            supports_limits: true,
            supports_slash_catalog: false,
            supports_session_resume: true,
            auth_switch_tier: AuthSwitchTier::Tier3Handoff,
            artifact_storage: ArtifactStorageKind::WorkspaceFiles,
            supports_remote_artifact_pull: true,
        }
    }
}

/// Built-in adapter for xAI Grok CLI (`grok`, `grok-cli`).
#[derive(Debug, Clone, Copy, Default)]
pub struct GrokProfile;

impl AgentProfile for GrokProfile {
    fn id(&self) -> &'static str {
        "grok"
    }

    fn display_name(&self) -> &'static str {
        "Grok CLI"
    }

    fn matches(&self, program: &str, args: &[String], foreground_proc_name: Option<&str>) -> bool {
        const ALIASES: &[&str] = &["grok", "grok-cli"];
        matches_profile(program, args, foreground_proc_name, ALIASES)
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            supports_ctx: true,
            supports_5h_pace: false,
            supports_7d_pace: false,
            supports_limits: true,
            supports_slash_catalog: false,
            supports_session_resume: false,
            auth_switch_tier: AuthSwitchTier::Tier3Handoff,
            artifact_storage: ArtifactStorageKind::WorkspaceFiles,
            supports_remote_artifact_pull: false,
        }
    }
}

/// Fallback profile for standard interactive shells and unknown commands (`generic_shell`).
#[derive(Debug, Clone, Copy, Default)]
pub struct GenericShellProfile;

impl AgentProfile for GenericShellProfile {
    fn id(&self) -> &'static str {
        "generic_shell"
    }

    fn display_name(&self) -> &'static str {
        "Generic Shell"
    }

    fn matches(
        &self,
        _program: &str,
        _args: &[String],
        _foreground_proc_name: Option<&str>,
    ) -> bool {
        true
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            supports_ctx: false,
            supports_5h_pace: false,
            supports_7d_pace: false,
            supports_limits: false,
            supports_slash_catalog: false,
            supports_session_resume: false,
            auth_switch_tier: AuthSwitchTier::Tier3Handoff,
            artifact_storage: ArtifactStorageKind::None,
            supports_remote_artifact_pull: false,
        }
    }
}

static CLAUDE_PROFILE: ClaudeProfile = ClaudeProfile;
static CODEX_PROFILE: CodexProfile = CodexProfile;
static AGY_PROFILE: AgyProfile = AgyProfile;
static KIMI_PROFILE: KimiProfile = KimiProfile;
static GROK_PROFILE: GrokProfile = GrokProfile;
static GENERIC_SHELL_PROFILE: GenericShellProfile = GenericShellProfile;

static SPECIFIC_PROFILES: [&'static dyn AgentProfile; 5] = [
    &CLAUDE_PROFILE,
    &CODEX_PROFILE,
    &AGY_PROFILE,
    &KIMI_PROFILE,
    &GROK_PROFILE,
];

static ALL_PROFILES: [&'static dyn AgentProfile; 6] = [
    &CLAUDE_PROFILE,
    &CODEX_PROFILE,
    &AGY_PROFILE,
    &KIMI_PROFILE,
    &GROK_PROFILE,
    &GENERIC_SHELL_PROFILE,
];

/// Returns all built-in [`AgentProfile`] adapters in detection priority order.
#[must_use]
pub fn builtin_agent_profiles() -> &'static [&'static dyn AgentProfile] {
    &ALL_PROFILES
}

/// Looks up a built-in [`AgentProfile`] by canonical `id`.
#[must_use]
pub fn profile_by_id(id: &str) -> Option<&'static dyn AgentProfile> {
    ALL_PROFILES.iter().copied().find(|p| p.id() == id)
}

/// Detects the active [`AgentProfile`] for a PTY session.
///
/// Checks `foreground_proc_name` first so child transitions inside an interactive shell
/// (e.g., `/bin/zsh` -> `claude` -> `/bin/zsh`) take immediate effect, then falls back to
/// the launch `program`/`args` (handling node/npx/env/shell `-c` wrappers), and finally
/// falls back to [`GenericShellProfile`].
#[must_use]
pub fn detect_agent_profile(
    program: &str,
    args: &[String],
    foreground_proc_name: Option<&str>,
) -> &'static dyn AgentProfile {
    if let Some(fg) = foreground_proc_name.filter(|s| !s.trim().is_empty()) {
        for &profile in &SPECIFIC_PROFILES {
            if profile.matches("", &[], Some(fg)) {
                return profile;
            }
        }
    }
    for &profile in &SPECIFIC_PROFILES {
        if profile.matches(program, args, None) {
            return profile;
        }
    }
    &GENERIC_SHELL_PROFILE
}

/// Splits a persisted command string (from `ptyd.db`) into `(program, args)` for offline detection.
#[must_use]
pub fn split_command_line(command: &str) -> (String, Vec<String>) {
    let mut parts = command.split_whitespace();
    let Some(program) = parts.next() else {
        return (String::new(), Vec::new());
    };
    let args = parts.map(str::to_owned).collect();
    (program.to_owned(), args)
}

/// Queries the current foreground process name attached to a PTY master file descriptor via
/// `tcgetpgrp(3)` and `proc_name(3)` (macOS) or `/proc/<pid>/comm` (Linux).
#[must_use]
pub fn probe_foreground_process_name(master_fd: RawFd) -> Option<String> {
    if master_fd < 0 {
        return None;
    }
    // SAFETY: `tcgetpgrp` is a POSIX call on an open PTY master descriptor.
    let pgrp = unsafe { libc::tcgetpgrp(master_fd) };
    if pgrp <= 0 {
        return None;
    }
    process_name_for_pid(pgrp)
}

#[cfg(target_os = "macos")]
fn process_name_for_pid(pid: libc::pid_t) -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `proc_name` writes at most `buf.len()` bytes of NUL-terminated process name.
    let len = unsafe {
        libc::proc_name(
            pid,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len() as u32,
        )
    };
    if len <= 0 {
        return None;
    }
    let slice = buf.get(..(len as usize))?;
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    let name = std::str::from_utf8(slice.get(..end)?).ok()?.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

#[cfg(not(target_os = "macos"))]
fn process_name_for_pid(pid: libc::pid_t) -> Option<String> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn matches_profile(
    program: &str,
    args: &[String],
    foreground_proc_name: Option<&str>,
    aliases: &[&str],
) -> bool {
    if let Some(fg) = foreground_proc_name {
        if exec_name_in_aliases(fg, aliases) {
            return true;
        }
    }
    if program.trim().is_empty() {
        return false;
    }
    let prog_norm = normalize_exec_name(program);
    if aliases.contains(&prog_norm.as_str()) {
        return true;
    }
    if is_shell_name(&prog_norm) {
        if let Some(inner) = extract_shell_c_command(args) {
            if exec_name_in_aliases(inner, aliases) {
                return true;
            }
        }
    } else if is_runner_name(&prog_norm) {
        if let Some(target) = extract_runner_target(args) {
            if exec_name_in_aliases(target, aliases) {
                return true;
            }
        }
    }
    false
}

fn exec_name_in_aliases(raw: &str, aliases: &[&str]) -> bool {
    let norm = normalize_exec_name(raw);
    !norm.is_empty() && aliases.contains(&norm.as_str())
}

fn normalize_exec_name(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '\'' | '"'))
        .trim_start_matches('-');
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".mjs"))
        .or_else(|| lower.strip_suffix(".cjs"))
        .or_else(|| lower.strip_suffix(".js"))
        .unwrap_or(&lower)
        .to_owned()
}

fn is_shell_name(name: &str) -> bool {
    matches!(name, "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh")
}

fn is_runner_name(name: &str) -> bool {
    matches!(
        name,
        "env"
            | "node"
            | "bun"
            | "deno"
            | "npx"
            | "pnpm"
            | "yarn"
            | "uvx"
            | "python"
            | "python3"
            | "nice"
            | "nohup"
    )
}

fn extract_shell_c_command(args: &[String]) -> Option<&str> {
    for (idx, arg) in args.iter().enumerate() {
        let is_c_flag = arg == "-c"
            || (arg.starts_with('-')
                && !arg.starts_with("--")
                && arg.len() > 1
                && arg.ends_with('c'));
        if is_c_flag {
            let cmd = args.get(idx + 1)?;
            return first_command_token(cmd);
        }
    }
    None
}

fn first_command_token(cmd: &str) -> Option<&str> {
    for raw in cmd.split_whitespace() {
        let token = raw.trim_matches(|c| matches!(c, '\'' | '"' | ';' | '(' | ')'));
        if token.is_empty() {
            continue;
        }
        // Skip leading shell env assignments (`FOO=bar claude --help`).
        if let Some((lhs, _)) = token.split_once('=') {
            if !lhs.is_empty() && lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                continue;
            }
        }
        if matches!(token, "exec" | "command" | "env") {
            continue;
        }
        return Some(token);
    }
    None
}

fn extract_runner_target(args: &[String]) -> Option<&str> {
    for arg in args {
        let trimmed = arg.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') {
            continue;
        }
        if let Some((lhs, _)) = trimmed.split_once('=') {
            if !lhs.is_empty() && lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                continue;
            }
        }
        return Some(trimmed);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_profiles_detect_initial_program_args_and_capabilities() {
        let claude = detect_agent_profile("/usr/local/bin/claude", &["--resume".into()], None);
        assert_eq!(claude.id(), "claude");
        let caps = claude.capabilities();
        assert!(caps.supports_ctx);
        assert!(caps.supports_5h_pace);
        assert!(caps.supports_7d_pace);
        assert!(caps.supports_limits);
        assert!(caps.supports_slash_catalog);
        assert!(caps.supports_session_resume);
        assert_eq!(caps.auth_switch_tier, AuthSwitchTier::Tier2Handoff);
        assert_eq!(caps.artifact_storage, ArtifactStorageKind::TranscriptDir);
        assert!(caps.supports_remote_artifact_pull);

        let codex = detect_agent_profile("codex", &[], None);
        assert_eq!(codex.id(), "codex");
        assert!(codex.capabilities().supports_5h_pace);
        assert_eq!(
            codex.capabilities().artifact_storage,
            ArtifactStorageKind::WorkspaceFiles
        );

        let agy = detect_agent_profile("gemini", &[], None);
        assert_eq!(agy.id(), "agy");
        assert_eq!(
            agy.capabilities().artifact_storage,
            ArtifactStorageKind::BrainDir
        );
        assert!(!agy.capabilities().supports_5h_pace);

        let kimi = detect_agent_profile("env", &["FOO=1".into(), "kimi".into()], None);
        assert_eq!(kimi.id(), "kimi");
        assert_eq!(
            kimi.capabilities().auth_switch_tier,
            AuthSwitchTier::Tier3Handoff
        );

        let grok = detect_agent_profile("/bin/sh", &["-c".into(), "grok --fast".into()], None);
        assert_eq!(grok.id(), "grok");
        assert!(!grok.capabilities().supports_remote_artifact_pull);

        let unknown = detect_agent_profile("/bin/zsh", &["-i".into()], None);
        assert_eq!(unknown.id(), "generic_shell");
        assert!(!unknown.capabilities().supports_ctx);
        assert_eq!(
            unknown.capabilities().artifact_storage,
            ArtifactStorageKind::None
        );

        // Non-wrapper command mentioning an agent name in args must NOT false-positive.
        let echo = detect_agent_profile("/bin/echo", &["claude".into()], None);
        assert_eq!(echo.id(), "generic_shell");
    }

    #[test]
    fn foreground_process_transitions_override_initial_shell_and_revert() {
        let initial = detect_agent_profile("/bin/zsh", &[], Some("zsh"));
        assert_eq!(initial.id(), "generic_shell");

        let transitioned = detect_agent_profile("/bin/zsh", &[], Some("claude"));
        assert_eq!(transitioned.id(), "claude");
        assert!(transitioned.capabilities().supports_5h_pace);

        let second = detect_agent_profile("/bin/zsh", &[], Some("agy"));
        assert_eq!(second.id(), "agy");

        let reverted = detect_agent_profile("/bin/zsh", &[], Some("zsh"));
        assert_eq!(reverted.id(), "generic_shell");

        // Wrapper runtime (e.g. `node` running `claude`) preserves initial detection.
        let wrapped = detect_agent_profile("node", &["/usr/local/bin/claude".into()], Some("node"));
        assert_eq!(wrapped.id(), "claude");
    }
}
