//! Reconnect state machine with seeded jittered exponential backoff (`250 ms`..`10 s`),
//! terminal `SecurityHalted` on security errors, and `EVFILT_VNODE` socket-directory wake
//! support with `50..=300 ms` wake jitter.

use std::time::Duration;

use crate::error::CtlError;
use crate::io_poll::DirWatcher;

/// Minimum reconnect wake jitter in milliseconds to stagger simultaneous client reconnects
/// after `EVFILT_VNODE` socket appearance or sleep-wake transitions.
pub const WAKE_JITTER_MIN_MS: u64 = 50;

/// Maximum reconnect wake jitter in milliseconds (`50..=300 ms` inclusive).
pub const WAKE_JITTER_MAX_MS: u64 = 300;

/// Configuration for jittered exponential backoff (`SPEC.md` §1: `250 ms`..`10 s`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackoffConfig {
    pub initial_ms: u64,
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
    Disconnected,
    WaitingBackoff { attempt: u32, delay: Duration },
    Connecting,
    Handshaking,
    Connected,
    /// Terminal fail-closed state entered on host-security errors; never schedules retries.
    SecurityHalted,
}

/// Returns `true` when `err` represents a host-security violation that MUST transition
/// [`ReconnectMachine`] into terminal [`ReconnectState::SecurityHalted`] with zero retry.
#[must_use]
pub const fn is_security_error(err: &CtlError) -> bool {
    matches!(
        err,
        CtlError::InsecurePermissions { .. }
            | CtlError::SymlinkRefused(_)
            | CtlError::PeerUidMismatch { .. }
            | CtlError::PeerAuth(_)
            | CtlError::PtyAncestryDenied(_)
    )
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
        let shift = self.attempt.min(16);
        let exp = self
            .config
            .initial_ms
            .saturating_mul(1u64.checked_shl(shift).unwrap_or(u64::MAX));
        let base_ms = exp.min(self.config.max_ms).max(1);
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

        let delay = Duration::from_millis(jittered_ms.clamp(1, self.config.max_ms));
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

    /// Schedules a `50..=300 ms` wake jitter wait without incrementing `attempt` (`None` if
    /// terminally `SecurityHalted`).
    pub fn on_wake_jitter(&mut self) -> Option<Duration> {
        let delay = self.next_wake_jitter()?;
        self.state = ReconnectState::WaitingBackoff {
            attempt: self.attempt,
            delay,
        };
        Some(delay)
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
    /// Returns `true` if woken early by a directory event, `false` if the backoff timer elapsed
    /// (or if not in `WaitingBackoff`, including `SecurityHalted`).
    pub fn wait_or_dir_event(&mut self, watcher: Option<&mut DirWatcher>) -> bool {
        let delay = match self.state {
            ReconnectState::WaitingBackoff { delay, .. } => delay,
            _ => return false,
        };
        if let Some(dir_watcher) = watcher {
            match dir_watcher.wait_change(delay) {
                Ok(true) => {
                    if let Some(jitter) = self.next_wake_jitter() {
                        std::thread::sleep(jitter);
                    }
                    self.on_dir_event();
                    return true;
                }
                Ok(false) | Err(_) => {
                    self.state = ReconnectState::Disconnected;
                    return false;
                }
            }
        }
        std::thread::sleep(delay);
        self.state = ReconnectState::Disconnected;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{CtlError, ErrorCode, ErrorObject};
    use std::fs;
    use std::io::{self, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::Instant;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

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
            assert_eq!(m.on_wake_jitter(), None);
            assert_eq!(m.state(), ReconnectState::SecurityHalted);
            assert!(!m.wait_or_dir_event(None));
            assert_eq!(m.state(), ReconnectState::SecurityHalted);
        }
    }

    #[test]
    fn transient_errors_schedule_backoff_without_halting() {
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

        let scheduled = m1.on_wake_jitter().ok_or("expected scheduled wake jitter")?;
        assert!(scheduled >= min_bound && scheduled <= max_bound);
        assert_eq!(
            m1.state(),
            ReconnectState::WaitingBackoff {
                attempt: 0,
                delay: scheduled,
            }
        );
        Ok(())
    }

    #[test]
    fn wait_or_dir_event_applies_wake_jitter_on_directory_event() -> TestResult {
        let base = std::env::var_os("OWO_TEST_TMPDIR")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(crate::transport::darwin_user_temp_dir)
            .or_else(|| {
                std::env::var_os("TMPDIR")
                    .map(PathBuf::from)
                    .filter(|p| !p.as_os_str().is_empty())
            })
            .ok_or("no private temp dir available")?;
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("owo-ctl-reconn-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;

        let mut watcher = DirWatcher::new(&dir)?;
        let mut machine = ReconnectMachine::new(
            BackoffConfig {
                initial_ms: 5_000,
                max_ms: 10_000,
                jitter_pct: 0,
            },
            0xABCD_1234,
        );
        let _ = machine.on_failure();

        let trigger_path = dir.join("owod.sock");
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            if let Ok(mut f) = fs::File::create(&trigger_path) {
                let _ = f.write_all(b"x");
            }
        });

        let start = Instant::now();
        let woken = machine.wait_or_dir_event(Some(&mut watcher));
        let elapsed = start.elapsed();
        let _ = writer.join();
        let _ = fs::remove_dir_all(&dir);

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
}
