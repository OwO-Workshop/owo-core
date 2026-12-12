//! Core `owo-authd` domain service: configurable `auth.enabled_providers` filtering,
//! Keychain-only credential isolation, 3-tier switching with Agent Handoff Markdown gated
//! by `auth.switch_confirm`, concrete `host_id` scoping, tunnel `reconnecting` transitions,
//! `AbilityManifest`, and Functional State Ownership (`StateTable`) projections.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use owo_ctl::{
    AbilityManifest, CommandSpec, EventSpec, RESERVED_HOST_LOCAL, Reversibility, RiskTier,
    StatePublishParams, SummaryState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::AuthError;
use crate::handoff::{HandoffPlanInput, render_handoff_markdown};
use crate::keychain::{CredentialBlob, KeychainBackend, KeychainRef};
use crate::model::{
    AUTH_SERVICE_ID, AuthConfig, AuthProvider, HandoffRecord, HandoffStatus, ProfileRecord,
    ProfileStatus, SessionRecord, SwitchResult, SwitchStatus, TunnelRecord, TunnelState,
    validate_concrete_host_id, validate_query_host_id, validate_slug,
};
use crate::secret_guard::reject_raw_credentials;
use crate::store::{AuthStore, UpsertProfileInput, now_unix_ms};

/// Metadata-only profile summary returned by `auth.list` (never contains raw credentials).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileView {
    pub host_id: String,
    pub provider: AuthProvider,
    pub tier: String,
    pub profile: String,
    pub account_label: String,
    pub status: ProfileStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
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

/// Stateful fleet auth domain service backed by hardened metadata-only [`AuthStore`]
/// and injectable [`KeychainBackend`].
pub struct AuthService<K: KeychainBackend> {
    store: AuthStore,
    keychain: K,
    config: AuthConfig,
    seq: AtomicU64,
}

impl<K: KeychainBackend> AuthService<K> {
    /// Constructs a new [`AuthService`] with the given metadata store, Keychain backend,
    /// and initial [`AuthConfig`].
    #[must_use]
    pub fn new(store: AuthStore, keychain: K, config: AuthConfig) -> Self {
        Self {
            store,
            keychain,
            config,
            seq: AtomicU64::new(1),
        }
    }

    /// Immutable reference to the active [`AuthConfig`].
    #[must_use]
    pub const fn config(&self) -> &AuthConfig {
        &self.config
    }

    /// Replaces the active [`AuthConfig`] (e.g. after syncing `config.get` / `config.changed`).
    pub fn set_config(&mut self, config: AuthConfig) {
        self.config = config;
    }

