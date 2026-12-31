import Darwin
import Foundation

// MARK: - Clock & Directory-Watch Seams (Zero-AppKit)

/// Monotonic millisecond clock seam for deterministic reconnect, backoff, and wake-jitter replay.
public protocol OwoDaemonClock: Sendable {
    func nowMs() -> UInt64
}

/// Live monotonic uptime clock backed by `CLOCK_UPTIME_RAW`.
public struct SystemOwoDaemonClock: OwoDaemonClock {
    public init() {}
    public func nowMs() -> UInt64 { monotonicUptimeMs() }
}

/// Stoppable handle returned by an injectable directory-watcher seam.
public protocol OwoLifecycleWatchHandle: AnyObject, Sendable {
    func stop()
}

/// Factory installing a socket-directory watch that invokes `onEvent` on filesystem changes.
public typealias OwoDirectoryWatcherFactory = @Sendable (
    _ socketPath: String,
    _ onEvent: @escaping @Sendable () -> Void
) -> any OwoLifecycleWatchHandle

// MARK: - Unified Notification & `config.changed` Normalization

/// Canonical normalized inbound notification from `owod` across direct topic frames and EventBus
/// envelopes (`event.emit`, `events.emit`, `events.event`).
public struct OwoNormalizedNotification: Sendable, Equatable {
    /// Canonical event topic name (unwrapped from EventBus envelopes when applicable).
    public let topic: String
    /// Event payload map (inner `payload` object when present, else top-level `params`).
    public let payload: [String: JSONValue]
    /// Original wire `notify` method name before normalization.
    public let rawMethod: String
    /// Original wire `notify` parameters before normalization.
    public let rawParams: [String: JSONValue]

    public init(
        topic: String,
        payload: [String: JSONValue],
        rawMethod: String,
        rawParams: [String: JSONValue]
    ) {
        self.topic = topic
        self.payload = payload
        self.rawMethod = rawMethod
        self.rawParams = rawParams
    }

    /// Normalizes `event.emit`, `events.emit`, `events.event`, and direct topic notifications.
    public static func normalize(
        method: String,
        params: [String: JSONValue]
    ) -> OwoNormalizedNotification? {
        switch method {
        case "event.emit", "events.emit", "events.event":
            guard let topic = params["topic"]?.stringValue, !topic.isEmpty else {
                return nil
            }
            let payload = params["payload"]?.objectValue ?? params
            return OwoNormalizedNotification(
                topic: topic,
                payload: payload,
                rawMethod: method,
                rawParams: params
            )
        default:
            return OwoNormalizedNotification(
                topic: method,
                payload: params,
                rawMethod: method,
                rawParams: params
            )
        }
    }
}

/// Parsed `config.changed` payload normalized identically across all Swift daemons.
public struct OwoConfigChangedNotification: Sendable, Equatable {
    /// Authoritative `config_rev` reported by `owod`, if present.
    public let configRev: UInt64?
    /// List of changed config keys; empty means a full config reload is required.
    public let changedKeys: [String]
    /// Client ID that originated the mutation (used to skip redundant self-echo reloads).
    public let originClientId: String?
    /// Normalized `config.changed` payload map.
    public let payload: [String: JSONValue]

    public init(
        configRev: UInt64?,
        changedKeys: [String],
        originClientId: String?,
        payload: [String: JSONValue]
    ) {
        self.configRev = configRev
        self.changedKeys = changedKeys
        self.originClientId = originClientId
        self.payload = payload
    }

    /// Extracts a `config.changed` payload from a direct `config.changed` notify or an EventBus
    /// `event.emit` / `events.emit` / `events.event` envelope.
    public static func parse(
        method: String,
        params: [String: JSONValue]
    ) -> OwoConfigChangedNotification? {
        guard let norm = OwoNormalizedNotification.normalize(method: method, params: params),
              norm.topic == "config.changed"
        else {
            return nil
        }
        let rev = norm.payload["config_rev"]?.uintValue ?? params["config_rev"]?.uintValue
        let changedKeys = norm.payload["changed_keys"]?.arrayValue?.compactMap(\.stringValue) ?? []
        let originClientId = norm.payload["origin_client_id"]?.stringValue
        return OwoConfigChangedNotification(
            configRev: rev,
            changedKeys: changedKeys,
            originClientId: originClientId,
            payload: norm.payload
        )
    }

    /// Returns `true` when `changedKeys` is empty (full reload) or any changed key matches `predicate`.
    public func affects(_ predicate: (String) -> Bool) -> Bool {
        changedKeys.isEmpty || changedKeys.contains(where: predicate)
    }
}

