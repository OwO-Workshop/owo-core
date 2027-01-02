import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import OwoSpeakXPC

/// One sequenced outbound Speak publication.
public struct SpeakSequencedItem: Sendable, Equatable {
    public let sequence: UInt64
    public let key: String
    public let payload: [String: JSONValue]
}

/// Explicit overflow report when the outbound queue coalesces or drops transitions.
public struct SpeakPublishGap: Sendable, Equatable {
    public let droppedCount: UInt64
    public let firstDroppedSequence: UInt64
    public let lastDroppedSequence: UInt64
}

public struct SpeakPublishDrain: Sendable, Equatable {
    public let items: [SpeakSequencedItem]
    public let gap: SpeakPublishGap?
}

/// Bounded sequenced queue. Overflow coalesces by key and records a gap instead of silent eviction.
public struct SpeakSequencedPublisher: Sendable {
    public static let defaultCapacity = 64

    private let capacity: Int
    private var nextSequence: UInt64 = 1
    private var items: [SpeakSequencedItem] = []
    public private(set) var droppedCount: UInt64 = 0
    private var firstDroppedSequence: UInt64?
    private var lastDroppedSequence: UInt64?

    public init(capacity: Int = SpeakSequencedPublisher.defaultCapacity) {
        self.capacity = max(1, capacity)
    }

    public var hasGap: Bool { droppedCount > 0 }

    public mutating func enqueue(key: String, payload: [String: JSONValue]) {
        let sequence = nextSequence
        nextSequence &+= 1
        if let existing = items.firstIndex(where: { $0.key == key }) {
            recordDrop(items[existing].sequence)
            items.remove(at: existing)
        }
        items.append(SpeakSequencedItem(sequence: sequence, key: key, payload: payload))
        while items.count > capacity {
            recordDrop(items[0].sequence)
            items.removeFirst()
        }
    }

    public mutating func drain() -> SpeakPublishDrain {
        let gap: SpeakPublishGap?
        if droppedCount > 0, let first = firstDroppedSequence, let last = lastDroppedSequence {
            gap = SpeakPublishGap(
                droppedCount: droppedCount,
                firstDroppedSequence: first,
                lastDroppedSequence: last
            )
        } else {
            gap = nil
        }
        let out = items
        items.removeAll(keepingCapacity: true)
        droppedCount = 0
        firstDroppedSequence = nil
        lastDroppedSequence = nil
        return SpeakPublishDrain(items: out, gap: gap)
    }

    private mutating func recordDrop(_ sequence: UInt64) {
        droppedCount &+= 1
        if firstDroppedSequence == nil {
            firstDroppedSequence = sequence
        }
        lastDroppedSequence = sequence
    }
}

/// Narrow config and permission ports owned by `OwodProductLink`.
public protocol SpeakControlPlanePort: AnyObject, Sendable {
    var isStandalone: Bool { get }
    func fetchRuntimeConfig() throws -> SpeakRuntimeConfig
    func writeSpeakConfig(_ entries: [ConfigSetEntry]) throws
    func writeGlobalConfig(_ entries: [ConfigSetEntry]) throws
    func reportAuthPermissions(_ arguments: [String: JSONValue]) throws
}

/// RPC adapter routing `state.publish` through the product `SpeakPublishQueue` (`role=product`)
/// and outbound `service.call` RPCs (`hw.*`, etc.) through dedicated `role=client` pool slots so
/// background hardware RPCs never contend with `serveThread`'s `inboundSession` `ioLock`.
final class DaemonHostRPCTransport: OwoSpeakRPCTransport, @unchecked Sendable {
    private let lock = NSLock()
    private var host: OwoDaemonHost?
    private let publisher: SpeakPublishQueue
    private let roleClientPool: OwoRoleClientPool

    init(publisher: SpeakPublishQueue, roleClientPool: OwoRoleClientPool) {
        self.publisher = publisher
        self.roleClientPool = roleClientPool
    }

    func bind(_ host: OwoDaemonHost?) {
        lock.withLock { self.host = host }
    }

    func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
        if method == "state.publish" {
            let parsed = try decodeFromJSONObject(StatePublishParams.self, from: params)
            try publisher.publishSync(parsed)
            return ["ok": .bool(true)]
        }
        guard let host = lock.withLock({ self.host }) else {
            throw OwoCtlError.ioError(context: method, code: ENOTCONN, message: "owod session disconnected")
        }
        if method == "service.call" {
            let decoded = try decodeFromJSONObject(ServiceCallParams.self, from: params)
            let seededStack = decoded.callStack.contains(SpeakConstants.serviceID)
                ? decoded.callStack
                : (decoded.callStack + [SpeakConstants.serviceID])
            let call = ServiceCallParams(
                serviceId: decoded.serviceId,
                action: decoded.action,
                arguments: decoded.arguments,
                timeoutMs: decoded.timeoutMs,
                callStack: seededStack,
                deadlineUnixMs: decoded.deadlineUnixMs,
                idempotencyKey: decoded.idempotencyKey,
                targetHost: decoded.targetHost,
                approvalToken: decoded.approvalToken
            )
            let slot: String
            if call.serviceId == "hw" {
                slot = (call.action == "draw") ? "hw-draw" : "hw"
            } else {
                slot = "rpc"
            }
            let effectiveTimeout = OwodProductLink.effectiveSocketTimeoutMs(forRPCTimeoutMs: call.timeoutMs)
            defer {
                if lock.withLock({ self.host == nil }) {
                    roleClientPool.invalidate(slot: slot, shutdownInFlight: false)
                }
            }
            return try roleClientPool.callService(
                slot: slot,
                call,
                idempotencyPrefix: nil,
                timeoutMs: effectiveTimeout
            )
        }
        return try host.call(method: method, params: params)
    }
}

/// Serializes `state.publish` onto the serve thread and records sequence/gap metadata.
final class SpeakPublishQueue: @unchecked Sendable {
    private let lock = NSLock()
    private let drainLock = NSLock()
    private var sequencer = SpeakSequencedPublisher()
    private var pendingByKey: [String: StatePublishParams] = [:]
    private var serveThread: Thread?
    private var hostProvider: () -> OwoDaemonHost?
    let wakePipe: WakePipe
    var onError: (@Sendable (any Error) -> Void)?
    var onPublished: (@Sendable (StatePublishParams, UInt64, SpeakPublishGap?) -> Void)?

    init(wakePipe: WakePipe, hostProvider: @escaping () -> OwoDaemonHost?) {
        self.wakePipe = wakePipe
        self.hostProvider = hostProvider
    }

    func setHostProvider(_ provider: @escaping () -> OwoDaemonHost?) {
        lock.withLock { hostProvider = provider }
    }

    func enterServeThread(_ thread: Thread) {
        lock.withLock { serveThread = thread }
    }

