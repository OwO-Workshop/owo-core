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

/// Parks reconnect backoff and 0 Hz idle until stop or wake.
public final class DaemonShutdownGate: @unchecked Sendable {
    public enum WaitResult {
        case stopped
        case woken
        case timedOut
    }

    private let condition = NSCondition()
    private var stopping = false
    private var wakePending = false

    public init() {}

    public var isStopping: Bool {
        condition.lock()
        defer { condition.unlock() }
        return stopping
    }

    public func signalStop() {
        condition.lock()
        let changed = !stopping
        stopping = true
        if changed {
            condition.broadcast()
        }
        condition.unlock()
    }

    public func signalWake() {
        condition.lock()
        if !stopping && !wakePending {
            wakePending = true
            condition.broadcast()
        }
        condition.unlock()
    }

    public func waitOrWake(delayMs: UInt64) -> WaitResult {
        let clampedSec = Double(min(delayMs, UInt64(Int.max / 2))) / 1_000.0
        let deadline = Date(timeIntervalSinceNow: clampedSec)
        condition.lock()
        defer { condition.unlock() }
        while !stopping && !wakePending {
            if !condition.wait(until: deadline) {
                break
            }
        }
        if stopping { return .stopped }
        if wakePending {
            wakePending = false
            return .woken
        }
        return .timedOut
    }

