import Darwin
import Foundation

/// Inbound event surfaced by [`OwoDaemonHostSession`].
public enum OwoDaemonHostEvent: Sendable, Equatable {
    case request(id: UInt64, method: String, params: [String: JSONValue])
    case notify(method: String, seq: UInt64?, tsMs: UInt64?, params: [String: JSONValue], sync: SyncStep)
    case ping(tsMs: UInt64)
    case exit(reason: String)
}

/// Outcome returned by [`OwoDaemonHostSession.watchStateWithCursor`].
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

/// Outcome returned by [`OwoDaemonHostSession.subscribeEventsWithCursor`].
public struct EventSubscribeSyncOutcome: Sendable, Equatable {
    public let result: EventSubscribeResult
    public let resyncRequired: Bool

    public init(result: EventSubscribeResult, resyncRequired: Bool) {
        self.result = result
        self.resyncRequired = resyncRequired
    }
}

/// Full snapshot returned by [`OwoDaemonHostSession.resyncStateAndConfig`] after a transition gap
/// or hub epoch rollover.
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

/// Result of handling an inbound `config.changed` or `.resyncRequired` notification via
/// [`OwoDaemonHostSession.processConfigNotification`].
public enum OwoConfigNotificationOutcome: Sendable, Equatable {
    /// Notification was neither `.resyncRequired` nor a normalized `config.changed` event.
    case ignored
    /// Self-originated `config.changed` echo (`origin_client_id == client.clientId`).
    case selfEcho(rev: UInt64?, published: Bool)
    /// External `config.changed` touching only unrelated keys; published only when no prior apply error is active.
    case unrelatedRev(rev: UInt64?, published: Bool)
    /// Reload succeeded and `<service_id>.applied_config` advanced to `rev`.
    case applied(rev: UInt64)
    /// Reload failed and `config_apply_error` was recorded without advancing `applied_config_rev`.
    case applyFailed(attemptedRev: UInt64?)
}

/// Live `AF_UNIX` specialization of [`OwoDaemonHostSession`].
public typealias OwoDaemonHost = OwoDaemonHostSession<UnixSocketStream>

/// Full-duplex 0 Hz `owod` control-plane host parameterized over [`OwoCtlTransport`].
///
/// Owns `hello` + cold `launchd` re-verification, `service.register`, odd-ID outbound RPC
/// correlation interleaved with inbound `req`/`notify`/`ping`, `SyncCursor`, bounded owner
/// `IdempotencyTable`, `ConfigApplyTracker` (`<service_id>.applied_config`), `hub.draining`,
/// `lifecycle.quit`, synchronous `SCM_RIGHTS` `stream.open` / `replyOkWithStreamFD`, and
/// FD-pinned `WakePipe` `poll(2)` idle blocking.
public final class OwoDaemonHostSession<Transport: OwoCtlTransport>: @unchecked Sendable {
    public let client: OwoCtlClient<Transport>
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

    public var isClosed: Bool {
        ioLock.withLock { closed }
    }

    /// Returns `true` when inbound frames are already buffered in either `pending` or `client.pendingIncoming`.
    public var hasBufferedEvents: Bool {
        ioLock.withLock { !pending.isEmpty || client.hasBufferedIncoming }
    }

