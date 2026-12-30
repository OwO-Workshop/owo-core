//! Shared helper prompt and agent argument conventions. Process ownership belongs to ptyd.
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agent_registry::AgentManifest;
use crate::logging::redact_text;

/// Safe workspace intent action returned by `owo-buddyd` `buddy.ask` and executed by `owo-mux`
/// (single canonical wire type shared across crates so schemas cannot drift).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkspaceAction {
    SetBiome { biome: String },
    SetMode { mode: String },
    SelectBuddy { buddy_id: String },
    Care { action: String },
    OpenSettings,
    ShowTickets,
    ShowArtifacts,
    NewSession,
    LaunchComponent { service_id: String },
    UpsertTile {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        setup_commands: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<String>,
        #[serde(default)]
        set_as_default: bool,
    },
    SetDefaultTile { tile_id: String },
}

/// Returns `true` when `raw_query` (e.g. `"owo-speak"`, `"owo speak"`, `"speak"`, `"OwO Speak"`)
/// matches a discovered component's `service_id` or `display_name` case-insensitively.
#[must_use]
pub fn matches_component_query(raw_query: &str, service_id: &str, display_name: &str) -> bool {
    let query = raw_query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return false;
    }
    let stripped = query
        .strip_prefix("owo-")
        .or_else(|| query.strip_prefix("owo "))
        .unwrap_or(&query)
        .trim();
    let sid = service_id.trim().to_ascii_lowercase();
    if sid.is_empty() {
        return false;
    }
    if query == sid || stripped == sid {
        return true;
    }
    let dname = display_name.trim().to_ascii_lowercase();
    if dname.is_empty() {
        return false;
    }
    let dname_slug = dname.replace(' ', "-");
    query == dname
        || query == dname_slug
        || (!stripped.is_empty() && (stripped == dname || stripped == dname_slug))
}
/// Queued non-blocking natural-language prompt from Master OwO Helper (`OwO-Workshop/owo-core-v2#189`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperAgentRequest {
    pub request_id: u64,
    pub prompt: String,
    pub cwd: PathBuf,
    pub workspace_summary: String,
}

/// Wire transport used by `owo-ptyd` to drive a [`HelperAgentKind`] backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperTransport {
    /// One-shot non-interactive CLI reading plain-text stdout.
    PlainTextCli,
    /// Per-turn `pi --mode rpc --no-session` LF-delimited JSONL RPC over stdin/stdout.
    PiRpc,
}

/// Supported local agent backends for Master OwO Helper (`OwO-Workshop/owo-core-v2#189`, `#213`, `#472`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperAgentKind {
    Buddy,
    Agy,
    Claude,
    Codex,
    Pi,
}

impl HelperAgentKind {
    /// Auto-detection priority order for external helper CLIs on the PTY host.
    pub const CLI_AUTO_ORDER: [Self; 4] = [Self::Agy, Self::Claude, Self::Codex, Self::Pi];

    /// Canonical executable or service name (`buddy` routes via `owod.sock` `buddy.ask`).
    #[must_use]
    pub const fn program(self) -> &'static str {
        match self {
            Self::Buddy => "buddy",
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }

    /// Short uppercase badge shown in the Master OwO Helper header (`BRAIN: <label>`).
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::Buddy => "BUDDY",
            Self::Agy => "AGY",
            Self::Claude => "CLAUDE",
            Self::Codex => "CODEX",
            Self::Pi => "PI",
        }
    }

    /// Wire transport used by `owo-ptyd` to execute turns for this backend.
    #[must_use]
    pub const fn transport(self) -> HelperTransport {
        match self {
            Self::Pi => HelperTransport::PiRpc,
            Self::Buddy | Self::Agy | Self::Claude | Self::Codex => HelperTransport::PlainTextCli,
        }
    }

    /// Parses an external helper CLI name (`agy`, `claude`, `codex`, `pi`) case-insensitively.
    #[must_use]
    pub fn parse_cli(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "agy" => Some(Self::Agy),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "pi" => Some(Self::Pi),
            _ => None,
        }
    }

    /// Parses a `helper.agent` backend preference token (including `buddy` and aliases),
    /// returning `None` for non-forced values (`auto`, `off`, unknown).
    #[must_use]
    pub fn parse_preference(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "buddy" | "local" | "local_llm" => Some(Self::Buddy),
            "agy" | "gemini" => Some(Self::Agy),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "pi" => Some(Self::Pi),
            _ => None,
        }
    }
}

