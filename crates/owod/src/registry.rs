//! Service registry, `call_stack` cycle guard, per-service circuit breaker,
//! `(owner_pid, pidversion)` ownership stamping, `1.5s` boot-reconcile window,
//! `2s` on-demand hung-daemon eviction, prefix-relative `owo-component.json` rescan,
//! and macOS `kqueue` `EVFILT_PROC` `NOTE_EXIT` process watcher (`CHARTER.md` §§3, 10.5).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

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

/// Maximum manifest size accepted during `component.rescan` (`64 KiB`).
const MAX_COMPONENT_MANIFEST_BYTES: u64 = 64 * 1024;

/// Maximum `launch.args` entries accepted from an `owo-component.json` manifest.
const MAX_LAUNCH_ARGS: usize = 32;

/// Maximum `launch.env` entries accepted from an `owo-component.json` manifest.
const MAX_LAUNCH_ENV_ENTRIES: usize = 32;

/// Maximum `launch.args[]` or `launch.env` value byte length.
const MAX_LAUNCH_STRING_BYTES: usize = 256;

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
    pub registered_at_ms: u64,
    pub last_seen_ms: u64,
    pub health_status: ServiceHealthStatus,
    pub last_error: Option<String>,
    pub circuit: CircuitState,
    pub crash_timestamps_ms: VecDeque<u64>,
    pub pending_probe_since_ms: Option<u64>,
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

/// Typed, validated `launch` specification preserved from `owo-component.json` alongside its
/// resolved owning root (install prefix or `.app` bundle path) for on-demand cold-start and
/// `service.start` / `service.stop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentLaunchSpec {
    pub label: Option<String>,
    pub bin_rel: Option<String>,
    pub executable_rel: Option<String>,
    pub bundle_name: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub keep_alive: bool,
    pub run_at_load: bool,
    pub on_demand: bool,
    pub owning_root: PathBuf,
    pub app_bundle_path: Option<PathBuf>,
}

impl ComponentLaunchSpec {
    /// Returns `true` when this component declares at least one cold-startable target
    /// (`launch.label`, prefix-relative binary, or `.app` bundle).
    #[must_use]
    pub fn is_launchable(&self) -> bool {
        self.label.is_some()
            || self.bin_rel.is_some()
            || self.executable_rel.is_some()
            || self.app_bundle_path.is_some()
            || self.bundle_name.is_some()
    }

    /// Returns `true` when this component is launchable and requests supervision
    /// (`keep_alive` or `run_at_load`), either eagerly at boot or once active on-demand.
    #[must_use]
    pub fn is_supervisable(&self) -> bool {
        self.is_launchable() && (self.keep_alive || self.run_at_load)
    }

    /// Resolves the prefix-relative binary path (`launch.bin_rel`, `launch.executable_rel`, or
    /// top-level `executable_rel`) against `owning_root`.
    #[must_use]
    pub fn resolved_executable(&self) -> Option<PathBuf> {
        let rel = self.bin_rel.as_deref().or(self.executable_rel.as_deref())?;
        Some(self.owning_root.join(rel))
    }

    /// Resolves the `.app` bundle path when discovered from an `.app` bundle or named via
    /// `bundle_name`.
    #[must_use]
    pub fn resolved_bundle_path(&self) -> Option<PathBuf> {
        if let Some(ref p) = self.app_bundle_path {
            return Some(p.clone());
        }
        let name = self.bundle_name.as_deref()?;
        for dir in default_app_bundle_dirs() {
            let candidate = dir.join(name);
            if matches!(fs::symlink_metadata(&candidate), Ok(m) if !m.file_type().is_symlink() && m.is_dir())
            {
                return Some(candidate);
            }
        }
        None
    }
}

/// Discovered component record pairing wire-level [`ComponentInfo`] with its optional typed
/// [`ComponentLaunchSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredComponent {
    pub info: ComponentInfo,
    pub launch: Option<ComponentLaunchSpec>,
}

