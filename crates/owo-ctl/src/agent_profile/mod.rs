//! Unified coding-agent profile registry (`AgentProfile`), capabilities, canonical Open
//! Telemetry / OSC protocols (`open_protocol`), quarantined Layer A/B fallback scrapers
//! (`legacy_scrapers`), and canonical quota/PACE math.
//!
//! Shared by `owo-ptyd`, `owo-mux`, and `owo-authd` with zero HTTP/network dependencies
//! (Gate 7 Zone B1 compliant) and strict Pillar 6 truthfulness (never fabricating percentages).

#[cfg(not(target_os = "macos"))]
use std::fs;
use std::os::fd::RawFd;

use serde::{Deserialize, Serialize};

pub mod legacy_scrapers;
pub mod open_protocol;

pub use legacy_scrapers::*;
pub use open_protocol::*;

/// Length of a 7-day rolling quota window in seconds.
pub const SEVEN_DAY_WINDOW_SECS: u64 = 604_800;

/// Minimum elapsed time (`2%` of 7 days = `12,096` seconds) before computing a PACE delta.
pub const MIN_PACE_ELAPSED_SECS: u64 = 12_096;

/// Auth switch tier per `v2-master.md` §8 (`Tier 1` zero-restart vs `Tier 2/3` handoff flow).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthSwitchTier {
    /// Instant zero-restart switch (`gh`, `aws`, `tailscale`).
    Tier1Instant,
    /// Cross-account Agent Handoff Markdown flow; same-account refresh supports `--resume`
    /// (`agy`, `gemini`, `claude`).
    #[serde(alias = "tier2_resume")]
    Tier2Handoff,
    /// Stop -> swap config dir / fresh session + Agent Handoff Markdown flow
    /// (`codex`, `kimi`, `grok`, and open/unknown providers).
    Tier3Handoff,
}

impl AuthSwitchTier {
    /// Canonical lowercase wire string (`tier1_instant`, `tier2_handoff`, `tier3_handoff`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tier1Instant => "tier1_instant",
            Self::Tier2Handoff => "tier2_handoff",
            Self::Tier3Handoff => "tier3_handoff",
        }
    }

    /// Numeric tier (`1`, `2`, or `3`) for UI badges and summary projections.
    #[must_use]
    pub const fn tier_number(self) -> u8 {
        match self {
            Self::Tier1Instant => 1,
            Self::Tier2Handoff => 2,
            Self::Tier3Handoff => 3,
        }
    }

    /// Returns `true` for Tier 2 and Tier 3 switches that emit Agent Handoff Markdown and
    /// respect the `auth.switch_confirm` gate.
    #[must_use]
    pub const fn requires_handoff(self) -> bool {
        matches!(self, Self::Tier2Handoff | Self::Tier3Handoff)
    }

    /// Returns the default switch tier for a known OwO fleet auth provider.
    #[must_use]
    pub fn default_for_provider(provider: &str) -> Self {
        match provider.trim().to_ascii_lowercase().as_str() {
            "gh" | "github" | "aws" | "tailscale" | "ts" => Self::Tier1Instant,
            "agy" | "antigravity" | "gemini" | "gemini-cli" | "claude" | "claude-code" => {
                Self::Tier2Handoff
            }
            "codex" | "codex-cli" | "kimi" | "kimi-cli" | "grok" | "grok-cli" => {
                Self::Tier3Handoff
            }
            _ => Self::Tier3Handoff,
        }
    }
}

impl std::fmt::Display for AuthSwitchTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for AuthSwitchTier {
    type Err = crate::CtlError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "tier1_instant" => Ok(Self::Tier1Instant),
            "tier2_handoff" | "tier2_resume" => Ok(Self::Tier2Handoff),
            "tier3_handoff" => Ok(Self::Tier3Handoff),
            other => Err(crate::CtlError::InvalidParams(format!(
                "invalid switch tier '{other}'"
            ))),
        }
    }
}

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

/// Activity signal inferred from visible terminal lines or native OSC notifications for
/// anti-flicker `working` / `needs_attention` / `idle` tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentActivitySignal {
    /// Active spinner, thinking/working/streaming status, or interrupt hint is visible.
    Busy,
    /// Permission, approval, or confirmation prompt waiting for user input.
    NeedsAttention,
    /// Clear idle shell or agent input prompt is visible with no active busy indicator.
    IdlePrompt,
    /// Neither definitively busy, waiting for approval, nor at an idle prompt.
    Neutral,
}

/// Live per-provider quota window snapshot (`5H`, `7D`, derived `PACE`, and reset times).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderQuotaReading {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_h_pct: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seven_d_pct: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pace_delta_pct: Option<i16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_h_resets_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seven_d_resets_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_h_reset_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seven_d_reset_label: Option<String>,
    #[serde(default)]
    pub updated_unix_ms: u64,
}


