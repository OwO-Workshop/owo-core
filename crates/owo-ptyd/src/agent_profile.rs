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

/// Activity signal inferred from visible terminal lines for anti-flicker `working`/`idle` tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentActivitySignal {
    /// Active spinner, thinking/working/streaming status, or interrupt hint is visible.
    Busy,
    /// Clear idle shell or agent input prompt is visible with no active busy indicator.
    IdlePrompt,
    /// Neither definitively busy nor at an idle prompt.
    Neutral,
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

    /// Extracts a live context-window usage percentage (`0..=100`) from agent output or
    /// terminal status text. Returns `None` when no real reading is present (Pillar 6).
    fn parse_ctx_pct(&self, text: &str) -> Option<u8> {
        parse_ctx_pct_for_profile(self.id(), text)
    }

    /// Classifies visible terminal lines into [`AgentActivitySignal`] for anti-flicker
    /// `working` / `idle` hysteresis.
    fn detect_busy_state(&self, lines: &[&str]) -> AgentActivitySignal {
        detect_busy_state_for_profile(self.id(), lines)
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

/// Strips ANSI CSI/OSC/DCS/ESC sequences and normalizes carriage returns for text parsing.
#[must_use]
pub fn strip_ansi_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => skip_ansi_escape(&mut chars),
            '\r' => out.push('\n'),
            '\t' => out.push(' '),
            c if c < ' ' && c != '\n' => {}
            c => out.push(c),
        }
    }
    out
}

fn strip_ansi_single_line(input: &str) -> String {
    let mut best = String::new();
    let mut current = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => skip_ansi_escape(&mut chars),
            '\r' => {
                if !current.trim().is_empty() {
                    best = std::mem::take(&mut current);
                } else {
                    current.clear();
                }
            }
            '\t' => current.push(' '),
            c if c < ' ' => {}
            c => current.push(c),
        }
    }
    if !current.trim().is_empty() || best.is_empty() {
        current
    } else {
        best
    }
}

fn skip_ansi_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let Some(&next) = chars.peek() else {
        return;
    };
    match next {
        '[' => {
            let _ = chars.next();
            for c in chars.by_ref() {
                if ('\x40'..='\x7e').contains(&c) {
                    break;
                }
            }
        }
        ']' => {
            let _ = chars.next();
            while let Some(c) = chars.next() {
                if c == '\x07' {
                    break;
                }
                if c == '\x1b' && chars.peek() == Some(&'\\') {
                    let _ = chars.next();
                    break;
                }
            }
        }
        'P' | 'X' | '^' | '_' => {
            let _ = chars.next();
            while let Some(c) = chars.next() {
                if c == '\x1b' && chars.peek() == Some(&'\\') {
                    let _ = chars.next();
                    break;
                }
            }
        }
        '(' | ')' | '*' | '+' => {
            let _ = chars.next();
            let _ = chars.next();
        }
        _ => {
            let _ = chars.next();
        }
    }
}

fn canonical_profile_id(profile_id: &str) -> &'static str {
    match profile_id.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" => "claude",
        "codex" | "codex-cli" => "codex",
        "agy" | "antigravity" | "gemini" | "gemini-cli" => "agy",
        "kimi" | "kimi-cli" => "kimi",
        "grok" | "grok-cli" => "grok",
        _ => "generic_shell",
    }
}

/// Parses a live context-window usage percentage (`0..=100`) from raw or ANSI-stripped
/// agent TUI status/footer/output text for `profile_id`.
///
/// Strictly Pillar 6 truthful: returns `None` whenever no real context reading is present.
#[must_use]
pub fn parse_ctx_pct_for_profile(profile_id: &str, text: &str) -> Option<u8> {
    let canonical = canonical_profile_id(profile_id);
    let clean = strip_ansi_text(text);
    for line in clean.lines().rev() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(pct) = parse_ctx_pct_from_line(canonical, line) {
            return Some(pct);
        }
    }
    None
}