/// Priority-ordered root scanned during multi-root `owo-component.json` discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentScanRoot {
    /// Flat directory of `*.json` component manifests with an explicit owning prefix/root.
    ComponentsDir { dir: PathBuf, owning_root: PathBuf },
    /// Application directory scanned for `OwO *.app/Contents/Resources/owo-component.json`.
    AppBundlesDir(PathBuf),
}

/// Derives an install prefix from `OWO_PREFIX` or by walking up `bin/` / `libexec/` from
/// `std::env::current_exe()`.
#[must_use]
pub fn derive_install_prefix() -> Option<PathBuf> {
    if let Some(env_prefix) = std::env::var_os("OWO_PREFIX").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(env_prefix);
        if !path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    derive_install_prefix_from_exe(&exe)
}

/// Pure helper walking up `bin/` or `libexec/`, or recognizing `releases/<rev>/owod`,
/// from an executable path to derive `<install_prefix>`.
#[must_use]
pub fn derive_install_prefix_from_exe(exe: &Path) -> Option<PathBuf> {
    let parent = exe.parent()?;
    let dir_name = parent.file_name().and_then(|n| n.to_str())?;
    if matches!(dir_name, "bin" | "libexec") {
        return parent.parent().map(Path::to_path_buf);
    }
    let grandparent_name = parent
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str());
    if grandparent_name == Some("releases") {
        return Some(parent.to_path_buf());
    }
    None
}

/// Environment variable overriding `.app` bundle discovery directories (`""` = scan none,
/// colon-separated = explicit dirs, unset = canonical `/Applications` + `$HOME/Applications`).
pub const ENV_APP_BUNDLE_DIRS: &str = "OWO_APP_BUNDLE_DIRS";

/// Pure resolver backing [`default_app_bundle_dirs`].
///
/// - `env_override = Some("")` -> empty list (disables `.app` scanning completely).
/// - `env_override = Some(dirs)` -> colon-separated paths, skipping empty segments and rejecting `..`.
/// - `env_override = None` -> `/Applications` plus `$HOME/Applications` (when `home` is non-empty and safe).
#[must_use]
pub fn app_bundle_dirs_from(
    env_override: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Vec<PathBuf> {
    if let Some(raw) = env_override {
        if raw.is_empty() {
            return Vec::new();
        }
        return std::env::split_paths(raw)
            .filter(|p| {
                !p.as_os_str().is_empty()
                    && !p.components().any(|c| matches!(c, Component::ParentDir))
            })
            .collect();
    }

    let mut dirs = vec![PathBuf::from("/Applications")];
    if let Some(home_os) = home.filter(|h| !h.is_empty()) {
        let home_path = PathBuf::from(home_os);
        if !home_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            dirs.push(home_path.join("Applications"));
        }
    }
    dirs
}

/// Returns the `.app` scan directories in priority order, honoring `OWO_APP_BUNDLE_DIRS` when set
/// or defaulting to `/Applications` and `~/Applications`.
#[must_use]
pub fn default_app_bundle_dirs() -> Vec<PathBuf> {
    let env_override = std::env::var_os(ENV_APP_BUNDLE_DIRS);
    let home = std::env::var_os("HOME");
    app_bundle_dirs_from(env_override.as_deref(), home.as_deref())
}

/// Manifest `launch.keep_alive` representation accepting either a boolean or
/// `launchd`-style `{"SuccessfulExit": false}` semantics.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
enum DiskKeepAlive {
    Bool(bool),
    Dict {
        #[serde(rename = "SuccessfulExit")]
        successful_exit: bool,
    },
}

impl Default for DiskKeepAlive {
    fn default() -> Self {
        Self::Bool(false)
    }
}

impl DiskKeepAlive {
    const fn is_enabled(&self) -> bool {
        match *self {
            Self::Bool(b) => b,
            Self::Dict { successful_exit } => !successful_exit,
        }
    }
}

