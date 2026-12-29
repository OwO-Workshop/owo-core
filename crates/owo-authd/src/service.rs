//! Core `owo-authd` domain service: configurable `auth.enabled_providers` filtering,
//! Keychain-only credential isolation, 3-tier switching with Agent Handoff Markdown gated
//! by `auth.switch_confirm`, concrete `host_id` scoping, tunnel `reconnecting` transitions,
//! `AbilityManifest`, and bounded Functional State Ownership (`StateTable`) projections.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use owo_ctl::agent_profile::{canonical_profile_id, ProviderQuotaReading};
use owo_ctl::{
    AbilityManifest, CommandSpec, Reversibility, RiskTier, StatePublishParams, SummaryState,
    RESERVED_HOST_ALL, RESERVED_HOST_LOCAL,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::AuthError;
use crate::handoff::{
    format_handoff_dispatch_error, prepare_clean_handoff_file, render_handoff_markdown,
    validate_handoff_grace_timeout, HandoffDispatchRequest, HandoffPlanInput,
    DEFAULT_HANDOFF_GRACE_TIMEOUT,
};
use crate::keychain::{CredentialBlob, KeychainBackend, KeychainRef};
use crate::model::{
    validate_concrete_host_id, validate_query_host_id, validate_slug, AuthConfig, AuthProvider,
    HandoffRecord, HandoffStatus, ProfileRecord, ProfileStatus, ProviderId, ProviderKind,
    SessionRecord, SwitchResult, SwitchStatus, TunnelRecord, TunnelState, AUTH_SERVICE_ID,
};
use crate::secret_guard::{
    reject_anthropic_consumer_oauth, reject_raw_credentials, validate_keychain_uri,
    validate_metadata_entry, validate_metadata_map,
};
use crate::permissions::{
    build_permission_guide, discover_owo_app_bundles, is_bare_daemon_bundle_id,
    record_has_unstable_dr, validate_bundle_id, validate_bundle_path, validate_permission_id,
    validate_team_id, BundleAuditEntry, BundleAuditor, HostPermissionItem, HostPermissionRecord,
    MacOsSecurityAuditor, PermAuditRequest, PermAuditResult, PermGuideRequest, PermGuideResult,
    PermListRequest, PermListResult, PermReportRequest, PermReportResult, TccStatus,
    MAX_PERM_AUDIT_BUNDLES, PERMISSIONS_REGISTRY_SCHEMA_VERSION, STATE_KEY_PERMISSIONS_LOCAL,
};
use crate::probe::ProbeObservation;
use crate::store::{now_unix_ms, AuthStore, UpsertProfileInput};
use crate::workspace::{
    default_probe_helper_path, run_helper_bounded, DEFAULT_PROBE_HELPER_TIMEOUT,
};

/// Hard cap on pending handoff IDs embedded in each `host.<host_id>` `StateTable` payload
/// so snapshots always stay well under `owo_ctl::MAX_STATE_PAYLOAD_BYTES` (`4_096` B).
const MAX_STATE_PENDING_HANDOFFS: usize = 16;

/// Hard cap on host names embedded in the `fleet` `StateTable` payload (`<= 4_096` B).
const MAX_STATE_FLEET_HOSTS: usize = 32;

/// Soft cap on permission rows embedded in `permissions.local` `StateTable` payload;
/// dynamically tightened to guarantee `<= owo_ctl::MAX_STATE_PAYLOAD_BYTES` (`4_096` B).
const MAX_STATE_PERMISSION_ITEMS: usize = 24;

/// Metadata-only profile summary returned by `auth.list` (never contains raw credentials).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileView {
    pub host_id: String,
    pub provider: AuthProvider,
    pub provider_kind: ProviderKind,
    pub tier: String,
    pub profile: String,
    pub account_label: String,
    pub status: ProfileStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    pub has_credential: bool,
    pub is_active: bool,
    pub updated_at_unix_ms: u64,
}

/// Structured output returned by `auth.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthListResult {
    pub host_id: String,
    pub enabled_providers: Vec<String>,
    pub switch_confirm: bool,
    pub profiles: Vec<ProfileView>,
    pub tunnels: Vec<TunnelRecord>,
    pub pending_handoffs: Vec<HandoffRecord>,
}

/// Request arguments for `auth.switch`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SwitchRequest {
    #[serde(default)]
    pub host_id: Option<String>,
    pub provider: AuthProvider,
    pub profile: String,
    #[serde(default)]
    pub active_sessions: Vec<String>,
    /// When `true` on Tier 2/3 while `auth.switch_confirm == true`, returns
    /// [`AuthError::ConfirmationRequired`] (`ErrorCode::ApprovalRequired`) immediately.
    #[serde(default)]
    pub require_immediate: bool,
}

/// Request arguments for `auth.switch_confirm`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SwitchConfirmRequest {
    #[serde(default)]
    pub host_id: Option<String>,
    pub handoff_id: String,
    #[serde(default = "default_true")]
    pub approve: bool,
}

/// Request arguments for `auth.reconnect_complete`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReconnectCompleteRequest {
    #[serde(default)]
    pub host_id: Option<String>,
    pub provider: AuthProvider,
    #[serde(default)]
    pub switch_id: Option<String>,
}

/// Request arguments for `auth.reconnect_fail`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ReconnectFailRequest {
    #[serde(default)]
    pub host_id: Option<String>,
    pub provider: AuthProvider,
    #[serde(default)]
    pub switch_id: Option<String>,
    pub reason: String,
}

/// Request arguments for `auth.login`.
///
/// Any supplied credential is held in a zeroizing, redacted [`CredentialBlob`] and stored
/// strictly in [`KeychainBackend`] (never SQLite, `StateTable`, logs, or JSON output).
#[derive(Debug)]
pub struct LoginRequest {
    pub host_id: Option<String>,
    pub provider: AuthProvider,
    pub profile: String,
    pub account_label: Option<String>,
    pub config_dir: Option<String>,
    pub expires_at_unix_ms: Option<u64>,
    pub status: Option<ProfileStatus>,
    pub set_active: Option<bool>,
    pub metadata: Option<BTreeMap<String, String>>,
    pub credential: Option<CredentialBlob>,
}

/// Metadata-only result returned by `auth.login` (never contains raw credentials).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginResult {
    pub host_id: String,
    pub provider: AuthProvider,
    pub provider_kind: ProviderKind,
    pub profile: String,
    pub account_label: String,
    pub status: ProfileStatus,
    pub has_credential: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keychain_ref: Option<String>,
    pub is_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    pub updated_at_unix_ms: u64,
}

/// Request arguments for read-only, metadata-only `auth.resolve_ref`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveRefRequest {
    #[serde(default)]
    pub host_id: Option<String>,
    pub provider: ProviderId,
    #[serde(default)]
    pub profile: Option<String>,
}

/// Read-only, metadata-only reference returned by `auth.resolve_ref`.
/// Never contains raw credential bytes — consumers read the Keychain item in-process via
/// `owo_ctl::keychain` using `keychain_ref`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveRefResult {
    pub host_id: String,
    pub provider: ProviderId,
    pub profile: String,
    pub provider_kind: ProviderKind,
    pub env_var: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keychain_ref: Option<String>,
    #[serde(default)]
    pub non_secret_env: BTreeMap<String, String>,
}

/// Request arguments for `auth.logout`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LogoutRequest {
    #[serde(default)]
    pub host_id: Option<String>,
    pub provider: AuthProvider,
    #[serde(default)]
    pub profile: Option<String>,
}

/// Metadata-only result returned by `auth.logout`, including affected `session_ids`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogoutResult {
    pub host_id: String,
    pub provider: AuthProvider,
    pub profile: String,
    pub status: ProfileStatus,
    pub is_active: bool,
    pub credential_deleted: bool,
    pub session_ids: Vec<String>,
    pub updated_at_unix_ms: u64,
}

/// Request arguments for `auth.probe`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct ProbeRequest {
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub provider: Option<AuthProvider>,
    #[serde(default)]
    pub profile: Option<String>,
}

/// Metadata-only probe target handed to an injectable [`ProbeRunner`] (never contains secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget {
    pub host_id: String,
    pub provider: AuthProvider,
    pub provider_kind: ProviderKind,
    pub profile: String,
    pub account_label: String,
    pub current_status: ProfileStatus,
    pub expires_at_unix_ms: Option<u64>,
    pub config_dir: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub has_credential: bool,
    pub is_active: bool,
}

/// Normalized metadata-only outcome returned by a [`ProbeRunner`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeOutcome {
    pub status: ProfileStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<u64>,
}

/// Injectable probe runner for `auth.probe`, keeping Zone B1 `owo-authd` free of network I/O
/// while allowing deterministic tests or Zone B2 `owo-auth-probe` adapters to plug in.
pub trait ProbeRunner: Send + Sync {
    fn probe(&self, target: &ProbeTarget) -> Result<ProbeOutcome, AuthError>;

    /// Optional provider-level probe used by Zone B2 helpers (`owo-auth-probe`) so one helper
    /// invocation probes all accounts for a local Tier 1 provider (discovery, outside active
    /// switch, per-account failures, and logout). Returns `Ok(None)` to use per-target
    /// [`Self::probe`].
    fn probe_provider(
        &self,
        _host_id: &str,
        _provider: AuthProvider,
        _known_profiles: &[String],
    ) -> Result<Option<Vec<ProbeObservation>>, AuthError> {
        Ok(None)
    }
}

/// Production Zone B2 [`ProbeRunner`] that spawns `owo-auth-probe --once --dry-run` for local
/// Tier 1 CLI providers (`gh`, `aws`, `tailscale`) under a bounded process-group timeout and
/// falls back to local Keychain/expiry evaluation for Tier 2/3 and remote hosts.
#[derive(Debug, Clone)]
pub struct HelperProbeRunner {
    helper_override: Option<PathBuf>,
    timeout: Duration,
}

impl Default for HelperProbeRunner {
    fn default() -> Self {
        Self {
            helper_override: None,
            timeout: DEFAULT_PROBE_HELPER_TIMEOUT,
        }
    }
}

impl HelperProbeRunner {
    /// Creates a [`HelperProbeRunner`] using the default sibling `owo-auth-probe` binary.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a [`HelperProbeRunner`] pointing at an explicit helper path and timeout.
    #[must_use]
    pub const fn with_helper(helper: PathBuf, timeout: Duration) -> Self {
        Self {
            helper_override: Some(helper),
            timeout,
        }
    }
}

impl ProbeRunner for HelperProbeRunner {
    fn probe(&self, target: &ProbeTarget) -> Result<ProbeOutcome, AuthError> {
        Ok(evaluate_local_probe(target, now_unix_ms()))
    }

    fn probe_provider(
        &self,
        host_id: &str,
        provider: AuthProvider,
        known_profiles: &[String],
    ) -> Result<Option<Vec<ProbeObservation>>, AuthError> {
        if host_id != RESERVED_HOST_LOCAL || provider.kind() != ProviderKind::InfraCli {
            return Ok(None);
        }
        let helper = match &self.helper_override {
            Some(path) => path.clone(),
            None => default_probe_helper_path()?,
        };
        let mut args = vec![
            "--once".to_owned(),
            "--dry-run".to_owned(),
            "--host-id".to_owned(),
            host_id.to_owned(),
            "--provider".to_owned(),
            provider.as_str().to_owned(),
        ];
        for profile in known_profiles {
            args.push("--profile".to_owned());
            args.push(profile.clone());
        }
        let bytes = run_helper_bounded(&helper, &args, None, self.timeout, None).map_err(|err| {
            let detail = sanitize_cli_failure("owo-auth-probe", None, &err.to_string(), "");
            eprintln!(
                "owo-authd: auth.probe helper failed for '{}': {detail}",
                provider.as_str()
            );
            AuthError::CommandFailed {
                command: "owo-auth-probe".to_owned(),
                details: detail,
            }
        })?;
        let observations: Vec<ProbeObservation> =
            serde_json::from_slice(&bytes).map_err(|err| {
                let detail = sanitize_cli_failure("owo-auth-probe", None, &err.to_string(), "");
                eprintln!(
                    "owo-authd: auth.probe helper returned invalid JSON for '{}': {detail}",
                    provider.as_str()
                );
                AuthError::CommandFailed {
                    command: "owo-auth-probe".to_owned(),
                    details: format!("invalid probe helper JSON: {detail}"),
                }
            })?;
        Ok(Some(observations))
    }
}

/// Captured output from a live Tier 1 CLI switch command (`gh`, `tailscale`, `aws`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchCommandOutput {
    pub status_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl SwitchCommandOutput {
    /// Returns `true` when the CLI exited with status `0`.
    #[must_use]
    pub const fn success(&self) -> bool {
        self.status_code == 0
    }
}

/// Injectable command runner seam for executing Tier 1 CLI auth switches (`gh`, `tailscale`,
/// `aws`) without shell interpolation so tests stay 100% deterministic and never mutate host logins.
pub trait SwitchExecutor: Send + Sync {
    fn run(&self, program: &str, args: &[String]) -> Result<SwitchCommandOutput, AuthError>;
}

/// Production [`SwitchExecutor`] backed by `std::process::Command` with direct argv execution
/// (zero shell interpolation).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemSwitchExecutor;