    func leaveServeThread(_ thread: Thread) {
        lock.withLock {
            if serveThread === thread {
                serveThread = nil
            }
        }
    }

    func enqueueAsync(_ params: StatePublishParams) {
        let runDirect: Bool = lock.withLock {
            enqueueLocked(params)
            if let active = serveThread, active === Thread.current {
                return true
            }
            return false
        }
        if runDirect {
            drain()
            return
        }
        wakePipe.signal()
    }

    func publishSync(_ params: StatePublishParams) throws {
        let onServeThread: Bool = lock.withLock {
            enqueueLocked(params)
            return serveThread === Thread.current || serveThread == nil
        }
        if onServeThread {
            drain()
            return
        }
        wakePipe.signal()
        let deadline = Date().addingTimeInterval(5)
        while Date() < deadline {
            let empty = lock.withLock { pendingByKey.isEmpty }
            if empty { return }
            Thread.sleep(forTimeInterval: 0.005)
        }
        drain()
    }

    private func enqueueLocked(_ params: StatePublishParams) {
        sequencer.enqueue(key: params.key, payload: params.payload)
        pendingByKey[params.key] = params
    }

    func drain() {
        drainLock.lock()
        defer { drainLock.unlock() }
        let batch: ([StatePublishParams], SpeakPublishDrain, OwoDaemonHost)? = lock.withLock {
            guard let host = hostProvider() else { return nil }
            let drained = sequencer.drain()
            let items: [StatePublishParams] = drained.items.compactMap { item in
                guard var params = pendingByKey.removeValue(forKey: item.key) else { return nil }
                var payload = params.payload
                payload["sequence"] = .int(Int64(item.sequence))
                params = StatePublishParams(
                    serviceId: params.serviceId,
                    key: params.key,
                    summaryState: params.summaryState,
                    payload: payload,
                    hostId: params.hostId
                )
                return params
            }
            pendingByKey.removeAll(keepingCapacity: true)
            return (items, drained, host)
        }
        guard let batch else { return }
        let host = batch.2
        if let gap = batch.1.gap {
            var gapPayload: [String: JSONValue] = [
                "gap": .bool(true),
                "dropped_count": .int(Int64(gap.droppedCount)),
                "first_dropped_sequence": .int(Int64(gap.firstDroppedSequence)),
                "last_dropped_sequence": .int(Int64(gap.lastDroppedSequence)),
            ]
            if let last = batch.1.items.last {
                gapPayload["resync_sequence"] = .int(Int64(last.sequence))
            }
            do {
                _ = try host.publishState(StatePublishParams(
                    serviceId: SpeakConstants.serviceID,
                    key: "speak.status",
                    payload: gapPayload,
                    hostId: "local"
                ))
            } catch {
                onError?(error)
            }
        }
        for (index, params) in batch.0.enumerated() {
            do {
                _ = try host.publishState(params)
                let seq = index < batch.1.items.count ? batch.1.items[index].sequence : 0
                onPublished?(params, seq, batch.1.gap)
            } catch {
                onError?(error)
            }
        }
    }
}

/// Deep Speak `owod` link backed by shared [`OwoDaemonLifecycle`], [`OwoDaemonHost`], and
/// [`OwoRoleClientPool`] for reconnect, `hub.draining`, sleep-wake, config sync, publish, and UI RPCs.
public final class OwodProductLink: @unchecked Sendable {
    /// Minimum `SO_RCVTIMEO`/`SO_SNDTIMEO` floor (`10_000 ms`) for product and pooled outbound sockets,
    /// kept strictly above `OwoCtlHardwareOverlayBroker.hardwareRPCTimeoutMs` (`3_000 ms`).
    public static let outboundSocketTimeoutMs: UInt64 = 10_000

    /// Default server-side `service.call` timeout (`30_000 ms`, matching `owod` `DEFAULT_SERVICE_CALL_TIMEOUT_MS`).
    internal static let defaultServiceCallTimeoutMs: UInt64 = 30_000

    /// Computes a saturating socket timeout strictly exceeding `owod`'s per-call deadline so structured
    /// `resErr(TIMEOUT)` replies arrive before local `SO_RCVTIMEO` tears down a pooled socket.
    internal static func effectiveSocketTimeoutMs(forRPCTimeoutMs rpcTimeoutMs: UInt64?) -> UInt64 {
        let base = rpcTimeoutMs ?? defaultServiceCallTimeoutMs
        let (withGrace, overflow) = base.addingReportingOverflow(2_000)
        return max(outboundSocketTimeoutMs, overflow ? UInt64.max : withGrace)
    }

    internal enum ServeErrorAction: Equatable {
        case continueLoop
        case disconnect
        case rethrow
    }

    /// Classifies `waitForEvent` errors in `serve()`: clean frame-boundary timeouts on healthy sessions
    /// continue without tearing down SHM streams, while poisoned/closed/EOF/socket errors disconnect or rethrow.
    internal static func classifyServeWaitError(
        _ error: Error,
        isPoisoned: Bool,
        isClosed: Bool,
        stopRequested: Bool
    ) -> ServeErrorAction {
        switch error {
        case OwoCtlError.timeout:
            return (!isPoisoned && !isClosed) ? .continueLoop : .disconnect
        case OwoCtlError.ioError(_, let code, _)
            where code == ECONNRESET || code == EPIPE || code == EBADF || code == ENOTCONN:
            return .disconnect
        case OwoCtlError.invalidFrame(let msg) where msg.contains("unexpected EOF"):
            return .disconnect
        default:
            return stopRequested ? .disconnect : .rethrow
        }
    }

    private let lock = NSLock()
    private let lifecycle: UnixOwoDaemonLifecycle
    private let roleClientPool: OwoRoleClientPool
    private let publishQueue: SpeakPublishQueue
    private let rpcTransport: DaemonHostRPCTransport
    private let dynamicBroker: DynamicHardwareOverlayBroker
    private let lkgConfigURL: URL
    private let onStartupWarning: (@Sendable (String) -> Void)?
    private var helloResult: HelloResult?
    private var registerResult: RegisterResult?
    private var lastMuted: Bool?
    private var appliedConfigRev: UInt64 = 0
    private var pendingFetchedConfigRev: UInt64?
    private var _onQuit: (@Sendable () -> Void)?
    private var _onConnectionChanged: (@Sendable (Bool) -> Void)?

    public let resolvedSocketPath: String
    public let initialConfig: SpeakRuntimeConfig
    public let rmsShmSlot: RmsShmSlot
    public let controller: SpeakController
    public let coordinator: SpeakInteractionCoordinator
    public let skinRegistry: SpeakSkinRegistry
    public let dispatcher: SpeakServiceDispatcher
    /// Backoff used by `run(modeLabel:)`. Tests raise `initialMs` so a directory-watcher wake is distinguishable from timeout.
    public var reconnectBackoff = BackoffConfig()