/// Subset of prefix-relative `owo-component.json` `launch` fields validated during `component.rescan`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct DiskLaunchSpec {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub bin_rel: Option<String>,
    #[serde(default)]
    pub executable_rel: Option<String>,
    #[serde(default)]
    pub bundle_name: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub keep_alive: DiskKeepAlive,
    #[serde(default)]
    pub run_at_load: bool,
    #[serde(default)]
    pub on_demand: bool,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Subset of prefix-relative `owo-component.json` fields validated during `component.rescan`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct DiskComponentManifest {
    pub service_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub executable_rel: Option<String>,
    #[serde(default)]
    pub bundle_name: Option<String>,
    #[serde(default)]
    pub icon_rel: Option<String>,
    #[serde(default)]
    pub config_schema_rel: Option<String>,
    #[serde(default)]
    pub launch: Option<DiskLaunchSpec>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// Authoritative in-memory registry for `service.*` discovery, call routing, cycle checks,
/// circuit breakers, boot-reconcile grace, hung-daemon eviction, and component manifests.
#[derive(Debug)]
pub struct ServiceRegistry {
    services: BTreeMap<String, RegisteredService>,
    components: BTreeMap<String, ComponentInfo>,
    launch_specs: BTreeMap<String, ComponentLaunchSpec>,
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
            registered_at_ms: now_mono_ms,
            last_seen_ms: now_mono_ms,
            health_status,
            last_error: None,
            circuit: CircuitState::default(),
            crash_timestamps_ms,
            pending_probe_since_ms: None,
        };
        self.services.insert(service_id.clone(), entry);

        Ok(RegisterResult {
            registered: true,
            service_id,
            registry_rev: self.registry_rev,
        })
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
            .map(|dir| ComponentScanRoot::ComponentsDir {
                owning_root: infer_owning_root_for_component_dir(dir, None),
                dir: dir.clone(),
            })
            .collect();
        let discovered = Self::scan_component_roots(&roots)?;
        Ok(discovered.into_iter().map(|(k, v)| (k, v.info)).collect())
    }

    /// Scans priority-ordered component roots (flat `*.json` directories and `.app` bundle
    /// directories for `OwO *.app/Contents/Resources/owo-component.json`), deduplicating by
    /// `service_id` (first root wins) and validating every manifest fail-closed (`O_NOFOLLOW`,
    /// same-UID, non-group/world-writable `0o022`, `64 KiB` bound, prefix-relative paths).
    pub fn scan_component_roots(
        roots: &[ComponentScanRoot],
    ) -> Result<BTreeMap<String, DiscoveredComponent>, CtlError> {
        let mut discovered: BTreeMap<String, DiscoveredComponent> = BTreeMap::new();
        // SAFETY: `geteuid()` is thread-safe and infallible.
        let expected_uid = unsafe { libc::geteuid() };

        for root in roots {
            match root {
                ComponentScanRoot::ComponentsDir { dir, owning_root } => {
                    let Some(entries) = read_verified_component_dir(dir, expected_uid)? else {
                        continue;
                    };
                    for path in entries {
                        if path.extension().and_then(|e| e.to_str()) != Some("json") {
                            continue;
                        }
                        let record = load_verified_component_manifest(
                            &path,
                            expected_uid,
                            owning_root,
                            None,
                        )?;
                        let service_id = record.info.service_id.clone();
                        discovered.entry(service_id).or_insert(record);
                    }
                }
                ComponentScanRoot::AppBundlesDir(apps_dir) => {
                    let Some(entries) = read_verified_app_bundles_dir(apps_dir, expected_uid)?
                    else {
                        continue;
                    };
                    for app_path in entries {
                        let Some(name) = app_path.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        if !name.starts_with("OwO ") || !name.ends_with(".app") {
                            continue;
                        }
                        verify_bundle_dir_chain(&app_path, expected_uid)?;
                        let manifest_path = app_path
                            .join("Contents")
                            .join("Resources")
                            .join("owo-component.json");
                        match fs::symlink_metadata(&manifest_path) {
                            Ok(_) => {}
                            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                            Err(err) => {
                                return Err(CtlError::io(
                                    format!("stat bundle manifest {}", manifest_path.display()),
                                    err,
                                ));
                            }
                        }
                        let record = load_verified_component_manifest(
                            &manifest_path,
                            expected_uid,
                            &app_path,
                            Some(app_path.clone()),
                        )?;
                        let service_id = record.info.service_id.clone();
                        discovered.entry(service_id).or_insert(record);
                    }
                }
            }
        }

        Ok(discovered)
    }

    /// Commits previously scanned component manifests into the registry and returns the merged list.
    pub fn apply_scanned_components(
        &mut self,
        discovered: BTreeMap<String, ComponentInfo>,
    ) -> ComponentListResult {
        self.components = discovered;
        self.components(true)
    }

    /// Commits multi-root discovered components (metadata + typed launch specs) into the registry.
    pub fn apply_discovered_components(
        &mut self,
        discovered: BTreeMap<String, DiscoveredComponent>,
    ) -> ComponentListResult {
        let mut infos = BTreeMap::new();
        let mut specs = BTreeMap::new();
        for (service_id, item) in discovered {
            infos.insert(service_id.clone(), item.info);
            if let Some(spec) = item.launch {
                specs.insert(service_id, spec);
            }
        }
        self.components = infos;
        self.launch_specs = specs;
        self.components(true)
    }

    /// Scans component manifest directories (`component.rescan`) and updates the registry in place.
    pub fn rescan_components(&mut self, dirs: &[PathBuf]) -> Result<ComponentListResult, CtlError> {
        let roots: Vec<ComponentScanRoot> = dirs
            .iter()
            .map(|dir| ComponentScanRoot::ComponentsDir {
                owning_root: infer_owning_root_for_component_dir(dir, None),
                dir: dir.clone(),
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

/// Infers the owning root prefix for a flat `components` directory:
/// - `<prefix>/share/owo/components` -> `<prefix>`
/// - `<root>/components` -> `install_prefix` if provided, else `<root>`
#[must_use]
pub fn infer_owning_root_for_component_dir(dir: &Path, install_prefix: Option<&Path>) -> PathBuf {
    let is_share_owo_components = dir.file_name().and_then(|n| n.to_str()) == Some("components")
        && dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some("owo")
        && dir
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some("share");
    if is_share_owo_components {
        if let Some(prefix) = dir
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
        {
            return prefix.to_path_buf();
        }
    }
    if let Some(prefix) = install_prefix {
        return prefix.to_path_buf();
    }
    dir.parent().unwrap_or(dir).to_path_buf()
}

fn read_verified_component_dir(
    dir: &Path,
    expected_uid: u32,
) -> Result<Option<Vec<PathBuf>>, CtlError> {
    let dir_meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(CtlError::io(
                format!("stat component dir {}", dir.display()),
                err,
            ));
        }
    };
    if dir_meta.file_type().is_symlink() {
        return Err(CtlError::SymlinkRefused(dir.to_path_buf()));
    }
    if !dir_meta.is_dir() {
        return Err(CtlError::InvalidParams(format!(
            "component directory '{}' is not a directory",
            dir.display()
        )));
    }
    if dir_meta.uid() != expected_uid || (dir_meta.mode() & 0o022) != 0 {
        return Err(CtlError::InsecurePermissions {
            path: dir.to_path_buf(),
            mode: dir_meta.mode() & 0o7777,
            uid: dir_meta.uid(),
            expected_uid,
            reason: "component directory must be same-UID and not group/world writable".into(),
        });
    }

    let entries = fs::read_dir(dir)
        .map_err(|err| CtlError::io(format!("read_dir {}", dir.display()), err))?;
    let mut paths = Vec::new();
    for entry_res in entries {
        let entry = entry_res
            .map_err(|err| CtlError::io(format!("read_dir entry {}", dir.display()), err))?;
        paths.push(entry.path());
    }
    paths.sort();
    Ok(Some(paths))
}

fn read_verified_app_bundles_dir(
    dir: &Path,
    expected_uid: u32,
) -> Result<Option<Vec<PathBuf>>, CtlError> {
    let dir_meta = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(CtlError::io(
                format!("stat app bundles dir {}", dir.display()),
                err,
            ));
        }
    };
    if dir_meta.file_type().is_symlink() {
        return Err(CtlError::SymlinkRefused(dir.to_path_buf()));
    }
    if !dir_meta.is_dir() {
        return Err(CtlError::InvalidParams(format!(
            "app bundles path '{}' is not a directory",
            dir.display()
        )));
    }
    // System `/Applications` on macOS is `root:admin 0775`; enforce non-world-writable there,
    // and strict same-UID + non-0o022 on all user/test app directories.
    let is_system_apps = dir == Path::new("/Applications");
    let insecure = if is_system_apps {
        (dir_meta.mode() & 0o002) != 0
    } else {
        dir_meta.uid() != expected_uid || (dir_meta.mode() & 0o022) != 0
    };
    if insecure {
        return Err(CtlError::InsecurePermissions {
            path: dir.to_path_buf(),
            mode: dir_meta.mode() & 0o7777,
            uid: dir_meta.uid(),
            expected_uid,
            reason: "app bundles directory must not be insecurely writable or foreign-owned".into(),
        });
    }

    let entries = fs::read_dir(dir)
        .map_err(|err| CtlError::io(format!("read_dir {}", dir.display()), err))?;
    let mut paths = Vec::new();
    for entry_res in entries {
        let entry = entry_res
            .map_err(|err| CtlError::io(format!("read_dir entry {}", dir.display()), err))?;
        paths.push(entry.path());
    }
    paths.sort();
    Ok(Some(paths))
}

