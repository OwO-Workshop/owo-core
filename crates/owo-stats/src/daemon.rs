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

use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

use owo_ctl::{
    BackoffConfig, ClientIdentity, Clock, CtlClient, CtlError, Envelope, ErrorCode, ErrorObject,
    FEATURE_RPC_CANCEL, HelloParams, MAX_FRAME_BYTES, MIN_PROTOCOL_VERSION, PROTOCOL_NAME,
    PROTOCOL_VERSION, PROTOCOL_VERSION_STR, PeerAuthPolicy, PeerRole, ProductDaemonRunner,
    RegisterParams, RunnerExit, ServiceCallParams, SessionExit, StateDeltaParams, StateEntry,
    StateGetParams, StateGetResult, StateWatchParams, StateWatchResult,
    parse_hub_draining_reconnect_ms, read_frame, set_fd_cloexec, write_frame,
};
use serde_json::{Map, Value, json};

use crate::card::{FALLBACK_TIER, StatsCardFrame};
use crate::error::StatsError;
use crate::gate::{
    CardSink, DisplayGateState, HW_SERVICE_ID, SERVICE_ID, StatsConfig, StatsEngine, WaitTimeout,
    build_ability_manifest, to_json_map,
};
use crate::metrics::MetricsSampler;

/// Tier 0 `fallback` lease renewal TTL (`60 s`, renewed once `< 30 s` remain).
const FALLBACK_LEASE_TTL_MS: u64 = 60_000;
const FALLBACK_LEASE_RENEW_MARGIN_MS: u64 = 30_000;

/// Non-blocking self-pipe wake handle allowing clean shutdown without polling timers.
#[derive(Debug)]
pub struct WakeHandle {
    write_fd: OwnedFd,
    shutdown: Arc<AtomicBool>,
}

