//! Canonical Open Telemetry contract (`SessionTelemetry`, `TokenUsage`, `TelemetrySource`)
//! and strict fail-closed parsers for explicit terminal escape protocols:
//! - Rex Program Status (`OSC 7501`)
//! - Session Resume (`OSC 7577`)
//! - OwO Agent Status (`OSC 21337`) and compact remote SSH telemetry (`OSC 21337;v=2;...`)
//!
//! Shared across `owo-ptyd`, `owo-ghostty-vt`, `owo-mux`, and `owo-stats` with zero
//! HTTP/network dependencies (Zone B1 compliant) and zero `unwrap`/`expect`/`panic`.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::{AgentActivitySignal, ProviderQuotaReading};

/// Maximum accepted raw OSC payload length (`4 KiB`) for `OSC 7501` and `OSC 21337`.
pub const MAX_OSC_PAYLOAD_BYTES: usize = 4_096;

/// Maximum accepted raw OSC payload length (`1 KiB`) for `OSC 7577` session resume tokens.
pub const MAX_OSC_7577_PAYLOAD_BYTES: usize = 1_024;

/// Maximum UTF-8 byte length for short identifier telemetry fields (`agent`, `provider`, `model`, `session_id`).
pub const MAX_TELEMETRY_SHORT_FIELD_BYTES: usize = 128;

/// Maximum UTF-8 byte length for human-readable telemetry messages (`attention_message`, `msg`).
pub const MAX_TELEMETRY_MESSAGE_BYTES: usize = 512;

/// Maximum UTF-8 byte length for `OSC 7501` `title` fields.
pub const MAX_OSC_TITLE_BYTES: usize = 256;

/// Maximum UTF-8 byte length for `OSC 7501` / `OSC 7577` `app` identifiers.
pub const MAX_OSC_APP_BYTES: usize = 64;

/// Maximum UTF-8 byte length for `OSC 7577` `resume` tokens and `SessionTelemetry.resume_id`.
pub const MAX_OSC_RESUME_TOKEN_BYTES: usize = 256;

/// Maximum hierarchical `/`-separated segments allowed in an `OSC 7501` `id`.
pub const MAX_OSC_ID_SEGMENTS: usize = 8;

/// Provenance of a session telemetry reading (explicit open contract vs quarantined legacy fallbacks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelemetrySource {
    /// Emitted explicitly via `ptyd.session_telemetry`, `OSC 7501`, `OSC 7577`, or `OSC 21337;v=2`.
    #[default]
    Explicit,
    /// Quarantined fallback inferred from visible terminal text (Layer A).
    LegacyLayerA,
    /// Quarantined fallback inferred from local closed-source transcript files (Layer B).
    LegacyLayerB,
}

/// Structured token and context-window usage reported by an agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

impl TokenUsage {
    /// Returns `true` when every token and context counter is `None`.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cache_read.is_none()
            && self.cache_write.is_none()
            && self.context_used.is_none()
            && self.context_window.is_none()
    }

    /// Deterministically derives context-window usage percentage (`0..=100`) from
    /// `context_used / context_window` using exact `u128` half-up integer rounding.
    ///
    /// Strictly Pillar 6 truthful: returns `None` when either counter is missing or
    /// `context_window == 0`.
    #[must_use]
    pub fn derived_ctx_pct(&self) -> Option<u8> {
        let used = self.context_used?;
        let window = self.context_window?;
        if window == 0 {
            return None;
        }
        if used >= window {
            return Some(100);
        }
        let num = u128::from(used) * 100 + u128::from(window) / 2;
        let pct = num / u128::from(window);
        Some(pct.min(100) as u8)
    }

    /// Returns the saturating sum of reported turn/session token counters, or `None` if none are set.
    #[must_use]
    pub fn total_tokens(&self) -> Option<u64> {
        if self.input.is_none()
            && self.output.is_none()
            && self.cache_read.is_none()
            && self.cache_write.is_none()
        {
            return None;
        }
        Some(
            self.input
                .unwrap_or(0)
                .saturating_add(self.output.unwrap_or(0))
                .saturating_add(self.cache_read.unwrap_or(0))
                .saturating_add(self.cache_write.unwrap_or(0)),
        )
    }
}

/// Rex Program Status (`OSC 7501`) lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OscProgramStatusState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
    Clear,
}

impl OscProgramStatusState {
    /// Returns `true` when this state explicitly clears an active program status record.
    #[must_use]
    pub const fn is_clear(self) -> bool {
        matches!(self, Self::Clear)
    }

    /// Maps an `OSC 7501` state into an OwO [`AgentActivitySignal`].
    ///
    /// Returns `None` for [`Self::Clear`] so callers clear active activity state.
    #[must_use]
    pub const fn to_agent_signal(self) -> Option<AgentActivitySignal> {
        match self {
            Self::Working => Some(AgentActivitySignal::Busy),
            Self::Blocked | Self::Error => Some(AgentActivitySignal::NeedsAttention),
            Self::Idle | Self::Done => Some(AgentActivitySignal::IdlePrompt),
            Self::Clear => None,
        }
    }
}

/// Rex Program Status (`OSC 7501`) attention kind when `state == Blocked`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OscProgramStatusKind {
    #[default]
    None,
    Permission,
    Question,
    Auth,
}

/// Structured Rex Program Status report (`OSC 7501`) or OwO status report (`OSC 21337`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OscProgramStatus {
    pub state: OscProgramStatusState,
    #[serde(default)]
    pub kind: OscProgramStatusKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl OscProgramStatus {
    /// Returns `true` when this report explicitly clears active status (`state=clear`).
    #[must_use]
    pub const fn is_clear(&self) -> bool {
        self.state.is_clear()
    }

    /// Projects this structured status report into [`AgentActivitySignal`].
    #[must_use]
    pub const fn to_agent_signal(&self) -> Option<AgentActivitySignal> {
        self.state.to_agent_signal()
    }
}

/// Strict fail-closed session resume metadata parsed from `OSC 7577`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OscSessionResume {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    #[serde(default)]
    pub clear: bool,
}

/// Validation failure returned by [`SessionTelemetry::validate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTelemetryError {
    CtxPctOutOfRange(u8),
    ProgressOutOfRange(u8),
    InvalidCostUsd,
    ControlCharacter { field: &'static str },
    FieldTooLong { field: &'static str, len: usize, max: usize },
    EmptyField { field: &'static str },
    InvalidQuotaPct { field: &'static str, value: u8 },
    InvalidQuotaPaceDelta(i16),
    InvalidResumeId,
}

impl fmt::Display for SessionTelemetryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CtxPctOutOfRange(v) => write!(f, "ctx_pct out of range (0..=100): {v}"),
            Self::ProgressOutOfRange(v) => write!(f, "progress out of range (0..=100): {v}"),
            Self::InvalidCostUsd => write!(f, "cost_usd must be finite and non-negative"),
            Self::ControlCharacter { field } => {
                write!(f, "telemetry field `{field}` contains forbidden control or bidi characters")
            }
            Self::FieldTooLong { field, len, max } => {
                write!(f, "telemetry field `{field}` length {len} exceeds limit {max}")
            }
            Self::EmptyField { field } => {
                write!(f, "telemetry field `{field}` must not be empty")
            }
            Self::InvalidQuotaPct { field, value } => {
                write!(f, "quota field `{field}` out of range (0..=100): {value}")
            }
            Self::InvalidQuotaPaceDelta(v) => {
                write!(f, "quota field `pace_delta_pct` out of range (-100..=100): {v}")
            }
            Self::InvalidResumeId => {
                write!(f, "resume_id must be a safe non-empty token without shell metacharacters")
            }
        }
    }
}