pub(crate) fn is_system_applications_bundle(app_path: &Path) -> bool {
    app_path.parent() == Some(Path::new("/Applications")) && app_path.file_name().is_some()
}

pub(crate) const fn is_trusted_bundle_owner_and_mode(
    uid: u32,
    mode: u32,
    expected_uid: u32,
    allow_root_owner: bool,
) -> bool {
    let owner_ok = uid == expected_uid || (allow_root_owner && uid == 0);
    owner_ok && (mode & 0o022) == 0
}

fn verify_bundle_dir_chain(app_path: &Path, expected_uid: u32) -> Result<(), CtlError> {
    let allow_root_owner = is_system_applications_bundle(app_path);
    let contents = app_path.join("Contents");
    let resources = contents.join("Resources");
    for dir in [app_path, contents.as_path(), resources.as_path()] {
        let meta = match fs::symlink_metadata(dir) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(CtlError::io(
                    format!("stat bundle dir {}", dir.display()),
                    err,
                ));
            }
        };
        if meta.file_type().is_symlink() {
            return Err(CtlError::SymlinkRefused(dir.to_path_buf()));
        }
        if !meta.is_dir() {
            return Err(CtlError::InvalidParams(format!(
                "bundle path '{}' is not a directory",
                dir.display()
            )));
        }
        if !is_trusted_bundle_owner_and_mode(
            meta.uid(),
            meta.mode(),
            expected_uid,
            allow_root_owner,
        ) {
            return Err(CtlError::InsecurePermissions {
                path: dir.to_path_buf(),
                mode: meta.mode() & 0o7777,
                uid: meta.uid(),
                expected_uid,
                reason: if allow_root_owner {
                    "system /Applications bundle directory must be same-UID or root-owned and not group/world writable"
                } else {
                    "app bundle directory must be same-UID and not group/world writable"
                }
                .into(),
            });
        }
    }
    Ok(())
}

