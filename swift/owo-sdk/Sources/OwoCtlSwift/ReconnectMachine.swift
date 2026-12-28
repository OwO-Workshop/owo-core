import Foundation

/// Minimum reconnect wake jitter in milliseconds to stagger simultaneous client reconnects
/// after socket-directory appearance or sleep-wake transitions (`50..=300 ms`).
public let wakeJitterMinMs: UInt64 = 50

/// Maximum reconnect wake jitter in milliseconds (`50..=300 ms` inclusive).
public let wakeJitterMaxMs: UInt64 = 300

/// Configuration for jittered exponential backoff (`250 ms`..`10 s`, `+/- 25%` default).
public struct BackoffConfig: Sendable, Equatable {
    public let initialMs: UInt64
    public let maxMs: UInt64
    /// Symmetric jitter percentage (`0..=50`, default `25` -> `+/- 25%`).
    public let jitterPct: UInt8

    public init(initialMs: UInt64 = 250, maxMs: UInt64 = 10_000, jitterPct: UInt8 = 25) {
        self.initialMs = initialMs
        self.maxMs = maxMs
        self.jitterPct = jitterPct
    }
}

/// Lifecycle state of a reconnecting `OwoCtlSwift` client, matching Rust `owo_ctl::ReconnectState`.
public enum ReconnectState: Sendable, Equatable {
    case disconnected
    case waitingBackoff(attempt: UInt32, delayMs: UInt64)
    case connecting
    case handshaking
    case connected
    /// Terminal fail-closed state entered on host-security errors; never schedules retries.
    case securityHalted
}

/// Default `hub.draining` reconnect delay when notification params omit `reconnect_after_ms`.
public let defaultDrainReconnectMs: UInt64 = 100

/// Minimum clamped `hub.draining` reconnect wait in milliseconds.
public let minDrainReconnectMs: UInt64 = 10

/// Maximum clamped `hub.draining` reconnect wait in milliseconds.
public let maxDrainReconnectMs: UInt64 = 10_000

/// Extracts and clamps `reconnect_after_ms` from `hub.draining` notification params.
public func parseHubDrainingReconnectMs(_ params: [String: JSONValue]) -> UInt64 {
    let raw = params["reconnect_after_ms"]?.uintValue ?? defaultDrainReconnectMs
    return min(max(raw, minDrainReconnectMs), maxDrainReconnectMs)
}

/// Returns `true` when `error` is a duplicate live registration (`CONFLICT`) that must exit cleanly.
public func isConflictError(_ error: OwoCtlError) -> Bool {
    if case .remoteError(let obj) = error {
        return obj.code == .conflict
    }
    return false
}

/// Returns `true` when `error` represents a host-security violation that MUST transition
/// `ReconnectMachine` into terminal `.securityHalted` with zero retry.
public func isSecurityError(_ error: OwoCtlError) -> Bool {
    switch error {
    case .insecurePermissions,
        .symlinkRefused,
        .peerUidMismatch,
        .peerAuth:
        return true
    case .remoteError(let obj):
        return obj.code == .unauthorized || obj.code == .ptyAncestryDenied
    default:
        return false
    }
}

/// Deterministic seeded xorshift64* PRNG (exact mathematical parity with Rust `owo_ctl::reconnect`).
private struct SeededRng: Sendable, Equatable {
    private var state: UInt64

    init(seed: UInt64) {
        self.state = seed == 0 ? 0x9E37_79B9_7F4A_7C15 : seed
    }

    mutating func nextUInt64() -> UInt64 {
        var x = state
        x ^= x >> 12
        x ^= x << 25
        x ^= x >> 27
        state = x
        return x &* 0x2545_F491_4F6C_DD1D
    }
}

private func saturatingMul(_ a: UInt64, _ b: UInt64) -> UInt64 {
    let (product, overflow) = a.multipliedReportingOverflow(by: b)
    return overflow ? UInt64.max : product
}

private func saturatingAdd(_ a: UInt64, _ b: UInt64) -> UInt64 {
    let (sum, overflow) = a.addingReportingOverflow(b)
    return overflow ? UInt64.max : sum
}

private func saturatingSub(_ a: UInt64, _ b: UInt64) -> UInt64 {
    a >= b ? a - b : 0
}

/// Pure, zero-dependency, deterministic reconnect state machine with seeded jittered exponential
/// backoff (`250 ms`..`10 s`, `+/- 25%`) and terminal `.securityHalted` fail-closed invariance.
public struct ReconnectMachine: Sendable, Equatable {
    public let config: BackoffConfig
    private var rng: SeededRng
    public private(set) var state: ReconnectState
    public private(set) var attempt: UInt32