/// Formats a [`HelperAgentRequest`] with a concise OwO workspace context prefix so the local agent
/// can answer workspace questions and invoke `owo` CLI commands safely.
#[must_use]
pub fn format_helper_agent_prompt(req: &HelperAgentRequest) -> String {
    format!(
        "[OwO Helper Context]\n{}\nReply concisely in plain text for the Master OwO Helper transcript. You may run `owo` CLI commands (`owo status`, `owo service list`, `owo service start <service_id>`, `owo config set <key>=<value>`, `owo config set mux.default_session_preset=<id>`, `owo ptyd preset --json '{{\"op\":\"list\"|\"upsert\"|\"remove\",...}}'` with `id`, `name`, `command`, `args`, `setup_commands`, `icon` in `terminal|helper|buddy|folder|files|ticket|gear|hardware|macros|plug`, `owo ptyd session_list`, `owo ptyd session_rename`, `owo ptyd session_close`, `owo ptyd session_scrollback --strip-ansi true`, `owo ptyd session_create`, `owo ptyd session_move`, `owo ptyd folder_create`, `owo ptyd folder_rename`, `owo ptyd folder_delete`, `owo ptyd folder_list`, `owo auth list`, `owo print ...`) or equivalent MCP tools (`owo_service_list`, `owo_service_start`, `owo_ptyd_preset`, `owo_config_set`, `owo_print_*`) to inspect or update OwO state when requested.\n\n[User Request]\n{}",
        req.workspace_summary, req.prompt
    )
}

/// Builds the exact non-interactive CLI `(program, argv)` for a [`HelperAgentKind`].
#[must_use]
pub fn build_helper_agent_argv(
    kind: HelperAgentKind,
    prompt_with_context: &str,
    conversation_id: Option<&str>,
    timeout: Duration,
) -> (&'static str, Vec<String>) {
    match kind {
        HelperAgentKind::Buddy => (kind.program(), vec![prompt_with_context.to_owned()]),
        HelperAgentKind::Agy => {
            let timeout_secs = timeout.as_secs().max(1);
            let mut args = vec![
                "--output-format".to_owned(),
                "text".to_owned(),
                "--effort".to_owned(),
                "low".to_owned(),
                "--print-timeout".to_owned(),
                format!("{timeout_secs}s"),
            ];
            if let Some(cid) = conversation_id.map(str::trim).filter(|s| !s.is_empty()) {
                args.push("--conversation".to_owned());
                args.push(cid.to_owned());
            }
            // `--print` consumes the immediately following argv element as its prompt in `agy`.
            args.push("--print".to_owned());
            args.push(prompt_with_context.to_owned());
            (kind.program(), args)
        }
        HelperAgentKind::Claude => (
            kind.program(),
            vec![
                "--output-format".to_owned(),
                "text".to_owned(),
                "-p".to_owned(),
                prompt_with_context.to_owned(),
            ],
        ),
        HelperAgentKind::Codex => (
            kind.program(),
            vec!["exec".to_owned(), prompt_with_context.to_owned()],
        ),
        HelperAgentKind::Pi => (
            kind.program(),
            vec![
                "--mode".to_owned(),
                "rpc".to_owned(),
                "--no-session".to_owned(),
            ],
        ),
    }
}

/// Reasoning or speed tier for a contextual coding-agent PTY session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortLevel {
    /// Default low-latency tier. The alias `fast` parses to this value.
    Low,
    /// Balanced reasoning tier.
    Medium,
    /// Highest reasoning tier.
    High,
}

impl EffortLevel {
    /// Canonical config token (`low`, `medium`, or `high`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// Parses `low` / `fast` / `medium` / `high`. Unknown values return `None`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" | "fast" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }
}

/// Default contextual-agent effort when config is missing or invalid.
pub const DEFAULT_CONTEXT_AGENT_EFFORT: EffortLevel = EffortLevel::Low;

/// Maximum briefing bytes injected into a contextual PTY session.
pub const MAX_CONTEXT_BRIEFING_BYTES: usize = 8_192;

