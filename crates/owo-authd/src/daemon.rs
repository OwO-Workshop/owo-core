//! Outbound-only `owod.sock` daemon loop for `owo-authd` (`service_id = "auth"`).
//!
//! - Connects strictly outbound to `~/.owo/global/run/owod.sock` (zero side sockets).
//! - Syncs `auth.enabled_providers` / `auth.switch_confirm` and subscribes to `config.changed`
//!   BEFORE calling `service.register` so early `service.call`s never race handshake RPCs.
//! - Restores fail-closed defaults (`ALL_PROVIDERS`, `switch_confirm = true`) if config keys
//!   are deleted (`found: false`).
//! - Publishes immutable read-only projections to `owod` `StateTable` (`state.publish`) without
//!   ever dropping an RPC reply on transient state-publish failures.

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use owo_ctl::{
    generate_idempotency_key, BackoffConfig, CtlError, DaemonHost, Envelope, HelloParams,
    HostEvent, HostStep, PeerAuthPolicy, ProductDaemonRunner, RegisterParams, RunnerExit,
    SessionExit, StepAction, SyncCursor, SyncStep, FEATURE_RPC_CANCEL, RESERVED_HOST_LOCAL,
};
use serde_json::{Map, Value};

use crate::error::AuthError;
use crate::keychain::KeychainBackend;
use crate::model::{AuthConfig, AuthProvider, SwitchTier, AUTH_SERVICE_ID};
use crate::service::{auth_ability_manifest, to_json_map, AuthService};
use crate::workspace::{
    default_probe_helper_path, run_helper_bounded, DEFAULT_PROBE_HELPER_TIMEOUT,
};

/// Default scheduled CLI auth probe interval (`5 minutes`).
pub const DEFAULT_PROBE_INTERVAL: Duration = Duration::from_secs(300);

/// Minimum allowed scheduled probe interval to avoid busy-looping.
const MIN_PROBE_INTERVAL: Duration = Duration::from_millis(50);

/// Schedule configuration for running `owo-auth-probe --once` at startup and periodically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeSchedule {
    pub interval: Duration,
    pub helper: Option<PathBuf>,
    pub timeout: Duration,
}

impl Default for ProbeSchedule {
    fn default() -> Self {
        Self::new(DEFAULT_PROBE_INTERVAL)
    }
}

impl ProbeSchedule {
    /// Creates a [`ProbeSchedule`] using the sibling `owo-auth-probe` helper and default timeout.
    #[must_use]
    pub fn new(interval: Duration) -> Self {
        Self {
            interval: interval.max(MIN_PROBE_INTERVAL),
            helper: None,
            timeout: DEFAULT_PROBE_HELPER_TIMEOUT,
        }
    }

    /// Creates a [`ProbeSchedule`] using an explicit helper binary path and timeout.
    #[must_use]
    pub fn with_helper(interval: Duration, helper: PathBuf, timeout: Duration) -> Self {
        Self {
            interval: interval.max(MIN_PROBE_INTERVAL),
            helper: Some(helper),
            timeout,
        }
    }
}