impl std::error::Error for SessionTelemetryError {}

/// Canonical per-session Open Telemetry snapshot shared across `owo-ptyd`, `owo-mux`, and `owo-stats`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SessionTelemetry {
    #[serde(default)]
    pub source: TelemetrySource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctx_pct: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<OscProgramStatusState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_kind: Option<OscProgramStatusKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<ProviderQuotaReading>,
    #[serde(default)]
    pub updated_unix_ms: u64,
}

impl SessionTelemetry {
    /// Validates every numeric bound, cost finiteness, control-character restriction,
    /// field byte length cap, and `resume_id` trust-boundary invariant.
    pub fn validate(&self) -> Result<(), SessionTelemetryError> {
        if let Some(pct) = self.ctx_pct
            && pct > 100
        {
            return Err(SessionTelemetryError::CtxPctOutOfRange(pct));
        }
        if let Some(progress) = self.progress
            && progress > 100
        {
            return Err(SessionTelemetryError::ProgressOutOfRange(progress));
        }
        if let Some(cost) = self.cost_usd
            && (!cost.is_finite() || cost < 0.0)
        {
            return Err(SessionTelemetryError::InvalidCostUsd);
        }
        validate_optional_text("agent", self.agent.as_deref(), MAX_TELEMETRY_SHORT_FIELD_BYTES)?;
        validate_optional_text(
            "provider",
            self.provider.as_deref(),
            MAX_TELEMETRY_SHORT_FIELD_BYTES,
        )?;
        validate_optional_text("model", self.model.as_deref(), MAX_TELEMETRY_SHORT_FIELD_BYTES)?;
        validate_optional_text(
            "attention_message",
            self.attention_message.as_deref(),
            MAX_TELEMETRY_MESSAGE_BYTES,
        )?;
        if let Some(ref resume_id) = self.resume_id
            && !is_safe_token(resume_id, MAX_OSC_RESUME_TOKEN_BYTES)
        {
            return Err(SessionTelemetryError::InvalidResumeId);
        }
        if let Some(ref quota) = self.quota {
            if quota.provider.trim().is_empty() {
                return Err(SessionTelemetryError::EmptyField {
                    field: "quota.provider",
                });
            }
            validate_text(
                "quota.provider",
                &quota.provider,
                MAX_TELEMETRY_SHORT_FIELD_BYTES,
            )?;
            validate_optional_text(
                "quota.five_h_reset_label",
                quota.five_h_reset_label.as_deref(),
                MAX_TELEMETRY_SHORT_FIELD_BYTES,
            )?;
            validate_optional_text(
                "quota.seven_d_reset_label",
                quota.seven_d_reset_label.as_deref(),
                MAX_TELEMETRY_SHORT_FIELD_BYTES,
            )?;
            if let Some(v) = quota.five_h_pct
                && v > 100
            {
                return Err(SessionTelemetryError::InvalidQuotaPct {
                    field: "five_h_pct",
                    value: v,
                });
            }
            if let Some(v) = quota.seven_d_pct
                && v > 100
            {
                return Err(SessionTelemetryError::InvalidQuotaPct {
                    field: "seven_d_pct",
                    value: v,
                });
            }
            if let Some(delta) = quota.pace_delta_pct
                && !(-100..=100).contains(&delta)
            {
                return Err(SessionTelemetryError::InvalidQuotaPaceDelta(delta));
            }
        }
        Ok(())
    }

    /// Returns explicit `ctx_pct` (when valid `<= 100`) or deterministically derives it
    /// from `tokens.context_used / tokens.context_window`.
    #[must_use]
    pub fn effective_ctx_pct(&self) -> Option<u8> {
        self.ctx_pct
            .filter(|&p| p <= 100)
            .or_else(|| self.tokens.as_ref().and_then(TokenUsage::derived_ctx_pct))
    }

    /// Validates this snapshot, normalizes `-0.0` cost to `0.0`, and populates `ctx_pct`
    /// deterministically from `tokens` when `ctx_pct` was omitted.
    pub fn validate_and_normalize(mut self) -> Result<Self, SessionTelemetryError> {
        self.validate()?;
        if let Some(cost) = self.cost_usd
            && cost == 0.0
        {
            self.cost_usd = Some(0.0);
        }
        if self.ctx_pct.is_none() {
            self.ctx_pct = self.tokens.as_ref().and_then(TokenUsage::derived_ctx_pct);
        }
        Ok(self)
    }
}

/// Parses a single OSC payload string (the text between `\x1b]` and BEL/ST) for structured
/// Rex `OSC 7501` or OwO `OSC 21337` program status reports.
///
/// Properly maps `state=error` -> [`OscProgramStatusState::Error`], distinguishes
/// `state=clear` (`Some(OscProgramStatus { state: Clear, .. })`) from unparseable input (`None`),
/// and extracts `kind`, `app`, `id`, `title`, `message`, and `progress`.
/// Per Rex `OSC 7501`, `title` and `msg`/`message` are decoded strictly as standard Base64 UTF-8.
#[must_use]
pub fn parse_osc_program_status(payload: &str) -> Option<OscProgramStatus> {
    if payload.len() > MAX_OSC_PAYLOAD_BYTES || contains_control_or_bidi(payload) {
        return None;
    }
    if let Some(rest) = payload.strip_prefix("7501;") {
        return parse_osc_status_body(rest, false);
    }
    if let Some(rest) = payload.strip_prefix("21337;") {
        return parse_osc_status_body(rest, true);
    }
    None
}

/// Parses a single OSC payload string into a legacy [`AgentActivitySignal`].
///
/// Preserves the existing `owo_ctl::agent_profile::parse_osc_agent_payload` signature while
/// fixing `state=error` -> `Some(AgentActivitySignal::NeedsAttention)`. For distinguishing
/// `state=clear` from unparseable input and reading structured fields, call
/// [`parse_osc_program_status`].
#[must_use]
pub fn parse_osc_agent_payload(payload: &str) -> Option<AgentActivitySignal> {
    parse_osc_program_status(payload).and_then(|status| status.to_agent_signal())
}