// MARK: - Shared Product-Daemon Lifecycle State Machine & Shutdown Gate

/// Typed classification of a product-daemon disconnect or connect failure.
public enum OwoDisconnectDisposition: Sendable, Equatable {
    /// Retry scheduled after `delayMs` (`isHubDraining == true` preserves `attempt == 0`).
    case retry(delayMs: UInt64, isHubDraining: Bool)
    /// Duplicate live registration (`CONFLICT`): clean idle exit with zero retry.
    case conflictExit
    /// Terminal host-security violation: fail closed with zero retry.
    case securityHalted
    /// Explicit `lifecycle.quit`: clean stop with zero retry.
    case quit
}

/// Live `AF_UNIX` specialization of [`OwoDaemonLifecycle`].
public typealias UnixOwoDaemonLifecycle = OwoDaemonLifecycle<UnixSocketStream>

// Non-generic latch avoids Swift 6 #SendableMetatypes warnings when capturing into `@Sendable` watcher closures.
private final class ReconnectWakeLatch: @unchecked Sendable {
    private let lock = NSLock()
    private var pending = false

    func mark() {
        lock.withLock { pending = true }
    }

    func clear() {
        lock.withLock { pending = false }
    }

    func consume() -> Bool {
        lock.withLock {
            let was = pending
            pending = false
            return was
        }
    }
}

private func saturatingAdd(_ lhs: UInt64, _ rhs: UInt64) -> UInt64 {
    let (sum, overflow) = lhs.addingReportingOverflow(rhs)
    return overflow ? UInt64.max : sum
}

/// Shared product-daemon lifecycle engine owning `WakePipe`, `ReconnectMachine` (`hub.draining`
/// + exponential backoff + terminal `.securityHalted`), directory-watch and external sleep-wake
/// acceleration, `SyncCursor`, `IdempotencyTable`, and deferred-quit / shutdown gating.
///
/// Strictly Foundation/Darwin-only (zero AppKit): apps wire host sleep-wake notifications at
/// the app boundary by calling [`signalWake()`].
public final class OwoDaemonLifecycle<Transport: OwoCtlTransport>: @unchecked Sendable {
    /// FD-pinned wakeup pipe used for 0 Hz connected and disconnected idle loops.
    public let wakePipe: WakePipe
    /// Bounded owner-side idempotency table shared across reconnects for `service.call` deduplication.
    public let idempotency: IdempotencyTable
    /// Monotonic millisecond clock driving backoff, drain holdoff, and wake-jitter deadlines.
    public let clock: any OwoDaemonClock

    private let lock = NSLock()
    private let wakeLatch = ReconnectWakeLatch()
    private var reconnectMachine: ReconnectMachine
    private var _cursor: SyncCursor
    private var _activeHost: OwoDaemonHostSession<Transport>?
    private var _nextReconnectAtMs: UInt64 = 0
    private var _stopRequested = false
    private var _conflictExited = false
    private var _watchHandle: (any OwoLifecycleWatchHandle)?
    private var _lastHubDrainingReconnectMs: UInt64?

    public init(
        backoff: BackoffConfig = BackoffConfig(),
        seed: UInt64 = UInt64(max(1, Darwin.getpid())) ^ monotonicUptimeMs(),
        clock: any OwoDaemonClock = SystemOwoDaemonClock(),
        cursor: SyncCursor = SyncCursor(),
        idempotency: IdempotencyTable = IdempotencyTable(),
        wakePipe: WakePipe? = nil
    ) throws {
        self.wakePipe = try wakePipe ?? WakePipe()
        self.clock = clock
        self.idempotency = idempotency
        self._cursor = cursor
        self.reconnectMachine = ReconnectMachine(config: backoff, seed: seed)
    }

    deinit {
        stopDirectoryWatch()
        let host = lock.withLock { () -> OwoDaemonHostSession<Transport>? in
            let current = _activeHost
            _activeHost = nil
            return current
        }
        host?.close()
        wakePipe.close()
    }

    /// Returns `true` once clean shutdown (`signalStop` or `lifecycle.quit`) has been requested.
    public var isStopRequested: Bool {
        lock.withLock { _stopRequested }
    }

    /// Returns `true` after a terminal peer/path security violation (`fail-closed`, no retry).
    public var isSecurityHalted: Bool {
        lock.withLock { reconnectMachine.isSecurityHalted }
    }

    /// Returns `true` after a terminal `CONFLICT` registration rejection; prevents reconnect retry loops.
    public var isConflictExited: Bool {
        lock.withLock { _conflictExited }
    }

