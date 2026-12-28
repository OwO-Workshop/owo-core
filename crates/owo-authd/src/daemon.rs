//! Outbound-only `owod.sock` daemon loop for `owo-authd` (`service_id = "auth"`).
//!
//! - Connects strictly outbound to `~/.owo/global/run/owod.sock` (zero side sockets).
//! - Syncs `auth.enabled_providers` / `auth.switch_confirm` and subscribes to `config.changed`
//!   BEFORE calling `service.register` so early `service.call`s never race handshake RPCs.
//! - Restores fail-closed defaults (`ALL_PROVIDERS`, `switch_confirm = true`) if config keys
//!   are deleted (`found: false`).
//! - Publishes immutable read-only projections to `owod` `StateTable` (`state.publish`) without
//!   ever dropping an RPC reply on transient state-publish failures.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use owo_ctl::{
    drain_wake_fd, parse_hub_draining_reconnect_ms, read_frame, write_frame, BackoffConfig,
    CtlClient, CtlError, Envelope, EventReactor, EventSubscribeParams, HelloParams, PollEvent,
    ProductDaemonRunner, RegisterParams, RunnerExit, SessionExit, FEATURE_RPC_CANCEL,
    RESERVED_HOST_LOCAL,
};
use serde::Deserialize;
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

#[derive(Debug, Deserialize)]
struct IncomingServiceCallParams {
    service_id: String,
    action: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigSyncKey {
    EnabledProviders,
    SwitchConfirm,
}

/// Live `owod`-connected daemon handle wrapping [`AuthService`].
pub struct AuthDaemon<K: KeychainBackend> {
    service: AuthService<K>,
    stream: UnixStream,
    socket_path: PathBuf,
    probe_schedule: Option<ProbeSchedule>,
    max_frame_bytes: usize,
    next_odd_id: u64,
    pending_config_gets: HashMap<u64, ConfigSyncKey>,
    pending_handoff_calls: HashSet<u64>,
    pending_inbound: VecDeque<Envelope>,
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
        Self::connect_returning_service(socket_path, timeout, service).map_err(|boxed| boxed.1)
    }

    /// Enables running the Zone B2 probe helper (`owo-auth-probe --once`) at daemon startup
    /// and on the configured interval while [`Self::run_until`] is active.
    pub fn set_probe_schedule(&mut self, schedule: ProbeSchedule) {
        self.probe_schedule = Some(schedule);
    }

    /// Publishes fresh read-only `StateTable` snapshots to `owod` using one-way `notify`
    /// frames so in-flight responses never interleave with request replies.
    pub fn publish_state_snapshots(&mut self) -> Result<(), AuthError> {
        for params in self.service.build_state_publications()? {
            let map = to_json_map(&params)?;
            let env = Envelope::Notify {
                method: "state.publish".to_owned(),
                seq: None,
                ts_ms: None,
                params: map,
            };
            write_frame(&mut self.stream, &env, self.max_frame_bytes)?;
        }
        Ok(())
    }

    /// Publishes only `auth:fleet.health` after nested hub reads so a completed mutation
    /// cannot rewrite unrelated snapshots such as `auth:host.local`.
    fn publish_fleet_health_snapshot(&mut self) -> Result<(), AuthError> {
        let params = self.service.build_fleet_health_publication()?;
        let map = to_json_map(&params)?;
        let env = Envelope::Notify {
            method: "state.publish".to_owned(),
            seq: None,
            ts_ms: None,
            params: map,
        };
        write_frame(&mut self.stream, &env, self.max_frame_bytes)?;
        Ok(())
    }

