//! Canonical domain model for `owo-authd`: decoupled [`ProviderId`] + [`ProviderKind`]
//! (`InfraCli` | `ModelApi` | `CloudAuth` | `AgentSession`), 3-tier switch classification,
//! configurable `auth.enabled_providers` / `auth.switch_confirm`, strict `host_id` scoping
//! via `owo-ctl`, and tunnel `reconnecting` state machine types.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use owo_ctl::agent_profile::AuthSwitchTier;
use owo_ctl::{validate_host_id, RESERVED_HOST_ALL, RESERVED_HOST_LOCAL};
use serde::{Deserialize, Serialize};

use crate::error::AuthError;

/// Canonical 3-tier fleet authentication switch classification shared across workspace crates.
pub type SwitchTier = AuthSwitchTier;

/// Canonical `service_id` registered with `owod` (`owo auth ...`, `owo_auth_*` MCP tools,
/// and `auth.*` config write ownership).
pub const AUTH_SERVICE_ID: &str = "auth";

/// Orthogonal provider category separating infra CLIs, decoupled model API keys,
/// cloud IAM auth, and legacy agent-binary sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// Local infrastructure CLI login (`gh`, `aws`, `tailscale`).
    InfraCli,
    /// Decoupled model API key or local endpoint (`anthropic`, `openai`, `google`,
    /// `openrouter`, `xai`, `kimi`, `local`).
    ModelApi,
    /// Cloud IAM / ADC configuration (`bedrock`, `vertex`).
    CloudAuth,
    /// Legacy agent-binary session (`agy`, `gemini`, `claude`, `codex`, `grok`).
    AgentSession,
}

impl ProviderKind {
    /// Canonical lowercase wire identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InfraCli => "infra_cli",
            Self::ModelApi => "model_api",
            Self::CloudAuth => "cloud_auth",
            Self::AgentSession => "agent_session",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderKind {
    type Err = AuthError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "infra_cli" => Ok(Self::InfraCli),
            "model_api" => Ok(Self::ModelApi),
            "cloud_auth" => Ok(Self::CloudAuth),
            "agent_session" => Ok(Self::AgentSession),
            other => Err(AuthError::InvalidParams(format!(
                "unknown provider_kind '{other}'; expected one of: infra_cli, model_api, cloud_auth, agent_session"
            ))),
        }
    }
}

/// All 17 supported fleet authentication providers in canonical display order.
pub const ALL_PROVIDERS: [ProviderId; 17] = [
    ProviderId::Gh,
    ProviderId::Aws,
    ProviderId::Tailscale,
    ProviderId::Anthropic,
    ProviderId::Openai,
    ProviderId::Google,
    ProviderId::Bedrock,
    ProviderId::Vertex,
    ProviderId::Openrouter,
    ProviderId::Xai,
    ProviderId::Kimi,
    ProviderId::Local,
    ProviderId::Agy,
    ProviderId::Gemini,
    ProviderId::Claude,
    ProviderId::Codex,
    ProviderId::Grok,
];

/// The 9 legacy fleet authentication providers preserved with 100% Keychain compatibility.
pub const LEGACY_PROVIDERS: [ProviderId; 9] = [
    ProviderId::Gh,
    ProviderId::Aws,
    ProviderId::Tailscale,
    ProviderId::Agy,
    ProviderId::Gemini,
    ProviderId::Claude,
    ProviderId::Codex,
    ProviderId::Kimi,
    ProviderId::Grok,
];

/// Supported fleet authentication providers (`auth.enabled_providers`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    // InfraCli
    Gh,
    Aws,
    Tailscale,
    // ModelApi
    Anthropic,
    Openai,
    Google,
    Openrouter,
    Xai,
    Kimi,
    Local,
    // CloudAuth
    Bedrock,
    Vertex,
    // Legacy AgentSession
    Agy,
    Gemini,
    Claude,
    Codex,
    Grok,
}

/// Backward-compatible alias for [`ProviderId`].
pub type AuthProvider = ProviderId;