/// Pluggable coding-agent profile contract implemented by built-in adapters.
pub trait AgentProfile: Send + Sync {
    /// Canonical lowercase profile slug (`agy`, `claude`, `codex`, `gemini`, `opencode`,
    /// `aider`, `kimi`, `grok`, `generic_shell`).
    fn id(&self) -> &'static str;

    /// Human-readable display label.
    fn display_name(&self) -> &'static str;

    /// Returns `true` when this profile matches the foreground process name or launch argv.
    fn matches(&self, program: &str, args: &[String], foreground_proc_name: Option<&str>) -> bool;

    /// Returns the static capability matrix for this agent profile.
    fn capabilities(&self) -> AgentCapabilities;

    /// Extracts a live context-window usage percentage (`0..=100`) from agent output or
    /// terminal status text. Returns `None` when no real reading is present (Pillar 6).
    fn parse_ctx_pct(&self, text: &str) -> Option<u8> {
        parse_ctx_pct_for_profile(self.id(), text)
    }

    /// Classifies visible terminal lines into [`AgentActivitySignal`] for anti-flicker
    /// `working` / `needs_attention` / `idle` hysteresis.
    fn detect_busy_state(&self, lines: &[&str]) -> AgentActivitySignal {
        detect_busy_state_for_profile(self.id(), lines)
    }

    /// Performs bounded (`<= 512 KiB` single matched transcript tail, `<= 64 KiB` metadata/header
    /// reads, `O_NOFOLLOW`, zero-credential) read-only Layer B local transcript telemetry discovery
    /// when supported by this profile.
    fn probe_local_ctx(&self, probe: &LocalSessionProbe<'_>) -> Option<AgentCtxReading> {
        probe_local_ctx_for_profile(self.id(), probe)
    }
}

/// Built-in adapter for Antigravity CLI (`agy`, `antigravity`).
#[derive(Debug, Clone, Copy, Default)]
pub struct AgyProfile;

impl AgentProfile for AgyProfile {
    fn id(&self) -> &'static str {
        "agy"
    }

    fn display_name(&self) -> &'static str {
        "Antigravity"
    }

    fn matches(&self, program: &str, args: &[String], foreground_proc_name: Option<&str>) -> bool {
        const ALIASES: &[&str] = &["agy", "antigravity", "antigravity-cli"];
        matches_profile(program, args, foreground_proc_name, ALIASES, &[])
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
            artifact_storage: ArtifactStorageKind::BrainDir,
            supports_remote_artifact_pull: true,
        }
    }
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
        const PKG_HINTS: &[&str] = &["@anthropic-ai/claude-code", "claude-code"];
        matches_profile(program, args, foreground_proc_name, ALIASES, PKG_HINTS)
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
        const PKG_HINTS: &[&str] = &["@openai/codex", "codex-cli"];
        matches_profile(program, args, foreground_proc_name, ALIASES, PKG_HINTS)
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            supports_ctx: true,
            supports_5h_pace: true,
            supports_7d_pace: true,
            supports_limits: true,
            supports_slash_catalog: true,
            supports_session_resume: true,
            auth_switch_tier: AuthSwitchTier::Tier3Handoff,
            artifact_storage: ArtifactStorageKind::WorkspaceFiles,
            supports_remote_artifact_pull: true,
        }
    }
}

/// Built-in adapter for Google Gemini CLI (`gemini`, `gemini-cli`, `@google/gemini-cli`).
#[derive(Debug, Clone, Copy, Default)]
pub struct GeminiProfile;

impl AgentProfile for GeminiProfile {
    fn id(&self) -> &'static str {
        "gemini"
    }

    fn display_name(&self) -> &'static str {
        "Gemini CLI"
    }

    fn matches(&self, program: &str, args: &[String], foreground_proc_name: Option<&str>) -> bool {
        const ALIASES: &[&str] = &["gemini", "gemini-cli"];
        const PKG_HINTS: &[&str] = &["@google/gemini-cli", "gemini-cli"];
        matches_profile(program, args, foreground_proc_name, ALIASES, PKG_HINTS)
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            supports_ctx: true,
            supports_5h_pace: false,
            supports_7d_pace: false,
            supports_limits: false,
            supports_slash_catalog: true,
            supports_session_resume: true,
            auth_switch_tier: AuthSwitchTier::Tier2Handoff,
            artifact_storage: ArtifactStorageKind::TranscriptDir,
            supports_remote_artifact_pull: true,
        }
    }
}

/// Built-in adapter for OpenCode (`opencode`, `opencode-darwin-arm64`, `opencode-cli`, `opencode-ai`).
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenCodeProfile;