impl WakeHandle {
    /// Signals shutdown and wakes the reactor immediately with 1 byte on the self-pipe.
    pub fn wake(&self) {
        self.shutdown.store(true, Ordering::Release);
        let byte: [u8; 1] = [1];
        // SAFETY: `write_fd` is an open non-blocking pipe write end; `byte` is valid stack memory.
        let _ = unsafe { libc::write(self.write_fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
    }

    #[must_use]
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// Returns the raw write descriptor for async-signal-safe `SIGINT`/`SIGTERM` handlers.
    #[must_use]
    pub fn raw_write_fd(&self) -> RawFd {
        self.write_fd.as_raw_fd()
    }
}

/// Pair of reactor read-end + [`WakeHandle`] created by [`create_wake_pair`].
pub struct WakePair {
    pub read_fd: OwnedFd,
    pub handle: WakeHandle,
}

/// Creates a `FD_CLOEXEC | O_NONBLOCK` self-pipe for zero-timer shutdown wakeup.
pub fn create_wake_pair() -> Result<WakePair, StatsError> {
    let mut fds: [libc::c_int; 2] = [-1, -1];
    // SAFETY: `fds` is a valid 2-element stack array.
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc < 0 {
        return Err(StatsError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `pipe()` succeeded, so both fds are freshly allocated valid descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

    set_fd_cloexec(read_fd.as_raw_fd())?;
    set_fd_cloexec(write_fd.as_raw_fd())?;
    set_fd_nonblock(read_fd.as_raw_fd())?;
    set_fd_nonblock(write_fd.as_raw_fd())?;

    Ok(WakePair {
        read_fd,
        handle: WakeHandle {
            write_fd,
            shutdown: Arc::new(AtomicBool::new(false)),
        },
    })
}

fn set_fd_nonblock(fd: RawFd) -> Result<(), StatsError> {
    // SAFETY: `fcntl(F_GETFL)` / `fcntl(F_SETFL)` on a valid owned descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(StatsError::Io(io::Error::last_os_error()));
    }
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if rc < 0 {
        return Err(StatsError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

/// Event returned by [`Reactor::wait`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReactorReady {
    pub socket_readable: bool,
    pub socket_hangup: bool,
    pub woken: bool,
    pub timed_out: bool,
}

/// Persistent single-threaded OS reactor (`kqueue` on macOS, `poll(2)` on POSIX) supporting
/// true `Indefinite` (`NULL` / `-1`) waits with **0 kernel timer wakeups** when parked.
pub struct Reactor {
    #[cfg(target_os = "macos")]
    kq_fd: OwnedFd,
    socket_fd: RawFd,
    wake_read_fd: OwnedFd,
}

impl Reactor {
    /// Creates a reactor monitoring `socket_fd` and `wake_read_fd` for readability.
    pub fn new(socket_fd: RawFd, wake_read_fd: OwnedFd) -> Result<Self, StatsError> {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: `kqueue()` takes no arguments and returns a new fd or `-1`.
            let raw = unsafe { libc::kqueue() };
            if raw < 0 {
                return Err(StatsError::Io(io::Error::last_os_error()));
            }
            // SAFETY: `raw >= 0` is newly allocated and owned solely by `kq_fd`.
            let kq_fd = unsafe { OwnedFd::from_raw_fd(raw) };
            set_fd_cloexec(kq_fd.as_raw_fd())?;

            let mut changes: [libc::kevent; 2] = unsafe { std::mem::zeroed() };
            changes[0].ident = socket_fd as libc::uintptr_t;
            changes[0].filter = libc::EVFILT_READ;
            changes[0].flags = libc::EV_ADD | libc::EV_ENABLE;

            changes[1].ident = wake_read_fd.as_raw_fd() as libc::uintptr_t;
            changes[1].filter = libc::EVFILT_READ;
            changes[1].flags = libc::EV_ADD | libc::EV_ENABLE;

            let mut empty_out: [libc::kevent; 0] = [];
            let zero_ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `changes` has len 2, `empty_out` has len 0, `zero_ts` is stack-allocated.
            let rc = unsafe {
                libc::kevent(
                    kq_fd.as_raw_fd(),
                    changes.as_ptr(),
                    2,
                    empty_out.as_mut_ptr(),
                    0,
                    &raw const zero_ts,
                )
            };
            if rc < 0 {
                return Err(StatsError::Io(io::Error::last_os_error()));
            }

            Ok(Self {
                kq_fd,
                socket_fd,
                wake_read_fd,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Self {
                socket_fd,
                wake_read_fd,
            })
        }
    }

    /// Waits for `socket_fd`, `wake_read_fd`, or `timeout`.
    ///
    /// When `timeout == WaitTimeout::Indefinite`, passes `NULL` (`kevent`) / `-1` (`poll`) so
    /// the kernel arms **zero** timers and produces **0 wakeups** while parked.
    pub fn wait(&self, timeout: WaitTimeout) -> Result<ReactorReady, StatsError> {
        #[cfg(target_os = "macos")]
        {
            let empty_in: [libc::kevent; 0] = [];
            let mut events: [libc::kevent; 4] = unsafe { std::mem::zeroed() };
            let ts_storage = match timeout {
                WaitTimeout::Indefinite => None,
                WaitTimeout::After(dur) => Some(libc::timespec {
                    tv_sec: i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
                    tv_nsec: i64::from(dur.subsec_nanos()),
                }),
            };
            let ts_ptr = match &ts_storage {
                Some(ts) => &raw const *ts,
                None => std::ptr::null(),
            };

            // SAFETY: `empty_in` has len 0, `events` has len 4, `ts_ptr` is valid or NULL.
            let n = unsafe {
                libc::kevent(
                    self.kq_fd.as_raw_fd(),
                    empty_in.as_ptr(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    ts_ptr,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    // Drain wake pipe check in case SIGINT/SIGTERM wrote to self-pipe.
                    return Ok(ReactorReady {
                        woken: self.drain_wake_pipe(),
                        ..ReactorReady::default()
                    });
                }
                return Err(StatsError::Io(err));
            }
            if n == 0 {
                return Ok(ReactorReady {
                    timed_out: true,
                    ..ReactorReady::default()
                });
            }

            let mut ready = ReactorReady::default();
            let count = (n as usize).min(events.len());
            for ev in &events[..count] {
                if (ev.flags & libc::EV_ERROR) != 0 && ev.data != 0 {
                    let errno = i32::try_from(ev.data).unwrap_or(libc::EINVAL);
                    return Err(StatsError::Io(io::Error::from_raw_os_error(errno)));
                }
                if ev.ident == self.socket_fd as libc::uintptr_t {
                    ready.socket_readable = true;
                    if (ev.flags & libc::EV_EOF) != 0 {
                        ready.socket_hangup = true;
                    }
                } else if ev.ident == self.wake_read_fd.as_raw_fd() as libc::uintptr_t {
                    let _ = self.drain_wake_pipe();
                    ready.woken = true;
                }
            }
            Ok(ready)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let mut pfds = [
                libc::pollfd {
                    fd: self.socket_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.wake_read_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let timeout_ms: libc::c_int = match timeout {
                WaitTimeout::Indefinite => -1,
                WaitTimeout::After(dur) => {
                    libc::c_int::try_from(dur.as_millis()).unwrap_or(libc::c_int::MAX)
                }
            };
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    return Ok(ReactorReady {
                        woken: self.drain_wake_pipe(),
                        ..ReactorReady::default()
                    });
                }
                return Err(StatsError::Io(err));
            }
            if rc == 0 {
                return Ok(ReactorReady {
                    timed_out: true,
                    ..ReactorReady::default()
                });
            }
            let woken = (pfds[1].revents & libc::POLLIN) != 0;
            if woken {
                let _ = self.drain_wake_pipe();
            }
            Ok(ReactorReady {
                socket_readable: (pfds[0].revents & libc::POLLIN) != 0,
                socket_hangup: (pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL))
                    != 0,
                woken,
                timed_out: false,
            })
        }
    }

    fn drain_wake_pipe(&self) -> bool {
        let mut buf = [0u8; 32];
        let mut drained = false;
        loop {
            // SAFETY: non-blocking read into stack buffer `buf`.
            let n = unsafe {
                libc::read(
                    self.wake_read_fd.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if n > 0 {
                drained = true;
                continue;
            }
            break;
        }
        drained
    }
}

/// Outbound RPC tracked across the single non-blocking `owod.sock` stream.
enum PendingRpc {
    HwLeaseAcquire { pending_frame: StatsCardFrame },
    HwDraw { lease_id: String, used_external: bool },
    StateSync { reply_to_req_id: u64 },
}

/// Non-blocking `owod.sock` card sink translating `show_card` into `hw.lease_acquire` (Tier 0
/// `fallback`) + `hw.draw` (`DrawCmd` batch).
struct OwodHwCardSink<'a> {
    stream: &'a mut UnixStream,
    max_frame_bytes: usize,
    next_odd_id: &'a mut u64,
    pending_rpcs: &'a mut HashMap<u64, PendingRpc>,
    owned_lease_id: &'a mut Option<String>,
    lease_expires_mono_ms: &'a mut u64,
    failed_external_lease_id: &'a mut Option<String>,
    now_mono_ms: u64,
}

impl CardSink for OwodHwCardSink<'_> {
    fn show_card(
        &mut self,
        frame: &StatsCardFrame,
        gate: &DisplayGateState,
    ) -> Result<(), StatsError> {
        let now = self.now_mono_ms;

        // 1. If we hold our own Tier 0 lease, verify it has not been replaced on Tier 0 and draw
        //    directly while comfortably inside its renewal margin.
        if let Some(lid) = self.owned_lease_id.clone() {
            if gate.active_tier == Some(FALLBACK_TIER)
                && gate.active_lease_id.as_deref() != Some(lid.as_str())
            {
                *self.owned_lease_id = None;
                *self.lease_expires_mono_ms = 0;
            } else if now.saturating_add(FALLBACK_LEASE_RENEW_MARGIN_MS) < *self.lease_expires_mono_ms
            {
                return send_hw_draw_req(
                    self.stream,
                    self.max_frame_bytes,
                    self.next_odd_id,
                    self.pending_rpcs,
                    &lid,
                    false,
                    frame,
                );
            }
        }

        // 2. If `hw.display_active` already exposes an active Tier 0 lease held by another owner,
        //    draw onto that active Tier 0 surface directly without fabricating a local TTL.
        if self.owned_lease_id.is_none() && gate.active_tier == Some(FALLBACK_TIER) {
            if let Some(ref active_lid) = gate.active_lease_id {
                if self.failed_external_lease_id.as_deref() != Some(active_lid.as_str()) {
                    return send_hw_draw_req(
                        self.stream,
                        self.max_frame_bytes,
                        self.next_odd_id,
                        self.pending_rpcs,
                        active_lid,
                        true,
                        frame,
                    );
                }
            }
        }

        // 3. Otherwise acquire/renew our Tier 0 `fallback` lease and draw once `ResOk` arrives.
        send_hw_lease_acquire_req(
            self.stream,
            self.max_frame_bytes,
            self.next_odd_id,
            self.pending_rpcs,
            frame.clone(),
        )
    }
}

/// Live outbound-only `owod.sock` daemon running [`StatsEngine`] with zero timer wakeups when
/// `hw.display_active == false` or Tier 0 is hidden.
pub struct StatsDaemon<M: MetricsSampler> {
    engine: StatsEngine,
    sampler: M,
    clock: Arc<dyn Clock + Send + Sync>,
    // Declare `reactor` before `stream` so `kq_fd` drops before closing the socket fd.
    reactor: Reactor,
    stream: UnixStream,
    max_frame_bytes: usize,
    next_odd_id: u64,
    pending_rpcs: HashMap<u64, PendingRpc>,
    pending_inbound: VecDeque<Envelope>,
    owned_lease_id: Option<String>,
    lease_expires_mono_ms: u64,
    failed_external_lease_id: Option<String>,
    wake_handle: WakeHandle,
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
        let pid = std::process::id().max(1);
        let hello = HelloParams {
            protocol: PROTOCOL_NAME.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            min_protocol_version: MIN_PROTOCOL_VERSION,
            spec_version: Some(PROTOCOL_VERSION_STR.to_owned()),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            role: PeerRole::Product,
            client: ClientIdentity {
                service_id: Some(SERVICE_ID.to_owned()),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                pid,
                instance_id: format!("owo-stats-{pid}"),
            },
            capabilities: vec!["commands".into(), "state.publish".into()],
            features: vec![FEATURE_RPC_CANCEL.into()],
            required_features: Vec::new(),
        };
        let mut client =
            CtlClient::connect_with_policy(socket_path, connect_timeout, &PeerAuthPolicy::default())?;
        let _ = client.handshake(&hello)?;

        let mut pending_inbound = VecDeque::new();
        // Subscribe to `StateTable` BEFORE `service.register`, buffering any async `state.delta`
        // notifications so startup RPCs never collide with interleaved frames.
        let watch_params = StateWatchParams::default();
        let watch_raw = call_buffering_async(
            &mut client,
            "state.watch",
            to_json_map(&watch_params)?,
            &mut pending_inbound,
        )?;
        let watch_res: StateWatchResult = serde_json::from_value(Value::Object(watch_raw))
            .map_err(|err| StatsError::InvalidParams(format!("invalid state.watch result: {err}")))?;

        let mut engine = StatsEngine::new(config);
        let _ = engine.apply_state_snapshot(&watch_res.snapshot);

        if sync_cadence_from_hub {
            let mut get_cfg = Map::new();
            get_cfg.insert("key".into(), Value::String("stats.cadence_ms".to_owned()));
            if let Ok(cfg_res) =
                call_buffering_async(&mut client, "config.get", get_cfg, &mut pending_inbound)
            {
                if cfg_res.get("found").and_then(Value::as_bool) == Some(true) {
                    if let Some(ms) = cfg_res.get("value").and_then(Value::as_u64) {
                        let _ = engine.set_cadence_ms(ms, clock.now_ms());
                    }
                }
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
        let _ = call_buffering_async(
            &mut client,
            "service.register",
            to_json_map(&reg)?,
            &mut pending_inbound,
        )?;

        let max_frame_bytes = client.max_frame_bytes();
        let next_odd_id = client.next_request_id();
        let stream = client.into_inner();
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;

        let wake_pair = create_wake_pair()?;
        let reactor = Reactor::new(stream.as_raw_fd(), wake_pair.read_fd)?;
        let external_handle = WakeHandle {
            write_fd: wake_pair.handle.write_fd.try_clone()?,
            shutdown: Arc::clone(&wake_pair.handle.shutdown),
        };

        let mut daemon = Self {
            engine,
            sampler,
            clock,
            reactor,
            stream,
            max_frame_bytes,
            next_odd_id,
            pending_rpcs: HashMap::new(),
            pending_inbound,
            owned_lease_id: None,
            lease_expires_mono_ms: 0,
            failed_external_lease_id: None,
            wake_handle: wake_pair.handle,
        };
        daemon.publish_state_notify()?;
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
        while !self.wake_handle.is_shutdown() {
            if let Some(env) = self.pending_inbound.pop_front() {
                if let Some(exit) = self.handle_envelope(env)? {
                    return Ok(exit);
                }
                continue;
            }

            // Execute an immediate tick ONLY if Tier 0 is visible and due right now.
            let now = self.clock.now_ms();
            if self.engine.next_wait_timeout(now) == WaitTimeout::After(Duration::ZERO)
                && self.run_tick_if_due(now)?
            {
                self.publish_state_notify()?;
            }

            let timeout = self.engine.next_wait_timeout(self.clock.now_ms());
            let ready = self.reactor.wait(timeout)?;

            if ready.woken || self.wake_handle.is_shutdown() {
                return Ok(SessionExit::Shutdown);
            }

            if ready.socket_readable {
                let env = match read_frame(&mut self.stream, self.max_frame_bytes) {
                    Ok(e) => e,
                    Err(err) if err.is_peer_closed() => return Ok(SessionExit::Disconnected),
                    Err(err) => return Ok(SessionExit::Error(err)),
                };
                if let Some(exit) = self.handle_envelope(env)? {
                    return Ok(exit);
                }
            } else if ready.socket_hangup {
                return Ok(SessionExit::Disconnected);
            }

            if ready.timed_out {
                let tick_now = self.clock.now_ms();
                if self.run_tick_if_due(tick_now)? {
                    self.publish_state_notify()?;
                }
            }
        }
        Ok(SessionExit::Shutdown)
    }

    /// Runs `owo-stats` with automatic hub reconnection via [`owo_ctl::ProductDaemonRunner`],
    /// preserving the zero-wakeup parked kqueue loop while connected and exiting cleanly only on
    /// `shutdown` / `lifecycle.quit` (or returning `Err` on fatal/security errors).
    pub fn run_reconnecting(
        socket_path: &Path,
        config: StatsConfig,
        sync_cadence_from_hub: bool,
        mut sampler_factory: impl FnMut() -> M,
        clock: Arc<dyn Clock + Send + Sync>,
        shutdown: &AtomicBool,
        signal_wake_fd: Option<&AtomicI32>,
    ) -> Result<(), StatsError> {
        let fatal_error: std::cell::RefCell<Option<StatsError>> = std::cell::RefCell::new(None);
        let mut last_logged_err: Option<String> = None;
        let mut runner = ProductDaemonRunner::new_uptime(
            BackoffConfig::default(),
            0x5354_4154_u64 ^ u64::from(std::process::id()),
        )
        .with_socket_path(socket_path);

        let exit = runner.run(
            shutdown,
            || {
                match Self::connect_with_cadence_sync(
                    socket_path,
                    Duration::from_secs(5),
                    config,
                    sync_cadence_from_hub,
                    sampler_factory(),
                    Arc::clone(&clock),
                ) {
                    Ok(pair) => {
                        last_logged_err = None;
                        Ok(Some(pair))
                    }
                    Err(StatsError::Ctl(err)) => {
                        let msg = err.to_string();
                        if last_logged_err.as_deref() != Some(msg.as_str()) {
                            eprintln!("owo-stats: hub connect/register failed (will retry): {msg}");
                            last_logged_err = Some(msg);
                        }
                        Err(err)
                    }
                    Err(err) => {
                        *fatal_error.borrow_mut() = Some(err);
                        Ok(None)
                    }
                }
            },
            |maybe_pair| {
                let Some((mut daemon, wake_handle)) = maybe_pair else {
                    return SessionExit::Shutdown;
                };
                if let Some(slot) = signal_wake_fd {
                    slot.store(wake_handle.raw_write_fd(), Ordering::Release);
                    if shutdown.load(Ordering::Acquire) {
                        wake_handle.wake();
                    }
                }
                let outcome = match daemon.run_session() {
                    Ok(exit) => exit,
                    Err(StatsError::Ctl(err)) if err.is_peer_closed() => SessionExit::Disconnected,
                    Err(StatsError::Ctl(err)) => SessionExit::Error(err),
                    Err(err) => {
                        *fatal_error.borrow_mut() = Some(err);
                        SessionExit::Shutdown
                    }
                };
                if let Some(slot) = signal_wake_fd {
                    slot.store(-1, Ordering::Release);
                }
                drop(wake_handle);
                outcome
            },
        );

        if let Some(err) = fatal_error.into_inner() {
            return Err(err);
        }
        if exit == RunnerExit::SecurityHalted {
            return Err(StatsError::Ctl(CtlError::PeerAuth(
                runner
                    .last_error()
                    .map_or_else(|| "hub peer security check failed".to_owned(), ToString::to_string),
            )));
        }
        Ok(())
    }

    /// Immutable reference to the underlying [`StatsEngine`].
    #[must_use]
    pub const fn engine(&self) -> &StatsEngine {
        &self.engine
    }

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

    fn run_tick_if_due(&mut self, now_mono_ms: u64) -> Result<bool, StatsError> {
        let mut sink = OwodHwCardSink {
            stream: &mut self.stream,
            max_frame_bytes: self.max_frame_bytes,
            next_odd_id: &mut self.next_odd_id,
            pending_rpcs: &mut self.pending_rpcs,
            owned_lease_id: &mut self.owned_lease_id,
            lease_expires_mono_ms: &mut self.lease_expires_mono_ms,
            failed_external_lease_id: &mut self.failed_external_lease_id,
            now_mono_ms,
        };
        self.engine
            .tick_if_due(now_mono_ms, &mut self.sampler, &mut sink)
    }

    fn handle_envelope(&mut self, env: Envelope) -> Result<Option<SessionExit>, StatsError> {
        match env {
            Envelope::Ping { ts_ms } => {
                write_frame(
                    &mut self.stream,
                    &Envelope::Pong { ts_ms },
                    self.max_frame_bytes,
                )?;
                Ok(None)
            }
            Envelope::Pong { .. } => Ok(None),
            Envelope::Notify { method, params, .. } => {
                if method == "hub.draining" {
                    return Ok(Some(SessionExit::Draining {
                        reconnect_after_ms: parse_hub_draining_reconnect_ms(&params),
                    }));
                }
                if method == "lifecycle.quit" {
                    return Ok(Some(SessionExit::Shutdown));
                }
                if method == "state.delta" {
                    if let Ok(delta) =
                        serde_json::from_value::<StateDeltaParams>(Value::Object(params))
                    {
                        if self.engine.apply_state_delta(&delta) {
                            self.sync_lease_tracking_with_gate();
                            self.publish_state_notify()?;
                        }
                    }
                }
                Ok(None)
            }
            Envelope::Req { id, method, params } => {
                if method == "service.call" {
                    self.handle_service_call(id, params)?;
                } else {
                    write_frame(
                        &mut self.stream,
                        &Envelope::ResErr {
                            id,
                            error: ErrorObject::new(
                                ErrorCode::MethodNotFound,
                                format!("owo-stats does not handle direct method '{method}'"),
                            ),
                        },
                        self.max_frame_bytes,
                    )?;
                }
                Ok(None)
            }
            Envelope::ResOk { id, result } => {
                self.handle_rpc_ok(id, result)?;
                Ok(None)
            }
            Envelope::ResErr { id, error } => {
                self.handle_rpc_err(id, error)?;
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn handle_service_call(
        &mut self,
        req_id: u64,
        params: Map<String, Value>,
    ) -> Result<(), StatsError> {
        if let Some(sid_val) = params.get("service_id") {
            if sid_val.as_str() != Some(SERVICE_ID) {
                write_frame(
                    &mut self.stream,
                    &Envelope::ResErr {
                        id: req_id,
                        error: StatsError::InvalidParams(format!(
                            "unexpected target service_id, expected '{SERVICE_ID}'"
                        ))
                        .to_error_object(),
                    },
                    self.max_frame_bytes,
                )?;
                return Ok(());
            }
        }

        let arguments = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => {
                write_frame(
                    &mut self.stream,
                    &Envelope::ResErr {
                        id: req_id,
                        error: StatsError::InvalidParams(
                            "service.call arguments must be a JSON object".into(),
                        )
                        .to_error_object(),
                    },
                    self.max_frame_bytes,
                )?;
                return Ok(());
            }
        };

        let action = params
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let normalized = action.strip_prefix("stats.").unwrap_or(action);

        if normalized == "sync_state" {
            let get_req_id = alloc_odd_id(&mut self.next_odd_id);
            let get_params = to_json_map(&StateGetParams {
                service_id: None,
                key: None,
                host_id: None,
            })?;
            write_frame(
                &mut self.stream,
                &Envelope::Req {
                    id: get_req_id,
                    method: "state.get".to_owned(),
                    params: get_params,
                },
                self.max_frame_bytes,
            )?;
            self.pending_rpcs.insert(
                get_req_id,
                PendingRpc::StateSync {
                    reply_to_req_id: req_id,
                },
            );
            return Ok(());
        }

        let now = self.clock.now_ms();
        match self.engine.dispatch_action(action, &arguments, now) {
            Ok(outcome) => {
                if outcome.state_dirty {
                    self.publish_state_notify()?;
                }
                write_frame(
                    &mut self.stream,
                    &Envelope::ResOk {
                        id: req_id,
                        result: outcome.result,
                    },
                    self.max_frame_bytes,
                )?;
            }
            Err(err) => {
                write_frame(
                    &mut self.stream,
                    &Envelope::ResErr {
                        id: req_id,
                        error: err.to_error_object(),
                    },
                    self.max_frame_bytes,
                )?;
            }
        }
        Ok(())
    }

    fn handle_rpc_ok(&mut self, id: u64, result: Map<String, Value>) -> Result<(), StatsError> {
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
                    self.lease_expires_mono_ms = now.saturating_add(ttl_ms);
                    self.failed_external_lease_id = None;

                    if self.engine.gate().is_tier0_visible() {
                        send_hw_draw_req(
                            &mut self.stream,
                            self.max_frame_bytes,
                            &mut self.next_odd_id,
                            &mut self.pending_rpcs,
                            lid,
                            false,
                            &pending_frame,
                        )?;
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
                        write_frame(
                            &mut self.stream,
                            &Envelope::ResErr {
                                id: reply_to_req_id,
                                error: StatsError::InvalidParams(format!(
                                    "invalid state.get response: {err}"
                                ))
                                .to_error_object(),
                            },
                            self.max_frame_bytes,
                        )?;
                        return Ok(());
                    }
                };

                let changed = self.engine.apply_state_snapshot(&entries);
                self.sync_lease_tracking_with_gate();
                let now = self.clock.now_ms();
                let ticked = if self.engine.next_wait_timeout(now) == WaitTimeout::After(Duration::ZERO)
                {
                    self.run_tick_if_due(now)?
                } else {
                    false
                };
                if changed || ticked {
                    self.publish_state_notify()?;
                }
                write_frame(
                    &mut self.stream,
                    &Envelope::ResOk {
                        id: reply_to_req_id,
                        result: to_json_map(&self.engine.status())?,
                    },
                    self.max_frame_bytes,
                )?;
            }
        }
        Ok(())
    }

    fn handle_rpc_err(&mut self, id: u64, error: ErrorObject) -> Result<(), StatsError> {
        let Some(pending) = self.pending_rpcs.remove(&id) else {
            return Ok(());
        };
        match pending {
            PendingRpc::HwLeaseAcquire { .. } => {
                self.owned_lease_id = None;
                self.lease_expires_mono_ms = 0;
            }
            PendingRpc::HwDraw {
                lease_id,
                used_external,
            } => {
                // Clear expired/evicted lease state so the next tick acquires a clean Tier 0 lease
                // rather than re-attempting the failing external or owned lease_id.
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
                write_frame(
                    &mut self.stream,
                    &Envelope::ResErr {
                        id: reply_to_req_id,
                        error,
                    },
                    self.max_frame_bytes,
                )?;
            }
        }
        Ok(())
    }

    fn publish_state_notify(&mut self) -> Result<(), StatsError> {
        let pub_params = self.engine.build_state_publication()?;
        let notify = Envelope::Notify {
            method: "state.publish".to_owned(),
            seq: None,
            ts_ms: None,
            params: to_json_map(&pub_params)?,
        };
        write_frame(&mut self.stream, &notify, self.max_frame_bytes)?;
        Ok(())
    }
}

fn call_buffering_async(
    client: &mut CtlClient<UnixStream>,
    method: &str,
    params: Map<String, Value>,
    pending_inbound: &mut VecDeque<Envelope>,
) -> Result<Map<String, Value>, StatsError> {
    let id = client.send_request(method, params)?;
    loop {
        match client.recv_envelope()? {
            Envelope::ResOk { id: res_id, result } if res_id == id => return Ok(result),
            Envelope::ResErr { id: res_id, error } if res_id == id => {
                return Err(StatsError::Ctl(CtlError::Remote(error)));
            }
            other => pending_inbound.push_back(other),
        }
    }
}

fn alloc_odd_id(next_odd_id: &mut u64) -> u64 {
    let id = (*next_odd_id).max(1) | 1;
    *next_odd_id = id.saturating_add(2);
    id
}

fn send_hw_lease_acquire_req(
    stream: &mut UnixStream,
    max_frame_bytes: usize,
    next_odd_id: &mut u64,
    pending_rpcs: &mut HashMap<u64, PendingRpc>,
    pending_frame: StatsCardFrame,
) -> Result<(), StatsError> {
    // Coalesce duplicate ticks while an initial/renewal `hw.lease_acquire` RPC is still in flight.
    for existing in pending_rpcs.values_mut() {
        if let PendingRpc::HwLeaseAcquire {
            pending_frame: slot,
        } = existing
        {
            *slot = pending_frame;
            return Ok(());
        }
    }

    let pid = i32::try_from(std::process::id()).unwrap_or(1).max(1);
    let mut args = Map::new();
    args.insert("tier".into(), json!(FALLBACK_TIER));
    args.insert("owner_id".into(), json!(SERVICE_ID));
    args.insert("owner_pid".into(), json!(pid));
    args.insert("pidversion".into(), json!(1));
    args.insert("ttl_ms".into(), json!(FALLBACK_LEASE_TTL_MS));
    args.insert("audio_policy".into(), json!("allow"));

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
    };
    let req_id = alloc_odd_id(next_odd_id);
    write_frame(
        stream,
        &Envelope::Req {
            id: req_id,
            method: "service.call".to_owned(),
            params: to_json_map(&call)?,
        },
        max_frame_bytes,
    )?;
    pending_rpcs.insert(req_id, PendingRpc::HwLeaseAcquire { pending_frame });
    Ok(())
}

fn send_hw_draw_req(
    stream: &mut UnixStream,
    max_frame_bytes: usize,
    next_odd_id: &mut u64,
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
    };
    let req_id = alloc_odd_id(next_odd_id);
    write_frame(
        stream,
        &Envelope::Req {
            id: req_id,
            method: "service.call".to_owned(),
            params: to_json_map(&call)?,
        },
        max_frame_bytes,
    )?;
    pending_rpcs.insert(
        req_id,
        PendingRpc::HwDraw {
            lease_id: lease_id.to_owned(),
            used_external,
        },
    );
    Ok(())
}