impl SwitchExecutor for SystemSwitchExecutor {
    fn run(&self, program: &str, args: &[String]) -> Result<SwitchCommandOutput, AuthError> {
        let out = Command::new(program)
            .args(args)
            .output()
            .map_err(|err| AuthError::io(format!("spawn '{program}'"), err))?;
        Ok(SwitchCommandOutput {
            status_code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Builds the validated direct-argv CLI command for a Tier 1 provider switch (`gh`, `tailscale`,
/// `aws`). Returns `Ok(None)` for Tier 2/3 providers that switch via Agent Handoff.
pub fn build_tier1_switch_command(
    provider: AuthProvider,
    profile: &str,
) -> Result<Option<(&'static str, Vec<String>)>, AuthError> {
    validate_slug("profile", profile)?;
    let cmd = match provider {
        AuthProvider::Gh => Some((
            "gh",
            vec![
                "auth".to_owned(),
                "switch".to_owned(),
                "--user".to_owned(),
                profile.to_owned(),
            ],
        )),
        AuthProvider::Tailscale => {
            Some(("tailscale", vec!["switch".to_owned(), profile.to_owned()]))
        }
        AuthProvider::Aws => Some((
            "aws",
            vec![
                "configure".to_owned(),
                "list".to_owned(),
                "--profile".to_owned(),
                profile.to_owned(),
            ],
        )),
        AuthProvider::Anthropic
        | AuthProvider::Openai
        | AuthProvider::Google
        | AuthProvider::Bedrock
        | AuthProvider::Vertex
        | AuthProvider::Openrouter
        | AuthProvider::Xai
        | AuthProvider::Local
        | AuthProvider::Agy
        | AuthProvider::Gemini
        | AuthProvider::Claude
        | AuthProvider::Codex
        | AuthProvider::Kimi
        | AuthProvider::Grok => None,
    };
    Ok(cmd)
}

/// Metadata-only per-profile result entry returned by `auth.probe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeEntry {
    pub host_id: String,
    pub provider: AuthProvider,
    pub profile: String,
    pub status: ProfileStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<u64>,
    pub has_credential: bool,
    pub is_active: bool,
    pub updated_at_unix_ms: u64,
}

/// Structured metadata-only result returned by `auth.probe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    pub host_id: String,
    pub probed_count: usize,
    pub results: Vec<ProbeEntry>,
}

#[derive(Debug, Deserialize)]
struct LoginArgs {
    #[serde(default)]
    host_id: Option<String>,
    provider: AuthProvider,
    profile: String,
    #[serde(default)]
    account_label: Option<String>,
    #[serde(default)]
    config_dir: Option<String>,
    #[serde(default)]
    expires_at_unix_ms: Option<u64>,
    #[serde(default)]
    status: Option<ProfileStatus>,
    #[serde(default)]
    set_active: Option<bool>,
    #[serde(default)]
    metadata: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize)]
struct ListArgs {
    #[serde(default)]
    host_id: Option<String>,
    #[serde(default)]
    include_disabled: bool,
}

#[derive(Debug, Deserialize)]
struct ProfileUpsertArgs {
    #[serde(default)]
    host_id: Option<String>,
    provider: AuthProvider,
    profile: String,
    account_label: String,
    #[serde(default)]
    status: Option<ProfileStatus>,
    #[serde(default)]
    expires_at_unix_ms: Option<u64>,
    #[serde(default)]
    config_dir: Option<String>,
    #[serde(default)]
    metadata: Option<BTreeMap<String, String>>,
    #[serde(default)]
    set_active: bool,
}

#[derive(Debug, Deserialize)]
struct ProbeReportArgs {
    #[serde(default)]
    host_id: Option<String>,
    provider: AuthProvider,
    profile: String,
    status: ProfileStatus,
    #[serde(default)]
    expires_at_unix_ms: Option<u64>,
    #[serde(default)]
    is_active: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct SessionRegisterArgs {
    #[serde(default)]
    host_id: Option<String>,
    session_id: String,
    provider: AuthProvider,
    profile: String,
    #[serde(default)]
    resume_session_ref: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SessionRemoveArgs {
    #[serde(default)]
    host_id: Option<String>,
    session_id: String,
}

const fn default_true() -> bool {
    true
}

/// Injectable Tier 2/3 handoff dispatcher invoked on confirmed `auth.switch` and
/// `auth.switch_confirm` calls with resolved in-memory Keychain/profile env and cleaned
/// handoff paths. Dispatch errors are logged and surfaced instead of silently swallowed.
pub trait HandoffDispatcher: Send + Sync {
    fn dispatch_handoff(&self, req: &HandoffDispatchRequest) -> Result<(), AuthError>;
}

/// Redacted, metadata-only summary of the most recent Tier 2/3 handoff prepared by
/// [`AuthService`] (never holds raw credentials).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastHandoffSummary {
    pub handoff_id: String,
    pub host_id: String,
    pub provider: AuthProvider,
    pub to_profile: String,
    pub config_dir: Option<String>,
    pub keychain_env_var: Option<String>,
    pub grace_timeout_ms: u64,
    pub active_sessions: Vec<String>,
    pub handoff_files: Vec<PathBuf>,
}

struct TunnelRollbackContext {
    host_id: String,
    provider: AuthProvider,
    target_profile: String,
    switch_id: String,
    previous_profile: Option<String>,
    prior_active_status: Option<ProfileStatus>,
    prior_tunnel: Option<TunnelRecord>,
}

/// Stateful fleet auth domain service backed by hardened metadata-only [`AuthStore`]
/// and injectable [`KeychainBackend`].
pub struct AuthService<K: KeychainBackend> {
    store: AuthStore,
    keychain: K,
    config: AuthConfig,
    workspace: crate::workspace::Workspace,
    probe_runner: Option<Box<dyn ProbeRunner>>,
    switch_executor: Option<Box<dyn SwitchExecutor>>,
    handoff_dispatcher: Option<Box<dyn HandoffDispatcher>>,
    bundle_auditor: Option<Box<dyn BundleAuditor>>,
    /// Whether [`crate::AuthDaemon`] runs offline `perm_audit` during startup connection.
    startup_perm_audit: bool,
    /// Optional explicit bundle paths audited on startup (defaults to host discovery when `None`).
    startup_audit_bundle_paths: Option<Vec<String>>,
    handoff_grace_timeout: Duration,
    handoff_scratch_dir: Option<PathBuf>,
    last_handoff_summary: Option<LastHandoffSummary>,
    provider_quotas: BTreeMap<String, ProviderQuotaReading>,
    audited_bare_daemons: BTreeSet<String>,
    audited_app_bundles: BTreeSet<String>,
    seq: AtomicU64,
    fleet_health_cache: Mutex<FleetHealthCache>,
}

/// Cached `service.health` + `state.get` inputs used to publish `auth:fleet.health`.
#[derive(Debug, Default)]
struct FleetHealthCache {
    health: Option<Map<String, Value>>,
    state_entries: Vec<Value>,
}

impl<K: KeychainBackend> AuthService<K> {
    /// Constructs a new [`AuthService`] with the given metadata store, Keychain backend,
    /// and initial [`AuthConfig`].
    #[must_use]
    pub fn new(store: AuthStore, keychain: K, config: AuthConfig) -> Self {
        let workspace = crate::workspace::Workspace::default();
        if let Ok(rows) = store.list_host_permissions(RESERVED_HOST_LOCAL, None) {
            workspace.sync_tcc_from_permissions(&rows);
        }
        Self {
            store,
            keychain,
            config,
            workspace,
            probe_runner: None,
            switch_executor: None,
            handoff_dispatcher: None,
            bundle_auditor: None,
            startup_perm_audit: true,
            startup_audit_bundle_paths: None,
            handoff_grace_timeout: DEFAULT_HANDOFF_GRACE_TIMEOUT,
            handoff_scratch_dir: None,
            last_handoff_summary: None,
            provider_quotas: BTreeMap::new(),
            audited_bare_daemons: BTreeSet::new(),
            audited_app_bundles: BTreeSet::new(),
            seq: AtomicU64::new(1),
            fleet_health_cache: Mutex::new(FleetHealthCache::default()),
        }
    }

    /// Stores the latest hub health snapshot used by `auth:fleet.health`.
    pub fn set_fleet_health_inputs(
        &self,
        health: Option<Map<String, Value>>,
        state_entries: Vec<Value>,
    ) {
        if let Ok(mut cache) = self.fleet_health_cache.lock() {
            cache.health = health;
            cache.state_entries = state_entries;
        }
    }

    /// Overrides the `$HOME` used by `workspace`'s [`owo_ctl::TccScopeGate`] (tests).
    pub fn set_workspace_tcc_home_override(&self, home: Option<PathBuf>) {
        self.workspace.set_tcc_home_override(home);
    }

    fn sync_workspace_tcc_gate(&self) {
        if let Ok(rows) = self.store.list_host_permissions(RESERVED_HOST_LOCAL, None) {
            self.workspace.sync_tcc_from_permissions(&rows);
        }
    }

    /// Inject an isolated helper and deadline without consulting the local usage cache.
    pub fn set_workspace_helper(
        &mut self,
        path: std::path::PathBuf,
        deadline: std::time::Duration,
    ) {
        self.workspace.helper = Some((path, deadline));
    }

    /// Records an ephemeral per-provider quota reading (published on `service_id = "auth"`,
    /// `key = "quota"` and auto-ingested by both `owo-mux` and `owo-stats`).
    pub fn set_provider_quota(&mut self, mut quota: ProviderQuotaReading) {
        let canonical = canonical_profile_id(&quota.provider);
        let key = if canonical == "generic_shell" {
            quota.provider.trim().to_ascii_lowercase()
        } else {
            canonical.to_owned()
        };
        if key.is_empty() {
            return;
        }
        quota.provider = key.clone();
        self.provider_quotas.insert(key, quota);
    }

    /// Removes a previously published ephemeral quota reading for `provider`.
    pub fn clear_provider_quota(&mut self, provider: &str) -> bool {
        let canonical = canonical_profile_id(provider);
        let key = if canonical == "generic_shell" {
            provider.trim().to_ascii_lowercase()
        } else {
            canonical.to_owned()
        };
        self.provider_quotas.remove(&key).is_some()
    }

    /// Returns the ephemeral per-provider quota map published under `auth:quota`.
    #[must_use]
    pub const fn provider_quotas(&self) -> &BTreeMap<String, ProviderQuotaReading> {
        &self.provider_quotas
    }

    /// Installs a custom [`ProbeRunner`] invoked by `auth.probe` (replaces the default
    /// zero-network local metadata/Keychain-existence evaluator).
    pub fn set_probe_runner(&mut self, runner: Box<dyn ProbeRunner>) {
        self.probe_runner = Some(runner);
    }

    /// Installs a [`SwitchExecutor`] invoked by Tier 1 `auth.switch` (`gh`, `tailscale`, `aws`).
    /// Production `owo-authd --serve` installs [`SystemSwitchExecutor`]; tests can inject a mock.
    pub fn set_switch_executor(&mut self, executor: Box<dyn SwitchExecutor>) {
        self.switch_executor = Some(executor);
    }

    /// Installs a custom [`BundleAuditor`] invoked by `auth.perm_audit` (replaces the default
    /// local macOS `Security.framework` FFI [`MacOsSecurityAuditor`]).
    pub fn set_bundle_auditor(&mut self, auditor: Box<dyn BundleAuditor>) {
        self.bundle_auditor = Some(auditor);
    }

    /// Enables or disables automatic offline `Security.framework` DR auditing during
    /// [`crate::AuthDaemon`] startup (enabled by default so signed installs publish `dr_stable`
    /// without manual CLI intervention; hermetic tests can disable to isolate manual clicks).
    pub fn set_startup_perm_audit(&mut self, enabled: bool) {
        self.startup_perm_audit = enabled;
    }

    /// Overrides the bundle paths inspected by [`Self::run_startup_perm_audit`] (tests).
    pub fn set_startup_audit_bundle_paths(&mut self, paths: Option<Vec<String>>) {
        self.startup_audit_bundle_paths = paths;
    }

    /// Runs the offline `Security.framework` code-signing DR audit on daemon startup when enabled,
    /// persisting `code_signing` rows and synchronizing the local workspace [`owo_ctl::TccScopeGate`]
    /// before initial `auth:permissions.local` publication.
    pub fn run_startup_perm_audit(&mut self) -> Result<Option<PermAuditResult>, AuthError> {
        if !self.startup_perm_audit {
            return Ok(None);
        }
        let res = self.perm_audit(&PermAuditRequest {
            host_id: Some(RESERVED_HOST_LOCAL.to_owned()),
            bundle_paths: self.startup_audit_bundle_paths.clone(),
            expected_team_id: None,
        })?;
        Ok(Some(res))
    }

    /// Installs a [`HandoffDispatcher`] invoked for Tier 2/3 `auth.switch` (auto-confirm) and
    /// `auth.switch_confirm` (`approve = true`) with resolved Keychain/profile child env.
    pub fn set_handoff_dispatcher(&mut self, dispatcher: Box<dyn HandoffDispatcher>) {
        self.handoff_dispatcher = Some(dispatcher);
    }

    /// Configures the bounded Tier 2/3 handoff grace timeout (defaults to 10s).
    pub fn set_handoff_grace_timeout(&mut self, timeout: Duration) -> Result<(), AuthError> {
        self.handoff_grace_timeout = validate_handoff_grace_timeout(timeout)?;
        Ok(())
    }

    /// Returns the configured Tier 2/3 handoff grace timeout.
    #[must_use]
    pub const fn handoff_grace_timeout(&self) -> Duration {
        self.handoff_grace_timeout
    }

    /// Configures the hardened scratch directory where stale `handoff-<session_id>.md` files
    /// are cleaned prior to Tier 2/3 handoff dispatch.
    pub fn set_handoff_scratch_dir(&mut self, dir: PathBuf) {
        self.handoff_scratch_dir = Some(dir);
    }

    /// Returns the redacted metadata summary for the most recently prepared Tier 2/3 handoff.
    #[must_use]
    pub const fn last_handoff_summary(&self) -> Option<&LastHandoffSummary> {
        self.last_handoff_summary.as_ref()
    }

    /// Replaces the active [`AuthConfig`] (e.g. after syncing `config.get` / `config.changed`).
    pub fn set_config(&mut self, config: AuthConfig) {
        self.config = config;
    }

    /// Updates `auth.enabled_providers` from a wire JSON array value, failing closed on invalid items.
    pub fn apply_enabled_providers_value(&mut self, value: &Value) -> Result<(), AuthError> {
        let arr = value.as_array().ok_or_else(|| {
            AuthError::InvalidParams(
                "auth.enabled_providers must be a JSON string array".to_owned(),
            )
        })?;
        let mut parsed = BTreeSet::new();
        for item in arr {
            let name = item.as_str().ok_or_else(|| {
                AuthError::InvalidParams(
                    "auth.enabled_providers entries must be provider name strings".to_owned(),
                )
            })?;
            parsed.insert(AuthProvider::from_str(name)?);
        }
        self.config.enabled_providers = parsed;
        Ok(())
    }

    /// Updates `auth.switch_confirm` from a wire JSON boolean value.
    pub fn apply_switch_confirm_value(&mut self, value: &Value) -> Result<(), AuthError> {
        let flag = value.as_bool().ok_or_else(|| {
            AuthError::InvalidParams("auth.switch_confirm must be a JSON boolean".to_owned())
        })?;
        self.config.switch_confirm = flag;
        Ok(())
    }

    pub(crate) fn reset_enabled_providers(&mut self, providers: BTreeSet<AuthProvider>) {
        self.config.enabled_providers = providers;
    }

    pub(crate) fn reset_switch_confirm(&mut self, confirm: bool) {
        self.config.switch_confirm = confirm;
    }

    /// Immutable reference to the metadata-only [`AuthStore`].
    #[must_use]
    pub const fn store(&self) -> &AuthStore {
        &self.store
    }

    /// Immutable reference to the [`KeychainBackend`].
    #[must_use]
    pub const fn keychain(&self) -> &K {
        &self.keychain
    }

    /// Upserts metadata-only profile information into `authd.db`.
    pub fn upsert_profile(
        &mut self,
        input: &UpsertProfileInput,
    ) -> Result<ProfileRecord, AuthError> {
        if let Some(ref metadata) = input.metadata {
            validate_metadata_map("metadata_json", metadata)?;
            validate_no_conflicting_env_aliases(input.provider, metadata)?;
        }
        self.store.upsert_profile(input)
    }

    /// Stores a credential strictly in [`KeychainBackend`] and records ONLY its `keychain://` URI
    /// in `authd.db`. Zero raw credential bytes ever touch SQLite.
    pub fn store_credential(
        &mut self,
        host_id: &str,
        provider: AuthProvider,
        profile: &str,
        blob: &CredentialBlob,
    ) -> Result<ProfileRecord, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("profile", profile)?;
        if provider == ProviderId::Anthropic {
            reject_anthropic_consumer_oauth("credential", blob.as_str()?)?;
        }
        if self.store.get_profile(&host, provider, profile)?.is_none() {
            return Err(AuthError::NotFound(format!(
                "profile '{profile}' not found for provider '{}' on host '{host}'",
                provider.as_str()
            )));
        }
        let key_ref = KeychainRef::for_profile(&host, provider, profile)?;
        self.keychain.store_credential(&key_ref, blob)?;
        let uri = key_ref.to_uri();
        self.store
            .set_profile_keychain_ref(&host, provider, profile, Some(&uri))
    }

    /// Deletes a profile's credential from [`KeychainBackend`] and clears its Keychain URI.
    pub fn delete_credential(
        &mut self,
        host_id: &str,
        provider: AuthProvider,
        profile: &str,
    ) -> Result<bool, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("profile", profile)?;
        let key_ref = KeychainRef::for_profile(&host, provider, profile)?;
        let existed = self.keychain.delete_credential(&key_ref)?;
        if self.store.get_profile(&host, provider, profile)?.is_some() {
            let _ = self
                .store
                .set_profile_keychain_ref(&host, provider, profile, None)?;
        }
        Ok(existed)
    }

    /// Resolves `(ENV_VAR_NAME, CredentialBlob)` directly from [`KeychainBackend`] for child
    /// process env-var injection (`owo-ptyd`), never persisting or logging the value.
    pub fn resolve_child_env(
        &self,
        host_id: &str,
        provider: AuthProvider,
        profile: &str,
    ) -> Result<Option<(String, CredentialBlob)>, AuthError> {
        let host = validate_concrete_host_id(Some(host_id))?;
        validate_slug("profile", profile)?;
        let Some(rec) = self.store.get_profile(&host, provider, profile)? else {
            return Ok(None);
        };
        let Some(ref uri) = rec.keychain_ref else {
            return Ok(None);
        };
        let key_ref = KeychainRef::parse_uri(uri)?;
        let Some(blob) = self.keychain.load_credential(&key_ref)? else {
            return Ok(None);
        };
        Ok(Some((provider.child_env_var().to_owned(), blob)))
    }

    /// Lists metadata-only profiles, tunnel states, and pending handoffs scoped to `host_id`
    /// (`"local"`, concrete remote host, or `"all"`) and filtered by `auth.enabled_providers`.
    pub fn list(
        &self,
        host_id: Option<&str>,
        include_disabled: bool,
    ) -> Result<AuthListResult, AuthError> {
        let resolved_host = validate_query_host_id(host_id)?;
        let raw_profiles = self.store.list_profiles(&resolved_host)?;
        let mut profiles = Vec::with_capacity(raw_profiles.len());
        for rec in raw_profiles {
            if !include_disabled && !self.config.is_provider_enabled(rec.provider) {
                continue;
            }
            let has_credential = match rec.keychain_ref.as_deref() {
                Some(uri) => {
                    let key_ref = KeychainRef::parse_uri(uri)?;
                    self.keychain.has_credential(&key_ref).unwrap_or(false)
                }
                None => false,
            };
            profiles.push(ProfileView {
                host_id: rec.host_id,
                provider: rec.provider,
                provider_kind: rec.provider.kind(),
                tier: rec.provider.switch_tier().as_str().to_owned(),
                profile: rec.profile,
                account_label: rec.account_label,
                status: rec.status,
                expires_at_unix_ms: rec.expires_at_unix_ms,
                config_dir: rec.config_dir,
                metadata: rec.metadata,
                has_credential,
                is_active: rec.is_active,
                updated_at_unix_ms: rec.updated_at_unix_ms,
            });
        }

        let tunnels: Vec<TunnelRecord> = self
            .store
            .list_tunnel_states(&resolved_host)?
            .into_iter()
            .filter(|t| include_disabled || self.config.is_provider_enabled(t.provider))
            .collect();

        let pending_handoffs: Vec<HandoffRecord> = self
            .store
            .list_pending_handoffs(&resolved_host)?
            .into_iter()
            .filter(|h| include_disabled || self.config.is_provider_enabled(h.provider))
            .collect();

        Ok(AuthListResult {
            host_id: resolved_host,
            enabled_providers: self.config.enabled_provider_names(),
            switch_confirm: self.config.switch_confirm,
            profiles,
            tunnels,
            pending_handoffs,
        })
    }

    /// Executes a 3-tier fleet auth switch scoped strictly to a concrete `host_id`.
    ///
    /// - Disabled providers fail closed with [`AuthError::ProviderDisabled`].
    /// - **Tier 1 (`gh`, `aws`, `tailscale`):** completes immediately; tunnel-affecting
    ///   providers (`aws`, `tailscale`) transition atomically into explicit `reconnecting` state.
    /// - **Tier 2 (`agy`, `gemini`, `claude`) & Tier 3 (`codex`, `kimi`, `grok`):** emits structured
    ///   Agent Handoff Markdown; when `auth.switch_confirm == true`, fails closed by leaving
    ///   the active profile unchanged until [`Self::switch_confirm`] is approved.
    pub fn switch(&mut self, req: &SwitchRequest) -> Result<SwitchResult, AuthError> {
        let host_id = validate_concrete_host_id(req.host_id.as_deref())?;
        validate_slug("profile", &req.profile)?;
        if !self.config.is_provider_enabled(req.provider) {
            return Err(AuthError::ProviderDisabled {
                provider: req.provider.as_str().to_owned(),
            });
        }

        let target = self
            .store
            .get_profile(&host_id, req.provider, &req.profile)?
            .ok_or_else(|| {
                AuthError::NotFound(format!(
                    "profile '{}' not found for provider '{}' on host '{host_id}'",
                    req.profile,
                    req.provider.as_str()
                ))
            })?;

        let tier = req.provider.switch_tier();
        let now = now_unix_ms();

        if !tier.requires_handoff() {
            if self.switch_executor.is_some() {
                if let Some((program, args)) =
                    build_tier1_switch_command(req.provider, &req.profile)?
                {
                    if req.provider.affects_tunnel() {
                        let prior_active_status = self
                            .store
                            .get_active_profile(&host_id, req.provider)?
                            .map(|p| p.status);
                        let prior_tunnel = self.store.get_tunnel_state(&host_id, req.provider)?;
                        let switch_id = self.next_id("sw", now);
                        let rec = TunnelRecord {
                            host_id: host_id.clone(),
                            provider: req.provider,
                            state: TunnelState::Reconnecting,
                            target_profile: Some(req.profile.clone()),
                            switch_id: Some(switch_id.clone()),
                            reason: Some("tunnel-affecting auth switch in progress".to_owned()),
                            updated_at_unix_ms: now,
                        };
                        let previous_profile = self.store.activate_profile_with_tunnel(
                            &host_id,
                            req.provider,
                            &req.profile,
                            Some(ProfileStatus::Reconnecting),
                            Some(&rec),
                        )?;

                        let rollback_ctx = TunnelRollbackContext {
                            host_id: host_id.clone(),
                            provider: req.provider,
                            target_profile: req.profile.clone(),
                            switch_id: switch_id.clone(),
                            previous_profile: previous_profile.clone(),
                            prior_active_status,
                            prior_tunnel,
                        };
                        let run_res = match self.switch_executor.as_deref() {
                            Some(exec) => exec.run(program, &args),
                            None => unreachable_executor_err(program),
                        };
                        match run_res {
                            Ok(out) if out.success() => {
                                let connected =
                                    self.complete_reconnect(&ReconnectCompleteRequest {
                                        host_id: Some(host_id.clone()),
                                        provider: req.provider,
                                        switch_id: Some(switch_id),
                                    })?;
                                return Ok(SwitchResult {
                                    host_id,
                                    provider: req.provider,
                                    tier,
                                    target_profile: req.profile.clone(),
                                    previous_profile,
                                    applied: true,
                                    status: SwitchStatus::Completed,
                                    requires_confirm: false,
                                    handoff: None,
                                    tunnel: Some(connected),
                                });
                            }
                            other => {
                                let detail = match other {
                                    Ok(out) => sanitize_cli_failure(
                                        program,
                                        Some(out.status_code),
                                        &out.stderr,
                                        &out.stdout,
                                    ),
                                    Err(err) => {
                                        sanitize_cli_failure(program, None, &err.to_string(), "")
                                    }
                                };
                                self.rollback_failed_tunnel_switch(rollback_ctx, &detail)?;
                                return Err(AuthError::CommandFailed {
                                    command: program.to_owned(),
                                    details: detail,
                                });
                            }
                        }
                    } else {
                        let run_res = match self.switch_executor.as_deref() {
                            Some(exec) => exec.run(program, &args),
                            None => unreachable_executor_err(program),
                        };
                        match run_res {
                            Ok(out) if out.success() => {
                                let previous_profile = self.store.activate_profile_with_tunnel(
                                    &host_id,
                                    req.provider,
                                    &req.profile,
                                    Some(ProfileStatus::Fresh),
                                    None,
                                )?;
                                return Ok(SwitchResult {
                                    host_id,
                                    provider: req.provider,
                                    tier,
                                    target_profile: req.profile.clone(),
                                    previous_profile,
                                    applied: true,
                                    status: SwitchStatus::Completed,
                                    requires_confirm: false,
                                    handoff: None,
                                    tunnel: None,
                                });
                            }
                            other => {
                                let detail = match other {
                                    Ok(out) => sanitize_cli_failure(
                                        program,
                                        Some(out.status_code),
                                        &out.stderr,
                                        &out.stdout,
                                    ),
                                    Err(err) => {
                                        sanitize_cli_failure(program, None, &err.to_string(), "")
                                    }
                                };
                                if let Err(db_err) = self.store.update_profile_probe(
                                    &host_id,
                                    req.provider,
                                    &req.profile,
                                    ProfileStatus::NeedsLogin,
                                    target.expires_at_unix_ms,
                                ) {
                                    eprintln!(
                                        "owo-authd: failed to mark '{}'/'{}' needs_login after switch failure (code={})",
                                        req.provider.as_str(),
                                        req.profile,
                                        db_err.error_code().as_str()
                                    );
                                }
                                return Err(AuthError::CommandFailed {
                                    command: program.to_owned(),
                                    details: detail,
                                });
                            }
                        }
                    }
                }
            }

            let (status_override, tunnel) = if req.provider.affects_tunnel() {
                let switch_id = self.next_id("sw", now);
                let rec = TunnelRecord {
                    host_id: host_id.clone(),
                    provider: req.provider,
                    state: TunnelState::Reconnecting,
                    target_profile: Some(req.profile.clone()),
                    switch_id: Some(switch_id),
                    reason: Some("tunnel-affecting auth switch in progress".to_owned()),
                    updated_at_unix_ms: now,
                };
                (Some(ProfileStatus::Reconnecting), Some(rec))
            } else {
                (None, None)
            };

            let previous_profile = self.store.activate_profile_with_tunnel(
                &host_id,
                req.provider,
                &req.profile,
                status_override,
                tunnel.as_ref(),
            )?;

            return Ok(SwitchResult {
                host_id,
                provider: req.provider,
                tier,
                target_profile: req.profile.clone(),
                previous_profile,
                applied: true,
                status: SwitchStatus::Completed,
                requires_confirm: false,
                handoff: None,
                tunnel,
            });
        }

        // Tier 2 / Tier 3: build deterministic Agent Handoff Markdown flow.
        let active_profile = self
            .store
            .get_active_profile(&host_id, req.provider)?
            .map(|p| p.profile);
        let mut sessions = BTreeSet::new();
        for sid in &req.active_sessions {
            validate_slug("session_id", sid)?;
            sessions.insert(sid.clone());
        }
        for rec in self
            .store
            .list_sessions_for_provider(&host_id, req.provider)?
        {
            sessions.insert(rec.session_id);
        }

        let active_sessions: Vec<String> = sessions.into_iter().collect();
        let handoff_id = self.next_id("hnd", now);
        let plan = HandoffPlanInput {
            handoff_id: handoff_id.clone(),
            host_id: host_id.clone(),
            provider: req.provider,
            tier,
            from_profile: active_profile.clone(),
            to_profile: req.profile.clone(),
            active_sessions,
            config_dir: target.config_dir,
        };
        let handoff_markdown = render_handoff_markdown(&plan)?;

        if self.config.switch_confirm {
            let record = HandoffRecord {
                handoff_id: handoff_id.clone(),
                host_id: host_id.clone(),
                provider: req.provider,
                from_profile: active_profile.clone(),
                to_profile: req.profile.clone(),
                tier,
                status: HandoffStatus::PendingConfirm,
                handoff_markdown: handoff_markdown.clone(),
                created_at_unix_ms: now,
                resolved_at_unix_ms: None,
            };
            self.store.insert_handoff(&record)?;

            if req.require_immediate {
                return Err(AuthError::ConfirmationRequired {
                    handoff_id,
                    handoff_markdown,
                });
            }

            return Ok(SwitchResult {
                host_id,
                provider: req.provider,
                tier,
                target_profile: req.profile.clone(),
                previous_profile: active_profile,
                applied: false,
                status: SwitchStatus::AwaitingConfirmation,
                requires_confirm: true,
                handoff: Some(record),
                tunnel: None,
            });
        }

        // Auto-magic mode (`auth.switch_confirm == false`): resolve Keychain + profile env in
        // memory, clean stale handoff files, and dispatch before atomically activating.
        self.prepare_and_dispatch_handoff(plan)?;
        let mut record = HandoffRecord {
            handoff_id,
            host_id: host_id.clone(),
            provider: req.provider,
            from_profile: active_profile,
            to_profile: req.profile.clone(),
            tier,
            status: HandoffStatus::AutoConfirmed,
            handoff_markdown,
            created_at_unix_ms: now,
            resolved_at_unix_ms: Some(now),
        };
        let previous_profile = self.store.activate_profile_with_handoff(&mut record)?;

        Ok(SwitchResult {
            host_id,
            provider: req.provider,
            tier,
            target_profile: req.profile.clone(),
            previous_profile,
            applied: true,
            status: SwitchStatus::Completed,
            requires_confirm: false,
            handoff: Some(record),
            tunnel: None,
        })
    }

    /// Confirms or cancels a pending Tier 2/3 Agent Handoff switch (`auth.switch_confirm`).
    pub fn switch_confirm(
        &mut self,
        req: &SwitchConfirmRequest,
    ) -> Result<SwitchResult, AuthError> {
        let host_id = validate_concrete_host_id(req.host_id.as_deref())?;
        validate_slug("handoff_id", &req.handoff_id)?;

        let existing = self.store.get_handoff(&req.handoff_id)?.ok_or_else(|| {
            AuthError::NotFound(format!("handoff '{}' not found", req.handoff_id))
        })?;
        if !self.config.is_provider_enabled(existing.provider) {
            return Err(AuthError::ProviderDisabled {
                provider: existing.provider.as_str().to_owned(),
            });
        }

        if req.approve {
            if existing.host_id != host_id {
                return Err(AuthError::Conflict(format!(
                    "handoff '{}' is scoped to host '{}', not '{host_id}'",
                    req.handoff_id, existing.host_id
                )));
            }
            if existing.status != HandoffStatus::PendingConfirm {
                return Err(AuthError::Conflict(format!(
                    "handoff '{}' is already resolved with status '{}'",
                    req.handoff_id,
                    existing.status.as_str()
                )));
            }
            let target = self
                .store
                .get_profile(&host_id, existing.provider, &existing.to_profile)?
                .ok_or_else(|| {
                    AuthError::NotFound(format!(
                        "profile '{}' not found for provider '{}' on host '{host_id}'",
                        existing.to_profile,
                        existing.provider.as_str()
                    ))
                })?;
            let active_sessions = self.collect_handoff_sessions(
                &host_id,
                existing.provider,
                &existing.handoff_markdown,
            )?;
            self.prepare_and_dispatch_handoff(HandoffPlanInput {
                handoff_id: existing.handoff_id,
                host_id: host_id.clone(),
                provider: existing.provider,
                tier: existing.tier,
                from_profile: existing.from_profile,
                to_profile: existing.to_profile,
                active_sessions,
                config_dir: target.config_dir,
            })?;
        }

        let (resolved, previous_profile) =
            self.store
                .resolve_handoff(&host_id, &req.handoff_id, req.approve)?;

        let (applied, status) = if req.approve {
            (true, SwitchStatus::Completed)
        } else {
            (false, SwitchStatus::Cancelled)
        };

        Ok(SwitchResult {
            host_id,
            provider: resolved.provider,
            tier: resolved.tier,
            target_profile: resolved.to_profile.clone(),
            previous_profile,
            applied,
            status,
            requires_confirm: false,
            handoff: Some(resolved),
            tunnel: None,
        })
    }

    fn rollback_failed_tunnel_switch(
        &mut self,
        ctx: TunnelRollbackContext,
        detail: &str,
    ) -> Result<(), AuthError> {
        let mut first_err: Option<AuthError> = None;
        if let Err(err) = self.fail_reconnect(&ReconnectFailRequest {
            host_id: Some(ctx.host_id.clone()),
            provider: ctx.provider,
            switch_id: Some(ctx.switch_id),
            reason: detail.to_owned(),
        }) {
            eprintln!(
                "owo-authd: failed to record tunnel reconnect failure for '{}' (code={})",
                ctx.provider.as_str(),
                err.error_code().as_str()
            );
            first_err = Some(err);
        }
        if let Some(prev) = ctx.previous_profile {
            if prev != ctx.target_profile {
                let now = now_unix_ms();
                let restored_tunnel = match ctx.prior_tunnel {
                    Some(mut prior)
                        if prior.target_profile.as_deref() == Some(prev.as_str())
                            && prior.state != TunnelState::Reconnecting =>
                    {
                        prior.updated_at_unix_ms = now;
                        prior
                    }
                    _ => TunnelRecord {
                        host_id: ctx.host_id.clone(),
                        provider: ctx.provider,
                        state: if ctx.prior_active_status == Some(ProfileStatus::NeedsLogin) {
                            TunnelState::Disconnected
                        } else {
                            TunnelState::Connected
                        },
                        target_profile: Some(prev.clone()),
                        switch_id: None,
                        reason: None,
                        updated_at_unix_ms: now,
                    },
                };
                if let Err(err) = self.store.activate_profile_with_tunnel(
                    &ctx.host_id,
                    ctx.provider,
                    &prev,
                    None,
                    Some(&restored_tunnel),
                ) {
                    eprintln!(
                        "owo-authd: failed to roll back '{}' tunnel to prior profile '{prev}' (code={})",
                        ctx.provider.as_str(),
                        err.error_code().as_str()
                    );
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    fn prepare_and_dispatch_handoff(&mut self, plan: HandoffPlanInput) -> Result<(), AuthError> {
        let keychain_env = self.resolve_child_env(&plan.host_id, plan.provider, &plan.to_profile)?;
        let mut handoff_files = Vec::new();
        if let Some(ref scratch_dir) = self.handoff_scratch_dir {
            for sid in &plan.active_sessions {
                handoff_files.push(prepare_clean_handoff_file(scratch_dir, sid)?);
            }
        }
        let provider = plan.provider;
        let to_profile = plan.to_profile.clone();
        let dispatch_req = HandoffDispatchRequest::new(
            plan,
            handoff_files.clone(),
            self.handoff_grace_timeout,
            keychain_env,
        )?;
        if let Some(dispatcher) = self.handoff_dispatcher.as_deref() {
            if let Err(err) = dispatcher.dispatch_handoff(&dispatch_req) {
                let sanitized = format_handoff_dispatch_error(
                    provider,
                    &to_profile,
                    &err.to_string(),
                    dispatch_req.keychain_credential().map(|(_, b)| b),
                );
                eprintln!(
                    "owo-authd: Tier 2/3 handoff dispatch failed for '{}' -> '{}' (code={})",
                    provider.as_str(),
                    to_profile,
                    err.error_code().as_str()
                );
                return Err(AuthError::CommandFailed {
                    command: "ptyd.auth_handoff".to_owned(),
                    details: sanitized,
                });
            }
        }
        self.last_handoff_summary = Some(LastHandoffSummary {
            handoff_id: dispatch_req.handoff_id.clone(),
            host_id: dispatch_req.host_id.clone(),
            provider: dispatch_req.provider,
            to_profile: dispatch_req.to_profile.clone(),
            config_dir: dispatch_req.config_dir.clone(),
            keychain_env_var: dispatch_req.keychain_env_var().map(str::to_owned),
            grace_timeout_ms: u64::try_from(dispatch_req.grace_timeout.as_millis())
                .unwrap_or(u64::MAX),
            active_sessions: dispatch_req.active_sessions.clone(),
            handoff_files,
        });
        Ok(())
    }

    fn collect_handoff_sessions(
        &self,
        host_id: &str,
        provider: AuthProvider,
        handoff_markdown: &str,
    ) -> Result<Vec<String>, AuthError> {
        const MARKER_PREFIX: &str = "`<scratch>/handoff-";
        const MARKER_SUFFIX: &str = ".md`";
        let mut sessions = BTreeSet::new();
        for rec in self.store.list_sessions_for_provider(host_id, provider)? {
            sessions.insert(rec.session_id);
        }
        for line in handoff_markdown.lines() {
            let mut rest = line;
            while let Some(idx) = rest.find(MARKER_PREFIX) {
                let after = &rest[idx + MARKER_PREFIX.len()..];
                if let Some(end) = after.find(MARKER_SUFFIX) {
                    let candidate = &after[..end];
                    if validate_slug("session_id", candidate).is_ok() {
                        sessions.insert(candidate.to_owned());
                    }
                    rest = &after[end + MARKER_SUFFIX.len()..];
                } else {
                    break;
                }
            }
        }
        Ok(sessions.into_iter().collect())
    }

    /// Clears a tunnel-affecting `reconnecting` state back to `connected` cleanly.
    pub fn complete_reconnect(
        &mut self,
        req: &ReconnectCompleteRequest,
    ) -> Result<TunnelRecord, AuthError> {
        let host_id = validate_concrete_host_id(req.host_id.as_deref())?;
        self.store.resolve_reconnect(
            &host_id,
            req.provider,
            req.switch_id.as_deref(),
            TunnelState::Connected,
            ProfileStatus::Fresh,
            None,
        )
    }

    /// Transitions a `reconnecting` tunnel into `disconnected` with a sanitized reason.
    pub fn fail_reconnect(
        &mut self,
        req: &ReconnectFailRequest,
    ) -> Result<TunnelRecord, AuthError> {
        let host_id = validate_concrete_host_id(req.host_id.as_deref())?;
        self.store.resolve_reconnect(
            &host_id,
            req.provider,
            req.switch_id.as_deref(),
            TunnelState::Disconnected,
            ProfileStatus::NeedsLogin,
            Some(&req.reason),
        )
    }

    /// Resolves a read-only, metadata-only reference (`auth.resolve_ref`) for a concrete
    /// `(host_id, provider, profile?)`. Never loads or returns raw Keychain credential bytes.
    pub fn resolve_ref(&self, req: &ResolveRefRequest) -> Result<ResolveRefResult, AuthError> {
        let host_id = validate_concrete_host_id(req.host_id.as_deref())?;
        if !self.config.is_provider_enabled(req.provider) {
            return Err(AuthError::ProviderDisabled {
                provider: req.provider.as_str().to_owned(),
            });
        }
        let rec = match req.profile.as_deref() {
            Some(profile) => {
                validate_slug("profile", profile)?;
                self.store
                    .get_profile(&host_id, req.provider, profile)?
                    .ok_or_else(|| {
                        AuthError::NotFound(format!(
                            "profile '{profile}' not found for provider '{}' on host '{host_id}'",
                            req.provider.as_str()
                        ))
                    })?
            }
            None => self
                .store
                .get_active_profile(&host_id, req.provider)?
                .ok_or_else(|| {
                    AuthError::NotFound(format!(
                        "no active profile found for provider '{}' on host '{host_id}'",
                        req.provider.as_str()
                    ))
                })?,
        };
        let keychain_ref = match rec.keychain_ref.as_deref() {
            Some(uri) => {
                validate_keychain_uri("keychain_ref", uri)?;
                let parsed = KeychainRef::parse_uri(uri)?;
                let expected = KeychainRef::for_profile(&rec.host_id, rec.provider, &rec.profile)?;
                if parsed != expected {
                    return Err(AuthError::SecretRejected {
                        field: "keychain_ref".to_owned(),
                        reason: "persisted keychain_ref does not match target profile".to_owned(),
                    });
                }
                if self.keychain.has_credential(&parsed)? {
                    Some(uri.to_owned())
                } else {
                    None
                }
            }
            None => None,
        };
        let non_secret_env = build_non_secret_env(&rec)?;
        let env_var = if rec.provider == ProviderId::Local && keychain_ref.is_some() {
            "OPENAI_API_KEY".to_owned()
        } else {
            rec.provider.child_env_var().to_owned()
        };
        let result = ResolveRefResult {
            host_id: rec.host_id,
            provider: rec.provider,
            profile: rec.profile,
            provider_kind: rec.provider.kind(),
            env_var,
            keychain_ref,
            non_secret_env,
        };
        let canonical = owo_ctl::ResolvedAuthRef {
            host_id: result.host_id.clone(),
            provider: result.provider.as_str().to_owned(),
            profile: result.profile.clone(),
            provider_kind: result.provider_kind.as_str().to_owned(),
            env_var: result.env_var.clone(),
            keychain_ref: result.keychain_ref.clone(),
            non_secret_env: result.non_secret_env.clone(),
        };
        canonical
            .validate_for(
                &result.host_id,
                result.provider.as_str(),
                Some(result.profile.as_str()),
            )
            .map_err(|err| AuthError::InvalidParams(err.reason))?;
        // Defense in depth: guarantee zero raw secret material ever leaves over owod.sock.
        let serialized = serde_json::to_string(&result)
            .map_err(|err| AuthError::json("serialize resolve_ref result", err))?;
        reject_raw_credentials("resolve_ref", &serialized)?;
        Ok(result)
    }

    /// Applies an online expiry probe report from Zone B2 `owo-auth-probe` (disabled providers
    /// fail closed with [`AuthError::ProviderDisabled`]).
    ///
    /// Tier 1 CLIs hold their own credentials, so a logged-in (`fresh`/`expiring`) Tier 1 report
    /// upserts the discovered profile via [`AuthStore::record_discovered_profile`]. Every other
    /// report only updates an existing row and returns [`AuthError::NotFound`] otherwise.
    pub fn report_probe(
        &mut self,
        host_id: Option<&str>,
        provider: AuthProvider,
        profile: &str,
        status: ProfileStatus,
        expires_at_unix_ms: Option<u64>,
        cli_active: Option<bool>,
    ) -> Result<ProfileRecord, AuthError> {
        let host = validate_concrete_host_id(host_id)?;
        if !self.config.is_provider_enabled(provider) {
            return Err(AuthError::ProviderDisabled {
                provider: provider.as_str().to_owned(),
            });
        }
        let is_tier1 = provider.kind() == ProviderKind::InfraCli;
        let logged_in = matches!(status, ProfileStatus::Fresh | ProfileStatus::Expiring);
        if is_tier1 && logged_in {
            return self.store.record_discovered_profile(
                &host,
                provider,
                profile,
                status,
                expires_at_unix_ms,
                cli_active,
            );
        }
        let active_update = if is_tier1 { cli_active } else { None };
        self.store.update_profile_probe_with_active(
            &host,
            provider,
            profile,
            status,
            expires_at_unix_ms,
            active_update,
        )
    }

    /// Logs in or initiates login for a profile on a concrete `host_id` (`auth.login`).
    ///
    /// Any supplied [`CredentialBlob`] is written exclusively to [`KeychainBackend`]; only the
    /// `keychain://` URI and metadata status are persisted in `authd.db`. Disabled providers fail
    /// closed with [`AuthError::ProviderDisabled`].
    pub fn login(&mut self, req: &LoginRequest) -> Result<LoginResult, AuthError> {
        let host_id = validate_concrete_host_id(req.host_id.as_deref())?;
        validate_slug("profile", &req.profile)?;
        if !self.config.is_provider_enabled(req.provider) {
            return Err(AuthError::ProviderDisabled {
                provider: req.provider.as_str().to_owned(),
            });
        }
        if req.provider == ProviderId::Anthropic {
            if let Some(ref blob) = req.credential {
                reject_anthropic_consumer_oauth("credential", blob.as_str()?)?;
            }
        }
        if let Some(ref metadata) = req.metadata {
            validate_metadata_map("metadata_json", metadata)?;
            validate_no_conflicting_env_aliases(req.provider, metadata)?;
        }

        let existing = self
            .store
            .get_profile(&host_id, req.provider, &req.profile)?;
        let existing_active = self.store.get_active_profile(&host_id, req.provider)?;
        let set_active = match req.set_active {
            Some(flag) => flag,
            None => existing_active
                .as_ref()
                .is_none_or(|active| active.profile == req.profile),
        };
        if set_active {
            if let Some(ref active) = existing_active {
                if active.profile != req.profile {
                    return Err(AuthError::Conflict(format!(
                        "provider '{}' on host '{host_id}' already has active profile '{}'; use auth.switch to rotate active profiles",
                        req.provider.as_str(),
                        active.profile
                    )));
                }
            }
        }

        let account_label = req
            .account_label
            .clone()
            .or_else(|| existing.as_ref().map(|p| p.account_label.clone()))
            .unwrap_or_else(|| format!("{}-{}", req.provider.as_str(), req.profile));
        let config_dir = req
            .config_dir
            .clone()
            .or_else(|| existing.as_ref().and_then(|p| p.config_dir.clone()));
        let expires_at_unix_ms = req
            .expires_at_unix_ms
            .or_else(|| existing.as_ref().and_then(|p| p.expires_at_unix_ms));

        let (record, has_credential) = if let Some(ref blob) = req.credential {
            let key_ref = KeychainRef::for_profile(&host_id, req.provider, &req.profile)?;
            let uri = key_ref.to_uri();
            let target_status = req.status.unwrap_or(ProfileStatus::Fresh);
            let input = UpsertProfileInput {
                host_id: host_id.clone(),
                provider: req.provider,
                profile: req.profile.clone(),
                account_label,
                status: target_status,
                expires_at_unix_ms,
                config_dir,
                keychain_ref: Some(uri),
                metadata: req.metadata.clone(),
                set_active,
            };
            // Validate all metadata fields before writing the credential to Keychain.
            let _ = AuthStore::validate_profile_input(&input)?;
            let existed_in_keychain = self.keychain.has_credential(&key_ref).unwrap_or(false);
            self.keychain.store_credential(&key_ref, blob)?;
            match self.store.upsert_profile(&input) {
                Ok(updated) => (updated, true),
                Err(err) => {
                    if !existed_in_keychain {
                        let _ = self.keychain.delete_credential(&key_ref);
                    }
                    return Err(err);
                }
            }
        } else {
            let has_existing_cred = match existing.as_ref().and_then(|p| p.keychain_ref.as_deref())
            {
                Some(uri) => {
                    let key_ref = KeychainRef::parse_uri(uri)?;
                    self.keychain.has_credential(&key_ref).unwrap_or(false)
                }
                None => false,
            };
            let effective_meta = req
                .metadata
                .as_ref()
                .or_else(|| existing.as_ref().map(|p| &p.metadata));
            let has_non_secret_auth = effective_meta
                .is_some_and(|meta| has_non_secret_auth_metadata(req.provider, meta));
            let target_status = req.status.unwrap_or(
                if has_existing_cred || has_non_secret_auth {
                    ProfileStatus::Fresh
                } else {
                    ProfileStatus::NeedsLogin
                },
            );
            let updated = self.store.upsert_profile(&UpsertProfileInput {
                host_id: host_id.clone(),
                provider: req.provider,
                profile: req.profile.clone(),
                account_label,
                status: target_status,
                expires_at_unix_ms,
                config_dir,
                keychain_ref: None,
                metadata: req.metadata.clone(),
                set_active,
            })?;
            (updated, has_existing_cred)
        };

        Ok(LoginResult {
            host_id: record.host_id,
            provider: record.provider,
            provider_kind: record.provider.kind(),
            profile: record.profile,
            account_label: record.account_label,
            status: record.status,
            has_credential,
            keychain_ref: record.keychain_ref,
            is_active: record.is_active,
            expires_at_unix_ms: record.expires_at_unix_ms,
            config_dir: record.config_dir,
            metadata: record.metadata,
            updated_at_unix_ms: record.updated_at_unix_ms,
        })
    }

    /// Logs out an active or specified profile on a concrete `host_id` (`auth.logout`): deletes
    /// the Keychain credential, clears `keychain_ref`, sets `status = needs_login` and
    /// `is_active = false`, and returns affected `session_ids`.
    pub fn logout(&mut self, req: &LogoutRequest) -> Result<LogoutResult, AuthError> {
        let host_id = validate_concrete_host_id(req.host_id.as_deref())?;
        if !self.config.is_provider_enabled(req.provider) {
            return Err(AuthError::ProviderDisabled {
                provider: req.provider.as_str().to_owned(),
            });
        }

        let target = match req.profile.as_deref() {
            Some(profile) => {
                validate_slug("profile", profile)?;
                self.store
                    .get_profile(&host_id, req.provider, profile)?
                    .ok_or_else(|| {
                        AuthError::NotFound(format!(
                            "profile '{profile}' not found for provider '{}' on host '{host_id}'",
                            req.provider.as_str()
                        ))
                    })?
            }
            None => self
                .store
                .get_active_profile(&host_id, req.provider)?
                .ok_or_else(|| {
                    AuthError::NotFound(format!(
                        "no active profile found for provider '{}' on host '{host_id}'",
                        req.provider.as_str()
                    ))
                })?,
        };

        let key_ref = match target.keychain_ref.as_deref() {
            Some(uri) => KeychainRef::parse_uri(uri)?,
            None => KeychainRef::for_profile(&host_id, req.provider, &target.profile)?,
        };
        let credential_deleted = self.keychain.delete_credential(&key_ref)?;
        let updated = self
            .store
            .logout_profile(&host_id, req.provider, &target.profile)?;
        let session_ids: Vec<String> = self
            .store
            .list_sessions_for_provider(&host_id, req.provider)?
            .into_iter()
            .filter(|s| s.profile == updated.profile)
            .map(|s| s.session_id)
            .collect();

        Ok(LogoutResult {
            host_id: updated.host_id,
            provider: updated.provider,
            profile: updated.profile,
            status: updated.status,
            is_active: updated.is_active,
            credential_deleted,
            session_ids,
            updated_at_unix_ms: updated.updated_at_unix_ms,
        })
    }

    /// Evaluates or dispatches metadata-only auth health probes (`auth.probe`) scoped by
    /// `host_id` (`"local"`, concrete host, or `"all"`) and filtered by `auth.enabled_providers`
    /// without performing Zone B1 network I/O.
    pub fn probe(&mut self, req: &ProbeRequest) -> Result<ProbeResult, AuthError> {
        let host_id = validate_query_host_id(req.host_id.as_deref())?;
        if let Some(provider) = req.provider {
            if !self.config.is_provider_enabled(provider) {
                return Err(AuthError::ProviderDisabled {
                    provider: provider.as_str().to_owned(),
                });
            }
        }
        if let Some(ref profile) = req.profile {
            validate_slug("profile", profile)?;
        }

        let mut helper_probed_providers: BTreeSet<AuthProvider> = BTreeSet::new();
        if let Some(runner) = self.probe_runner.as_deref() {
            if host_id == RESERVED_HOST_LOCAL || host_id == RESERVED_HOST_ALL {
                let tier1_targets: Vec<AuthProvider> = match req.provider {
                    Some(prov) if prov.kind() == ProviderKind::InfraCli => vec![prov],
                    Some(_) => Vec::new(),
                    None => self
                        .config
                        .enabled_providers
                        .iter()
                        .copied()
                        .filter(|prov| prov.kind() == ProviderKind::InfraCli)
                        .collect(),
                };
                let local_profiles = if tier1_targets.is_empty() {
                    Vec::new()
                } else {
                    self.store.list_profiles(RESERVED_HOST_LOCAL)?
                };
                let mut batches: Vec<(AuthProvider, Vec<String>, Vec<ProbeObservation>)> = Vec::new();
                for prov in tier1_targets {
                    let known: Vec<String> = local_profiles
                        .iter()
                        .filter(|p| p.provider == prov)
                        .map(|p| p.profile.clone())
                        .collect();
                    if let Some(obs) =
                        runner.probe_provider(RESERVED_HOST_LOCAL, prov, &known)?
                    {
                        helper_probed_providers.insert(prov);
                        batches.push((prov, known, obs));
                    }
                }
                for (prov, known, observations) in batches {
                    for obs in observations {
                        if obs.provider != prov {
                            continue;
                        }
                        let registered = known.iter().any(|k| k == &obs.profile);
                        let discoverable =
                            matches!(obs.status, ProfileStatus::Fresh | ProfileStatus::Expiring);
                        if registered || discoverable {
                            let _ = self.report_probe(
                                Some(RESERVED_HOST_LOCAL),
                                obs.provider,
                                &obs.profile,
                                obs.status,
                                obs.expires_at_unix_ms,
                                obs.is_active,
                            )?;
                        }
                    }
                }
            }
        }

        let candidates: Vec<ProfileRecord> = self
            .store
            .list_profiles(&host_id)?
            .into_iter()
            .filter(|p| self.config.is_provider_enabled(p.provider))
            .filter(|p| req.provider.is_none_or(|prov| p.provider == prov))
            .filter(|p| req.profile.as_deref().is_none_or(|prof| p.profile == prof))
            .collect();

        if host_id != RESERVED_HOST_ALL && candidates.is_empty() {
            if let (Some(provider), Some(profile)) = (req.provider, req.profile.as_deref()) {
                return Err(AuthError::NotFound(format!(
                    "profile '{profile}' not found for provider '{}' on host '{host_id}'",
                    provider.as_str()
                )));
            }
        }

        let now = now_unix_ms();
        let mut results = Vec::with_capacity(candidates.len());
        for rec in candidates {
            let has_credential = match rec.keychain_ref.as_deref() {
                Some(uri) => {
                    let key_ref = KeychainRef::parse_uri(uri)?;
                    self.keychain.has_credential(&key_ref).unwrap_or(false)
                }
                None => false,
            };
            let updated = if rec.host_id == RESERVED_HOST_LOCAL
                && helper_probed_providers.contains(&rec.provider)
            {
                rec
            } else {
                let target = ProbeTarget {
                    host_id: rec.host_id.clone(),
                    provider: rec.provider,
                    provider_kind: rec.provider.kind(),
                    profile: rec.profile.clone(),
                    account_label: rec.account_label.clone(),
                    current_status: rec.status,
                    expires_at_unix_ms: rec.expires_at_unix_ms,
                    config_dir: rec.config_dir.clone(),
                    metadata: rec.metadata.clone(),
                    has_credential,
                    is_active: rec.is_active,
                };
                let outcome = match self.probe_runner.as_deref() {
                    Some(runner) => runner.probe(&target)?,
                    None => evaluate_local_probe(&target, now),
                };
                self.store.update_profile_probe(
                    &rec.host_id,
                    rec.provider,
                    &rec.profile,
                    outcome.status,
                    outcome.expires_at_unix_ms,
                )?
            };
            results.push(ProbeEntry {
                host_id: updated.host_id,
                provider: updated.provider,
                profile: updated.profile,
                status: updated.status,
                expires_at_unix_ms: updated.expires_at_unix_ms,
                has_credential,
                is_active: updated.is_active,
                updated_at_unix_ms: updated.updated_at_unix_ms,
            });
        }

        Ok(ProbeResult {
            host_id,
            probed_count: results.len(),
            results,
        })
    }

    /// Registers an active agent session on `(host_id, provider)` for Tier 2/3 Handoff tracking.
    pub fn register_session(&mut self, record: &SessionRecord) -> Result<(), AuthError> {
        self.store.upsert_session(record)
    }

    /// Removes a tracked agent session on `(host_id, session_id)`.
    pub fn remove_session(&mut self, host_id: &str, session_id: &str) -> Result<bool, AuthError> {
        self.store.remove_session(host_id, session_id)
    }

    /// Lists recorded macOS TCC permissions and DR audit results (`auth.perm_list`, read-only).
    pub fn perm_list(&self, req: &PermListRequest) -> Result<PermListResult, AuthError> {
        let host_id = validate_query_host_id(req.host_id.as_deref())?;
        let canonical_filter = if let Some(ref bid) = req.bundle_id {
            validate_bundle_id(bid)?;
            Some(owo_ctl::tcc_gate::permissions::canonical_bundle_id(bid))
        } else {
            None
        };
        let rows = self.store.list_host_permissions(&host_id, None)?;
        let mut deduped: BTreeMap<(String, String), HostPermissionRecord> = BTreeMap::new();
        for rec in rows {
            let canonical = owo_ctl::tcc_gate::permissions::canonical_bundle_id(&rec.bundle_id);
            if canonical_filter
                .as_ref()
                .is_some_and(|want| canonical != *want)
            {
                continue;
            }
            let key = (canonical.clone(), rec.permission.clone());
            let replace = match deduped.get(&key) {
                None => true,
                Some(existing) => {
                    let existing_canonical = existing.bundle_id == canonical;
                    let rec_canonical = rec.bundle_id == canonical;
                    (rec_canonical && !existing_canonical)
                        || (rec_canonical == existing_canonical
                            && rec.updated_at_unix_ms >= existing.updated_at_unix_ms)
                }
            };
            if replace {
                deduped.insert(key, rec);
            }
        }
        let rows: Vec<_> = deduped.into_values().collect();
        let (missing_count, unstable_dr_count) = count_permission_issues(&rows);
        let items = rows
            .into_iter()
            .map(|mut rec| {
                rec.bundle_id = owo_ctl::tcc_gate::permissions::canonical_bundle_id(&rec.bundle_id);
                HostPermissionItem::from_record(rec)
            })
            .collect();
        Ok(PermListResult {
            schema_version: PERMISSIONS_REGISTRY_SCHEMA_VERSION,
            host_id,
            items,
            missing_count,
            unstable_dr_count,
        })
    }

    /// Records live non-prompting TCC probe results self-reported by an `.app` bundle (`auth.perm_report`).
    pub fn perm_report(&mut self, req: PermReportRequest) -> Result<PermReportResult, AuthError> {
        let (raw_host, bundle_id, entries) = req.into_entries()?;
        let host_id = validate_concrete_host_id(raw_host.as_deref())?;
        let bundle_id = owo_ctl::tcc_gate::permissions::canonical_bundle_id(&bundle_id);
        let updated = self
            .store
            .upsert_host_permissions_batch(&host_id, &bundle_id, &entries)?;
        let items: Vec<HostPermissionItem> = updated
            .into_iter()
            .map(HostPermissionItem::from_record)
            .collect();
        self.sync_workspace_tcc_gate();
        // When an explicit perm_report marks a protected folder Granted with healthy DR,
        // release any prior EPERM latch for that folder so workspace polling resumes cleanly.
        for item in &items {
            if item.status == TccStatus::Granted {
                if let Some(folder) = owo_ctl::TccProtectedFolder::from_permission_slug(&item.permission)
                {
                    let _ = self.workspace.unlock_tcc_scope(folder);
                }
            }
        }
        Ok(PermReportResult {
            host_id,
            bundle_id,
            reported_count: items.len(),
            items,
        })
    }

    /// Runs a local in-process `Security.framework` DR stability audit over installed or
    /// explicitly supplied `.app` bundles and persists results atomically into `host_permissions`
    /// (`auth.perm_audit`). Audits all bundles in memory before writing SQLite so mid-batch
    /// errors leave durable state and `StateTable` untouched; duplicate `bundle_id`s across
    /// paths aggregate fail-closed (any unstable copy marks the bundle unstable).
    pub fn perm_audit(&mut self, req: &PermAuditRequest) -> Result<PermAuditResult, AuthError> {
        let host_id = validate_concrete_host_id(req.host_id.as_deref())?;
        if host_id != RESERVED_HOST_LOCAL {
            return Err(AuthError::InvalidParams(format!(
                "auth.perm_audit only runs locally on host_id '{RESERVED_HOST_LOCAL}' (got '{host_id}')"
            )));
        }

        if let Some(team) = req.expected_team_id.as_deref() {
            validate_team_id(team)?;
        }

        let paths: Vec<PathBuf> = match req.bundle_paths.as_deref() {
            Some(raw_paths) => {
                if raw_paths.is_empty() || raw_paths.len() > MAX_PERM_AUDIT_BUNDLES {
                    return Err(AuthError::InvalidParams(format!(
                        "bundle_paths must contain 1..={MAX_PERM_AUDIT_BUNDLES} paths"
                    )));
                }
                let mut seen = BTreeSet::new();
                let mut validated = Vec::with_capacity(raw_paths.len());
                for raw in raw_paths {
                    let path = validate_bundle_path(raw)?;
                    if seen.insert(path.clone()) {
                        validated.push(path);
                    }
                }
                validated
            }
            None => discover_owo_app_bundles()?,
        };

        let default_auditor = MacOsSecurityAuditor;
        let auditor: &dyn BundleAuditor = self
            .bundle_auditor
            .as_deref()
            .unwrap_or(&default_auditor);

        let mut bundles: Vec<BundleAuditEntry> = Vec::with_capacity(paths.len());
        for path in &paths {
            bundles.push(auditor.audit_bundle(path, req.expected_team_id.as_deref())?);
        }

        // Fail-closed per-bundle aggregation: if two installed paths share a bundle_id and
        // either copy is unstable, persist `dr_stable = false` so alerts cannot be masked.
        let mut by_bundle: BTreeMap<&str, (bool, &str)> = BTreeMap::new();
        for entry in &bundles {
            by_bundle
                .entry(entry.bundle_id.as_str())
                .and_modify(|(stable, fp)| {
                    if !entry.dr_stable && *stable {
                        *stable = false;
                        *fp = entry.dr_fingerprint.as_str();
                    }
                })
                .or_insert((entry.dr_stable, entry.dr_fingerprint.as_str()));
        }
        let batch: Vec<(&str, bool, &str)> = by_bundle
            .into_iter()
            .map(|(bid, (stable, fp))| (bid, stable, fp))
            .collect();
        let persisted = self.store.apply_bundle_dr_audits_batch(&host_id, &batch)?;
        let items: Vec<HostPermissionItem> = persisted
            .into_iter()
            .map(HostPermissionItem::from_record)
            .collect();

        let stable_count = bundles.iter().filter(|b| b.dr_stable).count();
        let unstable_count = bundles.len().saturating_sub(stable_count);
        for entry in &bundles {
            if entry.is_bare_daemon {
                self.audited_bare_daemons.insert(entry.bundle_id.clone());
            } else {
                self.audited_app_bundles.insert(entry.bundle_id.clone());
            }
        }
        self.sync_workspace_tcc_gate();
        Ok(PermAuditResult {
            host_id,
            audited_count: bundles.len(),
            stable_count,
            unstable_count,
            bundles,
            items,
        })
    }

    /// Returns a display-blind plain-English approval walkthrough + verified System Settings
    /// deep link for `(bundle_id, permission)` (`auth.perm_guide`, read-only).
    pub fn perm_guide(&self, req: &PermGuideRequest) -> Result<PermGuideResult, AuthError> {
        let host_id = validate_concrete_host_id(req.host_id.as_deref())?;
        validate_bundle_id(&req.bundle_id)?;
        let bundle_id = owo_ctl::tcc_gate::permissions::canonical_bundle_id(&req.bundle_id);
        let _ = validate_permission_id(&req.permission, true)?;
        let existing =
            self.store
                .get_host_permission(&host_id, &bundle_id, &req.permission)?;
        let current_status = existing
            .as_ref()
            .map_or(TccStatus::Unknown, |rec| rec.status);
        let dr_from_row = existing.as_ref().and_then(|rec| {
            (rec.dr_fingerprint.is_some()
                || rec.permission == crate::permissions::CODE_SIGNING_PERMISSION_ID)
                .then_some(rec.dr_stable)
        });
        let dr_stable = match dr_from_row {
            Some(stable) => Some(stable),
            None if req.permission != crate::permissions::CODE_SIGNING_PERMISSION_ID => self
                .store
                .get_host_permission(
                    &host_id,
                    &bundle_id,
                    crate::permissions::CODE_SIGNING_PERMISSION_ID,
                )?
                .map(|rec| rec.dr_stable),
            None => None,
        };
        build_permission_guide(&bundle_id, &req.permission, current_status, dr_stable)
    }

    fn build_permissions_state_publication(&self) -> Result<StatePublishParams, AuthError> {
        let mut rows = self
            .store
            .list_host_permissions(RESERVED_HOST_LOCAL, None)?;
        let items_total = rows.len();
        let (missing_count, unstable_dr_count) = count_permission_issues(&rows);
        let bare_daemon_warnings: Vec<Value> = rows
            .iter()
            .filter(|r| {
                record_has_unstable_dr(r)
                    && (self.audited_bare_daemons.contains(&r.bundle_id)
                        || (is_bare_daemon_bundle_id(&r.bundle_id)
                            && !self.audited_app_bundles.contains(&r.bundle_id)))
            })
            .map(|r| r.bundle_id.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|bid| Value::String(bid.to_owned()))
            .collect();
        let latched_folders: Vec<Value> = self
            .workspace
            .latched_folder_slugs()
            .into_iter()
            .map(|slug| Value::String(slug.to_owned()))
            .collect();

        let summary_state = if rows.is_empty() && latched_folders.is_empty() {
            SummaryState::Idle
        } else if missing_count > 0
            || unstable_dr_count > 0
            || !bare_daemon_warnings.is_empty()
            || !latched_folders.is_empty()
        {
            SummaryState::Alert
        } else {
            SummaryState::Happy
        };

        // Prioritize alert/missing/unstable entries so truncation never hides actionable problems.
        rows.sort_by(|a, b| {
            let a_alert = a.status != TccStatus::Granted || record_has_unstable_dr(a);
            let b_alert = b.status != TccStatus::Granted || record_has_unstable_dr(b);
            b_alert
                .cmp(&a_alert)
                .then_with(|| a.bundle_id.cmp(&b.bundle_id))
                .then_with(|| a.permission.cmp(&b.permission))
        });

        let mut compact_items: Vec<Value> = rows
            .iter()
            .take(MAX_STATE_PERMISSION_ITEMS)
            .map(compact_permission_state_item)
            .collect();
        let mut truncated = items_total > compact_items.len();

        loop {
            let mut payload = Map::new();
            payload.insert(
                "schema_version".to_owned(),
                Value::from(PERMISSIONS_REGISTRY_SCHEMA_VERSION),
            );
            payload.insert(
                "host_id".to_owned(),
                Value::String(RESERVED_HOST_LOCAL.to_owned()),
            );
            payload.insert("items".to_owned(), Value::Array(compact_items.clone()));
            payload.insert("items_total".to_owned(), Value::from(items_total as u64));
            payload.insert("items_truncated".to_owned(), Value::Bool(truncated));
            payload.insert(
                "missing_count".to_owned(),
                Value::from(missing_count as u64),
            );
            payload.insert(
                "unstable_dr_count".to_owned(),
                Value::from(unstable_dr_count as u64),
            );
            if !bare_daemon_warnings.is_empty() {
                payload.insert(
                    "bare_daemon_warnings".to_owned(),
                    Value::Array(bare_daemon_warnings.clone()),
                );
            }
            if !latched_folders.is_empty() {
                payload.insert(
                    "latched_folders".to_owned(),
                    Value::Array(latched_folders.clone()),
                );
            }

            let params = StatePublishParams {
                service_id: AUTH_SERVICE_ID.to_owned(),
                key: STATE_KEY_PERMISSIONS_LOCAL.to_owned(),
                summary_state: Some(summary_state),
                payload,
                host_id: Some(RESERVED_HOST_LOCAL.to_owned()),
            };
            if params.validate().is_ok() || compact_items.is_empty() {
                params.validate()?;
                return Ok(params);
            }
            compact_items.pop();
            truncated = true;
        }
    }

    pub(crate) fn build_fleet_health_publication(&self) -> Result<StatePublishParams, AuthError> {
        let rows = self
            .store
            .list_host_permissions(RESERVED_HOST_LOCAL, None)?;
        let items: Vec<Value> = rows
            .iter()
            .map(|rec| {
                json!({
                    "bundle_id": owo_ctl::tcc_gate::permissions::canonical_bundle_id(&rec.bundle_id),
                    "id": rec.permission,
                    "permission": rec.permission,
                    "status": rec.status.as_str(),
                    "required": true,
                    "dr_stable": rec.dr_stable,
                    "dr_fingerprint": rec.dr_fingerprint,
                })
            })
            .collect();
        let latched_folders: Vec<Value> = self
            .workspace
            .latched_folder_slugs()
            .into_iter()
            .map(|slug| Value::String(slug.to_owned()))
            .collect();
        let mut local_entries = vec![json!({
            "service_id": AUTH_SERVICE_ID,
            "key": STATE_KEY_PERMISSIONS_LOCAL,
            "payload": {
                "items": items,
                "latched_folders": latched_folders,
            }
        })];
        let (health, extra_entries) = self
            .fleet_health_cache
            .lock()
            .map(|cache| (cache.health.clone(), cache.state_entries.clone()))
            .unwrap_or((None, Vec::new()));
        local_entries.extend(extra_entries.into_iter().filter(|entry| {
            let key = entry.get("key").and_then(Value::as_str);
            let svc = entry.get("service_id").and_then(Value::as_str);
            key != Some(owo_ctl::tcc_gate::permissions::STATE_KEY_FLEET_HEALTH)
                && !(svc == Some(AUTH_SERVICE_ID) && key == Some(STATE_KEY_PERMISSIONS_LOCAL))
        }));
        let summary = owo_ctl::tcc_gate::permissions::summarize_fleet_health(
            health.as_ref(),
            &local_entries,
        );
        let summary_state = if !summary.owod_ok
            || summary.permissions_needing_action > 0
            || summary.version_mismatch_count > 0
        {
            SummaryState::Alert
        } else {
            SummaryState::Happy
        };
        let mut payload = Map::new();
        payload.insert("owod_ok".to_owned(), Value::Bool(summary.owod_ok));
        payload.insert(
            "online_daemons".to_owned(),
            Value::from(summary.online_daemons as u64),
        );
        payload.insert(
            "total_daemons".to_owned(),
            Value::from(summary.total_daemons as u64),
        );
        payload.insert(
            "version_mismatch_count".to_owned(),
            Value::from(summary.version_mismatch_count as u64),
        );
        payload.insert(
            "permissions_needing_action".to_owned(),
            Value::from(summary.permissions_needing_action as u64),
        );
        let params = StatePublishParams {
            service_id: AUTH_SERVICE_ID.to_owned(),
            key: owo_ctl::tcc_gate::permissions::STATE_KEY_FLEET_HEALTH.to_owned(),
            summary_state: Some(summary_state),
            payload,
            host_id: Some(RESERVED_HOST_LOCAL.to_owned()),
        };
        params.validate()?;
        Ok(params)
    }

    /// Builds bounded, immutable read-only `StateTable` projections (`<= 4 KiB` each) under
    /// Functional State Ownership (`service_id = "auth"`), strictly metadata-only and scoped
    /// per `host_id`. Never spawns Keychain subprocesses during state projection.
    pub fn build_state_publications(&self) -> Result<Vec<StatePublishParams>, AuthError> {
        let mut hosts: BTreeSet<String> = self.store.known_hosts()?.into_iter().collect();
        hosts.insert(RESERVED_HOST_LOCAL.to_owned());

        let mut publications = Vec::with_capacity(hosts.len().saturating_add(1));
        let mut fleet_reconnecting = 0usize;
        let mut fleet_pending_handoffs = 0usize;
        let mut fleet_alerts = 0usize;
        let mut fleet_fresh = 0usize;

        for host_id in &hosts {
            let profiles = self.store.list_profiles(host_id)?;
            let tunnels = self.store.list_tunnel_states(host_id)?;
            let pending = self.store.list_pending_handoffs(host_id)?;

            let mut active_entries: Vec<&ProfileRecord> = profiles
                .iter()
                .filter(|p| p.is_active && self.config.is_provider_enabled(p.provider))
                .collect();
            let mut host_alerts = 0usize;
            let mut host_fresh = 0usize;
            for p in &active_entries {
                if p.status == ProfileStatus::NeedsLogin {
                    host_alerts = host_alerts.saturating_add(1);
                } else if p.status == ProfileStatus::Fresh {
                    host_fresh = host_fresh.saturating_add(1);
                }
            }
            // Prioritize alert/expiring/reconnecting active profiles so compaction never hides
            // actionable auth problems when all 17 providers are active with long labels.
            active_entries.sort_by(|a, b| {
                let a_alert = a.status != ProfileStatus::Fresh;
                let b_alert = b.status != ProfileStatus::Fresh;
                b_alert
                    .cmp(&a_alert)
                    .then_with(|| a.provider.as_str().cmp(b.provider.as_str()))
            });

            let mut tunnels_map = Map::new();
            let mut host_reconnecting = 0usize;
            for t in tunnels
                .iter()
                .filter(|t| self.config.is_provider_enabled(t.provider))
            {
                if t.state == TunnelState::Reconnecting {
                    host_reconnecting = host_reconnecting.saturating_add(1);
                } else if t.state == TunnelState::Disconnected {
                    host_alerts = host_alerts.saturating_add(1);
                }
                tunnels_map.insert(
                    t.provider.as_str().to_owned(),
                    json!({
                        "state": t.state.as_str(),
                        "target_profile": t.target_profile,
                        "switch_id": t.switch_id,
                    }),
                );
            }

            let enabled_pending: Vec<&HandoffRecord> = pending
                .iter()
                .filter(|h| self.config.is_provider_enabled(h.provider))
                .collect();
            let pending_total = enabled_pending.len();
            let pending_ids: Vec<Value> = enabled_pending
                .into_iter()
                .take(MAX_STATE_PENDING_HANDOFFS)
                .map(|h| Value::String(h.handoff_id.clone()))
                .collect();

            fleet_reconnecting = fleet_reconnecting.saturating_add(host_reconnecting);
            fleet_pending_handoffs = fleet_pending_handoffs.saturating_add(pending_total);
            fleet_alerts = fleet_alerts.saturating_add(host_alerts);
            fleet_fresh = fleet_fresh.saturating_add(host_fresh);

            let summary_state = if host_alerts > 0 {
                SummaryState::Alert
            } else if host_reconnecting > 0 || pending_total > 0 {
                SummaryState::Working
            } else if host_fresh > 0 {
                SummaryState::Happy
            } else {
                SummaryState::Idle
            };

            let params = build_bounded_host_state_publication(HostStateSnapshot {
                host_id,
                summary_state,
                config: &self.config,
                active_entries: &active_entries,
                tunnels_map: &tunnels_map,
                reconnecting: host_reconnecting > 0,
                pending_ids,
                pending_total,
            })?;
            publications.push(params);
        }

        let fleet_summary = if fleet_alerts > 0 {
            SummaryState::Alert
        } else if fleet_reconnecting > 0 || fleet_pending_handoffs > 0 {
            SummaryState::Working
        } else if fleet_fresh > 0 {
            SummaryState::Happy
        } else {
            SummaryState::Idle
        };

        let hosts_total = hosts.len();
        let bounded_hosts: Vec<Value> = hosts
            .into_iter()
            .take(MAX_STATE_FLEET_HOSTS)
            .map(Value::String)
            .collect();

        let mut fleet_payload = Map::new();
        fleet_payload.insert(
            "enabled_providers".to_owned(),
            json!(self.config.enabled_provider_names()),
        );
        fleet_payload.insert(
            "switch_confirm".to_owned(),
            Value::Bool(self.config.switch_confirm),
        );
        fleet_payload.insert("hosts".to_owned(), Value::Array(bounded_hosts));
        fleet_payload.insert("hosts_count".to_owned(), Value::from(hosts_total as u64));
        fleet_payload.insert(
            "hosts_truncated".to_owned(),
            Value::Bool(hosts_total > MAX_STATE_FLEET_HOSTS),
        );
        fleet_payload.insert(
            "reconnecting_count".to_owned(),
            Value::from(fleet_reconnecting as u64),
        );
        fleet_payload.insert(
            "pending_handoffs_count".to_owned(),
            Value::from(fleet_pending_handoffs as u64),
        );

        let fleet_params = StatePublishParams {
            service_id: AUTH_SERVICE_ID.to_owned(),
            key: "fleet".to_owned(),
            summary_state: Some(fleet_summary),
            payload: fleet_payload,
            host_id: Some(RESERVED_HOST_LOCAL.to_owned()),
        };
        fleet_params.validate()?;
        publications.insert(0, fleet_params);

        publications.push(self.build_permissions_state_publication()?);
        publications.push(self.build_fleet_health_publication()?);

        if !self.provider_quotas.is_empty() {
            let mut providers_obj = Map::new();
            let mut max_5h: Option<u8> = None;
            let mut max_7d: Option<u8> = None;
            for (prov, reading) in &self.provider_quotas {
                if let Some(v) = reading.five_h_pct {
                    max_5h = Some(max_5h.map_or(v, |cur| cur.max(v)));
                }
                if let Some(v) = reading.seven_d_pct {
                    max_7d = Some(max_7d.map_or(v, |cur| cur.max(v)));
                }
                if let Ok(val) = serde_json::to_value(reading) {
                    providers_obj.insert(prov.clone(), val);
                }
            }
            let mut quota_payload = Map::new();
            quota_payload.insert("providers".to_owned(), Value::Object(providers_obj));
            if let Some(v) = max_5h {
                quota_payload.insert("window_5h_pct".to_owned(), Value::from(v));
            }
            if let Some(v) = max_7d {
                quota_payload.insert("window_7d_pct".to_owned(), Value::from(v));
            }
            let quota_params = StatePublishParams {
                service_id: AUTH_SERVICE_ID.to_owned(),
                key: "quota".to_owned(),
                summary_state: Some(SummaryState::Idle),
                payload: quota_payload,
                host_id: Some(RESERVED_HOST_LOCAL.to_owned()),
            };
            if quota_params.validate().is_ok() {
                publications.push(quota_params);
            }
        }

        Ok(publications)
    }

    /// Dispatches a `service.call` action for `service_id = "auth"` and returns the JSON object
    /// result plus `mutated: bool` indicating whether `StateTable` projections should be refreshed.
    pub fn dispatch_action(
        &mut self,
        action: &str,
        arguments: Value,
    ) -> Result<(Map<String, Value>, bool), AuthError> {
        let normalized = action.strip_prefix("auth.").unwrap_or(action);
        match normalized {
            "workspace_status" | "workspace_refresh" => {
                let query = parse_args(arguments, normalized)?;
                let before_latched = self.workspace.latched_folder_slugs();
                let res = self
                    .workspace
                    .query(query, normalized == "workspace_refresh", &self.config)?;
                let mutated = self.workspace.latched_folder_slugs() != before_latched;
                Ok((res, mutated))
            }
            "list" => {
                let args: ListArgs = parse_args(arguments, normalized)?;
                let res = self.list(args.host_id.as_deref(), args.include_disabled)?;
                Ok((to_json_map(&res)?, false))
            }
            "resolve_ref" => {
                let args: ResolveRefRequest = parse_args(arguments, normalized)?;
                let res = self.resolve_ref(&args)?;
                Ok((to_json_map(&res)?, false))
            }
            "profile_upsert" => {
                let args: ProfileUpsertArgs = parse_args(arguments, normalized)?;
                if args.set_active && !self.config.is_provider_enabled(args.provider) {
                    return Err(AuthError::ProviderDisabled {
                        provider: args.provider.as_str().to_owned(),
                    });
                }
                let host_id = validate_concrete_host_id(args.host_id.as_deref())?;
                let rec = self.upsert_profile(&UpsertProfileInput {
                    host_id,
                    provider: args.provider,
                    profile: args.profile,
                    account_label: args.account_label,
                    status: args.status.unwrap_or(ProfileStatus::Unknown),
                    expires_at_unix_ms: args.expires_at_unix_ms,
                    config_dir: args.config_dir,
                    keychain_ref: None,
                    metadata: args.metadata,
                    set_active: args.set_active,
                })?;
                Ok((to_json_map(&rec)?, true))
            }
            "switch" => {
                let args: SwitchRequest = parse_args(arguments, normalized)?;
                let res = self.switch(&args)?;
                Ok((to_json_map(&res)?, true))
            }
            "switch_confirm" => {
                let args: SwitchConfirmRequest = parse_args(arguments, normalized)?;
                let res = self.switch_confirm(&args)?;
                Ok((to_json_map(&res)?, true))
            }
            "reconnect_complete" => {
                let args: ReconnectCompleteRequest = parse_args(arguments, normalized)?;
                let res = self.complete_reconnect(&args)?;
                Ok((to_json_map(&res)?, true))
            }
            "reconnect_fail" => {
                let args: ReconnectFailRequest = parse_args(arguments, normalized)?;
                let res = self.fail_reconnect(&args)?;
                Ok((to_json_map(&res)?, true))
            }
            "login" => {
                let mut arguments = arguments;
                let credential = extract_login_credential(&mut arguments)?;
                let args: LoginArgs = parse_args(arguments, normalized)?;
                let req = LoginRequest {
                    host_id: args.host_id,
                    provider: args.provider,
                    profile: args.profile,
                    account_label: args.account_label,
                    config_dir: args.config_dir,
                    expires_at_unix_ms: args.expires_at_unix_ms,
                    status: args.status,
                    set_active: args.set_active,
                    metadata: args.metadata,
                    credential,
                };
                let res = self.login(&req)?;
                Ok((to_json_map(&res)?, true))
            }
            "logout" => {
                let args: LogoutRequest = parse_args(arguments, normalized)?;
                let res = self.logout(&args)?;
                Ok((to_json_map(&res)?, true))
            }
            "probe" => {
                let args: ProbeRequest = parse_args(arguments, normalized)?;
                let res = self.probe(&args)?;
                let mutated = res.probed_count > 0;
                Ok((to_json_map(&res)?, mutated))
            }
            "probe_report" => {
                let args: ProbeReportArgs = parse_args(arguments, normalized)?;
                let res = self.report_probe(
                    args.host_id.as_deref(),
                    args.provider,
                    &args.profile,
                    args.status,
                    args.expires_at_unix_ms,
                    args.is_active,
                )?;
                Ok((to_json_map(&res)?, true))
            }
            "session_register" => {
                let args: SessionRegisterArgs = parse_args(arguments, normalized)?;
                let host_id = validate_concrete_host_id(args.host_id.as_deref())?;
                let rec = SessionRecord {
                    host_id,
                    session_id: args.session_id,
                    provider: args.provider,
                    profile: args.profile,
                    resume_session_ref: args.resume_session_ref,
                    state: args.state.unwrap_or_else(|| "active".to_owned()),
                    updated_at_unix_ms: now_unix_ms(),
                };
                self.register_session(&rec)?;
                Ok((to_json_map(&rec)?, false))
            }
            "session_remove" => {
                let args: SessionRemoveArgs = parse_args(arguments, normalized)?;
                let host_id = validate_concrete_host_id(args.host_id.as_deref())?;
                let removed = self.remove_session(&host_id, &args.session_id)?;
                let mut out = Map::new();
                out.insert("removed".to_owned(), Value::Bool(removed));
                Ok((out, false))
            }
            "perm_list" => {
                let args: PermListRequest = parse_args(arguments, normalized)?;
                let res = self.perm_list(&args)?;
                Ok((to_json_map(&res)?, false))
            }
            "perm_report" => {
                let args: PermReportRequest = parse_args(arguments, normalized)?;
                let res = self.perm_report(args)?;
                Ok((to_json_map(&res)?, true))
            }
            "perm_audit" => {
                let args: PermAuditRequest = parse_args(arguments, normalized)?;
                let res = self.perm_audit(&args)?;
                let mutated = res.audited_count > 0;
                Ok((to_json_map(&res)?, mutated))
            }
            "perm_guide" => {
                let args: PermGuideRequest = parse_args(arguments, normalized)?;
                let res = self.perm_guide(&args)?;
                Ok((to_json_map(&res)?, false))
            }
            other => Err(AuthError::InvalidParams(format!(
                "unknown auth action '{other}'"
            ))),
        }
    }

    fn next_id(&self, prefix: &str, now_ms: u64) -> String {
        let n = self.seq.fetch_add(1, Ordering::AcqRel);
        format!("{prefix}_{now_ms}_{n}")
    }
}

fn cmd_spec(
    name: &str,
    description: &str,
    risk_tier: RiskTier,
    requires_approval: bool,
    idempotent: bool,
) -> CommandSpec {
    let mut schema = Map::new();
    schema.insert("type".to_owned(), Value::String("object".to_owned()));
    CommandSpec {
        name: name.to_owned(),
        description: description.to_owned(),
        input_schema: schema.clone(),
        output_schema: schema,
        risk_tier,
        requires_approval,
        async_job: false,
        idempotent,
        deprecated: false,
        since_version: Some("2.0.0".to_owned()),
        reversibility: Some(Reversibility::Reversible),
        extra: Map::new(),
    }
}

fn workspace_command(start: bool) -> CommandSpec {
    let mut command = if start {
        cmd_spec(
            "auth.workspace_refresh",
            "Start one external ticket and provider refresh. Read workspace_status for completion.",
            RiskTier::Write,
            false,
            false,
        )
    } else {
        cmd_spec("auth.workspace_status","Read cached local tickets, provider observations and usage without running provider tools.",RiskTier::ReadOnly,false,true)
    };
    command.input_schema.insert("properties".into(),serde_json::json!({"cwd":{"type":"string","description":"Absolute local workspace directory"}}));
    command
        .input_schema
        .insert("required".into(), serde_json::json!(["cwd"]));
    command
        .input_schema
        .insert("additionalProperties".into(), Value::Bool(false));
    command
}

fn perm_list_command() -> CommandSpec {
    let mut command = cmd_spec(
        "auth.perm_list",
        "List per-bundle macOS TCC permission status, Designated Requirement (DR) stability, and missing grants",
        RiskTier::ReadOnly,
        false,
        true,
    );
    command.input_schema.insert(
        "properties".into(),
        json!({
            "host_id": { "type": "string", "description": "Host scope ('local', 'all', or concrete host_id)" },
            "bundle_id": { "type": "string", "description": "Optional reverse-DNS bundle identifier filter (e.g. 'dev.owo.mux')" }
        }),
    );
    command
        .input_schema
        .insert("additionalProperties".into(), Value::Bool(false));
    command
}

fn perm_report_command() -> CommandSpec {
    let mut command = cmd_spec(
        "auth.perm_report",
        "Record live non-prompting macOS TCC probe results self-reported by an OwO .app bundle",
        RiskTier::Write,
        false,
        true,
    );
    command.input_schema.insert(
        "properties".into(),
        json!({
            "host_id": { "type": "string", "description": "Concrete host_id (defaults to 'local')" },
            "bundle_id": { "type": "string", "description": "Reverse-DNS bundle identifier (e.g. 'dev.owo.speak')" },
            "permission": { "type": "string", "description": "Single canonical TCC permission slug (alternative to permissions[])" },
            "status": { "type": "string", "enum": ["granted", "denied", "not_determined", "restricted", "unknown"] },
            "permissions": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "permission": { "type": "string" },
                        "status": { "type": "string", "enum": ["granted", "denied", "not_determined", "restricted", "unknown"] }
                    },
                    "required": ["permission", "status"],
                    "additionalProperties": false
                }
            }
        }),
    );
    command
        .input_schema
        .insert("required".into(), json!(["bundle_id"]));
    command
        .input_schema
        .insert("additionalProperties".into(), Value::Bool(false));
    command
}

fn perm_audit_command() -> CommandSpec {
    let mut command = cmd_spec(
        "auth.perm_audit",
        "Audit installed OwO .app bundle code signatures and Designated Requirements offline via Security.framework",
        RiskTier::Write,
        false,
        true,
    );
    command.input_schema.insert(
        "properties".into(),
        json!({
            "host_id": { "type": "string", "description": "Must be 'local' (local Security.framework inspection)" },
            "bundle_paths": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional explicit absolute .app bundle paths to audit"
            },
            "expected_team_id": { "type": "string", "description": "Optional expected Apple Team ID (subject.OU)" }
        }),
    );
    command
        .input_schema
        .insert("additionalProperties".into(), Value::Bool(false));
    command
}

fn perm_guide_command() -> CommandSpec {
    let mut command = cmd_spec(
        "auth.perm_guide",
        "Return plain-English walkthrough steps and verified macOS System Settings deep link for a bundle permission (display-blind)",
        RiskTier::ReadOnly,
        false,
        true,
    );
    command.input_schema.insert(
        "properties".into(),
        json!({
            "host_id": { "type": "string", "description": "Concrete host_id (defaults to 'local')" },
            "bundle_id": { "type": "string", "description": "Reverse-DNS bundle identifier (e.g. 'dev.owo.mux')" },
            "permission": { "type": "string", "description": "Canonical macOS permission slug" }
        }),
    );
    command
        .input_schema
        .insert("required".into(), json!(["bundle_id", "permission"]));
    command
        .input_schema
        .insert("additionalProperties".into(), Value::Bool(false));
    command
}

fn count_permission_issues(rows: &[HostPermissionRecord]) -> (usize, usize) {
    let missing = rows
        .iter()
        .filter(|r| r.status != TccStatus::Granted)
        .count();
    let unstable_bundles: BTreeSet<&str> = rows
        .iter()
        .filter(|r| record_has_unstable_dr(r))
        .map(|r| r.bundle_id.as_str())
        .collect();
    (missing, unstable_bundles.len())
}

fn compact_permission_state_item(rec: &HostPermissionRecord) -> Value {
    let mut obj = Map::new();
    obj.insert("bundle_id".to_owned(), Value::String(rec.bundle_id.clone()));
    obj.insert("id".to_owned(), Value::String(rec.permission.clone()));
    obj.insert(
        "status".to_owned(),
        Value::String(rec.status.as_str().to_owned()),
    );
    obj.insert("dr_stable".to_owned(), Value::Bool(rec.dr_stable));
    if let Some(ref fp) = rec.dr_fingerprint {
        obj.insert(
            "dr_fingerprint".to_owned(),
            Value::String(fp.get(..40).unwrap_or(fp).to_owned()),
        );
    }
    obj.insert(
        "updated_at_unix_ms".to_owned(),
        Value::from(rec.updated_at_unix_ms),
    );
    Value::Object(obj)
}

fn resolve_ref_command() -> CommandSpec {
    let mut command = cmd_spec(
        "auth.resolve_ref",
        "Resolve read-only, metadata-only Keychain reference URI and non-secret env vars for a concrete (host_id, provider, profile?)",
        RiskTier::ReadOnly,
        false,
        true,
    );
    command.input_schema.insert(
        "properties".into(),
        json!({
            "host_id": { "type": "string", "description": "Concrete host_id (defaults to 'local'; 'all' is forbidden)" },
            "provider": { "type": "string", "description": "Provider slug (e.g. 'anthropic', 'openai', 'bedrock', 'vertex', 'claude')" },
            "profile": { "type": "string", "description": "Optional profile slug (defaults to active profile for provider on host_id)" }
        }),
    );
    command
        .input_schema
        .insert("required".into(), json!(["provider"]));
    command
        .input_schema
        .insert("additionalProperties".into(), Value::Bool(false));
    command.output_schema.insert(
        "properties".into(),
        json!({
            "host_id": { "type": "string" },
            "provider": { "type": "string" },
            "profile": { "type": "string" },
            "provider_kind": { "type": "string", "enum": ["infra_cli", "model_api", "cloud_auth", "agent_session"] },
            "env_var": { "type": "string" },
            "keychain_ref": { "type": "string" },
            "non_secret_env": { "type": "object", "additionalProperties": { "type": "string" } }
        }),
    );
    command
}

/// Builds the canonical [`AbilityManifest`] advertised by `owo-authd` under `service_id = "auth"`.
pub fn auth_ability_manifest() -> Result<AbilityManifest, AuthError> {
    let manifest = AbilityManifest {
        commands: vec![
            workspace_command(false),
            workspace_command(true),
            perm_list_command(),
            perm_report_command(),
            perm_audit_command(),
            perm_guide_command(),
            resolve_ref_command(),
            cmd_spec(
                "auth.list",
                "List enabled fleet auth profiles, tunnel states, and pending handoffs scoped by host_id",
                RiskTier::ReadOnly,
                false,
                true,
            ),
            cmd_spec(
                "auth.login",
                "Log in or initiate login for a profile on a concrete host_id (stores any supplied credential strictly in Keychain)",
                RiskTier::Write,
                false,
                true,
            ),
            cmd_spec(
                "auth.logout",
                "Revoke a profile's Keychain credential, deactivate it, and list affected active session_ids",
                RiskTier::Write,
                false,
                true,
            ),
            cmd_spec(
                "auth.probe",
                "Run metadata-only auth health probes scoped by host_id and auth.enabled_providers",
                RiskTier::Write,
                false,
                true,
            ),
            cmd_spec(
                "auth.profile_upsert",
                "Register or update metadata-only auth profile information for a concrete host_id",
                RiskTier::Write,
                false,
                true,
            ),
            cmd_spec(
                "auth.switch",
                "Switch active auth profile (Tier 1 instant; Tier 2/3 emits Agent Handoff Markdown gated by auth.switch_confirm)",
                RiskTier::Write,
                false,
                false,
            ),
            // Exempt from kernel `requires_approval`: `auth.switch_confirm` IS the confirmation step
            // itself and is already gated by the single-use `handoff_id` minted by `auth.switch`.
            cmd_spec(
                "auth.switch_confirm",
                "Confirm or cancel a pending Tier 2/3 Agent Handoff auth switch",
                RiskTier::Write,
                false,
                false,
            ),
            cmd_spec(
                "auth.reconnect_complete",
                "Clear a tunnel-affecting auth reconnecting transition back to connected",
                RiskTier::Write,
                false,
                false,
            ),
            cmd_spec(
                "auth.reconnect_fail",
                "Mark a tunnel-affecting auth reconnecting transition as disconnected",
                RiskTier::Write,
                false,
                false,
            ),
            cmd_spec(
                "auth.probe_report",
                "Record Zone B2 auth expiry probe metadata without storing raw credentials; adds logged-in Tier 1 CLI accounts",
                RiskTier::Write,
                false,
                true,
            ),
            cmd_spec(
                "auth.session_register",
                "Track an active agent session on a host for Tier 2/3 Agent Handoff flows",
                RiskTier::Write,
                false,
                true,
            ),
            cmd_spec(
                "auth.session_remove",
                "Remove a tracked agent session on a host",
                RiskTier::Write,
                false,
                true,
            ),
        ],
        events: Vec::new(),
        surfaces: Vec::new(),
        macro_layers: Vec::new(),
        extra: Map::new(),
    };
    manifest.validate()?;
    Ok(manifest)
}

/// Validates that an `owo-component.json` satisfies `schema_version = 2` and OwO v2
/// zero-core-edit component manifest invariants (`CHARTER.md` §10.1, `owo-component.schema.json`).
pub fn validate_component_manifest(raw_json: &str) -> Result<BTreeMap<String, Value>, AuthError> {
    let val: Value = serde_json::from_str(raw_json)
        .map_err(|err| AuthError::json("parse owo-component.json", err))?;
    let obj = val.as_object().ok_or_else(|| {
        AuthError::InvalidParams("owo-component.json must be a JSON object".to_owned())
    })?;
    if obj.contains_key("direct_socket_path") || obj.contains_key("unix_path") {
        return Err(AuthError::InvalidParams(
            "owo-component.json forbids direct_socket_path and unix_path (owod-only routing)"
                .to_owned(),
        ));
    }
    if obj.get("schema_version").and_then(Value::as_u64) != Some(2) {
        return Err(AuthError::InvalidParams(
            "owo-component.json schema_version must be 2".to_owned(),
        ));
    }
    let service_id = obj
        .get("service_id")
        .and_then(Value::as_str)
        .ok_or_else(|| AuthError::InvalidParams("missing string service_id".to_owned()))?;
    if !owo_ctl::is_valid_service_id(service_id) {
        return Err(AuthError::InvalidParams(format!(
            "invalid service_id '{service_id}' in owo-component.json"
        )));
    }
    let version = obj
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| AuthError::InvalidParams("missing string version".to_owned()))?;
    if version.parse::<owo_ctl::ProtocolVersion>().is_err() {
        return Err(AuthError::InvalidParams(format!(
            "invalid SemVer version '{version}' in owo-component.json"
        )));
    }
    let launch = obj
        .get("launch")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            AuthError::InvalidParams("owo-component.json requires a 'launch' object".to_owned())
        })?;
    let has_launch_target = launch
        .get("bin_rel")
        .and_then(Value::as_str)
        .is_some_and(is_safe_rel_path)
        || launch
            .get("executable_rel")
            .and_then(Value::as_str)
            .is_some_and(is_safe_rel_path)
        || launch
            .get("bundle_name")
            .and_then(Value::as_str)
            .is_some_and(|b| b.ends_with(".app"));
    if !has_launch_target {
        return Err(AuthError::InvalidParams(
            "owo-component.json launch requires valid bin_rel, executable_rel, or bundle_name"
                .to_owned(),
        ));
    }
    if let Some(dbs) = obj
        .get("storage")
        .and_then(|s| s.get("sqlite_dbs"))
        .and_then(Value::as_array)
    {
        for db in dbs {
            let rel = db.get("rel_path").and_then(Value::as_str).ok_or_else(|| {
                AuthError::InvalidParams("sqlite_dbs entry missing rel_path".to_owned())
            })?;
            if !is_safe_rel_path(rel) {
                return Err(AuthError::InvalidParams(format!(
                    "invalid sqlite_dbs rel_path '{rel}'"
                )));
            }
            if db
                .get("schema_version")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                < 1
            {
                return Err(AuthError::InvalidParams(
                    "sqlite_dbs schema_version must be >= 1".to_owned(),
                ));
            }
        }
    }
    Ok(obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
}

