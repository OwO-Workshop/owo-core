//! Service registry, `call_stack` cycle guard, per-service circuit breaker,
//! `(owner_pid, pidversion)` ownership stamping, `1.5s` boot-reconcile window,
//! `2s` on-demand hung-daemon eviction, prefix-relative `owo-component.json` rescan,
//! and macOS `kqueue` `EVFILT_PROC` `NOTE_EXIT` process watcher (`CHARTER.md` §§3, 10.5).

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::time::Duration;

pub use owo_ctl::manifest::{
    derive_install_prefix_from_exe, infer_owning_root_for_component_dir, ComponentLaunchSpec,
    ComponentScanRoot, ComponentSurfacePolicy, KeepAlivePolicy, KernelCommandPolicy, ProcessType,
    ENV_APP_BUNDLE_DIRS,
};
use owo_ctl::{
    enforce_call_deadline, is_circuit_breaker_fault, is_valid_approval_id, is_valid_host_id,
    is_valid_service_id, set_fd_cloexec, validate_call_stack,
    validate_service_namespace_registration, AbilitiesGetParams, AbilitiesGetResult,
    AbilityManifest, ComponentInfo, ComponentListResult, ComponentState, CtlError, ErrorCode,
    ErrorObject, PeerCodeSigningIdentity, ProductAbilitiesRecord, ProtocolCompat,
    ProtocolTransport, RegisterParams, RegisterResult, ServiceHealthStatus, VerifiedPeer,
    MAX_CONNS_PER_SERVICE,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::supervisor::SupervisionMode;

/// Boot-reconcile grace window on startup (`1.5s`, `CHARTER.md` §10.5).
pub const DEFAULT_BOOT_RECONCILE_WINDOW_MS: u64 = 1_500;

/// On-demand hung-daemon eviction deadline (`2s`, `CHARTER.md` §10.5).
pub const DEFAULT_HUNG_EVICTION_MS: u64 = 2_000;

/// Default `service.call` timeout when caller omits `timeout_ms` (`30s`).
pub const DEFAULT_SERVICE_CALL_TIMEOUT_MS: u64 = 30_000;

/// Consecutive fault threshold before tripping a per-service circuit breaker (`v2-master.md` §2.2).
pub const CIRCUIT_BREAKER_THRESHOLD: u32 = 5;

/// Cooldown window before an open circuit transitions to `HalfOpen` (`30s`).
pub const CIRCUIT_BREAKER_COOLDOWN_MS: u64 = 30_000;

/// Crash count within `CRASH_LOOP_WINDOW_MS` that marks a service `Degraded`.
pub const CRASH_LOOP_THRESHOLD: usize = 5;

/// Sliding window for crash-loop detection (`60s`).
pub const CRASH_LOOP_WINDOW_MS: u64 = 60_000;

/// Kernel-verified `(owner_pid, pidversion)` identity preventing PID-reuse aliasing
/// across service registrations, `StateTable` entries, leases, and open streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OwnerIdentity {
    pub pid: i32,
    pub pidversion: i32,
}

impl OwnerIdentity {
    /// Creates a new [`OwnerIdentity`] from explicit `(pid, pidversion)` coordinates.
    #[must_use]
    pub const fn new(pid: i32, pidversion: i32) -> Self {
        Self { pid, pidversion }
    }

    /// Extracts `(pid, pidversion)` from a kernel-verified peer credential.
    #[must_use]
    pub const fn from_peer(peer: &VerifiedPeer) -> Self {
        Self {
            pid: peer.pid,
            pidversion: peer.pidversion,
        }
    }
}

/// Per-service circuit breaker state (`Closed -> Open -> HalfOpen`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    Closed { consecutive_faults: u32 },
    Open { opened_at_ms: u64, cooldown_ms: u64 },
    HalfOpen { probe_in_flight: bool },
}

impl Default for CircuitState {
    fn default() -> Self {
        Self::Closed {
            consecutive_faults: 0,
        }
    }
}

impl CircuitState {
    fn allow_call(&mut self, now_mono_ms: u64) -> Result<(), u64> {
        match *self {
            Self::Closed { .. } => Ok(()),
            Self::Open {
                opened_at_ms,
                cooldown_ms,
            } => {
                let elapsed = now_mono_ms.saturating_sub(opened_at_ms);
                if elapsed >= cooldown_ms {
                    *self = Self::HalfOpen {
                        probe_in_flight: true,
                    };
                    Ok(())
                } else {
                    Err(cooldown_ms.saturating_sub(elapsed))
                }
            }
            Self::HalfOpen { probe_in_flight } => {
                if probe_in_flight {
                    Err(500)
                } else {
                    *self = Self::HalfOpen {
                        probe_in_flight: true,
                    };
                    Ok(())
                }
            }
        }
    }

    fn record_success(&mut self) {
        *self = Self::Closed {
            consecutive_faults: 0,
        };
    }

    fn record_error(&mut self, code: ErrorCode, now_mono_ms: u64) {
        // Red-Team Invariant #1: `CYCLE_DETECTED` and caller validation errors must never trip
        // the breaker; if received during a `HalfOpen` probe, release the probe lock so the
        // service cannot wedge permanently.
        if !is_circuit_breaker_fault(&CtlError::stream(code, "")) {
            if matches!(*self, Self::HalfOpen { .. }) {
                *self = Self::HalfOpen {
                    probe_in_flight: false,
                };
            }
            return;
        }
        match *self {
            Self::Closed { consecutive_faults } => {
                let next = consecutive_faults.saturating_add(1);
                if next >= CIRCUIT_BREAKER_THRESHOLD {
                    *self = Self::Open {
                        opened_at_ms: now_mono_ms,
                        cooldown_ms: CIRCUIT_BREAKER_COOLDOWN_MS,
                    };
                } else {
                    *self = Self::Closed {
                        consecutive_faults: next,
                    };
                }
            }
            Self::Open { .. } | Self::HalfOpen { .. } => {
                *self = Self::Open {
                    opened_at_ms: now_mono_ms,
                    cooldown_ms: CIRCUIT_BREAKER_COOLDOWN_MS,
                };
            }
        }
    }
}

/// Reason a registered service was removed/marked offline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvictionReason {
    ProcessExited,
    HungTimeout,
    PeerDisconnected,
    ExplicitUnregister,
}

/// Record emitted whenever a service is evicted so the hub cleans up its state, leases,
/// stream slots, and pending forwarded waiters immediately.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvictedService {
    pub service_id: String,
    pub owner: OwnerIdentity,
    pub session_id: String,
    pub reason: EvictionReason,
}