fn load_verified_component_manifest(
    path: &Path,
    expected_uid: u32,
    owning_root: &Path,
    app_bundle_path: Option<PathBuf>,
) -> Result<DiscoveredComponent, CtlError> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                CtlError::SymlinkRefused(path.to_path_buf())
            } else {
                CtlError::io(format!("open component manifest {}", path.display()), err)
            }
        })?;

    let meta = file
        .metadata()
        .map_err(|err| CtlError::io(format!("fstat component manifest {}", path.display()), err))?;
    if !meta.file_type().is_file() {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' must be a regular file",
            path.display()
        )));
    }
    let allow_root_owner = app_bundle_path
        .as_deref()
        .is_some_and(is_system_applications_bundle);
    if !is_trusted_bundle_owner_and_mode(meta.uid(), meta.mode(), expected_uid, allow_root_owner) {
        return Err(CtlError::InsecurePermissions {
            path: path.to_path_buf(),
            mode: meta.mode() & 0o7777,
            uid: meta.uid(),
            expected_uid,
            reason: if allow_root_owner {
                "system /Applications bundle manifest must be same-UID or root-owned and not group/world writable"
            } else {
                "component manifest must be same-UID and not group/world writable"
            }
            .into(),
        });
    }
    if meta.len() > MAX_COMPONENT_MANIFEST_BYTES {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' exceeds {MAX_COMPONENT_MANIFEST_BYTES} bytes",
            path.display()
        )));
    }

    // Read directly from the already-opened `O_NOFOLLOW` descriptor with a hard byte bound
    // so swapping `path` after `fstat` cannot bypass symlink, permission, or size checks.
    let mut raw = String::new();
    file.take(MAX_COMPONENT_MANIFEST_BYTES.saturating_add(1))
        .read_to_string(&mut raw)
        .map_err(|err| CtlError::io(format!("read component manifest {}", path.display()), err))?;
    if (raw.len() as u64) > MAX_COMPONENT_MANIFEST_BYTES {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' exceeds {MAX_COMPONENT_MANIFEST_BYTES} bytes",
            path.display()
        )));
    }

    let parsed: DiskComponentManifest = serde_json::from_str(&raw).map_err(|err| {
        CtlError::InvalidParams(format!(
            "invalid component manifest '{}': {err}",
            path.display()
        ))
    })?;

    if parsed.extra.contains_key("direct_socket_path") || parsed.extra.contains_key("unix_path") {
        return Err(CtlError::InvalidParams(format!(
            "component manifest '{}' forbids legacy direct_socket_path/unix_path fields",
            path.display()
        )));
    }

    if !is_valid_service_id(&parsed.service_id) {
        return Err(CtlError::InvalidParams(format!(
            "invalid component manifest service_id '{}'",
            parsed.service_id
        )));
    }
    for rel in [
        parsed.executable_rel.as_deref(),
        parsed.icon_rel.as_deref(),
        parsed.config_schema_rel.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        validate_relative_manifest_path(rel)?;
    }
    if let Some(ref bundle) = parsed.bundle_name {
        validate_bundle_name(bundle)?;
    }

    let launch_spec = match parsed.launch {
        Some(launch) => {
            if let Some(ref rel) = launch.bin_rel {
                validate_relative_manifest_path(rel)?;
            }
            if let Some(ref rel) = launch.executable_rel {
                validate_relative_manifest_path(rel)?;
            }
            if let Some(ref label) = launch.label {
                validate_launch_label(label)?;
            }
            let bundle_name = launch.bundle_name.or(parsed.bundle_name);
            if let Some(ref bundle) = bundle_name {
                validate_bundle_name(bundle)?;
            }
            if launch.args.len() > MAX_LAUNCH_ARGS {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' exceeds {MAX_LAUNCH_ARGS} launch.args entries",
                    path.display()
                )));
            }
            for arg in &launch.args {
                validate_launch_arg(arg)?;
            }
            if launch.env.len() > MAX_LAUNCH_ENV_ENTRIES {
                return Err(CtlError::InvalidParams(format!(
                    "component manifest '{}' exceeds {MAX_LAUNCH_ENV_ENTRIES} launch.env entries",
                    path.display()
                )));
            }
            for (k, v) in &launch.env {
                validate_launch_env_entry(k, v)?;
            }
            Some(ComponentLaunchSpec {
                label: launch.label,
                bin_rel: launch.bin_rel,
                executable_rel: launch.executable_rel.or(parsed.executable_rel),
                bundle_name,
                args: launch.args,
                env: launch.env,
                keep_alive: launch.keep_alive.is_enabled(),
                run_at_load: launch.run_at_load,
                on_demand: launch.on_demand,
                owning_root: owning_root.to_path_buf(),
                app_bundle_path,
            })
        }
        None => None,
    };

    let display_name = parsed
        .display_name
        .or(parsed.name)
        .unwrap_or_else(|| parsed.service_id.clone());
    let manifest_rel = path.file_name().and_then(|n| n.to_str()).map(str::to_owned);
    let cold_start_supported = launch_spec
        .as_ref()
        .is_some_and(ComponentLaunchSpec::is_launchable);

    let info = ComponentInfo {
        service_id: parsed.service_id,
        display_name,
        state: ComponentState::Stopped,
        version: parsed.version,
        pid: None,
        cold_start_supported,
        manifest_path: manifest_rel,
    };
    info.validate()?;
    Ok(DiscoveredComponent {
        info,
        launch: launch_spec,
    })
}