    /// Updates `auth.enabled_providers` from a wire JSON array value, failing closed on invalid items.
    pub fn apply_enabled_providers_value(&mut self, value: &Value) -> Result<(), AuthError> {
        let arr = value.as_array().ok_or_else(|| {
            AuthError::InvalidParams("auth.enabled_providers must be a JSON string array".to_owned())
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

    /// Immutable reference to the metadata-only [`AuthStore`].
    #[must_use]
    pub const fn store(&self) -> &AuthStore {
        &self.store
    }

    /// Mutable reference to the metadata-only [`AuthStore`].
    pub fn store_mut(&mut self) -> &mut AuthStore {
        &mut self.store
    }

    /// Immutable reference to the [`KeychainBackend`].
    #[must_use]
    pub const fn keychain(&self) -> &K {
        &self.keychain
    }

    /// Upserts metadata-only profile information into `authd.db`.
    pub fn upsert_profile(&mut self, input: &UpsertProfileInput) -> Result<ProfileRecord, AuthError> {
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
                    self.keychain.has_credential(&key_ref)?
                }
                None => false,
            };
            profiles.push(ProfileView {
                host_id: rec.host_id,
                provider: rec.provider,
                tier: rec.provider.switch_tier().as_str().to_owned(),
                profile: rec.profile,
                account_label: rec.account_label,
                status: rec.status,
                expires_at_unix_ms: rec.expires_at_unix_ms,
                config_dir: rec.config_dir,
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
    ///   providers (`aws`, `tailscale`) transition into explicit `reconnecting` state.
    /// - **Tier 2 (`agy`, `claude`, `kimi`, `grok`) & Tier 3 (`codex`):** emits structured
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
            let status_override = if req.provider.affects_tunnel() {
                Some(ProfileStatus::Reconnecting)
            } else {
                None
            };
            let previous_profile = self.store.activate_profile(
                &host_id,
                req.provider,
                &req.profile,
                status_override,
            )?;

            let tunnel = if req.provider.affects_tunnel() {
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
                self.store.upsert_tunnel_state(&rec)?;
                Some(rec)
            } else {
                None
            };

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

        let handoff_id = self.next_id("hnd", now);
        let handoff_markdown = render_handoff_markdown(&HandoffPlanInput {
            handoff_id: handoff_id.clone(),
            host_id: host_id.clone(),
            provider: req.provider,
            tier,
            from_profile: active_profile.clone(),
            to_profile: req.profile.clone(),
            active_sessions: sessions.into_iter().collect(),
            config_dir: target.config_dir,
        })?;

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

        // Auto-magic mode (`auth.switch_confirm == false`): still emits Handoff Markdown and applies.
        let previous_profile =
            self.store
                .activate_profile(&host_id, req.provider, &req.profile, None)?;
        let record = HandoffRecord {
            handoff_id,
            host_id: host_id.clone(),
            provider: req.provider,
            from_profile: previous_profile.clone(),
            to_profile: req.profile.clone(),
            tier,
            status: HandoffStatus::AutoConfirmed,
            handoff_markdown,
            created_at_unix_ms: now,
            resolved_at_unix_ms: Some(now),
        };
        self.store.insert_handoff(&record)?;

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

        let existing = self
            .store
            .get_handoff(&req.handoff_id)?
            .ok_or_else(|| AuthError::NotFound(format!("handoff '{}' not found", req.handoff_id)))?;
        if !self.config.is_provider_enabled(existing.provider) {
            return Err(AuthError::ProviderDisabled {
                provider: existing.provider.as_str().to_owned(),
            });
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

    /// Clears a tunnel-affecting `reconnecting` state back to `connected` cleanly.
    pub fn complete_reconnect(
        &mut self,
        req: &ReconnectCompleteRequest,
    ) -> Result<TunnelRecord, AuthError> {
        let host_id = validate_concrete_host_id(req.host_id.as_deref())?;
        let current = self
            .store
            .get_tunnel_state(&host_id, req.provider)?
            .ok_or_else(|| {
                AuthError::NotFound(format!(
                    "no tunnel state recorded for provider '{}' on host '{host_id}'",
                    req.provider.as_str()
                ))
            })?;
        if current.state != TunnelState::Reconnecting {
            return Err(AuthError::Conflict(format!(
                "tunnel for '{}' on '{host_id}' is '{}', not 'reconnecting'",
                req.provider.as_str(),
                current.state.as_str()
            )));
        }
        if let Some(ref expected_switch_id) = req.switch_id {
            validate_slug("switch_id", expected_switch_id)?;
            if current.switch_id.as_deref() != Some(expected_switch_id.as_str()) {
                return Err(AuthError::Conflict(format!(
                    "switch_id mismatch for '{}' on '{host_id}'",
                    req.provider.as_str()
                )));
            }
        }

        let updated = TunnelRecord {
            host_id: host_id.clone(),
            provider: req.provider,
            state: TunnelState::Connected,
            target_profile: current.target_profile.clone(),
            switch_id: current.switch_id,
            reason: None,
            updated_at_unix_ms: now_unix_ms(),
        };
        self.store.upsert_tunnel_state(&updated)?;

        if let Some(active) = self.store.get_active_profile(&host_id, req.provider)? {
            let _ = self.store.update_profile_probe(
                &host_id,
                req.provider,
                &active.profile,
                ProfileStatus::Fresh,
                active.expires_at_unix_ms,
            )?;
        }

        Ok(updated)
    }

    /// Transitions a `reconnecting` tunnel into `disconnected` with a sanitized reason.
    pub fn fail_reconnect(&mut self, req: &ReconnectFailRequest) -> Result<TunnelRecord, AuthError> {
        let host_id = validate_concrete_host_id(req.host_id.as_deref())?;
        reject_raw_credentials("reason", &req.reason)?;
        let current = self
            .store
            .get_tunnel_state(&host_id, req.provider)?
            .ok_or_else(|| {
                AuthError::NotFound(format!(
                    "no tunnel state recorded for provider '{}' on host '{host_id}'",
                    req.provider.as_str()
                ))
            })?;
        if current.state != TunnelState::Reconnecting {
            return Err(AuthError::Conflict(format!(
                "tunnel for '{}' on '{host_id}' is '{}', not 'reconnecting'",
                req.provider.as_str(),
                current.state.as_str()
            )));
        }
        if let Some(ref expected_switch_id) = req.switch_id {
            validate_slug("switch_id", expected_switch_id)?;
            if current.switch_id.as_deref() != Some(expected_switch_id.as_str()) {
                return Err(AuthError::Conflict(format!(
                    "switch_id mismatch for '{}' on '{host_id}'",
                    req.provider.as_str()
                )));
            }
        }

        let updated = TunnelRecord {
            host_id: host_id.clone(),
            provider: req.provider,
            state: TunnelState::Disconnected,
            target_profile: current.target_profile,
            switch_id: current.switch_id,
            reason: Some(req.reason.clone()),
            updated_at_unix_ms: now_unix_ms(),
        };
        self.store.upsert_tunnel_state(&updated)?;

        if let Some(active) = self.store.get_active_profile(&host_id, req.provider)? {
            let _ = self.store.update_profile_probe(
                &host_id,
                req.provider,
                &active.profile,
                ProfileStatus::NeedsLogin,
                active.expires_at_unix_ms,
            )?;
        }

        Ok(updated)
    }

    /// Applies an online expiry probe report from Zone B2 `owo-auth-probe` (disabled providers
    /// fail closed with [`AuthError::ProviderDisabled`]).
    pub fn report_probe(
        &mut self,
        host_id: Option<&str>,
        provider: AuthProvider,
        profile: &str,
        status: ProfileStatus,
        expires_at_unix_ms: Option<u64>,
    ) -> Result<ProfileRecord, AuthError> {
        let host = validate_concrete_host_id(host_id)?;
        if !self.config.is_provider_enabled(provider) {
            return Err(AuthError::ProviderDisabled {
                provider: provider.as_str().to_owned(),
            });
        }
        self.store
            .update_profile_probe(&host, provider, profile, status, expires_at_unix_ms)
    }

    /// Registers an active agent session on `(host_id, provider)` for Tier 2/3 Handoff tracking.
    pub fn register_session(&mut self, record: &SessionRecord) -> Result<(), AuthError> {
        self.store.upsert_session(record)
    }

    /// Removes a tracked agent session on `(host_id, session_id)`.
    pub fn remove_session(&mut self, host_id: &str, session_id: &str) -> Result<bool, AuthError> {
        self.store.remove_session(host_id, session_id)
    }

    /// Builds read-only immutable `StateTable` projections (`<= 4 KiB` each) under Functional
    /// State Ownership (`service_id = "auth"`), strictly metadata-only and scoped per `host_id`.
    pub fn build_state_publications(&self) -> Result<Vec<StatePublishParams>, AuthError> {
        let mut hosts: BTreeSet<String> = self.store.known_hosts()?.into_iter().collect();
        hosts.insert(RESERVED_HOST_LOCAL.to_owned());

        let mut publications = Vec::with_capacity(hosts.len().saturating_add(1));
        let mut fleet_reconnecting = 0usize;
        let mut fleet_pending_handoffs = 0usize;
        let mut fleet_alerts = 0usize;
        let mut fleet_fresh = 0usize;

        for host_id in &hosts {
            let view = self.list(Some(host_id), false)?;
            let mut active_by_provider = Map::new();
            let mut host_alerts = 0usize;
            let mut host_fresh = 0usize;
            for p in view.profiles.iter().filter(|p| p.is_active) {
                if p.status == ProfileStatus::NeedsLogin {
                    host_alerts = host_alerts.saturating_add(1);
                } else if p.status == ProfileStatus::Fresh {
                    host_fresh = host_fresh.saturating_add(1);
                }
                active_by_provider.insert(
                    p.provider.as_str().to_owned(),
                    json!({
                        "profile": p.profile,
                        "account_label": p.account_label,
                        "status": p.status.as_str(),
                        "tier": p.tier,
                        "has_credential": p.has_credential,
                    }),
                );
            }

            let mut tunnels_map = Map::new();
            let mut host_reconnecting = 0usize;
            for t in &view.tunnels {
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

            let pending_ids: Vec<Value> = view
                .pending_handoffs
                .iter()
                .map(|h| Value::String(h.handoff_id.clone()))
                .collect();

            fleet_reconnecting = fleet_reconnecting.saturating_add(host_reconnecting);
            fleet_pending_handoffs = fleet_pending_handoffs.saturating_add(pending_ids.len());
            fleet_alerts = fleet_alerts.saturating_add(host_alerts);
            fleet_fresh = fleet_fresh.saturating_add(host_fresh);

            let summary_state = if host_alerts > 0 {
                SummaryState::Alert
            } else if host_reconnecting > 0 || !pending_ids.is_empty() {
                SummaryState::Working
            } else if host_fresh > 0 {
                SummaryState::Happy
            } else {
                SummaryState::Idle
            };

            let mut payload = Map::new();
            payload.insert("host_id".to_owned(), Value::String(host_id.clone()));
            payload.insert(
                "enabled_providers".to_owned(),
                json!(self.config.enabled_provider_names()),
            );
            payload.insert(
                "switch_confirm".to_owned(),
                Value::Bool(self.config.switch_confirm),
            );
            payload.insert("active_profiles".to_owned(), Value::Object(active_by_provider));
            payload.insert("tunnels".to_owned(), Value::Object(tunnels_map));
            payload.insert(
                "reconnecting".to_owned(),
                Value::Bool(host_reconnecting > 0),
            );
            payload.insert(
                "pending_handoffs".to_owned(),
                Value::Array(pending_ids),
            );

            let params = StatePublishParams {
                service_id: AUTH_SERVICE_ID.to_owned(),
                key: format!("host.{host_id}"),
                summary_state: Some(summary_state),
                payload,
                host_id: Some(host_id.clone()),
            };
            params.validate()?;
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

        let mut fleet_payload = Map::new();
        fleet_payload.insert(
            "enabled_providers".to_owned(),
            json!(self.config.enabled_provider_names()),
        );
        fleet_payload.insert(
            "switch_confirm".to_owned(),
            Value::Bool(self.config.switch_confirm),
        );
        fleet_payload.insert(
            "hosts".to_owned(),
            Value::Array(hosts.into_iter().map(Value::String).collect()),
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
            "list" => {
                let args: ListArgs = parse_args(arguments, action)?;
                let res = self.list(args.host_id.as_deref(), args.include_disabled)?;
                Ok((to_json_map(&res)?, false))
            }
            "profile_upsert" => {
                let args: ProfileUpsertArgs = parse_args(arguments, action)?;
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
                    set_active: args.set_active,
                })?;
                Ok((to_json_map(&rec)?, true))
            }
            "switch" => {
                let args: SwitchRequest = parse_args(arguments, action)?;
                let res = self.switch(&args)?;
                Ok((to_json_map(&res)?, true))
            }
            "switch_confirm" => {
                let args: SwitchConfirmRequest = parse_args(arguments, action)?;
                let res = self.switch_confirm(&args)?;
                Ok((to_json_map(&res)?, true))
            }
            "reconnect_complete" => {
                let args: ReconnectCompleteRequest = parse_args(arguments, action)?;
                let res = self.complete_reconnect(&args)?;
                Ok((to_json_map(&res)?, true))
            }
            "reconnect_fail" => {
                let args: ReconnectFailRequest = parse_args(arguments, action)?;
                let res = self.fail_reconnect(&args)?;
                Ok((to_json_map(&res)?, true))
            }
            "probe_report" => {
                let args: ProbeReportArgs = parse_args(arguments, action)?;
                let res = self.report_probe(
                    args.host_id.as_deref(),
                    args.provider,
                    &args.profile,
                    args.status,
                    args.expires_at_unix_ms,
                )?;
                Ok((to_json_map(&res)?, true))
            }
            "session_register" => {
                let args: SessionRegisterArgs = parse_args(arguments, action)?;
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
                let args: SessionRemoveArgs = parse_args(arguments, action)?;
                let host_id = validate_concrete_host_id(args.host_id.as_deref())?;
                let removed = self.remove_session(&host_id, &args.session_id)?;
                let mut out = Map::new();
                out.insert("removed".to_owned(), Value::Bool(removed));
                Ok((out, false))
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

/// Builds the canonical [`AbilityManifest`] advertised by `owo-authd` under `service_id = "auth"`.
pub fn auth_ability_manifest() -> Result<AbilityManifest, AuthError> {
    let empty_schema = || -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("type".to_owned(), Value::String("object".to_owned()));
        m
    };

    let manifest = AbilityManifest {
        commands: vec![
            CommandSpec {
                name: "auth.list".to_owned(),
                description: "List enabled fleet auth profiles, tunnel states, and pending handoffs scoped by host_id".to_owned(),
                input_schema: empty_schema(),
                output_schema: empty_schema(),
                risk_tier: RiskTier::ReadOnly,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            },
            CommandSpec {
                name: "auth.profile_upsert".to_owned(),
                description: "Register or update metadata-only auth profile information for a concrete host_id".to_owned(),
                input_schema: empty_schema(),
                output_schema: empty_schema(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            },
            CommandSpec {
                name: "auth.switch".to_owned(),
                description: "Switch active auth profile (Tier 1 instant; Tier 2/3 emits Agent Handoff Markdown gated by auth.switch_confirm)".to_owned(),
                input_schema: empty_schema(),
                output_schema: empty_schema(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: false,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            },
            CommandSpec {
                name: "auth.switch_confirm".to_owned(),
                description: "Confirm or cancel a pending Tier 2/3 Agent Handoff auth switch".to_owned(),
                input_schema: empty_schema(),
                output_schema: empty_schema(),
                risk_tier: RiskTier::Write,
                requires_approval: true,
                async_job: false,
                idempotent: false,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            },
            CommandSpec {
                name: "auth.reconnect_complete".to_owned(),
                description: "Clear a tunnel-affecting auth reconnecting transition back to connected".to_owned(),
                input_schema: empty_schema(),
                output_schema: empty_schema(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: false,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            },
            CommandSpec {
                name: "auth.reconnect_fail".to_owned(),
                description: "Mark a tunnel-affecting auth reconnecting transition as disconnected".to_owned(),
                input_schema: empty_schema(),
                output_schema: empty_schema(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: false,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            },
            CommandSpec {
                name: "auth.probe_report".to_owned(),
                description: "Record Zone B2 auth expiry probe metadata without storing raw credentials".to_owned(),
                input_schema: empty_schema(),
                output_schema: empty_schema(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            },
            CommandSpec {
                name: "auth.session_register".to_owned(),
                description: "Track an active agent session on a host for Tier 2/3 Agent Handoff flows".to_owned(),
                input_schema: empty_schema(),
                output_schema: empty_schema(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            },
            CommandSpec {
                name: "auth.session_remove".to_owned(),
                description: "Remove a tracked agent session on a host".to_owned(),
                input_schema: empty_schema(),
                output_schema: empty_schema(),
                risk_tier: RiskTier::Write,
                requires_approval: false,
                async_job: false,
                idempotent: true,
                deprecated: false,
                since_version: Some("2.0.0".to_owned()),
                reversibility: Some(Reversibility::Reversible),
                extra: Map::new(),
            },
        ],
        events: vec![
            EventSpec {
                topic: "auth.switched".to_owned(),
                description: "Emitted when an active auth profile switches on a host".to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
            EventSpec {
                topic: "auth.handoff.pending".to_owned(),
                description: "Emitted when a Tier 2/3 switch awaits auth.switch_confirm".to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
            EventSpec {
                topic: "auth.tunnel.state".to_owned(),
                description: "Emitted when a tunnel-affecting provider enters or clears reconnecting".to_owned(),
                payload_schema: None,
                extra: Map::new(),
            },
        ],
        surfaces: Vec::new(),
        macro_layers: Vec::new(),
        extra: Map::new(),
    };
    manifest.validate()?;
    Ok(manifest)
}

/// Validates that the embedded or supplied `owo-component.json` satisfies `schema_version = 2`
/// and OwO v2 zero-core-edit component manifest invariants (`CHARTER.md` §10.1).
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
    if obj.get("launch").and_then(Value::as_object).is_none() {
        return Err(AuthError::InvalidParams(
            "owo-component.json requires a 'launch' object".to_owned(),
        ));
    }
    Ok(obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
}

fn parse_args<T: serde::de::DeserializeOwned>(
    arguments: Value,
    action: &str,
) -> Result<T, AuthError> {
    serde_json::from_value(arguments)
        .map_err(|err| AuthError::InvalidParams(format!("invalid arguments for auth.{action}: {err}")))
}

fn to_json_map<T: Serialize>(value: &T) -> Result<Map<String, Value>, AuthError> {
    let val = serde_json::to_value(value).map_err(|err| AuthError::json("serialize result", err))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(AuthError::InvalidParams(
            "serialized action result was not a JSON object".to_owned(),
        )),
    }
}