/// Validated `service.call` routing decision produced before zero-parse forwarding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedCall {
    pub service_id: String,
    pub target_session_id: String,
    pub target_owner: OwnerIdentity,
    pub action: String,
    pub next_call_stack: Vec<String>,
    pub effective_timeout_ms: u64,
    pub deadline_unix_ms: u64,
    /// Derived from the matched `CommandSpec.requires_approval` in the target's `AbilityManifest`.
    pub requires_approval: bool,
    /// True when the target service negotiated `FEATURE_CALLER_IDENTITY` during `hello`.
    pub caller_identity_enabled: bool,
}

/// Live or offline service entry tracked by [`ServiceRegistry`].
#[derive(Debug, Clone)]
pub struct RegisteredService {
    pub service_id: String,
    pub version: String,
    pub build_commit: Option<String>,
    pub owner: OwnerIdentity,
    pub session_id: String,
    pub client_id: String,
    pub host_id: Option<String>,
    pub capabilities: Vec<String>,
    pub abilities: AbilityManifest,
    pub protocol_version: Option<String>,
    pub negotiated_protocol_version: Option<String>,
    pub protocol_compat: Option<ProtocolCompat>,
    pub online: bool,
    pub caller_identity_enabled: bool,
    pub registered_at_ms: u64,
    pub last_seen_ms: u64,
    pub health_status: ServiceHealthStatus,
    pub last_error: Option<String>,
    pub circuit: CircuitState,
    pub crash_timestamps_ms: VecDeque<u64>,
    pub pending_probe_since_ms: Option<u64>,
    /// Kernel-verified code-signing identity captured at `service.register`.
    pub peer_sig: Option<PeerCodeSigningIdentity>,
    /// Kernel-stamped MCP trust published on `service.discover`.
    pub kernel_trust: owo_ctl::KernelTrust,
}

/// Declarative kernel policy retained from a scanned `owo-component.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComponentKernelRecord {
    /// Per-action journal/redact/`caller_pid` policy.
    pub kernel_commands: BTreeMap<String, KernelCommandPolicy>,
    /// Config key that autostarts this component when flipped to boolean `true`.
    pub autostart_on_config_key: Option<String>,
    /// Prefix-relative private data directory under `$OWO_HOME`.
    pub data_dir_rel: Option<String>,
    /// Mux surface adapter metadata.
    pub surfaces: Vec<ComponentSurfacePolicy>,
    /// Verified component owning root used for first-party trust.
    pub owning_root: PathBuf,
    /// When `true`, `owo doctor` includes this service in core alignment.
    pub doctor_core_alignment: bool,
    /// When `true`, the scanned manifest resolved to an `.app` bundle.
    pub app_bundle: bool,
}

/// Summary health entry returned by [`ServiceRegistry::health_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceHealthRecord {
    pub service_id: String,
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_commit: Option<String>,
    pub online: bool,
    pub status: ServiceHealthStatus,
    pub owner: OwnerIdentity,
    pub last_error: Option<String>,
}

/// Discovered component record pairing wire-level [`ComponentInfo`] with its optional typed
/// [`ComponentLaunchSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredComponent {
    pub info: ComponentInfo,
    pub launch: Option<ComponentLaunchSpec>,
    /// Declarative kernel policy copied from the parsed component manifest.
    pub kernel: ComponentKernelRecord,
}

/// Derives an install prefix from `OWO_PREFIX` or by walking up `bin/` / `libexec/` /
/// `releases/<rev>` from `std::env::current_exe()`.
#[must_use]
pub fn derive_install_prefix() -> Option<PathBuf> {
    owo_ctl::manifest::derive_install_prefix().ok().flatten()
}

/// Compatibility helper parsing `.app` bundle directories with per-segment filtering when an
/// override list contains a bad entry (delegating validation to `owo_ctl::manifest::parse_app_bundle_dirs`).
///
/// Production callers use [`default_app_bundle_dirs`], which fails closed on malformed
/// `OWO_APP_BUNDLE_DIRS`.
#[must_use]
pub fn app_bundle_dirs_from(env_override: Option<&OsStr>, home: Option<&OsStr>) -> Vec<PathBuf> {
    if let Ok(dirs) = owo_ctl::manifest::parse_app_bundle_dirs(env_override, home) {
        return dirs;
    }
    if let Some(raw) = env_override {
        let mut seen = BTreeSet::new();
        return std::env::split_paths(raw)
            .filter_map(|p| {
                if p.as_os_str().is_empty() {
                    return None;
                }
                owo_ctl::manifest::parse_app_bundle_dirs(Some(p.as_os_str()), None)
                    .ok()
                    .and_then(|mut v| v.pop())
            })
            .filter(|p| seen.insert(p.clone()))
            .collect();
    }
    owo_ctl::manifest::parse_app_bundle_dirs(None, None).unwrap_or_default()
}

/// Returns the `.app` scan directories in priority order, honoring `OWO_APP_BUNDLE_DIRS`
/// fail-closed when set (returning empty if invalid) or defaulting to `/Applications` and
/// `~/Applications` (preserving `/Applications` if `HOME` is unset or invalid).
#[must_use]
pub fn default_app_bundle_dirs() -> Vec<PathBuf> {
    let env_override = std::env::var_os(ENV_APP_BUNDLE_DIRS);
    if env_override.is_some() {
        // Explicit `OWO_APP_BUNDLE_DIRS` fails closed to no app dirs when malformed.
        return owo_ctl::manifest::parse_app_bundle_dirs(env_override.as_deref(), None)
            .unwrap_or_default();
    }
    let home = std::env::var_os("HOME");
    match owo_ctl::manifest::parse_app_bundle_dirs(None, home.as_deref()) {
        Ok(dirs) => dirs,
        Err(_) => vec![PathBuf::from("/Applications")],
    }
}

/// Authoritative in-memory registry for `service.*` discovery, call routing, cycle checks,
/// circuit breakers, boot-reconcile grace, hung-daemon eviction, and component manifests.
#[derive(Debug)]
pub struct ServiceRegistry {
    services: BTreeMap<String, RegisteredService>,
    components: BTreeMap<String, ComponentInfo>,
    launch_specs: BTreeMap<String, ComponentLaunchSpec>,
    component_kernel: BTreeMap<String, ComponentKernelRecord>,
    required_team_id: Option<String>,
    enforce_signed_trust: bool,
    registry_rev: u64,
    boot_started_ms: u64,
    boot_reconcile_window_ms: u64,
    hung_eviction_ms: u64,
}