/// Scans raw PTY bytes for the latest valid structured `OSC 7501` or `OSC 21337` status report
/// (including `state=clear`).
#[must_use]
pub fn parse_osc_program_status_from_bytes(raw_pty_bytes: &[u8]) -> Option<OscProgramStatus> {
    scan_latest_osc(raw_pty_bytes, MAX_OSC_PAYLOAD_BYTES, parse_osc_program_status)
}

/// Scans raw PTY bytes for the latest native `OSC 21337` or `OSC 7501` agent status notification.
///
/// An explicit `state=clear` clears any prior signal to `None`, whereas unrelated or
/// unparseable OSC payloads leave the latest signal unchanged.
#[must_use]
pub fn parse_osc_agent_signal(raw_pty_bytes: &[u8]) -> Option<AgentActivitySignal> {
    let mut latest = None;
    scan_osc_payloads(raw_pty_bytes, MAX_OSC_PAYLOAD_BYTES, |payload| {
        if let Some(status) = parse_osc_program_status(payload) {
            latest = status.to_agent_signal();
        }
    });
    latest
}

/// Strict fail-closed parser for `OSC 7577` session resume metadata (`app`, `session_id`/`id`,
/// `resume` token, `clear=1`).
///
/// Rejects oversized payloads (`> 1024 B`), control/bidi characters, shell metacharacters,
/// whitespace, `..` traversal, malformed segments, conflicting duplicate keys, and empty
/// non-clear reports.
#[must_use]
pub fn parse_osc_session_resume(payload: &str) -> Option<OscSessionResume> {
    if payload.len() > MAX_OSC_7577_PAYLOAD_BYTES || contains_control_or_bidi(payload) {
        return None;
    }
    let body = payload.strip_prefix("7577;")?;
    if body.is_empty() {
        return None;
    }

    let mut app: Option<String> = None;
    let mut session_id: Option<String> = None;
    let mut resume: Option<String> = None;
    let mut clear: Option<bool> = None;

    for part in body.split(':') {
        let (raw_key, raw_val) = part.split_once('=')?;
        if raw_key.is_empty()
            || raw_val.is_empty()
            || !raw_key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || raw_val.contains("..")
        {
            return None;
        }
        match raw_key.to_ascii_lowercase().as_str() {
            "app" => {
                if !is_safe_token(raw_val, MAX_OSC_APP_BYTES) {
                    return None;
                }
                set_unique(&mut app, raw_val.to_owned())?;
            }
            "session_id" | "id" => {
                if !is_safe_token(raw_val, MAX_TELEMETRY_SHORT_FIELD_BYTES) {
                    return None;
                }
                set_unique(&mut session_id, raw_val.to_owned())?;
            }
            "resume" => {
                if !is_safe_token(raw_val, MAX_OSC_RESUME_TOKEN_BYTES) {
                    return None;
                }
                set_unique(&mut resume, raw_val.to_owned())?;
            }
            "clear" => {
                let parsed_clear = match raw_val.to_ascii_lowercase().as_str() {
                    "1" | "true" => true,
                    "0" | "false" => false,
                    _ => return None,
                };
                set_unique(&mut clear, parsed_clear)?;
            }
            _ => {
                // Allow forward-compatible safe metadata fields (e.g. `pid`, `time`, `mac`)
                // only when their values contain strict ASCII token/base64 characters.
                if !raw_val.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b'-' | b'_' | b'.' | b',' | b'+' | b'/' | b'=')
                }) {
                    return None;
                }
            }
        }
    }

    let clear = clear.unwrap_or(false);
    if !clear && session_id.is_none() && resume.is_none() {
        return None;
    }

    Some(OscSessionResume {
        app,
        session_id,
        resume,
        clear,
    })
}

/// Scans raw PTY bytes for the latest valid `OSC 7577` session resume payload.
#[must_use]
pub fn parse_osc_session_resume_from_bytes(raw_pty_bytes: &[u8]) -> Option<OscSessionResume> {
    scan_latest_osc(raw_pty_bytes, MAX_OSC_7577_PAYLOAD_BYTES, parse_osc_session_resume)
}

/// Parses a compact remote-SSH `OSC 21337;v=2;...` payload into a validated, normalized
/// [`SessionTelemetry`] snapshot with [`TelemetrySource::Explicit`].
///
/// `msg`/`message`/`attention_message` is decoded strictly as standard Base64 UTF-8 (matching
/// `OSC 7501`, preventing `;` framing collisions and control-char smuggling).
/// Fails closed on unsupported versions, conflicting duplicate keys, malformed fields,
/// out-of-range percentages, NaN/inf/negative costs, control/bidi characters, or invalid
/// resume tokens.
#[must_use]
pub fn parse_osc_telemetry_payload(payload: &str) -> Option<SessionTelemetry> {
    if payload.len() > MAX_OSC_PAYLOAD_BYTES || contains_control_or_bidi(payload) {
        return None;
    }
    let body = payload.strip_prefix("21337;")?;
    let mut parts = body.split(';');
    if !is_osc_21337_v2_tag(parts.next()?) {
        return None;
    }

    let mut telemetry = SessionTelemetry {
        source: TelemetrySource::Explicit,
        ..SessionTelemetry::default()
    };
    let mut tokens = TokenUsage::default();
    let mut updated_unix_ms: Option<u64> = None;
    let mut saw_any_field = false;

    for raw_part in parts {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = part.split_once('=')?;
        let key = raw_k.trim().to_ascii_lowercase();
        let val = raw_v.trim();
        if key.is_empty() || val.is_empty() {
            return None;
        }
        match key.as_str() {
            "v" => return None,
            "agent" | "app" => {
                set_unique(&mut telemetry.agent, val.to_owned())?;
                saw_any_field = true;
            }
            "provider" => {
                set_unique(&mut telemetry.provider, val.to_owned())?;
                saw_any_field = true;
            }
            "model" => {
                set_unique(&mut telemetry.model, val.to_owned())?;
                saw_any_field = true;
            }
            "ctx" | "ctx_pct" => {
                set_unique(&mut telemetry.ctx_pct, val.parse::<u8>().ok()?)?;
                saw_any_field = true;
            }
            "in" | "input" | "input_tokens" => {
                set_unique(&mut tokens.input, val.parse::<u64>().ok()?)?;
                saw_any_field = true;
            }
            "out" | "output" | "output_tokens" => {
                set_unique(&mut tokens.output, val.parse::<u64>().ok()?)?;
                saw_any_field = true;
            }
            "cr" | "cache_read" | "cache_read_tokens" => {
                set_unique(&mut tokens.cache_read, val.parse::<u64>().ok()?)?;
                saw_any_field = true;
            }
            "cw" | "cache_write" | "cache_write_tokens" => {
                set_unique(&mut tokens.cache_write, val.parse::<u64>().ok()?)?;
                saw_any_field = true;
            }
            "used" | "ctx_used" | "context_used" => {
                set_unique(&mut tokens.context_used, val.parse::<u64>().ok()?)?;
                saw_any_field = true;
            }
            "win" | "ctx_win" | "context_window" => {
                set_unique(&mut tokens.context_window, val.parse::<u64>().ok()?)?;
                saw_any_field = true;
            }
            "cost" | "cost_usd" => {
                let raw_cost = val.parse::<f64>().ok()?;
                let norm_cost = if raw_cost == 0.0 { 0.0 } else { raw_cost };
                if telemetry
                    .cost_usd
                    .is_some_and(|prev| prev.to_bits() != norm_cost.to_bits())
                {
                    return None;
                }
                telemetry.cost_usd = Some(norm_cost);
                saw_any_field = true;
            }
            "status" | "state" => {
                set_unique(&mut telemetry.status, parse_osc_status_state(val, false)?)?;
                saw_any_field = true;
            }
            "kind" | "attention_kind" => {
                set_unique(&mut telemetry.attention_kind, parse_osc_status_kind(val)?)?;
                saw_any_field = true;
            }
            "msg" | "message" | "attention_message" => {
                let decoded = decode_osc_base64_text(val, MAX_TELEMETRY_MESSAGE_BYTES)?;
                set_unique(&mut telemetry.attention_message, decoded)?;
                saw_any_field = true;
            }
            "progress" => {
                set_unique(&mut telemetry.progress, val.parse::<u8>().ok()?)?;
                saw_any_field = true;
            }
            "resume" | "resume_id" | "session_id" => {
                set_unique(&mut telemetry.resume_id, val.to_owned())?;
                saw_any_field = true;
            }
            "ts" | "updated_unix_ms" => {
                set_unique(&mut updated_unix_ms, val.parse::<u64>().ok()?)?;
                saw_any_field = true;
            }
            _ => {}
        }
    }

    if !saw_any_field {
        return None;
    }
    if let Some(ts) = updated_unix_ms {
        telemetry.updated_unix_ms = ts;
    }
    if !tokens.is_empty() {
        telemetry.tokens = Some(tokens);
    }
    telemetry.validate_and_normalize().ok()
}

