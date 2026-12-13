//! Canonical domain model for `owo-authd`: the 9 fleet auth providers, 3-tier switch
//! classification, configurable `auth.enabled_providers` / `auth.switch_confirm`, strict
//! `host_id` scoping via `owo-ctl`, and tunnel `reconnecting` state machine types.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use owo_ctl::{validate_host_id, RESERVED_HOST_ALL, RESERVED_HOST_LOCAL};
use serde::{Deserialize, Serialize};

use crate::error::AuthError;

/// Canonical `service_id` registered with `owod` (`owo auth ...`, `owo_auth_*` MCP tools,
/// and `auth.*` config write ownership).
pub const AUTH_SERVICE_ID: &str = "auth";

/// All 9 supported fleet authentication providers in canonical display order.
pub const ALL_PROVIDERS: [AuthProvider; 9] = [
    AuthProvider::Gh,
    AuthProvider::Aws,
    AuthProvider::Tailscale,
    AuthProvider::Agy,
    AuthProvider::Gemini,
    AuthProvider::Claude,
    AuthProvider::Codex,
    AuthProvider::Kimi,
    AuthProvider::Grok,
];

/// Supported fleet authentication providers (`auth.enabled_providers`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthProvider {
    Gh,
    Aws,
    Tailscale,
    Agy,
    Gemini,
    Claude,
    Codex,
    Kimi,
    Grok,
}

impl AuthProvider {
    /// Canonical lowercase wire identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gh => "gh",
            Self::Aws => "aws",
            Self::Tailscale => "tailscale",
            Self::Agy => "agy",
            Self::Gemini => "gemini",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Kimi => "kimi",
            Self::Grok => "grok",
        }
    }

    /// 3-tier switching classification for this provider (`v2-master.md` §8).
    #[must_use]
    pub const fn switch_tier(self) -> SwitchTier {
        match self {
            Self::Gh | Self::Aws | Self::Tailscale => SwitchTier::Tier1Instant,
            Self::Agy | Self::Gemini | Self::Claude | Self::Kimi | Self::Grok => {
                SwitchTier::Tier2Resume
            }
            Self::Codex => SwitchTier::Tier3Handoff,
        }
    }

    /// Returns `true` when switching this provider affects active SSH/SSM/tailnet tunnels
    /// and therefore transitions the host tunnel state through `reconnecting`.
    #[must_use]
    pub const fn affects_tunnel(self) -> bool {
        matches!(self, Self::Aws | Self::Tailscale)
    }

    /// Default environment variable name used when injecting a Keychain credential directly
    /// into a child process environment (`v2-master.md` §3.3, `v2-auth-feasibility.html`).
    #[must_use]
    pub const fn child_env_var(self) -> &'static str {
        match self {
            Self::Gh => "GH_TOKEN",
            Self::Aws => "AWS_PROFILE",
            Self::Tailscale => "TS_AUTHKEY",
            Self::Agy | Self::Gemini => "GEMINI_API_KEY",
            Self::Claude => "ANTHROPIC_API_KEY",
            Self::Codex => "OPENAI_API_KEY",
            Self::Kimi => "KIMI_API_KEY",
            Self::Grok => "XAI_API_KEY",
        }
    }
}

impl fmt::Display for AuthProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AuthProvider {
    type Err = AuthError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "gh" => Ok(Self::Gh),
            "aws" => Ok(Self::Aws),
            "tailscale" => Ok(Self::Tailscale),
            "agy" => Ok(Self::Agy),
            "gemini" => Ok(Self::Gemini),
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "kimi" => Ok(Self::Kimi),
            "grok" => Ok(Self::Grok),
            other => Err(AuthError::InvalidParams(format!(
                "unknown auth provider '{other}'; expected one of: gh, aws, tailscale, agy, gemini, claude, codex, kimi, grok"
            ))),
        }
    }
}

/// 3-tier fleet authentication switch classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchTier {
    /// Instant zero-restart switch (`gh`, `aws`, `tailscale`).
    Tier1Instant,
    /// Cross-account Agent Handoff Markdown flow; same-account refresh supports `--resume`
    /// (`agy`, `gemini`, `claude`, `kimi`, `grok`).
    Tier2Resume,
    /// Stop -> swap `CODEX_HOME` -> fresh session + Agent Handoff Markdown flow (`codex`).
    Tier3Handoff,
}