impl ServiceRegistry {
    /// Creates a new [`ServiceRegistry`] stamped with monotonic `boot_started_ms` (`CLOCK_UPTIME_RAW`),
    /// using the canonical `1.5s` boot-reconcile window and `2s` hung-daemon eviction timeout.
    #[must_use]
    pub fn new(boot_started_ms: u64) -> Self {
        Self::with_windows(
            boot_started_ms,
            DEFAULT_BOOT_RECONCILE_WINDOW_MS,
            DEFAULT_HUNG_EVICTION_MS,
        )
    }

    /// Creates a [`ServiceRegistry`] with explicit boot-reconcile and hung-eviction windows.
    #[must_use]
    pub fn with_windows(
        boot_started_ms: u64,
        boot_reconcile_window_ms: u64,
        hung_eviction_ms: u64,
    ) -> Self {
        Self {
            services: BTreeMap::new(),
            components: BTreeMap::new(),
            launch_specs: BTreeMap::new(),
            component_kernel: BTreeMap::new(),
            required_team_id: None,
            enforce_signed_trust: false,
            registry_rev: 0,
            boot_started_ms,
            boot_reconcile_window_ms,
            hung_eviction_ms,
        }
    }

    /// Returns the monotonic `registry_rev` incremented on every registration or eviction.
    #[must_use]
    pub const fn registry_rev(&self) -> u64 {
        self.registry_rev
    }

    /// Returns `true` while within the `1.5s` startup boot-reconcile window (`CLOCK_UPTIME_RAW`).
    #[must_use]
    pub const fn is_in_boot_reconcile(&self, now_mono_ms: u64) -> bool {
        now_mono_ms.saturating_sub(self.boot_started_ms) < self.boot_reconcile_window_ms
    }

    /// Returns remaining milliseconds in the boot-reconcile window (`0` once closed).
    #[must_use]
    pub const fn boot_reconcile_remaining_ms(&self, now_mono_ms: u64) -> u64 {
        let elapsed = now_mono_ms.saturating_sub(self.boot_started_ms);
        self.boot_reconcile_window_ms.saturating_sub(elapsed)
    }

    /// Enforces Red-Team Invariant #9 (`<= MAX_CONNS_PER_SERVICE` active connections per service).
    pub fn check_connection_quota(
        service_id: &str,
        active_for_service: usize,
    ) -> Result<(), CtlError> {
        if active_for_service >= MAX_CONNS_PER_SERVICE {
            return Err(CtlError::stream(
                ErrorCode::TooManyInflight,
                format!(
                    "service '{service_id}' exceeded max connections ({MAX_CONNS_PER_SERVICE})"
                ),
            ));
        }
        Ok(())
    }