fn parse_ctx_pct_from_line(canonical_profile: &str, line: &str) -> Option<u8> {
    for (pct_idx, _) in line.rmatch_indices('%') {
        if let Some(v) = parse_pct_at(canonical_profile, line, pct_idx) {
            return Some(v);
        }
    }
    for (slash_idx, _) in line.rmatch_indices('/') {
        if let Some(v) = parse_token_ratio_at(line, slash_idx) {
            return Some(v);
        }
    }
    None
}

fn parse_pct_at(canonical_profile: &str, line: &str, pct_idx: usize) -> Option<u8> {
    let before = line.get(..pct_idx)?;
    let after = line.get(pct_idx.checked_add(1)?..)?;
    let bytes = before.as_bytes();
    let mut num_start = bytes.len();
    let mut dot_count = 0usize;
    while num_start > 0 {
        let b = bytes[num_start - 1];
        if b.is_ascii_digit() {
            num_start -= 1;
        } else if b == b'.' && dot_count == 0 {
            dot_count += 1;
            num_start -= 1;
        } else {
            break;
        }
    }
    if num_start == bytes.len() {
        return None;
    }
    let prefix = before.get(..num_start)?;
    if let Some(prev) = prefix.chars().next_back() {
        if prev.is_alphanumeric() || matches!(prev, '_' | '.' | '/') {
            return None;
        }
    }
    let num_str = before.get(num_start..)?;
    if !num_str.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let val: f64 = num_str.parse().ok()?;
    if !val.is_finite() || !(0.0..=100.0).contains(&val) {
        return None;
    }
    let rounded = val.round().clamp(0.0, 100.0) as u8;

    let before_words = segment_words_before(prefix);
    let after_words = segment_words_after(after);

    let a0 = after_words.first().map(String::as_str);
    let a1 = after_words.get(1).map(String::as_str);
    let a2 = after_words.get(2).map(String::as_str);

    // 1. Explicit `<n>% [of] context/ctx [window] left/remaining` -> invert (100 - left).
    let after_explicit_ctx_left = matches!(
        (a0, a1, a2),
        (Some("context" | "ctx"), Some("left" | "remaining"), _)
            | (
                Some("of"),
                Some("context" | "ctx"),
                Some("left" | "remaining")
            )
            | (
                Some("context" | "ctx"),
                Some("window"),
                Some("left" | "remaining")
            )
    );
    if after_explicit_ctx_left {
        return Some(100u8.saturating_sub(rounded));
    }

    // 2. `<n>% left` / `<n>% remaining` -> invert unless tied to an excluded non-context metric.
    if matches!(a0, Some("left" | "remaining")) {
        let mentions_ctx = before_words
            .iter()
            .any(|w| matches!(w.as_str(), "ctx" | "context"));
        if mentions_ctx || !before_words.iter().any(|w| is_excluded_metric_word(w)) {
            return Some(100u8.saturating_sub(rounded));
        }
        return None;
    }

    // 3. Direct `<n>% ctx` / `<n>% context` / `<n>% of context`.
    let after_explicit_ctx_used = matches!(
        (a0, a1),
        (Some("ctx" | "context"), _) | (Some("of"), Some("ctx" | "context"))
    );
    if after_explicit_ctx_used {
        return Some(rounded);
    }

    // 4. Prefixed label (`ctx: 42%`, `context window: 42%`, `context left until auto-compact: 18%`).
    if let Some(last_ctx_idx) = before_words
        .iter()
        .rposition(|w| matches!(w.as_str(), "ctx" | "context"))
    {
        let tail = &before_words[last_ctx_idx..];
        if tail.len() <= 5
            && !tail
                .iter()
                .skip(1)
                .any(|w| is_excluded_metric_word(w.as_str()))
        {
            if tail
                .iter()
                .any(|w| matches!(w.as_str(), "left" | "remaining"))
            {
                return Some(100u8.saturating_sub(rounded));
            }
            if is_ctx_used_tail(tail) {
                return Some(rounded);
            }
        }
    }

    // 5. Claude Code auto-compact countdown (`auto-compact: 18%`).
    if before_words
        .iter()
        .any(|w| matches!(w.as_str(), "auto-compact" | "autocompact"))
        || (canonical_profile == "claude"
            && before_words.len() >= 2
            && before_words[before_words.len() - 2] == "auto"
            && before_words[before_words.len() - 1] == "compact")
    {
        return Some(100u8.saturating_sub(rounded));
    }

    None
}