    public var hello: HelloResult? { lock.withLock { helloResult } }
    public var registration: RegisterResult? { lock.withLock { registerResult } }
    public var inboundSession: OwoDaemonHost? { lifecycle.activeHost }
    public var isStandalone: Bool { inboundSession == nil }
    /// Latest `owod` configuration revision applied locally on this product session (`0` before sync).
    public var currentAppliedConfigRev: UInt64 { lock.withLock { appliedConfigRev } }

    /// Invoked cleanly AFTER `replyOk(["quitting": true])` flushes on connected `lifecycle.quit`,
    /// on hub `notify("lifecycle.quit")`, or immediately on standalone `quit`.
    public var onQuit: (@Sendable () -> Void)? {
        get { lock.withLock { _onQuit } }
        set { lock.withLock { _onQuit = newValue } }
    }

    /// Invoked outside `lock` whenever `OwodProductLink` transitions between connected (`true`) and disconnected (`false`).
    public var onConnectionChanged: (@Sendable (Bool) -> Void)? {
        get { lock.withLock { _onConnectionChanged } }
        set { lock.withLock { _onConnectionChanged = newValue } }
    }

    fileprivate init(
        lifecycle: UnixOwoDaemonLifecycle,
        roleClientPool: OwoRoleClientPool,
        publishQueue: SpeakPublishQueue,
        rpcTransport: DaemonHostRPCTransport,
        dynamicBroker: DynamicHardwareOverlayBroker,
        resolvedSocketPath: String,
        lkgConfigURL: URL,
        onStartupWarning: (@Sendable (String) -> Void)?,
        initialConfig: SpeakRuntimeConfig,
        rmsShmSlot: RmsShmSlot,
        controller: SpeakController,
        coordinator: SpeakInteractionCoordinator,
        skinRegistry: SpeakSkinRegistry,
        dispatcher: SpeakServiceDispatcher
    ) {
        self.lifecycle = lifecycle
        self.roleClientPool = roleClientPool
        self.publishQueue = publishQueue
        self.rpcTransport = rpcTransport
        self.dynamicBroker = dynamicBroker
        self.resolvedSocketPath = resolvedSocketPath
        self.lkgConfigURL = lkgConfigURL
        self.onStartupWarning = onStartupWarning
        self.initialConfig = initialConfig
        self.rmsShmSlot = rmsShmSlot
        self.controller = controller
        self.coordinator = coordinator
        self.skinRegistry = skinRegistry
        self.dispatcher = dispatcher
        self.publishQueue.onPublished = { [weak self] params, sequence, gap in
            self?.emitTransitionEvents(params: params, sequence: sequence, gap: gap)
        }
        self.dispatcher.bindControlPlane(self)
        self.dispatcher.onQuitRequested = { [weak self] in
            self?.triggerQuit()
        }
    }

    private func triggerQuit() {
        lifecycle.signalStop()
        let handler = lock.withLock { _onQuit }
        handler?()
    }

    public func signalStop() {
        lifecycle.signalStop(shutdownActiveTransport: true)
    }

    public func signalWake() {
        lifecycle.signalWake()
    }

    public func detachSessions(preserveUIClient: Bool = false) {
        let detachedHost = teardownSession(preserveUIClient: preserveUIClient, disconnectLifecycle: false)
        detachedHost?.close()
    }

    @discardableResult
    private func teardownSession(
        preserveUIClient: Bool,
        disconnectLifecycle: Bool,
        activeHost: OwoDaemonHost? = nil
    ) -> OwoDaemonHost? {
        controller.detachAllRmsShmStreams()
        dynamicBroker.setLiveBroker(nil)
        rpcTransport.bind(nil)
        let detachedHost = disconnectLifecycle ? nil : lifecycle.detachActiveHost()
        let connectionHandler: (@Sendable (Bool) -> Void)? = lock.withLock {
            let wasConnected = (helloResult != nil)
            helloResult = nil
            registerResult = nil
            return wasConnected ? _onConnectionChanged : nil
        }
        // `hw.draw` is idempotent UI telemetry; abort any slow in-flight draw immediately on teardown.
        roleClientPool.invalidate(slot: "hw-draw", shutdownInFlight: true)
        roleClientPool.invalidateAll(
            preservingSlots: preserveUIClient ? ["ui"] : [],
            shutdownInFlight: false
        )
        dispatcher.resetStaleSkinHealGuard()
        dispatcher.resetAuthPermReportGuard()
        if disconnectLifecycle {
            _ = lifecycle.disconnect(host: activeHost)
        }
        connectionHandler?(false)
        return detachedHost
    }

    private func attachAndRepublish(_ connected: ConnectedProduct) {
        attach(connected)
        dispatcher.resetStaleSkinHealGuard()
        dispatcher.resetAuthPermReportGuard()
        dispatcher.applyRuntimeConfig(connected.config)
        controller.republishCurrentState()
        dispatcher.publishPermissionsSnapshot()
        publishAppliedConfigRev(on: connected.host)
    }

    public func close() {
        signalStop()
        coordinator.stop()
        detachSessions()
        controller.drainPendingOverlayDraws()
    }

    /// Sends one `service.call` RPC over the dedicated `"ui"` `role=client` pool slot (used by hotkeys,
    /// floating pill, and menu bar). Auto-generates a `"speak-ui"` `idempotency_key` when omitted, applies
    /// a socket timeout strictly above `request.timeoutMs` (floor `outboundSocketTimeoutMs`, default `32_000 ms`),
    /// and throws `OwoCtlError` on failure—invalidating the slot on transport/timeout errors with zero auto-retry.
    public func callAsUIClient(_ request: ServiceCallParams) throws -> [String: JSONValue] {
        try callRoleClient(slot: "ui", idempotencyPrefix: "speak-ui", request: request)
    }

    /// Sends one `service.call` RPC over the dedicated `"studio"` `role=client` pool slot (used by Studio
    /// vault lists, snippet/record CRUD, camera overlay, and setup actions) so Studio traffic never contends
    /// with hotkey/pill `"ui"` commands. Auto-generates a `"speak-studio"` `idempotency_key` when omitted,
    /// applies a socket timeout strictly above `request.timeoutMs` (floor `outboundSocketTimeoutMs`, default
    /// `32_000 ms`), and throws `OwoCtlError` on failure with zero silent auto-retry on transport/timeout errors.
    public func callAsStudioClient(_ request: ServiceCallParams) throws -> [String: JSONValue] {
        try callRoleClient(slot: "studio", idempotencyPrefix: "speak-studio", request: request)
    }

    private func callRoleClient(
        slot: String,
        idempotencyPrefix: String,
        request: ServiceCallParams
    ) throws -> [String: JSONValue] {
        let effectiveTimeout = Self.effectiveSocketTimeoutMs(forRPCTimeoutMs: request.timeoutMs)
        return try roleClientPool.callService(
            slot: slot,
            request,
            idempotencyPrefix: idempotencyPrefix,
            timeoutMs: effectiveTimeout
        )
    }

