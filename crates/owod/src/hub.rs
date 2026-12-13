//! Frozen 5-primitive `owod` microkernel hub (`service.*`, `config.*`, `state.*`/`events.*`,
//! `log.*`, `stream.open`), zero-parse `&RawValue` forwarding, `kqueue` `EVFILT_PROC` cleanup,
//! `2s` on-demand hung-daemon eviction, and `hub.draining` graceful `launchd` handoff.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::{
    APP_NAP_PING_INTERVAL_MS, AbilitiesGetParams, BorrowedRawEnvelope, Clock, ComponentListParams,
    ConfigSetEntry, ConfigSetParams, CtlError, CtlServerSession, CtlUnixListener, Envelope,
    ErrorCode, ErrorObject, EventEmitParams, EventSubscribeParams, FEATURE_SCM_RIGHTS,
    FRAME_LEN_MASK, FrameHeaderKind, HANDSHAKE_TIMEOUT_MS, HealthReportParams, HelloSnapshot,
    HubDrainingParams, HubDrainingReason, HubHandoffMode, INBAND_STREAM_ID_LEN, InbandFrame,
    InflightTracker, MAX_FRAME_BYTES, METHOD_STREAM_CLOSE, METHOD_STREAM_CREDIT, PeerAuthPolicy,
    PeerCodeSigningIdentity, PeerRole, PollInterest, ProtocolCompat, RegisterParams,
    RpcCancelParams, RpcCancelResult, ServerConfig, ServiceHealthStatus, StateDeltaParams,
    StateGetParams, StatePublishParams, StateWatchParams, StreamCloseParams, StreamCreditParams,
    StreamOpenParams, StreamTransport, ThemePreset, UptimeClock, VerifiedPeer,
    decode_borrowed_raw_payload, encode_borrowed_raw_frame, encode_frame, encode_inband_frame,
    parse_wire_header, validate_peering_notification, validate_product_write_scope, wait_ready,
    write_frame,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::config_store::{
    ConfigHistoryFilter, ConfigStore, ConfigStoreError, ConfigWriteOutcome, ConfigWriteRequest,
};
use crate::db_migrations::now_unix_ms;
use crate::log_store::{
    LogEmitInput, LogQueryFilter, LogStore, LogStoreConfig, LogStoreError, LogSubscribeFilter,
    LogSubscription, LogSubscriptionItem,
};
use crate::registry::{
    DEFAULT_BOOT_RECONCILE_WINDOW_MS, DEFAULT_HUNG_EVICTION_MS, EvictedService, EvictionReason,
    OwnerIdentity, ProcExitWatcher, ServiceHealthRecord, ServiceRegistry, ValidatedCall,
};
use crate::state_bus::{
    CleanupSummary, DEFAULT_SUBSCRIBER_RING_CAPACITY, EventBus, EventDelivery,
    EventSubscribeOutcome, LeaseRecord, StateDelivery, StateTable, StateWatchOutcome,
    next_monotonic_seq,
};
use crate::stream_broker::{
    BrokeredStream, StreamBroker, StreamPeerContext, dup_fd_cloexec, handoff_one_fd,
};

/// Frozen 5-primitive microkernel verb families enforced by `owod` (`CHARTER.md` §3).
pub const KERNEL_PRIMITIVES: [&str; 5] = [
    "service.*",
    "config.*",
    "state.*/events.*",
    "log.*",
    "stream.open",
];

/// Configuration for initializing a [`MicrokernelHub`].
#[derive(Debug, Clone)]
pub struct HubConfig {
    pub owo_db_path: PathBuf,
    pub owo_log_db_path: PathBuf,
    pub shm_dir: Option<PathBuf>,
    pub component_dirs: Vec<PathBuf>,
    pub server: ServerConfig,
    pub boot_reconcile_window_ms: u64,
    pub hung_eviction_ms: u64,
}

impl HubConfig {
    /// Constructs a [`HubConfig`] rooted at a flat `root_dir` (`owo.db`, `owo-log.db`, `shm/`,
    /// `components/`), convenient for ephemeral integration test roots.
    #[must_use]
    pub fn in_dir(root_dir: &Path) -> Self {
        let mut server = ServerConfig {
            ping_interval_ms: APP_NAP_PING_INTERVAL_MS,
            ..ServerConfig::default()
        };
        server.hub_epoch = generate_hub_epoch();
        Self {
            owo_db_path: root_dir.join("owo.db"),
            owo_log_db_path: root_dir.join("owo-log.db"),
            shm_dir: Some(root_dir.join("shm")),
            component_dirs: vec![root_dir.join("components")],
            server,
            boot_reconcile_window_ms: DEFAULT_BOOT_RECONCILE_WINDOW_MS,
            hung_eviction_ms: DEFAULT_HUNG_EVICTION_MS,
        }
    }

    /// Constructs a [`HubConfig`] matching the canonical `~/.owo/global/` layout (`CHARTER.md` §4):
    /// `global/db/{owo.db,owo-log.db}`, `global/components/`, and `global/run/shm/`.
    #[must_use]
    pub fn in_global_root(global_dir: &Path) -> Self {
        let mut cfg = Self::in_dir(&global_dir.join("db"));
        cfg.component_dirs = vec![global_dir.join("components")];
        cfg.shm_dir = Some(global_dir.join("run").join("shm"));
        cfg
    }
}

/// Authenticated peer context supplied to [`MicrokernelHub`] request/notify dispatch.
#[derive(Debug, Clone)]
pub struct SessionContext {
    pub session_id: String,
    pub client_id: String,
    pub subscriber_id: u64,
    pub role: PeerRole,
    pub service_id: Option<String>,
    pub owner: OwnerIdentity,
    pub direct_local_socket: bool,
    pub negotiated_features: Vec<String>,
    pub peer_code_signing: Option<PeerCodeSigningIdentity>,
    pub protocol_version: Option<String>,
    pub negotiated_protocol_version: Option<String>,
    pub protocol_compat: Option<ProtocolCompat>,
}

impl SessionContext {
    /// Returns `true` if `feature` was negotiated during `hello`.
    #[must_use]
    pub fn has_feature(&self, feature: &str) -> bool {
        self.negotiated_features.iter().any(|f| f == feature)
    }

    fn as_stream_ctx<'a>(&'a self, server: &'a ServerConfig) -> StreamPeerContext<'a> {
        StreamPeerContext {
            session_id: &self.session_id,
            owner: self.owner,
            direct_local_socket: self.direct_local_socket,
            negotiated_scm_rights: self.has_feature(FEATURE_SCM_RIGHTS),
            local_host_id: server.local_host_id.as_deref(),
            enforce_team_id_for_owo: server.enforce_team_id_for_owo,
            required_team_id: server.required_team_id.as_deref(),
            peer_code_signing: self.peer_code_signing.as_ref(),
        }
    }
}

/// Zero-parse forwarded `service.call` frame ready to write directly to the target service socket.
#[derive(Debug, Clone)]
pub struct ForwardedRawCall {
    pub routing: ValidatedCall,
    pub caller_req_id: u64,
    pub target_req_id: u64,
    /// Pre-framed `u32 BE` length-prefixed wire bytes with raw `arguments` untouched.
    pub wire_frame: Vec<u8>,
}

/// Zero-copy borrowed routing header parsed from `service.call` `params: &RawValue`
/// without parsing `arguments` (`deny_unknown_fields` matches `owo_ctl::ServiceCallParams`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BorrowedServiceCallHeader<'a> {
    #[serde(borrow)]
    service_id: Cow<'a, str>,
    #[serde(borrow)]
    action: Cow<'a, str>,
    #[serde(default)]
    arguments: Option<&'a RawValue>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    call_stack: Vec<Cow<'a, str>>,
    #[serde(default)]
    deadline_unix_ms: Option<u64>,
    #[serde(default, borrow)]
    idempotency_key: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    target_host: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    approval_token: Option<Cow<'a, str>>,
}

/// Single-pass zero-copy borrowed `service.call` envelope for direct frame forwarding.
#[derive(Debug, Deserialize)]
struct BorrowedServiceCallWire<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    id: u64,
    #[serde(borrow)]
    method: Cow<'a, str>,
    #[serde(borrow)]
    params: BorrowedServiceCallHeader<'a>,
}

/// Outbound forwarded `service.call` params embedding `arguments: &'a RawValue` with zero parsing.
#[derive(Serialize)]
struct ForwardedCallParams<'a> {
    service_id: &'a str,
    action: &'a str,
    arguments: &'a RawValue,
    timeout_ms: u64,
    call_stack: &'a [String],
    deadline_unix_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    idempotency_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_host: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approval_token: Option<&'a str>,
}

/// Outbound `req` envelope embedding pre-serialized `ForwardedCallParams` directly.
#[derive(Serialize)]
struct ForwardedCallEnvelope<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: u64,
    method: &'static str,
    params: ForwardedCallParams<'a>,
}

/// Snapshot returned by `service.health` / `health.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubHealthSnapshot {
    pub service: String,
    pub version: String,
    pub hub_epoch: u64,
    pub boot_reconciling: bool,
    pub boot_reconcile_remaining_ms: u64,
    pub draining: bool,
    pub config_rev: u64,
    pub registry_rev: u64,
    pub services: Vec<ServiceHealthRecord>,
}

/// Summary of a lifecycle maintenance sweep (`EVFILT_PROC` exits, TTL expiries, hung evictions).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub exited_owners: Vec<OwnerIdentity>,
    pub evicted_services: Vec<EvictedService>,
    pub removed_state_deltas: Vec<StateDeltaParams>,
    pub released_leases: usize,
    pub released_streams: usize,
}

#[derive(Debug, Deserialize)]
struct StateLeaseParams {
    namespace: String,
    key: String,
    #[serde(default)]
    tier: u8,
    ttl_ms: u64,
}

#[derive(Debug, Deserialize)]
struct StateReleaseParams {
    namespace: String,
    key: String,
}

#[derive(Debug, Deserialize)]
struct StatePublishWireParams {
    service_id: String,
    key: String,
    #[serde(default)]
    summary_state: Option<owo_ctl::SummaryState>,
    payload: Map<String, Value>,
    #[serde(default)]
    host_id: Option<String>,
    #[serde(default)]
    ttl_ms: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
struct ConfigGetWireParams {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    file: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ConfigTagWireParams {
    #[serde(default)]
    rev: Option<u64>,
    tag: String,
}

#[derive(Debug, Deserialize)]
struct ConfigRollbackWireParams {
    #[serde(default)]
    rev: Option<u64>,
    #[serde(default)]
    tag: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct ConfigUndoWireParams {
    #[serde(default)]
    rev: Option<u64>,
    #[serde(default)]
    batch_id: Option<String>,
    #[serde(default)]
    actor_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ConfigImportBatchWireParams {
    entries: Vec<ConfigSetEntry>,
    #[serde(default)]
    expected_rev: Option<u64>,
    #[serde(default)]
    batch_id: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Deserialize)]
struct EventUnsubscribeWireParams {
    topics: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct WireErrorCodeHeader {
    code: ErrorCode,
}

/// Core 5-primitive microkernel hub owning `ServiceRegistry`, `ConfigStore`, `StateTable`,
/// `EventBus`, `LogStore`, `StreamBroker`, and `ProcExitWatcher`.
pub struct MicrokernelHub {
    config: HubConfig,
    clock: Arc<dyn Clock + Send + Sync>,
    shared_seq: Arc<AtomicU64>,
    registry: ServiceRegistry,
    config_store: ConfigStore,
    state_table: StateTable,
    event_bus: EventBus,
    log_store: LogStore,
    log_subscriptions: HashMap<u64, LogSubscription>,
    stream_broker: StreamBroker,
    proc_watcher: ProcExitWatcher,
    draining: Option<HubDrainingParams>,
    enforce_live_pid_watch: bool,
}

impl MicrokernelHub {
    /// Opens `owo.db` and `owo-log.db` and initializes the 5-primitive microkernel using the
    /// production macOS `CLOCK_UPTIME_RAW` [`UptimeClock`].
    pub fn open(config: HubConfig) -> Result<Self, CtlError> {
        Self::open_with_clock(config, Arc::new(UptimeClock::new()))
    }

    /// Opens the microkernel with an injectable monotonic [`Clock`] (enabling deterministic
    /// testing of `1.5s` boot-reconcile, `2s` hung-daemon eviction, and `CLOCK_UPTIME_RAW` TTLs).
    pub fn open_with_clock(
        mut config: HubConfig,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<Self, CtlError> {
        let boot_started_ms = clock.now_ms();
        let hub_epoch = config.server.hub_epoch.max(1);
        config.server.hub_epoch = hub_epoch;
        let shared_seq = Arc::new(AtomicU64::new(1));

        let config_store = ConfigStore::open(&config.owo_db_path).map_err(config_err_to_ctl)?;
        let log_store = LogStore::open_with_clock(
            LogStoreConfig::new(config.owo_log_db_path.clone()),
            Arc::clone(&clock),
        )
        .map_err(log_err_to_ctl)?;

        let registry = ServiceRegistry::with_windows(
            boot_started_ms,
            config.boot_reconcile_window_ms,
            config.hung_eviction_ms,
        );
        let state_table = StateTable::new(hub_epoch, Arc::clone(&shared_seq));
        let event_bus = EventBus::new(
            hub_epoch,
            Arc::clone(&shared_seq),
            config.server.local_host_id.clone(),
        );
        if let Some(ref shm_dir) = config.shm_dir {
            if matches!(
                std::fs::symlink_metadata(shm_dir),
                Err(ref err) if err.kind() == io::ErrorKind::NotFound
            ) {
                std::fs::create_dir_all(shm_dir)
                    .map_err(|e| CtlError::io("create shm_dir", e))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(shm_dir, std::fs::Permissions::from_mode(0o700))
                        .map_err(|e| CtlError::io("chmod 0700 shm_dir", e))?;
                }
            }
        }
        let stream_broker = StreamBroker::new();
        let proc_watcher = ProcExitWatcher::new()?;

        Ok(Self {
            config,
            clock,
            shared_seq,
            registry,
            config_store,
            state_table,
            event_bus,
            log_store,
            log_subscriptions: HashMap::new(),
            stream_broker,
            proc_watcher,
            draining: None,
            enforce_live_pid_watch: false,
        })
    }

