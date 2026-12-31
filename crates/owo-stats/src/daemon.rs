//! Single-threaded, zero-wakeup-when-parked `owod.sock` daemon loop for `owo-stats`.
//!
//! - Connects strictly outbound to `~/.owo/global/run/owod.sock` (zero side sockets, zero network).
//! - Uses a persistent OS `kqueue` (macOS) / `poll(2)` (POSIX) reactor paired with a non-blocking
//!   self-pipe [`WakeHandle`] for clean signal/shutdown interruption.
//! - When `hw.display_active == false` or Tier 0 is hidden, waits with `NULL` (`kqueue`) / `-1`
//!   (`poll`) timeout — guaranteeing **0 timer wakeups** and **0.0% idle CPU** (App Nap safe).
//! - Pushes Boring Tier 0 `fallback` cards to `owo-hw-broker` via `service.call("hw", "lease_acquire")`
//!   and `service.call("hw", "draw")` with non-blocking request correlation so incoming `state.delta`,
//!   `Ping`, and `service.call("stats", ...)` frames are never dropped or deadlocked.

use std::collections::HashMap;
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use owo_ctl::{
    drain_wake_fd, AudioPolicy, BackoffConfig, Clock, CtlError, DaemonHost, DaemonSessionState,
    DaemonStepError, Envelope, ErrorCode, ErrorObject, EventReactor, HelloParams, HostEvent,
    HwDisplayClient, HwDisplayIntent, PeerAuthPolicy, PollEvent, ProductDaemonRunner, ReactorFd,
    ReactorOptions, ReactorStep, RegisterParams, RunnerExit, ServiceCallParams, SessionExit,
    StateDeltaParams, StateEntry, StateGetParams, StateGetResult, StepAction, SyncStep, WakePipe,
    WakePipeWaker, FALLBACK_LEASE_TTL_MS, FEATURE_RPC_CANCEL,
};
use serde_json::{json, Map, Value};

use crate::card::{StatsCardFrame, StatsCardPalette, FALLBACK_TIER};
use crate::error::StatsError;
use crate::gate::{
    build_ability_manifest, to_json_map, CardSink, DisplayGateState, StatsConfig, StatsEngine,
    WaitTimeout, HW_SERVICE_ID, SERVICE_ID,
};
use crate::metrics::MetricsSampler;

/// Tier 0 `fallback` lease renewal TTL (`60 s`, renewed once `< 30 s` remain).
const FALLBACK_LEASE_RENEW_MARGIN_MS: u64 = owo_ctl::FALLBACK_LEASE_RENEW_MARGIN_MS;

/// Non-blocking self-pipe wake handle allowing clean shutdown without polling timers.
#[derive(Clone, Debug)]
pub struct WakeHandle {
    waker: WakePipeWaker,
    shutdown: Arc<AtomicBool>,
}

impl WakeHandle {
    /// Signals shutdown and wakes the reactor immediately with 1 byte on the self-pipe.
    pub fn wake(&self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.waker.wake();
    }

    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// Returns the raw write descriptor for async-signal-safe `SIGINT`/`SIGTERM` handlers.
    #[must_use]
    pub fn raw_write_fd(&self) -> RawFd {
        self.waker.raw_fd()
    }
}

/// Pair of reactor wake-pipe + [`WakeHandle`] created by [`create_wake_pair`].
pub struct WakePair {
    pub read_fd: WakePipe,
    pub handle: WakeHandle,
}

/// Creates a `FD_CLOEXEC | O_NONBLOCK` self-pipe for zero-timer shutdown wakeup.
pub fn create_wake_pair() -> Result<WakePair, StatsError> {
    let pipe = WakePipe::new()?;
    let waker = pipe.waker();
    Ok(WakePair {
        read_fd: pipe,
        handle: WakeHandle {
            waker,
            shutdown: Arc::new(AtomicBool::new(false)),
        },
    })
}

/// Event returned by [`Reactor::wait`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReactorReady {
    pub socket_readable: bool,
    pub socket_hangup: bool,
    pub woken: bool,
    pub timed_out: bool,
}

/// Persistent single-threaded OS reactor backed by [`owo_ctl::EventReactor`] supporting true
/// `Indefinite` (`NULL` / `-1`) waits with **0 kernel timer wakeups** when parked.
pub struct Reactor {
    inner: EventReactor,
    socket_fd: RawFd,
    wake_pipe: WakePipe,
    extra_wake_fd: Option<RawFd>,
    events: Vec<PollEvent>,
}

impl Reactor {
    const TOK_SOCKET: usize = 1;
    const TOK_WAKE: usize = 2;
    const TOK_EXTRA_WAKE: usize = 3;

    /// Creates a reactor monitoring `socket_fd` and `wake_pipe` for readability.
    pub fn new(socket_fd: RawFd, wake_pipe: WakePipe) -> Result<Self, StatsError> {
        let mut inner = EventReactor::new()?;
        inner.register_read(socket_fd, Self::TOK_SOCKET)?;
        if let Err(err) = inner.register_read(wake_pipe.read_fd(), Self::TOK_WAKE) {
            let _ = inner.deregister(socket_fd);
            return Err(StatsError::Ctl(err));
        }
        Ok(Self {
            inner,
            socket_fd,
            wake_pipe,
            extra_wake_fd: None,
            events: Vec::with_capacity(4),
        })
    }