struct ProbeSchedulerGuard {
    cancel: Arc<AtomicBool>,
    stop_tx: Option<mpsc::Sender<()>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for ProbeSchedulerGuard {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigSyncKey {
    EnabledProviders,
    SwitchConfirm,
}

/// Live `owod`-connected daemon handle wrapping [`AuthService`].
pub struct AuthDaemon<K: KeychainBackend> {
    service: AuthService<K>,
    host: DaemonHost<UnixStream>,
    socket_path: PathBuf,
    probe_schedule: Option<ProbeSchedule>,
    pending_config_gets: HashMap<u64, ConfigSyncKey>,
    pending_handoff_calls: HashSet<u64>,
    last_session_wakeups: u64,
}

impl<K: KeychainBackend> AuthDaemon<K> {
    /// Connects to `owod.sock`, completes `hello`, syncs `auth.*` config, subscribes to
    /// `config.changed`, registers `service_id = "auth"`, and publishes initial `StateTable`
    /// snapshots.
    pub fn connect(
        socket_path: &Path,
        timeout: Duration,
        service: AuthService<K>,
    ) -> Result<Self, AuthError> {
        Self::connect_returning_service(
            socket_path,
            timeout,
            service,
            SyncCursor::new(),
            owo_ctl::IdempotencyTable::default(),
        )
        .map_err(|boxed| boxed.2)
    }

    /// Enables running the Zone B2 probe helper (`owo-auth-probe --once`) at daemon startup
    /// and on the configured interval while [`Self::run_until`] is active.
    pub fn set_probe_schedule(&mut self, schedule: ProbeSchedule) {
        self.probe_schedule = Some(schedule);
    }

    /// Publishes fresh read-only `StateTable` snapshots to `owod` using one-way `notify`
    /// frames so in-flight responses never interleave with request replies.
    pub fn publish_state_snapshots(&mut self) -> Result<(), AuthError> {
        publish_state_snapshots_on(&mut self.host, &self.service)
    }

    fn refresh_fleet_health_inputs(&mut self) {
        refresh_fleet_health_inputs_on(&mut self.host, &mut self.service);
    }

    /// Consumes the live session and returns the owned [`AuthService`] (preserving the open
    /// `authd.db` handle across hub reconnects).
    #[must_use]
    pub fn into_service(self) -> AuthService<K> {
        self.service
    }

    /// Consumes the live session and returns the owned [`AuthService`], [`SyncCursor`], and
    /// [`owo_ctl::IdempotencyTable`] so reconnect loops preserve transition state and dedup.
    #[must_use]
    fn into_service_cursor_and_idempotency(
        self,
    ) -> (AuthService<K>, SyncCursor, owo_ctl::IdempotencyTable) {
        let (cursor, idem) = self.host.into_cursor_and_idempotency();
        (self.service, cursor, idem)
    }

    /// Number of reactor wait returns observed in the most recent [`Self::run_session`] /
    /// [`Self::run_session_with_wake`] call (used to verify zero idle timer wakeups).
    #[must_use]
    pub const fn last_session_wakeups(&self) -> u64 {
        self.last_session_wakeups
    }

    /// Runs the event loop until `shutdown` is raised, `lifecycle.quit` or `hub.draining` arrives,
    /// or the control-plane connection closes.
    pub fn run_until(&mut self, shutdown: &Arc<AtomicBool>) -> Result<(), AuthError> {
        let _ = self.run_session(shutdown)?;
        Ok(())
    }

    /// Runs one connected hub session and returns a [`SessionExit`] for [`ProductDaemonRunner`].
    pub fn run_session(&mut self, shutdown: &AtomicBool) -> Result<SessionExit, AuthError> {
        self.run_session_with_wake(shutdown, None)
    }

    /// Runs one connected hub session on a persistent [`owo_ctl::FdPoller`] via [`DaemonHost`].
    ///
    /// When `wake_fd` is `Some(fd)` (production `--serve` and wake-driven callers), waits
    /// indefinitely (`None` timeout -> **0 kernel timer wakeups**, `0.0%` idle CPU) and wakes
    /// immediately on `owod.sock` frames or a byte written to `wake_fd`.
    pub fn run_session_with_wake(
        &mut self,
        shutdown: &AtomicBool,
        wake_fd: Option<RawFd>,
    ) -> Result<SessionExit, AuthError> {
        let _scheduler = self.spawn_probe_scheduler()?;
        let service = &mut self.service;
        let pending_config_gets = &mut self.pending_config_gets;
        let pending_handoff_calls = &mut self.pending_handoff_calls;

        let outcome = self.host.run_reactor::<AuthError, _, _>(
            shutdown,
            wake_fd,
            |_| {},
            |host, step| match step {
                HostStep::Tick => {
                    let idle_timeout = if wake_fd.is_some() {
                        None
                    } else {
                        Some(Duration::from_millis(100))
                    };
                    Ok(StepAction::Wait(idle_timeout))
                }
                HostStep::Event(ev) => {
                    match handle_host_event(
                        host,
                        service,
                        pending_config_gets,
                        pending_handoff_calls,
                        ev,
                    )? {
                        Some(exit) => Ok(StepAction::Exit(exit)),
                        None => Ok(StepAction::Continue),
                    }
                }
            },
        )?;
        self.last_session_wakeups = outcome.wakeups;
        Ok(outcome.exit)
    }

    /// Runs `owo-authd` with automatic hub reconnection via [`ProductDaemonRunner`], retaining
    /// `service` across reconnects and exiting cleanly only on explicit shutdown (`shutdown` or
    /// `lifecycle.quit`) or returning `Err` on fatal/security errors.
    pub fn run_reconnecting(
        socket_path: &Path,
        service: AuthService<K>,
        probe_schedule: Option<ProbeSchedule>,
        shutdown: &AtomicBool,
    ) -> Result<(), AuthError> {
        Self::run_reconnecting_with_wake(socket_path, service, probe_schedule, shutdown, None)
    }

    /// Runs `owo-authd` with automatic hub reconnection and an optional async-signal-safe
    /// [`owo_ctl::WakePipe`] read descriptor for true `0 Hz` indefinite `kqueue` waits.
    pub fn run_reconnecting_with_wake(
        socket_path: &Path,
        service: AuthService<K>,
        probe_schedule: Option<ProbeSchedule>,
        shutdown: &AtomicBool,
        wake_fd: Option<RawFd>,
    ) -> Result<(), AuthError> {
        let service_slot: std::cell::RefCell<Option<AuthService<K>>> =
            std::cell::RefCell::new(Some(service));
        let cursor_slot: std::cell::RefCell<SyncCursor> =
            std::cell::RefCell::new(SyncCursor::new());
        let idempotency_slot: std::cell::RefCell<owo_ctl::IdempotencyTable> =
            std::cell::RefCell::new(owo_ctl::IdempotencyTable::default());
        let fatal_error: std::cell::RefCell<Option<AuthError>> = std::cell::RefCell::new(None);
        let mut last_logged_err: Option<String> = None;
        let mut runner = ProductDaemonRunner::new_uptime(
            BackoffConfig::default(),
            0x4155_5448_u64 ^ u64::from(std::process::id()),
        )
        .with_socket_path(socket_path);

        let exit = runner.run(
            shutdown,
            || {
                let Some(svc) = service_slot.borrow_mut().take() else {
                    *fatal_error.borrow_mut() = Some(AuthError::InvalidParams(
                        "auth service missing during reconnect".into(),
                    ));
                    return Ok(None);
                };
                let cursor = cursor_slot.borrow().clone();
                let idem = std::mem::take(&mut *idempotency_slot.borrow_mut());
                match Self::connect_returning_service(
                    socket_path,
                    Duration::from_secs(2),
                    svc,
                    cursor,
                    idem,
                ) {
                    Ok(mut daemon) => {
                        last_logged_err = None;
                        if let Some(ref schedule) = probe_schedule {
                            daemon.set_probe_schedule(schedule.clone());
                        }
                        Ok(Some(daemon))
                    }
                    Err(boxed) => {
                        let (svc_back, idem_back, err) = *boxed;
                        *service_slot.borrow_mut() = Some(svc_back);
                        *idempotency_slot.borrow_mut() = idem_back;
                        match err {
                            AuthError::Ctl(ctl_err) => {
                                let msg = ctl_err.to_string();
                                if last_logged_err.as_deref() != Some(msg.as_str()) {
                                    eprintln!(
                                        "owo-authd: hub connect/register failed (will retry): {msg}"
                                    );
                                    last_logged_err = Some(msg);
                                }
                                Err(ctl_err)
                            }
                            other => {
                                *fatal_error.borrow_mut() = Some(other);
                                Ok(None)
                            }
                        }
                    }
                }
            },
            |maybe_daemon| {
                let Some(mut daemon) = maybe_daemon else {
                    return SessionExit::Shutdown;
                };
                let outcome = match daemon.run_session_with_wake(shutdown, wake_fd) {
                    Ok(exit) => exit,
                    Err(AuthError::Ctl(err)) if err.is_peer_closed() => SessionExit::Disconnected,
                    Err(AuthError::Ctl(err)) => SessionExit::Error(err),
                    Err(err) => {
                        *fatal_error.borrow_mut() = Some(err);
                        SessionExit::Shutdown
                    }
                };
                let (svc, cursor, idem) = daemon.into_service_cursor_and_idempotency();
                *service_slot.borrow_mut() = Some(svc);
                *cursor_slot.borrow_mut() = cursor;
                *idempotency_slot.borrow_mut() = idem;
                outcome
            },
        );

        if let Some(err) = fatal_error.into_inner() {
            return Err(err);
        }
        if exit == RunnerExit::SecurityHalted {
            return Err(AuthError::Ctl(CtlError::PeerAuth(
                runner.last_error().map_or_else(
                    || "hub peer security check failed".to_owned(),
                    ToString::to_string,
                ),
            )));
        }
        Ok(())
    }

    fn connect_returning_service(
        socket_path: &Path,
        timeout: Duration,
        mut service: AuthService<K>,
        cursor: SyncCursor,
        idempotency: owo_ctl::IdempotencyTable,
    ) -> Result<Self, Box<(AuthService<K>, owo_ctl::IdempotencyTable, AuthError)>> {
        let hello = HelloParams::product(
            AUTH_SERVICE_ID,
            env!("CARGO_PKG_VERSION"),
            &["state"],
            &[FEATURE_RPC_CANCEL],
        );
        let mut host = match DaemonHost::connect(
            socket_path,
            timeout,
            &PeerAuthPolicy::default(),
            &hello,
            cursor,
        ) {
            Ok(h) => h.with_idempotency(idempotency),
            Err(err) => return Err(Box::new((service, idempotency, AuthError::Ctl(err)))),
        };
        host.set_drain_unexpected_stream_fds(true);
        // Subscribe BEFORE initial config.get so writes committed during handshake are never missed.
        let sub_res = match host.subscribe_events_with_cursor(vec!["config.changed".to_owned()]) {
            Ok(sub) => sub,
            Err(err) => {
                let (_, idem) = host.into_cursor_and_idempotency();
                return Err(Box::new((service, idem, AuthError::Ctl(err))));
            }
        };
        let applied_rev =
            match sync_config_from_hub(&mut host, &mut service, sub_res.resync_required) {
                Ok(rev) => rev,
                Err(err) => {
                    let (_, idem) = host.into_cursor_and_idempotency();
                    return Err(Box::new((service, idem, err)));
                }
            };
        if sub_res.resync_required {
            host.cursor_mut().clear_resync();
        }
        let abilities = match auth_ability_manifest() {
            Ok(a) => a,
            Err(err) => {
                let (_, idem) = host.into_cursor_and_idempotency();
                return Err(Box::new((service, idem, err)));
            }
        };
        let reg = RegisterParams {
            service_id: AUTH_SERVICE_ID.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            host_id: Some(RESERVED_HOST_LOCAL.to_owned()),
            capabilities: vec!["state".to_owned()],
            abilities,
            extra: Map::new(),
        };
        if let Err(err) = host.register(&reg) {
            let (_, idem) = host.into_cursor_and_idempotency();
            return Err(Box::new((service, idem, AuthError::Ctl(err))));
        }

        let mut daemon = Self {
            service,
            host,
            socket_path: socket_path.to_path_buf(),
            probe_schedule: None,
            pending_config_gets: HashMap::new(),
            pending_handoff_calls: HashSet::new(),
            last_session_wakeups: 0,
        };
        if let Err(err) = daemon.service.run_startup_perm_audit() {
            let code = err.error_code();
            eprintln!(
                "owo-authd: startup perm_audit failed ({code}; retaining persisted permissions; fresh installs stay fail-closed)"
            );
        }
        daemon.refresh_fleet_health_inputs();
        if let Err(err) = daemon.publish_state_snapshots() {
            let (svc, _, idem) = daemon.into_service_cursor_and_idempotency();
            return Err(Box::new((svc, idem, err)));
        }
        let _ = daemon
            .host
            .publish_config_applied(AUTH_SERVICE_ID, applied_rev);
        Ok(daemon)
    }

    fn spawn_probe_scheduler(&self) -> Result<Option<ProbeSchedulerGuard>, AuthError> {
        let Some(schedule) = self.probe_schedule.clone() else {
            return Ok(None);
        };
        let socket_path = self.socket_path.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let handle = thread::Builder::new()
            .name("auth-probe-scheduler".to_owned())
            .spawn(move || {
                let run_once = |phase: &str| {
                    let helper = match &schedule.helper {
                        Some(path) => path.clone(),
                        None => match default_probe_helper_path() {
                            Ok(path) => path,
                            Err(err) => {
                                eprintln!("owo-authd: {phase} probe helper lookup failed: {err}");
                                return;
                            }
                        },
                    };
                    let args = vec![
                        "--once".to_owned(),
                        "--socket".to_owned(),
                        socket_path.to_string_lossy().into_owned(),
                    ];
                    if let Err(err) =
                        run_helper_bounded(&helper, &args, None, schedule.timeout, Some(&cancel_bg))
                    {
                        if !(cancel_bg.load(Ordering::Acquire)
                            && err.kind() == ErrorKind::Interrupted)
                        {
                            eprintln!(
                                "owo-authd: {phase} probe failed ({}): {err}",
                                helper.display()
                            );
                        }
                    }
                };

                run_once("startup");
                loop {
                    if cancel_bg.load(Ordering::Acquire) {
                        break;
                    }
                    match stop_rx.recv_timeout(schedule.interval) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => run_once("scheduled"),
                    }
                }
            })
            .map_err(|err| AuthError::io("spawn auth-probe-scheduler", err))?;

        Ok(Some(ProbeSchedulerGuard {
            cancel,
            stop_tx: Some(stop_tx),
            handle: Some(handle),
        }))
    }
}

fn publish_state_snapshots_on<K: KeychainBackend>(
    host: &mut DaemonHost<UnixStream>,
    service: &AuthService<K>,
) -> Result<(), AuthError> {
    for params in service.build_state_publications()? {
        let map = to_json_map(&params)?;
        host.send_notify("state.publish", map)?;
    }
    Ok(())
}

fn publish_fleet_health_snapshot_on<K: KeychainBackend>(
    host: &mut DaemonHost<UnixStream>,
    service: &AuthService<K>,
) -> Result<(), AuthError> {
    let params = service.build_fleet_health_publication()?;
    let map = to_json_map(&params)?;
    host.send_notify("state.publish", map)?;
    Ok(())
}

fn refresh_fleet_health_inputs_on<K: KeychainBackend>(
    host: &mut DaemonHost<UnixStream>,
    service: &mut AuthService<K>,
) {
    let health = host.call("service.health", Map::new()).ok();
    let entries = host
        .call("state.get", Map::new())
        .ok()
        .and_then(|res| res.get("entries").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    service.set_fleet_health_inputs(health, entries);
}

fn request_config_refresh_on(
    host: &mut DaemonHost<UnixStream>,
    pending_config_gets: &mut HashMap<u64, ConfigSyncKey>,
    target: ConfigSyncKey,
) -> Result<(), AuthError> {
    let key_name = match target {
        ConfigSyncKey::EnabledProviders => "auth.enabled_providers",
        ConfigSyncKey::SwitchConfirm => "auth.switch_confirm",
    };
    let mut params = Map::new();
    params.insert("key".to_owned(), Value::String(key_name.to_owned()));
    let id = host.send_request("config.get", params)?;
    pending_config_gets.insert(id, target);
    Ok(())
}

fn dispatch_ptyd_auth_handoff_on<K: KeychainBackend>(
    host: &mut DaemonHost<UnixStream>,
    service: &AuthService<K>,
    pending_handoff_calls: &mut HashSet<u64>,
    switch_result: &Map<String, Value>,
) {
    if switch_result.get("applied").and_then(Value::as_bool) != Some(true) {
        return;
    }
    let host_id = switch_result
        .get("host_id")
        .and_then(Value::as_str)
        .unwrap_or(RESERVED_HOST_LOCAL);
    if host_id != RESERVED_HOST_LOCAL {
        return;
    }
    let Some(provider_str) = switch_result.get("provider").and_then(Value::as_str) else {
        return;
    };
    let Some(target_profile) = switch_result.get("target_profile").and_then(Value::as_str) else {
        return;
    };
    let ptyd_tier = switch_result
        .get("tier")
        .and_then(Value::as_str)
        .and_then(|s| SwitchTier::from_str(s).ok())
        .map(SwitchTier::as_str);
    let config_dir = AuthProvider::from_str(provider_str)
        .ok()
        .and_then(|prov| {
            service
                .store()
                .get_profile(host_id, prov, target_profile)
                .ok()
                .flatten()
        })
        .and_then(|rec| rec.config_dir);

    let mut args = Map::new();
    args.insert(
        "provider".to_owned(),
        Value::String(provider_str.to_owned()),
    );
    args.insert(
        "target_profile".to_owned(),
        Value::String(target_profile.to_owned()),
    );
    if let Some(tier_str) = ptyd_tier {
        args.insert("tier".to_owned(), Value::String(tier_str.to_owned()));
    }
    if let Some(dir) = config_dir {
        args.insert("config_dir".to_owned(), Value::String(dir));
    }

    let mut params = Map::new();
    params.insert("service_id".to_owned(), Value::String("ptyd".to_owned()));
    params.insert(
        "action".to_owned(),
        Value::String("auth_handoff".to_owned()),
    );
    params.insert("arguments".to_owned(), Value::Object(args));
    params.insert(
        "idempotency_key".to_owned(),
        Value::String(generate_idempotency_key("auth-handoff")),
    );

    if let Ok(id) = host.send_request("service.call", params) {
        pending_handoff_calls.insert(id);
    }
}

fn handle_host_event<K: KeychainBackend>(
    host: &mut DaemonHost<UnixStream>,
    service: &mut AuthService<K>,
    pending_config_gets: &mut HashMap<u64, ConfigSyncKey>,
    pending_handoff_calls: &mut HashSet<u64>,
    event: HostEvent,
) -> Result<Option<SessionExit>, AuthError> {
    match event {
        HostEvent::Exit(exit) => return Ok(Some(exit)),
        HostEvent::Response(Envelope::ResOk { id, result }) => {
            if pending_handoff_calls.remove(&id) {
                return Ok(None);
            }
            if let Some(target) = pending_config_gets.remove(&id) {
                let config_rev = result.get("config_rev").and_then(Value::as_u64);
                let found = result.get("found").and_then(Value::as_bool) == Some(true);
                let apply_outcome: Result<bool, AuthError> = if found {
                    if let Some(val) = result.get("value") {
                        match target {
                            ConfigSyncKey::EnabledProviders => {
                                service.apply_enabled_providers_value(val).map(|()| true)
                            }
                            ConfigSyncKey::SwitchConfirm => {
                                service.apply_switch_confirm_value(val).map(|()| true)
                            }
                        }
                    } else {
                        Ok(false)
                    }
                } else {
                    let defaults = AuthConfig::default();
                    match target {
                        ConfigSyncKey::EnabledProviders => {
                            service.reset_enabled_providers(defaults.enabled_providers);
                        }
                        ConfigSyncKey::SwitchConfirm => {
                            service.reset_switch_confirm(defaults.switch_confirm);
                        }
                    }
                    Ok(true)
                };
                match apply_outcome {
                    Ok(updated) => {
                        if updated {
                            let _ = publish_state_snapshots_on(host, service);
                            refresh_fleet_health_inputs_on(host, service);
                            let _ = publish_fleet_health_snapshot_on(host, service);
                        }
                        // Publish applied_config_rev only once all in-flight config.get refreshes
                        // for this change batch have succeeded.
                        if pending_config_gets.is_empty() {
                            if let Some(rev) = config_rev {
                                let _ = host.publish_config_applied(AUTH_SERVICE_ID, rev);
                            }
                        }
                    }
                    Err(err) => {
                        let _ = host.publish_config_apply_error(
                            AUTH_SERVICE_ID,
                            config_rev,
                            &err.to_string(),
                        );
                    }
                }
            }
        }
        HostEvent::Response(Envelope::ResErr { id, error }) => {
            if pending_config_gets.remove(&id).is_some() {
                let _ = host.publish_config_apply_error(AUTH_SERVICE_ID, None, &error.message);
            }
            let _ = pending_handoff_calls.remove(&id);
        }
        HostEvent::Response(_) | HostEvent::StreamOpen(_) => {}
        HostEvent::Notify {
            method,
            params,
            sync,
            ..
        } => {
            if matches!(sync, SyncStep::ResyncRequired) {
                pending_config_gets.clear();
                match sync_config_from_hub(host, service, true) {
                    Ok(rev) => {
                        host.cursor_mut().clear_resync();
                        let _ = publish_state_snapshots_on(host, service);
                        refresh_fleet_health_inputs_on(host, service);
                        let _ = publish_fleet_health_snapshot_on(host, service);
                        let _ = host.publish_config_applied(AUTH_SERVICE_ID, rev);
                    }
                    Err(err) => {
                        let _ = host.publish_config_apply_error(
                            AUTH_SERVICE_ID,
                            None,
                            &err.to_string(),
                        );
                    }
                }
            } else if let Some(payload) = owo_ctl::extract_config_changed_payload(&method, &params) {
                handle_config_changed_on(host, pending_config_gets, payload)?;
            }
        }
        HostEvent::Request { id, method, params } => {
            if method != "service.call" {
                let err = AuthError::InvalidParams(format!(
                    "owo-authd does not handle request method '{method}'"
                ));
                host.reply_err(id, err.to_error_object())?;
                return Ok(None);
            }

            let mut should_publish = false;
            let mut ptyd_handoff_payload: Option<Map<String, Value>> = None;
            let outcome = host.dispatch_service_call(params, |call| {
                if call.service_id != AUTH_SERVICE_ID {
                    return Err(AuthError::InvalidParams(format!(
                        "unexpected target service_id '{}', expected '{AUTH_SERVICE_ID}'",
                        call.service_id
                    ))
                    .to_error_object());
                }
                let normalized_action =
                    call.action.strip_prefix("auth.").unwrap_or(&call.action);
                let is_switch_action =
                    matches!(normalized_action, "switch" | "switch_confirm");
                let args = Value::Object(call.arguments.clone());
                match service.dispatch_action(&call.action, args) {
                    Ok((result, mutated)) => {
                        should_publish = mutated;
                        if is_switch_action
                            && result.get("applied").and_then(Value::as_bool) == Some(true)
                        {
                            ptyd_handoff_payload = Some(result.clone());
                        }
                        Ok(result)
                    }
                    Err(err) => {
                        should_publish = matches!(
                            err,
                            AuthError::ConfirmationRequired { .. }
                                | AuthError::CommandFailed { .. }
                        );
                        Err(err.to_error_object())
                    }
                }
            });

            // Publish cached snapshots before the reply so observers see consistent state.
            // Nested service.health/state.get RPCs run after the reply so they cannot delay it.
            // The follow-up publish writes only fleet.health; rewriting host.local after the
            // reply would make a later read-only call look like a StateTable mutation.
            if should_publish {
                let _ = publish_state_snapshots_on(host, service);
            }
            match outcome {
                Ok(result) => host.reply_ok(id, result)?,
                Err(error) => host.reply_err(id, error)?,
            }
            if should_publish {
                refresh_fleet_health_inputs_on(host, service);
                let _ = publish_fleet_health_snapshot_on(host, service);
            }
            if let Some(ref switch_res) = ptyd_handoff_payload {
                dispatch_ptyd_auth_handoff_on(host, service, pending_handoff_calls, switch_res);
            }
        }
    }
    Ok(None)
}

fn handle_config_changed_on(
    host: &mut DaemonHost<UnixStream>,
    pending_config_gets: &mut HashMap<u64, ConfigSyncKey>,
    params: &Map<String, Value>,
) -> Result<(), AuthError> {
    let mut refresh_enabled = false;
    let mut refresh_confirm = false;
    if let Some(keys) = params.get("changed_keys").and_then(Value::as_array) {
        for key in keys.iter().filter_map(Value::as_str) {
            if key == "auth.enabled_providers" {
                refresh_enabled = true;
            } else if key == "auth.switch_confirm" {
                refresh_confirm = true;
            }
        }
    }
    if refresh_enabled {
        request_config_refresh_on(host, pending_config_gets, ConfigSyncKey::EnabledProviders)?;
    }
    if refresh_confirm {
        request_config_refresh_on(host, pending_config_gets, ConfigSyncKey::SwitchConfirm)?;
    }
    if !refresh_enabled && !refresh_confirm {
        if let Some(rev) = params.get("config_rev").and_then(Value::as_u64) {
            let _ = host.publish_unrelated_config_rev_if_clean(AUTH_SERVICE_ID, rev);
        }
    }
    Ok(())
}

fn sync_config_from_hub<K: KeychainBackend>(
    host: &mut DaemonHost<UnixStream>,
    service: &mut AuthService<K>,
    reset_missing: bool,
) -> Result<u64, AuthError> {
    let mut observed_rev = host.hello().snapshot.config_rev;
    let mut enabled_params = Map::new();
    enabled_params.insert(
        "key".to_owned(),
        Value::String("auth.enabled_providers".to_owned()),
    );
    let enabled_res = host.call("config.get", enabled_params)?;
    if let Some(rev) = enabled_res.get("config_rev").and_then(Value::as_u64) {
        observed_rev = observed_rev.max(rev);
    }
    if enabled_res.get("found").and_then(Value::as_bool) == Some(true) {
        if let Some(val) = enabled_res.get("value") {
            service.apply_enabled_providers_value(val)?;
        }
    } else if reset_missing {
        service.reset_enabled_providers(AuthConfig::default().enabled_providers);
    }

    let mut confirm_params = Map::new();
    confirm_params.insert(
        "key".to_owned(),
        Value::String("auth.switch_confirm".to_owned()),
    );
    let confirm_res = host.call("config.get", confirm_params)?;
    if let Some(rev) = confirm_res.get("config_rev").and_then(Value::as_u64) {
        observed_rev = observed_rev.max(rev);
    }
    if confirm_res.get("found").and_then(Value::as_bool) == Some(true) {
        if let Some(val) = confirm_res.get("value") {
            service.apply_switch_confirm_value(val)?;
        }
    } else if reset_missing {
        service.reset_switch_confirm(AuthConfig::default().switch_confirm);
    }

    Ok(observed_rev)
}