    /// Returns the hub's [`ServerConfig`].
    #[must_use]
    pub const fn server_config(&self) -> &ServerConfig {
        &self.config.server
    }

    /// Returns the hub's authoritative `hub_epoch` (`>= 1`).
    #[must_use]
    pub const fn hub_epoch(&self) -> u64 {
        self.config.server.hub_epoch
    }

    /// Returns the hub's shared monotonic sequence counter.
    #[must_use]
    pub fn shared_seq(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.shared_seq)
    }

    /// Returns current monotonic uptime milliseconds (`CLOCK_UPTIME_RAW` in production).
    #[must_use]
    pub fn now_mono_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Returns whether the hub is still inside its `1.5s` boot-reconcile window.
    #[must_use]
    pub fn is_in_boot_reconcile(&self) -> bool {
        self.registry.is_in_boot_reconcile(self.clock.now_ms())
    }

    /// Immutable access to [`ServiceRegistry`].
    #[must_use]
    pub const fn registry(&self) -> &ServiceRegistry {
        &self.registry
    }

    /// Mutable access to [`ServiceRegistry`].
    pub fn registry_mut(&mut self) -> &mut ServiceRegistry {
        &mut self.registry
    }

    /// Immutable access to [`StateTable`].
    #[must_use]
    pub const fn state_table(&self) -> &StateTable {
        &self.state_table
    }

    /// Immutable access to [`EventBus`].
    #[must_use]
    pub const fn event_bus(&self) -> &EventBus {
        &self.event_bus
    }

    /// Immutable access to [`StreamBroker`].
    #[must_use]
    pub const fn stream_broker(&self) -> &StreamBroker {
        &self.stream_broker
    }

    /// Registers an `EVFILT_PROC` `NOTE_EXIT` watch for `owner`. If the process already exited
    /// (`ESRCH`), immediately cleans up all resources owned by `owner`.
    pub fn watch_process(&mut self, owner: OwnerIdentity) -> Result<bool, CtlError> {
        let alive = self.proc_watcher.watch(owner)?;
        if !alive {
            let _ = self.cleanup_owner(owner);
        }
        Ok(alive)
    }

    /// Polls `EVFILT_PROC` for exited processes, sweeps expired `CLOCK_UPTIME_RAW` TTLs, and
    /// enforces `2s` on-demand hung-daemon eviction.
    pub fn run_maintenance(
        &mut self,
        proc_poll_timeout: Duration,
    ) -> Result<MaintenanceReport, CtlError> {
        let now_mono_ms = self.clock.now_ms();
        let now_unix = now_unix_ms();
        let mut report = MaintenanceReport::default();

        // 1. Kernel `EVFILT_PROC` `NOTE_EXIT` cleanup (matched on exact `(pid, pidversion)`).
        let exited = self.proc_watcher.poll_exited(proc_poll_timeout)?;
        for owner in exited {
            report.exited_owners.push(owner);
            let sub = self.cleanup_owner(owner);
            report.evicted_services.extend(sub.evicted_services);
            report.removed_state_deltas.extend(sub.removed_state_deltas);
            report.released_leases = report.released_leases.saturating_add(sub.released_leases);
            report.released_streams = report.released_streams.saturating_add(sub.released_streams);
        }

        // 2. `CLOCK_UPTIME_RAW` TTL sweep for state entries and leases.
        let expired = self.state_table.sweep_expired(now_mono_ms, now_unix);
        report
            .removed_state_deltas
            .extend(expired.removed_state_deltas);
        report.released_leases = report
            .released_leases
            .saturating_add(expired.released_leases);

        // 3. `2s` on-demand hung-daemon eviction.
        let hung = self.registry.evict_hung_services(now_mono_ms);
        for ev in hung {
            let cleanup = self.state_table.cleanup_owner(ev.owner, now_unix);
            let streams = self.stream_broker.cleanup_owner(ev.owner);
            report
                .removed_state_deltas
                .extend(cleanup.removed_state_deltas);
            report.released_leases = report
                .released_leases
                .saturating_add(cleanup.released_leases);
            report.released_streams = report.released_streams.saturating_add(streams);
            report.evicted_services.push(ev);
        }

        Ok(report)
    }

    /// Immediately cleans up every service, state entry, lease, and stream slot stamped with
    /// exact `(owner.pid, owner.pidversion)`.
    pub fn cleanup_owner(&mut self, owner: OwnerIdentity) -> MaintenanceReport {
        let now_mono_ms = self.clock.now_ms();
        let now_unix = now_unix_ms();
        let evicted_services = self.registry.handle_owner_exit(owner, now_mono_ms);
        let CleanupSummary {
            removed_state_deltas,
            released_leases,
        } = self.state_table.cleanup_owner(owner, now_unix);
        let released_streams = self.stream_broker.cleanup_owner(owner);
        self.proc_watcher.unwatch(owner);
        MaintenanceReport {
            exited_owners: vec![owner],
            evicted_services,
            removed_state_deltas,
            released_leases,
            released_streams,
        }
    }

    /// Cleans up subscriptions, services, state entries, leases, and stream slots scoped strictly
    /// to `ctx.session_id` without disturbing sibling sessions owned by the same process.
    pub fn cleanup_session(&mut self, ctx: &SessionContext) -> MaintenanceReport {
        let now_mono_ms = self.clock.now_ms();
        let now_unix = now_unix_ms();
        self.state_table.unwatch(ctx.subscriber_id);
        self.event_bus.remove_subscriber(ctx.subscriber_id);
        self.log_subscriptions.remove(&ctx.subscriber_id);
        let evicted_services = self.registry.unregister_session(
            &ctx.session_id,
            now_mono_ms,
            EvictionReason::PeerDisconnected,
        );
        let CleanupSummary {
            removed_state_deltas,
            released_leases,
        } = self.state_table.cleanup_session(&ctx.session_id, now_unix);
        let released_streams = self.stream_broker.cleanup_session(&ctx.session_id);
        let still_has_live_service = self
            .registry
            .health_snapshot()
            .iter()
            .any(|s| s.online && s.owner == ctx.owner);
        if !still_has_live_service {
            self.proc_watcher.unwatch(ctx.owner);
        }
        MaintenanceReport {
            exited_owners: Vec::new(),
            evicted_services,
            removed_state_deltas,
            released_leases,
            released_streams,
        }
    }

    /// Transitions the hub into graceful drain (`hub.draining`) for `launchd` bound-FD handoff
    /// or self-bound restart, stamping authoritative `hub_epoch` and monotonic `seq`.
    pub fn initiate_drain(
        &mut self,
        target_version: String,
        reason: HubDrainingReason,
        deadline_ms: u64,
        reconnect_after_ms: u64,
        handoff_mode: HubHandoffMode,
    ) -> Result<HubDrainingParams, CtlError> {
        let seq = next_monotonic_seq(&self.shared_seq);
        let params = HubDrainingParams {
            target_version,
            reason,
            deadline_ms,
            reconnect_after_ms,
            handoff_mode,
            hub_epoch: Some(self.hub_epoch()),
            seq: Some(seq),
        };
        params.validate()?;
        self.draining = Some(params.clone());
        Ok(params)
    }

    /// Returns a [`HelloSnapshot`] summarizing current config rev for `hello` replies.
    #[must_use]
    pub fn hello_snapshot(&self) -> HelloSnapshot {
        let config_rev = self.config_store.current_rev().unwrap_or(0);
        HelloSnapshot {
            theme_preset: ThemePreset::MonochromeDark,
            config_rev,
        }
    }

    /// Builds a [`HubHealthSnapshot`] reflecting `boot_reconciling`, `draining`, `hub_epoch`,
    /// and cached service health states.
    pub fn health_snapshot(&self) -> Result<HubHealthSnapshot, CtlError> {
        let now_mono_ms = self.clock.now_ms();
        let config_rev = self
            .config_store
            .current_rev()
            .map_err(config_err_to_ctl)?;
        Ok(HubHealthSnapshot {
            service: "owod".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            hub_epoch: self.hub_epoch(),
            boot_reconciling: self.registry.is_in_boot_reconcile(now_mono_ms),
            boot_reconcile_remaining_ms: self.registry.boot_reconcile_remaining_ms(now_mono_ms),
            draining: self.draining.is_some(),
            config_rev,
            registry_rev: self.registry.registry_rev(),
            services: self.registry.health_snapshot(),
        })
    }

    /// Zero-parse `&RawValue` forwarding hot path for `service.call` (`< 50us` p50 / `< 150us` p99).
    ///
    /// Performs a single-pass borrowed JSON parse (`BorrowedServiceCallWire`) leaving `arguments`
    /// as an untouched `&RawValue`, enforces `hub.draining`, `call_stack` cycles (`CycleDetected`),
    /// deadlines, and circuit breakers, and emits a pre-framed `u32 BE` wire packet.
    pub fn prepare_zero_parse_service_call(
        &mut self,
        ctx: &SessionContext,
        raw_json_payload: &[u8],
        target_req_id: u64,
        max_frame_bytes: usize,
    ) -> Result<ForwardedRawCall, CtlError> {
        if raw_json_payload.is_empty() {
            return Err(CtlError::InvalidFrame(
                "zero-length payload is forbidden".into(),
            ));
        }
        if matches!(raw_json_payload.last(), Some(b'\n' | b'\r')) {
            return Err(CtlError::InvalidFrame(
                "trailing CR/LF is forbidden on wire frames".into(),
            ));
        }
        let text = std::str::from_utf8(raw_json_payload)
            .map_err(|err| CtlError::InvalidUtf8(format!("invalid UTF-8 payload: {err}")))?;
        owo_ctl::check_json_depth(raw_json_payload, owo_ctl::MAX_JSON_DEPTH)?;

        let wire: BorrowedServiceCallWire<'_> = serde_json::from_str(text).map_err(|err| {
            CtlError::InvalidParams(format!("invalid service.call envelope/params: {err}"))
        })?;
        if wire.kind.as_ref() != "req" {
            return Err(CtlError::InvalidFrame(
                "zero-parse service.call forwarder expects a Req envelope".into(),
            ));
        }
        if wire.id == 0 {
            return Err(CtlError::InvalidParams("req.id must be >= 1".into()));
        }
        if wire.method.as_ref() != "service.call" {
            return Err(CtlError::InvalidParams(format!(
                "expected method 'service.call', got '{}'",
                wire.method
            )));
        }

        self.prepare_zero_parse_header(
            ctx,
            wire.id,
            wire.params,
            raw_json_payload.len(),
            max_frame_bytes,
            |_| Ok(target_req_id),
        )
    }

    /// Single-pass live-socket variant taking `params: &RawValue` already borrowed from
    /// `BorrowedRawEnvelope::Req` so live `service.call` frames never re-scan the outer envelope.
    fn prepare_zero_parse_service_call_from_params<F>(
        &mut self,
        ctx: &SessionContext,
        caller_req_id: u64,
        params_raw: &RawValue,
        max_frame_bytes: usize,
        alloc_target_req_id: F,
    ) -> Result<ForwardedRawCall, CtlError>
    where
        F: FnOnce(&ValidatedCall) -> Result<u64, CtlError>,
    {
        let header: BorrowedServiceCallHeader<'_> = serde_json::from_str(params_raw.get())
            .map_err(|err| CtlError::InvalidParams(format!("invalid service.call params: {err}")))?;
        self.prepare_zero_parse_header(
            ctx,
            caller_req_id,
            header,
            params_raw.get().len().saturating_add(64),
            max_frame_bytes,
            alloc_target_req_id,
        )
    }

    fn prepare_zero_parse_header<F>(
        &mut self,
        ctx: &SessionContext,
        caller_req_id: u64,
        header: BorrowedServiceCallHeader<'_>,
        estimated_len: usize,
        max_frame_bytes: usize,
        alloc_target_req_id: F,
    ) -> Result<ForwardedRawCall, CtlError>
    where
        F: FnOnce(&ValidatedCall) -> Result<u64, CtlError>,
    {
        if self.draining.is_some() {
            return Err(CtlError::stream(
                ErrorCode::Unavailable,
                "hub is draining for graceful handoff; reconnect after backoff",
            ));
        }

        // Validate `arguments` shape BEFORE advancing any `HalfOpen` circuit breaker probe.
        let owned_default;
        let raw_args: &RawValue = match header.arguments {
            Some(args) => {
                let trimmed = args.get().trim();
                if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
                    return Err(CtlError::InvalidParams(
                        "service.call arguments must be a JSON object".into(),
                    ));
                }
                args
            }
            None => {
                owned_default = RawValue::from_string("{}".to_owned()).map_err(|err| {
                    CtlError::InvalidFrame(format!("failed to create default raw arguments: {err}"))
                })?;
                owned_default.as_ref()
            }
        };

        let call_stack_owned: Vec<String> = header
            .call_stack
            .iter()
            .map(|s| s.as_ref().to_owned())
            .collect();
        let routing = self.registry.validate_and_route_raw_call(
            ctx.service_id.as_deref(),
            header.service_id.as_ref(),
            header.action.as_ref(),
            &call_stack_owned,
            header.timeout_ms,
            header.deadline_unix_ms,
            header.idempotency_key.as_deref(),
            header.target_host.as_deref(),
            header.approval_token.as_deref(),
            now_unix_ms(),
            self.clock.now_ms(),
        )?;

