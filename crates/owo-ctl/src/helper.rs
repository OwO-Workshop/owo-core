//! Shared helper prompt and agent argument conventions. Process ownership belongs to ptyd.
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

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

/// Searches `path_var` for an executable file named `program` without spawning a subprocess.
#[must_use]
pub fn find_executable_in_path(program: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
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
}