    /// Validates `entries` via `SpeakRuntimeConfig.validateGlobalConfigEntries` and sends an atomic
    /// `config.set` RPC over the pooled `role=client` `"config"` slot.
    ///
    /// Fails closed with `OwoCtlError.ioError(..., code: ENOTCONN, ...)` when disconnected, never retries on
    /// timeout, and never optimistically mutates local dispatcher state or `appliedConfigRev` (authoritative
    /// `config.changed` -> `refreshRuntimeConfig()` applies committed updates on the product session).
    @discardableResult
    public func setConfigAsUIClient(
        entries: [ConfigSetEntry],
        expectedRev: UInt64? = nil,
        timeoutMs: UInt64 = 5_000
    ) throws -> [String: JSONValue] {
        try SpeakRuntimeConfig.validateGlobalConfigEntries(entries)
        guard inboundSession != nil else {
            throw OwoCtlError.ioError(context: "config.set", code: ENOTCONN, message: "owod disconnected")
        }
        return try roleClientPool.setConfig(
            slot: "config",
            entries: entries,
            expectedRev: expectedRev,
            includeClientId: true,
            timeoutMs: timeoutMs
        )
    }

    @discardableResult
    public func reconnectToOwod(
        socketPath: String? = nil,
        machine: inout ReconnectMachine
    ) throws -> (inbound: OwoDaemonHost, hello: HelloResult, registration: RegisterResult) {
        guard !machine.isSecurityHalted else {
            throw OwoCtlError.peerAuth("reconnect halted due to prior security violation")
        }
        machine.onConnectStart()
        do {
            let connected = try connectProduct(socketPath: socketPath ?? resolvedSocketPath)
            machine.onHandshakeComplete()
            attachAndRepublish(connected)
            return (connected.host, connected.hello, connected.registration)
        } catch let ctlErr as OwoCtlError {
            _ = machine.onError(ctlErr)
            throw ctlErr
        } catch {
            _ = machine.onFailure()
            throw error
        }
    }

    public func serve(maxRequests: Int? = nil, pollIntervalMs: Int32? = nil) throws {
        guard let host = inboundSession else {
            throw OwoCtlError.ioError(context: "serve", code: ENOTCONN, message: "owod disconnected")
        }
        publishQueue.enterServeThread(Thread.current)
        defer { publishQueue.leaveServeThread(Thread.current) }
        var handled = 0
        let timeout = pollIntervalMs ?? -1
        while maxRequests.map({ handled < $0 }) ?? true {
            if lifecycle.isStopRequested { break }
            publishQueue.drain()
            let event: OwoDaemonHostEvent?
            do {
                event = try host.waitForEvent(
                    timeoutMs: timeout,
                    wakePipe: lifecycle.wakePipe
                )
            } catch {
                let action = Self.classifyServeWaitError(
                    error,
                    isPoisoned: host.isPoisoned,
                    isClosed: host.isClosed,
                    stopRequested: lifecycle.isStopRequested
                )
                if action == .continueLoop { continue }
                if action == .rethrow { throw error }
                break
            }
            publishQueue.drain()
            guard let event else { continue }
            switch event {
            case .ping:
                break
            case .exit(let reason):
                if reason == "lifecycle.quit" {
                    triggerQuit()
                } else if reason == "hub.draining" {
                    lifecycle.noteHubDraining(reconnectAfterMs: host.lastHubDrainingReconnectMs)
                }
                return
            case .notify(let method, _, _, let params, let sync):
                if method == "stream.open" {
                    // Handled synchronously inside `OwoCtlClient.onStreamOpenFD` when reading the frame.
                    break
                }
                do {
                    _ = try host.processConfigNotification(
                        serviceId: SpeakConstants.serviceID,
                        method: method,
                        params: params,
                        sync: sync,
                        hostId: "local",
                        isRelevantKey: Self.isSpeakRelevantConfigKey,
                        onSelfEcho: { rev, published in
                            if published, let rev {
                                lock.withLock { appliedConfigRev = max(appliedConfigRev, rev) }
                            }
                        },
                        onUnrelated: { rev, published in
                            if published {
                                lock.withLock { appliedConfigRev = max(appliedConfigRev, rev) }
                            }
                        },
                        onReload: { change in
                            var committedRev: UInt64 = 0
                            _ = try dispatcher.refreshRuntimeConfig { [self] in
                                // Advance `appliedConfigRev` strictly before `onConfigApplied` notifies Studio UI.
                                committedRev = self.lock.withLock {
                                    let nextRev = max(self.pendingFetchedConfigRev ?? 0, change?.configRev ?? 0)
                                    self.pendingFetchedConfigRev = nil
                                    if nextRev > 0 {
                                        self.appliedConfigRev = max(self.appliedConfigRev, nextRev)
                                    }
                                    return self.appliedConfigRev
                                }
                            }
                            return committedRev
                        },
                        resolveAttemptedRevOnError: {
                            lock.withLock { pendingFetchedConfigRev }
                        },
                        onReloadError: { _, error in
                            lock.withLock { pendingFetchedConfigRev = nil }
                            dispatcher.onConfigRefreshError?(error)
                        },
                        publishStateOverride: { [publishQueue] stateParams in
                            publishQueue.enqueueAsync(stateParams)
                        }
                    )
                } catch OwoCtlError.remoteError(let errObj) {
                    dispatcher.onConfigRefreshError?(OwoCtlError.remoteError(errObj))
                } catch OwoCtlError.invalidParams(let msg) {
                    dispatcher.onConfigRefreshError?(OwoCtlError.invalidParams(msg))
                } catch {
                    throw error
                }
            case .request(let id, let method, let params):
                if method == "stream.open" {
                    var prepared: (resultObject: [String: JSONValue], streamID: UInt32, ownedFD: OwnedFileDescriptor)?
                    do {
                        let (result, streamID, ownedFD) = try dispatcher.openRmsShmStream(params: params)
                        do {
                            let resultObj = try encodeToJSONObject(result)
                            prepared = (resultObj, streamID, ownedFD)
                        } catch {
                            ownedFD.close()
                            controller.detachRmsShmStream(streamID: streamID)
                            throw error
                        }
                    } catch let ctlErr as OwoCtlError {
                        try host.replyErr(id: id, error: ErrorObject(code: ctlErr.errorCode, message: ctlErr.description, retryable: false))
                    } catch {
                        try host.replyErr(id: id, error: ErrorObject(code: .internalError, message: String(describing: error), retryable: false))
                    }
                    if let prepared {
                        defer { prepared.ownedFD.close() }
                        do {
                            try host.replyOkWithStreamFD(
                                id: id,
                                result: prepared.resultObject,
                                streamID: prepared.streamID,
                                fd: prepared.ownedFD.fd
                            )
                        } catch {
                            controller.detachRmsShmStream(streamID: prepared.streamID)
                            host.close()
                            throw error
                        }
                    }
                } else {
                    let didQuit = try lifecycle.replyWithDeferredQuit(
                        host: host,
                        id: id,
                        method: method,
                        params: params,
                        dispatch: { reqMethod, reqParams in
                            if reqMethod == "service.call" {
                                var executed = false
                                let outcome = host.dispatchServiceCall(params: reqParams) { _ in
                                    executed = true
                                    return dispatchSpeakRequest(method: reqMethod, params: reqParams)
                                }
                                return (outcome, executed)
                            }
                            return (dispatchSpeakRequest(method: reqMethod, params: reqParams), true)
                        },
                        onQuit: {
                            triggerQuit()
                        }
                    )
                    if didQuit {
                        return
                    }
                }
                handled += 1
            }
        }
    }