impl AgentProfile for OpenCodeProfile {
    fn id(&self) -> &'static str {
        "opencode"
    }

    fn display_name(&self) -> &'static str {
        "OpenCode"
    }

    fn matches(&self, program: &str, args: &[String], foreground_proc_name: Option<&str>) -> bool {
        const ALIASES: &[&str] = &[
            "opencode",
            "opencode-darwin-arm64",
            "opencode-darwin-x64",
            "opencode-linux-x64",
            "opencode-linux-arm64",
            "opencode-cli",
            "opencode-ai",
        ];
        const PKG_HINTS: &[&str] = &["opencode-ai", "opencode-cli", "opencode"];
        matches_profile(program, args, foreground_proc_name, ALIASES, PKG_HINTS)
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            supports_ctx: true,
            supports_5h_pace: false,
            supports_7d_pace: false,
            supports_limits: false,
            supports_slash_catalog: true,
            supports_session_resume: true,
            auth_switch_tier: AuthSwitchTier::Tier3Handoff,
            artifact_storage: ArtifactStorageKind::WorkspaceFiles,
            supports_remote_artifact_pull: false,
        }
    }
}

/// Built-in adapter for Aider (`aider`, `aider-chat`, `python3.* -m aider`, `uvx`, `uv run`, `pipx run`).
#[derive(Debug, Clone, Copy, Default)]
pub struct AiderProfile;

