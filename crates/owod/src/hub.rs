//! Frozen 5-primitive `owod` microkernel hub (`service.*`, `config.*`, `state.*`/`events.*`,
//! `log.*`, `stream.open`), zero-parse `&RawValue` forwarding, `kqueue` `EVFILT_PROC` cleanup,
//! `2s` on-demand hung-daemon eviction, and `hub.draining` graceful `launchd` handoff.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use owo_ctl::{
    APP_NAP_PING_INTERVAL_MS, AbilitiesGetParams, BorrowedRawEnvelope, Clock, ComponentListParams,
    ConfigSetEntry, ConfigSetParams, CtlError, CtlServerSession, CtlUnixListener, Envelope,
    ErrorCode, ErrorObject, EventEmitParams, EventSubscribeParams, FEATURE_SCM_RIGHTS,
    HealthReportParams, HelloSnapshot, HubDrainingParams, HubDrainingReason, HubHandoffMode,
    MAX_FRAME_BYTES, PeerAuthPolicy, PeerCodeSigningIdentity, PeerRole, PollInterest,
    ProtocolCompat, RegisterParams, RpcCancelParams, ServerConfig, StateDeltaParams,
    StateGetParams, StatePublishParams, StateWatchParams, StreamOpenParams, StreamTransport,
    ThemePreset, UptimeClock, VerifiedPeer, decode_borrowed_raw_payload, encode_borrowed_raw_frame,
    encode_frame, parse_wire_header, read_frame, validate_frame_len, wait_ready, write_frame,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::config_store::{
    ConfigHistoryFilter, ConfigStore, ConfigStoreError, ConfigWriteRequest,
};
use crate::log_store::{
    LogEmitInput, LogQueryFilter, LogStore, LogStoreConfig, LogStoreError, LogSubscribeFilter,
    LogSubscription,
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
    BrokeredStream, StreamBroker, StreamPeerContext, handoff_one_fd,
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
    /// Constructs a [`HubConfig`] rooted at `root_dir` (`owo.db`, `owo-log.db`, `shm/`, `components/`).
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
/// without parsing `arguments`.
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

/// Single-pass zero-copy borrowed `service.call` envelope deserialized directly from wire bytes
/// so `arguments: &'a RawValue` is scanned strictly once (never parsed into `serde_json::Value`).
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
    stream_broker: StreamBroker,
    proc_watcher: ProcExitWatcher,
    draining: Option<HubDrainingParams>,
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
        config: HubConfig,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<Self, CtlError> {
        let boot_started_ms = clock.now_ms();
        let hub_epoch = config.server.hub_epoch.max(1);
        let shared_seq = Arc::new(AtomicU64::new(1));

        let config_store =
            ConfigStore::open(&config.owo_db_path).map_err(config_err_to_ctl)?;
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
            stream_broker,
            proc_watcher,
            draining: None,
        })
    }

    /// Returns the hub's [`ServerConfig`].
    #[must_use]
    pub const fn server_config(&self) -> &ServerConfig {
        &self.config.server
    }

    /// Returns the hub's authoritative `hub_epoch`.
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

    /// Returns `true` after `initiate_drain` has been called.
    #[must_use]
    pub const fn is_draining(&self) -> bool {
        self.draining.is_some()
    }

    /// Returns the active [`HubDrainingParams`] if draining.
    #[must_use]
    pub const fn draining_params(&self) -> Option<&HubDrainingParams> {
        self.draining.as_ref()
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

    /// Mutable access to [`StateTable`].
    pub fn state_table_mut(&mut self) -> &mut StateTable {
        &mut self.state_table
    }

    /// Immutable access to [`EventBus`].
    #[must_use]
    pub const fn event_bus(&self) -> &EventBus {
        &self.event_bus
    }

    /// Mutable access to [`EventBus`].
    pub fn event_bus_mut(&mut self) -> &mut EventBus {
        &mut self.event_bus
    }

    /// Immutable access to [`StreamBroker`].
    #[must_use]
    pub const fn stream_broker(&self) -> &StreamBroker {
        &self.stream_broker
    }

    /// Mutable access to [`StreamBroker`].
    pub fn stream_broker_mut(&mut self) -> &mut StreamBroker {
        &mut self.stream_broker
    }

    /// Immutable access to [`ConfigStore`].
    #[must_use]
    pub const fn config_store(&self) -> &ConfigStore {
        &self.config_store
    }

    /// Immutable access to [`LogStore`].
    #[must_use]
    pub const fn log_store(&self) -> &LogStore {
        &self.log_store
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
    pub fn run_maintenance(&mut self, proc_poll_timeout: Duration) -> Result<MaintenanceReport, CtlError> {
        let now_mono_ms = self.clock.now_ms();
        let now_unix_ms = current_unix_ms();
        let mut report = MaintenanceReport::default();

        // 1. Kernel `EVFILT_PROC` `NOTE_EXIT` cleanup.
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
        let expired = self.state_table.sweep_expired(now_mono_ms, now_unix_ms);
        report
            .removed_state_deltas
            .extend(expired.removed_state_deltas);
        report.released_leases = report
            .released_leases
            .saturating_add(expired.released_leases);

        // 3. `2s` on-demand hung-daemon eviction.
        let hung = self.registry.evict_hung_services(now_mono_ms);
        for ev in hung {
            let cleanup = self.state_table.cleanup_owner(ev.owner, now_unix_ms);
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
        let now_unix_ms = current_unix_ms();
        let evicted_services = self.registry.handle_owner_exit(owner, now_mono_ms);
        let CleanupSummary {
            removed_state_deltas,
            released_leases,
        } = self.state_table.cleanup_owner(owner, now_unix_ms);
        let released_streams = self.stream_broker.cleanup_owner(owner);
        MaintenanceReport {
            exited_owners: vec![owner],
            evicted_services,
            removed_state_deltas,
            released_leases,
            released_streams,
        }
    }

    /// Cleans up subscriptions, services, and stream slots when a control session disconnects.
    pub fn cleanup_session(&mut self, ctx: &SessionContext) -> MaintenanceReport {
        let now_mono_ms = self.clock.now_ms();
        let now_unix_ms = current_unix_ms();
        self.state_table.unwatch(ctx.subscriber_id);
        self.event_bus.remove_subscriber(ctx.subscriber_id);
        let evicted_services = self.registry.unregister_session(
            &ctx.session_id,
            now_mono_ms,
            EvictionReason::PeerDisconnected,
        );
        let mut removed_state_deltas = Vec::new();
        let mut released_leases = 0usize;
        if !evicted_services.is_empty() {
            let summary = self.state_table.cleanup_owner(ctx.owner, now_unix_ms);
            removed_state_deltas = summary.removed_state_deltas;
            released_leases = summary.released_leases;
        }
        let released_streams = self.stream_broker.cleanup_session(&ctx.session_id);
        MaintenanceReport {
            exited_owners: Vec::new(),
            evicted_services,
            removed_state_deltas,
            released_leases,
            released_streams,
        }
    }

    /// Transitions the hub into graceful drain (`hub.draining`) for `launchd` bound-FD handoff
    /// or socket rebind, stamping authoritative `hub_epoch` and monotonic `seq`.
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
    /// Decodes ONLY the outer envelope and routing fields via `decode_borrowed_raw_payload`,
    /// validates `call_stack` cycles (`CycleDetected`), deadlines, and circuit breakers, and
    /// produces a pre-framed `u32 BE` wire packet embedding the untouched `&RawValue` `arguments`.
    pub fn prepare_zero_parse_service_call(
        &mut self,
        ctx: &SessionContext,
        raw_json_payload: &[u8],
        target_req_id: u64,
        max_frame_bytes: usize,
    ) -> Result<ForwardedRawCall, CtlError> {
        self.prepare_zero_parse_service_call_with_id(
            ctx,
            raw_json_payload,
            max_frame_bytes,
            |_| Ok(target_req_id),
        )
    }

    fn prepare_zero_parse_service_call_with_id<F>(
        &mut self,
        ctx: &SessionContext,
        raw_json_payload: &[u8],
        max_frame_bytes: usize,
        alloc_target_req_id: F,
    ) -> Result<ForwardedRawCall, CtlError>
    where
        F: FnOnce(&ValidatedCall) -> Result<u64, CtlError>,
    {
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

        let caller_req_id = wire.id;
        let header = wire.params;
        let call_stack_owned: Vec<String> =
            header.call_stack.iter().map(|s| s.as_ref().to_owned()).collect();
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
            current_unix_ms(),
            self.clock.now_ms(),
        )?;
        let target_req_id = alloc_target_req_id(&routing)?;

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
        let mut wire_frame = Vec::with_capacity(raw_json_payload.len().saturating_add(96));
        wire_frame.extend_from_slice(&[0u8; 4]);
        serde_json::to_writer(&mut wire_frame, &forwarded).map_err(|err| {
            CtlError::InvalidFrame(format!("failed to serialize forwarded service.call: {err}"))
        })?;
        let payload_len = wire_frame.len().saturating_sub(4);
        let cap = max_frame_bytes.min(MAX_FRAME_BYTES);
        if payload_len > cap {
            return Err(CtlError::FrameTooLarge {
                len: payload_len,
                max: cap,
            });
        }
        let len_u32 = u32::try_from(payload_len).map_err(|_| CtlError::FrameTooLarge {
            len: payload_len,
            max: cap,
        })?;
        wire_frame[..4].copy_from_slice(&len_u32.to_be_bytes());

        Ok(ForwardedRawCall {
            routing,
            caller_req_id,
            target_req_id,
            wire_frame,
        })
    }

    /// Zero-parse `&RawValue` response correlation rewriter: swaps ONLY the outer `id` back to
    /// `caller_req_id` without deserializing `result` or `error`.
    pub fn rewrite_zero_parse_response(
        raw_response_payload: &[u8],
        caller_req_id: u64,
        max_frame_bytes: usize,
    ) -> Result<(Vec<u8>, bool /* is_ok */), CtlError> {
        let env = decode_borrowed_raw_payload(raw_response_payload)?;
        let (rewritten, is_ok) = match env {
            BorrowedRawEnvelope::ResOk { result, .. } => (
                BorrowedRawEnvelope::ResOk {
                    id: caller_req_id,
                    result,
                },
                true,
            ),
            BorrowedRawEnvelope::ResErr { error, .. } => (
                BorrowedRawEnvelope::ResErr {
                    id: caller_req_id,
                    error,
                },
                false,
            ),
            _ => {
                return Err(CtlError::InvalidFrame(
                    "zero-parse response rewriter expects ResOk or ResErr".into(),
                ));
            }
        };
        let frame = encode_borrowed_raw_frame(&rewritten, max_frame_bytes)?;
        Ok((frame, is_ok))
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
        if self.draining.is_some()
            && !matches!(method, "service.health" | "health.get")
        {
            return Err(CtlError::stream(
                ErrorCode::Unavailable,
                "hub is draining for graceful handoff; reconnect after backoff",
            ));
        }

        match method {
            // 1. `service.*` primitive family
            "service.register" | "register" => {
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
                ctx.service_id = Some(parsed.service_id);
                let _ = self.proc_watcher.watch(ctx.owner)?;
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
                let fields: Vec<_> = self.config_store.schema().fields().values().cloned().collect();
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
                let actor_id = ctx
                    .service_id
                    .clone()
                    .unwrap_or_else(|| ctx.client_id.clone());
                let origin_client_id = parsed
                    .client_id
                    .or_else(|| Some(ctx.client_id.clone()));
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

                if let Some(ref notif) = outcome.notification {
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
                        ev_payload.insert(
                            "origin_client_id".into(),
                            Value::String(origin.clone()),
                        );
                    }
                    let _ = self.event_bus.emit(
                        None,
                        EventEmitParams {
                            topic: "config.changed".into(),
                            source_service: "owod".into(),
                            payload: ev_payload,
                            hub_epoch: None,
                            seq: None,
                            origin_host: None,
                            hop_count: None,
                        },
                    );
                }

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
                Ok(out)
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
                let mut out = Map::new();
                out.insert("config_rev".into(), Value::from(outcome.config_rev));
                out.insert("batch_id".into(), Value::String(outcome.batch_id));
                Ok(out)
            }
            "config.rollback" => {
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
                let mut out = Map::new();
                out.insert("config_rev".into(), Value::from(outcome.config_rev));
                out.insert("batch_id".into(), Value::String(outcome.batch_id));
                Ok(out)
            }

            // 3. `state.*` / `events.*` primitive family
            "state.publish" => {
                let parsed: StatePublishWireParams = parse_params(params, method)?;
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
                    Some(ctx.client_id.clone()),
                    wire,
                    parsed.ttl_ms,
                    current_unix_ms(),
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
                    &parsed.namespace,
                    &parsed.key,
                    ctx.owner,
                    parsed.tier,
                    parsed.ttl_ms,
                    self.clock.now_ms(),
                )?;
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
                let stamped = self
                    .event_bus
                    .emit(ctx.service_id.as_deref(), parsed)?;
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
                // Ensure freshly emitted records are visible to immediate `log.query` callers.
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
                let filter: LogSubscribeFilter = parse_params(params, method)?;
                let _sub = self.log_store.subscribe(filter).map_err(log_err_to_ctl)?;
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

    /// Dispatches one-way `notify` frames (`log.emit`, `state.publish`, `events.emit`).
    pub fn dispatch_notify(
        &mut self,
        ctx: &mut SessionContext,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<(), CtlError> {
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
            other => Err(CtlError::stream(
                ErrorCode::MethodNotFound,
                format!("notify method '{other}' is not supported by owod"),
            )),
        }
    }

    /// Brokers a `stream.open` request and returns the negotiated result plus any ephemeral
    /// OS FDs (`socketpair` or `shm`) ready for immediate 1-FD `SCM_RIGHTS` handoff + drop.
    pub fn open_stream(
        &mut self,
        ctx: &SessionContext,
        params: &StreamOpenParams,
    ) -> Result<BrokeredStream, CtlError> {
        let stream_ctx = ctx.as_stream_ctx(&self.config.server);
        self.stream_broker
            .open_stream(&stream_ctx, params, self.config.shm_dir.as_deref())
    }

    /// Creates a live [`LogSubscription`] handle for `log.subscribe` streaming.
    pub fn subscribe_logs(
        &self,
        filter: LogSubscribeFilter,
    ) -> Result<LogSubscription, CtlError> {
        self.log_store.subscribe(filter).map_err(log_err_to_ctl)
    }

    /// Drains queued `StateTable` deltas for `subscriber_id`.
    pub fn drain_state_watcher(&mut self, subscriber_id: u64) -> Vec<StateDelivery> {
        self.state_table.drain_watcher(subscriber_id)
    }

    /// Drains queued `EventBus` notifications for `subscriber_id`.
    pub fn drain_event_subscriber(&mut self, subscriber_id: u64) -> Vec<EventDelivery> {
        self.event_bus.drain_subscriber(subscriber_id)
    }
}

type ForwardWaiter = mpsc::SyncSender<Result<Vec<u8>, ErrorObject>>;

/// Active peer transport registry used by [`HubServer`] to route live `service.call`,
/// `stream.open` 1-FD `SCM_RIGHTS` handoffs, and `hub.draining` broadcasts.
struct PeerConnection {
    writer: Mutex<UnixStream>,
    max_frame_bytes: usize,
    next_even_id: AtomicU64,
    pending_forwards: Mutex<HashMap<u64, ForwardWaiter>>,
}

impl PeerConnection {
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

    fn fail_all_waiters(&self, service_id: &str, reason: &str) {
        if let Ok(mut pending) = self.pending_forwards.lock() {
            for (_id, tx) in pending.drain() {
                let err = ErrorObject::new(
                    ErrorCode::Unavailable,
                    format!("service '{service_id}' became unavailable ({reason})"),
                )
                .with_retryable(true);
                let _ = tx.send(Err(err));
            }
        }
    }
}

/// Live `AF_UNIX` microkernel daemon server supporting both direct bind and `launchd`
/// bound-FD adoption (`CtlUnixListener::from_launchd_fd`) with graceful `hub.draining` handoff.
pub struct HubServer {
    hub: Arc<Mutex<MicrokernelHub>>,
    peers: Arc<Mutex<HashMap<String, Arc<PeerConnection>>>>,
    shutdown: Arc<AtomicBool>,
    launchd_managed: bool,
    socket_path: PathBuf,
    accept_thread: Option<JoinHandle<()>>,
}

impl HubServer {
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
        let listener =
            CtlUnixListener::from_launchd_fd_with_policy(fd, socket_path, PeerAuthPolicy::default())?;
        Self::start_with_listener(listener, hub)
    }

    fn start_with_listener(listener: CtlUnixListener, hub: MicrokernelHub) -> Result<Self, CtlError> {
        listener.set_nonblocking(true)?;
        let launchd_managed = listener.is_launchd_managed();
        let socket_path = listener.path().to_path_buf();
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

                    // Periodic maintenance: `EVFILT_PROC` exits, TTL sweep, `2s` hung eviction.
                    if let Ok(mut guard) = hub_clone.lock() {
                        if let Ok(report) = guard.run_maintenance(Duration::ZERO) {
                            for ev in report.evicted_services {
                                if let Ok(peer_map) = peers_clone.lock() {
                                    if let Some(conn) = peer_map.get(&ev.session_id) {
                                        conn.fail_all_waiters(&ev.service_id, "evicted");
                                    }
                                }
                            }
                        }
                    }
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
            socket_path,
            accept_thread: Some(accept_thread),
        })
    }

    /// Returns `true` when adopting a `launchd` bound FD (preserving `owod.sock` on drop).
    #[must_use]
    pub const fn is_launchd_managed(&self) -> bool {
        self.launchd_managed
    }

    /// Returns the listening socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Returns shared handle to the underlying [`MicrokernelHub`].
    #[must_use]
    pub fn hub(&self) -> Arc<Mutex<MicrokernelHub>> {
        Arc::clone(&self.hub)
    }

    /// Broadcasts `hub.draining` to every connected peer and initiates graceful shutdown.
    ///
    /// Automatically chooses [`HubHandoffMode::LaunchdFd`] when `is_launchd_managed()` is true
    /// (leaving `owod.sock` intact on disk for the successor daemon) and
    /// [`HubHandoffMode::SocketRebind`] otherwise.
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
            ts_ms: Some(current_unix_ms()),
            params: map,
        };
        if let Ok(peer_map) = self.peers.lock() {
            for peer in peer_map.values() {
                let _ = peer.write_envelope(&notify);
            }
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
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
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

    let max_frame_bytes = session.max_frame_bytes();
    let mut ctx = SessionContext {
        session_id: session_id.clone(),
        client_id: session
            .client_id()
            .unwrap_or(&session_id)
            .to_owned(),
        subscriber_id: seq_num,
        role: hello.role,
        service_id: hello.client.service_id.clone(),
        owner: OwnerIdentity::from_peer(&peer),
        direct_local_socket: server_cfg.direct_local_socket,
        negotiated_features: session.negotiated_features().to_vec(),
        peer_code_signing: peer.code_signing.clone(),
        protocol_version: session.peer_protocol_version().map(str::to_owned),
        negotiated_protocol_version: session.negotiated_protocol_version().map(str::to_owned),
        protocol_compat: Some(session.protocol_compat()),
    };

    let raw_stream = session.into_inner();
    let Ok(writer_stream) = raw_stream.try_clone() else {
        return;
    };
    let mut reader_stream = raw_stream;

    let peer_conn = Arc::new(PeerConnection {
        writer: Mutex::new(writer_stream),
        max_frame_bytes,
        next_even_id: AtomicU64::new(2),
        pending_forwards: Mutex::new(HashMap::new()),
    });

    if let Ok(mut map) = peers.lock() {
        map.insert(session_id.clone(), Arc::clone(&peer_conn));
    }

    while !shutdown.load(Ordering::Acquire) {
        let raw_payload = match read_raw_json_payload(&mut reader_stream, max_frame_bytes) {
            Ok(bytes) => bytes,
            Err(CtlError::Timeout(_)) => continue,
            Err(_) => break,
        };

        let Ok(borrowed) = decode_borrowed_raw_payload(&raw_payload) else {
            break;
        };

        match borrowed {
            BorrowedRawEnvelope::Ping { ts_ms } => {
                let _ = peer_conn.write_envelope(&Envelope::Pong { ts_ms });
            }
            BorrowedRawEnvelope::Pong { .. } => {}
            BorrowedRawEnvelope::ResOk { id, .. } | BorrowedRawEnvelope::ResErr { id, .. } => {
                if let Ok(mut pending) = peer_conn.pending_forwards.lock() {
                    if let Some(tx) = pending.remove(&id) {
                        let _ = tx.send(Ok(raw_payload));
                    }
                }
            }
            BorrowedRawEnvelope::Notify { method, params, .. } => {
                if let Ok(map) = serde_json::from_str::<Map<String, Value>>(params.get()) {
                    if let Ok(mut guard) = hub.lock() {
                        let _ = guard.dispatch_notify(&mut ctx, method.as_ref(), map);
                    }
                }
            }
            BorrowedRawEnvelope::Req { id, method, params } => {
                if method.as_ref() == "service.call" {
                    handle_live_service_call(
                        &ctx,
                        id,
                        &raw_payload,
                        max_frame_bytes,
                        &peer_conn,
                        &hub,
                        &peers,
                    );
                } else if method.as_ref() == "stream.open" {
                    handle_live_stream_open(
                        &ctx,
                        id,
                        params.get(),
                        &peer_conn,
                        &hub,
                        &peers,
                    );
                } else {
                    let parsed_map: Result<Map<String, Value>, CtlError> =
                        serde_json::from_str(params.get()).map_err(|err| {
                            CtlError::InvalidParams(format!("invalid params object: {err}"))
                        });
                    let reply = match parsed_map {
                        Ok(map) => {
                            let res = hub
                                .lock()
                                .map_err(|_| CtlError::LockPoisoned)
                                .and_then(|mut g| g.dispatch_request(&mut ctx, method.as_ref(), map));
                            match res {
                                Ok(ok_map) => Envelope::ResOk { id, result: ok_map },
                                Err(err) => Envelope::ResErr {
                                    id,
                                    error: err.to_error_object(),
                                },
                            }
                        }
                        Err(err) => Envelope::ResErr {
                            id,
                            error: err.to_error_object(),
                        },
                    };
                    if peer_conn.write_envelope(&reply).is_err() {
                        break;
                    }
                }
            }
            _ => break,
        }
    }

    if let Ok(mut map) = peers.lock() {
        map.remove(&session_id);
    }
    peer_conn.fail_all_waiters(ctx.service_id.as_deref().unwrap_or("peer"), "disconnected");
    if let Ok(mut guard) = hub.lock() {
        let _ = guard.cleanup_session(&ctx);
    }
}

