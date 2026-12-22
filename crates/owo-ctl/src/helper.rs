//! Shared helper prompt and agent argument conventions. Process ownership belongs to ptyd.
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
/// Queued non-blocking natural-language prompt from Master OwO Helper (`OwO-Workshop/owo-core-v2#189`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperAgentRequest {
    pub request_id: u64,
    pub prompt: String,
    pub cwd: PathBuf,
    pub workspace_summary: String,
}

/// Supported local agent backends for Master OwO Helper (`OwO-Workshop/owo-core-v2#189`, `#213`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperAgentKind {
    Buddy,
    Agy,
    Claude,
    Codex,
}

impl HelperAgentKind {
    /// Canonical executable or service name (`buddy` routes via `owod.sock` `buddy.ask`).
    #[must_use]
    pub const fn program(self) -> &'static str {
        match self {
            Self::Buddy => "buddy",
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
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
        }
    }
}

/// Formats a [`HelperAgentRequest`] with a concise OwO workspace context prefix so the local agent
/// can answer workspace questions and invoke `owo` CLI commands safely.
#[must_use]
pub fn format_helper_agent_prompt(req: &HelperAgentRequest) -> String {
    format!(
        "[OwO Helper Context]\n{}\nReply concisely in plain text for the Master OwO Helper transcript. You may run `owo` CLI commands (`owo status`, `owo config set <key> <value>`, `owo ptyd session_list`, `owo ptyd session_rename`, `owo ptyd session_close`, `owo ptyd session_scrollback --strip-ansi true`, `owo ptyd session_create`, `owo ptyd session_move`, `owo ptyd folder_create`, `owo ptyd folder_rename`, `owo ptyd folder_delete`, `owo ptyd folder_list`, `owo auth list`, `owo print ...`) or `owo_print_*` MCP tools to inspect or update OwO state when requested.\n\n[User Request]\n{}",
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
