//! OSC parsing helpers and structured shell/agent signal types (`OSC 7`, `OSC 8`, `OSC 9`,
//! `OSC 133`, `OSC 7501`, `OSC 7577`, and OwO custom `OSC 21337`).

use owo_ctl::agent_profile::{
    AgentActivitySignal, OscProgramStatus, OscProgramStatusKind, OscProgramStatusState,
};
pub use owo_ctl::agent_profile::{parse_osc_session_resume, OscSessionResume as SessionResume};

use crate::sys;

/// Maximum OSC payload byte length accepted by OwO validators and unknown-OSC buffering.
///
/// Matches `GHOSTTY_TERMINAL_OPT_UNKNOWN_MAX_BYTES = 2048` (zero heap allocation in Ghostty).
pub const MAX_OSC_PAYLOAD_BYTES: usize = 2_048;

/// Zero-allocation fail-closed OSC-8 hyperlink URI validator.
///
/// Permits only `http://`, `https://`, and `file://` URIs with safe RFC 3986 characters
/// (zero control characters, whitespace, quotes, backticks, or shell metacharacters).
#[must_use]
pub fn validate_hyperlink_uri(uri: &str) -> Option<&str> {
    if uri.is_empty() || uri.len() > MAX_OSC_PAYLOAD_BYTES {
        return None;
    }
    if uri.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '`' | '<' | '>' | '"' | '\\' | '{' | '}' | '|' | '^')
    }) {
        return None;
    }
    if let Some(rest) =
        strip_ascii_prefix(uri, "http://").or_else(|| strip_ascii_prefix(uri, "https://"))
    {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() {
            return None;
        }
        return Some(uri);
    }
    if let Some(rest) = strip_ascii_prefix(uri, "file://") {
        if !rest.contains('/') || rest.contains("%00") {
            return None;
        }
        return Some(uri);
    }
    None
}

fn strip_ascii_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) {
        let (head, tail) = s.split_at(prefix.len());
        if head.eq_ignore_ascii_case(prefix) {
            return Some(tail);
        }
    }
    None
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_path(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = if bytes[i] == b'%' {
            let hi = hex_nibble(*bytes.get(i + 1)?)?;
            let lo = hex_nibble(*bytes.get(i + 2)?)?;
            i += 3;
            (hi << 4) | lo
        } else {
            i += 1;
            bytes[i - 1]
        };
        if b < 0x20 || b == 0x7f {
            return None;
        }
        out.push(b);
    }
    String::from_utf8(out).ok()
}

/// Parses an OSC-7 `file://host/path` URI (or bare absolute path from OSC 9;9 / OSC 1337)
/// into `(decoded_path, host)`.
#[must_use]
pub fn parse_osc7_cwd(raw: &str) -> Option<(String, String)> {
    if raw.is_empty() || raw.len() > MAX_OSC_PAYLOAD_BYTES {
        return None;
    }
    if let Some(after_scheme) = strip_ascii_prefix(raw, "file://") {
        let slash_idx = after_scheme.find('/')?;
        let host = after_scheme.get(..slash_idx)?;
        if host.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return None;
        }
        let raw_path = after_scheme.get(slash_idx..)?;
        let path = percent_decode_path(raw_path)?;
        return Some((path, host.to_owned()));
    }
    if raw.starts_with('/') && !raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Some((raw.to_owned(), String::new()));
    }
    None
}

/// Rex Program Status (`OSC 7501`) state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProgramStatusState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
    Clear,
}

impl ProgramStatusState {
    pub(crate) fn from_raw(raw: sys::GhosttyProgramStatusState) -> Option<Self> {
        match raw {
            sys::GHOSTTY_PROGRAM_STATUS_STATE_IDLE => Some(Self::Idle),
            sys::GHOSTTY_PROGRAM_STATUS_STATE_WORKING => Some(Self::Working),
            sys::GHOSTTY_PROGRAM_STATUS_STATE_DONE => Some(Self::Done),
            sys::GHOSTTY_PROGRAM_STATUS_STATE_BLOCKED => Some(Self::Blocked),
            sys::GHOSTTY_PROGRAM_STATUS_STATE_ERROR => Some(Self::Error),
            sys::GHOSTTY_PROGRAM_STATUS_STATE_CLEAR => Some(Self::Clear),
            _ => None,
        }
    }
}

/// Rex Program Status (`OSC 7501`) attention kind when `state == Blocked`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProgramStatusKind {
    None,
    Permission,
    Question,
    Auth,
}

impl ProgramStatusKind {
    pub(crate) fn from_raw(raw: sys::GhosttyProgramStatusKind) -> Self {
        match raw {
            sys::GHOSTTY_PROGRAM_STATUS_KIND_PERMISSION => Self::Permission,
            sys::GHOSTTY_PROGRAM_STATUS_KIND_QUESTION => Self::Question,
            sys::GHOSTTY_PROGRAM_STATUS_KIND_AUTH => Self::Auth,
            _ => Self::None,
        }
    }
}

/// Owned Rex Program Status report (`OSC 7501`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramStatus {
    pub state: ProgramStatusState,
    pub kind: ProgramStatusKind,
    pub progress: Option<u8>,
    pub id: String,
    pub app: String,
    pub title: String,
    pub message: String,
}