/// Canonical `config_kv` key for the contextual coding-agent slug.
pub const CONTEXT_AGENT_KEY: &str = "context_agent.agent";

/// Canonical `config_kv` key for the contextual coding-agent effort tier.
pub const CONTEXT_AGENT_EFFORT_KEY: &str = "context_agent.effort";

/// Legacy helper backend key used as a read fallback for [`CONTEXT_AGENT_KEY`].
pub const HELPER_AGENT_KEY: &str = "helper.agent";

/// Surface-scoped, secret-free briefing delivered once when a contextual session starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextBriefing {
    /// Stable surface key such as `print:<device_id>` or `buddy:workspace`.
    pub context_key: String,
    /// Bounded, redacted briefing text.
    pub text: String,
}

impl ContextBriefing {
    /// Builds a bounded briefing after stripping NUL/bidi controls, redacting secrets, and stripping ANSI.
    #[must_use]
    pub fn new(context_key: impl Into<String>, raw: impl AsRef<str>) -> Self {
        let mut sanitized: String = raw
            .as_ref()
            .chars()
            .filter(|&ch| ch != '\0' && !is_bidi_control(ch))
            .collect();
        sanitized = scrub_sensitive_briefing_keys(&redact_text(&sanitized));
        if sanitized.len() > MAX_CONTEXT_BRIEFING_BYTES {
            sanitized.truncate(MAX_CONTEXT_BRIEFING_BYTES);
            while !sanitized.is_char_boundary(sanitized.len()) {
                sanitized.pop();
            }
        }
        Self {
            context_key: context_key.into(),
            text: sanitized,
        }
    }

    /// Returns `true` when the briefing still contains a raw secret pattern.
    #[must_use]
    pub fn contains_raw_secret(&self) -> bool {
        crate::logging::contains_raw_secret(&self.text)
    }
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn briefing_key_is_sensitive(key: &str) -> bool {
    let lower = key.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "token",
        "secret",
        "password",
        "passwd",
        "credential",
        "authorization",
        "api_key",
        "apikey",
        "access_code",
        "private_key",
        "cookie",
    ];
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

fn scrub_sensitive_briefing_keys(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut pending_sep = false;
    let mut redact_next = false;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let token = &input[start..i];
        if redact_next {
            let suffix = token
                .chars()
                .rev()
                .take_while(|c| matches!(c, ',' | '}' | ']' | ';'))
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>();
            if token.starts_with('"') {
                out.push_str("\"[REDACTED]\"");
            } else {
                out.push_str("[REDACTED]");
            }
            out.push_str(&suffix);
            redact_next = false;
            pending_sep = false;
        } else if pending_sep && matches!(token, "=" | ":") {
            out.push_str(token);
            pending_sep = false;
            redact_next = true;
        } else {
            let (rewritten, expect_val, expect_sep) = scrub_sensitive_token(token);
            out.push_str(&rewritten);
            redact_next = expect_val;
            pending_sep = expect_sep;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            let ch = bytes[i] as char;
            if ch == '\n' || ch == '\r' {
                pending_sep = false;
                redact_next = false;
            }
            out.push(ch);
            i += 1;
        }
    }
    out
}

fn scrub_sensitive_token(token: &str) -> (String, bool, bool) {
    if let Some((lhs, rhs)) = token.split_once('=')
        && briefing_key_is_sensitive(lhs)
    {
        if rhs.is_empty() {
            return (token.to_owned(), true, false);
        }
        return (format!("{lhs}=[REDACTED]"), false, false);
    }
    if let Some((lhs, rhs)) = token.split_once(':') {
        let key = lhs.trim_matches('"');
        if briefing_key_is_sensitive(key) {
            if rhs.is_empty() {
                return (token.to_owned(), true, false);
            }
            return (format!("{lhs}:[REDACTED]"), false, false);
        }
    }
    if briefing_key_is_sensitive(token) {
        return (token.to_owned(), false, true);
    }
    (token.to_owned(), false, false)
}

/// Validates `context_agent.agent`. Accepts `auto`, `off`, `buddy`, or a launchable slug.
#[must_use]
pub fn is_valid_context_agent_value(raw: &str) -> bool {
    let value = raw.trim().to_ascii_lowercase();
    matches!(value.as_str(), "auto" | "off" | "buddy")
        || crate::session_presets::is_valid_agent_kind(&value)
}