    private func dispatchSpeakRequest(
        method: String,
        params: [String: JSONValue]
    ) -> Result<[String: JSONValue], ErrorObject> {
        do {
            let result = try dispatcher.dispatchRequest(
                method: method,
                params: params,
                deferQuitSideEffect: true
            )
            return .success(result)
        } catch let permErr as SpeakPermissionDeniedError {
            return .failure(permErr.errorObject)
        } catch let ctlErr as OwoCtlError {
            if case .remoteError(let obj) = ctlErr {
                return .failure(obj)
            }
            return .failure(ErrorObject(code: ctlErr.errorCode, message: ctlErr.description, retryable: false))
        } catch let muteErr as HardMuteError {
            return .failure(ErrorObject(code: .unavailable, message: muteErr.description, retryable: true))
        } catch {
            return .failure(ErrorObject(code: .internalError, message: String(describing: error), retryable: false))
        }
    }

    private static func isSpeakRelevantConfigKey(_ key: String) -> Bool {
        key.hasPrefix("speak.") || key.hasPrefix("display.") || key == "accessibility.reduce_motion"
    }

    public func run(modeLabel: String) {
        let seed = UInt64(max(1, ProcessInfo.processInfo.processIdentifier)) ^ SpeakWallClock.nowUnixMs()
        lifecycle.reconfigureBackoff(reconnectBackoff, seed: seed)
        lifecycle.startDirectoryWatch(
            socketPath: resolvedSocketPath,
            factory: SocketDirectoryWatcher.factory(queueLabel: "dev.owo-workshop.owo-speak.dir-watcher")
        )
        defer { lifecycle.stopDirectoryWatch() }

        func finishSessionAndScheduleReconnect(host activeHost: OwoDaemonHost) {
            // Keep outbound UI client alive during clean shutdown so an in-flight UI quit RPC
            // finishes reading its relayed `.resOk` before `close()` drains sessions.
            _ = teardownSession(
                preserveUIClient: lifecycle.isStopRequested,
                disconnectLifecycle: true,
                activeHost: activeHost
            )
        }

        if let hello, let registration, let initialHost = inboundSession {
            lifecycle.adoptConnectedHost(initialHost)
            print("owo-speak \(modeLabel) connected session=\(hello.sessionId) service=\(registration.serviceId) rev=\(registration.registryRev)")
            do {
                try serve()
            } catch {
                FileHandle.standardError.write(Data("Warning: owo-speak \(modeLabel) serve loop disconnected: \(error)\n".utf8))
            }
            finishSessionAndScheduleReconnect(host: initialHost)
        } else {
            print("owo-speak \(modeLabel) standalone mode (owod.sock unavailable; using LKG config encrypt=\(controller.vault.isEncryptionEnabled) skin=\(skinRegistry.currentSkin.id.rawValue))")
            _ = lifecycle.recordConnectFailure(
                OwoCtlError.ioError(context: "connect", code: ENOENT, message: "owod.sock unavailable")
            )
        }

        while !lifecycle.isStopRequested {
            if lifecycle.isSecurityHalted {
                FileHandle.standardError.write(Data("Error: owo-speak \(modeLabel) reconnect halted due to security violation (fail-closed).\n".utf8))
                return
            }
            _ = lifecycle.consumeReconnectWakeAndClampDeadline()
            if !lifecycle.isReconnectDue() {
                do {
                    _ = try lifecycle.waitWhileDisconnected()
                } catch {
                    if !lifecycle.isStopRequested {
                        FileHandle.standardError.write(Data("Error: owo-speak \(modeLabel) wake poll failed: \(error)\n".utf8))
                    }
                    return
                }
                continue
            }
            guard lifecycle.beginConnectAttempt() != nil else { return }
            do {
                let connected = try connectProduct(socketPath: resolvedSocketPath)
                if lifecycle.isStopRequested {
                    connected.host.close()
                    detachSessions()
                    return
                }
                attachAndRepublish(connected)
                print("owo-speak \(modeLabel) reconnected session=\(connected.hello.sessionId) service=\(connected.registration.serviceId) rev=\(connected.registration.registryRev)")
                do {
                    try serve()
                } catch {
                    FileHandle.standardError.write(Data("Warning: owo-speak \(modeLabel) serve loop disconnected: \(error)\n".utf8))
                }
                finishSessionAndScheduleReconnect(host: connected.host)
            } catch {
                let disp = lifecycle.recordConnectFailure(error)
                switch disp {
                case .securityHalted:
                    FileHandle.standardError.write(Data("Error: owo-speak \(modeLabel) reconnect halted fail-closed: \(error)\n".utf8))
                    return
                case .conflictExit, .quit:
                    return
                case .retry:
                    break
                }
            }
        }
    }