    /// Creates a new reconnect machine with an explicit PRNG seed for deterministic replay.
    public init(config: BackoffConfig = BackoffConfig(), seed: UInt64) {
        self.config = config
        self.rng = SeededRng(seed: seed)
        self.state = .disconnected
        self.attempt = 0
    }

    /// Returns `true` if the machine has entered terminal `.securityHalted`.
    public var isSecurityHalted: Bool {
        state == .securityHalted
    }

    /// Transitions into `.connecting` (no-op if terminally `.securityHalted`).
    public mutating func onConnectStart() {
        guard !isSecurityHalted else { return }
        state = .connecting
    }

    /// Transitions into `.handshaking` after transport connect succeeds (no-op if `.securityHalted`).
    public mutating func onTransportConnected() {
        guard !isSecurityHalted else { return }
        state = .handshaking
    }

    /// Resets backoff attempt counter and transitions into `.connected` after `hello` succeeds
    /// (no-op if terminally `.securityHalted`).
    public mutating func onHandshakeComplete() {
        guard !isSecurityHalted else { return }
        attempt = 0
        state = .connected
    }

    /// Permanently halts reconnection due to a host-security violation (zero retry).
    public mutating func onSecurityHalt() {
        state = .securityHalted
    }

    /// Classifies `error`: enters terminal `.securityHalted` and returns `nil` on security errors,
    /// returns `nil` without retry on `CONFLICT`, or records a retryable failure and returns the
    /// next jittered backoff delay in milliseconds.
    public mutating func onError(_ error: OwoCtlError) -> UInt64? {
        guard !isSecurityHalted else { return nil }
        if isSecurityError(error) {
            onSecurityHalt()
            return nil
        }
        if isConflictError(error) {
            onConflictCleanExit()
            return nil
        }
        return onFailure()
    }

    /// Duplicate live registration (`CONFLICT`): leave reconnect idle with zero retry and no backoff escalation.
    public mutating func onConflictCleanExit() {
        guard !isSecurityHalted else { return }
        state = .disconnected
    }

    /// `hub.draining` reconnect wait: `reconnect_after_ms` plus `50..=300 ms` jitter, without escalating `attempt`.
    public mutating func onHubDraining(reconnectAfterMs: UInt64) -> UInt64 {
        guard !isSecurityHalted else { return 0 }
        let base = min(max(reconnectAfterMs, minDrainReconnectMs), maxDrainReconnectMs)
        let jitter = nextWakeJitterMs() ?? 0
        state = .disconnected
        return saturatingAdd(base, jitter)
    }

    /// Records a connection/handshake failure or disconnect and returns the next jittered delay
    /// in milliseconds.
    ///
    /// If already terminally `.securityHalted`, stays halted and returns `0` without advancing
    /// `attempt`.
    public mutating func onFailure() -> UInt64 {
        guard !isSecurityHalted else { return 0 }

        let maxMs = max(config.maxMs, 1)
        let shift = min(attempt, 16)
        let factor: UInt64 = UInt64(1) << shift
        let exp = saturatingMul(config.initialMs, factor)
        let baseMs = max(min(exp, maxMs), 1)
        attempt = attempt == UInt32.max ? UInt32.max : attempt + 1

        let jitterPct = UInt64(min(config.jitterPct, 50))
        let jitteredMs: UInt64
        if jitterPct == 0 {
            jitteredMs = baseMs
        } else {
            let span = saturatingMul(baseMs, jitterPct) / 100
            if span == 0 {
                jitteredMs = baseMs
            } else {
                let width = saturatingAdd(saturatingMul(span, 2), 1)
                let sample = rng.nextUInt64() % width
                jitteredMs = saturatingAdd(saturatingSub(baseMs, span), sample)
            }
        }

        let delayMs = min(max(jitteredMs, 1), maxMs)
        state = .waitingBackoff(attempt: attempt, delayMs: delayMs)
        return delayMs
    }

    /// Draws a deterministic seeded wake jitter in `50..=300 ms` (`nil` if `.securityHalted`).
    public mutating func nextWakeJitterMs() -> UInt64? {
        guard !isSecurityHalted else { return nil }
        let span = wakeJitterMaxMs - wakeJitterMinMs + 1
        return wakeJitterMinMs + (rng.nextUInt64() % span)
    }

    /// Cancels remaining backoff sleep when a directory watcher signals `owod.sock` appeared,
    /// moving back to `.disconnected` for immediate retry (no-op if not `.waitingBackoff` or
    /// if `.securityHalted`).
    public mutating func onDirEvent() {
        if case .waitingBackoff = state {
            state = .disconnected
        }
    }
}
