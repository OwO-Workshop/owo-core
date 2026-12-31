import Darwin
import Foundation

/// Inbound event surfaced by [`OwoDaemonHost`].
public enum OwoDaemonHostEvent: Sendable, Equatable {
    case request(id: UInt64, method: String, params: [String: JSONValue])
    case notify(method: String, seq: UInt64?, tsMs: UInt64?, params: [String: JSONValue], sync: SyncStep)
    case ping(tsMs: UInt64)
    case exit(reason: String)
}

/// Outcome returned by [`OwoDaemonHost.watchStateWithCursor`].
public struct StateWatchSyncOutcome: Sendable, Equatable {
    public let result: StateWatchResult
    public let resyncRequired: Bool
    public let didResync: Bool

    public init(result: StateWatchResult, resyncRequired: Bool, didResync: Bool) {
        self.result = result
        self.resyncRequired = resyncRequired
        self.didResync = didResync
    }
}

/// Outcome returned by [`OwoDaemonHost.subscribeEventsWithCursor`].
public struct EventSubscribeSyncOutcome: Sendable, Equatable {
    public let result: EventSubscribeResult
    public let resyncRequired: Bool

    public init(result: EventSubscribeResult, resyncRequired: Bool) {
        self.result = result
        self.resyncRequired = resyncRequired
    }
}

/// Full snapshot returned by [`OwoDaemonHost.resyncStateAndConfig`] after a transition gap or
/// hub epoch rollover.
public struct ResyncSnapshot: Sendable, Equatable {
    public let stateEntries: [StateEntry]
    public let config: [String: JSONValue]?
    public let configRev: UInt64?

    public init(
        stateEntries: [StateEntry],
        config: [String: JSONValue]?,
        configRev: UInt64?
    ) {
        self.stateEntries = stateEntries
        self.config = config
        self.configRev = configRev
    }
}

/// Full-duplex 0 Hz `owod.sock` control-plane host for Swift product daemons.
///
/// Owns `hello` + cold `launchd` re-verification, `service.register`, odd-ID outbound RPC
/// correlation interleaved with inbound `req`/`notify`/`ping`, `SyncCursor`, bounded owner
/// `IdempotencyTable`, `ConfigApplyTracker` (`<service_id>.applied_config`), `hub.draining`,
/// `lifecycle.quit`, and indefinite `poll(2)` idle blocking on the socket plus an optional
/// `WakePipe`.
public final class OwoDaemonHost: @unchecked Sendable {
    public let client: OwoCtlClient<UnixSocketStream>
    public private(set) var hello: HelloResult
    public private(set) var registration: RegisterResult?
    public let idempotency: IdempotencyTable

    private let ioLock = NSLock()
    private var _wakeups: UInt64 = 0
    private var _lastHubDrainingReconnectMs: UInt64 = defaultDrainReconnectMs
    private var _cursor: SyncCursor
    private var _configTracker = ConfigApplyTracker()
    private var pending: [OwoDaemonHostEvent] = []
    private var closed = false

    public var wakeups: UInt64 {
        ioLock.withLock { _wakeups }
    }

    public var lastHubDrainingReconnectMs: UInt64 {
        ioLock.withLock { _lastHubDrainingReconnectMs }
    }

    public var cursor: SyncCursor {
        ioLock.withLock { _cursor }
    }

    public var configTracker: ConfigApplyTracker {
        ioLock.withLock { _configTracker }
    }

    public init(
        client: OwoCtlClient<UnixSocketStream>,
        hello: HelloResult,
        cursor: SyncCursor,
        idempotency: IdempotencyTable = IdempotencyTable()
    ) {
        self.client = client
        self.hello = hello
        self._cursor = cursor
        self.idempotency = idempotency
        client.autoConsumeStreamFDs = true
    }

    /// Connects, completes `hello`, reconciles `cursor`, and optionally registers in one step.
    public static func connect(
        path: String,
        hello: HelloParams,
        register: RegisterParams? = nil,
        timeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS,
        policy: PeerAuthPolicy = .clientDefault,
        cursor: SyncCursor = SyncCursor(),
        idempotency: IdempotencyTable = IdempotencyTable()
    ) throws -> OwoDaemonHost {
        let client = try OwoCtlClient.connect(path: path, timeoutMs: timeoutMs, policy: policy)
        do {
            let helloRes = try client.handshake(hello)
            var nextCursor = cursor
            _ = nextCursor.onReconnect(helloRes.hubEpoch)
            let host = OwoDaemonHost(
                client: client,
                hello: helloRes,
                cursor: nextCursor,
                idempotency: idempotency
            )
            if let register {
                host.registration = try client.register(register)
            }
            return host
        } catch {
            client.close()
            throw error
        }
    }

