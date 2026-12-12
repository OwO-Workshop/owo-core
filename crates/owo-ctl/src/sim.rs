//! Compile-time testability and simulation seams (`RULE-030` / `PROG-035`).
//!
//! Compiled ONLY under `#[cfg(any(test, feature = "sim"))]`; release builds contain zero sim symbols.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::CtlError;
use crate::peer::{CallerOrigin, VerifiedPeer};

/// Compile-time transport seam for deterministic in-memory protocol testing.
pub trait CtlTransport: Read + Write {}

impl<T: Read + Write> CtlTransport for T {}

/// Compile-time listener seam for deterministic in-memory accept loops.
pub trait CtlListener {
    type Stream: CtlTransport;

    /// Accepts the next simulated connection and its verified peer credentials.
    fn accept(&mut self) -> Result<(Self::Stream, VerifiedPeer), CtlError>;
}

/// Milliseconds per second for `timespec` conversion.
const MILLIS_PER_SEC: u64 = 1_000;

/// Nanoseconds per millisecond for `timespec` conversion.
const NANOS_PER_MILLI: u64 = 1_000_000;

/// Exclusive upper bound on valid `timespec::tv_nsec`.
const NANOS_PER_SEC: u64 = 1_000_000_000;

/// Platform clock ID for [`UptimeClock`]: macOS uses `CLOCK_UPTIME_RAW` (monotonic uptime
/// unaffected by NTP/wall-clock slew); non-macOS targets fall back to `CLOCK_MONOTONIC`.
#[cfg(target_os = "macos")]
const UPTIME_CLOCK_ID: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
/// Platform clock ID for [`UptimeClock`] on non-macOS targets (`CLOCK_MONOTONIC`).
#[cfg(not(target_os = "macos"))]
const UPTIME_CLOCK_ID: libc::clockid_t = libc::CLOCK_MONOTONIC;

/// Compile-time monotonic clock seam (replaces wall-clock sleeps in sim/tests).
pub trait Clock {
    /// Returns the current monotonic timestamp in milliseconds.
    fn now_ms(&self) -> u64;

    /// Advances or sleeps by `duration`.
    fn sleep(&self, duration: Duration);
}

/// Production monotonic uptime clock backed by macOS `CLOCK_UPTIME_RAW`
/// via `libc::clock_gettime`.
#[derive(Debug, Default, Clone, Copy)]
pub struct UptimeClock;

impl UptimeClock {
    /// Creates a new production [`UptimeClock`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Reads the monotonic uptime clock in milliseconds via `libc::clock_gettime`.
    pub fn read_ms() -> io::Result<u64> {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid, aligned, writable `libc::timespec` pointer for the syscall.
        let rc = unsafe { libc::clock_gettime(UPTIME_CLOCK_ID, &raw mut ts) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        timespec_to_ms(ts)
    }
}

/// Convert a validated `libc::timespec` to truncated monotonic milliseconds, rejecting
/// negative fields, out-of-range nanoseconds (`>= 1_000_000_000`), and `u64` overflow.
fn timespec_to_ms(ts: libc::timespec) -> io::Result<u64> {
    let secs = u64::try_from(ts.tv_sec)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative clock_gettime tv_sec"))?;
    let nanos = u64::try_from(ts.tv_nsec).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "negative clock_gettime tv_nsec")
    })?;
    if nanos >= NANOS_PER_SEC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "out-of-range clock_gettime tv_nsec",
        ));
    }
    let sec_ms = secs.checked_mul(MILLIS_PER_SEC).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "clock_gettime millisecond overflow",
        )
    })?;
    sec_ms.checked_add(nanos / NANOS_PER_MILLI).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "clock_gettime millisecond overflow",
        )
    })
}