/// Scans raw PTY bytes for the latest valid `OSC 21337;v=2;...` compact telemetry payload.
#[must_use]
pub fn parse_osc_telemetry_from_bytes(raw_pty_bytes: &[u8]) -> Option<SessionTelemetry> {
    scan_latest_osc(raw_pty_bytes, MAX_OSC_PAYLOAD_BYTES, parse_osc_telemetry_payload)
}

fn parse_osc_status_body(rest: &str, is_21337: bool) -> Option<OscProgramStatus> {
    let body = if is_21337 {
        rest
    } else {
        let trimmed = rest.trim();
        if trimmed.is_empty() || trimmed == "?" || trimmed.starts_with("?:") {
            return None;
        }
        trimmed
    };

    // OSC 21337;v=2 is strictly `;`-delimited so `:` inside values (e.g. `model=anthropic:...`)
    // can never be re-parsed as a top-level status key.
    let is_21337_v2 = is_21337 && body.split(';').next().is_some_and(is_osc_21337_v2_tag);
    let allow_empty_idle = is_21337 && !is_21337_v2;

    let mut state: Option<OscProgramStatusState> = None;
    let mut kind = OscProgramStatusKind::None;
    let mut progress: Option<u8> = None;
    let mut id: Option<String> = None;
    let mut app: Option<String> = None;
    let mut title: Option<String> = None;
    let mut message: Option<String> = None;

    let mut visit_part = |part: &str| -> Option<()> {
        if part.is_empty() {
            return Some(());
        }
        let Some((raw_k, raw_v)) = part.split_once('=') else {
            return Some(());
        };
        let key = raw_k.trim().to_ascii_lowercase();
        let val = raw_v.trim();
        match key.as_str() {
            "state" | "status" => {
                let parsed = parse_osc_status_state(val, allow_empty_idle)?;
                set_unique(&mut state, parsed)?;
            }
            "kind" => {
                if let Some(parsed) = parse_osc_status_kind(val) {
                    kind = parsed;
                }
            }
            "attention_kind" if is_21337 => {
                if let Some(parsed) = parse_osc_status_kind(val) {
                    kind = parsed;
                }
            }
            "progress" => {
                if let Some(p) = val.parse::<u8>().ok().filter(|&p| p <= 100) {
                    progress = Some(p);
                }
            }
            "id" => {
                if is_valid_osc_record_id(val) {
                    id = Some(val.to_owned());
                }
            }
            "app" => {
                if is_safe_token(val, MAX_OSC_APP_BYTES) {
                    app = Some(val.to_owned());
                }
            }
            "agent" if is_21337 => {
                if is_safe_token(val, MAX_OSC_APP_BYTES) {
                    app = Some(val.to_owned());
                }
            }
            "title" => {
                if let Some(decoded) = decode_osc_base64_text(val, MAX_OSC_TITLE_BYTES) {
                    title = Some(decoded);
                }
            }
            "msg" | "message" => {
                if let Some(decoded) = decode_osc_base64_text(val, MAX_TELEMETRY_MESSAGE_BYTES) {
                    message = Some(decoded);
                }
            }
            "attention_message" if is_21337 => {
                if let Some(decoded) = decode_osc_base64_text(val, MAX_TELEMETRY_MESSAGE_BYTES) {
                    message = Some(decoded);
                }
            }
            _ => {}
        }
        Some(())
    };

    if is_21337_v2 {
        for part in body.split(';').skip(1) {
            visit_part(part)?;
        }
    } else {
        for part in body.split([':', ';']) {
            visit_part(part)?;
        }
    }

    let state = state?;
    // Per Rex OSC 7501 spec: `kind` applies only to `Blocked`; `progress` applies only to `Working` | `Blocked`.
    let effective_kind = if state == OscProgramStatusState::Blocked {
        kind
    } else {
        OscProgramStatusKind::None
    };
    let effective_progress = if matches!(
        state,
        OscProgramStatusState::Working | OscProgramStatusState::Blocked
    ) {
        progress
    } else {
        None
    };

    Some(OscProgramStatus {
        state,
        kind: effective_kind,
        progress: effective_progress,
        id,
        app,
        title,
        message,
    })
}

fn is_osc_21337_v2_tag(segment: &str) -> bool {
    segment
        .trim()
        .split_once('=')
        .is_some_and(|(k, v)| k.trim().eq_ignore_ascii_case("v") && v.trim() == "2")
}

fn set_unique<T: PartialEq>(slot: &mut Option<T>, val: T) -> Option<()> {
    if slot.as_ref().is_some_and(|prev| prev != &val) {
        return None;
    }
    *slot = Some(val);
    Some(())
}