        let target_req_id = match alloc_target_req_id(&routing) {
            Ok(id) => id,
            Err(err) => {
                self.registry.release_half_open_probe(&routing.service_id);
                return Err(err);
            }
        };

        let forwarded = ForwardedCallEnvelope {
            kind: "req",
            id: target_req_id,
            method: "service.call",
            params: ForwardedCallParams {
                service_id: &routing.service_id,
                action: &routing.action,
                arguments: raw_args,
                timeout_ms: routing.effective_timeout_ms,
                call_stack: &routing.next_call_stack,
                deadline_unix_ms: routing.deadline_unix_ms,
                idempotency_key: header.idempotency_key.as_deref(),
                target_host: header.target_host.as_deref(),
                approval_token: header.approval_token.as_deref(),
            },
        };
        let mut wire_frame = Vec::with_capacity(estimated_len.saturating_add(96));
        wire_frame.extend_from_slice(&[0u8; 4]);
        if let Err(err) = serde_json::to_writer(&mut wire_frame, &forwarded) {
            self.registry.release_half_open_probe(&routing.service_id);
            return Err(CtlError::InvalidFrame(format!(
                "failed to serialize forwarded service.call: {err}"
            )));
        }
        let payload_len = wire_frame.len().saturating_sub(4);
        let cap = max_frame_bytes.min(MAX_FRAME_BYTES);
        if payload_len > cap {
            self.registry.release_half_open_probe(&routing.service_id);
            return Err(CtlError::FrameTooLarge {
                len: payload_len,
                max: cap,
            });
        }
        let len_u32 = match u32::try_from(payload_len) {
            Ok(v) => v,
            Err(_) => {
                self.registry.release_half_open_probe(&routing.service_id);
                return Err(CtlError::FrameTooLarge {
                    len: payload_len,
                    max: cap,
                });
            }
        };
        wire_frame[..4].copy_from_slice(&len_u32.to_be_bytes());

        Ok(ForwardedRawCall {
            routing,
            caller_req_id,
            target_req_id,
            wire_frame,
        })
    }

    /// Zero-parse `&RawValue` response correlation rewriter: swaps ONLY the outer `id` back to
    /// `caller_req_id` without deserializing `result` (or `error` body beyond extracting `code`).
    pub fn rewrite_zero_parse_response(
        raw_response_payload: &[u8],
        caller_req_id: u64,
        max_frame_bytes: usize,
    ) -> Result<(Vec<u8>, Option<ErrorCode>), CtlError> {
        let env = decode_borrowed_raw_payload(raw_response_payload)?;
        let (rewritten, err_code) = match env {
            BorrowedRawEnvelope::ResOk { result, .. } => (
                BorrowedRawEnvelope::ResOk {
                    id: caller_req_id,
                    result,
                },
                None,
            ),
            BorrowedRawEnvelope::ResErr { error, .. } => {
                let code = serde_json::from_str::<WireErrorCodeHeader>(error.get())
                    .map(|h| h.code)
                    .unwrap_or(ErrorCode::InternalError);
                (
                    BorrowedRawEnvelope::ResErr {
                        id: caller_req_id,
                        error,
                    },
                    Some(code),
                )
            }
            _ => {
                return Err(CtlError::InvalidFrame(
                    "zero-parse response rewriter expects ResOk or ResErr".into(),
                ));
            }
        };
        let frame = encode_borrowed_raw_frame(&rewritten, max_frame_bytes)?;
        Ok((frame, err_code))
    }