impl Clock for UptimeClock {
    fn now_ms(&self) -> u64 {
        // `Clock::now_ms` is infallible under `panic = "deny"`; callers needing syscall error
        // handling should invoke `UptimeClock::read_ms()`.
        Self::read_ms().unwrap_or(0)
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Compile-time peer authentication seam for injecting pass/fail auth verdicts.
pub trait PeerAuth {
    /// Evaluates peer credentials for a simulated peer identifier.
    fn verify(&self, peer_id: u64) -> Result<VerifiedPeer, CtlError>;
}

/// Deterministic simulated clock with zero wall-clock sleeps.
#[derive(Debug, Clone)]
pub struct SimClock {
    now_ms: Arc<Mutex<u64>>,
}

impl SimClock {
    /// Creates a new simulated clock starting at `initial_ms`.
    #[must_use]
    pub fn new(initial_ms: u64) -> Self {
        Self {
            now_ms: Arc::new(Mutex::new(initial_ms)),
        }
    }

    /// Advances the clock by `delta_ms` milliseconds (clamping at `u64::MAX` on overflow).
    pub fn advance_ms(&self, delta_ms: u64) {
        let mut guard = self
            .now_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Clamping keeps simulated monotonic time well-defined on huge advances.
        *guard = guard.saturating_add(delta_ms);
    }

    /// Advances the clock by `delta`.
    pub fn advance(&self, delta: Duration) {
        // Clamp `u128` milliseconds at `u64::MAX` to match `advance_ms` saturating semantics.
        let add = u64::try_from(delta.as_millis()).unwrap_or(u64::MAX);
        self.advance_ms(add);
    }
}

impl Clock for SimClock {
    fn now_ms(&self) -> u64 {
        *self
            .now_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn sleep(&self, duration: Duration) {
        self.advance(duration);
    }
}

/// Deterministic peer authenticator returning a fixed verdict.
#[derive(Debug, Clone)]
pub struct SimPeerAuth {
    verdict: Result<VerifiedPeer, String>,
}

impl SimPeerAuth {
    /// Constructs an authenticator that accepts with `peer`.
    #[must_use]
    pub fn allow(peer: VerifiedPeer) -> Self {
        Self { verdict: Ok(peer) }
    }

    /// Constructs an authenticator that fails closed with `reason`.
    #[must_use]
    pub fn deny(reason: impl Into<String>) -> Self {
        Self {
            verdict: Err(reason.into()),
        }
    }

    /// Convenience helper building a valid synthetic [`VerifiedPeer`].
    #[must_use]
    pub fn synthetic_peer(uid: u32, pid: i32, origin: CallerOrigin) -> VerifiedPeer {
        VerifiedPeer {
            euid: uid,
            egid: uid,
            pid,
            pidversion: 1,
            audit_token: [uid, uid, uid, uid, uid, pid as u32, 0, 1],
            code_signing: None,
            origin,
        }
    }
}

impl PeerAuth for SimPeerAuth {
    fn verify(&self, _peer_id: u64) -> Result<VerifiedPeer, CtlError> {
        match &self.verdict {
            Ok(peer) => Ok(peer.clone()),
            Err(reason) => Err(CtlError::PeerAuth(reason.clone())),
        }
    }
}

/// One end of a full-duplex in-memory byte pipe implementing [`CtlTransport`].
#[derive(Debug, Clone)]
pub struct InMemoryTransport {
    rx: Arc<Mutex<VecDeque<u8>>>,
    tx: Arc<Mutex<VecDeque<u8>>>,
}

impl InMemoryTransport {
    /// Creates a connected pair of bidirectional in-memory transports.
    #[must_use]
    pub fn pair() -> (Self, Self) {
        let a_to_b = Arc::new(Mutex::new(VecDeque::new()));
        let b_to_a = Arc::new(Mutex::new(VecDeque::new()));
        let a = Self {
            rx: Arc::clone(&b_to_a),
            tx: Arc::clone(&a_to_b),
        };
        let b = Self {
            rx: a_to_b,
            tx: b_to_a,
        };
        (a, b)
    }
}

impl Read for InMemoryTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut guard = self
            .rx
            .lock()
            .map_err(|_| io::Error::other("in-memory rx lock poisoned"))?;
        let mut count = 0;
        for slot in buf.iter_mut() {
            match guard.pop_front() {
                Some(b) => {
                    *slot = b;
                    count += 1;
                }
                None => break,
            }
        }
        Ok(count)
    }
}

impl Write for InMemoryTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .tx
            .lock()
            .map_err(|_| io::Error::other("in-memory tx lock poisoned"))?;
        guard.extend(buf.iter().copied());
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Deterministic in-memory listener queue implementing [`CtlListener`].
#[derive(Debug, Default)]
pub struct InMemoryListener {
    pending: VecDeque<(InMemoryTransport, VerifiedPeer)>,
}

impl InMemoryListener {
    /// Creates an empty in-memory listener.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueues a simulated client connection and returns the client-side transport.
    #[must_use]
    pub fn connect(&mut self, peer: VerifiedPeer) -> InMemoryTransport {
        let (client_end, server_end) = InMemoryTransport::pair();
        self.pending.push_back((server_end, peer));
        client_end
    }
}

impl CtlListener for InMemoryListener {
    type Stream = InMemoryTransport;

