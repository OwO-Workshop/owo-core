//! Reconnect state machine with seeded jittered exponential backoff (`250 ms`..`10 s`),
//! terminal `SecurityHalted` on security errors, and `EVFILT_VNODE` socket-directory wake
//! support with `50..=300 ms` wake jitter.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Map, Value};

use crate::clock::{Clock, UptimeClock};
use crate::error::{CtlError, ErrorCode};
use crate::host::DaemonSessionState;
use crate::io_poll::DirWatcher;

/// Minimum reconnect wake jitter in milliseconds to stagger simultaneous client reconnects
/// after `EVFILT_VNODE` socket appearance or sleep-wake transitions.
pub const WAKE_JITTER_MIN_MS: u64 = 50;

/// Maximum reconnect wake jitter in milliseconds (`50..=300 ms` inclusive).
pub const WAKE_JITTER_MAX_MS: u64 = 300;

/// Configuration for jittered exponential backoff (`SPEC.md` §1: `250 ms`..`10 s`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackoffConfig {
    /// Initial retry delay in milliseconds before exponential growth (`>= 1`, default `250`).
    pub initial_ms: u64,
    /// Maximum capped retry delay in milliseconds (`>= initial_ms`, default `10_000`).
    pub max_ms: u64,
    /// Symmetric jitter percentage (`0..=50`, default `25` -> `+/- 25%`).
    pub jitter_pct: u8,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            initial_ms: 250,
            max_ms: 10_000,
            jitter_pct: 25,
        }
    }
}

/// Lifecycle state of a reconnecting `owo-ctl` client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReconnectState {
    /// Not connected and ready to attempt the next dial immediately.
    Disconnected,
    /// Waiting for an exponential backoff timer (or `EVFILT_VNODE` socket-dir event).
    WaitingBackoff {
        /// Consecutive failure attempt counter (1-based).
        attempt: u32,
        /// Jittered sleep duration scheduled for this attempt.
        delay: Duration,
    },
    /// Actively dialing `owod.sock` and performing pre-`hello` peer auth.
    Connecting,
    /// Transport connected; executing `hello` and post-`hello` re-verification.
    Handshaking,
    /// Handshake complete and serving the active control-plane session.
    Connected,
    /// Terminal fail-closed state entered on host-security errors; never schedules retries.
    SecurityHalted,
}

/// Returns `true` when `err` represents a host-security violation that MUST transition
/// [`ReconnectMachine`] into terminal [`ReconnectState::SecurityHalted`] with zero retry.
#[must_use]
pub const fn is_security_error(err: &CtlError) -> bool {
    match err {
        CtlError::InsecurePermissions { .. }
        | CtlError::SymlinkRefused(_)
        | CtlError::PeerUidMismatch { .. }
        | CtlError::PeerAuth(_)
        | CtlError::PtyAncestryDenied(_) => true,
        CtlError::Remote(obj) => matches!(
            obj.code,
            ErrorCode::Unauthorized | ErrorCode::PtyAncestryDenied
        ),
        _ => false,
    }
}

/// Returns `true` when `err` indicates a duplicate live registration (`ErrorCode::Conflict`)
/// that should terminate the duplicate daemon cleanly with zero retry.
#[must_use]
pub const fn is_conflict_error(err: &CtlError) -> bool {
    match err {
        CtlError::Remote(obj) => matches!(obj.code, ErrorCode::Conflict),
        CtlError::Stream { code, .. } => matches!(code, ErrorCode::Conflict),
        _ => false,
    }
}

/// Deterministic seeded xorshift64* PRNG (zero external `rand` dependency).
#[derive(Debug, Clone)]
struct SeededRng {
    state: u64,
}

impl SeededRng {
    const fn new(seed: u64) -> Self {
        let non_zero = if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        };
        Self { state: non_zero }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

/// Pure, deterministic reconnect state machine with seeded jittered exponential backoff.
#[derive(Debug, Clone)]
pub struct ReconnectMachine {
    config: BackoffConfig,
    rng: SeededRng,
    state: ReconnectState,
    attempt: u32,
}

impl ReconnectMachine {
    /// Creates a new reconnect machine with an explicit PRNG seed for deterministic replay.
    #[must_use]
    pub const fn new(config: BackoffConfig, seed: u64) -> Self {
        Self {
            config,
            rng: SeededRng::new(seed),
            state: ReconnectState::Disconnected,
            attempt: 0,
        }
    }

    /// Returns the current [`ReconnectState`].
    #[must_use]
    pub const fn state(&self) -> ReconnectState {
        self.state
    }

    /// Returns the number of failed consecutive attempts since the last successful connection.
    #[must_use]
    pub const fn attempt(&self) -> u32 {
        self.attempt
    }