    public func waitOrStopped(delayMs: UInt64) -> Bool {
        let clampedSec = Double(min(delayMs, UInt64(Int.max / 2))) / 1_000.0
        let deadline = Date(timeIntervalSinceNow: clampedSec)
        condition.lock()
        defer { condition.unlock() }
        while !stopping {
            if !condition.wait(until: deadline) {
                break
            }
        }
        return stopping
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

/// RPC adapter so hardware overlay leases share the product `OwoDaemonHost`.
final class DaemonHostRPCTransport: OwoSpeakRPCTransport, @unchecked Sendable {
    private let lock = NSLock()
    private var host: OwoDaemonHost?
    private let publisher: SpeakPublishQueue

    init(publisher: SpeakPublishQueue) {
        self.publisher = publisher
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

    init(hostProvider: @escaping () -> OwoDaemonHost?) throws {
        self.hostProvider = hostProvider
        self.wakePipe = try WakePipe()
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

/// Deep Speak `owod` link: one `OwoDaemonHost`, reconnect, config sync, publish, and UI client.
public final class OwodProductLink: @unchecked Sendable {
    public static let outboundSocketTimeoutMs: UInt64 = 10_000

    private let lock = NSLock()
    private let publishQueue: SpeakPublishQueue
    private let rpcTransport: DaemonHostRPCTransport
    private let dynamicBroker: DynamicHardwareOverlayBroker
    private let lkgConfigURL: URL
    private let onStartupWarning: (@Sendable (String) -> Void)?
    private let shutdownGate = DaemonShutdownGate()
    private var host: OwoDaemonHost?
    private var uiHost: OwoDaemonHost?
    private var configHost: OwoDaemonHost?
    private var helloResult: HelloResult?
    private var registerResult: RegisterResult?
    private var lastMuted: Bool?
    private var appliedConfigRev: UInt64 = 0
    private var pendingFetchedConfigRev: UInt64?
    private var configApplyTracker = ConfigApplyTracker()
    private var syncCursor = SyncCursor()
    private let idempotencyTable: IdempotencyTable
    private var _onQuit: (@Sendable () -> Void)?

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
    public var inboundSession: OwoDaemonHost? { lock.withLock { host } }
    public var isStandalone: Bool { inboundSession == nil }

    /// Invoked cleanly AFTER `replyOk(["quitting": true])` flushes on connected `lifecycle.quit`,
    /// on hub `notify("lifecycle.quit")`, or immediately on standalone `quit`.
    public var onQuit: (@Sendable () -> Void)? {
        get { lock.withLock { _onQuit } }
        set { lock.withLock { _onQuit = newValue } }
    }

    fileprivate init(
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
        dispatcher: SpeakServiceDispatcher,
        idempotencyTable: IdempotencyTable
    ) {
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
        self.idempotencyTable = idempotencyTable
        self.publishQueue.onPublished = { [weak self] params, sequence, gap in
            self?.emitTransitionEvents(params: params, sequence: sequence, gap: gap)
        }
        self.dispatcher.bindControlPlane(self)
        self.dispatcher.onQuitRequested = { [weak self] in
            self?.triggerQuit()
        }
    }

    private func triggerQuit() {
        shutdownGate.signalStop()
        let handler = lock.withLock { _onQuit }
        handler?()
    }

    private static func isQuitRequest(
        method: String,
        params: [String: JSONValue],
        result: [String: JSONValue]
    ) -> Bool {
        guard result["quitting"]?.boolValue == true else { return false }
        if method == "lifecycle.quit" || method == "speak.quit" {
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

    public func signalStop() {
        shutdownGate.signalStop()
        publishQueue.wakePipe.signal()
        lock.withLock { host }?.close()
    }

    public func signalWake() {
        shutdownGate.signalWake()
        publishQueue.wakePipe.signal()
    }

    public func detachSessions(preserveUIClient: Bool = false) {
        controller.detachAllRmsShmStreams()
        dynamicBroker.setLiveBroker(nil)
        rpcTransport.bind(nil)
        let old = lock.withLock { () -> (OwoDaemonHost?, OwoDaemonHost?, OwoDaemonHost?) in
            if let currentHost = host {
                syncCursor = currentHost.cursor
            }
            let prev = (host, preserveUIClient ? nil : uiHost, configHost)
            host = nil
            if !preserveUIClient {
                uiHost = nil
            }
            configHost = nil
            helloResult = nil
            registerResult = nil
            return prev
        }
        old.0?.close()
        old.1?.close()
        old.2?.close()
        dispatcher.resetStaleSkinHealGuard()
        dispatcher.resetAuthPermReportGuard()
    }

    public func close() {
        signalStop()
        coordinator.stop()
        detachSessions()
    }

    public func callAsUIClient(_ request: ServiceCallParams) throws -> [String: JSONValue] {
        let keyed = request.withAutoIdempotencyKey(prefix: "speak-ui")
        let client = try ensureUIClient(timeoutMs: keyed.timeoutMs ?? 5_000)
        return try client.callService(keyed)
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
            attach(connected)
            dispatcher.resetStaleSkinHealGuard()
            dispatcher.resetAuthPermReportGuard()
            dispatcher.applyRuntimeConfig(connected.config)
            controller.republishCurrentState()
            dispatcher.publishPermissionsSnapshot()
            publishAppliedConfigRev()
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
            if shutdownGate.isStopping { break }
            publishQueue.drain()
            let event: OwoDaemonHostEvent?
            do {
                event = try host.waitForEvent(
                    timeoutMs: timeout,
                    wakeFd: publishQueue.wakePipe.readFileDescriptor
                )
            } catch OwoCtlError.ioError(_, let code, _) where code == ECONNRESET || code == EPIPE || code == EBADF {
                break
            } catch OwoCtlError.invalidFrame(let msg) where msg.contains("unexpected EOF") {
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
                }
                return
            case .notify(let method, _, _, let params, let sync):
                let notifyRev = params["payload"]?.objectValue?["config_rev"]?.uintValue
                    ?? params["config_rev"]?.uintValue
                if method == "stream.open" {
                    // Handled synchronously inside `OwoCtlClient.onStreamOpenFD` when reading the frame.
                    break
                } else if sync == .resyncRequired {
                    do {
                        _ = try dispatcher.refreshRuntimeConfig()
                        host.clearCursorResync()
                        lock.withLock {
                            let nextRev = max(pendingFetchedConfigRev ?? 0, notifyRev ?? 0)
                            pendingFetchedConfigRev = nil
                            if nextRev > 0 {
                                appliedConfigRev = max(appliedConfigRev, nextRev)
                            }
                        }
                        publishAppliedConfigRev()
                    } catch {
                        let attempted = lock.withLock { () -> UInt64? in
                            let r = pendingFetchedConfigRev ?? notifyRev
                            pendingFetchedConfigRev = nil
                            return r
                        }
                        publishAppliedConfigError(attemptedRev: attempted, error: error)
                        dispatcher.onConfigRefreshError?(error)
                    }
                } else if SpeakServiceDispatcher.isConfigChangedNotification(method: method, params: params) {
                    do {
                        _ = try dispatcher.refreshRuntimeConfig()
                        lock.withLock {
                            let nextRev = max(pendingFetchedConfigRev ?? 0, notifyRev ?? 0)
                            pendingFetchedConfigRev = nil
                            if nextRev > 0 {
                                appliedConfigRev = max(appliedConfigRev, nextRev)
                            }
                        }
                        publishAppliedConfigRev()
                    } catch {
                        let attempted = lock.withLock { () -> UInt64? in
                            let r = pendingFetchedConfigRev ?? notifyRev
                            pendingFetchedConfigRev = nil
                            return r
                        }
                        publishAppliedConfigError(attemptedRev: attempted, error: error)
                        dispatcher.onConfigRefreshError?(error)
                    }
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
                } else if method == "service.call" {
                    var executed = false
                    let outcome = host.dispatchServiceCall(params: params) { _ in
                        executed = true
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
                    switch outcome {
                    case .success(let result):
                        try host.replyOk(id: id, result: result)
                        if executed && Self.isQuitRequest(method: method, params: params, result: result) {
                            triggerQuit()
                            return
                        }
                    case .failure(let errorObj):
                        try host.replyErr(id: id, error: errorObj)
                    }
                } else {
                    do {
                        let result = try dispatcher.dispatchRequest(
                            method: method,
                            params: params,
                            deferQuitSideEffect: true
                        )
                        try host.replyOk(id: id, result: result)
                        if Self.isQuitRequest(method: method, params: params, result: result) {
                            triggerQuit()
                            return
                        }
                    } catch let permErr as SpeakPermissionDeniedError {
                        try host.replyErr(id: id, error: permErr.errorObject)
                    } catch let ctlErr as OwoCtlError {
                        try host.replyErr(id: id, error: ErrorObject(code: ctlErr.errorCode, message: ctlErr.description, retryable: false))
                    } catch let muteErr as HardMuteError {
                        try host.replyErr(id: id, error: ErrorObject(code: .unavailable, message: muteErr.description, retryable: true))
                    } catch {
                        try host.replyErr(id: id, error: ErrorObject(code: .internalError, message: String(describing: error), retryable: false))
                    }
                }
                handled += 1
            }
        }
    }

    public func run(modeLabel: String) {
        let seed = UInt64(max(1, ProcessInfo.processInfo.processIdentifier)) ^ SpeakWallClock.nowUnixMs()
        var reconnect = ReconnectMachine(config: reconnectBackoff, seed: seed)
        let dirWatcher = SocketDirectoryWatcher(
            socketPath: resolvedSocketPath,
            queueLabel: "dev.owo-workshop.owo-speak.dir-watcher"
        ) { [weak self] in
            self?.signalWake()
        }
        dirWatcher.start()
        defer { dirWatcher.stop() }

        var pendingDelayMs: UInt64?
        if let hello, let registration, inboundSession != nil {
            reconnect.onHandshakeComplete()
            print("owo-speak \(modeLabel) connected session=\(hello.sessionId) service=\(registration.serviceId) rev=\(registration.registryRev)")
            do {
                try serve()
            } catch {
                FileHandle.standardError.write(Data("Warning: owo-speak \(modeLabel) serve loop disconnected: \(error)\n".utf8))
            }
            // Keep outbound uiHost alive during clean shutdown so an in-flight UI quit RPC
            // finishes reading its relayed `.resOk` before `close()` drains sessions.
            detachSessions(preserveUIClient: shutdownGate.isStopping)
            pendingDelayMs = reconnect.onFailure()
        } else {
            print("owo-speak \(modeLabel) standalone mode (owod.sock unavailable; using LKG config encrypt=\(controller.vault.isEncryptionEnabled) skin=\(skinRegistry.currentSkin.id.rawValue))")
            pendingDelayMs = reconnect.onFailure()
        }

        while !shutdownGate.isStopping {
            if reconnect.isSecurityHalted {
                FileHandle.standardError.write(Data("Error: owo-speak \(modeLabel) reconnect halted due to security violation (fail-closed).\n".utf8))
                return
            }
            let delayMs = pendingDelayMs ?? reconnect.onFailure()
            pendingDelayMs = nil
            switch shutdownGate.waitOrWake(delayMs: delayMs) {
            case .stopped:
                return
            case .woken:
                reconnect.onDirEvent()
                if let jitterMs = reconnect.nextWakeJitterMs(), shutdownGate.waitOrStopped(delayMs: jitterMs) {
                    return
                }
            case .timedOut:
                break
            }
            do {
                let conn = try reconnectToOwod(machine: &reconnect)
                if shutdownGate.isStopping {
                    detachSessions()
                    return
                }
                print("owo-speak \(modeLabel) reconnected session=\(conn.hello.sessionId) service=\(conn.registration.serviceId) rev=\(conn.registration.registryRev)")
                do {
                    try serve()
                } catch {
                    FileHandle.standardError.write(Data("Warning: owo-speak \(modeLabel) serve loop disconnected: \(error)\n".utf8))
                }
                detachSessions(preserveUIClient: shutdownGate.isStopping)
                pendingDelayMs = reconnect.onFailure()
            } catch let err as OwoCtlError {
                if reconnect.isSecurityHalted {
                    FileHandle.standardError.write(Data("Error: owo-speak \(modeLabel) reconnect halted fail-closed: \(err)\n".utf8))
                    return
                }
                if case .waitingBackoff(_, let nextDelay) = reconnect.state {
                    pendingDelayMs = nextDelay
                }
            } catch {
                if case .waitingBackoff(_, let nextDelay) = reconnect.state {
                    pendingDelayMs = nextDelay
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

        let initialIdempotency = IdempotencyTable()
        let pendingShmSlotsLock = NSLock()
        var pendingShmSlots: [(UInt32, RmsShmSlot)] = []
        var connected: ConnectedProduct?
        let runtimeConfig: SpeakRuntimeConfig
        do {
            connected = try connectProductSession(
                socketPath: resolvedSockPath,
                lkgConfigURL: resolvedLKGURL,
                cursor: SyncCursor(),
                idempotency: initialIdempotency,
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

        let publishQueue = try SpeakPublishQueue(hostProvider: { nil })
        publishQueue.onError = onStatePublishError
        let rpcTransport = DaemonHostRPCTransport(publisher: publishQueue)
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
            dispatcher: dispatcher,
            idempotencyTable: initialIdempotency
        )
        publishQueue.setHostProvider { [weak link] in link?.inboundSession }
        if let connected {
            link.syncCursor = connected.host.cursor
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
            link.publishAppliedConfigRev()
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
        let cursor = lock.withLock { syncCursor }
        return try Self.connectProductSession(
            socketPath: socketPath,
            lkgConfigURL: lkgConfigURL,
            cursor: cursor,
            idempotency: idempotencyTable,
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
        try SafePathPolicy.refuseSymlinksOnAncestors(socketPath)
        try OwoCtlSwift.verifySocketFile(socketPath)
        let host = try OwoDaemonHost.connect(
            path: socketPath,
            hello: .speakDefault(),
            register: nil,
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
            let registration = try host.client.register(.speakDefault(abilities: manifest))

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
        let old = lock.withLock { () -> OwoDaemonHost? in
            let prev = host
            host = connected.host
            helloResult = connected.hello
            registerResult = connected.registration
            appliedConfigRev = connected.configRev
            return prev
        }
        old?.close()
        rpcTransport.bind(connected.host)
        publishQueue.setHostProvider { [weak self] in self?.inboundSession }
        let liveBroker = OwoCtlHardwareOverlayBroker(
            transport: rpcTransport,
            stateTransport: rpcTransport,
            onFallbackWarning: onStartupWarning
        )
        dynamicBroker.setLiveBroker(liveBroker)
    }

    private func ensureUIClient(timeoutMs: UInt64) throws -> OwoDaemonHost {
        try ensureRoleClient(slot: .ui, timeoutMs: timeoutMs)
    }

    /// Global `display.*` writes use a second `role=client` host so an in-flight
    /// `SpeakUIActions` call can wait on `uiHost` while the serve thread writes config.
    private func ensureConfigClient(timeoutMs: UInt64) throws -> OwoDaemonHost {
        try ensureRoleClient(slot: .config, timeoutMs: timeoutMs)
    }

    private enum RoleClientSlot {
        case ui
        case config
    }

    private func ensureRoleClient(slot: RoleClientSlot, timeoutMs: UInt64) throws -> OwoDaemonHost {
        let existing = lock.withLock { slot == .ui ? uiHost : configHost }
        if let existing, !existing.client.isPoisoned {
            return existing
        }
        existing?.close()
        let prefix = slot == .ui ? "speak-ui" : "speak-cfg"
        let identity = ClientIdentity(
            serviceId: nil,
            version: SpeakConstants.runtimeVersion,
            pid: UInt32(ProcessInfo.processInfo.processIdentifier),
            instanceId: "\(prefix)-\(UUID().uuidString.prefix(8).lowercased())"
        )
        let client = try OwoDaemonHost.connect(
            path: resolvedSocketPath,
            hello: HelloParams(role: .client, client: identity),
            timeoutMs: timeoutMs
        )
        lock.withLock {
            if slot == .ui {
                uiHost = client
            } else {
                configHost = client
            }
        }
        return client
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

    private func publishAppliedConfigRev() {
        let payload = lock.withLock { () -> [String: JSONValue] in
            configApplyTracker.recordApplied(rev: appliedConfigRev)
        }
        publishQueue.enqueueAsync(StatePublishParams(
            serviceId: SpeakConstants.serviceID,
            key: appliedConfigStateKey(serviceId: SpeakConstants.serviceID),
            payload: payload,
            hostId: "local"
        ))
    }

    private func publishAppliedConfigError(attemptedRev: UInt64?, error: Error) {
        let payload = lock.withLock { () -> [String: JSONValue] in
            configApplyTracker.recordApplyError(
                attemptedRev: attemptedRev,
                errorMessage: String(describing: error)
            )
        }
        publishQueue.enqueueAsync(StatePublishParams(
            serviceId: SpeakConstants.serviceID,
            key: appliedConfigStateKey(serviceId: SpeakConstants.serviceID),
            payload: payload,
            hostId: "local"
        ))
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
        let client = try ensureConfigClient(timeoutMs: 5_000)
        let rev = lock.withLock { appliedConfigRev }
        let res = try Self.setSpeakConfig(
            host: client,
            entries: entries,
            expectedRev: rev > 0 ? rev : nil
        )
        if let nextRev = res["config_rev"]?.uintValue {
            lock.withLock { appliedConfigRev = max(appliedConfigRev, nextRev) }
        }
    }

    public func reportAuthPermissions(_ arguments: [String: JSONValue]) throws {
        guard let host = inboundSession else {
            throw OwoCtlError.ioError(context: "auth.perm_report", code: ENOTCONN, message: "owod disconnected")
        }
        let params = ServiceCallParams(
            serviceId: AuthPermReport.serviceId,
            action: AuthPermReport.action,
            arguments: arguments,
            timeoutMs: 2_000,
            callStack: [SpeakConstants.serviceID]
        )
        _ = try host.callServiceWithIdempotency(params, keyPrefix: "speak-perm")
    }
}