    /// Registers a service under its kernel-verified `(owner_pid, pidversion)`.
    ///
    /// Rejects duplicate live registrations by a different `(pid, pidversion)` with
    /// [`ErrorCode::Conflict`] (Red-Team Invariant #9) and enforces reserved `owo-*` namespace
    /// signing policy when `enforce_team_id` is enabled.
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &mut self,
        params: RegisterParams,
        owner: OwnerIdentity,
        session_id: String,
        client_id: String,
        protocol_version: Option<String>,
        negotiated_protocol_version: Option<String>,
        protocol_compat: Option<ProtocolCompat>,
        peer_sig: Option<&PeerCodeSigningIdentity>,
        required_team_id: Option<&str>,
        enforce_team_id: bool,
        now_mono_ms: u64,
    ) -> Result<RegisterResult, CtlError> {
        params.validate()?;
        validate_service_namespace_registration(
            &params.service_id,
            peer_sig,
            required_team_id,
            enforce_team_id,
        )?;

        if let Some(existing) = self.services.get(&params.service_id) {
            if existing.online && existing.owner != owner {
                return Err(CtlError::stream(
                    ErrorCode::Conflict,
                    format!(
                        "service '{}' is already registered live by pid {} (pidversion {})",
                        params.service_id, existing.owner.pid, existing.owner.pidversion
                    ),
                ));
            }
        }

        let mut crash_timestamps_ms = self
            .services
            .get(&params.service_id)
            .map(|svc| svc.crash_timestamps_ms.clone())
            .unwrap_or_default();
        prune_old_crashes(&mut crash_timestamps_ms, now_mono_ms);
        let health_status = if crash_timestamps_ms.len() >= CRASH_LOOP_THRESHOLD {
            ServiceHealthStatus::Degraded
        } else {
            ServiceHealthStatus::Healthy
        };

        self.registry_rev = self.registry_rev.saturating_add(1);
        let service_id = params.service_id.clone();
        let build_commit = params.build_commit().map(str::to_owned);
        self.required_team_id = required_team_id.map(str::to_owned);
        self.enforce_signed_trust = enforce_team_id;
        let component_present = self.component_kernel.contains_key(&service_id)
            || self.components.contains_key(&service_id);
        let kernel_trust = crate::kernel_policy::kernel_trust_for_peer(
            peer_sig,
            required_team_id,
            component_present,
            enforce_team_id,
        );

        let entry = RegisteredService {
            service_id: params.service_id,
            version: params.version,
            build_commit,
            owner,
            session_id,
            client_id,
            host_id: params.host_id,
            capabilities: params.capabilities,
            abilities: params.abilities,
            protocol_version,
            negotiated_protocol_version,
            protocol_compat,
            online: true,
            caller_identity_enabled: false,
            registered_at_ms: now_mono_ms,
            last_seen_ms: now_mono_ms,
            health_status,
            last_error: None,
            circuit: CircuitState::default(),
            crash_timestamps_ms,
            pending_probe_since_ms: None,
            peer_sig: peer_sig.cloned(),
            kernel_trust,
        };
        self.services.insert(service_id.clone(), entry);
        self.recompute_kernel_trust();

        Ok(RegisterResult {
            registered: true,
            service_id,
            registry_rev: self.registry_rev,
        })
    }

    /// Records whether `service_id` negotiated `FEATURE_CALLER_IDENTITY` during `hello` so
    /// `owod` only stamps `caller_pid`/`caller_role`/`caller_service_id` onto peers that accept
    /// them (preserving wire compatibility with un-upgraded strict peers like `owo-harness-mcp`).
    pub fn set_caller_identity_enabled(&mut self, service_id: &str, enabled: bool) {
        if let Some(svc) = self.services.get_mut(service_id) {
            svc.caller_identity_enabled = enabled;
        }
    }

    /// Returns an immutable reference to a registered service by `service_id`.
    #[must_use]
    pub fn get(&self, service_id: &str) -> Option<&RegisteredService> {
        self.services.get(service_id)
    }

    /// Returns `true` iff `service_id` is currently registered online by `(owner, session_id)`.
    #[must_use]
    pub fn is_live_owner(&self, service_id: &str, owner: OwnerIdentity, session_id: &str) -> bool {
        self.services
            .get(service_id)
            .is_some_and(|svc| svc.online && svc.owner == owner && svc.session_id == session_id)
    }

    /// Implements `service.discover` / `abilities.get` returning validated `ProductAbilitiesRecord`s.
    pub fn discover(&self, params: &AbilitiesGetParams) -> Result<AbilitiesGetResult, CtlError> {
        params.validate()?;
        let mut products = Vec::new();
        for svc in self.services.values() {
            if let Some(ref filter) = params.service_id {
                if &svc.service_id != filter {
                    continue;
                }
            }
            if !params.include_offline && !svc.online {
                continue;
            }
            let pid = u32::try_from(svc.owner.pid).ok().filter(|&p| p > 0);
            products.push(ProductAbilitiesRecord {
                service_id: svc.service_id.clone(),
                version: svc.version.clone(),
                online: svc.online,
                pid,
                protocol_version: svc.protocol_version.clone(),
                negotiated_protocol_version: svc.negotiated_protocol_version.clone(),
                transport: Some(ProtocolTransport::Owod),
                protocol_compat: svc.protocol_compat,
                capabilities: svc.capabilities.clone(),
                abilities: svc.abilities.clone(),
                kernel_trust: svc.kernel_trust,
            });
        }
        let result = AbilitiesGetResult { products };
        result.validate()?;
        Ok(result)
    }

    /// Zero-parse `service.call` validation & routing helper used by the `&RawValue` hot path.
    ///
    /// Enforces `call_stack` cycle detection (including seeding the initiating `caller_service_id`
    /// so `A -> B -> A` re-entrant loops always fail closed with `CycleDetected`), `deadline_unix_ms`
    /// clamping, and the per-service circuit breaker without touching or parsing `arguments`.
    #[allow(clippy::too_many_arguments)]
    pub fn validate_and_route_raw_call(
        &mut self,
        caller_service_id: Option<&str>,
        service_id: &str,
        action: &str,
        call_stack: &[String],
        timeout_ms: Option<u64>,
        deadline_unix_ms: Option<u64>,
        idempotency_key: Option<&str>,
        target_host: Option<&str>,
        approval_token: Option<&str>,
        now_unix_ms: u64,
        now_mono_ms: u64,
    ) -> Result<ValidatedCall, CtlError> {
        if !is_valid_service_id(service_id) {
            return Err(CtlError::InvalidParams(format!(
                "invalid service_id '{service_id}'"
            )));
        }
        if action.is_empty()
            || action.len() > 64
            || !action
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            || !action.as_bytes()[0].is_ascii_lowercase()
        {
            return Err(CtlError::InvalidParams(format!(
                "invalid service.call action '{action}'"
            )));
        }
        if let Some(ms) = timeout_ms {
            if !(100..=30_000).contains(&ms) {
                return Err(CtlError::InvalidParams(format!(
                    "timeout_ms {ms} outside 100..=30000"
                )));
            }
        }
        if deadline_unix_ms == Some(0) {
            return Err(CtlError::InvalidParams(
                "deadline_unix_ms must be >= 1".into(),
            ));
        }
        if let Some(key) = idempotency_key {
            if key.is_empty() || key.len() > 128 || key.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err(CtlError::InvalidParams(
                    "invalid idempotency_key format".into(),
                ));
            }
        }
        if let Some(host) = target_host {
            if !is_valid_host_id(host) || host == "all" {
                return Err(CtlError::InvalidParams(format!(
                    "invalid target_host '{host}'"
                )));
            }
        }
        if let Some(token) = approval_token {
            if !is_valid_approval_id(token) {
                return Err(CtlError::InvalidParams(format!(
                    "invalid approval_token '{token}'"
                )));
            }
        }

        // Cycle protection (Red-Team Invariant #1): reject direct self-calls (`A -> A`) and seed
        // initiating `caller_service_id` into `call_stack` so `A -> B -> A` always fails closed.
        if caller_service_id == Some(service_id) {
            return Err(CtlError::CycleDetected(format!(
                "direct self-call cycle detected for service_id '{service_id}'"
            )));
        }
        let next_call_stack = if let Some(caller) = caller_service_id {
            if call_stack.iter().any(|s| s == caller) {
                validate_call_stack(call_stack, service_id)?
            } else {
                let mut seeded = Vec::with_capacity(call_stack.len().saturating_add(1));
                seeded.extend_from_slice(call_stack);
                seeded.push(caller.to_owned());
                validate_call_stack(&seeded, service_id)?
            }
        } else {
            validate_call_stack(call_stack, service_id)?
        };

        let requested_timeout = timeout_ms.unwrap_or(DEFAULT_SERVICE_CALL_TIMEOUT_MS);
        let (effective_timeout_ms, clamped_deadline_unix_ms) =
            enforce_call_deadline(deadline_unix_ms, requested_timeout, now_unix_ms)?;

        let in_boot_reconcile = self.is_in_boot_reconcile(now_mono_ms);
        let reconcile_remaining = self.boot_reconcile_remaining_ms(now_mono_ms);

        let Some(svc) = self.services.get_mut(service_id) else {
            return Err(unavailable_service_error(
                service_id,
                if in_boot_reconcile {
                    "boot_reconciling"
                } else {
                    "offline"
                },
                if in_boot_reconcile {
                    Some(reconcile_remaining.max(50))
                } else {
                    None
                },
                in_boot_reconcile,
            ));
        };

        if !svc.online {
            return Err(unavailable_service_error(
                service_id,
                if in_boot_reconcile {
                    "boot_reconciling"
                } else {
                    "offline"
                },
                if in_boot_reconcile {
                    Some(reconcile_remaining.max(50))
                } else {
                    None
                },
                true,
            ));
        }

        // Fail-closed advertised-ability gating (Refs #592): when a service registered a non-empty
        // `AbilityManifest`, reject any unadvertised action with `METHOD_NOT_FOUND` BEFORE touching
        // the circuit breaker or forwarding to the target service.
        let requires_approval = check_advertised_command_approval(
            &svc.abilities.commands,
            service_id,
            action,
        )?;

        if let Err(retry_after_ms) = svc.circuit.allow_call(now_mono_ms) {
            return Err(unavailable_service_error(
                service_id,
                "circuit_open",
                Some(retry_after_ms),
                true,
            ));
        }

        Ok(ValidatedCall {
            service_id: svc.service_id.clone(),
            target_session_id: svc.session_id.clone(),
            target_owner: svc.owner,
            action: action.to_owned(),
            next_call_stack,
            effective_timeout_ms,
            deadline_unix_ms: clamped_deadline_unix_ms,
            requires_approval,
            caller_identity_enabled: svc.caller_identity_enabled,
        })
    }

    /// Releases an in-flight `HalfOpen` probe slot if pre-dispatch framing/transport failed
    /// before the request reached the target service.
    pub fn release_half_open_probe(&mut self, service_id: &str) {
        if let Some(svc) = self.services.get_mut(service_id) {
            if matches!(svc.circuit, CircuitState::HalfOpen { .. }) {
                svc.circuit = CircuitState::HalfOpen {
                    probe_in_flight: false,
                };
            }
        }
    }

    /// Records a successful forwarded `service.call` outcome (closes/resets the circuit breaker).
    pub fn record_call_success(&mut self, service_id: &str, now_mono_ms: u64) {
        if let Some(svc) = self.services.get_mut(service_id) {
            svc.circuit.record_success();
            svc.last_seen_ms = now_mono_ms;
            svc.pending_probe_since_ms = None;
        }
    }

    /// Records an error outcome for a forwarded `service.call` (`CycleDetected` is ignored).
    pub fn record_call_error(&mut self, service_id: &str, code: ErrorCode, now_mono_ms: u64) {
        if let Some(svc) = self.services.get_mut(service_id) {
            svc.circuit.record_error(code, now_mono_ms);
            if is_circuit_breaker_fault(&CtlError::stream(code, "")) {
                svc.last_error = Some(code.as_str().to_owned());
            }
        }
    }

    /// Marks an on-demand liveness probe as in-flight for `service_id` at `now_mono_ms`
    /// (`CLOCK_UPTIME_RAW`), starting the `2s` hung-daemon eviction timer if not already running.
    pub fn begin_health_probe(
        &mut self,
        service_id: &str,
        now_mono_ms: u64,
    ) -> Result<(), CtlError> {
        let Some(svc) = self.services.get_mut(service_id) else {
            return Err(unavailable_service_error(
                service_id, "offline", None, false,
            ));
        };
        if !svc.online {
            return Err(unavailable_service_error(service_id, "offline", None, true));
        }
        if svc.pending_probe_since_ms.is_none() {
            svc.pending_probe_since_ms = Some(now_mono_ms);
        }
        Ok(())
    }

    /// Acknowledges a liveness probe / health report from the matching `(owner_pid, pidversion)`.
    ///
    /// Rejects cross-owner reports with [`ErrorCode::Forbidden`] to defeat PID-reuse aliasing.
    pub fn ack_health_probe(
        &mut self,
        service_id: &str,
        owner: OwnerIdentity,
        status: ServiceHealthStatus,
        last_error: Option<String>,
        now_mono_ms: u64,
    ) -> Result<(), CtlError> {
        let Some(svc) = self.services.get_mut(service_id) else {
            return Err(unavailable_service_error(
                service_id, "offline", None, false,
            ));
        };
        if svc.owner != owner {
            return Err(CtlError::stream(
                ErrorCode::Forbidden,
                format!(
                    "health report for '{service_id}' rejected: owner mismatch ({:?} != {:?})",
                    owner, svc.owner
                ),
            ));
        }
        svc.pending_probe_since_ms = None;
        svc.last_seen_ms = now_mono_ms;
        svc.health_status = status;
        svc.last_error = last_error;
        Ok(())
    }

    /// Returns the earliest monotonic deadline (ms) at which an online service with an unanswered
    /// health probe will be evicted (never earlier than the end of the boot-reconcile window).
    #[must_use]
    pub fn next_hung_eviction_deadline_ms(&self) -> Option<u64> {
        let boot_end = self
            .boot_started_ms
            .saturating_add(self.boot_reconcile_window_ms);
        self.services
            .values()
            .filter(|svc| svc.online)
            .filter_map(|svc| svc.pending_probe_since_ms)
            .map(|started| started.saturating_add(self.hung_eviction_ms).max(boot_end))
            .min()
    }

    /// Evaluates on-demand `2s` hung-daemon eviction (`CLOCK_UPTIME_RAW`).
    ///
    /// During the `1.5s` boot-reconcile window, booting services are spared. Once outside
    /// boot-reconcile, any online service whose unanswered probe has elapsed `>= hung_eviction_ms`
    /// (`2_000 ms`) is marked offline, its circuit breaker records a `Timeout` fault, and an
    /// [`EvictedService`] record is returned for immediate waiter/state/lease cleanup.
    pub fn evict_hung_services(&mut self, now_mono_ms: u64) -> Vec<EvictedService> {
        if self.is_in_boot_reconcile(now_mono_ms) {
            return Vec::new();
        }
        let mut evicted = Vec::new();
        for svc in self.services.values_mut() {
            if !svc.online {
                continue;
            }
            if let Some(started_ms) = svc.pending_probe_since_ms {
                if now_mono_ms.saturating_sub(started_ms) >= self.hung_eviction_ms {
                    svc.online = false;
                    svc.pending_probe_since_ms = None;
                    svc.health_status = ServiceHealthStatus::Error;
                    svc.last_error = Some("hung daemon evicted after 2s probe timeout".into());
                    svc.circuit.record_error(ErrorCode::Timeout, now_mono_ms);
                    record_crash(svc, now_mono_ms);
                    self.registry_rev = self.registry_rev.saturating_add(1);
                    evicted.push(EvictedService {
                        service_id: svc.service_id.clone(),
                        owner: svc.owner,
                        session_id: svc.session_id.clone(),
                        reason: EvictionReason::HungTimeout,
                    });
                }
            }
        }
        evicted
    }

    /// Marks every online service owned by exact `(owner.pid, owner.pidversion)` offline
    /// when `EVFILT_PROC NOTE_EXIT` fires (preventing PID-reuse aliasing against a newer owner).
    pub fn handle_owner_exit(
        &mut self,
        owner: OwnerIdentity,
        now_mono_ms: u64,
    ) -> Vec<EvictedService> {
        let mut evicted = Vec::new();
        for svc in self.services.values_mut() {
            if svc.online && svc.owner == owner {
                svc.online = false;
                svc.pending_probe_since_ms = None;
                svc.health_status = ServiceHealthStatus::Error;
                svc.last_error = Some("service process exited".into());
                record_crash(svc, now_mono_ms);
                self.registry_rev = self.registry_rev.saturating_add(1);
                evicted.push(EvictedService {
                    service_id: svc.service_id.clone(),
                    owner: svc.owner,
                    session_id: svc.session_id.clone(),
                    reason: EvictionReason::ProcessExited,
                });
            }
        }
        evicted
    }

    /// Unregisters services bound to `session_id` on peer disconnect or explicit unregister.
    pub fn unregister_session(
        &mut self,
        session_id: &str,
        now_mono_ms: u64,
        reason: EvictionReason,
    ) -> Vec<EvictedService> {
        let mut evicted = Vec::new();
        for svc in self.services.values_mut() {
            if svc.online && svc.session_id == session_id {
                svc.online = false;
                svc.pending_probe_since_ms = None;
                svc.health_status = ServiceHealthStatus::Error;
                if reason == EvictionReason::PeerDisconnected {
                    record_crash(svc, now_mono_ms);
                }
                self.registry_rev = self.registry_rev.saturating_add(1);
                evicted.push(EvictedService {
                    service_id: svc.service_id.clone(),
                    owner: svc.owner,
                    session_id: svc.session_id.clone(),
                    reason,
                });
            }
        }
        evicted
    }

    /// Returns cached health snapshots for all registered services.
    #[must_use]
    pub fn health_snapshot(&self) -> Vec<ServiceHealthRecord> {
        self.services
            .values()
            .map(|svc| ServiceHealthRecord {
                service_id: svc.service_id.clone(),
                version: svc.version.clone(),
                build_commit: svc.build_commit.clone(),
                online: svc.online,
                status: svc.health_status,
                owner: svc.owner,
                last_error: svc.last_error.clone(),
            })
            .collect()
    }

    /// Scans flat component manifest directories (`component.rescan`), validating each
    /// `owo-component.json` fail-closed.
    pub fn scan_component_dirs(
        dirs: &[PathBuf],
    ) -> Result<BTreeMap<String, ComponentInfo>, CtlError> {
        let roots: Vec<ComponentScanRoot> = dirs
            .iter()
            .map(|dir| {
                ComponentScanRoot::components_dir(
                    dir.clone(),
                    infer_owning_root_for_component_dir(dir, None),
                )
            })
            .collect();
        let discovered = Self::scan_component_roots(&roots)?;
        Ok(discovered.into_iter().map(|(k, v)| (k, v.info)).collect())
    }

    /// Scans priority-ordered component roots (flat `*.json` directories and `.app` bundle
    /// directories for `OwO *.app/Contents/Resources/owo-component.json`), deduplicating by
    /// `service_id` (first root wins; same-root duplicates fail closed) and validating every
    /// manifest fail-closed via `owo_ctl::manifest`.
    pub fn scan_component_roots(
        roots: &[ComponentScanRoot],
    ) -> Result<BTreeMap<String, DiscoveredComponent>, CtlError> {
        let manifests = owo_ctl::manifest::scan_component_roots(
            roots,
            owo_ctl::manifest::ManifestParseMode::OptionalFields,
        )?;
        let mut discovered = BTreeMap::new();
        for (service_id, manifest) in manifests {
            let info = manifest.to_component_info()?;
            discovered.insert(
                service_id,
                DiscoveredComponent {
                    info,
                    launch: manifest.launch,
                    kernel: ComponentKernelRecord {
                        kernel_commands: manifest.kernel_commands,
                        autostart_on_config_key: manifest.autostart_on_config_key,
                        data_dir_rel: manifest.data_dir_rel,
                        surfaces: manifest.surfaces,
                        owning_root: manifest.owning_root,
                        doctor_core_alignment: manifest.doctor_core_alignment,
                        app_bundle: manifest.app_bundle_path.is_some(),
                    },
                },
            );
        }
        Ok(discovered)
    }

    /// Commits previously scanned component manifests into the registry and returns the merged list.
    pub fn apply_scanned_components(
        &mut self,
        discovered: BTreeMap<String, ComponentInfo>,
    ) -> ComponentListResult {
        self.components = discovered;
        self.recompute_kernel_trust();
        self.components(true)
    }

    /// Commits multi-root discovered components (metadata + typed launch specs) into the registry.
    pub fn apply_discovered_components(
        &mut self,
        discovered: BTreeMap<String, DiscoveredComponent>,
    ) -> ComponentListResult {
        let mut infos = BTreeMap::new();
        let mut specs = BTreeMap::new();
        let mut kernel = BTreeMap::new();
        for (service_id, item) in discovered {
            infos.insert(service_id.clone(), item.info);
            if let Some(spec) = item.launch {
                specs.insert(service_id.clone(), spec);
            }
            kernel.insert(service_id, item.kernel);
        }
        self.components = infos;
        self.launch_specs = specs;
        self.component_kernel = kernel;
        self.recompute_kernel_trust();
        self.components(true)
    }

    /// Scans component manifest directories (`component.rescan`) and updates the registry in place.
    pub fn rescan_components(&mut self, dirs: &[PathBuf]) -> Result<ComponentListResult, CtlError> {
        let roots: Vec<ComponentScanRoot> = dirs
            .iter()
            .map(|dir| {
                ComponentScanRoot::components_dir(
                    dir.clone(),
                    infer_owning_root_for_component_dir(dir, None),
                )
            })
            .collect();
        self.rescan_component_roots(&roots)
    }

    /// Scans priority-ordered component roots and updates both `components` and `launch_specs`.
    pub fn rescan_component_roots(
        &mut self,
        roots: &[ComponentScanRoot],
    ) -> Result<ComponentListResult, CtlError> {
        let discovered = Self::scan_component_roots(roots)?;
        Ok(self.apply_discovered_components(discovered))
    }

    /// Returns the discovered component info for `service_id`, if any.
    #[must_use]
    pub fn component_info(&self, service_id: &str) -> Option<&ComponentInfo> {
        self.components.get(service_id)
    }

    /// Returns the typed [`ComponentLaunchSpec`] for `service_id`, if declared.
    #[must_use]
    pub fn launch_spec(&self, service_id: &str) -> Option<&ComponentLaunchSpec> {
        self.launch_specs.get(service_id)
    }

    /// Returns declarative kernel policy for `service_id`/`action`, if the scanned manifest declared it.
    #[must_use]
    pub fn kernel_command_policy(
        &self,
        service_id: &str,
        action: &str,
    ) -> Option<&KernelCommandPolicy> {
        self.component_kernel
            .get(service_id)
            .and_then(|record| record.kernel_commands.get(action))
    }

    /// Returns `(service_id, config_key)` autostart rules from scanned component manifests.
    #[must_use]
    pub fn autostart_rules(&self) -> Vec<(String, String)> {
        self.component_kernel
            .iter()
            .filter_map(|(service_id, record)| {
                record
                    .autostart_on_config_key
                    .as_ref()
                    .map(|key| (service_id.clone(), key.clone()))
            })
            .collect()
    }

    /// Returns scanned kernel metadata for `service_id`, if present.
    #[must_use]
    pub fn component_kernel(&self, service_id: &str) -> Option<&ComponentKernelRecord> {
        self.component_kernel.get(service_id)
    }

    /// Records whether this hub enforces signed MCP provenance.
    pub fn set_enforce_signed_trust(&mut self, enforce_signed_trust: bool) {
        self.enforce_signed_trust = enforce_signed_trust;
        self.recompute_kernel_trust();
    }

    fn recompute_kernel_trust(&mut self) {
        let required = self.required_team_id.clone();
        let enforce = self.enforce_signed_trust;
        for svc in self.services.values_mut() {
            let component_present = self.component_kernel.contains_key(&svc.service_id)
                || self.components.contains_key(&svc.service_id);
            svc.kernel_trust = crate::kernel_policy::kernel_trust_for_peer(
                svc.peer_sig.as_ref(),
                required.as_deref(),
                component_present,
                enforce,
            );
        }
        let stamps: Vec<(String, owo_ctl::KernelTrust)> = self
            .components
            .keys()
            .map(|service_id| {
                let trust = if let Some(svc) = self.services.get(service_id) {
                    svc.kernel_trust
                } else if let Some(kernel) = self.component_kernel.get(service_id) {
                    crate::kernel_policy::kernel_trust_for_unregistered_component(
                        kernel.doctor_core_alignment,
                        kernel.app_bundle,
                        enforce,
                    )
                } else {
                    crate::kernel_policy::kernel_trust_for_unregistered_component(
                        false, false, enforce,
                    )
                };
                (service_id.clone(), trust)
            })
            .collect();
        for (service_id, trust) in stamps {
            if let Some(info) = self.components.get_mut(&service_id) {
                info.kernel_trust = trust;
            }
        }
    }

    /// Returns `(service_id, SupervisionMode)` for every launchable component declaring
    /// `keep_alive` or `run_at_load` so the supervisor eagerly launches `!on_demand` daemons and
    /// supervises `on_demand` daemons once they have registered or been started.
    #[must_use]
    pub fn supervisable_components(&self) -> Vec<(String, SupervisionMode)> {
        self.launch_specs
            .iter()
            .filter(|(_, spec)| spec.is_supervisable())
            .map(|(id, spec)| {
                let mode = if spec.on_demand {
                    SupervisionMode::OnDemand
                } else {
                    SupervisionMode::Eager
                };
                (id.clone(), mode)
            })
            .collect()
    }

    /// Marks `service_id` offline on an explicit `service.stop`, returning its eviction record if
    /// it was online.
    pub fn mark_service_stopped(
        &mut self,
        service_id: &str,
        now_mono_ms: u64,
    ) -> Option<EvictedService> {
        let svc = self.services.get_mut(service_id)?;
        if !svc.online {
            return None;
        }
        svc.online = false;
        svc.pending_probe_since_ms = None;
        svc.last_seen_ms = now_mono_ms;
        svc.health_status = ServiceHealthStatus::Error;
        svc.last_error = Some("service stopped via service.stop".into());
        self.registry_rev = self.registry_rev.saturating_add(1);
        Some(EvictedService {
            service_id: svc.service_id.clone(),
            owner: svc.owner,
            session_id: svc.session_id.clone(),
            reason: EvictionReason::ExplicitUnregister,
        })
    }

    /// Returns the discovered component list with live running states applied.
    #[must_use]
    pub fn components(&self, include_stopped: bool) -> ComponentListResult {
        let mut out = Vec::new();
        for (service_id, base) in &self.components {
            let mut info = base.clone();
            if let Some(svc) = self.services.get(service_id) {
                if svc.online {
                    info.state = ComponentState::Running;
                    info.version = Some(svc.version.clone());
                    info.pid = u32::try_from(svc.owner.pid).ok().filter(|&p| p > 0);
                }
            }
            if include_stopped || info.state == ComponentState::Running {
                out.push(info);
            }
        }
        ComponentListResult { components: out }
    }
}