impl SwitchTier {
    /// Canonical lowercase wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tier1Instant => "tier1_instant",
            Self::Tier2Resume => "tier2_resume",
            Self::Tier3Handoff => "tier3_handoff",
        }
    }

    /// Returns `true` for Tier 2 and Tier 3 switches that emit Agent Handoff Markdown and
    /// respect the `auth.switch_confirm` gate.
    #[must_use]
    pub const fn requires_handoff(self) -> bool {
        matches!(self, Self::Tier2Resume | Self::Tier3Handoff)
    }
}

impl FromStr for SwitchTier {
    type Err = AuthError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "tier1_instant" => Ok(Self::Tier1Instant),
            "tier2_resume" => Ok(Self::Tier2Resume),
            "tier3_handoff" => Ok(Self::Tier3Handoff),
            other => Err(AuthError::InvalidParams(format!(
                "invalid switch tier '{other}'"
            ))),
        }
    }
}

/// Convenience helper returning the [`SwitchTier`] for a provider name string.
#[must_use]
pub fn switch_tier_for_provider(provider: &str) -> Option<SwitchTier> {
    AuthProvider::from_str(provider)
        .ok()
        .map(AuthProvider::switch_tier)
}

/// Runtime configuration mirrored from `owod` (`auth.enabled_providers`, `auth.switch_confirm`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthConfig {
    pub enabled_providers: BTreeSet<AuthProvider>,
    pub switch_confirm: bool,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            enabled_providers: ALL_PROVIDERS.into_iter().collect(),
            switch_confirm: true,
        }
    }
}

impl AuthConfig {
    /// Constructs an [`AuthConfig`] from wire provider names, failing closed on unknown names.
    pub fn from_provider_names<I, S>(names: I, switch_confirm: bool) -> Result<Self, AuthError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut enabled_providers = BTreeSet::new();
        for name in names {
            let provider = AuthProvider::from_str(name.as_ref())?;
            enabled_providers.insert(provider);
        }
        Ok(Self {
            enabled_providers,
            switch_confirm,
        })
    }

    /// Returns `true` if `provider` is enabled under `auth.enabled_providers`.
    #[must_use]
    pub fn is_provider_enabled(&self, provider: AuthProvider) -> bool {
        self.enabled_providers.contains(&provider)
    }

    /// Returns canonical sorted provider names for wire serialization.
    #[must_use]
    pub fn enabled_provider_names(&self) -> Vec<String> {
        self.enabled_providers
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect()
    }
}

/// Auth health status for a metadata profile row (`v2-master.md` §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileStatus {
    Fresh,
    Expiring,
    NeedsLogin,
    Reconnecting,
    Unknown,
}

impl ProfileStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Expiring => "expiring",
            Self::NeedsLogin => "needs_login",
            Self::Reconnecting => "reconnecting",
            Self::Unknown => "unknown",
        }
    }
}

impl FromStr for ProfileStatus {
    type Err = AuthError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "fresh" => Ok(Self::Fresh),
            "expiring" => Ok(Self::Expiring),
            "needs_login" => Ok(Self::NeedsLogin),
            "reconnecting" => Ok(Self::Reconnecting),
            "unknown" => Ok(Self::Unknown),
            other => Err(AuthError::InvalidParams(format!(
                "invalid profile status '{other}'"
            ))),
        }
    }
}

/// Explicit tunnel connectivity state for tunnel-affecting providers (`aws`, `tailscale`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelState {
    Connected,
    Reconnecting,
    Disconnected,
}

impl TunnelState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Reconnecting => "reconnecting",
            Self::Disconnected => "disconnected",
        }
    }
}

impl FromStr for TunnelState {
    type Err = AuthError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "connected" => Ok(Self::Connected),
            "reconnecting" => Ok(Self::Reconnecting),
            "disconnected" => Ok(Self::Disconnected),
            other => Err(AuthError::InvalidParams(format!(
                "invalid tunnel state '{other}'"
            ))),
        }
    }
}