/// Validates `context_agent.effort`.
#[must_use]
pub fn is_valid_context_effort_value(raw: &str) -> bool {
    EffortLevel::parse(raw).is_some()
}

/// Resolves the contextual agent slug from `context_agent.agent`, falling back to `helper.agent`.
#[must_use]
pub fn resolve_context_agent_preference(
    context_agent: Option<&str>,
    helper_agent: Option<&str>,
) -> String {
    let primary = context_agent.map(str::trim).filter(|s| !s.is_empty());
    let fallback = helper_agent.map(str::trim).filter(|s| !s.is_empty());
    primary
        .or(fallback)
        .unwrap_or("auto")
        .to_ascii_lowercase()
}

/// Builds interactive PTY `(program, argv)` for a contextual coding-agent session.
///
/// Missing effort flags never fail closed: custom manifests without `effort_args` launch
/// with their declared `args` only. The briefing is not placed on argv; ptyd injects it
/// once on the PTY after spawn so agents that only accept interactive input still receive it.
#[must_use]
pub fn build_contextual_agent_argv(
    manifest: &AgentManifest,
    effort: EffortLevel,
) -> (String, Vec<String>) {
    let program = manifest
        .command
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| manifest.id.clone());
    let mut args = manifest.args.clone();
    if let Some(extra) = manifest.effort_args.get(effort.as_str()) {
        args.extend(extra.iter().cloned());
    } else {
        args.extend(builtin_effort_args(&manifest.id, effort));
    }
    (program, args)
}

fn builtin_effort_args(agent_id: &str, effort: EffortLevel) -> Vec<String> {
    match agent_id {
        "agy" | "claude" => vec!["--effort".to_owned(), effort.as_str().to_owned()],
        "codex" => vec![
            "-c".to_owned(),
            format!("model_reasoning_effort={}", effort.as_str()),
        ],
        _ => Vec::new(),
    }
}

/// Builds a print-surface briefing from already-redacted live fields.
#[must_use]
pub fn build_print_context_briefing(
    device_id: &str,
    device_name: &str,
    status_json: &str,
) -> ContextBriefing {
    let raw = format!(
        "[OwO Print Context]\nprinter={device_name} ({device_id})\nstatus={status_json}\nYou may run `owo print ...`, `owo status`, and MCP tools `owo_print_*`.\nDo not request or echo printer access codes, tokens, or API keys.\n"
    );
    ContextBriefing::new(format!("print:{device_id}"), raw)
}

/// Builds a Buddy/workspace briefing from already-summarized workspace state.
#[must_use]
pub fn build_buddy_context_briefing(workspace_summary: &str) -> ContextBriefing {
    let raw = format!(
        "[OwO Buddy Context]\n{workspace_summary}\nYou may run `owo` CLI commands and equivalent `owo mcp` tools to inspect or update OwO state.\nDo not request or echo tokens, access codes, or API keys.\n"
    );
    ContextBriefing::new("buddy:workspace", raw)
}