fn prune_old_crashes(crashes: &mut VecDeque<u64>, now_mono_ms: u64) {
    while let Some(&front) = crashes.front() {
        if now_mono_ms.saturating_sub(front) > CRASH_LOOP_WINDOW_MS {
            crashes.pop_front();
        } else {
            break;
        }
    }
}

fn record_crash(svc: &mut RegisteredService, now_mono_ms: u64) {
    prune_old_crashes(&mut svc.crash_timestamps_ms, now_mono_ms);
    svc.crash_timestamps_ms.push_back(now_mono_ms);
    if svc.crash_timestamps_ms.len() >= CRASH_LOOP_THRESHOLD {
        svc.health_status = ServiceHealthStatus::Degraded;
    }
}

pub(crate) fn unavailable_service_error(
    service_id: &str,
    reason: &str,
    retry_after_ms: Option<u64>,
    retryable: bool,
) -> CtlError {
    let mut data = Map::new();
    data.insert("service_id".into(), Value::String(service_id.to_owned()));
    data.insert("reason".into(), Value::String(reason.to_owned()));
    if let Some(ms) = retry_after_ms {
        data.insert("retry_after_ms".into(), Value::from(ms));
    }
    data.insert(
        "recovery_cmd".into(),
        Value::String(format!("owo component restart {service_id}")),
    );
    let obj = ErrorObject::new(
        ErrorCode::Unavailable,
        format!("service '{service_id}' is unavailable ({reason})"),
    )
    .with_retryable(retryable)
    .with_data(data);
    CtlError::Remote(obj)
}