    /// Returns `true` if the machine has entered terminal [`ReconnectState::SecurityHalted`].
    #[must_use]
    pub const fn is_security_halted(&self) -> bool {
        matches!(self.state, ReconnectState::SecurityHalted)
    }

    /// Transitions into `Connecting` (no-op if terminally `SecurityHalted`).
    pub fn on_connect_start(&mut self) {
        if self.is_security_halted() {
            return;
        }
        self.state = ReconnectState::Connecting;
    }

    /// Transitions into `Handshaking` after transport connect succeeds (no-op if `SecurityHalted`).
    pub fn on_transport_connected(&mut self) {
        if self.is_security_halted() {
            return;
        }
        self.state = ReconnectState::Handshaking;
    }

    /// Resets backoff attempt counter and transitions into `Connected` after `hello` succeeds
    /// (no-op if terminally `SecurityHalted`).
    pub fn on_handshake_complete(&mut self) {
        if self.is_security_halted() {
            return;
        }
        self.attempt = 0;
        self.state = ReconnectState::Connected;
    }

    /// Permanently halts reconnection due to a host-security violation (zero retry).
    pub fn on_security_halt(&mut self) {
        self.state = ReconnectState::SecurityHalted;
    }

    /// Classifies `err`: enters terminal [`ReconnectState::SecurityHalted`] and returns `None` on
    /// security errors, or records a retryable failure and returns `Some(delay)`.
    pub fn on_error(&mut self, err: &CtlError) -> Option<Duration> {
        if self.is_security_halted() {
            return None;
        }
        if is_security_error(err) {
            self.on_security_halt();
            return None;
        }
        Some(self.on_failure())
    }

    /// Records a connection/handshake failure or disconnect and returns the next jittered delay.
    ///
    /// If already terminally [`ReconnectState::SecurityHalted`], stays halted and returns
    /// [`Duration::ZERO`] without advancing `attempt`.
    pub fn on_failure(&mut self) -> Duration {
        if self.is_security_halted() {
            return Duration::ZERO;
        }
        let max_ms = self.config.max_ms.max(1);
        let shift = self.attempt.min(16);
        let exp = self
            .config
            .initial_ms
            .saturating_mul(1u64.checked_shl(shift).unwrap_or(u64::MAX));
        let base_ms = exp.min(max_ms).max(1);
        self.attempt = self.attempt.saturating_add(1);

        let jitter_pct = u64::from(self.config.jitter_pct.min(50));
        let jittered_ms = if jitter_pct == 0 {
            base_ms
        } else {
            let span = base_ms.saturating_mul(jitter_pct) / 100;
            if span == 0 {
                base_ms
            } else {
                let sample = self.rng.next_u64() % (span.saturating_mul(2).saturating_add(1));
                base_ms.saturating_sub(span).saturating_add(sample)
            }
        };

        let delay = Duration::from_millis(jittered_ms.clamp(1, max_ms));
        self.state = ReconnectState::WaitingBackoff {
            attempt: self.attempt,
            delay,
        };
        delay
    }

    /// Draws a deterministic seeded wake jitter in `50..=300 ms` (`None` if `SecurityHalted`).
    pub fn next_wake_jitter(&mut self) -> Option<Duration> {
        if self.is_security_halted() {
            return None;
        }
        let span = WAKE_JITTER_MAX_MS - WAKE_JITTER_MIN_MS + 1;
        let ms = WAKE_JITTER_MIN_MS + (self.rng.next_u64() % span);
        Some(Duration::from_millis(ms))
    }

    /// Called when an `EVFILT_VNODE` directory change signals `owod.sock` may have appeared;
    /// cancels the remaining backoff sleep and moves back to `Disconnected` for immediate retry.
    pub fn on_dir_event(&mut self) {
        if matches!(self.state, ReconnectState::WaitingBackoff { .. }) {
            self.state = ReconnectState::Disconnected;
        }
    }