fn validate_launch_label(label: &str) -> Result<(), CtlError> {
    let bytes = label.as_bytes();
    if bytes.len() < 2
        || bytes.len() > 64
        || !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        || label.contains("..")
        || !bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
    {
        return Err(CtlError::InvalidParams(format!(
            "invalid component launch.label '{label}'"
        )));
    }
    Ok(())
}

fn validate_bundle_name(bundle: &str) -> Result<(), CtlError> {
    if bundle.len() < 5
        || bundle.len() > 68
        || !bundle.ends_with(".app")
        || bundle.contains('/')
        || bundle.contains('\\')
        || bundle.contains("..")
        || bundle.contains('\0')
    {
        return Err(CtlError::InvalidParams(format!(
            "invalid component bundle_name '{bundle}'"
        )));
    }
    Ok(())
}

fn validate_launch_arg(arg: &str) -> Result<(), CtlError> {
    if arg.is_empty()
        || arg.len() > MAX_LAUNCH_STRING_BYTES
        || arg.contains('\0')
        || arg == ".."
        || arg.contains("../")
        || arg.contains("/..")
    {
        return Err(CtlError::InvalidParams(format!(
            "invalid component launch.args entry '{arg}'"
        )));
    }
    Ok(())
}

fn validate_launch_env_entry(key: &str, value: &str) -> Result<(), CtlError> {
    let kb = key.as_bytes();
    if kb.is_empty()
        || kb.len() > 64
        || !(kb[0].is_ascii_alphabetic() || kb[0] == b'_')
        || !kb.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(CtlError::InvalidParams(format!(
            "invalid component launch.env key '{key}'"
        )));
    }
    if value.len() > MAX_LAUNCH_STRING_BYTES || value.contains('\0') {
        return Err(CtlError::InvalidParams(format!(
            "invalid component launch.env value for '{key}'"
        )));
    }
    Ok(())
}