/// Real macOS `kqueue` `EVFILT_PROC` (`NOTE_EXIT`) process exit watcher (`CHARTER.md` §3, §10.5).
///
/// Stamps `owner.pidversion` into `kevent.udata` so queued `NOTE_EXIT` notifications from an
/// exited process can never alias a newer process that reused the same PID.
#[derive(Debug)]
pub struct ProcExitWatcher {
    #[cfg(target_os = "macos")]
    kq_fd: OwnedFd,
    watched: HashSet<OwnerIdentity>,
}

impl ProcExitWatcher {
    /// Creates a new `EVFILT_PROC` kqueue watcher with `FD_CLOEXEC` set immediately.
    pub fn new() -> Result<Self, CtlError> {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: `kqueue()` takes no arguments and returns a fresh kernel fd or -1.
            let raw = unsafe { libc::kqueue() };
            if raw < 0 {
                return Err(CtlError::io("kqueue()", io::Error::last_os_error()));
            }
            // SAFETY: `raw` is a valid non-negative fd just returned by `kqueue()`.
            let kq_fd = unsafe { OwnedFd::from_raw_fd(raw) };
            set_fd_cloexec(kq_fd.as_raw_fd())?;
            Ok(Self {
                kq_fd,
                watched: HashSet::new(),
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Self {
                watched: HashSet::new(),
            })
        }
    }