    public var socketFileDescriptor: Int32 {
        client.socketFileDescriptor
    }

    public func close() {
        ioLock.withLock {
            closed = true
            client.close()
        }
    }

    public func clearCursorResync() {
        ioLock.withLock {
            _cursor.clearResync()
        }
    }

    /// Parses an inbound `service.call` and runs `handler` through the bounded owner
    /// [`IdempotencyTable`] so lost-reply retries replay cached results with zero duplicate side
    /// effects while mismatched arguments for the same key fail closed with `CONFLICT`.
    public func dispatchServiceCall(
        params: [String: JSONValue],
        handler: (ForwardedServiceCall) -> Result<[String: JSONValue], ErrorObject>
    ) -> Result<[String: JSONValue], ErrorObject> {
        let call: ForwardedServiceCall
        do {
            call = try ForwardedServiceCall.fromParamsMap(params)
        } catch let err as OwoCtlError {
            return .failure(ErrorObject(code: err.errorCode, message: err.description))
        } catch {
            return .failure(ErrorObject(code: .invalidParams, message: "\(error)"))
        }
        return idempotency.runCall(call, handler: handler)
    }

    /// Issues an outbound RPC, buffering interleaved inbound events for later [`waitForEvent`].
    @discardableResult
    public func call(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
        try ioLock.withLock {
            let result = try client.sendRequest(method: method, params: params)
            drainClientBuffersLocked()
            return result
        }
    }

    /// Installs or clears the synchronous `stream.open` `SCM_RIGHTS` handler under `ioLock`.
    public func setStreamOpenFDHandler(
        _ handler: ((
            _ params: [String: JSONValue],
            _ streamID: UInt32,
            _ kind: StreamFdKind,
            _ fd: OwnedFileDescriptor
        ) throws -> Void)?
    ) {
        ioLock.withLock {
            client.onStreamOpenFD = handler
        }
    }

    public func sendEnvelope(_ envelope: WireEnvelope) throws {
        try ioLock.withLock {
            try client.sendEnvelope(envelope)
        }
    }

    public func replyOk(id: UInt64, result: [String: JSONValue]) throws {
        try sendEnvelope(.resOk(id: id, result: result))
    }

    /// Atomically writes `resOk(id:result:)` followed by the companion `SCM_RIGHTS` FD handoff
    /// under `ioLock`. If `StreamFdHandoff.send` fails after `resOk` is on the wire, poisons and
    /// closes the client so the peer never observes a desynced stream or duplicate reply.
    public func replyOkWithStreamFD(
        id: UInt64,
        result: [String: JSONValue],
        streamID: UInt32,
        fd: Int32
    ) throws {
        try ioLock.withLock {
            try client.sendEnvelope(.resOk(id: id, result: result))
            do {
                let sockFD = client.socketFileDescriptor
                guard sockFD >= 0 else {
                    throw OwoCtlError.ioError(
                        context: "replyOkWithStreamFD",
                        code: EBADF,
                        message: "socket is closed"
                    )
                }
                try StreamFdHandoff.send(sockFD: sockFD, streamID: streamID, fd: fd)
            } catch {
                closed = true
                client.poisonAndClose()
                throw error
            }
        }
    }

    public func replyErr(id: UInt64, error: ErrorObject) throws {
        try sendEnvelope(.resErr(id: id, error: error))
    }

    @discardableResult
    public func publishState(_ params: StatePublishParams) throws -> [String: JSONValue] {
        try ioLock.withLock {
            let result = try client.publishState(params)
            drainClientBuffersLocked()
            return result
        }
    }

    /// Atomically writes configuration entries to `owod` via `config.set`.
    @discardableResult
    public func setConfig(_ params: ConfigSetParams) throws -> [String: JSONValue] {
        try ioLock.withLock {
            let result = try client.setConfig(params)
            drainClientBuffersLocked()
            return result
        }
    }

    /// Publishes `<service_id>.applied_config` to `StateTable` AFTER applying configuration `rev`,
    /// clearing any prior `config_apply_error`.
    @discardableResult
    public func publishConfigApplied(
        serviceId: String,
        rev: UInt64,
        hostId: String? = nil
    ) throws -> [String: JSONValue] {
        let params: StatePublishParams = try ioLock.withLock {
            _ = _configTracker.recordApplied(rev: rev)
            return try _configTracker.statePublishParams(serviceId: serviceId, hostId: hostId)
        }
        return try publishState(params)
    }

