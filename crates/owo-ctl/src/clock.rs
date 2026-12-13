//! Monotonic clock seam and macOS `CLOCK_UPTIME_RAW` production clock (`CHARTER.md` §9, §10.5).
//!
//! Un-gated so production daemons, headless capture/inject consumers, and integration tests
//! can use [`Clock`] and [`UptimeClock`] without enabling the `sim` feature.

use std::io;
use std::time::Duration;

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

/// Compile-time monotonic clock seam (replaces wall-clock sleeps in headless/sim tests).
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
        let ts = read_uptime_timespec()?;
        timespec_to_ms(ts)
    }

    /// Reads the monotonic uptime clock in nanoseconds via `libc::clock_gettime`.
    pub fn read_ns() -> io::Result<u64> {
        let ts = read_uptime_timespec()?;
        let secs = u64::try_from(ts.tv_sec).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "negative clock_gettime tv_sec")
        })?;
        let nanos = u64::try_from(ts.tv_nsec).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "negative clock_gettime tv_nsec")
        })?;
        if nanos >= NANOS_PER_SEC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "out-of-range clock_gettime tv_nsec",
            ));
        }
        secs.checked_mul(NANOS_PER_SEC)
            .and_then(|s| s.checked_add(nanos))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "clock_gettime nanosecond overflow")
            })
    }
}

fn read_uptime_timespec() -> io::Result<libc::timespec> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, aligned, writable `libc::timespec` pointer for the syscall.
    let rc = unsafe { libc::clock_gettime(UPTIME_CLOCK_ID, &raw mut ts) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(ts)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_clock_reads_monotonic_milliseconds_and_sleeps() -> io::Result<()> {
        let clock = UptimeClock::new();
        let t0 = UptimeClock::read_ms()?;
        let c0 = clock.now_ms();
        assert!(
            c0 >= t0,
            "Clock::now_ms should be monotonic relative to read_ms"
        );

        clock.sleep(Duration::from_millis(5));
        let t1 = clock.now_ms();
        assert!(t1 >= c0, "UptimeClock must never move backwards");
        assert!(
            t1 > 0,
            "CLOCK_UPTIME_RAW uptime should be positive on a running host"
        );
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
        assert_eq!(
            neg_sec.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );

        let neg_nsec = timespec_to_ms(libc::timespec {
            tv_sec: 1,
            tv_nsec: -1,
        });
        assert_eq!(
            neg_nsec.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );

        let oob_nsec = timespec_to_ms(libc::timespec {
            tv_sec: 1,
            tv_nsec: 1_000_000_000,
        });
        assert_eq!(
            oob_nsec.err().map(|e| e.kind()),
            Some(io::ErrorKind::InvalidData)
        );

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