fn is_safe_rel_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 256 || path.starts_with('/') || path.ends_with('/') {
        return false;
    }
    path.split('/').all(|seg| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    })
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

struct HostStateSnapshot<'a> {
    host_id: &'a str,
    summary_state: SummaryState,
    config: &'a AuthConfig,
    active_entries: &'a [&'a ProfileRecord],
    tunnels_map: &'a Map<String, Value>,
    reconnecting: bool,
    pending_ids: Vec<Value>,
    pending_total: usize,
}

fn build_bounded_host_state_publication(
    mut snap: HostStateSnapshot<'_>,
) -> Result<StatePublishParams, AuthError> {
    let enabled_names = snap.config.enabled_provider_names();
    let mut label_cap: Option<usize> = Some(128);
    let mut active_limit = snap.active_entries.len();

    loop {
        let mut active_by_provider = Map::new();
        for p in snap.active_entries.iter().take(active_limit) {
            let mut entry = Map::new();
            entry.insert("profile".to_owned(), Value::String(p.profile.clone()));
            if let Some(cap) = label_cap {
                entry.insert(
                    "account_label".to_owned(),
                    Value::String(truncate_utf8(&p.account_label, cap).to_owned()),
                );
            }
            entry.insert(
                "status".to_owned(),
                Value::String(p.status.as_str().to_owned()),
            );
            entry.insert(
                "provider_kind".to_owned(),
                Value::String(p.provider.kind().as_str().to_owned()),
            );
            entry.insert(
                "tier".to_owned(),
                Value::String(p.provider.switch_tier().as_str().to_owned()),
            );
            entry.insert(
                "has_credential".to_owned(),
                Value::Bool(p.keychain_ref.is_some()),
            );
            active_by_provider.insert(p.provider.as_str().to_owned(), Value::Object(entry));
        }

        let mut payload = Map::new();
        payload.insert("host_id".to_owned(), Value::String(snap.host_id.to_owned()));
        payload.insert("enabled_providers".to_owned(), json!(enabled_names));
        payload.insert(
            "switch_confirm".to_owned(),
            Value::Bool(snap.config.switch_confirm),
        );
        payload.insert(
            "active_profiles".to_owned(),
            Value::Object(active_by_provider),
        );
        if active_limit < snap.active_entries.len() {
            payload.insert("active_profiles_truncated".to_owned(), Value::Bool(true));
        }
        payload.insert("tunnels".to_owned(), Value::Object(snap.tunnels_map.clone()));
        payload.insert("reconnecting".to_owned(), Value::Bool(snap.reconnecting));
        payload.insert(
            "pending_handoffs".to_owned(),
            Value::Array(snap.pending_ids.clone()),
        );
        payload.insert(
            "pending_handoffs_count".to_owned(),
            Value::from(snap.pending_total as u64),
        );
        payload.insert(
            "pending_handoffs_truncated".to_owned(),
            Value::Bool(snap.pending_total > snap.pending_ids.len()),
        );

        let params = StatePublishParams {
            service_id: AUTH_SERVICE_ID.to_owned(),
            key: format!("host.{}", snap.host_id),
            summary_state: Some(snap.summary_state),
            payload,
            host_id: Some(snap.host_id.to_owned()),
        };
        if params.validate().is_ok() {
            return Ok(params);
        }

        // Progressively tighten payload to stay within `owo_ctl::MAX_STATE_PAYLOAD_BYTES` (4 KiB):
        // 1) trim pending handoff IDs, 2) shorten/omit account_label, 3) drop tail non-alert profiles.
        if !snap.pending_ids.is_empty() {
            snap.pending_ids.pop();
        } else if label_cap == Some(128) {
            label_cap = Some(32);
        } else if label_cap == Some(32) {
            label_cap = None;
        } else if active_limit > 0 {
            active_limit -= 1;
        } else {
            params.validate()?;
            return Ok(params);
        }
    }
}