    /// Publishes `<service_id>.applied_config` for an unrelated config revision ONLY when no
    /// `config_apply_error` is active, preventing unrelated config bumps
    /// from masking live config drift.
    @discardableResult
    public func publishUnrelatedConfigRevIfClean(
        serviceId: String,
        rev: UInt64,
        hostId: String? = nil
    ) throws -> [String: JSONValue]? {
        let params: StatePublishParams? = try ioLock.withLock {
            guard _configTracker.recordUnrelatedRevIfClean(rev: rev) else { return nil }
            return try _configTracker.statePublishParams(serviceId: serviceId, hostId: hostId)
        }
        guard let params else { return nil }
        return try publishState(params)
    }

    /// Publishes `<service_id>.applied_config` with `config_apply_error` and optional
    /// `failed_config_rev` WITHOUT advancing `applied_config_rev` so drift remains visible.
    @discardableResult
    public func publishConfigApplyError(
        serviceId: String,
        attemptedRev: UInt64?,
        error: String,
        hostId: String? = nil
    ) throws -> [String: JSONValue] {
        let params: StatePublishParams = try ioLock.withLock {
            _ = _configTracker.recordApplyError(attemptedRev: attemptedRev, errorMessage: error)
            return try _configTracker.statePublishParams(serviceId: serviceId, hostId: hostId)
        }
        return try publishState(params)
    }

    public func emitLog(_ params: LogEmitParams) throws {
        try ioLock.withLock {
            try client.emitLog(params)
        }
    }

    @discardableResult
    public func callService(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        try ioLock.withLock {
            let result = try client.callService(params)
            drainClientBuffersLocked()
            return result
        }
    }

    /// Invokes a target service action via `service.call`, automatically generating a fresh
    /// `idempotency_key` when `params.idempotencyKey == nil` (preserving caller-supplied keys).
    @discardableResult
    public func callServiceWithIdempotency(
        _ params: ServiceCallParams,
        keyPrefix: String
    ) throws -> [String: JSONValue] {
        try callService(params.withAutoIdempotencyKey(prefix: keyPrefix))
    }

    public func discoverServices(
        _ params: ServiceDiscoverParams = ServiceDiscoverParams()
    ) throws -> ServiceDiscoverResult {
        try ioLock.withLock {
            let result = try client.discoverServices(params)
            drainClientBuffersLocked()
            return result
        }
    }

    @discardableResult
    public func subscribeEvents(_ params: EventSubscribeParams) throws -> EventSubscribeResult {
        try ioLock.withLock {
            let result = try client.subscribeEvents(params)
            drainClientBuffersLocked()
            return result
        }
    }

    /// Subscribes to `topics` carrying `(hub_epoch, since_seq)` from [`cursor`] and tracks
    /// `resync_required` / snapshot `(hub_epoch, seq)` returned by `owod`.
    @discardableResult
    public func subscribeEventsWithCursor(topics: [String]) throws -> EventSubscribeSyncOutcome {
        try ioLock.withLock {
            let activeEpoch = _cursor.hubEpoch ?? hello.hubEpoch
            let sinceSeq = _cursor.sinceSeqForEpoch(activeEpoch)
            let params = EventSubscribeParams(
                topics: topics,
                hubEpoch: sinceSeq != nil ? activeEpoch : nil,
                sinceSeq: sinceSeq
            )
            try params.validate()
            let rawParams = try encodeToJSONObject(params)
            let raw = try client.sendRequest(method: "events.subscribe", params: rawParams)
            drainClientBuffersLocked()
            let resyncRequired = raw["resync_required"]?.boolValue ?? false
            let parsed = try decodeFromJSONObject(EventSubscribeResult.self, from: raw)
            if resyncRequired {
                _cursor.markResyncRequired()
            } else {
                // Deliver in-window replayed events as inbound notifications BEFORE advancing
                // cursor past them.
                if let replayed = raw["replayed_events"]?.arrayValue {
                    for item in replayed {
                        if let evObj = item.objectValue {
                            pending.append(.notify(
                                method: "event.emit",
                                seq: evObj["seq"]?.uintValue,
                                tsMs: evObj["ts_ms"]?.uintValue,
                                params: evObj,
                                sync: .accepted
                            ))
                        }
                    }
                }
                _cursor.observeSnapshot(hubEpoch: parsed.hubEpoch ?? activeEpoch, seq: parsed.seq)
            }
            return EventSubscribeSyncOutcome(result: parsed, resyncRequired: resyncRequired)
        }
    }

    public func watchState(_ params: StateWatchParams) throws -> StateWatchResult {
        try ioLock.withLock {
            let result = try client.watchState(params)
            drainClientBuffersLocked()
            return result
        }
    }