    /// Current state of the underlying `ReconnectMachine`.
    public var reconnectState: ReconnectState {
        lock.withLock { reconnectMachine.state }
    }

    /// Number of consecutive failed reconnect attempts since the last completed handshake.
    public var reconnectAttempt: UInt32 {
        lock.withLock { reconnectMachine.attempt }
    }

    /// Monotonic timestamp (ms) when the next reconnect attempt becomes eligible (`0` means immediate).
    public var nextReconnectAtMs: UInt64 {
        lock.withLock { _nextReconnectAtMs }
    }

    /// Latest preserved `SyncCursor` across disconnects and reconnects.
    public var cursor: SyncCursor {
        lock.withLock { _cursor }
    }

    /// Currently adopted connected host session, or `nil` while disconnected.
    public var activeHost: OwoDaemonHostSession<Transport>? {
        lock.withLock { _activeHost }
    }

    /// Reconfigures reconnect backoff parameters (e.g. when a caller updates backoff after init).
    public func reconfigureBackoff(_ config: BackoffConfig, seed: UInt64) {
        lock.withLock {
            let wasHalted = reconnectMachine.isSecurityHalted
            reconnectMachine = ReconnectMachine(config: config, seed: seed)
            if wasHalted {
                reconnectMachine.onSecurityHalt()
            }
        }
    }

    /// Installs a socket-directory watcher using `factory`; stops any previous watcher first.
    public func startDirectoryWatch(
        socketPath: String,
        factory: OwoDirectoryWatcherFactory
    ) {
        let latch = wakeLatch
        let pipe = wakePipe
        let handle = factory(socketPath) {
            latch.mark()
            pipe.signal()
        }
        let previous = lock.withLock { () -> (any OwoLifecycleWatchHandle)? in
            let old = _watchHandle
            _watchHandle = handle
            return old
        }
        previous?.stop()
    }

    /// Stops any active directory watcher installed via [`startDirectoryWatch`].
    public func stopDirectoryWatch() {
        let previous = lock.withLock { () -> (any OwoLifecycleWatchHandle)? in
            let old = _watchHandle
            _watchHandle = nil
            return old
        }
        previous?.stop()
    }

    /// Requests clean daemon shutdown, waking any blocked `poll(2)` loop immediately (`< 100 ms`).
    public func signalStop(shutdownActiveTransport: Bool = false) {
        let host = lock.withLock { () -> OwoDaemonHostSession<Transport>? in
            _stopRequested = true
            return shutdownActiveTransport ? _activeHost : nil
        }
        wakePipe.signal()
        host?.shutdownTransport()
    }

    /// External sleep-wake or directory-watch wake trigger.
    /// Accelerates disconnected backoff with seeded `50..=300 ms` jitter without ever escaping `.securityHalted`.
    public func signalWake() {
        wakeLatch.mark()
        wakePipe.signal()
    }

    /// Wakes the daemon loop for local work (dirty state, input queue, deadlines) without cancelling backoff.
    public func signalWork() {
        wakePipe.signal()
    }

    /// Adopts an already-connected host (e.g. eager bootstrap) and resets reconnect backoff.
    public func adoptConnectedHost(_ host: OwoDaemonHostSession<Transport>) {
        let old = lock.withLock { () -> OwoDaemonHostSession<Transport>? in
            let prev = _activeHost
            _activeHost = host
            _cursor = host.cursor
            wakeLatch.clear()
            _conflictExited = false
            _lastHubDrainingReconnectMs = nil
            reconnectMachine.onHandshakeComplete()
            return prev === host ? nil : prev
        }
        old?.close()
    }

    /// Transitions reconnect state into `.connecting` and returns the `(SyncCursor, IdempotencyTable)`
    /// snapshot to hand into `OwoDaemonHostSession.connect`. Returns `nil` if stopped, `.conflictExit`, or `.securityHalted`.
    public func beginConnectAttempt() -> (cursor: SyncCursor, idempotency: IdempotencyTable)? {
        lock.withLock {
            guard !_stopRequested, !_conflictExited, !reconnectMachine.isSecurityHalted else { return nil }
            reconnectMachine.onConnectStart()
            return (_cursor, idempotency)
        }
    }

    /// Records a connection or handshake failure and schedules the next reconnect deadline.
    @discardableResult
    public func recordConnectFailure(_ error: Error) -> OwoDisconnectDisposition {
        let nowMs = clock.nowMs()
        return lock.withLock {
            classifyFailureLocked(error, nowMs: nowMs)
        }
    }