impl AgentProfile for AiderProfile {
    fn id(&self) -> &'static str {
        "aider"
    }

    fn display_name(&self) -> &'static str {
        "Aider"
    }

    fn matches(&self, program: &str, args: &[String], foreground_proc_name: Option<&str>) -> bool {
        const ALIASES: &[&str] = &["aider", "aider-chat"];
        const PKG_HINTS: &[&str] = &["aider-chat", "aider"];
        matches_profile(program, args, foreground_proc_name, ALIASES, PKG_HINTS)
    }

    fn capabilities(&self) -> AgentCapabilities {
        AgentCapabilities {
            supports_ctx: true,
            supports_5h_pace: false,
            supports_7d_pace: false,
            supports_limits: false,
            supports_slash_catalog: true,
            supports_session_resume: false,
            auth_switch_tier: AuthSwitchTier::Tier3Handoff,
            artifact_storage: ArtifactStorageKind::WorkspaceFiles,
            supports_remote_artifact_pull: false,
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
        matches_profile(program, args, foreground_proc_name, ALIASES, &[])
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
        matches_profile(program, args, foreground_proc_name, ALIASES, &[])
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

static AGY_PROFILE: AgyProfile = AgyProfile;
static CLAUDE_PROFILE: ClaudeProfile = ClaudeProfile;
static CODEX_PROFILE: CodexProfile = CodexProfile;
static GEMINI_PROFILE: GeminiProfile = GeminiProfile;
static OPENCODE_PROFILE: OpenCodeProfile = OpenCodeProfile;
static AIDER_PROFILE: AiderProfile = AiderProfile;
static KIMI_PROFILE: KimiProfile = KimiProfile;
static GROK_PROFILE: GrokProfile = GrokProfile;
static GENERIC_SHELL_PROFILE: GenericShellProfile = GenericShellProfile;

static SPECIFIC_PROFILES: [&'static dyn AgentProfile; 8] = [
    &AGY_PROFILE,
    &CLAUDE_PROFILE,
    &CODEX_PROFILE,
    &GEMINI_PROFILE,
    &OPENCODE_PROFILE,
    &AIDER_PROFILE,
    &KIMI_PROFILE,
    &GROK_PROFILE,
];

static ALL_PROFILES: [&'static dyn AgentProfile; 9] = [
    &AGY_PROFILE,
    &CLAUDE_PROFILE,
    &CODEX_PROFILE,
    &GEMINI_PROFILE,
    &OPENCODE_PROFILE,
    &AIDER_PROFILE,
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

/// Normalizes known built-in agent aliases into canonical lowercase slugs while preserving
/// any other valid open agent slug (`1..=64` ASCII `[a-z0-9][a-z0-9_-]*`) verbatim.
///
/// Returns `None` for empty or invalid inputs.
#[must_use]
pub(crate) fn try_normalize_agent_slug(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "shell" || lower == "generic_shell" {
        return Some("shell".to_owned());
    }
    let canon = canonical_profile_id(&lower);
    if canon != "generic_shell" {
        return Some(canon.to_owned());
    }
    crate::session_presets::validate_agent_kind(&lower).ok()
}

/// Normalizes known built-in agent aliases into canonical lowercase slugs while preserving
/// any other valid open agent slug (`1..=64` ASCII `[a-z0-9][a-z0-9_-]*`) verbatim.
///
/// Empty or invalid inputs fall back to `"shell"`.
#[must_use]
pub fn normalize_agent_slug(raw: &str) -> String {
    try_normalize_agent_slug(raw).unwrap_or_else(|| "shell".to_owned())
}

/// Normalizes a profile alias into its canonical lowercase profile slug.
#[must_use]
pub fn canonical_profile_id(profile_id: &str) -> &'static str {
    match profile_id.trim().to_ascii_lowercase().as_str() {
        "agy" | "antigravity" | "antigravity-cli" => "agy",
        "claude" | "claude-code" => "claude",
        "codex" | "codex-cli" => "codex",
        "gemini" | "gemini-cli" => "gemini",
        "opencode"
        | "open_code"
        | "opencode-cli"
        | "opencode-ai"
        | "opencode-darwin-arm64"
        | "opencode-darwin-x64"
        | "opencode-linux-x64"
        | "opencode-linux-arm64" => "opencode",
        "aider" | "aider-chat" => "aider",
        "kimi" | "kimi-cli" => "kimi",
        "grok" | "grok-cli" => "grok",
        _ => "generic_shell",
    }
}

/// Detects the active [`AgentProfile`] for a PTY session.
///
/// Checks `foreground_proc_name` first so child transitions inside an interactive shell
/// (e.g., `/bin/zsh` -> `claude` -> `/bin/zsh`) take immediate effect, then falls back to
/// the launch `program`/`args` (handling `node`/`bun`/`bunx`/`npx`/`pnpm`/`uv`/`uvx`/`pipx`/
/// `python3.*`/`env`/shell `-c` wrappers), and finally falls back to [`GenericShellProfile`].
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

/// Splits a persisted command string (from `ptyd.db` or `ps`) into `(program, args)`.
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
    let raw = fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

pub(crate) fn matches_profile(
    program: &str,
    args: &[String],
    foreground_proc_name: Option<&str>,
    aliases: &[&str],
    pkg_hints: &[&str],
) -> bool {
    if let Some(fg) = foreground_proc_name
        && exec_name_in_aliases(fg, aliases) {
            return true;
        }
    if program.trim().is_empty() {
        return false;
    }
    let prog_norm = normalize_exec_name(program);
    if aliases.contains(&prog_norm.as_str()) {
        return true;
    }
    if is_shell_name(&prog_norm) {
        if let Some(inner) = extract_shell_c_command(args)
            && token_matches_aliases_or_hints(inner, aliases, pkg_hints) {
                return true;
            }
    } else if is_python_runner(&prog_norm) {
        if let Some(target) = extract_python_target(args)
            && token_matches_aliases_or_hints(target, aliases, pkg_hints) {
                return true;
            }
    } else if is_runner_name(&prog_norm)
        && let Some(target) = extract_runner_target(&prog_norm, args)
            && token_matches_aliases_or_hints(target, aliases, pkg_hints) {
                return true;
            }
    false
}

fn token_matches_aliases_or_hints(raw: &str, aliases: &[&str], pkg_hints: &[&str]) -> bool {
    if exec_name_in_aliases(raw, aliases) {
        return true;
    }
    let lower = raw
        .trim()
        .trim_matches(|c| matches!(c, '\'' | '"'))
        .to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    // Strip npm/pip version suffix (`@google/gemini-cli@latest` -> `@google/gemini-cli`).
    let stripped_ver = strip_package_version(&lower);
    if exec_name_in_aliases(stripped_ver, aliases) {
        return true;
    }
    for hint in pkg_hints {
        if stripped_ver == *hint
            || stripped_ver.ends_with(&format!("/{hint}"))
            || stripped_ver.contains(&format!("/{hint}/"))
            || stripped_ver.contains(&format!("\\{hint}\\"))
        {
            return true;
        }
    }
    false
}

fn strip_package_version(raw: &str) -> &str {
    // Only strip a trailing `@version` inside the final path segment, never a scoped `@scope/`.
    let last_slash = raw.rfind(['/', '\\']).map_or(0, |i| i + 1);
    let tail = raw.get(last_slash..).unwrap_or("");
    if tail.starts_with('@') {
        return raw;
    }
    if let Some(rel_at) = tail.find('@') {
        return raw.get(..last_slash + rel_at).unwrap_or(raw);
    }
    raw
}

fn exec_name_in_aliases(raw: &str, aliases: &[&str]) -> bool {
    let norm = normalize_exec_name(raw);
    !norm.is_empty() && aliases.contains(&norm.as_str())
}

pub(crate) fn normalize_exec_name(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '\'' | '"'))
        .trim_start_matches('-');
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    let no_ver = strip_package_version(&lower);
    no_ver
        .strip_suffix(".exe")
        .or_else(|| no_ver.strip_suffix(".mjs"))
        .or_else(|| no_ver.strip_suffix(".cjs"))
        .or_else(|| no_ver.strip_suffix(".js"))
        .or_else(|| no_ver.strip_suffix(".py"))
        .unwrap_or(no_ver)
        .to_owned()
}

pub(crate) fn is_generic_wrapper_name(name: &str) -> bool {
    is_shell_name(name) || is_python_runner(name) || is_runner_name(name)
}

fn is_shell_name(name: &str) -> bool {
    matches!(name, "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh")
}