    /// Watches retained `StateTable` entries carrying `(hub_epoch, since_seq)` from [`cursor`].
    /// When `owod` reports `resync_required: true`, automatically re-issues a full snapshot watch
    /// (`since_seq: nil`) and updates the cursor to the converged `(hub_epoch, seq)`.
    public func watchStateWithCursor(
        serviceId: String? = nil,
        key: String? = nil,
        hostId: String? = nil
    ) throws -> StateWatchSyncOutcome {
        try ioLock.withLock {
            let activeEpoch = _cursor.hubEpoch ?? hello.hubEpoch
            let sinceSeq = _cursor.sinceSeqForEpoch(activeEpoch)
            let watch = StateWatchParams(
                serviceId: serviceId,
                key: key,
                hostId: hostId,
                hubEpoch: sinceSeq != nil ? activeEpoch : nil,
                sinceSeq: sinceSeq
            )
            let rawParams = try encodeToJSONObject(watch)
            let raw = try client.sendRequest(method: "state.watch", params: rawParams)
            drainClientBuffersLocked()
            let resyncRequired = raw["resync_required"]?.boolValue ?? false
            let parsed = try decodeFromJSONObject(StateWatchResult.self, from: raw)

            if resyncRequired, sinceSeq != nil {
                let fullWatch = StateWatchParams(
                    serviceId: serviceId,
                    key: key,
                    hostId: hostId,
                    hubEpoch: nil,
                    sinceSeq: nil
                )
                let fullRaw = try client.sendRequest(
                    method: "state.watch",
                    params: try encodeToJSONObject(fullWatch)
                )
                drainClientBuffersLocked()
                let fullParsed = try decodeFromJSONObject(StateWatchResult.self, from: fullRaw)
                _cursor.observeSnapshot(
                    hubEpoch: fullParsed.hubEpoch ?? activeEpoch,
                    seq: fullParsed.seq
                )
                return StateWatchSyncOutcome(
                    result: fullParsed,
                    resyncRequired: true,
                    didResync: true
                )
            }

            _cursor.observeSnapshot(hubEpoch: parsed.hubEpoch ?? activeEpoch, seq: parsed.seq)
            return StateWatchSyncOutcome(
                result: parsed,
                resyncRequired: resyncRequired,
                didResync: resyncRequired
            )
        }
    }

    /// Executes full transition-gap recovery: full-snapshot `state.watch` (`since_seq: nil`) for
    /// each filter in `watchFilters` plus `config.get`, clearing `cursor.resyncRequired` only after
    /// both snapshots succeed and without poisoning `lastSeenSeq` across `hub_epoch` rollovers.
    public func resyncStateAndConfig(
        watchFilters: [(serviceId: String?, key: String?)] = []
    ) throws -> ResyncSnapshot {
        try ioLock.withLock {
            let activeEpoch = _cursor.hubEpoch ?? hello.hubEpoch
            var entries: [StateEntry] = []
            var latestEpoch = activeEpoch
            var latestSeq: UInt64? = nil

            for filter in watchFilters {
                let watch = StateWatchParams(
                    serviceId: filter.serviceId,
                    key: filter.key,
                    hostId: nil,
                    hubEpoch: nil,
                    sinceSeq: nil
                )
                let raw = try client.sendRequest(
                    method: "state.watch",
                    params: try encodeToJSONObject(watch)
                )
                drainClientBuffersLocked()
                let parsed = try decodeFromJSONObject(StateWatchResult.self, from: raw)
                if let ep = parsed.hubEpoch, ep > 0 {
                    if latestEpoch != ep {
                        latestEpoch = ep
                        latestSeq = nil
                    }
                }
                if let seq = parsed.seq, seq > 0 {
                    latestSeq = latestSeq.map { max($0, seq) } ?? seq
                }
                entries.append(contentsOf: parsed.snapshot)
            }

            let cfgRes = try client.sendRequest(method: "config.get", params: [:])
            drainClientBuffersLocked()
            let configRev = cfgRes["config_rev"]?.uintValue ?? cfgRes["generation"]?.uintValue
            let configObj = cfgRes["config"]?.objectValue

            _cursor.observeSnapshot(hubEpoch: latestEpoch, seq: latestSeq)
            return ResyncSnapshot(
                stateEntries: entries,
                config: configObj,
                configRev: configRev
            )
        }
    }