    /// Records a pending `hub.draining` reconnect hint from an active host before returning from a
    /// sub-loop (e.g. `OwodProductLink.serve()`) so the outer loop honors `onHubDraining` instead of `onFailure()`.
    public func noteHubDraining(reconnectAfterMs: UInt64) {
        lock.withLock {
            _lastHubDrainingReconnectMs = reconnectAfterMs
        }
    }

    /// Detaches and returns the active host while preserving its [`SyncCursor`], without advancing
    /// reconnect backoff (used by manual teardown helpers such as `detachSessions`).
    @discardableResult
    public func detachActiveHost() -> OwoDaemonHostSession<Transport>? {
        lock.withLock {
            let current = _activeHost
            if let current {
                _cursor = current.cursor
            }
            _activeHost = nil
            return current
        }
    }

    /// Detaches and closes the active host (preserving `SyncCursor`) and computes the exact
    /// reconnect/exit disposition (`lifecycle.quit`, `hub.draining`, `CONFLICT`, `.securityHalted`, or backoff).
    @discardableResult
    public func disconnect(
        host explicitHost: OwoDaemonHostSession<Transport>? = nil,
        exitReason: String? = nil,
        error: Error? = nil
    ) -> OwoDisconnectDisposition {
        let nowMs = clock.nowMs()
        let (toClose, disposition): (OwoDaemonHostSession<Transport>?, OwoDisconnectDisposition) = lock.withLock {
            let target = explicitHost ?? _activeHost
            if let target {
                _cursor = target.cursor
            }
            if explicitHost == nil || _activeHost === explicitHost {
                _activeHost = nil
            }

            let pendingDrainMs = _lastHubDrainingReconnectMs
            _lastHubDrainingReconnectMs = nil

            if exitReason == "lifecycle.quit" {
                _stopRequested = true
                return (target, .quit)
            }
            if exitReason == "hub.draining" || pendingDrainMs != nil {
                let rawHint = pendingDrainMs ?? target?.lastHubDrainingReconnectMs ?? defaultDrainReconnectMs
                let waitMs = reconnectMachine.onHubDraining(reconnectAfterMs: rawHint)
                if reconnectMachine.isSecurityHalted {
                    return (target, .securityHalted)
                }
                _nextReconnectAtMs = saturatingAdd(nowMs, waitMs)
                return (target, .retry(delayMs: waitMs, isHubDraining: true))
            }
            if let error {
                return (target, classifyFailureLocked(error, nowMs: nowMs))
            }
            let delayMs = reconnectMachine.onFailure()
            if reconnectMachine.isSecurityHalted {
                return (target, .securityHalted)
            }
            _nextReconnectAtMs = saturatingAdd(nowMs, delayMs)
            return (target, .retry(delayMs: delayMs, isHubDraining: false))
        }
        toClose?.close()
        if disposition == .quit {
            wakePipe.signal()
        }
        return disposition
    }

    /// Consumes a pending directory-watch or sleep-wake trigger and clamps an active `.waitingBackoff`
    /// deadline to `now + 50..=300 ms` jitter. Never escapes `.securityHalted` or `.conflictExit`,
    /// never delays an immediate (`nextReconnectAtMs == 0`) connect, and never undercuts `hub.draining`.
    @discardableResult
    public func consumeReconnectWakeAndClampDeadline() -> Bool {
        guard wakeLatch.consume() else { return false }
        let nowMs = clock.nowMs()
        return lock.withLock {
            guard !reconnectMachine.isSecurityHalted, !_conflictExited else { return false }
            let wasWaitingBackoff: Bool
            if case .waitingBackoff = reconnectMachine.state {
                wasWaitingBackoff = true
            } else {
                wasWaitingBackoff = false
            }
            reconnectMachine.onDirEvent()
            guard wasWaitingBackoff, _nextReconnectAtMs > nowMs else { return false }
            if let jitterMs = reconnectMachine.nextWakeJitterMs() {
                let target = saturatingAdd(nowMs, jitterMs)
                if target < _nextReconnectAtMs {
                    _nextReconnectAtMs = target
                }
            }
            return true
        }
    }

    /// Returns `true` when the daemon is eligible to attempt a connection now.
    public func isReconnectDue() -> Bool {
        let nowMs = clock.nowMs()
        return lock.withLock {
            !_stopRequested && !_conflictExited && !reconnectMachine.isSecurityHalted && nowMs >= _nextReconnectAtMs
        }
    }