fn normalize_metadata_env_key(provider: ProviderId, raw_key: &str) -> Option<&str> {
    let lower = raw_key.to_ascii_lowercase();
    match (provider, lower.as_str()) {
        (ProviderId::Aws | ProviderId::Bedrock, "aws_profile" | "profile") => Some("AWS_PROFILE"),
        (ProviderId::Aws | ProviderId::Bedrock, "aws_region" | "region") => Some("AWS_REGION"),
        (ProviderId::Vertex, "google_cloud_project" | "project") => Some("GOOGLE_CLOUD_PROJECT"),
        (ProviderId::Vertex, "google_cloud_location" | "location" | "region") => {
            Some("GOOGLE_CLOUD_LOCATION")
        }
        (ProviderId::Local, "openai_base_url" | "base_url") => Some("OPENAI_BASE_URL"),
        (ProviderId::Local, "ollama_host") => Some("OLLAMA_HOST"),
        _ => {
            if !raw_key.is_empty()
                && raw_key.as_bytes()[0].is_ascii_uppercase()
                && raw_key
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            {
                Some(raw_key)
            } else {
                None
            }
        }
    }
}

fn validate_no_conflicting_env_aliases(
    provider: ProviderId,
    metadata: &BTreeMap<String, String>,
) -> Result<(), AuthError> {
    let mut seen: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    for (raw_key, val) in metadata {
        if let Some(env_key) = normalize_metadata_env_key(provider, raw_key) {
            if let Some(&(prev_key, prev_val)) = seen.get(env_key) {
                if prev_val != val.as_str() {
                    return Err(AuthError::InvalidParams(format!(
                        "conflicting metadata keys '{prev_key}' and '{raw_key}' both map to '{env_key}'"
                    )));
                }
            } else {
                seen.insert(env_key, (raw_key.as_str(), val.as_str()));
            }
        }
    }
    Ok(())
}