fn is_python_runner(name: &str) -> bool {
    name == "python"
        || name == "python3"
        || name
            .strip_prefix("python3.")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn is_runner_name(name: &str) -> bool {
    matches!(
        name,
        "env"
            | "node"
            | "bun"
            | "bunx"
            | "deno"
            | "npx"
            | "pnpm"
            | "yarn"
            | "uv"
            | "uvx"
            | "pipx"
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
        if is_env_assignment(token) {
            continue;
        }
        if matches!(token, "exec" | "command" | "env") {
            continue;
        }
        return Some(token);
    }
    None
}

fn is_env_assignment(token: &str) -> bool {
    token.split_once('=').is_some_and(|(lhs, _)| {
        !lhs.is_empty() && lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn extract_python_target(args: &[String]) -> Option<&str> {
    let mut i = 0usize;
    while i < args.len() {
        let trimmed = args[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if trimmed == "-m" {
            return args.get(i + 1).map(String::as_str);
        }
        if let Some(mod_name) = trimmed.strip_prefix("-m")
            && !mod_name.is_empty() {
                return Some(mod_name);
            }
        if trimmed == "-c" {
            // Inline `-c` snippet is not a CLI module invocation.
            return None;
        }
        if trimmed.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(trimmed);
    }
    None
}

fn extract_runner_target<'a>(runner: &str, args: &'a [String]) -> Option<&'a str> {
    let mut i = 0usize;
    let mut skipped_subcmd = false;
    while i < args.len() {
        let trimmed = args[i].trim();
        if trimmed.is_empty() || is_env_assignment(trimmed) {
            i += 1;
            continue;
        }
        // Skip runner flags that consume the next argument (e.g. `uvx --from aider-chat aider`).
        if matches!(
            trimmed,
            "--from" | "--with" | "--python" | "-p" | "--package" | "--cwd" | "-C"
        ) {
            i += 2;
            continue;
        }
        if trimmed.starts_with('-') {
            i += 1;
            continue;
        }
        if !skipped_subcmd
            && matches!(
                (runner, trimmed),
                ("bun", "run" | "x")
                    | ("pnpm", "dlx" | "exec" | "run")
                    | ("yarn", "dlx" | "exec" | "run")
                    | ("uv", "run" | "tool")
                    | ("pipx", "run")
                    | ("deno", "run")
            )
        {
            skipped_subcmd = true;
            i += 1;
            continue;
        }
        if runner == "uv" && skipped_subcmd && trimmed == "run" {
            i += 1;
            continue;
        }
        return Some(trimmed);
    }
    None
}


/// Canonical 7-day even-burn PACE delta (`positive` = slack/under budget, `negative` = over-burning).
///
/// Guarded per Pillar 6: returns `None` when `resets_at_unix_ms` is missing, expired, or less
/// than `2%` (`12,096s`) of the 7-day window has elapsed.
#[must_use]
pub fn compute_pace_delta_pct(
    seven_day_used_pct: u8,
    resets_at_unix_ms: Option<u64>,
    now_unix_ms: u64,
) -> Option<i16> {
    let resets_at = resets_at_unix_ms?;
    if resets_at <= now_unix_ms {
        return None;
    }
    let remaining_secs = (resets_at - now_unix_ms) / 1_000;
    if remaining_secs == 0 {
        return None;
    }
    let elapsed_secs = SEVEN_DAY_WINDOW_SECS
        .saturating_sub(remaining_secs)
        .min(SEVEN_DAY_WINDOW_SECS);
    if elapsed_secs < MIN_PACE_ELAPSED_SECS {
        return None;
    }
    let expected = (elapsed_secs as f64 / SEVEN_DAY_WINDOW_SECS as f64) * 100.0;
    let delta = (expected - f64::from(seven_day_used_pct.min(100)))
        .round()
        .clamp(-100.0, 100.0) as i16;
    Some(delta)
}

/// Formats a future reset timestamp as a compact Monitor subtitle (`"reset 2h 14m"`, `"reset 4d 11h"`).
#[must_use]
pub fn format_reset_countdown(resets_at_unix_ms: u64, now_unix_ms: u64) -> Option<String> {
    if resets_at_unix_ms <= now_unix_ms {
        return None;
    }
    let rem_secs = (resets_at_unix_ms - now_unix_ms) / 1_000;
    if rem_secs < 60 {
        Some(format!("reset {rem_secs}s"))
    } else if rem_secs < 3_600 {
        Some(format!("reset {}m", rem_secs / 60))
    } else if rem_secs < 86_400 {
        let h = rem_secs / 3_600;
        let m = (rem_secs % 3_600) / 60;
        Some(format!("reset {h}h {m}m"))
    } else {
        let d = rem_secs / 86_400;
        let h = (rem_secs % 86_400) / 3_600;
        Some(format!("reset {d}d {h}h"))
    }
}

/// Parses an RFC3339 UTC/offset timestamp into Unix epoch milliseconds (zero dependencies).
#[must_use]
pub fn parse_rfc3339_unix_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || !matches!(bytes.get(10), Some(b'T' | b't' | b' '))
        || bytes.get(13) != Some(&b':')
        || bytes.get(16) != Some(&b':')
    {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    let minute: u32 = s.get(14..16)?.parse().ok()?;
    let second: u32 = s.get(17..19)?.parse().ok()?;
    if year < 1970
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let rest = s.get(19..)?;
    let (frac_ms, tz_str) = if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            return None;
        }
        let frac_digits = after_dot.get(..digits_len)?;
        let ms = match frac_digits.len() {
            1 => frac_digits.parse::<u64>().ok()?.checked_mul(100)?,
            2 => frac_digits.parse::<u64>().ok()?.checked_mul(10)?,
            _ => frac_digits.get(..3)?.parse::<u64>().ok()?,
        };
        (ms, after_dot.get(digits_len..)?)
    } else {
        (0u64, rest)
    };

    let tz_offset_secs: i64 = if tz_str.eq_ignore_ascii_case("Z") {
        0
    } else {
        let sign = match tz_str.as_bytes().first() {
            Some(b'+') => 1i64,
            Some(b'-') => -1i64,
            _ => return None,
        };
        let tz_body = tz_str.get(1..)?;
        if tz_body.len() != 5 || tz_body.as_bytes().get(2) != Some(&b':') {
            return None;
        }
        let tz_h: i64 = tz_body.get(0..2)?.parse().ok()?;
        let tz_m: i64 = tz_body.get(3..5)?.parse().ok()?;
        if tz_h > 23 || tz_m > 59 {
            return None;
        }
        sign.checked_mul(tz_h.checked_mul(3600)?.checked_add(tz_m.checked_mul(60)?)?)?
    };

    let days = days_from_civil(year, month, day)?;
    let secs_utc = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour).checked_mul(3_600)?)?
        .checked_add(i64::from(minute).checked_mul(60)?)?
        .checked_add(i64::from(second.min(59)))?
        .checked_sub(tz_offset_secs)?;
    if secs_utc < 0 {
        return None;
    }
    u64::try_from(secs_utc)
        .ok()?
        .checked_mul(1_000)?
        .checked_add(frac_ms)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let y = if month <= 2 {
        year.checked_sub(1)?
    } else {
        year
    };
    let era = if y >= 0 { y } else { y.checked_sub(399)? } / 400;
    let yoe = y.checked_sub(era.checked_mul(400)?)?;
    let m_adj = if month > 2 {
        i64::from(month - 3)
    } else {
        i64::from(month + 9)
    };
    let doy = (153 * m_adj + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}