    /// Computes the exact 0 Hz `poll(2)` timeout in milliseconds while disconnected, merging an
    /// optional daemon-specific deadline (e.g. Macros gesture timer) with `nextReconnectAtMs`.
    public func disconnectedPollTimeoutMs(extraDeadlineMs: UInt64? = nil) -> Int32 {
        let nowMs = clock.nowMs()
        return lock.withLock {
            if _stopRequested { return 0 }
            var earliest = extraDeadlineMs
            if !reconnectMachine.isSecurityHalted && !_conflictExited {
                let reconnectWait = _nextReconnectAtMs > nowMs ? (_nextReconnectAtMs - nowMs) : 0
                earliest = earliest.map { min($0, reconnectWait) } ?? reconnectWait
            }
            guard let waitMs = earliest else { return -1 }
            return Int32(min(waitMs, UInt64(Int32.max)))
        }
    }

    /// Parks at 0 Hz on [`wakePipe`] until `stop`, `wake`, `work`, or the earliest deadline expires.
    @discardableResult
    public func waitWhileDisconnected(
        extraDeadlineMs: UInt64? = nil,
        onPollWait: ((Int32) -> Void)? = nil
    ) throws -> WakePollOutcome {
        let timeoutMs = disconnectedPollTimeoutMs(extraDeadlineMs: extraDeadlineMs)
        onPollWait?(timeoutMs)
        if timeoutMs == 0 && isStopRequested {
            return .woken
        }
        return try pollSocketOrWake(socketFD: nil, wakePipe: wakePipe, timeoutMs: timeoutMs)
    }

    /// Waits at 0 Hz for the next event on the active host or a wakeup on [`wakePipe`].
    public func waitForEvent(
        timeoutMs: Int32 = -1,
        onPollWait: ((Int32) -> Void)? = nil
    ) throws -> OwoDaemonHostEvent? {
        guard let host = activeHost else {
            throw OwoCtlError.ioError(context: "OwoDaemonLifecycle.waitForEvent", code: ENOTCONN, message: "host disconnected")
        }
        if !host.hasBufferedEvents {
            onPollWait?(timeoutMs)
        }
        return try host.waitForEvent(timeoutMs: timeoutMs, wakePipe: wakePipe)
    }

    /// Canonical quit-request matcher across `lifecycle.quit`, `<service>.quit`, and
    /// `service.call(action: "quit" | "lifecycle.quit")`.
    /// When `result` is provided, requires `result["quitting"] == .bool(true)`.
    public static func isQuitRequest(
        method: String,
        params: [String: JSONValue],
        result: [String: JSONValue]? = nil
    ) -> Bool {
        if let result {
            guard result["quitting"]?.boolValue == true else { return false }
        }
        if method == "lifecycle.quit" || method.hasSuffix(".quit") {
            return true
        }
        if method == "service.call",
           let action = params["action"]?.stringValue,
           action == "quit" || action == "lifecycle.quit"
        {
            return true
        }
        return false
    }

    /// Dispatches an inbound request with strict deferred-quit ordering:
    /// 1. Runs `dispatch(method, params)` (caller defers process termination side effects).
    /// 2. Runs optional `beforeReply` (gated on `executed` for non-idempotent side effects).
    /// 3. Flushes `host.replyOk` / `host.replyErr` onto the wire FIRST.
    /// 4. Only AFTER `replyOk` succeeds for a confirmed quit response (`quitting == true`), invokes
    ///    `onQuit()` and marks this lifecycle stopped — including on lost-reply idempotent replays
    ///    so a retried `quit` never leaves the daemon stranded alive.
    ///
    /// Returns `true` when the request triggered a deferred quit.
    @discardableResult
    public func replyWithDeferredQuit(
        host: OwoDaemonHostSession<Transport>,
        id: UInt64,
        method: String,
        params: [String: JSONValue],
        dispatch: (_ method: String, _ params: [String: JSONValue]) -> (outcome: Result<[String: JSONValue], ErrorObject>, executed: Bool),
        beforeReply: (_ isSuccess: Bool, _ executed: Bool) throws -> Void = { _, _ in },
        onQuit: () -> Void
    ) throws -> Bool {
        let (outcome, executed) = dispatch(method, params)
        switch outcome {
        case .success(let payload):
            try beforeReply(true, executed)
            try host.replyOk(id: id, result: payload)
            if Self.isQuitRequest(method: method, params: params, result: payload) {
                signalStop()
                onQuit()
                return true
            }
            return false
        case .failure(let errorObj):
            try beforeReply(false, executed)
            try host.replyErr(id: id, error: errorObj)
            return false
        }
    }