fn handle_live_service_call(
    ctx: &SessionContext,
    caller_req_id: u64,
    raw_payload: &[u8],
    max_frame_bytes: usize,
    caller_conn: &Arc<PeerConnection>,
    hub: &Arc<Mutex<MicrokernelHub>>,
    peers: &Arc<Mutex<HashMap<String, Arc<PeerConnection>>>>,
) {
    let mut resolved_peer: Option<Arc<PeerConnection>> = None;
    let target_peer_and_call = {
        let Ok(mut guard) = hub.lock() else {
            let _ = caller_conn.write_envelope(&Envelope::ResErr {
                id: caller_req_id,
                error: CtlError::LockPoisoned.to_error_object(),
            });
            return;
        };
        guard
            .prepare_zero_parse_service_call_with_id(
                ctx,
                raw_payload,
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
                    .map(|tp| (tp, fwd))
                    .ok_or(CtlError::LockPoisoned)
            })
    };

    let (target_peer, forwarded) = match target_peer_and_call {
        Ok(pair) => pair,
        Err(err) => {
            let _ = caller_conn.write_envelope(&Envelope::ResErr {
                id: caller_req_id,
                error: err.to_error_object(),
            });
            return;
        }
    };

    let (tx, rx) = mpsc::sync_channel(1);
    if let Ok(mut pending) = target_peer.pending_forwards.lock() {
        pending.insert(forwarded.target_req_id, tx);
    }

    if let Err(err) = target_peer.write_raw_bytes(&forwarded.wire_frame) {
        if let Ok(mut pending) = target_peer.pending_forwards.lock() {
            pending.remove(&forwarded.target_req_id);
        }
        if let Ok(mut guard) = hub.lock() {
            let now = guard.now_mono_ms();
            guard
                .registry_mut()
                .record_call_error(&forwarded.routing.service_id, err.error_code(), now);
        }
        let _ = caller_conn.write_envelope(&Envelope::ResErr {
            id: caller_req_id,
            error: err.to_error_object(),
        });
        return;
    }

    let timeout = Duration::from_millis(forwarded.routing.effective_timeout_ms);
    match rx.recv_timeout(timeout) {
        Ok(Ok(raw_resp)) => {
            match MicrokernelHub::rewrite_zero_parse_response(
                &raw_resp,
                caller_req_id,
                max_frame_bytes,
            ) {
                Ok((frame, is_ok)) => {
                    if let Ok(mut guard) = hub.lock() {
                        let now = guard.now_mono_ms();
                        if is_ok {
                            guard
                                .registry_mut()
                                .record_call_success(&forwarded.routing.service_id, now);
                        }
                    }
                    let _ = caller_conn.write_raw_bytes(&frame);
                }
                Err(err) => {
                    let _ = caller_conn.write_envelope(&Envelope::ResErr {
                        id: caller_req_id,
                        error: err.to_error_object(),
                    });
                }
            }
        }
        Ok(Err(err_obj)) => {
            let _ = caller_conn.write_envelope(&Envelope::ResErr {
                id: caller_req_id,
                error: err_obj,
            });
        }
        Err(_) => {
            if let Ok(mut pending) = target_peer.pending_forwards.lock() {
                pending.remove(&forwarded.target_req_id);
            }
            if let Ok(mut guard) = hub.lock() {
                let now = guard.now_mono_ms();
                guard.registry_mut().record_call_error(
                    &forwarded.routing.service_id,
                    ErrorCode::Timeout,
                    now,
                );
            }
            let _ = caller_conn.write_envelope(&Envelope::ResErr {
                id: caller_req_id,
                error: ErrorObject::new(
                    ErrorCode::Timeout,
                    format!(
                        "service.call to '{}' timed out after {}ms",
                        forwarded.routing.service_id, forwarded.routing.effective_timeout_ms
                    ),
                )
                .with_retryable(true),
            });
        }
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
            let _ = caller_conn.write_envelope(&Envelope::ResErr {
                id: req_id,
                error: CtlError::InvalidParams(format!("invalid stream.open params: {err}"))
                    .to_error_object(),
            });
            return;
        }
    };

    let (brokered, target_session_id) = {
        let Ok(mut guard) = hub.lock() else {
            let _ = caller_conn.write_envelope(&Envelope::ResErr {
                id: req_id,
                error: CtlError::LockPoisoned.to_error_object(),
            });
            return;
        };
        let target_session = guard
            .registry()
            .get(&params.service_id)
            .filter(|svc| svc.online)
            .map(|svc| svc.session_id.clone());
        match guard.open_stream(ctx, &params) {
            Ok(b) => (b, target_session),
            Err(err) => {
                let _ = caller_conn.write_envelope(&Envelope::ResErr {
                    id: req_id,
                    error: err.to_error_object(),
                });
                return;
            }
        }
    };

    let res_map = match to_result_map(&brokered.result) {
        Ok(m) => m,
        Err(err) => {
            let _ = caller_conn.write_envelope(&Envelope::ResErr {
                id: req_id,
                error: err.to_error_object(),
            });
            return;
        }
    };

    let stream_tag = brokered.result.stream_id.to_be_bytes();
    match brokered.result.transport {
        StreamTransport::Inband => {
            let _ = caller_conn.write_envelope(&Envelope::ResOk {
                id: req_id,
                result: res_map,
            });
        }
        StreamTransport::Fd => {
            if let Some((caller_fd, service_fd)) = brokered.socketpair {
                // Hand service_fd to the target service if connected (immediately dropping hub's copy).
                if let Some(ref target_sid) = target_session_id {
                    if let Ok(peer_map) = peers.lock() {
                        if let Some(target_conn) = peer_map.get(target_sid) {
                            let mut notify_params = Map::new();
                            notify_params.insert(
                                "stream_id".into(),
                                Value::from(brokered.result.stream_id),
                            );
                            notify_params
                                .insert("purpose".into(), Value::String(params.purpose.clone()));
                            notify_params.insert("fd_kind".into(), Value::String("socket".into()));
                            if let Ok(mut w) = target_conn.writer.lock() {
                                let _ = write_frame(
                                    &mut *w,
                                    &Envelope::Notify {
                                        method: "stream.open".into(),
                                        seq: None,
                                        ts_ms: Some(current_unix_ms()),
                                        params: notify_params,
                                    },
                                    target_conn.max_frame_bytes,
                                );
                                let _ = handoff_one_fd(w.as_raw_fd(), &stream_tag, service_fd);
                            }
                        }
                    }
                }

                // Send control ResOk + 1-FD `SCM_RIGHTS` handoff to caller, immediately dropping hub's copy.
                if let Ok(mut w) = caller_conn.writer.lock() {
                    let _ = write_frame(
                        &mut *w,
                        &Envelope::ResOk {
                            id: req_id,
                            result: res_map,
                        },
                        caller_conn.max_frame_bytes,
                    );
                    let _ = handoff_one_fd(w.as_raw_fd(), &stream_tag, caller_fd);
                }
            } else if let Some((_region, shm_fd)) = brokered.shm_handoff {
                if let Ok(mut w) = caller_conn.writer.lock() {
                    let _ = write_frame(
                        &mut *w,
                        &Envelope::ResOk {
                            id: req_id,
                            result: res_map,
                        },
                        caller_conn.max_frame_bytes,
                    );
                    let _ = handoff_one_fd(w.as_raw_fd(), &stream_tag, shm_fd);
                }
            } else {
                let _ = caller_conn.write_envelope(&Envelope::ResOk {
                    id: req_id,
                    result: res_map,
                });
            }
        }
        StreamTransport::Shm => {
            if let Some((_region, shm_fd)) = brokered.shm_handoff {
                if let Ok(mut w) = caller_conn.writer.lock() {
                    let _ = write_frame(
                        &mut *w,
                        &Envelope::ResOk {
                            id: req_id,
                            result: res_map,
                        },
                        caller_conn.max_frame_bytes,
                    );
                    let _ = handoff_one_fd(w.as_raw_fd(), &stream_tag, shm_fd);
                }
            }
        }
    }
}

/// Reads one `u32 BE` length-prefixed JSON control frame payload without parsing it.
fn read_raw_json_payload<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, CtlError> {
    let mut hdr = [0u8; 4];
    read_exact_with_timeout(reader, &mut hdr, "frame header")?;
    let header_word = u32::from_be_bytes(hdr);
    let _ = parse_wire_header(header_word, max_frame_bytes)?;
    let len = validate_frame_len(header_word, max_frame_bytes)?;
    let mut payload = vec![0u8; len];
    read_exact_with_timeout(reader, &mut payload, "frame payload")?;
    Ok(payload)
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

/// Reads one `Envelope` from `stream` (convenience helper for tests and callers).
pub fn recv_envelope_from_stream<R: Read>(
    reader: &mut R,
    max_frame_bytes: usize,
) -> Result<Envelope, CtlError> {
    read_frame(reader, max_frame_bytes)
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

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn generate_hub_epoch() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |d| u64::try_from(d.as_nanos()).unwrap_or(1));
    let pid = u64::from(std::process::id());
    (nanos ^ (pid.wrapping_mul(0x9E37_79B9_7F4A_7C15))).max(1)
}