impl ProgramStatus {
    /// Converts a parsed [`OscProgramStatus`] (e.g. from `OSC 21337`) into [`ProgramStatus`].
    #[must_use]
    pub fn from_osc(status: OscProgramStatus) -> Self {
        let state = match status.state {
            OscProgramStatusState::Idle => ProgramStatusState::Idle,
            OscProgramStatusState::Working => ProgramStatusState::Working,
            OscProgramStatusState::Done => ProgramStatusState::Done,
            OscProgramStatusState::Blocked => ProgramStatusState::Blocked,
            OscProgramStatusState::Error => ProgramStatusState::Error,
            OscProgramStatusState::Clear => ProgramStatusState::Clear,
        };
        let kind = match status.kind {
            OscProgramStatusKind::None => ProgramStatusKind::None,
            OscProgramStatusKind::Permission => ProgramStatusKind::Permission,
            OscProgramStatusKind::Question => ProgramStatusKind::Question,
            OscProgramStatusKind::Auth => ProgramStatusKind::Auth,
        };
        Self {
            state,
            kind,
            progress: status.progress,
            id: status.id.unwrap_or_default(),
            app: status.app.unwrap_or_default(),
            title: status.title.unwrap_or_default(),
            message: status.message.unwrap_or_default(),
        }
    }

    /// Maps a structured Rex `OSC 7501` status report into an OwO [`AgentActivitySignal`].
    ///
    /// Returns `None` for [`ProgramStatusState::Clear`] (signaling the caller to clear active state).
    #[must_use]
    pub const fn to_agent_signal(&self) -> Option<AgentActivitySignal> {
        match self.state {
            ProgramStatusState::Working => Some(AgentActivitySignal::Busy),
            ProgramStatusState::Blocked | ProgramStatusState::Error => {
                Some(AgentActivitySignal::NeedsAttention)
            }
            ProgramStatusState::Idle | ProgramStatusState::Done => {
                Some(AgentActivitySignal::IdlePrompt)
            }
            ProgramStatusState::Clear => None,
        }
    }
}

/// Semantic prompt state of a terminal row (`GHOSTTY_ROW_DATA_SEMANTIC_PROMPT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RowSemanticPrompt {
    #[default]
    None,
    Prompt,
    PromptContinuation,
}

impl RowSemanticPrompt {
    pub(crate) const fn from_raw(raw: sys::GhosttyRowSemanticPrompt) -> Self {
        match raw {
            sys::GHOSTTY_ROW_SEMANTIC_PROMPT => Self::Prompt,
            sys::GHOSTTY_ROW_SEMANTIC_PROMPT_CONTINUATION => Self::PromptContinuation,
            _ => Self::None,
        }
    }
}

/// Semantic prompt step (`OSC 133 A/B/C/D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SemanticPromptKind {
    PromptStart,
    InputStart,
    OutputStart,
    CommandEnd,
}

impl SemanticPromptKind {
    pub(crate) fn from_raw(raw: sys::GhosttySemanticPromptKind) -> Option<Self> {
        match raw {
            sys::GHOSTTY_SEMANTIC_PROMPT_PROMPT_START => Some(Self::PromptStart),
            sys::GHOSTTY_SEMANTIC_PROMPT_INPUT_START => Some(Self::InputStart),
            sys::GHOSTTY_SEMANTIC_PROMPT_OUTPUT_START => Some(Self::OutputStart),
            sys::GHOSTTY_SEMANTIC_PROMPT_COMMAND_END => Some(Self::CommandEnd),
            _ => None,
        }
    }
}

/// Sub-kind of an `OSC 133;A` prompt start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SemanticPromptStyle {
    Primary,
    Right,
    Continuation,
    Secondary,
}

impl SemanticPromptStyle {
    pub(crate) fn from_raw(raw: sys::GhosttySemanticPromptPromptKind) -> Self {
        match raw {
            sys::GHOSTTY_SEMANTIC_PROMPT_PROMPT_RIGHT => Self::Right,
            sys::GHOSTTY_SEMANTIC_PROMPT_PROMPT_CONTINUATION => Self::Continuation,
            sys::GHOSTTY_SEMANTIC_PROMPT_PROMPT_SECONDARY => Self::Secondary,
            _ => Self::Primary,
        }
    }
}

/// Shell integration event reported via `OSC 133`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticPromptEvent {
    pub kind: SemanticPromptKind,
    pub prompt_style: SemanticPromptStyle,
    pub exit_code: Option<i32>,
    pub command: Option<String>,
    pub error: Option<String>,
}

/// Terminal progress state (`OSC 9;4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProgressState {
    Remove,
    Set,
    Error,
    Indeterminate,
    Pause,
}

impl ProgressState {
    pub(crate) fn from_raw(raw: sys::GhosttyTerminalProgressState) -> Option<Self> {
        match raw {
            sys::GHOSTTY_TERMINAL_PROGRESS_STATE_REMOVE => Some(Self::Remove),
            sys::GHOSTTY_TERMINAL_PROGRESS_STATE_SET => Some(Self::Set),
            sys::GHOSTTY_TERMINAL_PROGRESS_STATE_ERROR => Some(Self::Error),
            sys::GHOSTTY_TERMINAL_PROGRESS_STATE_INDETERMINATE => Some(Self::Indeterminate),
            sys::GHOSTTY_TERMINAL_PROGRESS_STATE_PAUSE => Some(Self::Pause),
            _ => None,
        }
    }
}

/// Terminal progress report (`OSC 9;4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressReport {
    pub state: ProgressState,
    pub progress: Option<u8>,
}

/// Desktop notification request (`OSC 9` / `OSC 777`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopNotification {
    pub title: String,
    pub body: String,
}