fn build_non_secret_env(rec: &ProfileRecord) -> Result<BTreeMap<String, String>, AuthError> {
    validate_no_conflicting_env_aliases(rec.provider, &rec.metadata)?;
    let mut env = BTreeMap::new();
    for (raw_key, val) in &rec.metadata {
        if let Some(env_key) = normalize_metadata_env_key(rec.provider, raw_key) {
            env.insert(env_key.to_owned(), val.clone());
        }
    }
    if let Some(dir) = rec.config_dir.as_deref().filter(|d| !d.is_empty()) {
        let derived_key = match rec.provider {
            ProviderId::Claude => Some("CLAUDE_CONFIG_DIR"),
            ProviderId::Codex => Some("CODEX_HOME"),
            _ => None,
        };
        if let Some(key) = derived_key {
            if !env.contains_key(key) {
                validate_metadata_entry("non_secret_env", key, dir)?;
                env.insert(key.to_owned(), dir.to_owned());
            }
        }
    }
    Ok(env)
}

fn has_non_secret_auth_metadata(provider: ProviderId, metadata: &BTreeMap<String, String>) -> bool {
    metadata.iter().any(|(k, v)| {
        !v.trim().is_empty()
            && matches!(
                (provider, normalize_metadata_env_key(provider, k)),
                (ProviderId::Local, Some("OPENAI_BASE_URL" | "OLLAMA_HOST"))
                    | (ProviderId::Bedrock, Some("AWS_PROFILE" | "AWS_REGION"))
                    | (ProviderId::Vertex, Some("GOOGLE_CLOUD_PROJECT"))
            )
    })
}