    /// Waits for either the current backoff delay or a `DirWatcher` (`EVFILT_VNODE`) socket-dir
    /// event, applying `50..=300 ms` seeded wake jitter when woken by a directory change.
    ///
    /// Falls back to sleeping `delay` if `DirWatcher::wait_change` returns an error so a broken
    /// watcher cannot collapse backoff into a busy loop.
    ///
    /// Returns `true` if woken early by a directory event, `false` if the backoff timer elapsed
    /// (or if not in `WaitingBackoff`, including `SecurityHalted`).
    pub fn wait_or_dir_event(&mut self, watcher: Option<&mut DirWatcher>) -> bool {
        let delay = match self.state {
            ReconnectState::WaitingBackoff { delay, .. } => delay,
            _ => return false,
        };
        if let Some(dir_watcher) = watcher
            && let Ok(woken) = dir_watcher.wait_change(delay)
        {
            if woken {
                if let Some(jitter) = self.next_wake_jitter() {
                    std::thread::sleep(jitter);
                }
                self.on_dir_event();
                return true;
            }
            self.state = ReconnectState::Disconnected;
            return false;
        }
        std::thread::sleep(delay);
        self.state = ReconnectState::Disconnected;
        false
    }
}

/// Default `hub.draining` reconnect delay when notification params omit or fail to parse
/// `reconnect_after_ms`.
pub const DEFAULT_DRAIN_RECONNECT_MS: u64 = 100;

/// Minimum clamped `hub.draining` reconnect wait in milliseconds.
const MIN_DRAIN_RECONNECT_MS: u64 = 10;

/// Maximum clamped `hub.draining` reconnect wait in milliseconds (`HubDrainingParams` ceiling).
const MAX_DRAIN_RECONNECT_MS: u64 = 10_000;

/// Default poll slice used for shutdown-interruptible backoff sleeps.
const DEFAULT_POLL_SLICE: Duration = Duration::from_millis(50);

/// Clamps a `hub.draining` reconnect wait in milliseconds to `10..=10_000 ms`.
#[must_use]
pub(crate) fn clamp_drain_reconnect_ms(ms: u64) -> u64 {
    ms.clamp(MIN_DRAIN_RECONNECT_MS, MAX_DRAIN_RECONNECT_MS)
}

/// Extracts and clamps `reconnect_after_ms` (or legacy `reconnect_ms`) from `hub.draining`
/// notification params, defaulting to [`DEFAULT_DRAIN_RECONNECT_MS`] when absent or non-integer.
#[must_use]
pub fn parse_hub_draining_reconnect_ms(params: &Map<String, Value>) -> u64 {
    clamp_drain_reconnect_ms(
        params
            .get("reconnect_after_ms")
            .or_else(|| params.get("reconnect_ms"))
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_DRAIN_RECONNECT_MS),
    )
}

/// Error returned by a connect or session step inside [`ProductDaemonRunner::run_stateful`] or
/// Tokio's `TokioDaemonRunner::run_driver`.
#[derive(Debug)]
pub enum DaemonStepError<E> {
    /// Control-plane error classified by [`ReconnectMachine`]: security errors halt
    /// (`SecurityHalted`), `CONFLICT` exits cleanly (`Shutdown`), and transient errors back off.
    Ctl(CtlError),
    /// Non-retryable daemon-local fatal error (e.g., poisoned lock or local DB corruption) that
    /// immediately terminates the reconnect runner and returns `Err(E)`.
    Fatal(E),
}

impl<E> From<CtlError> for DaemonStepError<E> {
    fn from(err: CtlError) -> Self {
        Self::Ctl(err)
    }
}

/// Outcome returned by a single connected product-daemon session inside [`ProductDaemonRunner`].
#[derive(Debug)]
pub enum SessionExit {
    /// Daemon requested clean shutdown (e.g. Boring mode or SIGTERM); runner exits immediately.
    Shutdown,
    /// `owod` broadcast `hub.draining`; runner sleeps `reconnect_after_ms` without incrementing
    /// exponential failure backoff, then reconnects.
    Draining { reconnect_after_ms: u64 },
    /// Clean peer close (`err.is_peer_closed()`) or transient disconnect; runner backs off and retries.
    Disconnected,
    /// Session terminated with a `CtlError`; security errors halt permanently, transient errors back off.
    Error(CtlError),
}

/// Terminal exit reason returned by [`ProductDaemonRunner::run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerExit {
    /// Clean exit: the caller's `shutdown` flag became `true`, the session returned
    /// [`SessionExit::Shutdown`], or duplicate registration hit [`ErrorCode::Conflict`]
    /// (check [`ProductDaemonRunner::exited_on_conflict`]).
    Shutdown,
    /// A host-security violation transitioned [`ReconnectMachine`] into terminal `SecurityHalted`.
    SecurityHalted,
}

/// Reusable reconnect loop for first-party product daemons (`ptyd`, `buddyd`, `hw-broker`,
/// `stats`, `authd`), wrapping [`ReconnectMachine`], persistent [`DaemonSessionState`]
/// (`SyncCursor`, `IdempotencyTable`, `ConfigApplyTracker`), optional `EVFILT_VNODE`
/// [`DirWatcher`], `hub.draining.reconnect_after_ms`, injectable [`Clock`], and an [`AtomicBool`]
/// shutdown flag.
pub struct ProductDaemonRunner<C: Clock = UptimeClock> {
    machine: ReconnectMachine,
    clock: C,
    socket_path: Option<PathBuf>,
    poll_slice: Duration,
    last_error: Option<CtlError>,
    exited_on_conflict: bool,
    session_state: Option<DaemonSessionState>,
}

impl ProductDaemonRunner<UptimeClock> {
    /// Creates a production reconnect runner backed by [`UptimeClock`].
    #[must_use]
    pub const fn new_uptime(config: BackoffConfig, seed: u64) -> Self {
        Self::new(config, seed, UptimeClock)
    }
}