    /// Consumes the live session and returns the owned [`AuthService`] (preserving the open
    /// `authd.db` handle across hub reconnects).
    #[must_use]
    pub fn into_service(self) -> AuthService<K> {
        self.service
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

    /// Runs one connected hub session on a persistent [`EventReactor`].
    ///
    /// When `wake_fd` is `Some(fd)` (production `--serve` and wake-driven callers), waits
    /// indefinitely (`None` timeout -> **0 kernel timer wakeups**, `0.0%` idle CPU) and wakes
    /// immediately on `owod.sock` frames or a byte written to `wake_fd`.
    pub fn run_session_with_wake(
        &mut self,
        shutdown: &AtomicBool,
        wake_fd: Option<RawFd>,
    ) -> Result<SessionExit, AuthError> {
        const TOK_STREAM: usize = 1;
        const TOK_WAKE: usize = 2;

        let _scheduler = self.spawn_probe_scheduler()?;
        let mut reactor = EventReactor::new()?;
        let stream_fd = self.stream.as_raw_fd();
        reactor.register_read(stream_fd, TOK_STREAM)?;
        if let Some(wfd) = wake_fd {
            reactor.register_read(wfd, TOK_WAKE)?;
        }

        let mut active_wake_fd = wake_fd;
        let mut events: Vec<PollEvent> = Vec::with_capacity(8);
        let outcome = loop {
            if shutdown.load(Ordering::Acquire) {
                break Ok(SessionExit::Shutdown);
            }
            if let Some(envelope) = self.pending_inbound.pop_front() {
                match self.handle_envelope(envelope) {
                    Ok(Some(exit)) => break Ok(exit),
                    Ok(None) => continue,
                    Err(err) => break Err(err),
                }
            }
            // Indefinite wait when a live wake FD is supplied (`0 Hz` idle); bounded fallback only
            // for legacy `&AtomicBool`-only test harnesses (or if the wake pipe write end closed).
            let idle_timeout = if active_wake_fd.is_some() {
                None
            } else {
                Some(Duration::from_millis(100))
            };
            if let Err(err) = reactor.wait(&mut events, idle_timeout) {
                break Err(AuthError::Ctl(err));
            }
            let mut stream_ready = false;
            for ev in &events {
                if ev.token == TOK_WAKE {
                    if let Some(wfd) = active_wake_fd {
                        let _ = drain_wake_fd(wfd);
                        if ev.hangup {
                            let _ = reactor.deregister(wfd);
                            active_wake_fd = None;
                        }
                    }
                } else if ev.token == TOK_STREAM && (ev.readable || ev.hangup) {
                    stream_ready = true;
                }
            }
            if shutdown.load(Ordering::Acquire) {
                break Ok(SessionExit::Shutdown);
            }
            if !stream_ready {
                continue;
            }
            let envelope = match read_frame(&mut self.stream, self.max_frame_bytes) {
                Ok(env) => env,
                Err(err) if err.is_peer_closed() => break Ok(SessionExit::Disconnected),
                Err(err) => break Ok(SessionExit::Error(err)),
            };
            match self.handle_envelope(envelope) {
                Ok(Some(exit)) => break Ok(exit),
                Ok(None) => {}
                Err(err) => break Err(err),
            }
        };

        self.last_session_wakeups = reactor.wakeups();
        let _ = reactor.deregister(stream_fd);
        if let Some(wfd) = active_wake_fd {
            let _ = reactor.deregister(wfd);
        }
        outcome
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
                match Self::connect_returning_service(socket_path, Duration::from_secs(2), svc) {
                    Ok(mut daemon) => {
                        last_logged_err = None;
                        if let Some(ref schedule) = probe_schedule {
                            daemon.set_probe_schedule(schedule.clone());
                        }
                        Ok(Some(daemon))
                    }
                    Err(boxed) => {
                        let (svc_back, err) = *boxed;
                        *service_slot.borrow_mut() = Some(svc_back);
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
                *service_slot.borrow_mut() = Some(daemon.into_service());
                outcome
            },
        );

        if let Some(err) = fatal_error.into_inner() {
            return Err(err);
        }
        if exit == RunnerExit::SecurityHalted {
            return Err(AuthError::Ctl(CtlError::PeerAuth(
                runner
                    .last_error()
                    .map_or_else(|| "hub peer security check failed".to_owned(), ToString::to_string),
            )));
        }
        Ok(())
    }

    fn connect_returning_service(
        socket_path: &Path,
        timeout: Duration,
        mut service: AuthService<K>,
    ) -> Result<Self, Box<(AuthService<K>, AuthError)>> {
        let mut client = match CtlClient::connect(socket_path, timeout) {
            Ok(c) => c,
            Err(err) => return Err(Box::new((service, AuthError::Ctl(err)))),
        };
        let hello = HelloParams::product(
            AUTH_SERVICE_ID,
            env!("CARGO_PKG_VERSION"),
            &["state"],
            &[FEATURE_RPC_CANCEL],
        );
        if let Err(err) = client.handshake(&hello) {
            return Err(Box::new((service, AuthError::Ctl(err))));
        }
        if let Err(err) = sync_config_from_hub(&mut client, &mut service) {
            return Err(Box::new((service, err)));
        }
        let mut buffered = Vec::new();
        let sub = EventSubscribeParams {
            topics: vec!["config.changed".to_owned()],
            since_seq: None,
            hub_epoch: None,
            extra: Map::new(),
        };
        let sub_map = match to_json_map(&sub) {
            Ok(m) => m,
            Err(err) => return Err(Box::new((service, err))),
        };
        if let Err(err) = client.call_buffering("events.subscribe", sub_map, &mut buffered) {
            return Err(Box::new((service, AuthError::Ctl(err))));
        }
        let abilities = match auth_ability_manifest() {
            Ok(a) => a,
            Err(err) => return Err(Box::new((service, err))),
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
        let reg_map = match to_json_map(&reg) {
            Ok(m) => m,
            Err(err) => return Err(Box::new((service, err))),
        };
        if let Err(err) = client.call_buffering("service.register", reg_map, &mut buffered) {
            return Err(Box::new((service, AuthError::Ctl(err))));
        }
        let max_frame_bytes = client.max_frame_bytes();
        let next_odd_id = client.next_request_id();
        let stream = client.into_inner();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

        let mut daemon = Self {
            service,
            stream,
            socket_path: socket_path.to_path_buf(),
            probe_schedule: None,
            max_frame_bytes,
            next_odd_id,
            pending_config_gets: HashMap::new(),
            pending_handoff_calls: HashSet::new(),
            pending_inbound: VecDeque::from(buffered),
            last_session_wakeups: 0,
        };
        daemon.refresh_fleet_health_inputs();
        if let Err(err) = daemon.publish_state_snapshots() {
            return Err(Box::new((daemon.into_service(), err)));
        }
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

    fn alloc_odd_id(&mut self) -> u64 {
        let id = self.next_odd_id;
        self.next_odd_id = self.next_odd_id.saturating_add(2);
        id
    }

    fn refresh_fleet_health_inputs(&mut self) {
        let health = self.rpc_map("service.health", Map::new()).ok();
        let entries = self
            .rpc_map("state.get", Map::new())
            .ok()
            .and_then(|res| res.get("entries").and_then(Value::as_array).cloned())
            .unwrap_or_default();
        self.service.set_fleet_health_inputs(health, entries);
    }

    fn rpc_map(&mut self, method: &str, params: Map<String, Value>) -> Result<Map<String, Value>, AuthError> {
        let id = self.alloc_odd_id();
        write_frame(
            &mut self.stream,
            &Envelope::Req {
                id,
                method: method.to_owned(),
                params,
            },
            self.max_frame_bytes,
        )?;
        loop {
            match read_frame(&mut self.stream, self.max_frame_bytes)? {
                Envelope::ResOk { id: rid, result } if rid == id => return Ok(result),
                Envelope::ResErr { id: rid, error } if rid == id => {
                    return Err(AuthError::Ctl(CtlError::Remote(error)));
                }
                Envelope::Ping { ts_ms } => {
                    write_frame(
                        &mut self.stream,
                        &Envelope::Pong { ts_ms },
                        self.max_frame_bytes,
                    )?;
                }
                other => self.pending_inbound.push_back(other),
            }
        }
    }

    fn request_config_refresh(&mut self, target: ConfigSyncKey) -> Result<(), AuthError> {
        let key_name = match target {
            ConfigSyncKey::EnabledProviders => "auth.enabled_providers",
            ConfigSyncKey::SwitchConfirm => "auth.switch_confirm",
        };
        let id = self.alloc_odd_id();
        let mut params = Map::new();
        params.insert("key".to_owned(), Value::String(key_name.to_owned()));
        self.pending_config_gets.insert(id, target);
        write_frame(
            &mut self.stream,
            &Envelope::Req {
                id,
                method: "config.get".to_owned(),
                params,
            },
            self.max_frame_bytes,
        )?;
        Ok(())
    }

    fn dispatch_ptyd_auth_handoff(&mut self, switch_result: &Map<String, Value>) {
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
        let Some(target_profile) = switch_result.get("target_profile").and_then(Value::as_str)
        else {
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
                self.service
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

        let id = self.alloc_odd_id();
        self.pending_handoff_calls.insert(id);
        let _ = write_frame(
            &mut self.stream,
            &Envelope::Req {
                id,
                method: "service.call".to_owned(),
                params,
            },
            self.max_frame_bytes,
        );
    }

    /// Handles a single incoming frame. Returns `Ok(Some(SessionExit))` on `hub.draining`
    /// or `lifecycle.quit`.
    fn handle_envelope(&mut self, envelope: Envelope) -> Result<Option<SessionExit>, AuthError> {
        match envelope {
            Envelope::Ping { ts_ms } => {
                write_frame(
                    &mut self.stream,
                    &Envelope::Pong { ts_ms },
                    self.max_frame_bytes,
                )?;
            }
            Envelope::Pong { .. } => {}
            Envelope::ResOk { id, result } => {
                if self.pending_handoff_calls.remove(&id) {
                    return Ok(None);
                }
                if let Some(target) = self.pending_config_gets.remove(&id) {
                    let found = result.get("found").and_then(Value::as_bool) == Some(true);
                    let updated = if found {
                        if let Some(val) = result.get("value") {
                            match target {
                                ConfigSyncKey::EnabledProviders => {
                                    self.service.apply_enabled_providers_value(val).is_ok()
                                }
                                ConfigSyncKey::SwitchConfirm => {
                                    self.service.apply_switch_confirm_value(val).is_ok()
                                }
                            }
                        } else {
                            false
                        }
                    } else {
                        // Key was deleted/reset in `owod`: restore fail-closed defaults!
                        let defaults = AuthConfig::default();
                        match target {
                            ConfigSyncKey::EnabledProviders => {
                                self.service
                                    .reset_enabled_providers(defaults.enabled_providers);
                            }
                            ConfigSyncKey::SwitchConfirm => {
                                self.service.reset_switch_confirm(defaults.switch_confirm);
                            }
                        }
                        true
                    };
                    if updated {
                        let _ = self.publish_state_snapshots();
                        self.refresh_fleet_health_inputs();
                        let _ = self.publish_fleet_health_snapshot();
                    }
                }
            }
            Envelope::ResErr { id, .. } => {
                let _ = self.pending_config_gets.remove(&id);
                let _ = self.pending_handoff_calls.remove(&id);
            }
            Envelope::Notify { method, params, .. } => {
                if method == "hub.draining" {
                    return Ok(Some(SessionExit::Draining {
                        reconnect_after_ms: parse_hub_draining_reconnect_ms(&params),
                    }));
                }
                if method == "lifecycle.quit" {
                    return Ok(Some(SessionExit::Shutdown));
                }
                if method == "config.changed" {
                    self.handle_config_changed(&params)?;
                } else if matches!(method.as_str(), "event.emit" | "events.emit")
                    && params.get("topic").and_then(Value::as_str) == Some("config.changed")
                {
                    if let Some(payload) = params.get("payload").and_then(Value::as_object) {
                        self.handle_config_changed(payload)?;
                    }
                }
            }
            Envelope::Req { id, method, params } => {
                if method != "service.call" {
                    let err = AuthError::InvalidParams(format!(
                        "owo-authd does not handle request method '{method}'"
                    ));
                    write_frame(
                        &mut self.stream,
                        &Envelope::ResErr {
                            id,
                            error: err.to_error_object(),
                        },
                        self.max_frame_bytes,
                    )?;
                    return Ok(None);
                }

                let mut ptyd_handoff_payload: Option<Map<String, Value>> = None;
                let (reply, should_publish) = match serde_json::from_value::<
                    IncomingServiceCallParams,
                >(Value::Object(params))
                {
                    Ok(call) if call.service_id == AUTH_SERVICE_ID => {
                        let normalized_action =
                            call.action.strip_prefix("auth.").unwrap_or(&call.action);
                        let is_switch_action =
                            matches!(normalized_action, "switch" | "switch_confirm");
                        let args = if call.arguments.is_null() {
                            Value::Object(Map::new())
                        } else {
                            call.arguments
                        };
                        match self.service.dispatch_action(&call.action, args) {
                            Ok((result, mutated)) => {
                                if is_switch_action
                                    && result.get("applied").and_then(Value::as_bool) == Some(true)
                                {
                                    ptyd_handoff_payload = Some(result.clone());
                                }
                                (Envelope::ResOk { id, result }, mutated)
                            }
                            Err(err) => {
                                // `ConfirmationRequired` persisted a pending handoff and
                                // `CommandFailed` updated profile/tunnel status in SQLite,
                                // so still refresh `StateTable` projections!
                                let persisted = matches!(
                                    err,
                                    AuthError::ConfirmationRequired { .. }
                                        | AuthError::CommandFailed { .. }
                                );
                                (
                                    Envelope::ResErr {
                                        id,
                                        error: err.to_error_object(),
                                    },
                                    persisted,
                                )
                            }
                        }
                    }
                    Ok(call) => (
                        Envelope::ResErr {
                            id,
                            error: AuthError::InvalidParams(format!(
                                "unexpected target service_id '{}', expected '{AUTH_SERVICE_ID}'",
                                call.service_id
                            ))
                            .to_error_object(),
                        },
                        false,
                    ),
                    Err(err) => (
                        Envelope::ResErr {
                            id,
                            error: AuthError::InvalidParams(format!(
                                "invalid service.call params: {err}"
                            ))
                            .to_error_object(),
                        },
                        false,
                    ),
                };

                // Publish cached snapshots before the reply so observers see consistent state.
                // Nested service.health/state.get RPCs run after the reply so they cannot delay it.
                // The follow-up publish writes only fleet.health; rewriting host.local after the
                // reply would make a later read-only call look like a StateTable mutation.
                if should_publish {
                    let _ = self.publish_state_snapshots();
                }
                write_frame(&mut self.stream, &reply, self.max_frame_bytes)?;
                if should_publish {
                    self.refresh_fleet_health_inputs();
                    let _ = self.publish_fleet_health_snapshot();
                }
                if let Some(ref switch_res) = ptyd_handoff_payload {
                    self.dispatch_ptyd_auth_handoff(switch_res);
                }
            }
            _ => {}
        }
        Ok(None)
    }

    fn handle_config_changed(&mut self, params: &Map<String, Value>) -> Result<(), AuthError> {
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
            self.request_config_refresh(ConfigSyncKey::EnabledProviders)?;
        }
        if refresh_confirm {
            self.request_config_refresh(ConfigSyncKey::SwitchConfirm)?;
        }
        Ok(())
    }
}

fn sync_config_from_hub<K: KeychainBackend>(
    client: &mut CtlClient<UnixStream>,
    service: &mut AuthService<K>,
) -> Result<(), AuthError> {
    let mut enabled_params = Map::new();
    enabled_params.insert(
        "key".to_owned(),
        Value::String("auth.enabled_providers".to_owned()),
    );
    let enabled_res = client.call("config.get", enabled_params)?;
    if enabled_res.get("found").and_then(Value::as_bool) == Some(true) {
        if let Some(val) = enabled_res.get("value") {
            service.apply_enabled_providers_value(val)?;
        }
    }

    let mut confirm_params = Map::new();
    confirm_params.insert(
        "key".to_owned(),
        Value::String("auth.switch_confirm".to_owned()),
    );
    let confirm_res = client.call("config.get", confirm_params)?;
    if confirm_res.get("found").and_then(Value::as_bool) == Some(true) {
        if let Some(val) = confirm_res.get("value") {
            service.apply_switch_confirm_value(val)?;
        }
    }

    Ok(())
}