    fn accept(&mut self) -> Result<(Self::Stream, VerifiedPeer), CtlError> {
        self.pending
            .pop_front()
            .ok_or_else(|| CtlError::Timeout("no pending simulated connection".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sim_clock_advance_ms_is_deterministic_and_saturating() {
        let clock = SimClock::new(100);
        assert_eq!(clock.now_ms(), 100);

        clock.advance_ms(0);
        assert_eq!(clock.now_ms(), 100);

        clock.advance_ms(250);
        assert_eq!(clock.now_ms(), 350);

        clock.sleep(Duration::from_millis(50));
        assert_eq!(clock.now_ms(), 400);

        clock.advance_ms(u64::MAX);
        assert_eq!(clock.now_ms(), u64::MAX);
    }

    #[test]
    fn uptime_clock_reads_monotonic_milliseconds_and_sleeps() -> io::Result<()> {
        let clock = UptimeClock::new();
        let t0 = UptimeClock::read_ms()?;
        let c0 = clock.now_ms();
        assert!(c0 >= t0, "Clock::now_ms should be monotonic relative to read_ms");

        clock.sleep(Duration::from_millis(5));
        let t1 = clock.now_ms();
        assert!(t1 >= c0, "UptimeClock must never move backwards");
        assert!(t1 > 0, "CLOCK_UPTIME_RAW uptime should be positive on a running host");
        Ok(())
    }

    #[test]
    fn timespec_to_ms_validates_bounds_and_overflow() -> io::Result<()> {
        assert_eq!(
            timespec_to_ms(libc::timespec {
                tv_sec: 12,
                tv_nsec: 999_999_999,
            })?,
            12_999
        );
        assert_eq!(
            timespec_to_ms(libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            })?,
            0
        );
        let neg_sec = timespec_to_ms(libc::timespec {
            tv_sec: -1,
            tv_nsec: 0,
        });
        assert_eq!(neg_sec.err().map(|e| e.kind()), Some(io::ErrorKind::InvalidData));

        let neg_nsec = timespec_to_ms(libc::timespec {
            tv_sec: 1,
            tv_nsec: -1,
        });
        assert_eq!(neg_nsec.err().map(|e| e.kind()), Some(io::ErrorKind::InvalidData));

        let oob_nsec = timespec_to_ms(libc::timespec {
            tv_sec: 1,
            tv_nsec: 1_000_000_000,
        });
        assert_eq!(oob_nsec.err().map(|e| e.kind()), Some(io::ErrorKind::InvalidData));

        let mul_overflow = timespec_to_ms(libc::timespec {
            tv_sec: libc::time_t::MAX,
            tv_nsec: 0,
        });
        assert_eq!(
            mul_overflow.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );

        let add_overflow = timespec_to_ms(libc::timespec {
            tv_sec: 18_446_744_073_709_551,
            tv_nsec: 616_000_000,
        });
        assert_eq!(
            add_overflow.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        Ok(())
    }
}