fn is_ctx_used_tail(tail: &[String]) -> bool {
    let words: Vec<&str> = tail.iter().map(String::as_str).collect();
    matches!(
        words.as_slice(),
        ["ctx" | "context"]
            | ["ctx" | "context", "used" | "usage" | "window"]
            | ["ctx" | "context", "window", "used" | "usage"]
    )
}

fn is_excluded_metric_word(word: &str) -> bool {
    matches!(
        word,
        "battery"
            | "disk"
            | "ssd"
            | "cpu"
            | "ram"
            | "mem"
            | "memory"
            | "download"
            | "downloading"
            | "upload"
            | "uploading"
            | "progress"
            | "storage"
            | "quota"
            | "5h"
            | "7d"
            | "rate"
            | "limit"
            | "credits"
            | "budget"
            | "time"
            | "charge"
            | "transfer"
    )
}

fn segment_words_before(prefix: &str) -> Vec<String> {
    let seg = prefix
        .rsplit(['|', '·', '•', ';', ',', '(', '['])
        .next()
        .unwrap_or(prefix);
    let mut words = extract_words(seg);
    if words.len() > 6 {
        let start = words.len() - 6;
        words.drain(..start);
    }
    words
}

fn segment_words_after(suffix: &str) -> Vec<String> {
    let seg = suffix
        .split(['|', '·', '•', ';', ',', ')', ']'])
        .next()
        .unwrap_or(suffix);
    let mut words = extract_words(seg);
    words.truncate(4);
    words
}

