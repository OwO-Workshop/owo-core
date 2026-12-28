import Darwin
import Foundation

/// Injectable monotonic clock seam (`PROG-038`, `CHARTER.md` §9 & §10.5).
public protocol MacroClock: AnyObject, Sendable {
    /// Monotonic time in milliseconds.
    func nowMs() -> UInt64
    /// Monotonic time in nanoseconds (used for sub-millisecond p99 dispatch telemetry).
    func nowNs() -> UInt64
    /// Unix epoch milliseconds used for `log.emit` `ts_ms` stamps.
    func unixEpochMs() -> UInt64
}

/// Production monotonic clock backed by Darwin `CLOCK_UPTIME_RAW` (`CHARTER.md` §10.5).
public final class UptimeClock: MacroClock {
    public init() {}

    public func nowNs() -> UInt64 {
        Darwin.clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
    }

    public func nowMs() -> UInt64 {
        nowNs() / 1_000_000
    }

    public func unixEpochMs() -> UInt64 {
        UInt64(max(0, Date().timeIntervalSince1970 * 1_000))
    }
}

/// Deterministic manual clock for reproducible gesture, lease, and `macros.inject` tests.
public final class ManualClock: MacroClock, @unchecked Sendable {
    /// Default pinned Unix epoch so tests never observe wall-clock `Date()`.
    public static let defaultUnixEpochMs: UInt64 = 1_700_000_000_000

    private let lock = NSLock()
    private var currentNs: UInt64
    private var epochMs: UInt64

    public init(initialMs: UInt64 = 0, unixEpochMs: UInt64 = ManualClock.defaultUnixEpochMs) {
        let (ns, overflow) = initialMs.multipliedReportingOverflow(by: 1_000_000)
        self.currentNs = overflow ? UInt64.max : ns
        self.epochMs = unixEpochMs
    }

    public func nowNs() -> UInt64 {
        lock.lock()
        defer { lock.unlock() }
        return currentNs
    }

    public func nowMs() -> UInt64 {
        nowNs() / 1_000_000
    }

    public func unixEpochMs() -> UInt64 {
        lock.lock()
        defer { lock.unlock() }
        return epochMs
    }

    public func setUnixEpochMs(_ value: UInt64) {
        lock.lock()
        epochMs = value
        lock.unlock()
    }

    public func advance(ms: UInt64) {
        lock.lock()
        defer { lock.unlock() }
        let (deltaNs, overflow) = ms.multipliedReportingOverflow(by: 1_000_000)
        if overflow {
            currentNs = UInt64.max
        } else {
            let (sum, sumOverflow) = currentNs.addingReportingOverflow(deltaNs)
            currentNs = sumOverflow ? UInt64.max : sum
        }
        let (epochSum, epochOverflow) = epochMs.addingReportingOverflow(ms)
        epochMs = epochOverflow ? UInt64.max : epochSum
    }
}