    private func classifyFailureLocked(_ error: Error, nowMs: UInt64) -> OwoDisconnectDisposition {
        if let ctlErr = error as? OwoCtlError {
            if let delayMs = reconnectMachine.onError(ctlErr) {
                _nextReconnectAtMs = saturatingAdd(nowMs, delayMs)
                return .retry(delayMs: delayMs, isHubDraining: false)
            }
            if reconnectMachine.isSecurityHalted {
                return .securityHalted
            }
            if isConflictError(ctlErr) {
                _conflictExited = true
                return .conflictExit
            }
            return .securityHalted
        }
        let delayMs = reconnectMachine.onFailure()
        if reconnectMachine.isSecurityHalted {
            return .securityHalted
        }
        _nextReconnectAtMs = saturatingAdd(nowMs, delayMs)
        return .retry(delayMs: delayMs, isHubDraining: false)
    }
}

// MARK: - Persistent Pooled Outbound `role=client` Control Pool

/// Live `AF_UNIX` specialization of [`OwoControlClientPool`].
public typealias OwoRoleClientPool = OwoControlClientPool<UnixSocketStream>

/// Persistent, slot-keyed outbound `role=client` connection pool parameterized over [`OwoCtlTransport`].
///
/// - Each named slot (`"ui"`, `"config"`, `"default"`, …) serializes its own RPCs independently so
///   re-entrant UI -> product -> `display.*` config writes never deadlock across slots.
/// - Enforces ancestor symlink refusal and `0600` socket verification via `UnixSocketStream.connect`.
/// - Probes idle socket health (`isIdleConnectionHealthy()`) before reusing a pooled slot.
/// - Keeps the connection warm on protocol-level `.remoteError` replies, and immediately invalidates
///   the slot on any transport/timeout/poison/abandoned failure with ZERO silent auto-retry (preserving
///   the Tier 5 lost-reply invariant: never double-execute an uncertain mutation).
public final class OwoControlClientPool<Transport: OwoCtlTransport>: @unchecked Sendable {
    /// Dialer invoked when a pooled slot needs a fresh `role=client` connection with `timeoutMs`.
    public typealias Connector = @Sendable (_ slot: String, _ timeoutMs: UInt64) throws -> OwoCtlClient<Transport>

    private final class SlotBox: @unchecked Sendable {
        let callLock = NSLock()
        private let stateLock = NSLock()
        private var client: OwoCtlClient<Transport>?
        private var generation: UInt64 = 0

        func withClient<R>(
            timeoutMs: UInt64,
            connect: (UInt64) throws -> OwoCtlClient<Transport>,
            body: (OwoCtlClient<Transport>) throws -> R
        ) throws -> R {
            guard timeoutMs > 0 else {
                throw OwoCtlError.invalidParams("pool timeoutMs must be > 0")
            }
            callLock.lock()
            defer { callLock.unlock() }

            func dialAndStore() throws -> (OwoCtlClient<Transport>, UInt64) {
                let gen = stateLock.withLock { generation }
                let fresh = try connect(timeoutMs)
                guard store(fresh, expectedGeneration: gen) else {
                    fresh.close()
                    throw OwoCtlError.ioError(
                        context: "OwoControlClientPool",
                        code: ECANCELED,
                        message: "pool invalidated during connect"
                    )
                }
                return (fresh, gen)
            }

            let (existing, genBefore): (OwoCtlClient<Transport>?, UInt64) = stateLock.withLock {
                (client, generation)
            }

            let active: OwoCtlClient<Transport>
            let activeGen: UInt64
            if let existing,
               !existing.isPoisoned,
               existing.abandonedRequestCount == 0,
               existing.rawTransport.isIdleConnectionHealthy()
            {
                do {
                    try existing.rawTransport.setTimeout(ms: timeoutMs)
                    active = existing
                    activeGen = genBefore
                } catch {
                    discard(existing)
                    (active, activeGen) = try dialAndStore()
                }
            } else {
                if let existing {
                    discard(existing)
                }
                (active, activeGen) = try dialAndStore()
            }

            do {
                let result = try body(active)
                let stillCurrent = stateLock.withLock { generation == activeGen }
                if !stillCurrent || active.isPoisoned || active.abandonedRequestCount > 0 {
                    discard(active)
                }
                return result
            } catch let ctlErr as OwoCtlError {
                let stillCurrent = stateLock.withLock { generation == activeGen }
                if case .remoteError = ctlErr,
                   !active.isPoisoned,
                   active.abandonedRequestCount == 0,
                   stillCurrent
                {
                    throw ctlErr
                }
                discard(active)
                throw ctlErr
            } catch {
                discard(active)
                throw error
            }
        }