    /// Dispatches one request belonging strictly to the 5 frozen kernel primitives:
    /// `service.*`, `config.*`, `state.*`/`events.*`, `log.*`, or `stream.open`.
    ///
    /// Any method outside the 5 frozen primitives fails closed with [`ErrorCode::MethodNotFound`].
    pub fn dispatch_request(
        &mut self,
        ctx: &mut SessionContext,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<Map<String, Value>, CtlError> {
        let _metric = owo_ctl::metrics::span("owod", "rpc.dispatch").with_field("method", method);
        if self.draining.is_some() && !matches!(method, "service.health" | "health.get") {
            return Err(CtlError::stream(
                ErrorCode::Unavailable,
                "hub is draining for graceful handoff; reconnect after backoff",
            ));
        }

        match method {
            // 1. `service.*` primitive family
            "service.register" | "register" => {
                if ctx.role != PeerRole::Product {
                    return Err(CtlError::stream(
                        ErrorCode::Forbidden,
                        format!("role '{:?}' cannot register a service", ctx.role),
                    ));
                }
                let parsed: RegisterParams = parse_params(params, method)?;
                let now_mono = self.clock.now_ms();
                let res = self.registry.register(
                    parsed.clone(),
                    ctx.owner,
                    ctx.session_id.clone(),
                    ctx.client_id.clone(),
                    ctx.protocol_version.clone(),
                    ctx.negotiated_protocol_version.clone(),
                    ctx.protocol_compat,
                    ctx.peer_code_signing.as_ref(),
                    self.config.server.required_team_id.as_deref(),
                    self.config.server.enforce_team_id_for_owo,
                    now_mono,
                )?;
                let alive = self.proc_watcher.watch(ctx.owner)?;
                if !alive && self.enforce_live_pid_watch {
                    let _ = self.cleanup_owner(ctx.owner);
                    return Err(CtlError::stream(
                        ErrorCode::Unavailable,
                        format!("registering process {} already exited", ctx.owner.pid),
                    ));
                }
                ctx.service_id = Some(parsed.service_id);
                to_result_map(&res)
            }
            "service.discover" | "abilities.get" => {
                let parsed: AbilitiesGetParams = parse_params(params, method)?;
                let res = self.registry.discover(&parsed)?;
                to_result_map(&res)
            }
            "service.health" | "health.get" => {
                let snap = self.health_snapshot()?;
                to_result_map(&snap)
            }
            "service.health.report" | "health.report" => {
                let parsed: HealthReportParams = parse_params(params, method)?;
                let now_mono = self.clock.now_ms();
                let last_err = parsed.last_error.map(|e| e.message);
                self.registry.ack_health_probe(
                    &parsed.service_id,
                    ctx.owner,
                    parsed.status,
                    last_err,
                    now_mono,
                )?;
                let mut out = Map::new();
                out.insert("acknowledged".into(), Value::Bool(true));
                out.insert("service_id".into(), Value::String(parsed.service_id));
                Ok(out)
            }
            "service.component.rescan" | "component.rescan" => {
                let dirs = self.config.component_dirs.clone();
                let res = self.registry.rescan_components(&dirs)?;
                to_result_map(&res)
            }
            "service.component.list" | "component.list" => {
                let parsed: ComponentListParams = if params.is_empty() {
                    ComponentListParams::default()
                } else {
                    parse_params(params, method)?
                };
                let res = self.registry.components(parsed.include_stopped);
                to_result_map(&res)
            }

            // 2. `config.*` primitive family
            "config.schema" => {
                let fields: Vec<_> = self
                    .config_store
                    .schema()
                    .fields()
                    .values()
                    .cloned()
                    .collect();
                let mut out = Map::new();
                out.insert(
                    "fields".into(),
                    serde_json::to_value(&fields).map_err(|e| {
                        CtlError::InvalidFrame(format!("serialize config.schema: {e}"))
                    })?,
                );
                Ok(out)
            }
            "config.get" => {
                let parsed: ConfigGetWireParams = parse_params(params, method)?;
                let rev = self
                    .config_store
                    .current_rev()
                    .map_err(config_err_to_ctl)?;
                let mut out = Map::new();
                out.insert("config_rev".into(), Value::from(rev));
                if let Some(ref file) = parsed.file {
                    out.insert("file".into(), Value::String(file.clone()));
                }
                if let Some(ref key) = parsed.key {
                    let snap = self.config_store.get(key).map_err(config_err_to_ctl)?;
                    out.insert("key".into(), Value::String(key.clone()));
                    out.insert(
                        "value".into(),
                        snap.as_ref().map_or(Value::Null, |s| s.value.clone()),
                    );
                    out.insert("found".into(), Value::Bool(snap.is_some()));
                } else {
                    let all = self.config_store.get_all().map_err(config_err_to_ctl)?;
                    let map: Map<String, Value> = all.into_iter().collect();
                    out.insert("config".into(), Value::Object(map));
                }
                Ok(out)
            }
            "config.set" => {
                let parsed: ConfigSetParams = parse_params(params, method)?;
                parsed.validate()?;
                let entries = if !parsed.entries.is_empty() {
                    parsed.entries
                } else if let Some(patch) = parsed.patch.or(parsed.config) {
                    patch
                        .into_iter()
                        .map(|(key, value)| ConfigSetEntry {
                            key,
                            value,
                            extra: Map::new(),
                        })
                        .collect()
                } else {
                    return Err(CtlError::InvalidParams(
                        "config.set requires entries, patch, or config".into(),
                    ));
                };
                for entry in &entries {
                    validate_product_write_scope(
                        ctx.role,
                        ctx.service_id.as_deref(),
                        None,
                        Some(&entry.key),
                    )?;
                }
                let actor_id = ctx
                    .service_id
                    .clone()
                    .unwrap_or_else(|| ctx.client_id.clone());
                let origin_client_id = parsed.client_id.or_else(|| Some(ctx.client_id.clone()));
                let outcome = self
                    .config_store
                    .set_batch(ConfigWriteRequest {
                        entries,
                        actor_id,
                        origin_client_id,
                        expected_rev: parsed.expected_rev,
                        batch_id: parsed.batch_id,
                        tag: None,
                        dry_run: parsed.dry_run,
                    })
                    .map_err(config_err_to_ctl)?;
                self.emit_config_changed(&outcome);
                config_outcome_to_map(outcome)
            }
            "config.reload" => {
                let lkg = self.config_store.write_lkg().map_err(config_err_to_ctl)?;
                let rev = self
                    .config_store
                    .current_rev()
                    .map_err(config_err_to_ctl)?;
                let mut out = Map::new();
                out.insert("config_rev".into(), Value::from(rev));
                out.insert(
                    "lkg_filename".into(),
                    Value::String(
                        lkg.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("owo.db.lkg")
                            .to_owned(),
                    ),
                );
                Ok(out)
            }
            "config.export" => {
                let exported = self
                    .config_store
                    .export_non_secret()
                    .map_err(config_err_to_ctl)?;
                let rev = self
                    .config_store
                    .current_rev()
                    .map_err(config_err_to_ctl)?;
                let mut out = Map::new();
                out.insert("config_rev".into(), Value::from(rev));
                out.insert(
                    "config".into(),
                    Value::Object(exported.into_iter().collect()),
                );
                Ok(out)
            }
            "config.import_batch" => {
                let parsed: ConfigImportBatchWireParams = parse_params(params, method)?;
                for entry in &parsed.entries {
                    validate_product_write_scope(
                        ctx.role,
                        ctx.service_id.as_deref(),
                        None,
                        Some(&entry.key),
                    )?;
                }
                let actor_id = ctx
                    .service_id
                    .clone()
                    .unwrap_or_else(|| ctx.client_id.clone());
                let outcome = if parsed.dry_run {
                    self.config_store.set_batch(ConfigWriteRequest {
                        entries: parsed.entries,
                        actor_id,
                        origin_client_id: Some(ctx.client_id.clone()),
                        expected_rev: parsed.expected_rev,
                        batch_id: parsed.batch_id,
                        tag: parsed.tag,
                        dry_run: true,
                    })
                } else {
                    self.config_store.import_batch(
                        parsed.entries,
                        actor_id,
                        Some(ctx.client_id.clone()),
                        parsed.expected_rev,
                        parsed.batch_id,
                        parsed.tag,
                    )
                }
                .map_err(config_err_to_ctl)?;
                self.emit_config_changed(&outcome);
                config_outcome_to_map(outcome)
            }
            "config.history" => {
                let rows = self
                    .config_store
                    .history(&ConfigHistoryFilter::default())
                    .map_err(config_err_to_ctl)?;
                let mut out = Map::new();
                out.insert(
                    "rows".into(),
                    serde_json::to_value(&rows)
                        .map_err(|e| CtlError::InvalidFrame(format!("serialize history: {e}")))?,
                );
                Ok(out)
            }
            "config.tag" => {
                forbid_product_global_config(ctx.role, method)?;
                let parsed: ConfigTagWireParams = parse_params(params, method)?;
                let rev = self
                    .config_store
                    .tag_rev(parsed.rev, &parsed.tag)
                    .map_err(config_err_to_ctl)?;
                let mut out = Map::new();
                out.insert("rev".into(), Value::from(rev));
                out.insert("tag".into(), Value::String(parsed.tag));
                Ok(out)
            }
            "config.undo" => {
                forbid_product_global_config(ctx.role, method)?;
                let parsed: ConfigUndoWireParams = parse_params(params, method)?;
                let actor = ctx
                    .service_id
                    .clone()
                    .unwrap_or_else(|| ctx.client_id.clone());
                let origin = Some(ctx.client_id.clone());
                let outcome = if let Some(rev) = parsed.rev {
                    self.config_store.undo_rev(rev, &actor, origin)
                } else if let Some(ref bid) = parsed.batch_id {
                    self.config_store.undo_batch(bid, &actor, origin)
                } else if let Some(ref target_actor) = parsed.actor_id {
                    self.config_store
                        .undo_last_by_actor(target_actor, &actor, origin)
                } else {
                    let latest = self
                        .config_store
                        .current_rev()
                        .map_err(config_err_to_ctl)?;
                    self.config_store.undo_rev(latest, &actor, origin)
                }
                .map_err(config_err_to_ctl)?;
                self.emit_config_changed(&outcome);
                config_outcome_to_map(outcome)
            }
            "config.rollback" => {
                forbid_product_global_config(ctx.role, method)?;
                let parsed: ConfigRollbackWireParams = parse_params(params, method)?;
                let actor = ctx
                    .service_id
                    .clone()
                    .unwrap_or_else(|| ctx.client_id.clone());
                let origin = Some(ctx.client_id.clone());
                let outcome = if let Some(ref tag) = parsed.tag {
                    self.config_store.rollback_to_tag(tag, &actor, origin)
                } else if let Some(rev) = parsed.rev {
                    self.config_store.rollback_to_rev(rev, &actor, origin)
                } else {
                    return Err(CtlError::InvalidParams(
                        "config.rollback requires 'rev' or 'tag'".into(),
                    ));
                }
                .map_err(config_err_to_ctl)?;
                self.emit_config_changed(&outcome);
                config_outcome_to_map(outcome)
            }

            // 3. `state.*` / `events.*` primitive family
            "state.publish" => {
                let parsed: StatePublishWireParams = parse_params(params, method)?;
                if self.enforce_live_pid_watch
                    && !self
                        .registry
                        .is_live_owner(&parsed.service_id, ctx.owner, &ctx.session_id)
                {
                    return Err(CtlError::stream(
                        ErrorCode::Forbidden,
                        format!(
                            "state.publish requires live service.register ownership of '{}'",
                            parsed.service_id
                        ),
                    ));
                }
                let wire = StatePublishParams {
                    service_id: parsed.service_id,
                    key: parsed.key,
                    summary_state: parsed.summary_state,
                    payload: parsed.payload,
                    host_id: parsed.host_id,
                };
                let delta = self.state_table.publish(
                    ctx.role,
                    ctx.service_id.as_deref(),
                    ctx.owner,
                    ctx.session_id.clone(),
                    Some(ctx.client_id.clone()),
                    wire,
                    parsed.ttl_ms,
                    now_unix_ms(),
                    self.clock.now_ms(),
                )?;
                to_result_map(&delta)
            }
            "state.get" => {
                let parsed: StateGetParams = parse_params(params, method)?;
                let res = self.state_table.get(&parsed, self.clock.now_ms())?;
                to_result_map(&res)
            }
            "state.watch" => {
                let parsed: StateWatchParams = parse_params(params, method)?;
                let outcome: StateWatchOutcome = self.state_table.watch(
                    ctx.subscriber_id,
                    parsed,
                    DEFAULT_SUBSCRIBER_RING_CAPACITY,
                    self.clock.now_ms(),
                )?;
                let mut map = to_result_map(&outcome.result)?;
                map.insert(
                    "resync_required".into(),
                    Value::Bool(outcome.resync_required),
                );
                map.insert(
                    "replayed_deltas".into(),
                    serde_json::to_value(&outcome.replayed_deltas).map_err(|e| {
                        CtlError::InvalidFrame(format!("serialize replayed_deltas: {e}"))
                    })?,
                );
                Ok(map)
            }
            "state.lease" => {
                let parsed: StateLeaseParams = parse_params(params, method)?;
                let lease: LeaseRecord = self.state_table.acquire_or_renew_lease(
                    ctx.role,
                    &parsed.namespace,
                    &parsed.key,
                    ctx.owner,
                    ctx.session_id.clone(),
                    parsed.tier,
                    parsed.ttl_ms,
                    self.clock.now_ms(),
                )?;
                let _ = self.proc_watcher.watch(ctx.owner)?;
                to_result_map(&lease)
            }
            "state.release" => {
                let parsed: StateReleaseParams = parse_params(params, method)?;
                let released = self.state_table.release_lease(
                    &parsed.namespace,
                    &parsed.key,
                    ctx.owner,
                )?;
                let mut out = Map::new();
                out.insert("released".into(), Value::Bool(released));
                Ok(out)
            }
            "events.emit" | "event.emit" => {
                let parsed: EventEmitParams = parse_params(params, method)?;
                if self.enforce_live_pid_watch
                    && !self
                        .registry
                        .is_live_owner(&parsed.source_service, ctx.owner, &ctx.session_id)
                {
                    return Err(CtlError::stream(
                        ErrorCode::Forbidden,
                        format!(
                            "events.emit requires live service.register ownership of '{}'",
                            parsed.source_service
                        ),
                    ));
                }
                let stamped = self.event_bus.emit_from_peer(
                    ctx.role,
                    ctx.service_id.as_deref(),
                    parsed,
                )?;
                to_result_map(&stamped)
            }
            "events.subscribe" | "event.subscribe" => {
                let parsed: EventSubscribeParams = parse_params(params, method)?;
                let outcome: EventSubscribeOutcome = self.event_bus.subscribe(
                    ctx.subscriber_id,
                    parsed,
                    DEFAULT_SUBSCRIBER_RING_CAPACITY,
                )?;
                let mut map = to_result_map(&outcome.result)?;
                map.insert(
                    "resync_required".into(),
                    Value::Bool(outcome.resync_required),
                );
                map.insert(
                    "replayed_events".into(),
                    serde_json::to_value(&outcome.replayed_events).map_err(|e| {
                        CtlError::InvalidFrame(format!("serialize replayed_events: {e}"))
                    })?,
                );
                Ok(map)
            }
            "events.unsubscribe" | "event.unsubscribe" => {
                let parsed: EventUnsubscribeWireParams = parse_params(params, method)?;
                let res = self
                    .event_bus
                    .unsubscribe(ctx.subscriber_id, &parsed.topics)?;
                to_result_map(&res)
            }

            // 4. `log.*` primitive family
            "log.emit" => {
                let input: LogEmitInput = parse_params(params, method)?;
                let seq = self.log_store.emit(input).map_err(log_err_to_ctl)?;
                let mut out = Map::new();
                out.insert("seq".into(), Value::from(seq));
                out.insert("hub_epoch".into(), Value::from(self.hub_epoch()));
                Ok(out)
            }
            "log.query" => {
                let filter: LogQueryFilter = parse_params(params, method)?;
                self.log_store.flush().map_err(log_err_to_ctl)?;
                let records = self.log_store.query(&filter).map_err(log_err_to_ctl)?;
                let mut out = Map::new();
                out.insert(
                    "records".into(),
                    serde_json::to_value(&records)
                        .map_err(|e| CtlError::InvalidFrame(format!("serialize log records: {e}")))?,
                );
                Ok(out)
            }
            "log.subscribe" => {
                let mut filter: LogSubscribeFilter = parse_params(params, method)?;
                // `CHARTER.md` §6 Guardrail #2: default self-log suppression for product daemons.
                if filter.exclude_service.is_none() {
                    filter.exclude_service = ctx.service_id.clone();
                }
                let sub = self.log_store.subscribe(filter).map_err(log_err_to_ctl)?;
                self.log_subscriptions.insert(ctx.subscriber_id, sub);
                let mut out = Map::new();
                out.insert("subscribed".into(), Value::Bool(true));
                out.insert("hub_epoch".into(), Value::from(self.hub_epoch()));
                Ok(out)
            }

            // 5. `stream.open` primitive
            "stream.open" => {
                let parsed: StreamOpenParams = parse_params(params, method)?;
                let brokered = self.open_stream(ctx, &parsed)?;
                to_result_map(&brokered.result)
            }

            // Protocol control verb (cancel)
            "rpc.cancel" => {
                let parsed: RpcCancelParams = parse_params(params, method)?;
                parsed.validate()?;
                let mut out = Map::new();
                out.insert("target_id".into(), Value::from(parsed.target_id));
                out.insert("cancelled".into(), Value::Bool(false));
                Ok(out)
            }

            // Strict 5-primitive freeze: reject any 6th kernel verb fail-closed.
            other => Err(CtlError::stream(
                ErrorCode::MethodNotFound,
                format!(
                    "method '{other}' is not part of the frozen 5-primitive owod microkernel (service.*, config.*, state.*/events.*, log.*, stream.open)"
                ),
            )),
        }
    }

    /// Dispatches one-way `notify` frames (`log.emit`, `state.publish`, `events.emit`,
    /// `stream.credit`, `stream.close`, `rpc.cancel`).
    pub fn dispatch_notify(
        &mut self,
        ctx: &mut SessionContext,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<(), CtlError> {
        if self.draining.is_some() {
            return Err(CtlError::stream(
                ErrorCode::Unavailable,
                "hub is draining for graceful handoff",
            ));
        }
        match method {
            "log.emit" => {
                let input: LogEmitInput = parse_params(params, method)?;
                let _ = self.log_store.emit(input).map_err(log_err_to_ctl)?;
                Ok(())
            }
            "state.publish" => {
                let _ = self.dispatch_request(ctx, "state.publish", params)?;
                Ok(())
            }
            "events.emit" | "event.emit" => {
                let _ = self.dispatch_request(ctx, "events.emit", params)?;
                Ok(())
            }
            METHOD_STREAM_CREDIT => {
                let parsed: StreamCreditParams = parse_params(params, method)?;
                parsed.validate()?;
                validate_peering_notification(
                    parsed.origin_host.as_deref(),
                    parsed.hop_count,
                    self.config.server.local_host_id.as_deref(),
                )?;
                let _ = self
                    .stream_broker
                    .authorize_inband_stream(parsed.stream_id, &ctx.session_id)?;
                Ok(())
            }
            METHOD_STREAM_CLOSE => {
                let parsed: StreamCloseParams = parse_params(params, method)?;
                let _ = self.route_stream_close(ctx, &parsed)?;
                Ok(())
            }
            "rpc.cancel" => {
                let parsed: RpcCancelParams = parse_params(params, method)?;
                parsed.validate()?;
                Ok(())
            }
            other => Err(CtlError::stream(
                ErrorCode::MethodNotFound,
                format!("notify method '{other}' is not supported by owod"),
            )),
        }
    }

    /// Validates a `stream.credit` notification and resolves the opposite endpoint's `session_id`
    /// for live forwarding.
    pub fn route_stream_credit(
        &self,
        ctx: &SessionContext,
        params: &StreamCreditParams,
    ) -> Result<String, CtlError> {
        if self.draining.is_some() {
            return Err(CtlError::stream(
                ErrorCode::Unavailable,
                "hub is draining for graceful handoff",
            ));
        }
        params.validate()?;
        validate_peering_notification(
            params.origin_host.as_deref(),
            params.hop_count,
            self.config.server.local_host_id.as_deref(),
        )?;
        self.stream_broker
            .resolve_inband_peer(params.stream_id, &ctx.session_id)
            .map(str::to_owned)
    }

    /// Validates a `stream.close` notification, releases the caller's `StreamBroker` quota slot,
    /// and returns the opposite endpoint's `session_id` (if bound) for live forwarding.
    pub fn route_stream_close(
        &mut self,
        ctx: &SessionContext,
        params: &StreamCloseParams,
    ) -> Result<Option<String>, CtlError> {
        if self.draining.is_some() {
            return Err(CtlError::stream(
                ErrorCode::Unavailable,
                "hub is draining for graceful handoff",
            ));
        }
        params.validate()?;
        validate_peering_notification(
            params.origin_host.as_deref(),
            params.hop_count,
            self.config.server.local_host_id.as_deref(),
        )?;
        self.stream_broker
            .close_stream_for_session(params.stream_id, &ctx.session_id)
    }

    /// Brokers a `stream.open` request and returns the negotiated result plus any ephemeral
    /// OS FDs (`socketpair` or `shm`) ready for immediate 1-FD `SCM_RIGHTS` handoff + drop.
    pub fn open_stream(
        &mut self,
        ctx: &SessionContext,
        params: &StreamOpenParams,
    ) -> Result<BrokeredStream, CtlError> {
        if self.draining.is_some() {
            return Err(CtlError::stream(
                ErrorCode::Unavailable,
                "hub is draining for graceful handoff; reconnect after backoff",
            ));
        }
        let target_session_id = self
            .registry
            .get(&params.service_id)
            .filter(|svc| svc.online)
            .map(|svc| svc.session_id.clone());
        let stream_ctx = ctx.as_stream_ctx(&self.config.server);
        self.stream_broker.open_stream(
            &stream_ctx,
            params,
            self.config.shm_dir.as_deref(),
            target_session_id,
        )
    }

    /// Creates a live [`LogSubscription`] handle for direct `log.subscribe` callers.
    pub fn subscribe_logs(&self, filter: LogSubscribeFilter) -> Result<LogSubscription, CtlError> {
        self.log_store.subscribe(filter).map_err(log_err_to_ctl)
    }

    /// Emits a structured debug [`owo_ctl::MetricSample`] directly into `owo-log.db` using the
    /// canonical `log.emit` schema (`level: "debug"`, `kind: "event"`, `message: "metric.<name>"`).
    pub fn record_metric_to_log_store(
        &mut self,
        sample: &owo_ctl::MetricSample,
    ) -> Result<u64, CtlError> {
        let input: LogEmitInput = parse_params(sample.to_log_emit_params(), "log.emit")?;
        self.log_store.emit(input).map_err(log_err_to_ctl)
    }

    /// Non-blocking drain of pending records/lag notices for a `dispatch_request("log.subscribe")`
    /// subscriber.
    pub fn drain_log_subscriber(&self, subscriber_id: u64) -> Vec<LogSubscriptionItem> {
        let Some(sub) = self.log_subscriptions.get(&subscriber_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        while let Some(item) = sub.try_recv() {
            out.push(item);
        }
        out
    }

    /// Drains queued `StateTable` deltas for `subscriber_id`.
    pub fn drain_state_watcher(&mut self, subscriber_id: u64) -> Vec<StateDelivery> {
        self.state_table.drain_watcher(subscriber_id)
    }

    /// Drains queued `EventBus` notifications for `subscriber_id`.
    pub fn drain_event_subscriber(&mut self, subscriber_id: u64) -> Vec<EventDelivery> {
        self.event_bus.drain_subscriber(subscriber_id)
    }

    fn emit_config_changed(&mut self, outcome: &ConfigWriteOutcome) {
        let Some(ref notif) = outcome.notification else {
            return;
        };
        let mut ev_payload = Map::new();
        ev_payload.insert("config_rev".into(), Value::from(notif.config_rev));
        ev_payload.insert("batch_id".into(), Value::String(notif.batch_id.clone()));
        ev_payload.insert(
            "changed_keys".into(),
            Value::Array(
                notif
                    .changed_keys
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        if let Some(ref origin) = notif.origin_client_id {
            ev_payload.insert("origin_client_id".into(), Value::String(origin.clone()));
        }
        let _ = self.event_bus.emit_internal(EventEmitParams {
            topic: "config.changed".into(),
            source_service: "owod".into(),
            payload: ev_payload,
            hub_epoch: None,
            seq: None,
            origin_host: None,
            hop_count: None,
        });
    }
}

/// Non-blocking waiter stored on the target service's [`PeerConnection`] so mutual/concurrent
/// `service.call`s between two services never block reader threads or deadlock.
struct PendingForward {
    caller_conn: Arc<PeerConnection>,
    caller_req_id: u64,
    target_service_id: String,
    deadline_mono_ms: u64,
}

#[derive(Default)]
struct PendingTable {
    closed: bool,
    waiters: HashMap<u64, PendingForward>,
}

struct ForwardedCallHandle {
    target_peer: Arc<PeerConnection>,
    target_req_id: u64,
}

/// Active peer transport registry used by [`HubServer`] to route live `service.call`,
/// `stream.open` 1-FD `SCM_RIGHTS` handoffs, `inband` / `stream.credit` / `stream.close`,
/// `rpc.cancel`, `hub.draining`, and subscription notifications.
struct PeerConnection {
    subscriber_id: u64,
    writer: Mutex<UnixStream>,
    notify_queue: Mutex<VecDeque<Envelope>>,
    notify_flush_mu: Mutex<()>,
    max_frame_bytes: usize,
    next_even_id: AtomicU64,
    pending: Mutex<PendingTable>,
    inflight: Mutex<InflightTracker>,
    forwarded_calls: Mutex<HashMap<u64, ForwardedCallHandle>>,
    registered_service: Mutex<Option<String>>,
}

const MAX_PENDING_NOTIFY_QUEUE: usize = 512;

impl PeerConnection {
    fn enqueue_notifies(&self, items: Vec<Envelope>) -> bool {
        if items.is_empty() {
            return false;
        }
        let Ok(mut q) = self.notify_queue.lock() else {
            return false;
        };
        for item in items {
            if q.len() >= MAX_PENDING_NOTIFY_QUEUE {
                let _ = q.pop_front();
            }
            q.push_back(item);
        }
        true
    }

    fn flush_notifies(&self) {
        let Ok(_guard) = self.notify_flush_mu.lock() else {
            return;
        };
        loop {
            let next_batch: Vec<Envelope> = {
                let Ok(mut q) = self.notify_queue.lock() else {
                    return;
                };
                if q.is_empty() {
                    return;
                }
                q.drain(..).collect()
            };
            for env in next_batch {
                if self.write_envelope(&env).is_err() {
                    return;
                }
            }
        }
    }

    fn alloc_even_id(&self) -> u64 {
        self.next_even_id.fetch_add(2, Ordering::AcqRel)
    }

    fn write_raw_bytes(&self, bytes: &[u8]) -> Result<(), CtlError> {
        let mut w = self.writer.lock().map_err(|_| CtlError::LockPoisoned)?;
        w.write_all(bytes)
            .map_err(|err| CtlError::io("write raw frame to peer", err))?;
        w.flush()
            .map_err(|err| CtlError::io("flush raw frame to peer", err))
    }

    fn write_envelope(&self, env: &Envelope) -> Result<(), CtlError> {
        let bytes = encode_frame(env, self.max_frame_bytes)?;
        self.write_raw_bytes(&bytes)
    }

    fn track_incoming_request(&self, id: u64) -> Result<(), CtlError> {
        let mut tracker = self.inflight.lock().map_err(|_| CtlError::LockPoisoned)?;
        tracker.track_incoming(id)
    }

    fn record_forwarded_call(
        &self,
        caller_req_id: u64,
        target_peer: Arc<PeerConnection>,
        target_req_id: u64,
    ) {
        if let Ok(mut map) = self.forwarded_calls.lock() {
            map.insert(
                caller_req_id,
                ForwardedCallHandle {
                    target_peer,
                    target_req_id,
                },
            );
        }
    }

    fn remove_forwarded_call(&self, caller_req_id: u64) -> Option<ForwardedCallHandle> {
        self.forwarded_calls
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&caller_req_id))
    }

    fn cleanup_forwarded_calls(&self) {
        let drained: Vec<ForwardedCallHandle> = match self.forwarded_calls.lock() {
            Ok(mut map) => map.drain().map(|(_, h)| h).collect(),
            Err(_) => return,
        };
        for handle in drained {
            let _ = handle.target_peer.take_waiter(handle.target_req_id);
        }
    }

    fn complete_inflight(&self, id: u64) -> Result<bool, CtlError> {
        let _ = self.remove_forwarded_call(id);
        let mut tracker = self.inflight.lock().map_err(|_| CtlError::LockPoisoned)?;
        Ok(tracker.complete(id))
    }

    fn finish_request_ok(&self, id: u64, result: Map<String, Value>) -> Result<bool, CtlError> {
        if !self.complete_inflight(id)? {
            return Ok(false);
        }
        self.write_envelope(&Envelope::ResOk { id, result })?;
        Ok(true)
    }

    fn finish_request_err(&self, id: u64, error: ErrorObject) -> Result<bool, CtlError> {
        if !self.complete_inflight(id)? {
            return Ok(false);
        }
        self.write_envelope(&Envelope::ResErr { id, error })?;
        Ok(true)
    }

    fn finish_request_raw(&self, id: u64, raw_frame: &[u8]) -> Result<bool, CtlError> {
        if !self.complete_inflight(id)? {
            return Ok(false);
        }
        self.write_raw_bytes(raw_frame)?;
        Ok(true)
    }

    fn finish_request_ok_with_fd(
        &self,
        id: u64,
        result: Map<String, Value>,
        stream_tag: &[u8; 4],
        fd: OwnedFd,
    ) -> Result<bool, CtlError> {
        if !self.complete_inflight(id)? {
            return Ok(false);
        }
        write_res_and_handoff_fd(self, id, result, stream_tag, fd)?;
        Ok(true)
    }

    /// Idempotently cancels `target_id` on this peer connection, emitting a single terminal
    /// `ResErr(ErrorCode::Cancelled)` to the caller and cancelling/forwarding `rpc.cancel` to the
    /// target service peer if `target_id` was a forwarded `service.call`.
    fn cancel_request(
        &self,
        target_id: u64,
        reason: Option<&str>,
    ) -> Result<RpcCancelResult, CtlError> {
        let (res, should_emit) = {
            let mut tracker = self.inflight.lock().map_err(|_| CtlError::LockPoisoned)?;
            tracker.cancel(target_id, reason)?
        };
        if should_emit {
            let msg = match reason {
                Some(r) => format!("request {target_id} cancelled: {r}"),
                None => format!("request {target_id} cancelled"),
            };
            self.write_envelope(&Envelope::ResErr {
                id: target_id,
                error: ErrorObject::new(ErrorCode::Cancelled, msg),
            })?;
            if let Some(handle) = self.remove_forwarded_call(target_id) {
                let _ = handle.target_peer.take_waiter(handle.target_req_id);
                let mut cancel_params = Map::new();
                cancel_params.insert("target_id".into(), Value::from(handle.target_req_id));
                if let Some(r) = reason {
                    cancel_params.insert("reason".into(), Value::String(r.to_owned()));
                }
                let _ = handle.target_peer.write_envelope(&Envelope::Notify {
                    method: "rpc.cancel".to_owned(),
                    seq: None,
                    ts_ms: Some(now_unix_ms()),
                    params: cancel_params,
                });
            }
        }
        Ok(res)
    }

    fn insert_waiter(&self, target_req_id: u64, waiter: PendingForward) -> Result<(), CtlError> {
        let mut table = self.pending.lock().map_err(|_| CtlError::LockPoisoned)?;
        if table.closed {
            return Err(CtlError::stream(
                ErrorCode::Unavailable,
                format!(
                    "target service '{}' disconnected before request dispatch",
                    waiter.target_service_id
                ),
            ));
        }
        table.waiters.insert(target_req_id, waiter);
        Ok(())
    }

    fn take_waiter(&self, target_req_id: u64) -> Option<PendingForward> {
        let mut table = self.pending.lock().ok()?;
        table.waiters.remove(&target_req_id)
    }

    fn fail_all_waiters(&self, service_id: &str, reason: &str) {
        let drained: Vec<PendingForward> = match self.pending.lock() {
            Ok(mut table) => {
                table.closed = true;
                table.waiters.drain().map(|(_, w)| w).collect()
            }
            Err(_) => return,
        };
        for waiter in drained {
            let err = ErrorObject::new(
                ErrorCode::Unavailable,
                format!("service '{service_id}' became unavailable ({reason})"),
            )
            .with_retryable(true);
            let _ = waiter
                .caller_conn
                .finish_request_err(waiter.caller_req_id, err);
        }
    }

    fn sweep_expired_waiters(&self, now_mono_ms: u64) -> Vec<PendingForward> {
        let Ok(mut table) = self.pending.lock() else {
            return Vec::new();
        };
        let expired_ids: Vec<u64> = table
            .waiters
            .iter()
            .filter(|(_, w)| now_mono_ms >= w.deadline_mono_ms)
            .map(|(&id, _)| id)
            .collect();
        let mut expired = Vec::with_capacity(expired_ids.len());
        for id in expired_ids {
            if let Some(w) = table.waiters.remove(&id) {
                expired.push(w);
            }
        }
        expired
    }
}

/// Live `AF_UNIX` microkernel daemon server supporting both direct bind and `launchd`
/// bound-FD adoption (`CtlUnixListener::from_launchd_fd`) with graceful `hub.draining` handoff.
pub struct HubServer {
    hub: Arc<Mutex<MicrokernelHub>>,
    peers: Arc<Mutex<HashMap<String, Arc<PeerConnection>>>>,
    shutdown: Arc<AtomicBool>,
    launchd_managed: bool,
    accept_thread: Option<JoinHandle<()>>,
}

impl HubServer {
    /// Returns a cloned handle to the underlying [`MicrokernelHub`] mutex (used by `owod`
    /// daemon housekeeping such as draining debug metrics into `owo-log.db`).
    #[must_use]
    pub fn hub_handle(&self) -> Arc<Mutex<MicrokernelHub>> {
        Arc::clone(&self.hub)
    }

    /// Binds a new `0600` `AF_UNIX` listener at `socket_path` and starts serving `hub`.
    pub fn bind(socket_path: &Path, hub: MicrokernelHub) -> Result<Self, CtlError> {
        let listener = CtlUnixListener::bind_with_policy(socket_path, PeerAuthPolicy::default())?;
        Self::start_with_listener(listener, hub)
    }

    /// Adopts a `launchd`-handed-off listening `AF_UNIX` FD via `CtlUnixListener::from_launchd_fd`
    /// so `owod.sock` is preserved on disk across graceful `hub.draining` handoffs.
    pub fn from_launchd_fd(
        fd: OwnedFd,
        socket_path: &Path,
        hub: MicrokernelHub,
    ) -> Result<Self, CtlError> {
        let listener = CtlUnixListener::from_launchd_fd_with_policy(
            fd,
            socket_path,
            PeerAuthPolicy::default(),
        )?;
        Self::start_with_listener(listener, hub)
    }

    /// Starts serving `hub` on an already-bound or already-adopted [`CtlUnixListener`].
    ///
    /// Useful in `main.rs` so `--launchd-fd` is adopted and verified BEFORE opening SQLite/kqueue
    /// descriptors (avoiding FD number aliasing if `--launchd-fd` was invalid).
    pub fn start_with_listener(
        listener: CtlUnixListener,
        mut hub: MicrokernelHub,
    ) -> Result<Self, CtlError> {
        listener.set_nonblocking(true)?;
        hub.enforce_live_pid_watch = true;
        let launchd_managed = listener.is_launchd_managed();
        let hub = Arc::new(Mutex::new(hub));
        let peers: Arc<Mutex<HashMap<String, Arc<PeerConnection>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let session_counter = Arc::new(AtomicU64::new(1));

        let hub_clone = Arc::clone(&hub);
        let peers_clone = Arc::clone(&peers);
        let shutdown_clone = Arc::clone(&shutdown);
        let counter_clone = Arc::clone(&session_counter);

        let accept_thread = thread::Builder::new()
            .name("owod-accept".to_owned())
            .spawn(move || {
                let mut workers: Vec<JoinHandle<()>> = Vec::new();
                while !shutdown_clone.load(Ordering::Acquire) {
                    // Reap completed peer threads so short-lived CLI/MCP sessions never leak handles.
                    workers.retain(|h| !h.is_finished());

                    let ready = wait_ready(
                        listener.as_raw_fd(),
                        PollInterest::Readable,
                        Duration::from_millis(25),
                    );
                    if let Ok(r) = ready {
                        if r.readable {
                            loop {
                                match listener.accept_verified() {
                                    Ok((stream, peer)) => {
                                        let seq = counter_clone.fetch_add(1, Ordering::AcqRel);
                                        let h = Arc::clone(&hub_clone);
                                        let p = Arc::clone(&peers_clone);
                                        let s = Arc::clone(&shutdown_clone);
                                        if let Ok(handle) = thread::Builder::new()
                                            .name(format!("owod-peer-{seq}"))
                                            .spawn(move || {
                                                handle_peer_connection(stream, peer, seq, h, p, s);
                                            })
                                        {
                                            workers.push(handle);
                                        }
                                    }
                                    Err(CtlError::Io { ref source, .. })
                                        if source.kind() == io::ErrorKind::WouldBlock =>
                                    {
                                        break;
                                    }
                                    Err(_) => break,
                                }
                            }
                        }
                    }

                    // Sweep timed-out forwarded RPC waiters and arm on-demand `2s` health probes.
                    let (now_mono_ms, peer_snapshot) = {
                        let now = hub_clone.lock().map_or(0, |g| g.now_mono_ms());
                        let list: Vec<Arc<PeerConnection>> = peers_clone
                            .lock()
                            .map(|m| m.values().cloned().collect())
                            .unwrap_or_default();
                        (now, list)
                    };
                    for peer_conn in peer_snapshot {
                        let expired = peer_conn.sweep_expired_waiters(now_mono_ms);
                        for waiter in expired {
                            let mut armed_probe = false;
                            if let Ok(mut guard) = hub_clone.lock() {
                                guard.registry_mut().record_call_error(
                                    &waiter.target_service_id,
                                    ErrorCode::Timeout,
                                    now_mono_ms,
                                );
                                armed_probe = guard
                                    .registry_mut()
                                    .begin_health_probe(&waiter.target_service_id, now_mono_ms)
                                    .is_ok();
                            }
                            if armed_probe {
                                let _ = peer_conn.write_envelope(&Envelope::Ping {
                                    ts_ms: now_unix_ms(),
                                });
                            }
                            let _ = waiter.caller_conn.finish_request_err(
                                waiter.caller_req_id,
                                ErrorObject::new(
                                    ErrorCode::Timeout,
                                    format!(
                                        "service.call to '{}' timed out",
                                        waiter.target_service_id
                                    ),
                                )
                                .with_retryable(true),
                            );
                        }
                    }

                    // Periodic maintenance: `EVFILT_PROC` exits, TTL sweep, `2s` hung eviction.
                    let evicted = {
                        hub_clone
                            .lock()
                            .ok()
                            .and_then(|mut g| g.run_maintenance(Duration::ZERO).ok())
                            .map(|r| r.evicted_services)
                            .unwrap_or_default()
                    };
                    for ev in evicted {
                        let conn = peers_clone
                            .lock()
                            .ok()
                            .and_then(|m| m.get(&ev.session_id).cloned());
                        if let Some(c) = conn {
                            c.fail_all_waiters(&ev.service_id, "evicted");
                        }
                    }

                    flush_hub_subscriptions(&hub_clone, &peers_clone);
                }
                for worker in workers {
                    let _ = worker.join();
                }
                drop(listener);
            })
            .map_err(|err| CtlError::io("spawn owod-accept thread", err))?;

        Ok(Self {
            hub,
            peers,
            shutdown,
            launchd_managed,
            accept_thread: Some(accept_thread),
        })
    }

    /// Returns `true` when adopting a `launchd` bound FD (preserving `owod.sock` on drop).
    #[must_use]
    pub const fn is_launchd_managed(&self) -> bool {
        self.launchd_managed
    }

    /// Broadcasts `hub.draining` to every connected peer and initiates graceful shutdown.
    ///
    /// Automatically chooses [`HubHandoffMode::LaunchdFd`] when `is_launchd_managed()` is true
    /// (leaving `owod.sock` intact on disk for the successor daemon) and
    /// [`HubHandoffMode::SelfBound`] otherwise.
    pub fn drain_and_stop(
        &mut self,
        target_version: String,
        reason: HubDrainingReason,
        deadline_ms: u64,
        reconnect_after_ms: u64,
    ) -> Result<HubDrainingParams, CtlError> {
        let mode = if self.launchd_managed {
            HubHandoffMode::LaunchdFd
        } else {
            HubHandoffMode::SelfBound
        };
        let params = {
            let mut guard = self.hub.lock().map_err(|_| CtlError::LockPoisoned)?;
            guard.initiate_drain(target_version, reason, deadline_ms, reconnect_after_ms, mode)?
        };
        let map = to_result_map(&params)?;
        let notify = Envelope::Notify {
            method: "hub.draining".to_owned(),
            seq: params.seq,
            ts_ms: Some(now_unix_ms()),
            params: map,
        };
        // Snapshot peer handles and drop `peers` lock before blocking socket writes.
        let active_peers: Vec<Arc<PeerConnection>> = self
            .peers
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();
        for peer in active_peers {
            let _ = peer.write_envelope(&notify);
        }
        self.stop();
        Ok(params)
    }

    /// Stops the accept loop and joins worker threads cleanly.
    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HubServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_peer_connection(
    stream: UnixStream,
    peer: VerifiedPeer,
    seq_num: u64,
    hub: Arc<Mutex<MicrokernelHub>>,
    peers: Arc<Mutex<HashMap<String, Arc<PeerConnection>>>>,
    shutdown: Arc<AtomicBool>,
) {
    // Enforce the normative 2s handshake & per-frame write/read deadlines (never slicing
    // partial frames at 100ms — idle polling uses `wait_ready` between frames instead).
    let _ = stream.set_read_timeout(Some(Duration::from_millis(HANDSHAKE_TIMEOUT_MS)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let session_id = format!("ses_{seq_num:016x}");
    let (server_cfg, snapshot, shared_seq) = {
        let Ok(guard) = hub.lock() else {
            return;
        };
        (
            guard.server_config().clone(),
            guard.hello_snapshot(),
            guard.shared_seq(),
        )
    };

    let mut session = CtlServerSession::new(stream, peer.clone()).with_shared_seq(shared_seq);
    let Ok(hello) = session.accept_hello(&server_cfg, session_id.clone(), snapshot) else {
        return;
    };

    // Enforce Red-Team Invariant #9 (`MAX_CONNS_PER_SERVICE`) on hello-claimed service IDs.
    if let Some(ref sid) = hello.client.service_id {
        let active_for_svc = peers
            .lock()
            .map(|m| {
                m.values()
                    .filter(|p| {
                        p.registered_service
                            .lock()
                            .ok()
                            .and_then(|g| g.clone())
                            .as_deref()
                            == Some(sid.as_str())
                    })
                    .count()
            })
            .unwrap_or(0);
        if ServiceRegistry::check_connection_quota(sid, active_for_svc).is_err() {
            return;
        }
    }

    let max_frame_bytes = session.max_frame_bytes();
    // Do NOT grant `ctx.service_id` write ownership from unverified `hello` alone;
    // `ctx.service_id` is populated only after `service.register` succeeds!
    let mut ctx = SessionContext {
        session_id: session_id.clone(),
        client_id: session.client_id().unwrap_or(&session_id).to_owned(),
        subscriber_id: seq_num,
        role: hello.role,
        service_id: None,
        owner: OwnerIdentity::from_peer(&peer),
        direct_local_socket: server_cfg.direct_local_socket,
        negotiated_features: session.negotiated_features().to_vec(),
        peer_code_signing: peer.code_signing.clone(),
        protocol_version: session.peer_protocol_version().map(str::to_owned),
        negotiated_protocol_version: session.negotiated_protocol_version().map(str::to_owned),
        protocol_compat: Some(session.protocol_compat()),
    };

    let (raw_stream, inflight) = session.into_parts();
    let Ok(writer_stream) = raw_stream.try_clone() else {
        return;
    };
    let mut reader_stream = raw_stream;

    let peer_conn = Arc::new(PeerConnection {
        subscriber_id: seq_num,
        writer: Mutex::new(writer_stream),
        notify_queue: Mutex::new(VecDeque::new()),
        notify_flush_mu: Mutex::new(()),
        max_frame_bytes,
        next_even_id: AtomicU64::new(2),
        pending: Mutex::new(PendingTable::default()),
        inflight: Mutex::new(inflight),
        forwarded_calls: Mutex::new(HashMap::new()),
        registered_service: Mutex::new(hello.client.service_id.clone()),
    });

    if let Ok(mut map) = peers.lock() {
        map.insert(session_id.clone(), Arc::clone(&peer_conn));
    }

    while !shutdown.load(Ordering::Acquire) {
        // Wait cleanly between frames using kqueue/poll so `shutdown` wakes promptly without
        // ever interrupting a mid-frame read.
        match wait_ready(
            reader_stream.as_raw_fd(),
            PollInterest::Readable,
            Duration::from_millis(100),
        ) {
            Ok(ready) if ready.readable || ready.hangup => {}
            Ok(_) => continue,
            Err(_) => break,
        }

        let live_frame = match read_live_wire_frame(&mut reader_stream, max_frame_bytes) {
            Ok(frame) => frame,
            Err(_) => break,
        };

        let raw_payload = match live_frame {
            LiveWireFrame::Inband(inband) => {
                handle_live_inband_frame(&ctx, inband, &hub, &peers);
                continue;
            }
            LiveWireFrame::Json(bytes) => bytes,
        };

        let Ok(borrowed) = decode_borrowed_raw_payload(&raw_payload) else {
            break;
        };

        match borrowed {
            BorrowedRawEnvelope::Ping { ts_ms } => {
                if peer_conn.write_envelope(&Envelope::Pong { ts_ms }).is_err() {
                    break;
                }
            }
            BorrowedRawEnvelope::Pong { .. } => {
                // Acknowledge any in-flight on-demand `2s` liveness probe for this service.
                if let Some(ref sid) = ctx.service_id {
                    if let Ok(mut guard) = hub.lock() {
                        let now = guard.now_mono_ms();
                        let _ = guard.registry_mut().ack_health_probe(
                            sid,
                            ctx.owner,
                            ServiceHealthStatus::Healthy,
                            None,
                            now,
                        );
                    }
                }
            }
            BorrowedRawEnvelope::ResOk { id, .. } | BorrowedRawEnvelope::ResErr { id, .. } => {
                if let Some(waiter) = peer_conn.take_waiter(id) {
                    match MicrokernelHub::rewrite_zero_parse_response(
                        &raw_payload,
                        waiter.caller_req_id,
                        waiter.caller_conn.max_frame_bytes,
                    ) {
                        Ok((frame, err_code)) => {
                            if let Ok(mut guard) = hub.lock() {
                                let now = guard.now_mono_ms();
                                match err_code {
                                    None => guard
                                        .registry_mut()
                                        .record_call_success(&waiter.target_service_id, now),
                                    Some(code) => guard.registry_mut().record_call_error(
                                        &waiter.target_service_id,
                                        code,
                                        now,
                                    ),
                                }
                            }
                            let _ = waiter
                                .caller_conn
                                .finish_request_raw(waiter.caller_req_id, &frame);
                        }
                        Err(err) => {
                            if let Ok(mut guard) = hub.lock() {
                                let now = guard.now_mono_ms();
                                guard.registry_mut().record_call_error(
                                    &waiter.target_service_id,
                                    err.error_code(),
                                    now,
                                );
                            }
                            let _ = waiter
                                .caller_conn
                                .finish_request_err(waiter.caller_req_id, err.to_error_object());
                        }
                    }
                }
            }
            BorrowedRawEnvelope::Notify {
                method,
                seq,
                ts_ms,
                params,
            } => {
                if method.as_ref() == METHOD_STREAM_CREDIT {
                    handle_live_stream_credit(&ctx, seq, ts_ms, params.get(), &hub, &peers);
                } else if method.as_ref() == METHOD_STREAM_CLOSE {
                    handle_live_stream_close(&ctx, seq, ts_ms, params.get(), &hub, &peers);
                } else if method.as_ref() == "rpc.cancel" {
                    if let Ok(parsed) = serde_json::from_str::<RpcCancelParams>(params.get()) {
                        let _ =
                            peer_conn.cancel_request(parsed.target_id, parsed.reason.as_deref());
                    }
                } else if let Ok(map) = serde_json::from_str::<Map<String, Value>>(params.get()) {
                    let ok = hub
                        .lock()
                        .ok()
                        .and_then(|mut g| g.dispatch_notify(&mut ctx, method.as_ref(), map).ok())
                        .is_some();
                    if ok {
                        flush_hub_subscriptions(&hub, &peers);
                    }
                }
            }
            BorrowedRawEnvelope::Req { id, method, params } => {
                if let Err(err) = peer_conn.track_incoming_request(id) {
                    if peer_conn
                        .write_envelope(&Envelope::ResErr {
                            id,
                            error: err.to_error_object(),
                        })
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                if method.as_ref() == "rpc.cancel" {
                    let cancel_outcome = serde_json::from_str::<RpcCancelParams>(params.get())
                        .map_err(|err| {
                            CtlError::InvalidParams(format!("invalid rpc.cancel params: {err}"))
                        })
                        .and_then(|parsed| {
                            peer_conn.cancel_request(parsed.target_id, parsed.reason.as_deref())
                        })
                        .and_then(|res| to_result_map(&res));
                    let write_res = match cancel_outcome {
                        Ok(res_map) => peer_conn.finish_request_ok(id, res_map),
                        Err(err) => peer_conn.finish_request_err(id, err.to_error_object()),
                    };
                    if write_res.is_err() {
                        break;
                    }
                } else if method.as_ref() == "service.call" {
                    handle_live_service_call(
                        &ctx,
                        id,
                        params,
                        max_frame_bytes,
                        &peer_conn,
                        &hub,
                        &peers,
                    );
                } else if method.as_ref() == "stream.open" {
                    handle_live_stream_open(&ctx, id, params.get(), &peer_conn, &hub, &peers);
                } else {
                    let parsed_map: Result<Map<String, Value>, CtlError> =
                        serde_json::from_str(params.get()).map_err(|err| {
                            CtlError::InvalidParams(format!("invalid params object: {err}"))
                        });
                    let write_res = match parsed_map {
                        Ok(map) => {
                            let res = hub.lock().map_err(|_| CtlError::LockPoisoned).and_then(
                                |mut g| g.dispatch_request(&mut ctx, method.as_ref(), map),
                            );
                            match res {
                                Ok(ok_map) => {
                                    if matches!(method.as_ref(), "service.register" | "register") {
                                        if let Ok(mut slot) = peer_conn.registered_service.lock() {
                                            *slot = ctx.service_id.clone();
                                        }
                                    }
                                    peer_conn.finish_request_ok(id, ok_map)
                                }
                                Err(err) => {
                                    peer_conn.finish_request_err(id, err.to_error_object())
                                }
                            }
                        }
                        Err(err) => peer_conn.finish_request_err(id, err.to_error_object()),
                    };
                    if write_res.is_err() {
                        break;
                    }
                    flush_hub_subscriptions(&hub, &peers);
                }
            }
            _ => break,
        }
    }

    if let Ok(mut map) = peers.lock() {
        map.remove(&session_id);
    }
    peer_conn.cleanup_forwarded_calls();
    peer_conn.fail_all_waiters(ctx.service_id.as_deref().unwrap_or("peer"), "disconnected");
    if let Ok(mut guard) = hub.lock() {
        let _ = guard.cleanup_session(&ctx);
    }
    flush_hub_subscriptions(&hub, &peers);
}

fn push_notify_delivery<T: Serialize>(
    out: &mut Vec<Envelope>,
    method: &str,
    seq: Option<u64>,
    payload: &T,
) {
    if let Ok(params) = to_result_map(payload) {
        out.push(Envelope::Notify {
            method: method.to_owned(),
            seq,
            ts_ms: Some(now_unix_ms()),
            params,
        });
    }
}

/// Drains queued `state.delta`, `event.emit`, and `log.record` items per subscriber and
/// pushes them over connected sockets with all hub/peer locks dropped before I/O.
fn flush_hub_subscriptions(
    hub: &Arc<Mutex<MicrokernelHub>>,
    peers: &Arc<Mutex<HashMap<String, Arc<PeerConnection>>>>,
) {
    let _metric = owo_ctl::metrics::span("owod", "hub.flush_subscriptions");
    let peer_snapshot: Vec<Arc<PeerConnection>> = peers
        .lock()
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    if peer_snapshot.is_empty() {
        return;
    }

    let mut ready_peers = Vec::new();
    if let Ok(mut guard) = hub.lock() {
        let hub_epoch = guard.hub_epoch();
        for peer in peer_snapshot {
            let sub_id = peer.subscriber_id;
            let mut batch = Vec::new();
            for item in guard.drain_state_watcher(sub_id) {
                match item {
                    StateDelivery::Delta(d) => {
                        push_notify_delivery(&mut batch, "state.delta", d.seq, &d);
                    }
                    StateDelivery::Lagged(l) => {
                        push_notify_delivery(&mut batch, "state.lagged", l.seq, &l);
                    }
                }
            }
            for item in guard.drain_event_subscriber(sub_id) {
                match item {
                    EventDelivery::Event(e) => {
                        push_notify_delivery(&mut batch, "event.emit", e.seq, &e);
                    }
                    EventDelivery::Lagged(l) => {
                        push_notify_delivery(&mut batch, "event.lagged", l.seq, &l);
                    }
                }
            }
            for item in guard.drain_log_subscriber(sub_id) {
                match item {
                    LogSubscriptionItem::Record(r) => {
                        push_notify_delivery(&mut batch, "log.record", Some(r.seq), &r);
                    }
                    LogSubscriptionItem::Lagged(l) => {
                        let mut lagged = l.to_wire_event_lagged();
                        lagged.hub_epoch = Some(hub_epoch);
                        lagged.seq = Some(l.last_missed_seq);
                        push_notify_delivery(&mut batch, "log.lagged", lagged.seq, &lagged);
                    }
                }
            }
            if peer.enqueue_notifies(batch) {
                ready_peers.push(peer);
            }
        }
    }

    for peer in ready_peers {
        peer.flush_notifies();
    }
}

/// Non-blocking single-pass `&RawValue` `service.call` forwarder: registers the waiter on the
/// target peer and writes the forwarded frame immediately without blocking the caller's reader.
fn handle_live_service_call(
    ctx: &SessionContext,
    caller_req_id: u64,
    params_raw: &RawValue,
    max_frame_bytes: usize,
    caller_conn: &Arc<PeerConnection>,
    hub: &Arc<Mutex<MicrokernelHub>>,
    peers: &Arc<Mutex<HashMap<String, Arc<PeerConnection>>>>,
) {
    let mut resolved_peer: Option<Arc<PeerConnection>> = None;
    let prep_result = {
        let Ok(mut guard) = hub.lock() else {
            let _ = caller_conn
                .finish_request_err(caller_req_id, CtlError::LockPoisoned.to_error_object());
            return;
        };
        let now_mono = guard.now_mono_ms();
        guard
            .prepare_zero_parse_service_call_from_params(
                ctx,
                caller_req_id,
                params_raw,
                max_frame_bytes,
                |routing| {
                    let target_peer = peers
                        .lock()
                        .ok()
                        .and_then(|map| map.get(&routing.target_session_id).cloned())
                        .ok_or_else(|| {
                            CtlError::stream(
                                ErrorCode::Unavailable,
                                format!(
                                    "target service '{}' peer connection is offline",
                                    routing.service_id
                                ),
                            )
                        })?;
                    let even_id = target_peer.alloc_even_id();
                    resolved_peer = Some(target_peer);
                    Ok(even_id)
                },
            )
            .and_then(|fwd| {
                resolved_peer
                    .take()
                    .map(|tp| (tp, fwd, now_mono))
                    .ok_or(CtlError::LockPoisoned)
            })
    };

    let (target_peer, forwarded, now_mono) = match prep_result {
        Ok(triple) => triple,
        Err(err) => {
            let _ = caller_conn.finish_request_err(caller_req_id, err.to_error_object());
            return;
        }
    };

    caller_conn.record_forwarded_call(
        caller_req_id,
        Arc::clone(&target_peer),
        forwarded.target_req_id,
    );

    let waiter = PendingForward {
        caller_conn: Arc::clone(caller_conn),
        caller_req_id,
        target_service_id: forwarded.routing.service_id.clone(),
        deadline_mono_ms: now_mono.saturating_add(forwarded.routing.effective_timeout_ms),
    };
    if let Err(err) = target_peer.insert_waiter(forwarded.target_req_id, waiter) {
        let _ = caller_conn.remove_forwarded_call(caller_req_id);
        if let Ok(mut guard) = hub.lock() {
            guard
                .registry_mut()
                .record_call_error(&forwarded.routing.service_id, err.error_code(), now_mono);
        }
        let _ = caller_conn.finish_request_err(caller_req_id, err.to_error_object());
        return;
    }

    if let Err(err) = target_peer.write_raw_bytes(&forwarded.wire_frame) {
        let _ = target_peer.take_waiter(forwarded.target_req_id);
        let _ = caller_conn.remove_forwarded_call(caller_req_id);
        if let Ok(mut guard) = hub.lock() {
            let now = guard.now_mono_ms();
            guard
                .registry_mut()
                .record_call_error(&forwarded.routing.service_id, err.error_code(), now);
        }
        let _ = caller_conn.finish_request_err(caller_req_id, err.to_error_object());
    }
}

fn write_res_and_handoff_fd(
    conn: &PeerConnection,
    req_id: u64,
    res_map: Map<String, Value>,
    stream_tag: &[u8; 4],
    fd: OwnedFd,
) -> Result<(), CtlError> {
    let mut w = conn.writer.lock().map_err(|_| CtlError::LockPoisoned)?;
    write_frame(
        &mut *w,
        &Envelope::ResOk {
            id: req_id,
            result: res_map,
        },
        conn.max_frame_bytes,
    )?;
    let _ = handoff_one_fd(w.as_raw_fd(), stream_tag, fd)?;
    Ok(())
}

fn notify_service_with_fd(
    target_conn: &PeerConnection,
    stream_id: u32,
    purpose: &str,
    fd_kind_str: &str,
    stream_tag: &[u8; 4],
    fd: OwnedFd,
) -> Result<(), CtlError> {
    let mut notify_params = Map::new();
    notify_params.insert("stream_id".into(), Value::from(stream_id));
    notify_params.insert("purpose".into(), Value::String(purpose.to_owned()));
    notify_params.insert("fd_kind".into(), Value::String(fd_kind_str.to_owned()));
    let mut w = target_conn
        .writer
        .lock()
        .map_err(|_| CtlError::LockPoisoned)?;
    write_frame(
        &mut *w,
        &Envelope::Notify {
            method: "stream.open".into(),
            seq: None,
            ts_ms: Some(now_unix_ms()),
            params: notify_params,
        },
        target_conn.max_frame_bytes,
    )?;
    let _ = handoff_one_fd(w.as_raw_fd(), stream_tag, fd)?;
    Ok(())
}

fn notify_service_inband(
    target_conn: &PeerConnection,
    stream_id: u32,
    purpose: &str,
) -> Result<(), CtlError> {
    let mut notify_params = Map::new();
    notify_params.insert("stream_id".into(), Value::from(stream_id));
    notify_params.insert("purpose".into(), Value::String(purpose.to_owned()));
    notify_params.insert(
        "transport".into(),
        Value::String(StreamTransport::Inband.as_str().to_owned()),
    );
    target_conn.write_envelope(&Envelope::Notify {
        method: "stream.open".into(),
        seq: None,
        ts_ms: Some(now_unix_ms()),
        params: notify_params,
    })
}

fn handle_live_inband_frame(
    ctx: &SessionContext,
    inband: InbandFrame,
    hub: &Arc<Mutex<MicrokernelHub>>,
    peers: &Arc<Mutex<HashMap<String, Arc<PeerConnection>>>>,
) {
    let target_session = hub.lock().ok().and_then(|guard| {
        guard
            .stream_broker
            .resolve_inband_peer(inband.stream_id, &ctx.session_id)
            .ok()
            .map(str::to_owned)
    });
    let Some(target_sid) = target_session else {
        return;
    };
    let target_peer = peers
        .lock()
        .ok()
        .and_then(|map| map.get(&target_sid).cloned());
    let Some(target_conn) = target_peer else {
        return;
    };
    if let Ok(encoded) = encode_inband_frame(
        inband.stream_id,
        &inband.payload,
        target_conn.max_frame_bytes,
    ) {
        let _ = target_conn.write_raw_bytes(&encoded);
    }
}

fn handle_live_stream_credit(
    ctx: &SessionContext,
    seq: Option<u64>,
    ts_ms: Option<u64>,
    raw_params: &str,
    hub: &Arc<Mutex<MicrokernelHub>>,
    peers: &Arc<Mutex<HashMap<String, Arc<PeerConnection>>>>,
) {
    let Ok(parsed) = serde_json::from_str::<StreamCreditParams>(raw_params) else {
        return;
    };
    let target_session = hub
        .lock()
        .ok()
        .and_then(|guard| guard.route_stream_credit(ctx, &parsed).ok());
    let Some(target_sid) = target_session else {
        return;
    };
    let target_peer = peers
        .lock()
        .ok()
        .and_then(|map| map.get(&target_sid).cloned());
    let Some(target_conn) = target_peer else {
        return;
    };
    if let Ok(params) = parsed.to_json_map() {
        let _ = target_conn.write_envelope(&Envelope::Notify {
            method: METHOD_STREAM_CREDIT.to_owned(),
            seq,
            ts_ms,
            params,
        });
    }
}

fn handle_live_stream_close(
    ctx: &SessionContext,
    seq: Option<u64>,
    ts_ms: Option<u64>,
    raw_params: &str,
    hub: &Arc<Mutex<MicrokernelHub>>,
    peers: &Arc<Mutex<HashMap<String, Arc<PeerConnection>>>>,
) {
    let Ok(parsed) = serde_json::from_str::<StreamCloseParams>(raw_params) else {
        return;
    };
    let target_session = hub
        .lock()
        .ok()
        .and_then(|mut guard| guard.route_stream_close(ctx, &parsed).ok())
        .flatten();
    let Some(target_sid) = target_session else {
        return;
    };
    let target_peer = peers
        .lock()
        .ok()
        .and_then(|map| map.get(&target_sid).cloned());
    let Some(target_conn) = target_peer else {
        return;
    };
    if let Ok(params) = parsed.to_json_map() {
        let _ = target_conn.write_envelope(&Envelope::Notify {
            method: METHOD_STREAM_CLOSE.to_owned(),
            seq,
            ts_ms,
            params,
        });
    }
}

fn handle_live_stream_open(
    ctx: &SessionContext,
    req_id: u64,
    raw_params: &str,
    caller_conn: &Arc<PeerConnection>,
    hub: &Arc<Mutex<MicrokernelHub>>,
    peers: &Arc<Mutex<HashMap<String, Arc<PeerConnection>>>>,
) {
    let params: StreamOpenParams = match serde_json::from_str(raw_params) {
        Ok(p) => p,
        Err(err) => {
            let _ = caller_conn.finish_request_err(
                req_id,
                CtlError::InvalidParams(format!("invalid stream.open params: {err}"))
                    .to_error_object(),
            );
            return;
        }
    };

    // Resolve target peer handle BEFORE allocating a stream slot so offline targets fail closed
    // without leaking descriptors or stream quotas, and drop `peers.lock()` before any socket I/O.
    let (brokered, target_conn) = {
        let Ok(mut guard) = hub.lock() else {
            let _ =
                caller_conn.finish_request_err(req_id, CtlError::LockPoisoned.to_error_object());
            return;
        };
        let target_session = guard
            .registry()
            .get(&params.service_id)
            .filter(|svc| svc.online)
            .map(|svc| svc.session_id.clone());
        let target_peer = target_session
            .as_deref()
            .and_then(|sid| peers.lock().ok().and_then(|m| m.get(sid).cloned()));
        let Some(tp) = target_peer else {
            let _ = caller_conn.finish_request_err(
                req_id,
                ErrorObject::new(
                    ErrorCode::Unavailable,
                    format!("target service '{}' is offline", params.service_id),
                )
                .with_retryable(true),
            );
            return;
        };
        match guard.open_stream(ctx, &params) {
            Ok(b) => (b, tp),
            Err(err) => {
                let _ = caller_conn.finish_request_err(req_id, err.to_error_object());
                return;
            }
        }
    };

    let stream_id = brokered.result.stream_id;
    let res_map = match to_result_map(&brokered.result) {
        Ok(m) => m,
        Err(err) => {
            if let Ok(mut guard) = hub.lock() {
                let _ = guard.stream_broker.close_stream(stream_id);
            }
            let _ = caller_conn.finish_request_err(req_id, err.to_error_object());
            return;
        }
    };

    let stream_tag = stream_id.to_be_bytes();
    let handoff_result: Result<(), CtlError> = match brokered.result.transport {
        StreamTransport::Inband => {
            if let Err(err) = notify_service_inband(&target_conn, stream_id, &params.purpose) {
                let _ = caller_conn.finish_request_err(req_id, err.to_error_object());
                Err(err)
            } else {
                caller_conn.finish_request_ok(req_id, res_map).map(|_| ())
            }
        }
        StreamTransport::Fd | StreamTransport::Shm => {
            if let Some((caller_fd, service_fd)) = brokered.socketpair {
                if let Err(err) = notify_service_with_fd(
                    &target_conn,
                    stream_id,
                    &params.purpose,
                    "socket",
                    &stream_tag,
                    service_fd,
                ) {
                    let _ = caller_conn.finish_request_err(req_id, err.to_error_object());
                    Err(err)
                } else {
                    caller_conn
                        .finish_request_ok_with_fd(req_id, res_map, &stream_tag, caller_fd)
                        .map(|_| ())
                }
            } else if let Some((_region, shm_fd)) = brokered.shm_handoff {
                match dup_fd_cloexec(shm_fd.as_raw_fd()).and_then(|service_shm_fd| {
                    notify_service_with_fd(
                        &target_conn,
                        stream_id,
                        &params.purpose,
                        "shm",
                        &stream_tag,
                        service_shm_fd,
                    )
                }) {
                    Ok(()) => caller_conn
                        .finish_request_ok_with_fd(req_id, res_map, &stream_tag, shm_fd)
                        .map(|_| ()),
                    Err(err) => {
                        let _ = caller_conn.finish_request_err(req_id, err.to_error_object());
                        Err(err)
                    }
                }
            } else {
                caller_conn.finish_request_ok(req_id, res_map).map(|_| ())
            }
        }
    };

    if handoff_result.is_err() {
        if let Ok(mut guard) = hub.lock() {
            let _ = guard.stream_broker.close_stream(stream_id);
        }
    }
}

enum LiveWireFrame {
    Json(Vec<u8>),
    Inband(InbandFrame),
}

/// Reads one multiplexed `u32 BE` length-prefixed wire frame (`Json` control or `bit 31` `Inband`),
/// preserving `FrameTooLarge` on legacy `0x7B` NDJSON crosstalk and failing closed on reserved
/// `bit 30` CBOR frames before allocating payload storage.
fn read_live_wire_frame<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<LiveWireFrame, CtlError> {
    let mut hdr = [0u8; 4];
    read_exact_with_timeout(reader, &mut hdr, "frame header")?;
    let header_word = u32::from_be_bytes(hdr);
    let cap = max_frame_bytes.min(MAX_FRAME_BYTES);
    let masked_len = (header_word & FRAME_LEN_MASK) as usize;
    if masked_len > cap {
        return Err(CtlError::FrameTooLarge {
            len: header_word as usize,
            max: cap,
        });
    }
    match parse_wire_header(header_word, cap)? {
        FrameHeaderKind::Json { payload_len } => {
            let mut payload = vec![0u8; payload_len];
            read_exact_with_timeout(reader, &mut payload, "frame payload")?;
            Ok(LiveWireFrame::Json(payload))
        }
        FrameHeaderKind::Inband { payload_len } => {
            let mut stream_id_buf = [0u8; INBAND_STREAM_ID_LEN];
            read_exact_with_timeout(reader, &mut stream_id_buf, "inband stream_id")?;
            let mut payload = vec![0u8; payload_len - INBAND_STREAM_ID_LEN];
            if !payload.is_empty() {
                read_exact_with_timeout(reader, &mut payload, "inband payload")?;
            }
            Ok(LiveWireFrame::Inband(InbandFrame {
                stream_id: u32::from_be_bytes(stream_id_buf),
                payload,
            }))
        }
    }
}

fn read_exact_with_timeout<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    what: &str,
) -> Result<(), CtlError> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(CtlError::InvalidFrame(format!(
                    "unexpected EOF reading {what}"
                )));
            }
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(CtlError::Timeout(format!("timeout reading {what}: {err}")));
            }
            Err(err) => return Err(CtlError::io(format!("read {what}"), err)),
        }
    }
    Ok(())
}

fn forbid_product_global_config(role: PeerRole, method: &str) -> Result<(), CtlError> {
    if role == PeerRole::Product {
        return Err(CtlError::stream(
            ErrorCode::Forbidden,
            format!("product role cannot invoke global '{method}'"),
        ));
    }
    Ok(())
}

fn config_outcome_to_map(outcome: ConfigWriteOutcome) -> Result<Map<String, Value>, CtlError> {
    let mut out = Map::new();
    out.insert("config_rev".into(), Value::from(outcome.config_rev));
    out.insert("batch_id".into(), Value::String(outcome.batch_id));
    out.insert(
        "changed_keys".into(),
        Value::Array(
            outcome
                .changed_keys
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    out.insert("no_op".into(), Value::Bool(outcome.no_op));
    out.insert("dry_run".into(), Value::Bool(outcome.dry_run));
    if let Some(origin) = outcome.origin_client_id {
        out.insert("origin_client_id".into(), Value::String(origin));
    }
    Ok(out)
}

fn parse_params<T: for<'de> Deserialize<'de>>(
    params: Map<String, Value>,
    method: &str,
) -> Result<T, CtlError> {
    serde_json::from_value(Value::Object(params))
        .map_err(|err| CtlError::InvalidParams(format!("invalid {method} params: {err}")))
}

fn to_result_map<T: Serialize>(value: &T) -> Result<Map<String, Value>, CtlError> {
    match serde_json::to_value(value) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(CtlError::InvalidFrame(
            "expected RPC result to serialize as JSON object".into(),
        )),
        Err(err) => Err(CtlError::InvalidFrame(format!(
            "failed to serialize RPC result: {err}"
        ))),
    }
}

fn config_err_to_ctl(err: ConfigStoreError) -> CtlError {
    CtlError::stream(err.error_code(), err.to_string())
}

fn log_err_to_ctl(err: LogStoreError) -> CtlError {
    CtlError::stream(err.error_code(), err.to_string())
}

fn generate_hub_epoch() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |d| u64::try_from(d.as_nanos()).unwrap_or(1));
    let pid = u64::from(std::process::id());
    (nanos ^ (pid.wrapping_mul(0x9E37_79B9_7F4A_7C15))).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use owo_ctl::{
        AbilityManifest, ClientIdentity, CtlClient, FEATURE_RPC_CANCEL, FEATURE_SCM_RIGHTS,
        HelloParams, MIN_PROTOCOL_VERSION, PROTOCOL_NAME, PROTOCOL_VERSION, PROTOCOL_VERSION_STR,
        read_frame,
    };