fn extract_words(segment: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in segment.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            let trimmed = cur.trim_matches('-');
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
            cur.clear();
        }
    }
    if !cur.is_empty() {
        let trimmed = cur.trim_matches('-');
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn parse_token_ratio_at(line: &str, slash_idx: usize) -> Option<u8> {
    let before = line.get(..slash_idx)?;
    let after = line.get(slash_idx.checked_add(1)?..)?;
    if before.ends_with('/') || after.starts_with('/') {
        return None;
    }

    let left = before.trim_end_matches(' ');
    let (num_body, num_scale) = match left.chars().next_back() {
        Some('k' | 'K') => (left.get(..left.len() - 1)?, 1_000.0_f64),
        Some('m' | 'M') => (left.get(..left.len() - 1)?, 1_000_000.0_f64),
        Some(_) => (left, 1.0_f64),
        None => return None,
    };

    let num_bytes = num_body.as_bytes();
    let mut num_start = num_bytes.len();
    let mut num_dots = 0usize;
    while num_start > 0 {
        let b = num_bytes[num_start - 1];
        if b.is_ascii_digit() || b == b',' {
            num_start -= 1;
        } else if b == b'.' && num_dots == 0 {
            num_dots += 1;
            num_start -= 1;
        } else {
            break;
        }
    }
    let num_str = num_body.get(num_start..)?;
    if !num_str.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let num_prefix = num_body.get(..num_start)?;
    if let Some(prev) = num_prefix.chars().next_back() {
        if !(prev.is_whitespace() || matches!(prev, '(' | '[' | ':' | '=' | '·' | '•' | '|' | ','))
        {
            return None;
        }
    }

    let right = after.trim_start_matches(' ');
    let right_bytes = right.as_bytes();
    let mut den_num_end = 0usize;
    let mut den_dots = 0usize;
    while den_num_end < right_bytes.len() {
        let b = right_bytes[den_num_end];
        if b.is_ascii_digit() || b == b',' {
            den_num_end += 1;
        } else if b == b'.' && den_dots == 0 {
            den_dots += 1;
            den_num_end += 1;
        } else {
            break;
        }
    }
    let den_str = right.get(..den_num_end)?;
    if !den_str.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let rem = right.get(den_num_end..)?;
    let (den_scale, den_has_unit, after_den) = match rem.chars().next() {
        Some('k' | 'K') => (1_000.0_f64, true, rem.get(1..)?),
        Some('m' | 'M') => (1_000_000.0_f64, true, rem.get(1..)?),
        _ => (1.0_f64, false, rem),
    };
    if let Some(next_ch) = after_den.chars().next() {
        let ok_boundary = next_ch.is_whitespace()
            || matches!(next_ch, ')' | ']' | ',' | ';' | '|' | '·' | '•')
            || (next_ch == '.'
                && after_den
                    .get(1..)
                    .is_none_or(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace)));
        if !ok_boundary {
            return None;
        }
    }

    let num_val: f64 = num_str.replace(',', "").parse().ok()?;
    let den_val: f64 = den_str.replace(',', "").parse().ok()?;
    let num_scaled = num_val * num_scale;
    let den_scaled = den_val * den_scale;
    if !num_scaled.is_finite()
        || !den_scaled.is_finite()
        || num_scaled < 0.0
        || den_scaled <= 0.0
    {
        return None;
    }

    if den_scaled < 1_000.0 {
        return None;
    }
    if !den_has_unit && !line_has_token_or_ctx_hint(line) {
        return None;
    }
    let before_words = segment_words_before(num_prefix);
    if before_words
        .iter()
        .any(|w| is_excluded_metric_word(w.as_str()))
    {
        return None;
    }

    let pct = ((num_scaled / den_scaled) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u8;
    Some(pct)
}

fn line_has_token_or_ctx_hint(line: &str) -> bool {
    extract_words(line)
        .iter()
        .any(|w| matches!(w.as_str(), "token" | "tokens" | "tok" | "ctx" | "context"))
}

/// Classifies visible terminal lines into [`AgentActivitySignal`] (`Busy`, `IdlePrompt`, or
/// `Neutral`) for `profile_id`.
#[must_use]
pub fn detect_busy_state_for_profile(profile_id: &str, lines: &[&str]) -> AgentActivitySignal {
    let _canonical = canonical_profile_id(profile_id);
    let cleaned: Vec<String> = lines
        .iter()
        .map(|l| strip_ansi_single_line(l))
        .filter(|l| !l.trim().is_empty())
        .collect();
    if cleaned.is_empty() {
        return AgentActivitySignal::Neutral;
    }

    let bottom_start = cleaned.len().saturating_sub(12);
    let active_window = &cleaned[bottom_start..];

    // 1. Unambiguous active Braille spinners or interrupt/cancel footer hints win over everything.
    for line in active_window {
        if has_braille_spinner(line) || has_interrupt_hint(line) {
            return AgentActivitySignal::Busy;
        }
    }

    // 2. If the very last non-empty line is a shell prompt, prior printed lines are completed output.
    let last_line = &cleaned[cleaned.len() - 1];
    if is_shell_prompt_line(last_line) {
        return AgentActivitySignal::IdlePrompt;
    }

    // 3. Active status-line verbs in the bottom 6 non-empty lines (`Thinking`, `Working`, etc.).
    let status_start = cleaned.len().saturating_sub(6);
    for line in &cleaned[status_start..] {
        if is_busy_status_line(line) {
            return AgentActivitySignal::Busy;
        }
    }

    // 4. Bare idle prompt on the bottom line or immediately above a TUI footer/border.
    if is_bare_idle_prompt(last_line) {
        return AgentActivitySignal::IdlePrompt;
    }
    if cleaned.len() >= 2 && is_tui_footer_or_divider(last_line) {
        let above = &cleaned[cleaned.len() - 2];
        if is_bare_idle_prompt(above)
            || (cleaned.len() >= 3
                && is_tui_footer_or_divider(above)
                && is_bare_idle_prompt(&cleaned[cleaned.len() - 3]))
        {
            return AgentActivitySignal::IdlePrompt;
        }
    }

    AgentActivitySignal::Neutral
}

fn has_braille_spinner(line: &str) -> bool {
    line.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
}

fn has_interrupt_hint(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("esc to interrupt")
        || lower.contains("esc to cancel")
        || lower.contains("ctrl+c to interrupt")
        || lower.contains("ctrl+c to cancel")
        || lower.contains("press esc to cancel")
}

fn is_busy_status_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut had_glyph = false;
    let mut rest = trimmed;
    while let Some(first) = rest.chars().next() {
        if matches!(
            first,
            '●' | '•'
                | '◦'
                | '▸'
                | '▹'
                | '⚡'
                | '✦'
                | '✧'
                | '✳'
                | '✻'
                | '✽'
                | '✢'
                | '✶'
                | '◐'
                | '◓'
                | '◑'
                | '◒'
                | '⏳'
                | '🔄'
        ) {
            had_glyph = true;
            rest = rest[first.len_utf8()..].trim_start();
        } else {
            break;
        }
    }
    let lower = rest.to_ascii_lowercase();
    for verb in [
        "thinking",
        "working",
        "streaming",
        "searching",
        "editing",
        "executing",
        "generating",
        "compacting",
        "reasoning",
        "analyzing",
    ] {
        if let Some(after) = lower.strip_prefix(verb) {
            if after.is_empty()
                || after.starts_with([' ', '.', '…', ':', '(', '·', '-', '!'])
            {
                return true;
            }
        }
    }
    if let Some(after) = lower.strip_prefix("running") {
        if had_glyph
            || after.is_empty()
            || after.starts_with("...")
            || after.starts_with(['…', ':', '('])
            || after.starts_with(" tool")
            || after.starts_with(" command")
            || after.starts_with(" bash")
            || after.starts_with(" shell")
            || after.starts_with(" agent")
        {
            return true;
        }
    }
    false
}