impl ProviderId {
    /// Canonical lowercase wire identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gh => "gh",
            Self::Aws => "aws",
            Self::Tailscale => "tailscale",
            Self::Anthropic => "anthropic",
            Self::Openai => "openai",
            Self::Google => "google",
            Self::Bedrock => "bedrock",
            Self::Vertex => "vertex",
            Self::Openrouter => "openrouter",
            Self::Xai => "xai",
            Self::Kimi => "kimi",
            Self::Local => "local",
            Self::Agy => "agy",
            Self::Gemini => "gemini",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Grok => "grok",
        }
    }

    /// Orthogonal category for this provider (`InfraCli`, `ModelApi`, `CloudAuth`, `AgentSession`).
    #[must_use]
    pub const fn kind(self) -> ProviderKind {
        match self {
            Self::Gh | Self::Aws | Self::Tailscale => ProviderKind::InfraCli,
            Self::Anthropic
            | Self::Openai
            | Self::Google
            | Self::Openrouter
            | Self::Xai
            | Self::Kimi
            | Self::Local => ProviderKind::ModelApi,
            Self::Bedrock | Self::Vertex => ProviderKind::CloudAuth,
            Self::Agy | Self::Gemini | Self::Claude | Self::Codex | Self::Grok => {
                ProviderKind::AgentSession
            }
        }
    }

    /// 3-tier switching classification for this provider (`v2-master.md` §8), matching
    /// [`owo_ctl::agent_profile::AuthSwitchTier::default_for_provider`].
    #[must_use]
    pub const fn switch_tier(self) -> SwitchTier {
        match self {
            Self::Gh | Self::Aws | Self::Tailscale => SwitchTier::Tier1Instant,
            Self::Agy | Self::Gemini | Self::Claude => SwitchTier::Tier2Handoff,
            Self::Anthropic
            | Self::Openai
            | Self::Google
            | Self::Bedrock
            | Self::Vertex
            | Self::Openrouter
            | Self::Xai
            | Self::Kimi
            | Self::Local
            | Self::Codex
            | Self::Grok => SwitchTier::Tier3Handoff,
        }
    }

    /// Returns `true` when switching this provider affects active SSH/SSM/tailnet tunnels
    /// and therefore transitions the host tunnel state through `reconnecting`.
    #[must_use]
    pub const fn affects_tunnel(self) -> bool {
        matches!(self, Self::Aws | Self::Tailscale)
    }

    /// Default environment variable name used when injecting a Keychain credential or
    /// primary endpoint/profile directly into a child process environment.
    #[must_use]
    pub const fn child_env_var(self) -> &'static str {
        match self {
            Self::Gh => "GH_TOKEN",
            Self::Aws | Self::Bedrock => "AWS_PROFILE",
            Self::Tailscale => "TS_AUTHKEY",
            Self::Anthropic | Self::Claude => "ANTHROPIC_API_KEY",
            Self::Openai | Self::Codex => "OPENAI_API_KEY",
            Self::Google | Self::Agy | Self::Gemini => "GEMINI_API_KEY",
            Self::Vertex => "GOOGLE_CLOUD_PROJECT",
            Self::Openrouter => "OPENROUTER_API_KEY",
            Self::Xai | Self::Grok => "XAI_API_KEY",
            Self::Kimi => "MOONSHOT_API_KEY",
            Self::Local => "OPENAI_BASE_URL",
        }
    }

    /// Canonical non-secret environment variable keys associated with this provider.
    #[must_use]
    pub const fn non_secret_env_keys(self) -> &'static [&'static str] {
        match self {
            Self::Aws | Self::Bedrock => &["AWS_PROFILE", "AWS_REGION"],
            Self::Vertex => &["GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION"],
            Self::Local => &["OPENAI_BASE_URL", "OLLAMA_HOST"],
            Self::Claude => &["CLAUDE_CONFIG_DIR"],
            Self::Codex => &["CODEX_HOME"],
            _ => &[],
        }
    }

    /// Returns `true` when this provider is probed via a read-only CLI command (`InfraCli` or
    /// legacy `AgentSession`), and `false` for `ModelApi` / `CloudAuth` providers probed via
    /// Keychain presence + `expires_at_unix_ms` + non-secret metadata.
    #[must_use]
    pub const fn uses_cli_probe(self) -> bool {
        matches!(self.kind(), ProviderKind::InfraCli | ProviderKind::AgentSession)
    }
}

impl AsRef<str> for ProviderId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderId {
    type Err = AuthError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "gh" => Ok(Self::Gh),
            "aws" => Ok(Self::Aws),
            "tailscale" => Ok(Self::Tailscale),
            "anthropic" => Ok(Self::Anthropic),
            "openai" => Ok(Self::Openai),
            "google" => Ok(Self::Google),
            "bedrock" => Ok(Self::Bedrock),
            "vertex" => Ok(Self::Vertex),
            "openrouter" => Ok(Self::Openrouter),
            "xai" => Ok(Self::Xai),
            "kimi" => Ok(Self::Kimi),
            "local" => Ok(Self::Local),
            "agy" => Ok(Self::Agy),
            "gemini" => Ok(Self::Gemini),
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "grok" => Ok(Self::Grok),
            other => Err(AuthError::InvalidParams(format!(
                "unknown auth provider '{other}'; expected one of: gh, aws, tailscale, anthropic, openai, google, bedrock, vertex, openrouter, xai, kimi, local, agy, gemini, claude, codex, grok"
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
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