/// Searches `path_var` for an executable file named `program` without spawning a subprocess.
///
/// Absolute paths are checked directly even when `path_var` is `None`. Programs containing
/// parent-directory traversal (`..`) or NUL bytes are rejected fail-closed.
#[must_use]
pub fn find_executable_in_path(program: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    if program.is_empty() || program.contains('\0') {
        return None;
    }
    let prog_path = Path::new(program);
    if prog_path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    if prog_path.is_absolute() {
        return is_executable_file(prog_path).then(|| prog_path.to_path_buf());
    }
    let paths = path_var?;
    for dir in std::env::split_paths(paths) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn pi_registry_transport_and_argv_contract() {
        assert_eq!(HelperAgentKind::Pi.program(), "pi");
        assert_eq!(HelperAgentKind::Pi.badge_label(), "PI");
        assert_eq!(HelperAgentKind::Pi.transport(), HelperTransport::PiRpc);
        assert_eq!(HelperAgentKind::Agy.transport(), HelperTransport::PlainTextCli);
        assert_eq!(HelperAgentKind::Claude.transport(), HelperTransport::PlainTextCli);
        assert_eq!(HelperAgentKind::Codex.transport(), HelperTransport::PlainTextCli);
        assert_eq!(HelperAgentKind::Buddy.transport(), HelperTransport::PlainTextCli);

        assert_eq!(
            HelperAgentKind::CLI_AUTO_ORDER,
            [
                HelperAgentKind::Agy,
                HelperAgentKind::Claude,
                HelperAgentKind::Codex,
                HelperAgentKind::Pi,
            ]
        );

        assert_eq!(HelperAgentKind::parse_cli("pi"), Some(HelperAgentKind::Pi));
        assert_eq!(HelperAgentKind::parse_cli("  PI "), Some(HelperAgentKind::Pi));
        assert_eq!(HelperAgentKind::parse_cli("agy"), Some(HelperAgentKind::Agy));
        assert_eq!(HelperAgentKind::parse_cli("claude"), Some(HelperAgentKind::Claude));
        assert_eq!(HelperAgentKind::parse_cli("codex"), Some(HelperAgentKind::Codex));
        assert_eq!(HelperAgentKind::parse_cli("buddy"), None);
        assert_eq!(HelperAgentKind::parse_cli("auto"), None);
        assert_eq!(HelperAgentKind::parse_cli(""), None);

        assert_eq!(HelperAgentKind::parse_preference("pi"), Some(HelperAgentKind::Pi));
        assert_eq!(HelperAgentKind::parse_preference("buddy"), Some(HelperAgentKind::Buddy));
        assert_eq!(HelperAgentKind::parse_preference("local_llm"), Some(HelperAgentKind::Buddy));
        assert_eq!(HelperAgentKind::parse_preference("gemini"), Some(HelperAgentKind::Agy));
        assert_eq!(HelperAgentKind::parse_preference("claude"), Some(HelperAgentKind::Claude));
        assert_eq!(HelperAgentKind::parse_preference("codex"), Some(HelperAgentKind::Codex));
        assert_eq!(HelperAgentKind::parse_preference("auto"), None);
        assert_eq!(HelperAgentKind::parse_preference("off"), None);

        let (prog, argv) = build_helper_agent_argv(
            HelperAgentKind::Pi,
            "sensitive prompt stays on stdin",
            Some("conv-1"),
            Duration::from_secs(45),
        );
        assert_eq!(prog, "pi");
        assert_eq!(argv, vec!["--mode", "rpc", "--no-session"]);
    }

    #[test]
    fn format_helper_agent_prompt_documents_service_launch_and_tile_crud() {
        let req = HelperAgentRequest {
            request_id: 1,
            prompt: "launch owo-speak and create a default Deploy tile".to_owned(),
            cwd: PathBuf::from("/tmp"),
            workspace_summary: "mode=fun components=speak(stopped) tiles=deploy".to_owned(),
        };
        let prompt = format_helper_agent_prompt(&req);
        assert!(prompt.contains("owo service list"));
        assert!(prompt.contains("owo service start <service_id>"));
        assert!(prompt.contains("owo ptyd preset"));
        assert!(prompt.contains("setup_commands"));
        assert!(prompt.contains("icon"));
        assert!(prompt.contains("mux.default_session_preset=<id>"));
        assert!(prompt.contains("owo_service_start"));
        assert!(prompt.contains("owo_ptyd_preset"));
        assert!(prompt.contains("components=speak(stopped)"));
    }

    #[test]
    fn effort_level_parses_fast_as_low_and_rejects_unknown() {
        assert_eq!(EffortLevel::parse("fast"), Some(EffortLevel::Low));
        assert_eq!(EffortLevel::parse(" LOW "), Some(EffortLevel::Low));
        assert_eq!(EffortLevel::parse("medium"), Some(EffortLevel::Medium));
        assert_eq!(EffortLevel::parse("high"), Some(EffortLevel::High));
        assert_eq!(EffortLevel::parse("turbo"), None);
        assert!(is_valid_context_effort_value("fast"));
        assert!(!is_valid_context_effort_value("turbo"));
    }

    #[test]
    fn contextual_argv_maps_builtin_effort_and_falls_back_for_custom_agents() {
        let claude = AgentManifest {
            schema_version: 1,
            id: "claude".into(),
            name: "Claude Code".into(),
            short_label: None,
            monogram: None,
            command: Some("claude".into()),
            args: Vec::new(),
            process_aliases: Vec::new(),
            icon: None,
            auth_provider: None,
            show_in_picker: true,
            effort_args: BTreeMap::new(),
            initial_prompt_mode: None,
        };
        let (prog, argv) = build_contextual_agent_argv(&claude, EffortLevel::Low);
        assert_eq!(prog, "claude");
        assert_eq!(argv, vec!["--effort", "low"]);

        let mut custom = claude.clone();
        custom.id = "custom-agent".into();
        custom.command = Some("custom-agent".into());
        custom.effort_args.insert(
            "high".into(),
            vec!["--think".into(), "hard".into()],
        );
        let (_, high) = build_contextual_agent_argv(&custom, EffortLevel::High);
        assert_eq!(high, vec!["--think", "hard"]);
        let (_, low) = build_contextual_agent_argv(&custom, EffortLevel::Low);
        assert!(low.is_empty(), "custom agents without a matching effort flag still launch");
    }

    #[test]
    fn context_briefing_strips_tokens_access_codes_and_bearer_secrets() {
        let briefing = build_print_context_briefing(
            "h2c",
            "H2C",
            r#"{"access_code":"12345678","token":"sk-abcdefghijklmnopqrstuvwxyz","auth":"Bearer abc.def.ghi"}"#,
        );
        assert!(!briefing.contains_raw_secret());
        assert!(!briefing.text.contains("12345678"));
        assert!(!briefing.text.contains("sk-abcdefghijklmnopqrstuvwxyz"));
        assert!(!briefing.text.contains("abc.def.ghi"));
        let assigned = ContextBriefing::new(
            "print:h2c",
            "printer=H2C access_code=12345678 token=plain-secret",
        );
        assert!(!assigned.text.contains("12345678"));
        assert!(!assigned.text.contains("plain-secret"));
        assert!(briefing.text.contains("print") || briefing.context_key == "print:h2c");
        assert_eq!(briefing.context_key, "print:h2c");
    }

    #[test]
    fn context_briefing_strips_ansi_bidi_and_bounds_oversized_payloads() {
        let ansi = ContextBriefing::new(
            "print:h2c",
            "status=\u{1b}[31mHOT\u{1b}[0m \u{202e}access_code=99998888",
        );
        assert!(!ansi.text.contains("99998888"));
        assert!(!ansi.text.contains('\u{1b}'));
        let nul_and_bidi = ContextBriefing::new(
            "print:h2c",
            "a\0b access_\u{202e}code=12345678 \"access_code\": \"87654321\", password = topsecret",
        );
        assert!(!nul_and_bidi.text.contains('\0'));
        assert!(!nul_and_bidi.text.contains("12345678"));
        assert!(!nul_and_bidi.text.contains("87654321"));
        assert!(!nul_and_bidi.text.contains("topsecret"));
        assert!(!nul_and_bidi.contains_raw_secret());
        let huge = "x".repeat(MAX_CONTEXT_BRIEFING_BYTES + 64);
        let bounded = ContextBriefing::new("buddy:workspace", huge);
        assert!(bounded.text.len() <= MAX_CONTEXT_BRIEFING_BYTES);
    }

    #[test]
    fn find_executable_in_path_handles_absolute_without_path_and_rejects_traversal() {
        assert_eq!(
            find_executable_in_path("/bin/sh", None),
            Some(PathBuf::from("/bin/sh"))
        );
        assert_eq!(find_executable_in_path("../bin/sh", None), None);
        assert_eq!(find_executable_in_path("/bin/../bin/sh", None), None);
        assert_eq!(find_executable_in_path("sh\0", None), None);
    }

    #[test]
    fn context_agent_preference_falls_back_to_helper_agent() {
        assert_eq!(
            resolve_context_agent_preference(Some("claude"), Some("pi")),
            "claude"
        );
        assert_eq!(
            resolve_context_agent_preference(None, Some("pi")),
            "pi"
        );
        assert_eq!(resolve_context_agent_preference(None, None), "auto");
        assert!(is_valid_context_agent_value("gemini"));
        assert!(is_valid_context_agent_value("off"));
        assert!(!is_valid_context_agent_value(""));
    }
}