    fn test_tmp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/owohub-{}-{tag}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn hub_server_flushes_live_state_event_and_log_subscriptions()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = test_tmp_dir("live-fanout")?;
        let sock = dir.join("owod.sock");
        let hub = MicrokernelHub::open(HubConfig::in_dir(&dir))?;
        let mut server = HubServer::bind(&sock, hub)?;

        let mut subscriber =
            CtlClient::connect_with_policy(&sock, Duration::from_secs(2), &PeerAuthPolicy::default())?;
        let _ = subscriber.handshake(&HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Client,
            client: ClientIdentity {
                service_id: None,
                version: "2.0.0".to_owned(),
                pid: std::process::id().max(1),
                instance_id: "sub-test".to_owned(),
            },
            capabilities: vec!["state".into(), "events".into()],
            features: vec![FEATURE_RPC_CANCEL.into(), FEATURE_SCM_RIGHTS.into()],
            required_features: Vec::new(),
        })?;
        let _ = subscriber.call(
            "state.watch",
            to_result_map(&StateWatchParams {
                service_id: None,
                key: None,
                host_id: None,
                hub_epoch: None,
                since_seq: None,
            })?,
        )?;
        let _ = subscriber.call(
            "events.subscribe",
            to_result_map(&EventSubscribeParams {
                topics: vec!["hw.input.key".to_owned()],
                hub_epoch: None,
                since_seq: None,
                extra: Map::new(),
            })?,
        )?;
        let _ = subscriber.call("log.subscribe", Map::new())?;
        let mut sub_stream = subscriber.into_inner();
        sub_stream.set_read_timeout(Some(Duration::from_secs(2)))?;

        let mut producer =
            CtlClient::connect_with_policy(&sock, Duration::from_secs(2), &PeerAuthPolicy::default())?;
        let _ = producer.handshake(&HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Product,
            client: ClientIdentity {
                service_id: Some("hw".to_owned()),
                version: "2.0.0".to_owned(),
                pid: std::process::id().max(1),
                instance_id: "prod-test".to_owned(),
            },
            capabilities: vec!["state.publish".into(), "events.emit".into()],
            features: vec![FEATURE_RPC_CANCEL.into()],
            required_features: Vec::new(),
        })?;
        let mut abilities = AbilityManifest::default();
        abilities.events.push(owo_ctl::EventSpec {
            topic: "hw.input.key".to_owned(),
            description: "Hardware pad key".to_owned(),
            payload_schema: None,
            extra: Map::new(),
        });
        let reg = RegisterParams {
            service_id: "hw".to_owned(),
            version: "2.0.0".to_owned(),
            pid: std::process::id().max(1),
            host_id: None,
            capabilities: vec!["state.publish".into(), "events.emit".into()],
            abilities,
            extra: Map::new(),
        };
        let _ = producer.call("service.register", to_result_map(&reg)?)?;

        let mut state_payload = Map::new();
        state_payload.insert("active".into(), Value::Bool(true));
        let _ = producer.call(
            "state.publish",
            to_result_map(&StatePublishParams {
                service_id: "hw".to_owned(),
                key: "hw.display_active".to_owned(),
                summary_state: Some(owo_ctl::SummaryState::Idle),
                payload: state_payload,
                host_id: None,
            })?,
        )?;

        let mut key_payload = Map::new();
        key_payload.insert("key_id".into(), Value::String("k1".into()));
        key_payload.insert("pressed".into(), Value::Bool(true));
        let _ = producer.call(
            "events.emit",
            to_result_map(&EventEmitParams {
                topic: "hw.input.key".to_owned(),
                source_service: "hw".to_owned(),
                payload: key_payload,
                hub_epoch: None,
                seq: None,
                origin_host: None,
                hop_count: None,
            })?,
        )?;

        let mut log_params = Map::new();
        log_params.insert("service".into(), Value::String("macros".into()));
        log_params.insert("kind".into(), Value::String("event".into()));
        log_params.insert("message".into(), Value::String("macro.fired".into()));
        let mut log_payload = Map::new();
        log_payload.insert("event".into(), Value::String("macro.fired".into()));
        log_params.insert("payload".into(), Value::Object(log_payload));
        let _ = producer.call("log.emit", log_params)?;

        let mut got_methods = Vec::new();
        for _ in 0..3 {
            let env = read_frame(&mut sub_stream, MAX_FRAME_BYTES)?;
            if let Envelope::Notify { method, .. } = env {
                got_methods.push(method);
            }
        }
        assert!(got_methods.contains(&"state.delta".to_owned()), "got: {got_methods:?}");
        assert!(got_methods.contains(&"event.emit".to_owned()), "got: {got_methods:?}");
        assert!(got_methods.contains(&"log.record".to_owned()), "got: {got_methods:?}");

        drop(producer);
        drop(sub_stream);
        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn debug_metric_sample_persists_into_owo_log_db_and_queries_via_fts5()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = test_tmp_dir("debug-metric-log")?;
        let mut hub = MicrokernelHub::open(HubConfig::in_dir(&dir))?;
        let mut cli_ctx = SessionContext {
            session_id: "sess-metric".into(),
            client_id: "cli-metric".into(),
            subscriber_id: 1,
            role: PeerRole::Client,
            service_id: None,
            owner: OwnerIdentity::new(std::process::id() as i32, 1),
            direct_local_socket: true,
            negotiated_features: Vec::new(),
            peer_code_signing: None,
            protocol_version: None,
            negotiated_protocol_version: None,
            protocol_compat: None,
        };
        let sample = owo_ctl::MetricSample {
            service: "owod".into(),
            name: "rpc.dispatch".into(),
            value: owo_ctl::MetricValue::TimingUs { duration_us: 137 },
            ts_mono_ns: 99_000,
            fields: owo_ctl::metrics::field("method", "service.list"),
        };
        let _seq = hub.record_metric_to_log_store(&sample)?;

        let mut query = Map::new();
        query.insert("fts_query".into(), Value::String("rpc".into()));
        let res = hub.dispatch_request(&mut cli_ctx, "log.query", query)?;
        let records = res
            .get("records")
            .and_then(Value::as_array)
            .ok_or("missing log.query records")?;
        assert!(
            records.iter().any(|r| {
                r.get("message").and_then(Value::as_str) == Some("metric.rpc.dispatch")
                    && r.get("payload")
                        .and_then(|p| p.get("duration_us"))
                        .and_then(Value::as_u64)
                        == Some(137)
            }),
            "expected metric.rpc.dispatch with duration_us=137 in owo-log.db, got: {records:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