        func invalidate(shutdownInFlight: Bool = false) {
            let isIdle = callLock.try()
            defer {
                if isIdle { callLock.unlock() }
            }
            let old: OwoCtlClient<Transport>? = stateLock.withLock {
                generation &+= 1
                let current = client
                client = nil
                return current
            }
            guard let old else { return }
            if isIdle {
                old.close()
            } else if shutdownInFlight {
                if let unix = old.rawTransport as? UnixSocketStream {
                    unix.shutdown()
                } else {
                    old.close()
                }
            }
            // When !isIdle && !shutdownInFlight, the bumped generation causes `withClient` to close `old` once the in-flight RPC returns.
        }

        private func store(_ fresh: OwoCtlClient<Transport>, expectedGeneration: UInt64) -> Bool {
            stateLock.withLock {
                guard generation == expectedGeneration else { return false }
                client = fresh
                return true
            }
        }

        private func discard(_ target: OwoCtlClient<Transport>) {
            stateLock.withLock {
                if client === target {
                    client = nil
                }
            }
            target.close()
        }
    }

    private let mapLock = NSLock()
    private var slots: [String: SlotBox] = [:]
    private let defaultTimeoutMs: UInt64
    private let connector: Connector

    public init(
        defaultTimeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS,
        connector: @escaping Connector
    ) {
        self.defaultTimeoutMs = defaultTimeoutMs
        self.connector = connector
    }

    deinit {
        invalidateAll()
    }

    /// Executes `body` against the pooled `role=client` connection for `slot`.
    public func withClient<R>(
        slot: String = "default",
        timeoutMs: UInt64? = nil,
        _ body: (OwoCtlClient<Transport>) throws -> R
    ) throws -> R {
        let box = slotBox(for: slot)
        let effectiveTimeout = timeoutMs ?? defaultTimeoutMs
        return try box.withClient(
            timeoutMs: effectiveTimeout,
            connect: { try self.connector(slot, $0) },
            body: body
        )
    }

    /// Sends a `service.call` RPC on the pooled `slot`, optionally auto-generating an `idempotency_key`.
    @discardableResult
    public func callService(
        slot: String = "default",
        _ params: ServiceCallParams,
        idempotencyPrefix: String? = nil,
        timeoutMs: UInt64? = nil
    ) throws -> [String: JSONValue] {
        let keyed = idempotencyPrefix.map { params.withAutoIdempotencyKey(prefix: $0) } ?? params
        try keyed.validate()
        let effectiveTimeout = timeoutMs ?? keyed.timeoutMs ?? defaultTimeoutMs
        return try withClient(slot: slot, timeoutMs: effectiveTimeout) { client in
            try client.callService(keyed)
        }
    }

    /// Sends an atomic `config.set` RPC on the pooled `slot`.
    @discardableResult
    public func setConfig(
        slot: String = "default",
        entries: [ConfigSetEntry],
        expectedRev: UInt64? = nil,
        includeClientId: Bool = true,
        timeoutMs: UInt64? = nil
    ) throws -> [String: JSONValue] {
        try withClient(slot: slot, timeoutMs: timeoutMs) { client in
            try client.setConfig(ConfigSetParams(
                entries: entries,
                clientId: includeClientId ? client.clientId : nil,
                expectedRev: (expectedRev ?? 0) > 0 ? expectedRev : nil
            ))
        }
    }

    /// Closes an idle pooled slot and marks any in-flight connection stale for close on return.
    /// Pass `shutdownInFlight: true` only when callers explicitly want `SHUT_RDWR` abort of an in-flight RPC.
    public func invalidate(slot: String, shutdownInFlight: Bool = false) {
        let box = mapLock.withLock { slots[slot] }
        box?.invalidate(shutdownInFlight: shutdownInFlight)
    }

    /// Closes idle pooled slots (except `preservingSlots`) and marks in-flight connections stale for close on return.
    public func invalidateAll(preservingSlots: Set<String> = [], shutdownInFlight: Bool = false) {
        let targets: [SlotBox] = mapLock.withLock {
            var out: [SlotBox] = []
            for (name, box) in slots where !preservingSlots.contains(name) {
                out.append(box)
            }
            return out
        }
        for box in targets {
            box.invalidate(shutdownInFlight: shutdownInFlight)
        }
    }

    private func slotBox(for slot: String) -> SlotBox {
        mapLock.withLock {
            if let existing = slots[slot] {
                return existing
            }
            let created = SlotBox()
            slots[slot] = created
            return created
        }
    }
}