    public init(
        client: OwoCtlClient<Transport>,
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

    /// Connects over an injected [`OwoCtlTransport`], completes `hello`, reconciles `cursor`,
    /// and optionally registers in one step.
    public static func connect(
        transport: Transport,
        peer: VerifiedPeer,
        hello: HelloParams,
        register: RegisterParams? = nil,
        authPolicy: PeerAuthPolicy = .clientDefault,
        reverifyPeer: OwoCtlClient<Transport>.PeerReverifyHandler? = nil,
        cursor: SyncCursor = SyncCursor(),
        idempotency: IdempotencyTable = IdempotencyTable()
    ) throws -> OwoDaemonHostSession<Transport> {
        let client = OwoCtlClient(
            transport: transport,
            peer: peer,
            authPolicy: authPolicy,
            reverifyPeer: reverifyPeer
        )
        return try finishConnect(
            client: client,
            hello: hello,
            register: register,
            cursor: cursor,
            idempotency: idempotency
        )
    }

    private static func finishConnect(
        client: OwoCtlClient<Transport>,
        hello: HelloParams,
        register: RegisterParams?,
        cursor: SyncCursor,
        idempotency: IdempotencyTable
    ) throws -> OwoDaemonHostSession<Transport> {
        do {
            let helloRes = try client.handshake(hello)
            var nextCursor = cursor
            _ = nextCursor.onReconnect(helloRes.hubEpoch)
            let host = OwoDaemonHostSession(
                client: client,
                hello: helloRes,
                cursor: nextCursor,
                idempotency: idempotency
            )
            if let register {
                host.registration = try host.register(register)
            }
            return host
        } catch {
            client.close()
            throw error
        }
    }

    public func close() {
        ioLock.withLock {
            closed = true
            client.close()
        }
    }

    /// Wakes any thread blocked on this host's underlying transport without closing its FD out from under it.
    public func shutdownTransport() {
        if let unix = client.rawTransport as? UnixSocketStream {
            unix.shutdown()
        } else {
            close()
        }
    }

    public func clearCursorResync() {
        ioLock.withLock {
            _cursor.clearResync()
        }
    }

    /// Registers a product daemon's `AbilityManifest` under `ioLock`, draining any interleaved
    /// inbound frames into the host event queue.
    @discardableResult
    public func register(_ params: RegisterParams) throws -> RegisterResult {
        try ioLock.withLock {
            let result = try client.register(params)
            drainClientBuffersLocked()
            registration = result
            return result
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

    /// Reads configuration entries from `owod` via `config.get`.
    public func getConfig(_ params: ConfigGetParams = ConfigGetParams()) throws -> [String: JSONValue] {
        try ioLock.withLock {
            let result = try client.getConfig(params)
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

    /// Records a successfully applied configuration revision in this host's [`ConfigApplyTracker`]
    /// and returns the validated `<service_id>.applied_config` [`StatePublishParams`].
    public func recordConfigAppliedParams(
        serviceId: String,
        rev: UInt64,
        hostId: String? = nil
    ) throws -> StatePublishParams {
        try ioLock.withLock {
            _ = _configTracker.recordApplied(rev: rev)
            return try _configTracker.statePublishParams(serviceId: serviceId, hostId: hostId)
        }
    }

    /// Records an unrelated config revision ONLY when no `config_apply_error` is active, returning
    /// validated [`StatePublishParams`] when updated or `nil` when drift is active.
    public func recordUnrelatedConfigRevIfCleanParams(
        serviceId: String,
        rev: UInt64,
        hostId: String? = nil
    ) throws -> StatePublishParams? {
        try ioLock.withLock {
            guard _configTracker.recordUnrelatedRevIfClean(rev: rev) else { return nil }
            return try _configTracker.statePublishParams(serviceId: serviceId, hostId: hostId)
        }
    }

    /// Records a config apply failure WITHOUT advancing `applied_config_rev` and returns validated
    /// [`StatePublishParams`] for `<service_id>.applied_config`.
    public func recordConfigApplyErrorParams(
        serviceId: String,
        attemptedRev: UInt64?,
        error: String,
        hostId: String? = nil
    ) throws -> StatePublishParams {
        try ioLock.withLock {
            _ = _configTracker.recordApplyError(attemptedRev: attemptedRev, errorMessage: error)
            return try _configTracker.statePublishParams(serviceId: serviceId, hostId: hostId)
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
        let params = try recordConfigAppliedParams(serviceId: serviceId, rev: rev, hostId: hostId)
        return try publishState(params)
    }

    /// Publishes `<service_id>.applied_config` for an unrelated config revision ONLY when no
    /// `config_apply_error` is active, preventing unrelated config bumps from masking live config drift.
    @discardableResult
    public func publishUnrelatedConfigRevIfClean(
        serviceId: String,
        rev: UInt64,
        hostId: String? = nil
    ) throws -> [String: JSONValue]? {
        guard let params = try recordUnrelatedConfigRevIfCleanParams(
            serviceId: serviceId,
            rev: rev,
            hostId: hostId
        ) else {
            return nil
        }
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
        let params = try recordConfigApplyErrorParams(
            serviceId: serviceId,
            attemptedRev: attemptedRev,
            error: error,
            hostId: hostId
        )
        return try publishState(params)
    }

    /// Handles a `.resyncRequired` sync step or any normalized `config.changed` notification
    /// (`config.changed`, `event.emit`, `events.emit`, `events.event`) through this host's single
    /// [`ConfigApplyTracker`].
    ///
    /// - `onReload` errors are recorded in [`ConfigApplyTracker`] (`config_apply_error`) and reported
    ///   via `onReloadError`; `publishState` transport failures after a successful `onReload`
    ///   propagate directly without poisoning `ConfigApplyTracker`.
    /// - `onSelfEcho` and `onUnrelated` receive `published` (`true` only when `ConfigApplyTracker`
    ///   is clean and advanced) so callers never advance local `appliedConfigRev` past active drift.
    @discardableResult
    public func processConfigNotification(
        serviceId: String,
        method: String,
        params: [String: JSONValue],
        sync: SyncStep,
        hostId: String? = nil,
        isRelevantKey: (String) -> Bool,
        onSelfEcho: (_ rev: UInt64?, _ published: Bool) throws -> Void = { _, _ in },
        onBeforeReloadCheck: (_ change: OwoConfigChangedNotification) throws -> Void = { _ in },
        onUnrelated: (_ rev: UInt64, _ published: Bool) throws -> Void = { _, _ in },
        onReload: (_ change: OwoConfigChangedNotification?) throws -> UInt64,
        resolveAttemptedRevOnError: () -> UInt64? = { nil },
        onReloadError: (_ attemptedRev: UInt64?, _ error: Error) throws -> Void = { _, _ in },
        publishStateOverride: ((StatePublishParams) throws -> Void)? = nil
    ) throws -> OwoConfigNotificationOutcome {
        func emitApplied(_ rev: UInt64) throws {
            let stateParams = try recordConfigAppliedParams(serviceId: serviceId, rev: rev, hostId: hostId)
            if let publishStateOverride {
                try publishStateOverride(stateParams)
            } else {
                _ = try publishState(stateParams)
            }
        }

        func emitUnrelatedIfClean(_ rev: UInt64) throws -> Bool {
            guard let stateParams = try recordUnrelatedConfigRevIfCleanParams(
                serviceId: serviceId,
                rev: rev,
                hostId: hostId
            ) else {
                return false
            }
            if let publishStateOverride {
                try publishStateOverride(stateParams)
            } else {
                _ = try publishState(stateParams)
            }
            return true
        }

        func emitApplyError(attemptedRev: UInt64?, error: Error) {
            // Best-effort telemetry: record drift unconditionally, and never mask the primary
            // reload error if the secondary StateTable publish fails.
            let stateParams = ioLock.withLock { () -> StatePublishParams? in
                _ = _configTracker.recordApplyError(
                    attemptedRev: attemptedRev,
                    errorMessage: String(describing: error)
                )
                return try? _configTracker.statePublishParams(serviceId: serviceId, hostId: hostId)
            }
            guard let stateParams else { return }
            if let publishStateOverride {
                try? publishStateOverride(stateParams)
            } else {
                _ = try? publishState(stateParams)
            }
        }

        let parsedChange = OwoConfigChangedNotification.parse(method: method, params: params)

        if sync == .resyncRequired {
            let appliedRev: UInt64
            do {
                appliedRev = try onReload(nil)
            } catch {
                let attempted = resolveAttemptedRevOnError() ?? parsedChange?.configRev
                emitApplyError(attemptedRev: attempted, error: error)
                try onReloadError(attempted, error)
                return .applyFailed(attemptedRev: attempted)
            }
            clearCursorResync()
            try emitApplied(appliedRev)
            return .applied(rev: appliedRev)
        }

        guard let change = parsedChange else {
            return .ignored
        }

        if let origin = change.originClientId,
           let mine = client.clientId,
           origin == mine
        {
            let published: Bool
            if let rev = change.configRev {
                published = try emitUnrelatedIfClean(rev)
            } else {
                published = false
            }
            try onSelfEcho(change.configRev, published)
            return .selfEcho(rev: change.configRev, published: published)
        }

        try onBeforeReloadCheck(change)

        if change.affects(isRelevantKey) {
            let appliedRev: UInt64
            do {
                appliedRev = try onReload(change)
            } catch {
                let attempted = resolveAttemptedRevOnError() ?? change.configRev
                emitApplyError(attemptedRev: attempted, error: error)
                try onReloadError(attempted, error)
                return .applyFailed(attemptedRev: attempted)
            }
            try emitApplied(appliedRev)
            return .applied(rev: appliedRev)
        }

        if let rev = change.configRev {
            let published = try emitUnrelatedIfClean(rev)
            try onUnrelated(rev, published)
            return .unrelatedRev(rev: rev, published: published)
        }
        return .unrelatedRev(rev: nil, published: false)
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
    /// Multiplexes an optional FD-pinned [`WakePipe`] through [`pollSocketOrWakeInternal`],
    /// preserving simultaneous wake signals whenever a socket frame arrives in the same wakeup.
    public func waitForEvent(timeoutMs: Int32, wakePipe: WakePipe? = nil) throws -> OwoDaemonHostEvent? {
        if let buffered = try takePendingOrBufferedLocked() {
            return buffered
        }

        let outcome: WakePollOutcome
        if let fdTransport = client.rawTransport as? any StreamFDSocketTransport {
            outcome = try pollSocketOrWakeInternal(
                socketFD: fdTransport.fd,
                wakePipe: wakePipe,
                closeFD: nil,
                timeoutMs: timeoutMs,
                drainWakePipe: false
            )
        } else if let wakeable = client.rawTransport as? any OwoWakeableTransport {
            outcome = try wakeable.pollReadable(timeoutMs: timeoutMs, wakePipe: wakePipe)
        } else {
            let clamped = timeoutMs < 0 ? 0 : timeoutMs
            let readable = try client.rawTransport.pollReadable(timeoutMs: clamped)
            outcome = readable ? .socketReadable : .timedOut
        }

        switch outcome {
        case .timedOut:
            return nil
        case .woken:
            wakePipe?.drain()
            ioLock.withLock { _wakeups &+= 1 }
            return nil
        case .socketReadable, .socketReadableAndWoken:
            ioLock.withLock { _wakeups &+= 1 }
            return try readNextClassifiedLocked()
        }
    }

    /// Waits for the next inbound event using a raw POSIX wake pipe descriptor (`-1` if unused).
    /// Delegates to the shared `WakePipe.swift` `Darwin.poll(2)` core with zero duplicated poll loops.
    public func waitForEvent(timeoutMs: Int32, wakeFd: Int32) throws -> OwoDaemonHostEvent? {
        if let buffered = try takePendingOrBufferedLocked() {
            return buffered
        }

        let outcome: WakePollOutcome
        if let fdTransport = client.rawTransport as? any StreamFDSocketTransport {
            outcome = try pollRawSocketOrWakeFD(
                socketFD: fdTransport.fd,
                wakeFd: wakeFd,
                timeoutMs: timeoutMs
            )
        } else {
            let clamped = timeoutMs < 0 ? 0 : timeoutMs
            let readable = try client.rawTransport.pollReadable(timeoutMs: clamped)
            outcome = readable ? .socketReadable : .timedOut
        }

        switch outcome {
        case .timedOut:
            return nil
        case .woken:
            if wakeFd >= 0 {
                let flags = Darwin.fcntl(wakeFd, F_GETFL)
                let isNonBlocking = flags >= 0 && (flags & O_NONBLOCK) != 0
                var buf = [UInt8](repeating: 0, count: 64)
                while true {
                    let n = buf.withUnsafeMutableBytes { raw in
                        Darwin.read(wakeFd, raw.baseAddress, raw.count)
                    }
                    if !isNonBlocking || n <= 0 { break }
                }
            }
            ioLock.withLock { _wakeups &+= 1 }
            return nil
        case .socketReadable, .socketReadableAndWoken:
            ioLock.withLock { _wakeups &+= 1 }
            return try readNextClassifiedLocked()
        }
    }

    private func takePendingOrBufferedLocked() throws -> OwoDaemonHostEvent? {
        try ioLock.withLock {
            if let queued = takePendingLocked() {
                return queued
            }
            while client.hasBufferedIncoming {
                if closed {
                    return .exit(reason: "closed")
                }
                let frame = try client.nextWireFrame()
                if let event = classifyLocked(frame) {
                    return event
                }
            }
            return nil
        }
    }

    private func readNextClassifiedLocked() throws -> OwoDaemonHostEvent? {
        try ioLock.withLock {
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
}

extension OwoDaemonHostSession where Transport: StreamFDSocketTransport {
    /// Underlying `AF_UNIX` file descriptor (`-1` when closed).
    public var socketFileDescriptor: Int32 {
        client.rawTransport.fd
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
                let sockFD = client.rawTransport.fd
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
}

extension OwoDaemonHostSession where Transport == UnixSocketStream {
    /// Connects to a verified `0600` `AF_UNIX` `owod.sock` (enforcing ancestor symlink refusal),
    /// completes `hello`, reconciles `cursor`, and optionally registers in one step.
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
        return try finishConnect(
            client: client,
            hello: hello,
            register: register,
            cursor: cursor,
            idempotency: idempotency
        )
    }
}