    public static func assemble(
        options: SpeakCLIOptions,
        socketPath: String? = nil,
        vaultRoot: URL? = nil,
        lkgConfigURL: URL? = nil,
        keyStore: any KeyStore = DataProtectionKeychainKeyStore(),
        environment: [String: String] = ProcessInfo.processInfo.environment,
        xpcServiceName: String = SpeakXPCClient.defaultServiceName,
        onStatePublishError: (@Sendable (any Error) -> Void)? = nil,
        onStartupWarning: (@Sendable (String) -> Void)? = nil,
        asrEngineFactory: ((SpeakRuntimeConfig) throws -> any ASREngine)? = nil
    ) throws -> OwodProductLink {
        let resolvedSockPath = try socketPath ?? OwoCtlSwift.resolveSocketPath(
            envCtlSock: environment["OWO_CTL_SOCK"],
            envRuntimeDir: environment["OWO_RUNTIME_DIR"],
            envOwoHome: environment["OWO_HOME"],
            homeDir: environment["HOME"],
            darwinTempDir: OwoCtlSwift.darwinUserTempDir()
        )
        let resolvedLKGURL = lkgConfigURL
            ?? vaultRoot?.appendingPathComponent("lkg-config.json", isDirectory: false)
            ?? SpeakRuntimeConfig.defaultLKGURL(environment: environment)

        let lifecycle = try UnixOwoDaemonLifecycle(
            seed: UInt64(max(1, ProcessInfo.processInfo.processIdentifier)) ^ SpeakWallClock.nowUnixMs()
        )
        let roleClientPool = OwoRoleClientPool.unixSocket(
            socketPath: resolvedSockPath,
            version: SpeakConstants.runtimeVersion,
            instancePrefix: "speak",
            defaultTimeoutMs: OwodProductLink.outboundSocketTimeoutMs
        )
        let pendingShmSlotsLock = NSLock()
        var pendingShmSlots: [(UInt32, RmsShmSlot)] = []
        var connected: ConnectedProduct?
        let runtimeConfig: SpeakRuntimeConfig
        do {
            connected = try connectProductSession(
                socketPath: resolvedSockPath,
                lkgConfigURL: resolvedLKGURL,
                cursor: lifecycle.cursor,
                idempotency: lifecycle.idempotency,
                onStartupWarning: onStartupWarning,
                onStreamOpenFD: { _, streamID, kind, ownedFD in
                    guard kind == .shm else { return }
                    let slot = try ownedFD.withFD { try RmsShmSlot.mapFromFD($0, writable: true) }
                    pendingShmSlotsLock.withLock {
                        pendingShmSlots.append((streamID, slot))
                    }
                }
            )
            runtimeConfig = connected!.config
        } catch OwoCtlError.ioError(_, let code, _) where code == ENOENT || code == ECONNREFUSED {
            runtimeConfig = try SpeakRuntimeConfig.loadLKG(from: resolvedLKGURL) ?? .defaultConfig
        }

        let clock = SystemUptimeClock()
        let useLiveCapture = options.useLiveAudio && !options.useFixtureAudio
        let useAppleOnDeviceASR = options.useLiveAudio && !options.useXpcAsr
        let fixtureAudio = useLiveCapture ? nil : FixtureAudioCaptureSource()
        let audioSource: any AudioCaptureSource = useLiveCapture
            ? AVAudioEngineCaptureSource()
            : (fixtureAudio ?? FixtureAudioCaptureSource())

        let vault = try SpeakVault(
            rootDirectory: vaultRoot,
            encrypt: runtimeConfig.encrypt,
            keyStore: keyStore
        )
        let shmDir = vault.rootDirectory.appendingPathComponent("shm", isDirectory: true)
        let (rmsSlot, _) = try RmsShmSlot.createUnlinked(in: shmDir)

        let publishQueue = SpeakPublishQueue(wakePipe: lifecycle.wakePipe, hostProvider: { nil })
        publishQueue.onError = onStatePublishError
        let rpcTransport = DaemonHostRPCTransport(publisher: publishQueue, roleClientPool: roleClientPool)
        rpcTransport.bind(connected?.host)
        let liveBroker = connected.map { _ in
            OwoCtlHardwareOverlayBroker(
                transport: rpcTransport,
                stateTransport: rpcTransport,
                onFallbackWarning: onStartupWarning
            )
        }
        let dynamicBroker = DynamicHardwareOverlayBroker(live: liveBroker)
        let leaseCfg = try OverlayLeaseConfig(ttlMs: runtimeConfig.overlayTTLMs)
        let hardMute = HardMuteCoordinator(broker: dynamicBroker, clock: clock, config: leaseCfg)

        let asrEngine: any ASREngine
        if let asrEngineFactory {
            asrEngine = try asrEngineFactory(runtimeConfig)
        } else if useAppleOnDeviceASR {
            asrEngine = AppleOnDeviceASREngine()
        } else {
            asrEngine = SpeakXPCClient(
                mode: .liveXPC(serviceName: xpcServiceName),
                computeUnitsName: runtimeConfig.computeUnits,
                timeoutSeconds: 15.0
            )
        }

        let controller = SpeakController(
            vault: vault,
            hardMute: hardMute,
            audioSource: audioSource,
            asrEngine: asrEngine,
            clock: clock,
            rmsShmSlot: rmsSlot,
            statePublisher: { params in
                publishQueue.enqueueAsync(params)
            }
        )

        let skinGuard = SpeakSkinGuard(runtimeNativeMinimalOnly: options.nativeMinimalOnly, environment: environment)
        let explicitOverride = options.skinWasExplicit ? options.skin : nil
        let initialCatalog = BiomeCatalog.load(environment: environment)
        let effectiveInitialConfig: SpeakRuntimeConfig
        if options.biome != nil || options.palette != nil {
            effectiveInitialConfig = SpeakRuntimeConfig(
                skinOverride: runtimeConfig.skinOverride,
                displayBiome: options.biome ?? runtimeConfig.displayBiome,
                displayColorScheme: options.palette ?? (options.biome == nil ? runtimeConfig.displayColorScheme : nil),
                displayCustomPalette: options.biome == nil && options.palette == nil ? runtimeConfig.displayCustomPalette : nil,
                displayPalette: options.palette ?? runtimeConfig.displayPalette,
                reduceMotion: runtimeConfig.reduceMotion,
                encrypt: runtimeConfig.encrypt,
                computeUnits: runtimeConfig.computeUnits,
                overlayTTLMs: runtimeConfig.overlayTTLMs,
                nativeMinimalOnly: runtimeConfig.nativeMinimalOnly,
                panelPosition: runtimeConfig.panelPosition,
                autoPaste: runtimeConfig.autoPaste,
                language: runtimeConfig.language,
                cameraOverlay: runtimeConfig.cameraOverlay,
                normalizeContractions: runtimeConfig.normalizeContractions,
                filterDisfluencies: runtimeConfig.filterDisfluencies,
                standaloneDirtyKeys: runtimeConfig.standaloneDirtyKeys,
                catalog: initialCatalog
            )
        } else {
            effectiveInitialConfig = runtimeConfig
        }
        let skinRegistry = SpeakSkinRegistry(
            initialSkin: explicitOverride,
            initialBiome: effectiveInitialConfig.displayBiome,
            initialPalette: effectiveInitialConfig.displayPalette,
            reduceMotion: effectiveInitialConfig.reduceMotion,
            skinGuard: skinGuard
        )
        _ = skinRegistry.applyConfig(
            effectiveInitialConfig,
            explicitSkinOverride: explicitOverride,
            catalog: initialCatalog
        )

        let coordinator = SpeakInteractionCoordinator(controller: controller)
        let injector = SpeakInputInjector(
            coordinator: coordinator,
            skinRegistry: skinRegistry,
            fixtureAudio: fixtureAudio
        )
        let dispatcher = SpeakServiceDispatcher(
            controller: controller,
            skinRegistry: skinRegistry,
            injector: injector,
            lkgConfigURL: resolvedLKGURL,
            shmDirectory: shmDir,
            onStatePublishError: onStatePublishError,
            initialConfig: runtimeConfig
        )
        coordinator.setConfigProvider { [weak dispatcher] in
            dispatcher?.latestConfig ?? .defaultConfig
        }

        let link = OwodProductLink(
            lifecycle: lifecycle,
            roleClientPool: roleClientPool,
            publishQueue: publishQueue,
            rpcTransport: rpcTransport,
            dynamicBroker: dynamicBroker,
            resolvedSocketPath: resolvedSockPath,
            lkgConfigURL: resolvedLKGURL,
            onStartupWarning: onStartupWarning,
            initialConfig: runtimeConfig,
            rmsShmSlot: rmsSlot,
            controller: controller,
            coordinator: coordinator,
            skinRegistry: skinRegistry,
            dispatcher: dispatcher
        )
        publishQueue.setHostProvider { [weak link] in link?.inboundSession }
        if let connected {
            link.attach(connected)
            let bufferedSlots = pendingShmSlotsLock.withLock { () -> [(UInt32, RmsShmSlot)] in
                let drained = pendingShmSlots
                pendingShmSlots.removeAll(keepingCapacity: false)
                return drained
            }
            for (streamID, slot) in bufferedSlots {
                _ = controller.attachRmsShmStream(streamID: streamID, slot: slot)
            }
            link.appliedConfigRev = connected.configRev
            link.publishAppliedConfigRev(on: connected.host)
        }
        return link
    }