fn is_shell_prompt_line(line: &str) -> bool {
    let trimmed_end = line.trim_end();
    let trimmed = trimmed_end.trim_start();
    if trimmed.is_empty() || trimmed.len() > 120 {
        return false;
    }
    if matches!(trimmed, "$" | "%" | "#" | "➜" | "λ") {
        return true;
    }
    if trimmed_end.ends_with(" $")
        || trimmed_end.ends_with(" ➜")
        || trimmed_end.ends_with(" λ")
        || trimmed_end.ends_with(":~$")
        || trimmed_end.ends_with(":/$")
        || trimmed_end.ends_with(")$")
        || trimmed_end.ends_with("]$")
    {
        return true;
    }
    if let Some(before_pct) = trimmed_end.strip_suffix('%') {
        if before_pct.ends_with(' ') {
            return true;
        }
        if line.ends_with("% ") {
            if let Some(prev) = before_pct.chars().next_back() {
                if !prev.is_ascii_digit() {
                    return true;
                }
            }
        }
    }
    false
}

fn is_bare_idle_prompt(line: &str) -> bool {
    if is_shell_prompt_line(line) {
        return true;
    }
    let trimmed_end = line.trim_end();
    let trimmed = trimmed_end.trim_start();
    if trimmed.is_empty() || trimmed.len() > 120 {
        return false;
    }
    let inner = trimmed
        .trim_matches(|c| matches!(c, '│' | '┃'))
        .trim();
    matches!(inner, ">" | "❯" | "›")
        || trimmed_end.ends_with(" ❯")
        || trimmed_end.ends_with(" ›")
}