    /// Registers an additional wake descriptor (such as [`owo_ctl::SignalWake::read_fd`]).
    pub fn register_extra_wake(&mut self, fd: RawFd) -> Result<(), StatsError> {
        self.inner.register_read(fd, Self::TOK_EXTRA_WAKE)?;
        self.extra_wake_fd = Some(fd);
        Ok(())
    }

    /// Waits for `socket_fd`, `wake_pipe`, or `timeout`.
    ///
    /// When `timeout == WaitTimeout::Indefinite`, passes `NULL` (`kevent`) / `-1` (`poll`) so
    /// the kernel arms **zero** timers and produces **0 wakeups** while parked.
    pub fn wait(&mut self, timeout: WaitTimeout) -> Result<ReactorReady, StatsError> {
        let opt_timeout = match timeout {
            WaitTimeout::Indefinite => None,
            WaitTimeout::After(dur) => Some(dur),
        };
        let started = opt_timeout.map(|_| Instant::now());
        let n = self.inner.wait(&mut self.events, opt_timeout)?;
        if n == 0 {
            if self.wake_pipe.drain() || self.extra_wake_fd.is_some_and(drain_wake_fd) {
                return Ok(ReactorReady {
                    woken: true,
                    ..ReactorReady::default()
                });
            }
            let timed_out = matches!(
                (opt_timeout, started),
                (Some(dur), Some(t0)) if t0.elapsed() >= dur
            );
            return Ok(ReactorReady {
                timed_out,
                ..ReactorReady::default()
            });
        }

        let mut ready = ReactorReady::default();
        for ev in &self.events {
            if ev.token == Self::TOK_SOCKET {
                if ev.readable {
                    ready.socket_readable = true;
                }
                if ev.hangup {
                    ready.socket_hangup = true;
                }
            } else if ev.token == Self::TOK_WAKE {
                let _ = self.wake_pipe.drain();
                ready.woken = true;
            } else if ev.token == Self::TOK_EXTRA_WAKE {
                if let Some(fd) = self.extra_wake_fd {
                    let _ = drain_wake_fd(fd);
                }
                ready.woken = true;
            }
        }
        Ok(ready)
    }

    /// Total number of underlying [`EventReactor::wait`] returns observed by this reactor.
    #[must_use]
    pub const fn wakeups(&self) -> u64 {
        self.inner.wakeups()
    }
}

impl Drop for Reactor {
    fn drop(&mut self) {
        let _ = self.inner.deregister(self.socket_fd);
        let _ = self.inner.deregister(self.wake_pipe.read_fd());
        if let Some(fd) = self.extra_wake_fd {
            let _ = self.inner.deregister(fd);
        }
    }
}

/// Outbound RPC tracked across the single non-blocking `owod.sock` stream.
enum PendingRpc {
    HwLeaseAcquire {
        pending_frame: StatsCardFrame,
    },
    HwDraw {
        lease_id: String,
        used_external: bool,
    },
    StateSync {
        reply_to_req_id: u64,
    },
}

/// Non-blocking `owod.sock` card sink translating `show_card` into `hw.lease_acquire` (Tier 0
/// `fallback`) + `hw.draw` (`DrawCmd` batch).
struct OwodHwCardSink<'a> {
    host: &'a mut DaemonHost<UnixStream>,
    pending_rpcs: &'a mut HashMap<u64, PendingRpc>,
    owned_lease_id: &'a mut Option<String>,
    lease_expires_mono_ms: &'a mut u64,
    failed_external_lease_id: &'a mut Option<String>,
    hw_client: &'a mut HwDisplayClient,
    now_mono_ms: u64,
}

impl CardSink for OwodHwCardSink<'_> {
    fn show_card(
        &mut self,
        frame: &StatsCardFrame,
        gate: &DisplayGateState,
    ) -> Result<(), StatsError> {
        let now = self.now_mono_ms;

        if let Some(lid) = self.owned_lease_id.clone() {
            if gate.active_tier == Some(FALLBACK_TIER)
                && gate.active_lease_id.as_deref() != Some(lid.as_str())
            {
                *self.owned_lease_id = None;
                *self.lease_expires_mono_ms = 0;
            } else if now.saturating_add(FALLBACK_LEASE_RENEW_MARGIN_MS)
                < *self.lease_expires_mono_ms
            {
                return send_hw_draw_req(self.host, self.pending_rpcs, &lid, false, frame);
            }
        }

        if self.owned_lease_id.is_none() && gate.active_tier == Some(FALLBACK_TIER) {
            if let Some(ref active_lid) = gate.active_lease_id {
                if self.failed_external_lease_id.as_deref() != Some(active_lid.as_str()) {
                    return send_hw_draw_req(self.host, self.pending_rpcs, active_lid, true, frame);
                }
            }
        }

        send_hw_lease_acquire_req(
            self.host,
            self.pending_rpcs,
            self.hw_client,
            self.now_mono_ms,
            frame.clone(),
        )
    }
}

struct StatsLoopState<M: MetricsSampler> {
    engine: StatsEngine,
    sync_cadence_from_hub: bool,
    sampler: M,
    clock: Arc<dyn Clock + Send + Sync>,
    pending_rpcs: HashMap<u64, PendingRpc>,
    owned_lease_id: Option<String>,
    lease_expires_mono_ms: u64,
    failed_external_lease_id: Option<String>,
    hw_client: HwDisplayClient,
}