/// Persisted metadata-only auth profile record (NEVER contains raw credentials).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRecord {
    pub host_id: String,
    pub provider: AuthProvider,
    pub profile: String,
    pub account_label: String,
    pub status: ProfileStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keychain_ref: Option<String>,
    pub is_active: bool,
    pub updated_at_unix_ms: u64,
}

/// Metadata record for an active agent session scoped to `(host_id, provider)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub host_id: String,
    pub session_id: String,
    pub provider: AuthProvider,
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_session_ref: Option<String>,
    pub state: String,
    pub updated_at_unix_ms: u64,
}

/// Lifecycle state of a Tier 2/3 Agent Handoff switch request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffStatus {
    PendingConfirm,
    Confirmed,
    AutoConfirmed,
    Cancelled,
}

impl HandoffStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PendingConfirm => "pending_confirm",
            Self::Confirmed => "confirmed",
            Self::AutoConfirmed => "auto_confirmed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl FromStr for HandoffStatus {
    type Err = AuthError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending_confirm" => Ok(Self::PendingConfirm),
            "confirmed" => Ok(Self::Confirmed),
            "auto_confirmed" => Ok(Self::AutoConfirmed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(AuthError::InvalidParams(format!(
                "invalid handoff status '{other}'"
            ))),
        }
    }
}

/// Persisted Tier 2/3 Agent Handoff record (metadata + redacted Markdown flow).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffRecord {
    pub handoff_id: String,
    pub host_id: String,
    pub provider: AuthProvider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_profile: Option<String>,
    pub to_profile: String,
    pub tier: SwitchTier,
    pub status: HandoffStatus,
    pub handoff_markdown: String,
    pub created_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at_unix_ms: Option<u64>,
}

/// Persisted tunnel connectivity state scoped by `(host_id, provider)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelRecord {
    pub host_id: String,
    pub provider: AuthProvider,
    pub state: TunnelState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub updated_at_unix_ms: u64,
}

/// Outcome status for an `auth.switch` or `auth.switch_confirm` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchStatus {
    Completed,
    AwaitingConfirmation,
    Cancelled,
}

/// Structured result returned by `auth.switch` and `auth.switch_confirm`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchResult {
    pub host_id: String,
    pub provider: AuthProvider,
    pub tier: SwitchTier,
    pub target_profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_profile: Option<String>,
    pub applied: bool,
    pub status: SwitchStatus,
    pub requires_confirm: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<HandoffRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<TunnelRecord>,
}

/// Validates a concrete single-host `host_id` using `owo-ctl` validators.
///
/// Permits `"local"` and valid remote host IDs; rejects `"all"` and invalid identifiers.
pub fn validate_concrete_host_id(host_id: Option<&str>) -> Result<String, AuthError> {
    let resolved = host_id.unwrap_or(RESERVED_HOST_LOCAL);
    if resolved == RESERVED_HOST_ALL {
        return Err(AuthError::InvalidParams(
            "host_id 'all' is forbidden for single-host mutations; specify a concrete host_id"
                .to_owned(),
        ));
    }
    validate_host_id(resolved, true).map_err(|err| AuthError::InvalidParams(err.to_string()))?;
    Ok(resolved.to_owned())
}

/// Validates a query/filter `host_id` (`"local"`, `"all"`, or a concrete remote host ID).
pub fn validate_query_host_id(host_id: Option<&str>) -> Result<String, AuthError> {
    let resolved = host_id.unwrap_or(RESERVED_HOST_LOCAL);
    validate_host_id(resolved, true).map_err(|err| AuthError::InvalidParams(err.to_string()))?;
    Ok(resolved.to_owned())
}

/// Validates an identifier slug (`profile`, `session_id`, `handoff_id`, `switch_id`).
pub fn validate_slug(field: &str, value: &str) -> Result<(), AuthError> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return Err(AuthError::InvalidParams(format!(
            "{field} length must be 1..=64 bytes"
        )));
    }
    let first = bytes[0];
    if !first.is_ascii_alphanumeric() {
        return Err(AuthError::InvalidParams(format!(
            "{field} '{value}' must start with an ASCII letter or digit"
        )));
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@' | b':'))
    {
        return Err(AuthError::InvalidParams(format!(
            "{field} '{value}' contains forbidden characters"
        )));
    }
    crate::secret_guard::reject_raw_credentials(field, value)?;
    Ok(())
}