    /// Returns the underlying `kqueue` descriptor so the hub reactor can watch `EVFILT_PROC`
    /// readiness via `EVFILT_READ` without polling.
    #[cfg(target_os = "macos")]
    #[must_use]
    pub fn as_raw_fd(&self) -> RawFd {
        self.kq_fd.as_raw_fd()
    }

    /// Registers an `EVFILT_PROC` `NOTE_EXIT` watch for `owner`.
    ///
    /// Returns `Ok(true)` if the process is alive and now watched, or `Ok(false)` if the kernel
    /// returned `ESRCH` (process already exited before registration), signaling immediate cleanup.
    pub fn watch(&mut self, owner: OwnerIdentity) -> Result<bool, CtlError> {
        if owner.pid <= 0 {
            return Err(CtlError::InvalidParams(format!(
                "EVFILT_PROC requires pid >= 1, got {}",
                owner.pid
            )));
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: `libc::kevent` is a plain C POD struct where zero initialization is valid.
            let mut change: libc::kevent = unsafe { std::mem::zeroed() };
            change.ident = owner.pid as libc::uintptr_t;
            change.filter = libc::EVFILT_PROC;
            change.flags = libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT;
            change.fflags = libc::NOTE_EXIT;
            // Encode `pidversion` as an opaque integer cookie (never dereferenced).
            change.udata = (owner.pidversion as u32 as usize) as *mut libc::c_void;

            let changes = [change];
            let mut empty_out: [libc::kevent; 0] = [];
            let zero_ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `changes` has length 1, `empty_out` has length 0, and `zero_ts` is valid.
            let rc = unsafe {
                libc::kevent(
                    self.kq_fd.as_raw_fd(),
                    changes.as_ptr(),
                    1,
                    empty_out.as_mut_ptr(),
                    0,
                    &zero_ts,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ESRCH) {
                    return Ok(false);
                }
                return Err(CtlError::io("kevent(EVFILT_PROC watch)", err));
            }
            self.watched.insert(owner);
            Ok(true)
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.watched.insert(owner);
            Ok(true)
        }
    }