impl<C: Clock> ProductDaemonRunner<C> {
    /// Creates a reconnect runner with an explicit [`Clock`] for deterministic testing.
    #[must_use]
    pub const fn new(config: BackoffConfig, seed: u64, clock: C) -> Self {
        Self {
            machine: ReconnectMachine::new(config, seed),
            clock,
            socket_path: None,
            poll_slice: DEFAULT_POLL_SLICE,
            last_error: None,
            exited_on_conflict: false,
            session_state: None,
        }
    }

    /// Returns the persisted [`DaemonSessionState`] if initialized.
    #[must_use]
    pub const fn session_state(&self) -> Option<&DaemonSessionState> {
        self.session_state.as_ref()
    }

    /// Configures the `owod.sock` path so backoff waits wake early via `EVFILT_VNODE` [`DirWatcher`].
    #[must_use]
    pub fn with_socket_path(mut self, socket_path: impl Into<PathBuf>) -> Self {
        self.socket_path = Some(socket_path.into());
        self
    }

    /// Overrides the shutdown-check poll slice used during backoff sleeps (clamped to `>= 1 ms`).
    #[must_use]
    pub fn with_poll_slice(mut self, slice: Duration) -> Self {
        self.poll_slice = slice.max(Duration::from_millis(1));
        self
    }

    /// Returns the underlying [`ReconnectMachine`] for inspection.
    #[must_use]
    pub const fn machine(&self) -> &ReconnectMachine {
        &self.machine
    }

    /// Returns the most recent connect or session [`CtlError`], if any.
    #[must_use]
    pub const fn last_error(&self) -> Option<&CtlError> {
        self.last_error.as_ref()
    }

    /// Returns `true` when the most recent [`Self::run`] exited cleanly because `owod` rejected
    /// duplicate registration with [`ErrorCode::Conflict`].
    #[must_use]
    pub const fn exited_on_conflict(&self) -> bool {
        self.exited_on_conflict
    }

    /// Runs the connect -> serve -> backoff/drain reconnect loop until `shutdown` is set,
    /// `serve` returns [`SessionExit::Shutdown`], duplicate registration hits `ErrorCode::Conflict`
    /// (clean non-retrying [`RunnerExit::Shutdown`] with [`Self::exited_on_conflict`] set), or a
    /// security error halts the runner.
    pub fn run<S, FC, FS>(
        &mut self,
        shutdown: &AtomicBool,
        mut connect: FC,
        mut serve: FS,
    ) -> RunnerExit
    where
        FC: FnMut() -> Result<S, CtlError>,
        FS: FnMut(S) -> SessionExit,
    {
        let mut ctx = ();
        match self.run_stateful::<(), S, std::convert::Infallible, _, _>(
            shutdown,
            &mut ctx,
            |(), _| connect().map_err(DaemonStepError::Ctl),
            |(), _, session| Ok(serve(session)),
        ) {
            Ok(exit) => exit,
            Err(never) => match never {},
        }
    }

    /// Runs the connect -> serve -> backoff/drain reconnect loop while passing mutable daemon
    /// state `ctx` and runner-owned [`DaemonSessionState`] (`SyncCursor`, `IdempotencyTable`,
    /// `ConfigApplyTracker`) across hub reconnects, terminating immediately on
    /// [`DaemonStepError::Fatal`], `CONFLICT`, or `SecurityHalted`.
    pub fn run_stateful<D, S, E, FC, FS>(
        &mut self,
        shutdown: &AtomicBool,
        ctx: &mut D,
        mut connect: FC,
        mut serve: FS,
    ) -> Result<RunnerExit, E>
    where
        FC: FnMut(&mut D, &mut DaemonSessionState) -> Result<S, DaemonStepError<E>>,
        FS: FnMut(&mut D, &mut DaemonSessionState, S) -> Result<SessionExit, DaemonStepError<E>>,
    {
        self.exited_on_conflict = false;
        let mut session_state = self.session_state.take().unwrap_or_default();
        let mut dir_watcher = self
            .socket_path
            .as_deref()
            .and_then(Path::parent)
            .and_then(|dir| DirWatcher::new(dir).ok());

        let result: Result<RunnerExit, E> = loop {
            if shutdown.load(Ordering::Acquire) || self.machine.is_security_halted() {
                break Ok(if self.machine.is_security_halted() {
                    RunnerExit::SecurityHalted
                } else {
                    RunnerExit::Shutdown
                });
            }
            self.machine.on_connect_start();
            match connect(ctx, &mut session_state) {
                Ok(session) => {
                    self.machine.on_handshake_complete();
                    match serve(ctx, &mut session_state, session) {
                        Ok(SessionExit::Shutdown) => break Ok(RunnerExit::Shutdown),
                        Ok(SessionExit::Draining { reconnect_after_ms }) => {
                            if shutdown.load(Ordering::Acquire) {
                                break Ok(RunnerExit::Shutdown);
                            }
                            let base_wait =
                                Duration::from_millis(clamp_drain_reconnect_ms(reconnect_after_ms));
                            let jitter = self
                                .machine
                                .next_wake_jitter()
                                .unwrap_or(Duration::ZERO);
                            self.sleep_interruptible(base_wait.saturating_add(jitter), shutdown);
                        }
                        Ok(SessionExit::Disconnected) => {
                            if shutdown.load(Ordering::Acquire) {
                                break Ok(RunnerExit::Shutdown);
                            }
                            let delay = self.machine.on_failure();
                            self.wait_backoff_interruptible(delay, &mut dir_watcher, shutdown);
                        }
                        Ok(SessionExit::Error(err)) | Err(DaemonStepError::Ctl(err)) => {
                            if let Some(exit) =
                                self.handle_run_error(err, &mut dir_watcher, shutdown)
                            {
                                break Ok(exit);
                            }
                        }
                        Err(DaemonStepError::Fatal(err)) => break Err(err),
                    }
                }
                Err(DaemonStepError::Ctl(err)) => {
                    if let Some(exit) = self.handle_run_error(err, &mut dir_watcher, shutdown) {
                        break Ok(exit);
                    }
                }
                Err(DaemonStepError::Fatal(err)) => break Err(err),
            }
        };

        self.session_state = Some(session_state);
        result
    }