fn classify_expiry_status(expires_at_unix_ms: Option<u64>, now_ms: u64) -> ProfileStatus {
    const EXPIRING_WINDOW_MS: u64 = 3_600_000;
    match expires_at_unix_ms {
        Some(exp) if exp <= now_ms => ProfileStatus::NeedsLogin,
        Some(exp) if exp.saturating_sub(now_ms) <= EXPIRING_WINDOW_MS => ProfileStatus::Expiring,
        _ => ProfileStatus::Fresh,
    }
}

fn evaluate_local_probe(target: &ProbeTarget, now_ms: u64) -> ProbeOutcome {
    let status = if target.current_status == ProfileStatus::Reconnecting {
        ProfileStatus::Reconnecting
    } else if matches!(
        target.provider_kind,
        ProviderKind::ModelApi | ProviderKind::CloudAuth
    ) {
        let logged_out_non_keychain = !target.has_credential
            && !target.is_active
            && target.current_status == ProfileStatus::NeedsLogin;
        let has_material = target.has_credential
            || (!logged_out_non_keychain
                && has_non_secret_auth_metadata(target.provider, &target.metadata));
        if !has_material {
            ProfileStatus::NeedsLogin
        } else {
            classify_expiry_status(target.expires_at_unix_ms, now_ms)
        }
    } else if let Some(exp) = target.expires_at_unix_ms {
        let exp_status = classify_expiry_status(Some(exp), now_ms);
        if exp_status == ProfileStatus::Fresh
            && !(target.has_credential || target.current_status == ProfileStatus::Fresh)
        {
            ProfileStatus::NeedsLogin
        } else {
            exp_status
        }
    } else if target.has_credential {
        match target.current_status {
            ProfileStatus::Unknown | ProfileStatus::NeedsLogin => ProfileStatus::Fresh,
            other => other,
        }
    } else {
        ProfileStatus::NeedsLogin
    };
    ProbeOutcome {
        status,
        expires_at_unix_ms: target.expires_at_unix_ms,
    }
}