    /// Waits for the next inbound event. `timeoutMs < 0` blocks indefinitely (0 Hz idle).
    /// `wakeFd` is an optional `WakePipe` read descriptor multiplexed into the same `poll(2)` set.
    public func waitForEvent(timeoutMs: Int32, wakeFd: Int32 = -1) throws -> OwoDaemonHostEvent? {
        if let queued = ioLock.withLock({ takePendingLocked() }) {
            return queued
        }

        let poll = try pollSocketOrWake(timeoutMs: timeoutMs, wakeFd: wakeFd)
        guard poll.socketReady || poll.wakeReady else { return nil }
        ioLock.withLock { _wakeups &+= 1 }
        guard poll.socketReady else { return nil }

        return try ioLock.withLock {
            if let queued = takePendingLocked() {
                return queued
            }
            if closed {
                return .exit(reason: "closed")
            }
            let frame = try client.nextWireFrame()
            return classifyLocked(frame)
        }
    }

    private func takePendingLocked() -> OwoDaemonHostEvent? {
        guard !pending.isEmpty else { return nil }
        return pending.removeFirst()
    }

    private func drainClientBuffersLocked() {
        for frame in client.drainPendingIncoming() {
            if let event = classifyLocked(frame) {
                pending.append(event)
            }
        }
    }

    private func classifyLocked(_ frame: WireFrame) -> OwoDaemonHostEvent? {
        switch frame {
        case .inband:
            return nil
        case .control(.ping(let tsMs)):
            try? client.sendEnvelope(.pong(tsMs: tsMs))
            return .ping(tsMs: tsMs)
        case .control(.pong), .control(.resOk), .control(.resErr):
            return nil
        case .control(.req(let id, let method, let params)):
            return .request(id: id, method: method, params: params)
        case .control(.notify(let method, let seq, let tsMs, let params)):
            if method == "lifecycle.quit" {
                return .exit(reason: "lifecycle.quit")
            }
            if method == "hub.draining" {
                _lastHubDrainingReconnectMs = parseHubDrainingReconnectMs(params)
                return .exit(reason: "hub.draining")
            }
            let sync = _cursor.observeNotify(method: method, seq: seq, params: params)
            if sync == .stale && method != "stream.open" {
                return nil
            }
            return .notify(method: method, seq: seq, tsMs: tsMs, params: params, sync: sync)
        }
    }

    private struct PollOutcome {
        let socketReady: Bool
        let wakeReady: Bool
    }

    private func pollSocketOrWake(timeoutMs: Int32, wakeFd: Int32) throws -> PollOutcome {
        let sockFD = client.socketFileDescriptor
        guard sockFD >= 0 else {
            throw OwoCtlError.ioError(context: "OwoDaemonHost.poll", code: EBADF, message: "socket is closed")
        }
        var fds: [pollfd] = [pollfd(fd: sockFD, events: Int16(POLLIN), revents: 0)]
        if wakeFd >= 0 {
            fds.append(pollfd(fd: wakeFd, events: Int16(POLLIN), revents: 0))
        }
        while true {
            let rc = fds.withUnsafeMutableBufferPointer { buf in
                Darwin.poll(buf.baseAddress, nfds_t(buf.count), timeoutMs)
            }
            if rc > 0 {
                if (fds[0].revents & Int16(POLLNVAL)) != 0 {
                    throw OwoCtlError.ioError(
                        context: "poll(OwoDaemonHost)",
                        code: EBADF,
                        message: "socket file descriptor became invalid (POLLNVAL)"
                    )
                }
                if wakeFd >= 0, fds.count > 1, (fds[1].revents & Int16(POLLNVAL)) != 0 {
                    throw OwoCtlError.ioError(
                        context: "poll(OwoDaemonHost)",
                        code: EBADF,
                        message: "wake file descriptor became invalid (POLLNVAL)"
                    )
                }
                if wakeFd >= 0, fds.count > 1, (fds[1].revents & Int16(POLLIN)) != 0 {
                    var buf = [UInt8](repeating: 0, count: 64)
                    _ = buf.withUnsafeMutableBytes { raw in
                        Darwin.read(wakeFd, raw.baseAddress, raw.count)
                    }
                }
                let sockReady = (fds[0].revents & Int16(POLLIN | POLLHUP | POLLERR)) != 0
                let wakeReady = wakeFd >= 0 && fds.count > 1 && (fds[1].revents & Int16(POLLIN)) != 0
                return PollOutcome(socketReady: sockReady, wakeReady: wakeReady)
            }
            if rc == 0 {
                return PollOutcome(socketReady: false, wakeReady: false)
            }
            let code = errno
            if code == EINTR { continue }
            throw OwoCtlError.ioError(
                context: "poll(OwoDaemonHost)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
    }
}