/// Returns the canonical context-window token capacity for a model identifier.
#[must_use]
pub fn model_context_window_tokens(model: &str) -> Option<u64> {
    let m = model.trim().to_ascii_lowercase();
    if m.is_empty() {
        return None;
    }
    if m.starts_with("gemini-4-neon") || m.starts_with("gemini-4-hydrogen") {
        return Some(524_288);
    }
    if m.starts_with("gemini-4-argon")
        || m.starts_with("gemini-2.5")
        || m.starts_with("gemini-2.0")
        || m.starts_with("gemini-3")
        || m.starts_with("gemini-1.5")
        || m.starts_with("gemini-")
    {
        return Some(1_048_576);
    }
    if m.starts_with("claude-") {
        if m.contains("1m") {
            return Some(1_000_000);
        }
        return Some(200_000);
    }
    if m.starts_with("gpt-4.1") {
        return Some(1_048_576);
    }
    if m.starts_with("gpt-4o") {
        return Some(128_000);
    }
    if m.starts_with("gpt-5") || m.starts_with("codex-") || m.starts_with("o3") || m.starts_with("o4") {
        return Some(272_000);
    }
    None
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_six_profiles_detect_direct_and_wrapped_runners() {
        // 1. agy (split cleanly from gemini)
        let agy = detect_agent_profile("agy", &["--resume".into(), "abc".into()], None);
        assert_eq!(agy.id(), "agy");
        assert!(agy.capabilities().supports_5h_pace);
        assert!(agy.capabilities().supports_7d_pace);
        assert_eq!(agy.capabilities().artifact_storage, ArtifactStorageKind::BrainDir);

        // 2. gemini (dedicated profile + node/npx unwrap)
        let gemini = detect_agent_profile("gemini", &[], None);
        assert_eq!(gemini.id(), "gemini");
        assert!(!gemini.capabilities().supports_5h_pace);
        assert!(!gemini.capabilities().supports_7d_pace);
        let gemini_node = detect_agent_profile(
            "node",
            &["/usr/local/lib/node_modules/@google/gemini-cli/dist/index.js".into()],
            Some("node"),
        );
        assert_eq!(gemini_node.id(), "gemini");
        let gemini_npx = detect_agent_profile("npx", &["-y".into(), "@google/gemini-cli".into()], None);
        assert_eq!(gemini_npx.id(), "gemini");

        // 3. claude
        let claude = detect_agent_profile("/usr/local/bin/claude", &["--resume".into()], None);
        assert_eq!(claude.id(), "claude");
        assert_eq!(claude.capabilities().auth_switch_tier, AuthSwitchTier::Tier2Handoff);

        // 4. codex (reconciled Tier3Handoff)
        let codex = detect_agent_profile("codex", &[], None);
        assert_eq!(codex.id(), "codex");
        assert_eq!(codex.capabilities().auth_switch_tier, AuthSwitchTier::Tier3Handoff);
        assert_eq!(AuthSwitchTier::default_for_provider("codex"), AuthSwitchTier::Tier3Handoff);

        // 5. opencode (direct, platform binary, bunx, bun run, pnpm dlx)
        assert_eq!(detect_agent_profile("opencode-darwin-arm64", &[], None).id(), "opencode");
        assert_eq!(detect_agent_profile("bunx", &["opencode-ai".into()], None).id(), "opencode");
        assert_eq!(detect_agent_profile("bun", &["run".into(), "opencode".into()], None).id(), "opencode");
        assert_eq!(detect_agent_profile("pnpm", &["dlx".into(), "opencode-ai".into()], None).id(), "opencode");
        assert!(!OpenCodeProfile.capabilities().supports_5h_pace);

        // 6. aider (direct, python3.12 -m aider, uvx, uv run, pipx run)
        assert_eq!(detect_agent_profile("aider", &[], None).id(), "aider");
        assert_eq!(
            detect_agent_profile("python3.12", &["-m".into(), "aider".into()], None).id(),
            "aider"
        );
        assert_eq!(detect_agent_profile("uvx", &["aider-chat".into()], None).id(), "aider");
        assert_eq!(detect_agent_profile("uv", &["run".into(), "aider".into()], None).id(), "aider");
        assert_eq!(detect_agent_profile("pipx", &["run".into(), "aider-chat".into()], None).id(), "aider");
        assert!(!AiderProfile.capabilities().supports_5h_pace);

        // Non-wrapper commands must never false-positive.
        assert_eq!(detect_agent_profile("/bin/echo", &["claude".into()], None).id(), "generic_shell");
        assert_eq!(detect_agent_profile("python3", &["-c".into(), "print('aider')".into()], None).id(), "generic_shell");
        assert_eq!(detect_agent_profile("node", &["/app/server.js".into()], None).id(), "generic_shell");
    }

    #[test]
    fn compute_pace_delta_pct_matches_canonical_7d_even_burn_and_guards_edge_cases() {
        let now_ms: u64 = 1_800_000_000_000;
        // Midpoint of 7d window (3.5 days remaining = 50% elapsed).
        let mid_reset = now_ms + (SEVEN_DAY_WINDOW_SECS / 2) * 1_000;
        assert_eq!(compute_pace_delta_pct(36, Some(mid_reset), now_ms), Some(14));
        assert_eq!(compute_pace_delta_pct(58, Some(mid_reset), now_ms), Some(-8));
        assert_eq!(compute_pace_delta_pct(50, Some(mid_reset), now_ms), Some(0));

        // Guard: elapsed < 2% (e.g., 1% elapsed -> 99% remaining) => None.
        let just_reset = now_ms + (SEVEN_DAY_WINDOW_SECS - 5_000) * 1_000;
        assert_eq!(compute_pace_delta_pct(1, Some(just_reset), now_ms), None);

        // Guard: missing or expired reset_at => None.
        assert_eq!(compute_pace_delta_pct(20, None, now_ms), None);
        assert_eq!(compute_pace_delta_pct(20, Some(now_ms), now_ms), None);
        assert_eq!(compute_pace_delta_pct(20, Some(now_ms - 1_000), now_ms), None);
    }

    #[test]
    fn normalize_agent_slug_folds_builtin_aliases_and_preserves_open_slugs() {
        assert_eq!(normalize_agent_slug("antigravity"), "agy");
        assert_eq!(normalize_agent_slug("  ANTIGRAVITY-CLI "), "agy");
        assert_eq!(normalize_agent_slug("opencode-cli"), "opencode");
        assert_eq!(normalize_agent_slug("open_code"), "opencode");
        assert_eq!(normalize_agent_slug("opencode-darwin-arm64"), "opencode");
        assert_eq!(normalize_agent_slug("claude-code"), "claude");
        assert_eq!(normalize_agent_slug("codex-cli"), "codex");
        assert_eq!(normalize_agent_slug("gemini-cli"), "gemini");
        assert_eq!(normalize_agent_slug("aider-chat"), "aider");
        assert_eq!(normalize_agent_slug("kimi-cli"), "kimi");
        assert_eq!(normalize_agent_slug("grok-cli"), "grok");
        assert_eq!(normalize_agent_slug("generic_shell"), "shell");
        assert_eq!(normalize_agent_slug("shell"), "shell");

        // Open slugs pass through verbatim.
        assert_eq!(normalize_agent_slug("pi"), "pi");
        assert_eq!(normalize_agent_slug("Pi"), "pi");
        assert_eq!(normalize_agent_slug("my-custom_agent-2"), "my-custom_agent-2");
        assert_eq!(normalize_agent_slug("print"), "print");

        // Empty or unsafe inputs fall back cleanly to "shell".
        assert_eq!(normalize_agent_slug(""), "shell");
        assert_eq!(normalize_agent_slug("   "), "shell");
        assert_eq!(normalize_agent_slug("../evil"), "shell");
        assert_eq!(normalize_agent_slug("bad agent"), "shell");
        assert_eq!(normalize_agent_slug("-bad"), "shell");
        assert_eq!(normalize_agent_slug(&"x".repeat(65)), "shell");
    }

    #[test]
    fn auth_switch_tier_serde_roundtrip_alias_and_kimi_grok_tier3_alignment()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::str::FromStr;

        assert_eq!(serde_json::to_string(&AuthSwitchTier::Tier1Instant)?, "\"tier1_instant\"");
        assert_eq!(serde_json::to_string(&AuthSwitchTier::Tier2Handoff)?, "\"tier2_handoff\"");
        assert_eq!(serde_json::to_string(&AuthSwitchTier::Tier3Handoff)?, "\"tier3_handoff\"");

        assert_eq!(
            serde_json::from_str::<AuthSwitchTier>("\"tier1_instant\"")?,
            AuthSwitchTier::Tier1Instant
        );
        assert_eq!(
            serde_json::from_str::<AuthSwitchTier>("\"tier2_handoff\"")?,
            AuthSwitchTier::Tier2Handoff
        );
        assert_eq!(
            serde_json::from_str::<AuthSwitchTier>("\"tier2_resume\"")?,
            AuthSwitchTier::Tier2Handoff
        );
        assert_eq!(
            serde_json::from_str::<AuthSwitchTier>("\"tier3_handoff\"")?,
            AuthSwitchTier::Tier3Handoff
        );

        assert_eq!(AuthSwitchTier::from_str("tier1_instant")?, AuthSwitchTier::Tier1Instant);
        assert_eq!(AuthSwitchTier::from_str("tier2_handoff")?, AuthSwitchTier::Tier2Handoff);
        assert_eq!(AuthSwitchTier::from_str("tier2_resume")?, AuthSwitchTier::Tier2Handoff);
        assert_eq!(AuthSwitchTier::from_str("tier3_handoff")?, AuthSwitchTier::Tier3Handoff);
        assert!(AuthSwitchTier::from_str("tier4_unknown").is_err());

        assert_eq!(AuthSwitchTier::Tier1Instant.tier_number(), 1);
        assert_eq!(AuthSwitchTier::Tier2Handoff.tier_number(), 2);
        assert_eq!(AuthSwitchTier::Tier3Handoff.tier_number(), 3);
        assert!(!AuthSwitchTier::Tier1Instant.requires_handoff());
        assert!(AuthSwitchTier::Tier2Handoff.requires_handoff());
        assert!(AuthSwitchTier::Tier3Handoff.requires_handoff());

        assert_eq!(KimiProfile.capabilities().auth_switch_tier, AuthSwitchTier::Tier3Handoff);
        assert_eq!(GrokProfile.capabilities().auth_switch_tier, AuthSwitchTier::Tier3Handoff);
        assert_eq!(AuthSwitchTier::default_for_provider("kimi"), AuthSwitchTier::Tier3Handoff);
        assert_eq!(AuthSwitchTier::default_for_provider("kimi-cli"), AuthSwitchTier::Tier3Handoff);
        assert_eq!(AuthSwitchTier::default_for_provider("grok"), AuthSwitchTier::Tier3Handoff);
        assert_eq!(AuthSwitchTier::default_for_provider("grok-cli"), AuthSwitchTier::Tier3Handoff);
        assert_eq!(AuthSwitchTier::default_for_provider("codex"), AuthSwitchTier::Tier3Handoff);
        assert_eq!(AuthSwitchTier::default_for_provider("agy"), AuthSwitchTier::Tier2Handoff);
        assert_eq!(AuthSwitchTier::default_for_provider("gemini"), AuthSwitchTier::Tier2Handoff);
        assert_eq!(AuthSwitchTier::default_for_provider("claude"), AuthSwitchTier::Tier2Handoff);
        assert_eq!(AuthSwitchTier::default_for_provider("gh"), AuthSwitchTier::Tier1Instant);
        assert_eq!(AuthSwitchTier::default_for_provider("aws"), AuthSwitchTier::Tier1Instant);
        assert_eq!(AuthSwitchTier::default_for_provider("tailscale"), AuthSwitchTier::Tier1Instant);
        Ok(())
    }

}