fn is_tui_footer_or_divider(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed
        .chars()
        .all(|c| matches!(c, '─' | '━' | '═' | '-' | '_' | ' ' | '╭' | '╮' | '╰' | '╯' | '│'))
    {
        return true;
    }
    parse_ctx_pct_from_line("generic_shell", trimmed).is_some()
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

    #[test]
    fn parse_ctx_pct_extracts_provider_percentages_left_inversion_and_token_ratios() {
        let agy = AgyProfile;
        let claude = ClaudeProfile;
        let codex = CodexProfile;
        let kimi = KimiProfile;
        let grok = GrokProfile;
        let generic = GenericShellProfile;

        // Direct percentage patterns (used).
        assert_eq!(agy.parse_ctx_pct("42% ctx"), Some(42));
        assert_eq!(agy.parse_ctx_pct("ctx: 42%"), Some(42));
        assert_eq!(agy.parse_ctx_pct("ctx 42%"), Some(42));
        assert_eq!(claude.parse_ctx_pct("context: 42%"), Some(42));
        assert_eq!(claude.parse_ctx_pct("Context: 42%"), Some(42));
        assert_eq!(codex.parse_ctx_pct("42% context"), Some(42));
        assert_eq!(kimi.parse_ctx_pct("42% of context"), Some(42));
        assert_eq!(grok.parse_ctx_pct("context window: 42%"), Some(42));
        assert_eq!(generic.parse_ctx_pct("ctx: 84.6%"), Some(85));
        assert_eq!(agy.parse_ctx_pct("0% ctx"), Some(0));
        assert_eq!(agy.parse_ctx_pct("100% ctx"), Some(100));

        // Remaining / left inversion (100 - left).
        assert_eq!(agy.parse_ctx_pct("42% left"), Some(58));
        assert_eq!(agy.parse_ctx_pct("42% remaining"), Some(58));
        assert_eq!(agy.parse_ctx_pct("gemini-2.5-pro (92% context left)"), Some(8));
        assert_eq!(
            claude.parse_ctx_pct("Context left until auto-compact: 18%"),
            Some(82)
        );
        assert_eq!(codex.parse_ctx_pct("gpt-5 · 73% context left"), Some(27));
        assert_eq!(codex.parse_ctx_pct("context left: 73%"), Some(27));
        assert_eq!(kimi.parse_ctx_pct("Context: 42% remaining"), Some(58));

        // Token ratios (with k/M suffixes, spaces, commas, rounding, clamping, zero-div guard).
        assert_eq!(agy.parse_ctx_pct("120k/200k"), Some(60));
        assert_eq!(claude.parse_ctx_pct("84.5k / 200k"), Some(42));
        assert_eq!(codex.parse_ctx_pct("120,000/200,000 tokens"), Some(60));
        assert_eq!(agy.parse_ctx_pct("45k/1M"), Some(5));
        assert_eq!(grok.parse_ctx_pct("0/200k"), Some(0));
        assert_eq!(kimi.parse_ctx_pct("250k/200k"), Some(100));
        assert_eq!(agy.parse_ctx_pct("120k/0k"), None);
        assert_eq!(agy.parse_ctx_pct("0/0 tokens"), None);

        // ANSI colored status bars + latest-line wins.
        assert_eq!(
            agy.parse_ctx_pct("\x1b[36mctx:\x1b[0m \x1b[1m42%\x1b[0m"),
            Some(42)
        );
        assert_eq!(
            claude.parse_ctx_pct("20% ctx\nstill working\nContext: 64%"),
            Some(64)
        );
        assert_eq!(
            codex.parse_ctx_pct("5h: 28% · 7d: 46% · ctx: 39%"),
            Some(39)
        );
        assert_eq!(
            codex.parse_ctx_pct("ctx: 39% · 5h: 28% · 7d: 46%"),
            Some(39)
        );
    }

    #[test]
    fn parse_ctx_pct_is_strictly_truthful_on_non_context_output() {
        for profile in builtin_agent_profiles() {
            assert_eq!(profile.parse_ctx_pct(""), None);
            assert_eq!(profile.parse_ctx_pct("$ ls -la\nREADME.md"), None);
            assert_eq!(profile.parse_ctx_pct("CPU 45% RAM 60% SSD 55%"), None);
            assert_eq!(profile.parse_ctx_pct("Downloading 50%"), None);
            assert_eq!(profile.parse_ctx_pct("battery 42% left"), None);
            assert_eq!(profile.parse_ctx_pct("5h: 28% left · 7d: 46% remaining"), None);
            assert_eq!(profile.parse_ctx_pct("test result: ok. 10/10"), None);
            assert_eq!(profile.parse_ctx_pct("date: 12/14/2026"), None);
            assert_eq!(profile.parse_ctx_pct("transfer 120kb/200kb"), None);
            assert_eq!(profile.parse_ctx_pct("https://example.com/120k/200k"), None);
            assert_eq!(profile.parse_ctx_pct("ctx: 150%"), None);
        }
    }

    #[test]
    fn detect_busy_state_distinguishes_active_spinners_idle_prompts_and_neutral_output() {
        let agy = AgyProfile;
        let claude = ClaudeProfile;
        let generic = GenericShellProfile;

        // Active spinners & thinking/interrupt hints win even above a TUI input prompt.
        assert_eq!(
            agy.detect_busy_state(&[
                "Reading shell.rs...",
                "⠋ Thinking... (12s · esc to interrupt)",
                "────────────────────────",
                "> ",
                "42% ctx · agy",
            ]),
            AgentActivitySignal::Busy
        );
        assert_eq!(
            claude.detect_busy_state(&["Working...", "Esc to cancel"]),
            AgentActivitySignal::Busy
        );
        assert_eq!(
            agy.detect_busy_state(&["Searching codebase..."]),
            AgentActivitySignal::Busy
        );
        assert_eq!(
            agy.detect_busy_state(&["Editing crates/owo-mux/src/runtime_bridge.rs"]),
            AgentActivitySignal::Busy
        );
        assert_eq!(
            agy.detect_busy_state(&["Executing tool"]),
            AgentActivitySignal::Busy
        );
        assert_eq!(
            agy.detect_busy_state(&["Streaming response..."]),
            AgentActivitySignal::Busy
        );
        assert_eq!(
            agy.detect_busy_state(&["● Running command..."]),
            AgentActivitySignal::Busy
        );

        // Idle prompts (bare shell or TUI prompt above footer with no spinner).
        assert_eq!(
            generic.detect_busy_state(&["cargo test", "test result: ok.", "user@mbp ~/repo $ "]),
            AgentActivitySignal::IdlePrompt
        );
        assert_eq!(
            generic.detect_busy_state(&["mbp% "]),
            AgentActivitySignal::IdlePrompt
        );
        assert_eq!(
            agy.detect_busy_state(&[
                "Done editing files.",
                "────────────────────────",
                "> ",
                "42% ctx · agy",
            ]),
            AgentActivitySignal::IdlePrompt
        );
        assert_eq!(
            claude.detect_busy_state(&["Finished.", "❯ ", "Context: 42%"]),
            AgentActivitySignal::IdlePrompt
        );
        assert_eq!(
            generic.detect_busy_state(&["Thinking about design", "user@mbp ~/repo $ "]),
            AgentActivitySignal::IdlePrompt
        );

        // Neutral output (plain logs, cargo test output, percentages, markdown quotes).
        assert_eq!(
            generic.detect_busy_state(&["cargo test", "running 42 tests"]),
            AgentActivitySignal::Neutral
        );
        assert_eq!(
            generic.detect_busy_state(&["CPU 45%", "RAM 60%"]),
            AgentActivitySignal::Neutral
        );
        assert_eq!(
            generic.detect_busy_state(&["> quoted markdown line"]),
            AgentActivitySignal::Neutral
        );
        assert_eq!(generic.detect_busy_state(&[]), AgentActivitySignal::Neutral);
    }
}