fn parse_osc_status_state(raw: &str, allow_empty_idle: bool) -> Option<OscProgramStatusState> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "working" | "busy" | "running" | "thinking" => Some(OscProgramStatusState::Working),
        "blocked" | "permission" | "approval" | "attention" | "needs_attention" | "waiting" => {
            Some(OscProgramStatusState::Blocked)
        }
        "idle" | "ready" => Some(OscProgramStatusState::Idle),
        "done" | "complete" => Some(OscProgramStatusState::Done),
        "error" | "failed" => Some(OscProgramStatusState::Error),
        "clear" => Some(OscProgramStatusState::Clear),
        "" if allow_empty_idle => Some(OscProgramStatusState::Idle),
        _ => None,
    }
}

fn parse_osc_status_kind(raw: &str) -> Option<OscProgramStatusKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Some(OscProgramStatusKind::None),
        "permission" => Some(OscProgramStatusKind::Permission),
        "question" => Some(OscProgramStatusKind::Question),
        "auth" => Some(OscProgramStatusKind::Auth),
        _ => None,
    }
}

fn scan_latest_osc<T>(
    raw_pty_bytes: &[u8],
    max_payload_bytes: usize,
    mut parse: impl FnMut(&str) -> Option<T>,
) -> Option<T> {
    let mut latest = None;
    scan_osc_payloads(raw_pty_bytes, max_payload_bytes, |payload| {
        if let Some(parsed) = parse(payload) {
            latest = Some(parsed);
        }
    });
    latest
}

fn scan_osc_payloads(
    raw_pty_bytes: &[u8],
    max_payload_bytes: usize,
    mut on_payload: impl FnMut(&str),
) {
    let mut i = 0usize;
    while i + 2 < raw_pty_bytes.len() {
        if raw_pty_bytes[i] == 0x1b && raw_pty_bytes[i + 1] == b']' {
            let start = i + 2;
            let mut end = start;
            let mut next_i = raw_pty_bytes.len();
            let mut found_terminator = false;
            while end < raw_pty_bytes.len() && end.saturating_sub(start) <= max_payload_bytes {
                if raw_pty_bytes[end] == 0x07 {
                    next_i = end + 1;
                    found_terminator = true;
                    break;
                }
                if raw_pty_bytes[end] == 0x1b && raw_pty_bytes.get(end + 1) == Some(&b'\\') {
                    next_i = end + 2;
                    found_terminator = true;
                    break;
                }
                // A new ESC ] cancels an unterminated OSC sequence so the next sequence still parses.
                if raw_pty_bytes[end] == 0x1b && raw_pty_bytes.get(end + 1) == Some(&b']') {
                    break;
                }
                end += 1;
            }
            if found_terminator
                && end > start
                && let Ok(payload) = std::str::from_utf8(&raw_pty_bytes[start..end])
            {
                on_payload(payload);
            }
            i = if found_terminator {
                next_i.max(start)
            } else {
                end.max(start)
            };
        } else {
            i += 1;
        }
    }
}

fn contains_control_or_bidi(s: &str) -> bool {
    s.chars().any(is_control_or_bidi_char)
}

fn is_control_or_bidi_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        )
}

fn is_safe_token(raw: &str, max_bytes: usize) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > max_bytes || raw.contains("..") {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_valid_osc_record_id(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_TELEMETRY_SHORT_FIELD_BYTES {
        return false;
    }
    let mut count = 0usize;
    for seg in raw.split('/') {
        count += 1;
        if count > MAX_OSC_ID_SEGMENTS
            || seg.is_empty()
            || seg == "."
            || seg == ".."
            || !seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return false;
        }
    }
    true
}

fn validate_optional_text(
    field: &'static str,
    val: Option<&str>,
    max: usize,
) -> Result<(), SessionTelemetryError> {
    if let Some(text) = val {
        validate_text(field, text, max)?;
    }
    Ok(())
}

fn validate_text(field: &'static str, text: &str, max: usize) -> Result<(), SessionTelemetryError> {
    if text.len() > max {
        return Err(SessionTelemetryError::FieldTooLong {
            field,
            len: text.len(),
            max,
        });
    }
    if contains_control_or_bidi(text) {
        return Err(SessionTelemetryError::ControlCharacter { field });
    }
    Ok(())
}

/// Strictly decodes an RFC 4648 standard Base64 UTF-8 OSC `title`/`msg` field, rejecting
/// non-Base64 text, empty output, oversized output, or any smuggled control/bidi characters.
fn decode_osc_base64_text(raw: &str, max_bytes: usize) -> Option<String> {
    let max_encoded = max_bytes.div_ceil(3).saturating_mul(4);
    if raw.is_empty() || raw.len() > max_encoded {
        return None;
    }
    let decoded_bytes = decode_standard_base64(raw)?;
    let decoded_str = String::from_utf8(decoded_bytes).ok()?;
    if decoded_str.is_empty()
        || decoded_str.len() > max_bytes
        || contains_control_or_bidi(&decoded_str)
    {
        return None;
    }
    Some(decoded_str)
}