fn validate_relative_manifest_path(rel: &str) -> Result<(), CtlError> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') {
        return Err(CtlError::InvalidParams(format!(
            "manifest path '{rel}' must be prefix-relative"
        )));
    }
    let path = Path::new(rel);
    for comp in path.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir) {
            return Err(CtlError::InvalidParams(format!(
                "manifest path '{rel}' must not contain parent or root segments"
            )));
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct ScopedTempDir(PathBuf);

    impl ScopedTempDir {
        fn new(tag: &str) -> Result<Self, io::Error> {
            let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "owod-registry-test-{tag}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for ScopedTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn system_applications_bundle_predicate_matches_only_direct_system_children() {
        assert!(is_system_applications_bundle(Path::new(
            "/Applications/OwO Mux.app"
        )));
        assert!(!is_system_applications_bundle(Path::new(
            "/home/dev/Applications/OwO Mux.app"
        )));
        assert!(!is_system_applications_bundle(Path::new(
            "/tmp/Applications/OwO Mux.app"
        )));
        assert!(!is_system_applications_bundle(Path::new(
            "/Applications/Nested/OwO Mux.app"
        )));
        assert!(!is_system_applications_bundle(Path::new(
            "/Applications/.."
        )));
        assert!(!is_system_applications_bundle(Path::new("OwO Mux.app")));
    }

    #[test]
    fn trusted_bundle_owner_and_mode_enforces_root_only_under_system_applications() {
        let user_uid = 501;

        // System /Applications allows root-owned 0755/0644 and same-UID 0755/0644.
        assert!(is_trusted_bundle_owner_and_mode(0, 0o755, user_uid, true));
        assert!(is_trusted_bundle_owner_and_mode(0, 0o644, user_uid, true));
        assert!(is_trusted_bundle_owner_and_mode(
            user_uid, 0o755, user_uid, true
        ));

        // Group/world writable modes are always rejected even for root under /Applications.
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o775, user_uid, true));
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o757, user_uid, true));
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o664, user_uid, true));
        assert!(!is_trusted_bundle_owner_and_mode(
            user_uid, 0o775, user_uid, true
        ));

        // Non-root foreign UID is rejected even under /Applications.
        assert!(!is_trusted_bundle_owner_and_mode(
            999, 0o755, user_uid, true
        ));

        // ~/Applications and $OWO_HOME disallow root ownership when running as non-root user.
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o755, user_uid, false));
        assert!(!is_trusted_bundle_owner_and_mode(0, 0o644, user_uid, false));
        assert!(is_trusted_bundle_owner_and_mode(
            user_uid, 0o755, user_uid, false
        ));
    }

    #[test]
    fn verify_bundle_dir_chain_rejects_group_writable_symlinks_and_foreign_uid(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = ScopedTempDir::new("bundle-chain")?;
        let app = tmp.0.join("OwO Mux.app");
        let contents = app.join("Contents");
        let resources = contents.join("Resources");
        fs::create_dir_all(&resources)?;
        for dir in [&app, &contents, &resources] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
        }
        // SAFETY: `geteuid()` is thread-safe and infallible.
        let uid = unsafe { libc::geteuid() };

        assert!(verify_bundle_dir_chain(&app, uid).is_ok());

        // Foreign UID must be rejected on non-/Applications bundles.
        let foreign_uid = uid.wrapping_add(1);
        assert!(matches!(
            verify_bundle_dir_chain(&app, foreign_uid),
            Err(CtlError::InsecurePermissions { .. })
        ));

        // Group-writable 0775 directory must be rejected.
        fs::set_permissions(&resources, fs::Permissions::from_mode(0o775))?;
        assert!(matches!(
            verify_bundle_dir_chain(&app, uid),
            Err(CtlError::InsecurePermissions { .. })
        ));
        fs::set_permissions(&resources, fs::Permissions::from_mode(0o755))?;

        // Symlinked Contents/Resources must be rejected.
        let real_res = tmp.0.join("real-res");
        fs::create_dir_all(&real_res)?;
        fs::remove_dir(&resources)?;
        symlink(&real_res, &resources)?;
        assert!(matches!(
            verify_bundle_dir_chain(&app, uid),
            Err(CtlError::SymlinkRefused(_))
        ));

        Ok(())
    }
}