extension OwoControlClientPool where Transport == UnixSocketStream {
    /// Creates a live `AF_UNIX` `role=client` pool targeting `socketPath` with mandatory ancestor
    /// symlink refusal and `0600` socket verification (enforced by `OwoCtlClient.connect`) plus `hello`.
    public static func unixSocket(
        socketPath: String,
        version: String,
        instancePrefix: String,
        defaultTimeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS,
        policy: PeerAuthPolicy = .clientDefault
    ) -> OwoRoleClientPool {
        OwoRoleClientPool(defaultTimeoutMs: defaultTimeoutMs) { slot, timeoutMs in
            let client = try OwoCtlClient.connect(
                path: socketPath,
                timeoutMs: timeoutMs,
                policy: policy
            )
            do {
                let identity = ClientIdentity(
                    serviceId: nil,
                    version: version,
                    pid: UInt32(max(1, Darwin.getpid())),
                    instanceId: "\(instancePrefix)-\(slot)-\(UUID().uuidString.prefix(8).lowercased())"
                )
                _ = try client.handshake(HelloParams(role: .client, client: identity))
                return client
            } catch {
                client.close()
                throw error
            }
        }
    }
}

/// Bounded LRU cache of per-socket-path [`OwoRoleClientPool`] instances for stateless control helpers.
/// Eviction and default invalidation close idle slots immediately without sending `SHUT_RDWR` to
/// active in-flight RPCs (in-flight connections self-close on return).
public final class OwoSharedRoleClientPoolCache: @unchecked Sendable {
    /// Factory creating a per-socket-path [`OwoRoleClientPool`] on cache miss.
    public typealias PoolFactory = @Sendable (_ resolvedSocketPath: String) -> OwoRoleClientPool

    private let lock = NSLock()
    private let maxEntries: Int
    private let factory: PoolFactory
    private var pools: [String: OwoRoleClientPool] = [:]
    private var order: [String] = []

    /// Creates an LRU cache that constructs `AF_UNIX` [`OwoRoleClientPool`] instances on demand.
    public init(
        version: String,
        instancePrefix: String,
        defaultTimeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS,
        maxEntries: Int = 8
    ) {
        self.maxEntries = max(1, maxEntries)
        self.factory = { resolved in
            OwoRoleClientPool.unixSocket(
                socketPath: resolved,
                version: version,
                instancePrefix: instancePrefix,
                defaultTimeoutMs: defaultTimeoutMs
            )
        }
    }

    /// Creates an LRU cache using a custom pool factory (e.g. deterministic tests).
    internal init(maxEntries: Int = 8, factory: @escaping PoolFactory) {
        self.maxEntries = max(1, maxEntries)
        self.factory = factory
    }

    /// Returns the pooled [`OwoRoleClientPool`] for `socketPath` (resolving default `owod.sock` when `nil`).
    public func pool(for socketPath: String?) throws -> OwoRoleClientPool {
        let resolved = try socketPath ?? resolveSocketPath()
        let (pool, evicted): (OwoRoleClientPool, OwoRoleClientPool?) = lock.withLock {
            if let existing = pools[resolved] {
                if let idx = order.firstIndex(of: resolved) {
                    order.remove(at: idx)
                    order.append(resolved)
                }
                return (existing, nil)
            }
            var evictedPool: OwoRoleClientPool?
            if pools.count >= maxEntries, let oldest = order.first {
                order.removeFirst()
                evictedPool = pools.removeValue(forKey: oldest)
            }
            let created = factory(resolved)
            pools[resolved] = created
            order.append(resolved)
            return (created, evictedPool)
        }
        evicted?.invalidateAll(shutdownInFlight: false)
        return pool
    }

    /// Removes and invalidates the cached pool for `socketPath` (resolving default `owod.sock` when `nil`).
    public func invalidate(socketPath: String?, shutdownInFlight: Bool = false) {
        let resolved: String?
        if let socketPath {
            resolved = socketPath
        } else {
            resolved = try? resolveSocketPath()
        }
        guard let resolved else { return }
        let removed = lock.withLock { () -> OwoRoleClientPool? in
            order.removeAll { $0 == resolved }
            return pools.removeValue(forKey: resolved)
        }
        removed?.invalidateAll(shutdownInFlight: shutdownInFlight)
    }

    /// Removes and invalidates every cached pool.
    public func invalidateAll(shutdownInFlight: Bool = false) {
        let all = lock.withLock { () -> [OwoRoleClientPool] in
            let values = Array(pools.values)
            pools.removeAll()
            order.removeAll()
            return values
        }
        for pool in all {
            pool.invalidateAll(shutdownInFlight: shutdownInFlight)
        }
    }
}