fn extract_login_credential(arguments: &mut Value) -> Result<Option<CredentialBlob>, AuthError> {
    let Some(obj) = arguments.as_object_mut() else {
        return Ok(None);
    };
    let Some(raw_val) = obj.remove("credential") else {
        return Ok(None);
    };
    match raw_val {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(CredentialBlob::from_utf8(s)?)),
        _ => Err(AuthError::InvalidParams(
            "credential must be a string".to_owned(),
        )),
    }
}

fn parse_args<T: serde::de::DeserializeOwned>(
    arguments: Value,
    action: &str,
) -> Result<T, AuthError> {
    serde_json::from_value(arguments).map_err(|err| {
        AuthError::InvalidParams(format!("invalid arguments for auth.{action}: {err}"))
    })
}

pub(crate) fn to_json_map<T: Serialize>(value: &T) -> Result<Map<String, Value>, AuthError> {
    let val =
        serde_json::to_value(value).map_err(|err| AuthError::json("serialize result", err))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(AuthError::InvalidParams(
            "serialized action result was not a JSON object".to_owned(),
        )),
    }
}

fn unreachable_executor_err(program: &str) -> Result<SwitchCommandOutput, AuthError> {
    Err(AuthError::CommandFailed {
        command: program.to_owned(),
        details: "switch executor unavailable".to_owned(),
    })
}

fn sanitize_cli_failure(program: &str, code: Option<i32>, stderr: &str, stdout: &str) -> String {
    const MAX_REASON_BYTES: usize = 180;
    let raw = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    let candidate = if raw.is_empty() {
        match code {
            Some(c) => format!("{program} exited with status {c}"),
            None => format!("{program} execution failed"),
        }
    } else if crate::secret_guard::reject_raw_credentials("cli_output", raw).is_err() {
        match code {
            Some(c) => format!("{program} exited with status {c} (output redacted)"),
            None => format!("{program} execution failed (output redacted)"),
        }
    } else {
        let cleaned: String = raw
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .chars()
            .map(|c| {
                let codepoint = u32::from(c);
                if codepoint < 0x20 || codepoint == 0x7F {
                    ' '
                } else {
                    c
                }
            })
            .collect();
        let trimmed = cleaned.trim();
        let mut end = trimmed.len().min(MAX_REASON_BYTES);
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        let single_line = trimmed[..end].trim();
        if single_line.is_empty() {
            format!("{program} exited with status {}", code.unwrap_or(-1))
        } else {
            single_line.to_owned()
        }
    };
    candidate
}