    private struct ConnectedProduct {
        let host: OwoDaemonHost
        let hello: HelloResult
        let registration: RegisterResult
        let config: SpeakRuntimeConfig
        let configRev: UInt64
    }

    private func connectProduct(socketPath: String) throws -> ConnectedProduct {
        return try Self.connectProductSession(
            socketPath: socketPath,
            lkgConfigURL: lkgConfigURL,
            cursor: lifecycle.cursor,
            idempotency: lifecycle.idempotency,
            onStartupWarning: onStartupWarning,
            onStreamOpenFD: makeStreamOpenFDHandler()
        )
    }

    private func makeStreamOpenFDHandler() -> (
        _ params: [String: JSONValue],
        _ streamID: UInt32,
        _ kind: StreamFdKind,
        _ fd: OwnedFileDescriptor
    ) throws -> Void {
        { [weak self] _, streamID, kind, ownedFD in
            guard let self, kind == .shm else { return }
            do {
                let slot = try ownedFD.withFD { try RmsShmSlot.mapFromFD($0, writable: true) }
                _ = self.controller.attachRmsShmStream(streamID: streamID, slot: slot)
            } catch {
                self.dispatcher.onConfigRefreshError?(error)
            }
        }
    }

    private static func connectProductSession(
        socketPath: String,
        lkgConfigURL: URL,
        cursor: SyncCursor,
        idempotency: IdempotencyTable,
        onStartupWarning: (@Sendable (String) -> Void)?,
        onStreamOpenFD: ((
            _ params: [String: JSONValue],
            _ streamID: UInt32,
            _ kind: StreamFdKind,
            _ fd: OwnedFileDescriptor
        ) throws -> Void)?
    ) throws -> ConnectedProduct {
        let host = try OwoDaemonHost.connect(
            path: socketPath,
            hello: .speakDefault(),
            register: nil,
            timeoutMs: OwodProductLink.outboundSocketTimeoutMs,
            cursor: cursor,
            idempotency: idempotency
        )
        host.setStreamOpenFDHandler(onStreamOpenFD)
        do {
            let localLKG = try SpeakRuntimeConfig.loadLKG(from: lkgConfigURL)
            var rawRemoteConfig: [String: JSONValue]?
            var fetchedConfig: SpeakRuntimeConfig
            var configRev: UInt64 = host.hello.snapshot.configRev
            do {
                let raw = try host.call(method: "config.get", params: ["file": .string("config")])
                rawRemoteConfig = raw
                fetchedConfig = SpeakRuntimeConfig.parse(fromConfigResult: raw)
                if let rev = raw["config_rev"]?.uintValue {
                    configRev = rev
                }
            } catch OwoCtlError.remoteError {
                rawRemoteConfig = nil
                fetchedConfig = localLKG ?? .defaultConfig
            }
            do {
                let sub = try host.subscribeEventsWithCursor(topics: ["config.changed"])
                if sub.resyncRequired {
                    if let raw = try? host.call(method: "config.get", params: ["file": .string("config")]) {
                        rawRemoteConfig = raw
                        fetchedConfig = SpeakRuntimeConfig.parse(fromConfigResult: raw)
                        if let rev = raw["config_rev"]?.uintValue {
                            configRev = max(configRev, rev)
                        }
                    }
                    host.clearCursorResync()
                }
            } catch {
                onStartupWarning?("Warning: owo-speak failed to subscribe to config.changed: \(error)")
            }
            let manifest = SpeakController.buildAbilityManifest()
            let registration = try host.register(.speakDefault(abilities: manifest))

            var hydratedConfig: SpeakRuntimeConfig
            if let rawRemoteConfig {
                if let localLKG, !localLKG.standaloneDirtyKeys.isEmpty {
                    let plan = SpeakRuntimeConfig.reconcileStandalone(localLKG: localLKG, remoteConfigResult: rawRemoteConfig)
                    if !plan.entriesToSeed.isEmpty {
                        do {
                            let setRes = try setSpeakConfig(
                                host: host,
                                entries: plan.entriesToSeed,
                                expectedRev: configRev > 0 ? configRev : nil
                            )
                            if let newRev = setRes["config_rev"]?.uintValue {
                                configRev = max(configRev, newRev)
                            }
                            hydratedConfig = plan.mergedConfig
                        } catch OwoCtlError.remoteError(let errObj) {
                            onStartupWarning?("Warning: owo-speak failed to seed standalone settings to owod: \(errObj.message)")
                            hydratedConfig = plan.mergedConfig.withStandaloneDirtyKeys(plan.entriesToSeed.map(\.key))
                        }
                    } else {
                        hydratedConfig = plan.mergedConfig
                    }
                } else {
                    hydratedConfig = fetchedConfig
                }
                if hydratedConfig.skinOverride != nil {
                    do {
                        let setRes = try setSpeakConfig(
                            host: host,
                            entries: [ConfigSetEntry(key: "speak.skin", value: .string("auto"))],
                            expectedRev: configRev > 0 ? configRev : nil
                        )
                        if let newRev = setRes["config_rev"]?.uintValue {
                            configRev = max(configRev, newRev)
                        }
                        hydratedConfig = hydratedConfig.clearingSkinOverride()
                    } catch OwoCtlError.remoteError(let errObj) {
                        onStartupWarning?("Warning: owo-speak failed to clear stale speak.skin in owod: \(errObj.message)")
                    }
                }
                try SpeakRuntimeConfig.saveLKG(hydratedConfig, to: lkgConfigURL)
            } else {
                hydratedConfig = fetchedConfig
            }
            return ConnectedProduct(
                host: host,
                hello: host.hello,
                registration: registration,
                config: hydratedConfig,
                configRev: configRev
            )
        } catch {
            host.close()
            throw error
        }
    }