/// Live outbound-only `owod.sock` daemon running [`StatsEngine`] with zero timer wakeups when
/// `hw.display_active == false` or Tier 0 is hidden.
pub struct StatsDaemon<M: MetricsSampler> {
    state: StatsLoopState<M>,
    host: DaemonHost<UnixStream>,
    wake_pipe: WakePipe,
    extra_wake_fd: Option<RawFd>,
    wake_handle: WakeHandle,
    wakeups_counter: std::sync::atomic::AtomicU64,
}

impl<M: MetricsSampler> StatsDaemon<M> {
    /// Connects to `owod.sock`, completes `hello`, runs initial `state.watch` (capturing
    /// `hw.display_active` and `ptyd.overview`), registers `service_id = "stats"`, and publishes
    /// initial `stats.card` state.
    pub fn connect(
        socket_path: &Path,
        connect_timeout: Duration,
        config: StatsConfig,
        sampler: M,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<(Self, WakeHandle), StatsError> {
        Self::connect_with_cadence_sync(socket_path, connect_timeout, config, false, sampler, clock)
    }

    /// Same as [`Self::connect`], optionally syncing `stats.cadence_ms` from `owod` config when
    /// no explicit CLI `--cadence-ms` override was supplied.
    pub fn connect_with_cadence_sync(
        socket_path: &Path,
        connect_timeout: Duration,
        config: StatsConfig,
        sync_cadence_from_hub: bool,
        sampler: M,
        clock: Arc<dyn Clock + Send + Sync>,
    ) -> Result<(Self, WakeHandle), StatsError> {
        let mut session_state = DaemonSessionState::new();
        Self::connect_with_session_state(
            socket_path,
            connect_timeout,
            config,
            sync_cadence_from_hub,
            sampler,
            clock,
            &mut session_state,
        )
    }

    fn connect_with_session_state(
        socket_path: &Path,
        connect_timeout: Duration,
        config: StatsConfig,
        sync_cadence_from_hub: bool,
        sampler: M,
        clock: Arc<dyn Clock + Send + Sync>,
        session_state: &mut DaemonSessionState,
    ) -> Result<(Self, WakeHandle), StatsError> {
        let wake_pair = create_wake_pair()?;
        let pid = std::process::id().max(1);
        let hello = HelloParams::product(
            SERVICE_ID,
            env!("CARGO_PKG_VERSION"),
            &["commands", "state.publish"],
            &[FEATURE_RPC_CANCEL],
        );
        let (host, engine) = DaemonHost::connect_and_init_with_state(
            socket_path,
            connect_timeout,
            &PeerAuthPolicy::default(),
            &hello,
            session_state,
            |host| -> Result<StatsEngine, StatsError> {
                host.set_drain_unexpected_stream_fds(true);

                let mut engine = StatsEngine::new(config);
                let watch_out = match host.watch_state_with_cursor(None, None, None) {
                    Ok(out) => out,
                    Err(_) if host.has_pending_exit() => return Ok(engine),
                    Err(err) => return Err(StatsError::Ctl(err)),
                };
                let sub_out = match host.subscribe_events_with_cursor(vec!["config.changed".to_owned()]) {
                    Ok(out) => out,
                    Err(_) if host.has_pending_exit() => return Ok(engine),
                    Err(err) => return Err(StatsError::Ctl(err)),
                };

                let _ = engine.apply_state_snapshot(&watch_out.result.snapshot);
                if sub_out.resync_required {
                    match host.resync_state_and_config(&[(None, None)]) {
                        Ok(snap) => {
                            let _ = engine.apply_state_snapshot(&snap.state_entries);
                        }
                        Err(_) if host.has_pending_exit() => return Ok(engine),
                        Err(err) if owo_ctl::is_security_error(&err) => {
                            return Err(StatsError::Ctl(err));
                        }
                        Err(_) => {}
                    }
                }

                let mut applied_config_rev = host.hello().snapshot.config_rev;
                let mut initial_apply_err: Option<(Option<u64>, String)> = None;
                if sync_cadence_from_hub {
                    match host.call("config.get", Map::new()) {
                        Ok(cfg_res) => {
                            let cfg_rev = cfg_res.get("config_rev").and_then(Value::as_u64);
                            let cfg_map_opt = cfg_res.get("config").and_then(Value::as_object);
                            if let Some(cfg_map) = cfg_map_opt {
                                engine.set_card_palette(resolve_card_palette_from_config(cfg_map));
                            }
                            let cadence_val = if let Some(cfg_map) = cfg_map_opt {
                                cfg_map.get("stats.cadence_ms")
                            } else if cfg_res.get("found").and_then(Value::as_bool) == Some(true) {
                                cfg_res.get("value")
                            } else {
                                None
                            };
                            if let Some(cadence_val) = cadence_val {
                                if let Some(ms) = cadence_val.as_u64() {
                                    match engine.set_cadence_ms(ms, clock.now_ms()) {
                                        Ok(_) => {
                                            if let Some(r) = cfg_rev {
                                                applied_config_rev = applied_config_rev.max(r);
                                            }
                                        }
                                        Err(err) => {
                                            initial_apply_err = Some((cfg_rev, err.to_string()));
                                        }
                                    }
                                } else {
                                    initial_apply_err = Some((
                                        cfg_rev,
                                        format!("invalid stats.cadence_ms value: {cadence_val}"),
                                    ));
                                }
                            } else if let Some(r) = cfg_rev {
                                applied_config_rev = applied_config_rev.max(r);
                            }
                        }
                        Err(_) if host.has_pending_exit() => return Ok(engine),
                        Err(err) if owo_ctl::is_security_error(&err) => {
                            return Err(StatsError::Ctl(err));
                        }
                        Err(_) => {}
                    }
                }

                let reg = RegisterParams {
                    service_id: SERVICE_ID.to_owned(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    pid,
                    host_id: None,
                    capabilities: vec!["commands".into(), "state.publish".into()],
                    abilities: build_ability_manifest(),
                    extra: Map::new(),
                };
                if let Err(err) = host.register(&reg).map(|_| ()) {
                    if host.has_pending_exit() {
                        return Ok(engine);
                    }
                    return Err(StatsError::Ctl(err));
                }

                let pub_params = engine.build_state_publication()?;
                host.send_notify("state.publish", to_json_map(&pub_params)?)?;
                if let Some((failed_rev, err_msg)) = initial_apply_err {
                    let _ = host.publish_config_apply_error(SERVICE_ID, failed_rev, &err_msg);
                } else {
                    let _ = host.publish_config_applied(SERVICE_ID, applied_config_rev);
                }
                Ok(engine)
            },
        )?;

        let external_handle = wake_pair.handle.clone();
        let mut hw_client = HwDisplayClient::new(
            SERVICE_ID,
            i32::try_from(std::process::id()).unwrap_or(1).max(1),
            1,
            FALLBACK_TIER,
            FALLBACK_LEASE_TTL_MS,
            AudioPolicy::Allow,
        );
        hw_client.set_gate_kind(owo_ctl::DisplayClientGate::Active);

        let daemon = Self {
            state: StatsLoopState {
                engine,
                sync_cadence_from_hub,
                sampler,
                clock,
                pending_rpcs: HashMap::new(),
                owned_lease_id: None,
                lease_expires_mono_ms: 0,
                failed_external_lease_id: None,
                hw_client,
            },
            host,
            wake_pipe: wake_pair.read_fd,
            extra_wake_fd: None,
            wake_handle: wake_pair.handle,
            wakeups_counter: std::sync::atomic::AtomicU64::new(0),
        };
        Ok((daemon, external_handle))
    }

    /// Runs the single-threaded event loop until shutdown, `lifecycle.quit`, `hub.draining`,
    /// or hub disconnect.
    ///
    /// Strictly parks with `WaitTimeout::Indefinite` (`0` timer wakeups) whenever
    /// `hw.display_active == false` or Tier 0 is hidden.
    pub fn run(&mut self) -> Result<(), StatsError> {
        let _ = self.run_session()?;
        Ok(())
    }

    /// Runs one connected session and returns a [`SessionExit`] suitable for
    /// [`owo_ctl::ProductDaemonRunner`].
    pub fn run_session(&mut self) -> Result<SessionExit, StatsError> {
        let shutdown = Arc::clone(&self.wake_handle.shutdown);
        self.run_session_with_shutdown(&shutdown)
    }

    fn run_session_with_shutdown(
        &mut self,
        shutdown: &AtomicBool,
    ) -> Result<SessionExit, StatsError> {
        if let Some(exit) = self.host.take_pending_exit() {
            return Ok(exit);
        }
        self.wakeups_counter.store(0, Ordering::Release);
        let extra_fds: Vec<ReactorFd> = self
            .extra_wake_fd
            .into_iter()
            .map(|fd| ReactorFd {
                fd,
                token: 1,
                drain_wake: true,
            })
            .collect();
        let state = &mut self.state;
        let wake_handle = &self.wake_handle;

        let outcome = self.host.run_reactor_with_options::<StatsError, _, _>(
            shutdown,
            ReactorOptions {
                wake_fd: Some(self.wake_pipe.read_fd()),
                extra_fds: &extra_fds,
                wakeups_counter: Some(&self.wakeups_counter),
            },
            |_| {},
            |host, step| match step {
                ReactorStep::Tick => {
                    if wake_handle.is_shutdown() {
                        return Ok(StepAction::Exit(SessionExit::Shutdown));
                    }
                    let now = state.clock.now_ms();
                    if state.engine.next_wait_timeout(now) == WaitTimeout::After(Duration::ZERO)
                        && state.run_tick_if_due(host, now)?
                    {
                        state.publish_state_notify(host)?;
                    }
                    let timeout = match state.engine.next_wait_timeout(state.clock.now_ms()) {
                        WaitTimeout::Indefinite => None,
                        WaitTimeout::After(dur) => Some(dur),
                    };
                    Ok(StepAction::Wait(timeout))
                }
                ReactorStep::ExtraFd { .. } => {
                    if wake_handle.is_shutdown() || shutdown.load(Ordering::Acquire) {
                        Ok(StepAction::Exit(SessionExit::Shutdown))
                    } else {
                        Ok(StepAction::Continue)
                    }
                }
                ReactorStep::Event(ev) => match state.handle_host_event(host, ev)? {
                    Some(exit) => Ok(StepAction::Exit(exit)),
                    None => Ok(StepAction::Continue),
                },
            },
        )?;
        self.wakeups_counter.store(outcome.wakeups, Ordering::Release);
        Ok(outcome.exit)
    }

    /// Runs `owo-stats` with automatic hub reconnection via [`owo_ctl::ProductDaemonRunner`],
    /// preserving the zero-wakeup parked kqueue loop while connected and exiting cleanly only on
    /// `shutdown` / `lifecycle.quit` (or returning `Err` on fatal/security errors).
    pub fn run_reconnecting(
        socket_path: &Path,
        config: StatsConfig,
        sync_cadence_from_hub: bool,
        sampler_factory: impl FnMut() -> M,
        clock: Arc<dyn Clock + Send + Sync>,
        shutdown: &AtomicBool,
        signal_wake_fd: Option<&AtomicI32>,
    ) -> Result<(), StatsError> {
        Self::run_reconnecting_inner(
            socket_path,
            config,
            sync_cadence_from_hub,
            sampler_factory,
            clock,
            shutdown,
            signal_wake_fd,
            None,
        )
    }

    /// Runs `owo-stats` with automatic hub reconnection and an optional [`owo_ctl::SignalWake`]
    /// read descriptor registered directly on the reactor for `0 Hz` idle waits.
    pub fn run_reconnecting_with_wake(
        socket_path: &Path,
        config: StatsConfig,
        sync_cadence_from_hub: bool,
        sampler_factory: impl FnMut() -> M,
        clock: Arc<dyn Clock + Send + Sync>,
        shutdown: &AtomicBool,
        wake_read_fd: Option<RawFd>,
    ) -> Result<(), StatsError> {
        Self::run_reconnecting_inner(
            socket_path,
            config,
            sync_cadence_from_hub,
            sampler_factory,
            clock,
            shutdown,
            None,
            wake_read_fd,
        )
    }

    // Why: reconnect inner keeps socket, config, sampler, clock, shutdown, signal wake, and wake FD as separate session inputs.
    #[allow(clippy::too_many_arguments)]
    fn run_reconnecting_inner(
        socket_path: &Path,
        config: StatsConfig,
        sync_cadence_from_hub: bool,
        mut sampler_factory: impl FnMut() -> M,
        clock: Arc<dyn Clock + Send + Sync>,
        shutdown: &AtomicBool,
        signal_wake_fd: Option<&AtomicI32>,
        wake_read_fd: Option<RawFd>,
    ) -> Result<(), StatsError> {
        let mut last_logged_err: Option<String> = None;
        let mut runner = ProductDaemonRunner::new_uptime(
            BackoffConfig::default(),
            0x5354_4154_u64 ^ u64::from(std::process::id()),
        )
        .with_socket_path(socket_path);

        let mut ctx = ();
        let exit = runner.run_stateful(
            shutdown,
            &mut ctx,
            |(), session_state| {
                match Self::connect_with_session_state(
                    socket_path,
                    Duration::from_secs(5),
                    config,
                    sync_cadence_from_hub,
                    sampler_factory(),
                    Arc::clone(&clock),
                    session_state,
                ) {
                    Ok(pair) => {
                        last_logged_err = None;
                        Ok(pair)
                    }
                    Err(StatsError::Ctl(err)) => {
                        let msg = err.to_string();
                        if last_logged_err.as_deref() != Some(msg.as_str()) {
                            eprintln!("owo-stats: hub connect/register failed: {msg}");
                            last_logged_err = Some(msg);
                        }
                        Err(DaemonStepError::Ctl(err))
                    }
                    Err(err) => Err(DaemonStepError::Fatal(err)),
                }
            },
            |(), session_state, (mut daemon, wake_handle)| {
                daemon.extra_wake_fd = wake_read_fd;
                if let Some(slot) = signal_wake_fd {
                    slot.store(wake_handle.raw_write_fd(), Ordering::Release);
                    if shutdown.load(Ordering::Acquire) {
                        wake_handle.wake();
                    }
                }
                let res = daemon.run_session_with_shutdown(shutdown);
                daemon.host.save_session_state(session_state);
                if let Some(slot) = signal_wake_fd {
                    slot.store(-1, Ordering::Release);
                }
                drop(wake_handle);
                match res {
                    Ok(exit) => Ok(exit),
                    Err(StatsError::Ctl(err)) if err.is_peer_closed() => {
                        Ok(SessionExit::Disconnected)
                    }
                    Err(StatsError::Ctl(err)) => Err(DaemonStepError::Ctl(err)),
                    Err(err) => Err(DaemonStepError::Fatal(err)),
                }
            },
        )?;

        if exit == RunnerExit::SecurityHalted {
            return Err(StatsError::Ctl(CtlError::PeerAuth(
                runner.last_error().map_or_else(
                    || "hub peer security check failed".to_owned(),
                    ToString::to_string,
                ),
            )));
        }
        Ok(())
    }

    /// Immutable reference to the underlying [`StatsEngine`].
    #[must_use]
    pub const fn engine(&self) -> &StatsEngine {
        &self.state.engine
    }

    /// Total number of [`EventReactor::wait`] returns observed by this daemon session.
    #[must_use]
    pub fn reactor_wakeups(&self) -> u64 {
        self.wakeups_counter.load(Ordering::Acquire)
    }
}

impl<M: MetricsSampler> StatsLoopState<M> {
    fn sync_lease_tracking_with_gate(&mut self) {
        let gate = self.engine.gate();
        if !gate.active {
            self.owned_lease_id = None;
            self.lease_expires_mono_ms = 0;
        } else if gate.active_tier == Some(FALLBACK_TIER) {
            if let Some(ref owned) = self.owned_lease_id {
                if gate.active_lease_id.as_deref() != Some(owned.as_str()) {
                    self.owned_lease_id = None;
                    self.lease_expires_mono_ms = 0;
                }
            }
        }
        if gate.active_lease_id.as_deref() != self.failed_external_lease_id.as_deref() {
            self.failed_external_lease_id = None;
        }
    }

    fn run_tick_if_due(
        &mut self,
        host: &mut DaemonHost<UnixStream>,
        now_mono_ms: u64,
    ) -> Result<bool, StatsError> {
        let mut sink = OwodHwCardSink {
            host,
            pending_rpcs: &mut self.pending_rpcs,
            owned_lease_id: &mut self.owned_lease_id,
            lease_expires_mono_ms: &mut self.lease_expires_mono_ms,
            failed_external_lease_id: &mut self.failed_external_lease_id,
            hw_client: &mut self.hw_client,
            now_mono_ms,
        };
        self.engine
            .tick_if_due(now_mono_ms, &mut self.sampler, &mut sink)
    }

    fn apply_config_changed(
        &mut self,
        host: &mut DaemonHost<UnixStream>,
        payload: &Map<String, Value>,
    ) -> Result<(), StatsError> {
        let rev = payload.get("config_rev").and_then(Value::as_u64);
        let touches_display = payload
            .get("changed_keys")
            .and_then(Value::as_array)
            .is_some_and(|keys| {
                keys.iter().any(|k| {
                    matches!(
                        k.as_str(),
                        Some("display.biome" | "display.color_scheme" | "display.custom_palette")
                    )
                })
            });
        let touches_cadence = payload
            .get("changed_keys")
            .and_then(Value::as_array)
            .is_some_and(|keys| {
                keys.iter()
                    .any(|k| k.as_str() == Some("stats.cadence_ms"))
            });
        let need_cadence = touches_cadence && self.sync_cadence_from_hub;
        if touches_display || need_cadence {
            match host.call("config.get", Map::new()) {
                Ok(cfg_res) => {
                    let eff_rev = cfg_res
                        .get("config_rev")
                        .and_then(Value::as_u64)
                        .or(rev);
                    let cfg_map_opt = cfg_res.get("config").and_then(Value::as_object);
                    if touches_display {
                        if let Some(cfg_map) = cfg_map_opt {
                            self.engine
                                .set_card_palette(resolve_card_palette_from_config(cfg_map));
                        }
                    }
                    if need_cadence {
                        let cadence_val = cfg_map_opt
                            .and_then(|m| m.get("stats.cadence_ms"))
                            .or_else(|| {
                                (cfg_res.get("found").and_then(Value::as_bool) == Some(true))
                                    .then(|| cfg_res.get("value"))
                                    .flatten()
                            });
                        if let Some(val) = cadence_val {
                            if let Some(ms) = val.as_u64() {
                                match self.engine.set_cadence_ms(ms, self.clock.now_ms()) {
                                    Ok(_) => {
                                        self.publish_state_notify(host)?;
                                        if let Some(r) = eff_rev {
                                            let _ = host.publish_config_applied(SERVICE_ID, r);
                                        }
                                    }
                                    Err(err) => {
                                        let _ = host.publish_config_apply_error(
                                            SERVICE_ID,
                                            eff_rev,
                                            &err.to_string(),
                                        );
                                    }
                                }
                            } else {
                                let _ = host.publish_config_apply_error(
                                    SERVICE_ID,
                                    eff_rev,
                                    &format!("invalid stats.cadence_ms value: {val}"),
                                );
                            }
                        } else if let Some(r) = eff_rev {
                            let _ = host.publish_config_applied(SERVICE_ID, r);
                        }
                    } else if let Some(r) = eff_rev {
                        let _ = host.publish_config_applied(SERVICE_ID, r);
                    }
                }
                Err(err) => {
                    if owo_ctl::is_security_error(&err) {
                        return Err(StatsError::Ctl(err));
                    }
                    let _ = host.publish_config_apply_error(SERVICE_ID, rev, &err.to_string());
                }
            }
        } else if let Some(r) = rev {
            let _ = host.publish_unrelated_config_rev_if_clean(SERVICE_ID, r);
        }
        Ok(())
    }

    fn resync_from_hub(&mut self, host: &mut DaemonHost<UnixStream>) -> Result<(), StatsError> {
        let snap = host.resync_state_and_config(&[(None, None)])?;
        if self.engine.apply_state_snapshot(&snap.state_entries) {
            self.sync_lease_tracking_with_gate();
            self.publish_state_notify(host)?;
        }
        if let Some(cfg_map) = snap.config.as_ref() {
            self.engine
                .set_card_palette(resolve_card_palette_from_config(cfg_map));
        }
        if self.sync_cadence_from_hub {
            if let Some(ms_val) = snap.config.as_ref().and_then(|c| c.get("stats.cadence_ms")) {
                if let Some(ms) = ms_val.as_u64() {
                    match self.engine.set_cadence_ms(ms, self.clock.now_ms()) {
                        Ok(_) => {
                            self.publish_state_notify(host)?;
                        }
                        Err(err) => {
                            let _ = host.publish_config_apply_error(
                                SERVICE_ID,
                                snap.config_rev,
                                &err.to_string(),
                            );
                            return Ok(());
                        }
                    }
                } else {
                    let _ = host.publish_config_apply_error(
                        SERVICE_ID,
                        snap.config_rev,
                        &format!("invalid stats.cadence_ms value: {ms_val}"),
                    );
                    return Ok(());
                }
            } else if snap.config.is_some() {
                // Reset to default cadence when `stats.cadence_ms` was removed/reverted.
                let default_ms = StatsConfig::default().cadence_ms;
                if self
                    .engine
                    .set_cadence_ms(default_ms, self.clock.now_ms())
                    .is_ok()
                {
                    self.publish_state_notify(host)?;
                }
            }
        }
        if let Some(rev) = snap.config_rev {
            let _ = host.publish_config_applied(SERVICE_ID, rev);
        }
        Ok(())
    }

    fn handle_host_event(
        &mut self,
        host: &mut DaemonHost<UnixStream>,
        ev: HostEvent,
    ) -> Result<Option<SessionExit>, StatsError> {
        match ev {
            HostEvent::Exit(exit) => Ok(Some(exit)),
            HostEvent::Notify {
                method,
                params,
                sync,
                ..
            } => {
                if matches!(sync, SyncStep::ResyncRequired) {
                    self.resync_from_hub(host)?;
                } else if method == "state.delta" {
                    if let Ok(delta) =
                        serde_json::from_value::<StateDeltaParams>(Value::Object(params))
                    {
                        if self.engine.apply_state_delta(&delta) {
                            self.sync_lease_tracking_with_gate();
                            self.publish_state_notify(host)?;
                        }
                    }
                } else if let Some(payload) =
                    owo_ctl::extract_config_changed_payload(&method, &params)
                {
                    self.apply_config_changed(host, payload)?;
                }
                Ok(None)
            }
            HostEvent::Request { id, method, params } => {
                if method == "service.call" {
                    self.handle_service_call(host, id, params)?;
                } else {
                    host.reply_err(
                        id,
                        ErrorObject::new(
                            ErrorCode::MethodNotFound,
                            format!("owo-stats does not handle direct method '{method}'"),
                        ),
                    )?;
                }
                Ok(None)
            }
            HostEvent::Response(Envelope::ResOk { id, result }) => {
                self.handle_rpc_ok(host, id, result)?;
                Ok(None)
            }
            HostEvent::Response(Envelope::ResErr { id, error }) => {
                self.handle_rpc_err(host, id, error)?;
                Ok(None)
            }
            HostEvent::Response(_) | HostEvent::StreamOpen(_) => Ok(None),
        }
    }

    fn handle_service_call(
        &mut self,
        host: &mut DaemonHost<UnixStream>,
        req_id: u64,
        params: Map<String, Value>,
    ) -> Result<(), StatsError> {
        let parsed = match owo_ctl::ForwardedServiceCall::from_params_map(params.clone()) {
            Ok(c) => c,
            Err(err) => {
                host.reply_err(req_id, err.to_error_object())?;
                return Ok(());
            }
        };
        if parsed.service_id != SERVICE_ID {
            host.reply_err(
                req_id,
                StatsError::InvalidParams(format!(
                    "unexpected target service_id '{}', expected '{SERVICE_ID}'",
                    parsed.service_id
                ))
                .to_error_object(),
            )?;
            return Ok(());
        }
        let normalized = parsed.action.strip_prefix("stats.").unwrap_or(&parsed.action);
        if normalized == "sync_state" {
            let get_params = to_json_map(&StateGetParams {
                service_id: None,
                key: None,
                host_id: None,
            })?;
            let get_req_id = host.send_request("state.get", get_params)?;
            self.pending_rpcs.insert(
                get_req_id,
                PendingRpc::StateSync {
                    reply_to_req_id: req_id,
                },
            );
            return Ok(());
        }

        let now = self.clock.now_ms();
        let mut state_dirty = false;
        let engine = &mut self.engine;
        let outcome = host.dispatch_service_call(params, |call| {
            match engine.dispatch_action(&call.action, &call.arguments, now) {
                Ok(out) => {
                    state_dirty = out.state_dirty;
                    Ok(out.result)
                }
                Err(err) => Err(err.to_error_object()),
            }
        });
        match outcome {
            Ok(result) => {
                if state_dirty {
                    self.publish_state_notify(host)?;
                }
                host.reply_ok(req_id, result)?;
            }
            Err(error) => {
                host.reply_err(req_id, error)?;
            }
        }
        Ok(())
    }

    fn handle_rpc_ok(
        &mut self,
        host: &mut DaemonHost<UnixStream>,
        id: u64,
        result: Map<String, Value>,
    ) -> Result<(), StatsError> {
        let Some(pending) = self.pending_rpcs.remove(&id) else {
            return Ok(());
        };
        match pending {
            PendingRpc::HwLeaseAcquire { pending_frame } => {
                if let Some(lid) = result.get("lease_id").and_then(Value::as_str) {
                    let ttl_ms = result
                        .get("ttl_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(FALLBACK_LEASE_TTL_MS);
                    let now = self.clock.now_ms();
                    self.owned_lease_id = Some(lid.to_owned());
                    self.hw_client.record_lease_acquired(lid.to_owned(), now);
                    self.lease_expires_mono_ms = now.saturating_add(ttl_ms);
                    self.failed_external_lease_id = None;

                    if self.engine.gate().is_tier0_visible() {
                        send_hw_draw_req(host, &mut self.pending_rpcs, lid, false, &pending_frame)?;
                    }
                }
            }
            PendingRpc::HwDraw { .. } => {}
            PendingRpc::StateSync { reply_to_req_id } => {
                let parsed: Result<StateGetResult, _> =
                    serde_json::from_value(Value::Object(result));
                let entries: Vec<StateEntry> = match parsed {
                    Ok(res) => res.entries,
                    Err(err) => {
                        host.reply_err(
                            reply_to_req_id,
                            StatsError::InvalidParams(format!("invalid state.get response: {err}"))
                                .to_error_object(),
                        )?;
                        return Ok(());
                    }
                };

                let changed = self.engine.apply_state_snapshot(&entries);
                self.sync_lease_tracking_with_gate();
                let now = self.clock.now_ms();
                let ticked =
                    if self.engine.next_wait_timeout(now) == WaitTimeout::After(Duration::ZERO) {
                        self.run_tick_if_due(host, now)?
                    } else {
                        false
                    };
                if changed || ticked {
                    self.publish_state_notify(host)?;
                }
                host.reply_ok(reply_to_req_id, to_json_map(&self.engine.status())?)?;
            }
        }
        Ok(())
    }

    fn handle_rpc_err(
        &mut self,
        host: &mut DaemonHost<UnixStream>,
        id: u64,
        error: ErrorObject,
    ) -> Result<(), StatsError> {
        let Some(pending) = self.pending_rpcs.remove(&id) else {
            return Ok(());
        };
        match pending {
            PendingRpc::HwLeaseAcquire { .. } => {
                self.owned_lease_id = None;
                self.lease_expires_mono_ms = 0;
                self.hw_client
                    .record_lease_acquire_failed(self.clock.now_ms());
            }
            PendingRpc::HwDraw {
                lease_id,
                used_external,
            } => {
                if matches!(
                    error.code,
                    ErrorCode::InvalidParams | ErrorCode::Conflict | ErrorCode::Unavailable
                ) {
                    if used_external {
                        self.failed_external_lease_id = Some(lease_id);
                    } else if self.owned_lease_id.as_deref() == Some(lease_id.as_str()) {
                        self.owned_lease_id = None;
                        self.lease_expires_mono_ms = 0;
                    }
                }
            }
            PendingRpc::StateSync { reply_to_req_id } => {
                host.reply_err(reply_to_req_id, error)?;
            }
        }
        Ok(())
    }

    fn publish_state_notify(&mut self, host: &mut DaemonHost<UnixStream>) -> Result<(), StatsError> {
        let pub_params = self.engine.build_state_publication()?;
        host.send_notify("state.publish", to_json_map(&pub_params)?)?;
        Ok(())
    }
}

fn send_hw_lease_acquire_req(
    host: &mut DaemonHost<UnixStream>,
    pending_rpcs: &mut HashMap<u64, PendingRpc>,
    hw_client: &mut HwDisplayClient,
    now_mono_ms: u64,
    pending_frame: StatsCardFrame,
) -> Result<(), StatsError> {
    for existing in pending_rpcs.values_mut() {
        if let PendingRpc::HwLeaseAcquire {
            pending_frame: slot,
        } = existing
        {
            *slot = pending_frame;
            return Ok(());
        }
    }

    let mut gate_payload = Map::new();
    gate_payload.insert("active".into(), json!(true));
    gate_payload.insert("active_tier".into(), json!(FALLBACK_TIER));
    let _ = hw_client.apply_display_payload(&gate_payload);
    let Some(HwDisplayIntent::LeaseAcquire(params)) = hw_client.plan_lease_acquire(now_mono_ms)
    else {
        return Ok(());
    };
    let args = serde_json::to_value(&params)
        .map_err(|err| StatsError::CardSink(format!("serialize hw.lease_acquire: {err}")))?;
    let Value::Object(args) = args else {
        return Err(StatsError::CardSink(
            "hw.lease_acquire params must serialize to an object".into(),
        ));
    };

    let call = ServiceCallParams {
        service_id: HW_SERVICE_ID.to_owned(),
        action: "lease_acquire".to_owned(),
        arguments: args,
        timeout_ms: Some(2_000),
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    }
    .with_auto_idempotency_key("stats-hw");
    let req_id = host.send_request("service.call", to_json_map(&call)?)?;
    pending_rpcs.insert(req_id, PendingRpc::HwLeaseAcquire { pending_frame });
    Ok(())
}

fn send_hw_draw_req(
    host: &mut DaemonHost<UnixStream>,
    pending_rpcs: &mut HashMap<u64, PendingRpc>,
    lease_id: &str,
    used_external: bool,
    frame: &StatsCardFrame,
) -> Result<(), StatsError> {
    let mut args = Map::new();
    args.insert("lease_id".into(), Value::String(lease_id.to_owned()));
    args.insert(
        "commands".into(),
        serde_json::to_value(&frame.draw_commands)
            .map_err(|err| StatsError::CardSink(format!("serialize DrawCmd batch: {err}")))?,
    );

    let call = ServiceCallParams {
        service_id: HW_SERVICE_ID.to_owned(),
        action: "draw".to_owned(),
        arguments: args,
        timeout_ms: Some(2_000),
        call_stack: Vec::new(),
        deadline_unix_ms: None,
        idempotency_key: None,
        target_host: None,
        approval_token: None,
    }
    .with_auto_idempotency_key("stats-hw");
    let req_id = host.send_request("service.call", to_json_map(&call)?)?;
    pending_rpcs.insert(
        req_id,
        PendingRpc::HwDraw {
            lease_id: lease_id.to_owned(),
            used_external,
        },
    );
    Ok(())
}

fn resolve_card_palette_from_config(cfg: &Map<String, Value>) -> StatsCardPalette {
    let biome = cfg
        .get("display.biome")
        .and_then(Value::as_str)
        .unwrap_or(owo_packs::DEFAULT_BIOME_ID);
    let scheme = cfg.get("display.color_scheme").and_then(Value::as_str);
    let custom = cfg
        .get("display.custom_palette")
        .filter(|v| v.is_object());
    StatsCardPalette::resolve(biome, scheme, custom)
}