    fn handle_run_error(
        &mut self,
        err: CtlError,
        watcher: &mut Option<DirWatcher>,
        shutdown: &AtomicBool,
    ) -> Option<RunnerExit> {
        if is_conflict_error(&err) {
            self.last_error = Some(err);
            self.exited_on_conflict = true;
            return Some(RunnerExit::Shutdown);
        }
        let delay = self.machine.on_error(&err);
        self.last_error = Some(err);
        let Some(delay) = delay else {
            return Some(RunnerExit::SecurityHalted);
        };
        if shutdown.load(Ordering::Acquire) {
            return Some(RunnerExit::Shutdown);
        }
        self.wait_backoff_interruptible(delay, watcher, shutdown);
        None
    }

    fn sleep_interruptible(&self, total: Duration, shutdown: &AtomicBool) {
        let mut remaining = total;
        while !remaining.is_zero() && !shutdown.load(Ordering::Acquire) {
            let slice = remaining.min(self.poll_slice);
            self.clock.sleep(slice);
            remaining = remaining.saturating_sub(slice);
        }
    }

    fn wait_backoff_interruptible(
        &mut self,
        fallback_delay: Duration,
        watcher: &mut Option<DirWatcher>,
        shutdown: &AtomicBool,
    ) {
        let delay = match self.machine.state() {
            ReconnectState::WaitingBackoff { delay, .. } => delay,
            _ => fallback_delay,
        };
        if watcher.is_none()
            && let Some(dir) = self.socket_path.as_deref().and_then(Path::parent)
        {
            *watcher = DirWatcher::new(dir).ok();
        }

        let mut remaining = delay;
        while !remaining.is_zero() && !shutdown.load(Ordering::Acquire) {
            let slice = remaining.min(self.poll_slice);
            if let Some(w) = watcher.as_mut() {
                match w.wait_change(slice) {
                    Ok(true) => {
                        if let Some(jitter) = self.machine.next_wake_jitter() {
                            self.sleep_interruptible(jitter, shutdown);
                        }
                        self.machine.on_dir_event();
                        return;
                    }
                    Ok(false) => {
                        remaining = remaining.saturating_sub(slice);
                    }
                    Err(_) => {
                        *watcher = None;
                        self.sleep_interruptible(slice, shutdown);
                        remaining = remaining.saturating_sub(slice);
                    }
                }
            } else {
                self.clock.sleep(slice);
                remaining = remaining.saturating_sub(slice);
            }
        }
        if !self.machine.is_security_halted() {
            self.machine.on_dir_event();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{CtlError, ErrorCode, ErrorObject};
    use crate::transport::tests::ScratchDir;
    use std::fs;
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::thread;
    use std::time::Instant;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn security_errors_enter_terminal_security_halted_with_zero_retry() {
        let security_errors: Vec<CtlError> = vec![
            CtlError::InsecurePermissions {
                path: PathBuf::from("/var/run/owod.sock"),
                mode: 0o644,
                uid: 501,
                expected_uid: 501,
                reason: "group/world bits set".into(),
            },
            CtlError::SymlinkRefused(PathBuf::from("/var/run/owod.sock")),
            CtlError::PeerUidMismatch {
                peer_uid: 502,
                expected_uid: 501,
            },
            CtlError::PeerAuth("invalid audit token".into()),
            CtlError::PtyAncestryDenied("pty descendant".into()),
            CtlError::Remote(ErrorObject::new(ErrorCode::Unauthorized, "peer denied")),
            CtlError::Remote(ErrorObject::new(
                ErrorCode::PtyAncestryDenied,
                "pty denied",
            )),
        ];

        for err in &security_errors {
            assert!(is_security_error(err), "expected security error for {err:?}");
            let mut m = ReconnectMachine::new(BackoffConfig::default(), 0x1234);
            m.on_connect_start();
            assert_eq!(m.on_error(err), None);
            assert_eq!(m.state(), ReconnectState::SecurityHalted);
            assert!(m.is_security_halted());
            assert_eq!(m.attempt(), 0);

            // Terminal invariant: no subsequent call may escape SecurityHalted or schedule retries.
            m.on_connect_start();
            assert_eq!(m.state(), ReconnectState::SecurityHalted);
            m.on_transport_connected();
            assert_eq!(m.state(), ReconnectState::SecurityHalted);
            m.on_handshake_complete();
            assert_eq!(m.state(), ReconnectState::SecurityHalted);
            m.on_dir_event();
            assert_eq!(m.state(), ReconnectState::SecurityHalted);
            assert_eq!(m.on_failure(), Duration::ZERO);
            assert_eq!(m.state(), ReconnectState::SecurityHalted);
            assert_eq!(m.attempt(), 0);
            assert_eq!(
                m.on_error(&CtlError::io("connect", io::Error::other("transient"))),
                None
            );
            assert_eq!(m.state(), ReconnectState::SecurityHalted);
            assert_eq!(m.next_wake_jitter(), None);
            assert!(!m.wait_or_dir_event(None));
            assert_eq!(m.state(), ReconnectState::SecurityHalted);
        }
    }

    #[test]
    fn transient_errors_and_zero_max_ms_schedule_backoff_without_halting() {
        let transient_errors: Vec<CtlError> = vec![
            CtlError::io("connect", io::Error::from(io::ErrorKind::ConnectionRefused)),
            CtlError::Timeout("handshake timed out".into()),
            CtlError::InvalidFrame("truncated".into()),
            CtlError::Remote(ErrorObject::new(ErrorCode::Unavailable, "restarting")),
        ];

        let mut m = ReconnectMachine::new(BackoffConfig::default(), 0xCAFE);
        for (idx, err) in transient_errors.iter().enumerate() {
            assert!(!is_security_error(err));
            let delay = m.on_error(err);
            assert!(delay.is_some(), "transient error {err:?} must schedule backoff");
            assert!(!m.is_security_halted());
            assert_eq!(m.attempt(), (idx + 1) as u32);
            assert!(matches!(m.state(), ReconnectState::WaitingBackoff { .. }));
        }

        // `max_ms == 0` must clamp safely to 1ms without panicking.
        let mut zero_cfg = ReconnectMachine::new(
            BackoffConfig {
                initial_ms: 0,
                max_ms: 0,
                jitter_pct: 25,
            },
            42,
        );
        assert_eq!(zero_cfg.on_failure(), Duration::from_millis(1));
    }

    #[test]
    fn wake_jitter_is_seeded_deterministic_and_bounded_50_to_300ms() -> TestResult {
        let mut m1 = ReconnectMachine::new(BackoffConfig::default(), 0xBEEF_5030);
        let mut m2 = ReconnectMachine::new(BackoffConfig::default(), 0xBEEF_5030);

        let min_bound = Duration::from_millis(WAKE_JITTER_MIN_MS);
        let max_bound = Duration::from_millis(WAKE_JITTER_MAX_MS);
        assert_eq!(min_bound, Duration::from_millis(50));
        assert_eq!(max_bound, Duration::from_millis(300));

        let mut min_seen = Duration::MAX;
        let mut max_seen = Duration::ZERO;
        for _ in 0..1000 {
            let d1 = m1.next_wake_jitter().ok_or("unexpected None wake jitter")?;
            let d2 = m2.next_wake_jitter().ok_or("unexpected None wake jitter")?;
            assert_eq!(d1, d2, "same seed must yield identical wake jitter");
            assert!(
                d1 >= min_bound && d1 <= max_bound,
                "wake jitter {d1:?} outside 50..=300ms"
            );
            if d1 < min_seen {
                min_seen = d1;
            }
            if d1 > max_seen {
                max_seen = d1;
            }
        }
        assert!(min_seen < Duration::from_millis(100), "min_seen={min_seen:?}");
        assert!(max_seen > Duration::from_millis(250), "max_seen={max_seen:?}");
        Ok(())
    }

    #[test]
    fn wait_or_dir_event_applies_wake_jitter_on_directory_event() -> TestResult {
        let dir = ScratchDir::new("reconn")?;
        let mut watcher = DirWatcher::new(dir.path())?;
        let mut machine = ReconnectMachine::new(
            BackoffConfig {
                initial_ms: 5_000,
                max_ms: 10_000,
                jitter_pct: 0,
            },
            0xABCD_1234,
        );
        let _ = machine.on_failure();

        let trigger_path = dir.path().join("owod.sock");
        let writer = thread::spawn(move || -> io::Result<()> {
            thread::sleep(Duration::from_millis(15));
            let mut f = fs::File::create(&trigger_path)?;
            f.write_all(b"x")
        });

        let start = Instant::now();
        let woken = machine.wait_or_dir_event(Some(&mut watcher));
        let elapsed = start.elapsed();
        writer
            .join()
            .map_err(|_| "writer thread panicked")??;

        assert!(woken, "expected DirWatcher wake");
        assert_eq!(machine.state(), ReconnectState::Disconnected);
        assert!(
            elapsed >= Duration::from_millis(WAKE_JITTER_MIN_MS),
            "expected >= 50ms wake jitter delay, elapsed={elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "expected early wake well before 5s backoff, elapsed={elapsed:?}"
        );
        Ok(())
    }

    #[test]
    fn product_daemon_runner_doubles_backoff_resets_on_connect_and_honors_drain() -> TestResult {
        use crate::sim::SimClock;
        use std::sync::atomic::AtomicBool;

        let clock = SimClock::new(1_000);
        let shutdown = AtomicBool::new(false);
        let cfg = BackoffConfig {
            initial_ms: 100,
            max_ms: 400,
            jitter_pct: 0,
        };
        let mut runner = ProductDaemonRunner::new(cfg, 0x1234, clock.clone());

        let mut connect_times = Vec::new();
        let mut step = 0usize;
        let exit = runner.run(
            &shutdown,
            || {
                connect_times.push(clock.now_ms());
                step += 1;
                match step {
                    // Fail 3 times -> backoff 100ms, 200ms, 400ms.
                    1..=3 => Err(CtlError::io(
                        "connect",
                        io::Error::from(io::ErrorKind::ConnectionRefused),
                    )),
                    // Succeed (resets attempt counter to 0), then hub.draining(150ms).
                    4 => Ok("drain-session"),
                    // Succeed again, then clean disconnect -> fresh 100ms backoff!
                    5 => Ok("disconnect-session"),
                    // Final connect -> clean shutdown.
                    _ => Ok("final-session"),
                }
            },
            |tag| match tag {
                "drain-session" => SessionExit::Draining {
                    reconnect_after_ms: 150,
                },
                "disconnect-session" => SessionExit::Disconnected,
                _ => SessionExit::Shutdown,
            },
        );

        assert_eq!(exit, RunnerExit::Shutdown);
        assert_eq!(connect_times.len(), 6);
        assert_eq!(&connect_times[..4], &[1_000, 1_100, 1_300, 1_700]);
        let drain_delta = connect_times[4].saturating_sub(connect_times[3]);
        assert!(
            (150 + WAKE_JITTER_MIN_MS..=150 + WAKE_JITTER_MAX_MS).contains(&drain_delta),
            "expected drain wait in {}..={}ms, got {drain_delta}ms",
            150 + WAKE_JITTER_MIN_MS,
            150 + WAKE_JITTER_MAX_MS
        );
        // Clean disconnect after reconnect must reset failure backoff back to 100ms.
        assert_eq!(connect_times[5].saturating_sub(connect_times[4]), 100);
        assert_eq!(runner.machine().attempt(), 0);
        Ok(())
    }

    #[test]
    fn product_daemon_runner_exits_immediately_on_shutdown_and_security_halted() -> TestResult {
        use crate::sim::SimClock;
        use std::sync::atomic::AtomicBool;

        // 1. Already-set shutdown flag makes zero connect attempts and advances 0ms.
        let clock = SimClock::new(5_000);
        let shutdown = AtomicBool::new(true);
        let mut runner = ProductDaemonRunner::new(BackoffConfig::default(), 7, clock.clone());
        let mut calls = 0usize;
        let exit = runner.run(
            &shutdown,
            || -> Result<(), CtlError> {
                calls += 1;
                Ok(())
            },
            |()| SessionExit::Disconnected,
        );
        assert_eq!(exit, RunnerExit::Shutdown);
        assert_eq!(calls, 0);
        assert_eq!(clock.now_ms(), 5_000);

        // 2. Security error on connect halts immediately with zero retry and zero sleep.
        let shutdown_live = AtomicBool::new(false);
        let mut sec_runner = ProductDaemonRunner::new(BackoffConfig::default(), 9, clock.clone());
        let mut sec_calls = 0usize;
        let sec_exit = sec_runner.run(
            &shutdown_live,
            || -> Result<(), CtlError> {
                sec_calls += 1;
                Err(CtlError::PeerUidMismatch {
                    peer_uid: 502,
                    expected_uid: 501,
                })
            },
            |()| SessionExit::Shutdown,
        );
        assert_eq!(sec_exit, RunnerExit::SecurityHalted);
        assert_eq!(sec_calls, 1);
        assert_eq!(clock.now_ms(), 5_000);
        assert!(sec_runner.machine().is_security_halted());
        assert!(matches!(
            sec_runner.last_error(),
            Some(CtlError::PeerUidMismatch { .. })
        ));

        // 3. `parse_hub_draining_reconnect_ms` extracts valid hints, clamps extremes, and defaults safely.
        let mut valid = Map::new();
        valid.insert("target_version".into(), Value::String("2.0.1".into()));
        valid.insert("reason".into(), Value::String("self_update".into()));
        valid.insert("deadline_ms".into(), Value::from(2_000));
        valid.insert("reconnect_after_ms".into(), Value::from(250));
        valid.insert("handoff_mode".into(), Value::String("launchd_fd".into()));
        assert_eq!(parse_hub_draining_reconnect_ms(&valid), 250);
        valid.insert("reconnect_after_ms".into(), Value::from(1));
        assert_eq!(parse_hub_draining_reconnect_ms(&valid), MIN_DRAIN_RECONNECT_MS);
        valid.insert("reconnect_after_ms".into(), Value::from(999_999));
        assert_eq!(parse_hub_draining_reconnect_ms(&valid), MAX_DRAIN_RECONNECT_MS);
        assert_eq!(
            parse_hub_draining_reconnect_ms(&Map::new()),
            DEFAULT_DRAIN_RECONNECT_MS
        );
        let mut legacy = Map::new();
        legacy.insert("reconnect_ms".into(), Value::from(125));
        assert_eq!(parse_hub_draining_reconnect_ms(&legacy), 125);
        Ok(())
    }

    #[test]
    fn product_daemon_runner_run_stateful_persists_state_and_handles_fatal() -> TestResult {
        use crate::operate::{CallerIdentity, IdempotencyDecision};
        use crate::sim::SimClock;

        let clock = SimClock::new(10_000);
        let shutdown = AtomicBool::new(false);
        let mut runner = ProductDaemonRunner::new(
            BackoffConfig {
                initial_ms: 10,
                max_ms: 100,
                jitter_pct: 0,
            },
            0x694,
            clock,
        );

        let mut sessions = 0usize;
        let caller = CallerIdentity::default();
        let exit = runner
            .run_stateful::<usize, usize, &'static str, _, _>(
                &shutdown,
                &mut sessions,
                |count, state| {
                    *count += 1;
                    if *count == 1 {
                        state.cursor.observe_snapshot(Some(7), Some(42));
                        if let IdempotencyDecision::Execute(tok) = state.idempotency.begin(
                            &caller,
                            "create",
                            "ik-1",
                            &Map::new(),
                            1_000,
                        ) {
                            let mut ok = Map::new();
                            ok.insert("id".into(), Value::from(99));
                            state.idempotency.complete_ok(tok, ok, 1_000);
                        }
                        let _ = state.config_tracker.record_applied(3);
                        let _ = state.config_tracker.record_apply_error(Some(4), "bad cfg");
                    }
                    Ok(*count)
                },
                |_count, state, n| {
                    if n == 1 {
                        Ok(SessionExit::Disconnected)
                    } else {
                        assert_eq!(state.cursor.hub_epoch(), Some(7));
                        assert_eq!(state.cursor.last_seen_seq(), Some(42));
                        assert!(matches!(
                            state.idempotency.begin(&caller, "create", "ik-1", &Map::new(), 1_100),
                            IdempotencyDecision::ReplayOk(ref m) if m.get("id") == Some(&Value::from(99))
                        ));
                        assert_eq!(state.config_tracker.applied_config_rev(), Some(3));
                        assert_eq!(state.config_tracker.config_apply_error(), Some("bad cfg"));
                        Ok(SessionExit::Shutdown)
                    }
                },
            )
            .map_err(|e| format!("unexpected fatal: {e}"))?;
        assert_eq!(exit, RunnerExit::Shutdown);
        assert_eq!(sessions, 2);
        let saved = runner.session_state().ok_or("missing persisted state")?;
        assert_eq!(saved.cursor.hub_epoch(), Some(7));
        assert_eq!(saved.config_tracker.applied_config_rev(), Some(3));

        // Fatal error terminates immediately with zero retry.
        let mut attempts = 0usize;
        let fatal_res = runner.run_stateful::<usize, (), &'static str, _, _>(
            &shutdown,
            &mut attempts,
            |n, _| {
                *n += 1;
                Err(DaemonStepError::Fatal("db corrupt"))
            },
            |_, _, ()| Ok(SessionExit::Shutdown),
        );
        assert_eq!(fatal_res, Err("db corrupt"));
        assert_eq!(attempts, 1);
        Ok(())
    }
}