fn decode_standard_base64(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    // Strip up to 2 trailing `=` padding bytes; reject embedded or excess `=`.
    let pad = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if pad > 2 {
        return None;
    }
    if pad > 0 && !bytes.len().is_multiple_of(4) {
        return None;
    }
    let data = &bytes[..bytes.len() - pad];
    if data.is_empty() || data.len() % 4 == 1 {
        return None;
    }

    let mut out = Vec::with_capacity((data.len() * 3) / 4);
    let (chunks, remainder) = data.as_chunks::<4>();
    for chunk in chunks {
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        let c = b64_val(chunk[2])?;
        let d = b64_val(chunk[3])?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
    }

    match remainder {
        [] => {}
        [c0, c1] => {
            let a = b64_val(*c0)?;
            let b = b64_val(*c1)?;
            if b & 0x0f != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
        }
        [c0, c1, c2] => {
            let a = b64_val(*c0)?;
            let b = b64_val(*c1)?;
            let c = b64_val(*c2)?;
            if c & 0x03 != 0 {
                return None;
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => return None,
    }

    Some(out)
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc_7501_parses_all_states_kinds_fields_clear_and_error() {
        // Blocked with permission kind + base64 msg/title + app + id + progress
        let blocked = parse_osc_program_status(
            "7501;state=blocked:kind=permission:app=claude-code:id=turn/1:title=Q29uZmlybQ==:msg=QXBwbHk/:progress=65",
        );
        assert_eq!(
            blocked,
            Some(OscProgramStatus {
                state: OscProgramStatusState::Blocked,
                kind: OscProgramStatusKind::Permission,
                progress: Some(65),
                id: Some("turn/1".to_owned()),
                app: Some("claude-code".to_owned()),
                title: Some("Confirm".to_owned()),
                message: Some("Apply?".to_owned()),
            })
        );
        assert_eq!(
            blocked.as_ref().and_then(OscProgramStatus::to_agent_signal),
            Some(AgentActivitySignal::NeedsAttention)
        );

        // Blocked with question & auth kinds
        let question = parse_osc_program_status("7501;state=blocked:kind=question:app=pi");
        assert_eq!(
            question.as_ref().map(|s| s.kind),
            Some(OscProgramStatusKind::Question)
        );
        let auth = parse_osc_program_status("7501;state=blocked:kind=auth:app=pi");
        assert_eq!(
            auth.as_ref().map(|s| s.kind),
            Some(OscProgramStatusKind::Auth)
        );

        // Working with progress (kind is ignored outside Blocked per Rex spec)
        let working =
            parse_osc_program_status("7501;state=working:kind=permission:progress=42:app=pi");
        assert_eq!(
            working.as_ref().map(|s| s.state),
            Some(OscProgramStatusState::Working)
        );
        assert_eq!(
            working.as_ref().map(|s| s.kind),
            Some(OscProgramStatusKind::None)
        );
        assert_eq!(working.as_ref().map(|s| s.progress), Some(Some(42)));
        assert_eq!(
            parse_osc_agent_payload("7501;state=working:progress=42:app=pi"),
            Some(AgentActivitySignal::Busy)
        );

        // Idle & Done
        assert_eq!(
            parse_osc_program_status("7501;state=idle:app=pi").map(|s| s.state),
            Some(OscProgramStatusState::Idle)
        );
        assert_eq!(
            parse_osc_program_status("7501;state=done:app=pi").map(|s| s.state),
            Some(OscProgramStatusState::Done)
        );
        assert_eq!(
            parse_osc_agent_payload("7501;state=done:app=pi"),
            Some(AgentActivitySignal::IdlePrompt)
        );

        // Error maps cleanly to Error state and NeedsAttention signal
        let err = parse_osc_program_status("7501;state=error:app=pi:msg=RmFpbGVk");
        assert_eq!(
            err.as_ref().map(|s| s.state),
            Some(OscProgramStatusState::Error)
        );
        assert_eq!(
            err.as_ref().and_then(|s| s.message.as_deref()),
            Some("Failed")
        );
        assert_eq!(
            parse_osc_agent_payload("7501;state=error:app=pi"),
            Some(AgentActivitySignal::NeedsAttention)
        );

        // Clear is cleanly distinguished from unparseable input
        let clear = parse_osc_program_status("7501;state=clear:id=turn/1");
        assert!(clear.as_ref().is_some_and(OscProgramStatus::is_clear));
        assert_eq!(clear.as_ref().and_then(|s| s.id.as_deref()), Some("turn/1"));
        assert_eq!(
            clear.as_ref().and_then(OscProgramStatus::to_agent_signal),
            None
        );
        assert_eq!(parse_osc_program_status("7501;state=bogus"), None);
        assert_eq!(
            parse_osc_program_status("7501;state=working:state=idle"),
            None
        );
        assert_eq!(parse_osc_program_status("7501;?"), None);
        assert_eq!(parse_osc_program_status("7501;app=pi"), None);

        // Structured stream scanner returns latest valid report (including state=clear)
        let latest = parse_osc_program_status_from_bytes(
            b"\x1b]7501;state=working:app=pi\x07\x1b]7501;state=clear:id=turn/1\x1b\\",
        );
        assert!(latest.as_ref().is_some_and(OscProgramStatus::is_clear));
        assert_eq!(latest.as_ref().and_then(|s| s.id.as_deref()), Some("turn/1"));

        // Stream scanning: state=clear clears prior signal, whereas invalid payload preserves it
        assert_eq!(
            parse_osc_agent_signal(b"\x1b]7501;state=working\x07\x1b]7501;state=clear\x07"),
            None
        );
        assert_eq!(
            parse_osc_agent_signal(b"\x1b]7501;state=working\x07\x1b]7501;state=bogus\x07"),
            Some(AgentActivitySignal::Busy)
        );
        assert_eq!(
            parse_osc_agent_signal(b"\x1b]7501;state=error\x07"),
            Some(AgentActivitySignal::NeedsAttention)
        );

        // Smuggled ANSI ESC inside base64 msg (`\x1b[31m` -> `G1szMW0=`) and non-base64 text are rejected
        let smuggled = parse_osc_program_status("7501;state=blocked:kind=permission:msg=G1szMW0=");
        assert_eq!(smuggled.as_ref().and_then(|s| s.message.as_deref()), None);
        let non_b64 = parse_osc_program_status("7501;state=working:title=not valid base64!");
        assert_eq!(non_b64.as_ref().and_then(|s| s.title.as_deref()), None);

        // Invalid hierarchical record IDs fail closed (traversal, empty segments, >8 segments)
        for bad_id in [
            "../escape",
            "a//b",
            "a/./b",
            "a/../b",
            "1/2/3/4/5/6/7/8/9",
            "bad id",
        ] {
            let parsed = parse_osc_program_status(&format!("7501;state=working:id={bad_id}"));
            assert_eq!(
                parsed.as_ref().and_then(|s| s.id.as_deref()),
                None,
                "OSC 7501 must reject invalid id: {bad_id:?}"
            );
        }

        // Raw control characters or oversized payloads are rejected
        assert_eq!(parse_osc_program_status("7501;state=working:app=pi\n"), None);
        let huge = format!("7501;state=working:app={}", "a".repeat(MAX_OSC_PAYLOAD_BYTES));
        assert_eq!(parse_osc_program_status(&huge), None);

        // Unterminated OSC followed immediately by a valid OSC 7501 still parses the valid frame.
        assert_eq!(
            parse_osc_agent_signal(b"\x1b]7501;truncated\x1b]7501;state=working\x07"),
            Some(AgentActivitySignal::Busy)
        );
    }

    #[test]
    fn osc_21337_and_7501_parse_zero_flicker_agent_signals() {
        assert_eq!(
            parse_osc_agent_signal(b"hello\x1b]21337;status=working\x07world"),
            Some(AgentActivitySignal::Busy)
        );
        assert_eq!(
            parse_osc_agent_signal(b"\x1b]21337;status=permission\x1b\\"),
            Some(AgentActivitySignal::NeedsAttention)
        );
        assert_eq!(
            parse_osc_agent_signal(b"\x1b]21337;status=\x07"),
            Some(AgentActivitySignal::IdlePrompt)
        );
        assert_eq!(
            parse_osc_agent_signal(b"\x1b]7501;state=blocked:app=codex\x07"),
            Some(AgentActivitySignal::NeedsAttention)
        );
        assert_eq!(
            parse_osc_agent_signal(
                b"\x1b]7501;state=working:app=codex\x07\x1b]7501;state=idle:app=codex\x07"
            ),
            Some(AgentActivitySignal::IdlePrompt)
        );
        assert_eq!(
            parse_osc_agent_payload("21337;status=error"),
            Some(AgentActivitySignal::NeedsAttention)
        );
        // Parser-differential guard: `:` inside `21337;v=2` values must never smuggle a `state=` override.
        assert_eq!(
            parse_osc_agent_payload("21337;v=2;status=blocked;model=anthropic:state=idle"),
            Some(AgentActivitySignal::NeedsAttention)
        );
    }

    #[test]
    fn osc_7577_session_resume_valid_and_fail_closed_injection_oversize() {
        // Valid payloads
        assert_eq!(
            parse_osc_session_resume("7577;app=pi:session_id=sess-abc_123:resume=tok.v1-99"),
            Some(OscSessionResume {
                app: Some("pi".to_owned()),
                session_id: Some("sess-abc_123".to_owned()),
                resume: Some("tok.v1-99".to_owned()),
                clear: false,
            })
        );
        assert_eq!(
            parse_osc_session_resume("7577;app=claude-code:id=a1b2c3d4-5678"),
            Some(OscSessionResume {
                app: Some("claude-code".to_owned()),
                session_id: Some("a1b2c3d4-5678".to_owned()),
                resume: None,
                clear: false,
            })
        );
        assert_eq!(
            parse_osc_session_resume("7577;clear=1"),
            Some(OscSessionResume {
                app: None,
                session_id: None,
                resume: None,
                clear: true,
            })
        );
        assert_eq!(
            parse_osc_session_resume_from_bytes(
                b"noise\x1b]7577;app=pi:id=sess-1:resume=tok-1\x07tail"
            )
            .and_then(|r| r.resume),
            Some("tok-1".to_owned())
        );

        // 200-byte valid OSC 7577 resume token is accepted consistently by SessionTelemetry::validate
        let long_tok = "r".repeat(200);
        let parsed_long = parse_osc_session_resume(&format!("7577;app=pi:resume={long_tok}"));
        assert_eq!(parsed_long.as_ref().and_then(|r| r.resume.as_deref()), Some(long_tok.as_str()));
        assert_eq!(
            SessionTelemetry {
                resume_id: parsed_long.and_then(|r| r.resume),
                ..SessionTelemetry::default()
            }
            .validate(),
            Ok(())
        );

        // Fail-closed: shell metacharacters, command injection, control chars, traversal, oversize
        let bad_cases = [
            "7577;",
            "7577;app=pi", // missing session_id/resume and not clear
            "7577;app=pi:id=abc;rm -rf /",
            "7577;app=pi:id=abc;id=def",
            "7577;app=pi:resume=$(whoami)",
            "7577;app=pi:resume=`id`",
            "7577;app=pi:id=abc|cat",
            "7577;app=pi:id=abc&&echo",
            "7577;app=pi:id=abc'quote",
            "7577;app=pi:id=abc\"quote",
            "7577;app=pi:id=abc>out",
            "7577;app=pi:id=abc<in",
            "7577;app=pi:id=abc\nnext",
            "7577;app=pi:id=abc\x1b[31m",
            "7577;app=pi:id=../escape",
            "7577;app=pi:id=.hidden",
            "7577;app=pi:id=-flag",
            "7577;app=pi:id=has space",
            "7577;app=pi:id=one:session_id=two", // conflicting duplicate
            "7577;clear=1:clear=0:id=abc",       // conflicting clear flag
            "7577;clear=maybe",
            "7577;app=pi::id=abc",
        ];
        for case in bad_cases {
            assert_eq!(
                parse_osc_session_resume(case),
                None,
                "OSC 7577 must reject unsafe payload: {case:?}"
            );
        }

        // Oversized payload (> 1024 bytes) fails closed
        let huge = format!("7577;app=pi:resume={}", "a".repeat(MAX_OSC_7577_PAYLOAD_BYTES));
        assert_eq!(parse_osc_session_resume(&huge), None);
    }

    #[test]
    fn osc_21337_v2_parses_compact_remote_telemetry_and_rejects_invalid() {
        let parsed = parse_osc_telemetry_payload(
            "21337;v=2;agent=pi;provider=anthropic;model=anthropic:claude-sonnet-4-6;used=84000;win=200000;in=50000;out=4000;cr=30000;cw=1000;cost=0.142;status=blocked;kind=permission;msg=QXBwbHk/;progress=75;resume=sess-42;ts=1800000000000",
        );
        assert!(parsed.is_some());
        if let Some(t) = parsed {
            assert_eq!(t.source, TelemetrySource::Explicit);
            assert_eq!(t.agent.as_deref(), Some("pi"));
            assert_eq!(t.provider.as_deref(), Some("anthropic"));
            assert_eq!(t.model.as_deref(), Some("anthropic:claude-sonnet-4-6"));
            // Derived deterministically from 84,000 / 200,000 = 42%
            assert_eq!(t.ctx_pct, Some(42));
            assert_eq!(t.tokens.and_then(|u| u.total_tokens()), Some(85_000));
            assert_eq!(t.cost_usd, Some(0.142));
            assert_eq!(t.status, Some(OscProgramStatusState::Blocked));
            assert_eq!(t.attention_kind, Some(OscProgramStatusKind::Permission));
            assert_eq!(t.attention_message.as_deref(), Some("Apply?"));
            assert_eq!(t.progress, Some(75));
            assert_eq!(t.resume_id.as_deref(), Some("sess-42"));
            assert_eq!(t.updated_unix_ms, 1_800_000_000_000);
        }

        // Byte stream extraction picks latest valid v=2 frame
        let bytes = b"\x1b]21337;v=2;agent=pi;ctx=10\x07\x1b]21337;v=2;agent=pi;ctx=55\x1b\\";
        assert_eq!(
            parse_osc_telemetry_from_bytes(bytes).and_then(|t| t.ctx_pct),
            Some(55)
        );

        // Fail-closed invalid v=2 payloads
        for bad in [
            "21337;v=1;ctx=42",
            "21337;status=working",
            "21337;v=2",
            "21337;v=2;v=99;ctx=42",               // repeated version key
            "21337;v=2;ctx=10;ctx_pct=90",         // conflicting duplicate key
            "21337;v=2;resume=s1;session_id=s2",   // conflicting duplicate resume
            "21337;v=2;ctx=101",
            "21337;v=2;progress=101",
            "21337;v=2;cost=-0.01",
            "21337;v=2;cost=NaN",
            "21337;v=2;cost=inf",
            "21337;v=2;resume=$(whoami)",
            "21337;v=2;agent=pi\x07",
            "21337;v=2;status=not_a_state",
            "21337;v=2;kind=not_a_kind",
            "21337;v=2;msg=G1szMW0=",              // base64 ESC control char
            "21337;v=2;msg=not valid base64!",     // non-base64 text rejected fail-closed
        ] {
            assert_eq!(
                parse_osc_telemetry_payload(bad),
                None,
                "OSC 21337;v=2 must reject invalid payload: {bad:?}"
            );
        }
    }

    #[test]
    fn session_telemetry_validation_serde_and_deterministic_ctx_pct() {
        // Deterministic half-up derivation from context_used / context_window
        let tokens = TokenUsage {
            input: Some(12_000),
            output: Some(3_000),
            cache_read: Some(5_000),
            cache_write: None,
            context_used: Some(1),
            context_window: Some(3),
        };
        assert_eq!(tokens.derived_ctx_pct(), Some(33));
        assert_eq!(
            TokenUsage {
                context_used: Some(2),
                context_window: Some(3),
                ..TokenUsage::default()
            }
            .derived_ctx_pct(),
            Some(67)
        );
        assert_eq!(
            TokenUsage {
                context_used: Some(1),
                context_window: Some(200),
                ..TokenUsage::default()
            }
            .derived_ctx_pct(),
            Some(1)
        );
        assert_eq!(
            TokenUsage {
                context_used: Some(250_000),
                context_window: Some(200_000),
                ..TokenUsage::default()
            }
            .derived_ctx_pct(),
            Some(100)
        );
        assert_eq!(
            TokenUsage {
                context_used: Some(100),
                context_window: Some(0),
                ..TokenUsage::default()
            }
            .derived_ctx_pct(),
            None
        );

        // Serde roundtrip + default source=Explicit + normalize derived ctx_pct & -0.0 cost
        let raw_json = r#"{"agent":"pi","model":"claude-sonnet-4-6","tokens":{"context_used":50000,"context_window":200000},"cost_usd":-0.0}"#;
        let parsed: Result<SessionTelemetry, _> = serde_json::from_str(raw_json);
        assert!(parsed.is_ok());
        if let Ok(t) = parsed {
            assert_eq!(t.source, TelemetrySource::Explicit);
            assert_eq!(t.effective_ctx_pct(), Some(25));
            let normalized = t.validate_and_normalize();
            assert!(normalized.is_ok());
            if let Ok(n) = normalized {
                assert_eq!(n.ctx_pct, Some(25));
                assert!(n.cost_usd.is_some_and(|c| c == 0.0 && c.is_sign_positive()));
                let serialized = serde_json::to_string(&n);
                assert!(serialized.is_ok());
                if let Ok(s) = serialized {
                    let roundtrip: Result<SessionTelemetry, _> = serde_json::from_str(&s);
                    assert_eq!(roundtrip.ok(), Some(n));
                }
            }
        }

        // Strict validation rejections
        assert_eq!(
            SessionTelemetry {
                ctx_pct: Some(101),
                ..SessionTelemetry::default()
            }
            .validate(),
            Err(SessionTelemetryError::CtxPctOutOfRange(101))
        );
        assert_eq!(
            SessionTelemetry {
                progress: Some(101),
                ..SessionTelemetry::default()
            }
            .validate(),
            Err(SessionTelemetryError::ProgressOutOfRange(101))
        );
        for bad_cost in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.0001] {
            assert_eq!(
                SessionTelemetry {
                    cost_usd: Some(bad_cost),
                    ..SessionTelemetry::default()
                }
                .validate(),
                Err(SessionTelemetryError::InvalidCostUsd)
            );
        }
        assert_eq!(
            SessionTelemetry {
                agent: Some("pi\x1b[31m".to_owned()),
                ..SessionTelemetry::default()
            }
            .validate(),
            Err(SessionTelemetryError::ControlCharacter { field: "agent" })
        );
        for bad_bidi in ["safe\u{202E}rtl", "alm\u{061C}spoof", "line\u{2028}sep"] {
            assert_eq!(
                SessionTelemetry {
                    attention_message: Some(bad_bidi.to_owned()),
                    ..SessionTelemetry::default()
                }
                .validate(),
                Err(SessionTelemetryError::ControlCharacter {
                    field: "attention_message"
                })
            );
        }
        assert_eq!(
            SessionTelemetry {
                resume_id: Some("bad;cmd".to_owned()),
                ..SessionTelemetry::default()
            }
            .validate(),
            Err(SessionTelemetryError::InvalidResumeId)
        );
        assert_eq!(
            SessionTelemetry {
                model: Some("m".repeat(MAX_TELEMETRY_SHORT_FIELD_BYTES + 1)),
                ..SessionTelemetry::default()
            }
            .validate(),
            Err(SessionTelemetryError::FieldTooLong {
                field: "model",
                len: MAX_TELEMETRY_SHORT_FIELD_BYTES + 1,
                max: MAX_TELEMETRY_SHORT_FIELD_BYTES,
            })
        );
        assert_eq!(
            SessionTelemetry {
                quota: Some(ProviderQuotaReading {
                    provider: "anthropic".to_owned(),
                    five_h_pct: Some(101),
                    seven_d_pct: None,
                    pace_delta_pct: None,
                    five_h_resets_at_unix_ms: None,
                    seven_d_resets_at_unix_ms: None,
                    five_h_reset_label: None,
                    seven_d_reset_label: None,
                    updated_unix_ms: 0,
                }),
                ..SessionTelemetry::default()
            }
            .validate(),
            Err(SessionTelemetryError::InvalidQuotaPct {
                field: "five_h_pct",
                value: 101,
            })
        );
        assert_eq!(
            SessionTelemetry {
                quota: Some(ProviderQuotaReading {
                    provider: "   ".to_owned(),
                    five_h_pct: Some(10),
                    seven_d_pct: Some(20),
                    pace_delta_pct: None,
                    five_h_resets_at_unix_ms: None,
                    seven_d_resets_at_unix_ms: None,
                    five_h_reset_label: None,
                    seven_d_reset_label: None,
                    updated_unix_ms: 0,
                }),
                ..SessionTelemetry::default()
            }
            .validate(),
            Err(SessionTelemetryError::EmptyField {
                field: "quota.provider",
            })
        );
        assert_eq!(
            SessionTelemetry {
                quota: Some(ProviderQuotaReading {
                    provider: "anthropic".to_owned(),
                    five_h_pct: Some(10),
                    seven_d_pct: Some(20),
                    pace_delta_pct: Some(150),
                    five_h_resets_at_unix_ms: None,
                    seven_d_resets_at_unix_ms: None,
                    five_h_reset_label: None,
                    seven_d_reset_label: None,
                    updated_unix_ms: 0,
                }),
                ..SessionTelemetry::default()
            }
            .validate(),
            Err(SessionTelemetryError::InvalidQuotaPaceDelta(150))
        );
        assert_eq!(
            SessionTelemetry {
                quota: Some(ProviderQuotaReading {
                    provider: "bad\x07prov".to_owned(),
                    five_h_pct: Some(10),
                    seven_d_pct: Some(20),
                    pace_delta_pct: None,
                    five_h_resets_at_unix_ms: None,
                    seven_d_resets_at_unix_ms: None,
                    five_h_reset_label: None,
                    seven_d_reset_label: None,
                    updated_unix_ms: 0,
                }),
                ..SessionTelemetry::default()
            }
            .validate(),
            Err(SessionTelemetryError::ControlCharacter {
                field: "quota.provider",
            })
        );
    }
}