    private static func setSpeakConfig(
        host: OwoDaemonHost,
        entries: [ConfigSetEntry],
        expectedRev: UInt64? = nil
    ) throws -> [String: JSONValue] {
        // Surface CAS CONFLICT instead of blindly overwriting with stale entries.
        let params = ConfigSetParams(
            entries: entries,
            expectedRev: (expectedRev ?? 0) > 0 ? expectedRev : nil
        )
        return try host.setConfig(params)
    }

    private func attach(_ connected: ConnectedProduct) {
        connected.host.setStreamOpenFDHandler(makeStreamOpenFDHandler())
        lifecycle.adoptConnectedHost(connected.host)
        let connectionHandler: (@Sendable (Bool) -> Void)? = lock.withLock {
            helloResult = connected.hello
            registerResult = connected.registration
            appliedConfigRev = connected.configRev
            return _onConnectionChanged
        }
        rpcTransport.bind(connected.host)
        publishQueue.setHostProvider { [weak self] in self?.inboundSession }
        let liveBroker = OwoCtlHardwareOverlayBroker(
            transport: rpcTransport,
            stateTransport: rpcTransport,
            onFallbackWarning: onStartupWarning
        )
        dynamicBroker.setLiveBroker(liveBroker)
        connectionHandler?(true)
    }

    private func emitTransitionEvents(params: StatePublishParams, sequence: UInt64, gap: SpeakPublishGap?) {
        guard let host = inboundSession else { return }
        var payload = params.payload
        payload["sequence"] = .int(Int64(sequence))
        if let gap {
            payload["gap"] = .bool(true)
            payload["dropped_count"] = .int(Int64(gap.droppedCount))
        }
        do {
            _ = try host.call(method: "events.emit", params: try encodeToJSONObject(EventEmitParams(
                topic: "speak.state.changed",
                sourceService: SpeakConstants.serviceID,
                payload: payload,
                seq: sequence
            )))
        } catch {
            publishQueue.onError?(error)
        }
        // `HardMuteCoordinator.enterListening` holds its NSLock across `state.publish`.
        // Reading `hardMute.snapshot` here would re-enter that lock on the serve thread.
        let muted = params.payload["muted"]?.boolValue
            ?? params.payload["hard_muted"]?.boolValue
            ?? lock.withLock { lastMuted }
            ?? false
        let previous = lock.withLock { () -> Bool? in
            let prev = lastMuted
            lastMuted = muted
            return prev
        }
        if previous != muted {
            do {
                _ = try host.call(method: "events.emit", params: try encodeToJSONObject(EventEmitParams(
                    topic: "speak.audio.muted",
                    sourceService: SpeakConstants.serviceID,
                    payload: [
                        "muted": .bool(muted),
                        "sequence": .int(Int64(sequence)),
                    ],
                    seq: sequence
                )))
            } catch {
                publishQueue.onError?(error)
            }
        }
    }

    private func publishAppliedConfigRev(on activeHost: OwoDaemonHost? = nil) {
        guard let host = activeHost ?? inboundSession else { return }
        let rev = lock.withLock { appliedConfigRev }
        do {
            let params = try host.recordConfigAppliedParams(
                serviceId: SpeakConstants.serviceID,
                rev: rev,
                hostId: "local"
            )
            publishQueue.enqueueAsync(params)
        } catch {
            publishQueue.onError?(error)
        }
    }
}

extension OwodProductLink: SpeakControlPlanePort {
    public func fetchRuntimeConfig() throws -> SpeakRuntimeConfig {
        guard let host = inboundSession else {
            throw OwoCtlError.ioError(context: "config.get", code: ENOTCONN, message: "owod disconnected")
        }
        let raw = try host.call(method: "config.get", params: ["file": .string("config")])
        // Record fetched rev as pending only; advance `appliedConfigRev` strictly AFTER
        // `refreshRuntimeConfig()` succeeds.
        lock.withLock { pendingFetchedConfigRev = raw["config_rev"]?.uintValue }
        return SpeakRuntimeConfig.parse(fromConfigResult: raw)
    }

    /// Validates `entries` against the closed `speak.*` schema and writes them over the `role=product` session using CAS `expected_rev`.
    public func writeSpeakConfig(_ entries: [ConfigSetEntry]) throws {
        try SpeakRuntimeConfig.validateSpeakConfigEntries(entries)
        guard let host = inboundSession else {
            throw OwoCtlError.ioError(context: "config.set", code: ENOTCONN, message: "owod disconnected")
        }
        let rev = lock.withLock { appliedConfigRev }
        let res = try Self.setSpeakConfig(
            host: host,
            entries: entries,
            expectedRev: rev > 0 ? rev : nil
        )
        if let nextRev = res["config_rev"]?.uintValue {
            lock.withLock { appliedConfigRev = max(appliedConfigRev, nextRev) }
        }
    }

    /// Validates `entries` against the allowlisted `speak.*`/`display.*` schema and writes them over a `role=client` session using CAS `expected_rev`.
    public func writeGlobalConfig(_ entries: [ConfigSetEntry]) throws {
        try SpeakRuntimeConfig.validateGlobalConfigEntries(entries)
        guard inboundSession != nil else {
            throw OwoCtlError.ioError(context: "config.set", code: ENOTCONN, message: "owod disconnected")
        }
        let rev = lock.withLock { appliedConfigRev }
        let res = try roleClientPool.setConfig(
            slot: "config",
            entries: entries,
            expectedRev: rev > 0 ? rev : nil,
            includeClientId: false,
            timeoutMs: 5_000
        )
        if let nextRev = res["config_rev"]?.uintValue {
            lock.withLock { appliedConfigRev = max(appliedConfigRev, nextRev) }
        }
    }

    public func reportAuthPermissions(_ arguments: [String: JSONValue]) throws {
        guard inboundSession != nil else {
            throw OwoCtlError.ioError(context: "auth.perm_report", code: ENOTCONN, message: "owod disconnected")
        }
        let params = ServiceCallParams(
            serviceId: AuthPermReport.serviceId,
            action: AuthPermReport.action,
            arguments: arguments,
            timeoutMs: 2_000,
            callStack: [SpeakConstants.serviceID]
        )
        defer {
            if inboundSession == nil {
                roleClientPool.invalidate(slot: "auth", shutdownInFlight: false)
            }
        }
        _ = try roleClientPool.callService(
            slot: "auth",
            params,
            idempotencyPrefix: "speak-perm",
            timeoutMs: Self.effectiveSocketTimeoutMs(forRPCTimeoutMs: params.timeoutMs)
        )
    }
}