    /// Removes a watched owner when a peer disconnects cleanly prior to process exit.
    pub fn unwatch(&mut self, owner: OwnerIdentity) {
        self.watched.remove(&owner);
        #[cfg(target_os = "macos")]
        if owner.pid > 0 && !self.watched.iter().any(|w| w.pid == owner.pid) {
            // SAFETY: `libc::kevent` is a plain C POD struct.
            let mut change: libc::kevent = unsafe { std::mem::zeroed() };
            change.ident = owner.pid as libc::uintptr_t;
            change.filter = libc::EVFILT_PROC;
            change.flags = libc::EV_DELETE;
            let changes = [change];
            let mut empty_out: [libc::kevent; 0] = [];
            let zero_ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: Deleting an already-fired oneshot filter simply returns ENOENT (ignored).
            let _ = unsafe {
                libc::kevent(
                    self.kq_fd.as_raw_fd(),
                    changes.as_ptr(),
                    1,
                    empty_out.as_mut_ptr(),
                    0,
                    &zero_ts,
                )
            };
        }
    }

    /// Polls for exited processes up to `timeout`, returning their exact stamped [`OwnerIdentity`]s.
    pub fn poll_exited(&mut self, timeout: Duration) -> Result<Vec<OwnerIdentity>, CtlError> {
        #[cfg(target_os = "macos")]
        {
            let empty_in: [libc::kevent; 0] = [];
            // SAFETY: `libc::kevent` is a plain C POD struct.
            let zero_ev: libc::kevent = unsafe { std::mem::zeroed() };
            let mut events = [zero_ev; 32];
            let clamped_secs = timeout.as_secs().min(libc::time_t::MAX as u64) as libc::time_t;
            let ts = libc::timespec {
                tv_sec: clamped_secs,
                tv_nsec: i64::from(timeout.subsec_nanos()) as libc::c_long,
            };
            loop {
                // SAFETY: `empty_in` has len 0, `events` has len 32, and `ts` is stack-allocated.
                let rc = unsafe {
                    libc::kevent(
                        self.kq_fd.as_raw_fd(),
                        empty_in.as_ptr(),
                        0,
                        events.as_mut_ptr(),
                        events.len() as libc::c_int,
                        &ts,
                    )
                };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(CtlError::io("kevent(EVFILT_PROC poll)", err));
                }
                let mut exited = Vec::new();
                let count = (rc as usize).min(events.len());
                for ev in &events[..count] {
                    if ev.filter == libc::EVFILT_PROC && (ev.fflags & libc::NOTE_EXIT) != 0 {
                        if let Ok(pid) = i32::try_from(ev.ident) {
                            let pidversion = (ev.udata as usize as u32) as i32;
                            let owner = OwnerIdentity::new(pid, pidversion);
                            if self.watched.remove(&owner) {
                                exited.push(owner);
                            }
                        }
                    }
                }
                return Ok(exited);
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = timeout;
            Ok(Vec::new())
        }
    }
}

/// Verifies `action` against `commands` when non-empty and returns whether ANY matching
/// [`owo_ctl::CommandSpec`] requires Pillar 5 approval (preventing duplicate shadowing).
///
/// Matches bare `<action>`, service-scoped `<service_id>.<action>`, or standard internal
/// namespaces `lifecycle.<action>`, `update.<action>`, and `bridge.<action>`.
pub(crate) fn check_advertised_command_approval(
    commands: &[owo_ctl::CommandSpec],
    service_id: &str,
    action: &str,
) -> Result<bool, CtlError> {
    if commands.is_empty() {
        return Ok(false);
    }
    let dotted = format!("{service_id}.{action}");
    let lifecycle = format!("lifecycle.{action}");
    let update = format!("update.{action}");
    let bridge = format!("bridge.{action}");
    let mut matched = false;
    let mut requires_approval = false;
    for cmd in commands {
        if cmd.name == action
            || cmd.name == dotted
            || cmd.name == lifecycle
            || cmd.name == update
            || cmd.name == bridge
        {
            matched = true;
            if cmd.requires_approval {
                requires_approval = true;
            }
        }
    }
    if !matched {
        return Err(CtlError::stream(
            ErrorCode::MethodNotFound,
            format!("action '{action}' is not advertised in '{service_id}' AbilityManifest"),
        ));
    }
    Ok(requires_approval)
}
