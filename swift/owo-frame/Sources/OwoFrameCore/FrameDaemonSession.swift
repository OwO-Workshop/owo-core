import Darwin
import Foundation
import OwoCtlSwift
import OwoKit

// MARK: - CLI Option Parsing

public enum FrameCLIParseError: Error, Sendable, Equatable, CustomStringConvertible {
    case missingValue(String)
    case unknownArguments([String])

    public var description: String {
        switch self {
        case .missingValue(let flag):
            return "\(flag) requires a value"
        case .unknownArguments(let args):
            return "unknown arguments: \(args.joined(separator: " "))"
        }
    }
}

/// Parsed CLI mode for `owo-frame`.
/// Automatically chooses `.window` when launched from `.app/Contents/MacOS/` and ignores macOS `-psn_*`.
public enum FrameCLIOptions: Sendable, Equatable {
    case help
    case manifest
    case doctor(socketArg: String?)
    case headless(socketArg: String?)
    case window(socketArg: String?)

    public static func parse(_ arguments: [String]) throws -> FrameCLIOptions {
        let executablePath = arguments.first ?? ""
        let launchedFromAppBundle = executablePath.contains(".app/Contents/MacOS/")
        let args = arguments.dropFirst().filter { !$0.hasPrefix("-psn_") }

        if args.contains("--help") || args.contains("-h") {
            return .help
        }
        if args.contains("--manifest") {
            return .manifest
        }

        var socketArg: String?
        var explicitWindow = false
        var explicitHeadless = false
        var explicitDoctor = false
        var unknown: [String] = []

        var i = 0
        while i < args.count {
            let arg = args[i]
            switch arg {
            case "--window":
                explicitWindow = true
                i += 1
            case "--headless":
                explicitHeadless = true
                i += 1
            case "--doctor":
                explicitDoctor = true
                i += 1
            case "--socket":
                guard i + 1 < args.count else {
                    throw FrameCLIParseError.missingValue("--socket")
                }
                socketArg = args[i + 1]
                i += 2
            default:
                unknown.append(arg)
                i += 1
            }
        }

        if !unknown.isEmpty {
            throw FrameCLIParseError.unknownArguments(unknown)
        }
        if explicitDoctor {
            return .doctor(socketArg: socketArg)
        }
        if explicitWindow {
            return .window(socketArg: socketArg)
        }
        if explicitHeadless {
            return .headless(socketArg: socketArg)
        }
        if launchedFromAppBundle {
            return .window(socketArg: socketArg)
        }
        if socketArg != nil {
            return .headless(socketArg: socketArg)
        }
        return .window(socketArg: nil)
    }

    /// Expands `${OWO_HOME}` and leading `~/` (since `launchd` does not shell-expand arguments).
    public static func expandSocketArg(
        _ raw: String,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> String {
        let home = environment["HOME"] ?? ""
        let owoHome = environment["OWO_HOME"].flatMap { $0.isEmpty ? nil : $0 }
            ?? (home.isEmpty ? ".owo" : "\(home)/.owo")
        var expanded = raw.replacingOccurrences(of: "${OWO_HOME}", with: owoHome)
        if expanded.hasPrefix("~/") && !home.isEmpty {
            expanded = home + expanded.dropFirst(1)
        }
        return expanded
    }
}

// MARK: - Outbound Control Client & Tier 5 Parity Router

/// Outbound `role: .client` call helper so Menu Bar UI and Carbon Hotkeys route through `owod`
/// without blocking the inbound `role: .product` serve loop.
public func callFrameControl(
    _ call: ServiceCallParams,
    socketPath: String? = nil,
    timeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS
) throws -> [String: JSONValue] {
    let resolved = try socketPath ?? resolveSocketPath()
    let transport = try UnixSocketStream.connect(path: resolved, timeoutMs: timeoutMs)
    let client = OwoCtlClient(
        transport: transport,
        peer: transport.peer,
        authPolicy: .clientDefault,
        reverifyPeer: { stream, policy in try stream.reverifyPeer(policy: policy) }
    )
    defer { client.close() }
    _ = try client.handshake(HelloParams(
        role: .client,
        client: ClientIdentity(
            serviceId: nil,
            version: FrameController.canonicalVersion,
            pid: UInt32(Darwin.getpid()),
            instanceId: "frame-ui-\(UUID().uuidString.lowercased())"
        )
    ))
    return try client.callService(call.withAutoIdempotencyKey(prefix: "frame"))
}

/// Routes human UI/Hotkey intents through `owod` when connected (Tier 5 Control parity)
/// and falls back to the local `FrameController` ONLY when standalone (disconnected from `owod`).
/// Never retries locally when a connected `owod` call fails, is rejected, or times out.
public final class FrameActionRouter: @unchecked Sendable {
    public typealias ControlCaller = @Sendable (ServiceCallParams) throws -> [String: JSONValue]

    private let lock = NSLock()
    private let controller: FrameController
    private var _isConnectedToOwod: Bool
    private let controlCaller: ControlCaller

    public init(
        controller: FrameController,
        isConnectedToOwod: Bool = false,
        socketPath: String? = nil,
        controlCaller: ControlCaller? = nil
    ) {
        self.controller = controller
        self._isConnectedToOwod = isConnectedToOwod
        self.controlCaller = controlCaller ?? { call in
            try callFrameControl(call, socketPath: socketPath)
        }
    }

    public var isConnectedToOwod: Bool {
        lock.withLock { _isConnectedToOwod }
    }

    public func setConnectedToOwod(_ connected: Bool) {
        lock.withLock { _isConnectedToOwod = connected }
    }

    /// Dispatches a `frame` action:
    /// - If connected to `owod`: sends `service.call(service_id: "frame", action: ...)` through `owod`.
    /// - If standalone: executes directly on `controller`.
    /// Accepts `"lifecycle.quit"` (normalizing to wire action `"quit"` for `service.call`) and
    /// never falls back locally if a connected `owod` call fails, is rejected, or times out.
    /// If Accessibility is missing on `snap`, also triggers the 5 s debounced permission guidance.
    @discardableResult
    public func dispatch(
        action: String,
        arguments: [String: JSONValue] = [:],
        triggerPermissionPromptIfDenied: Bool = true
    ) throws -> [String: JSONValue] {
        let wireAction: String
        switch action {
        case "lifecycle.quit":
            wireAction = "quit"
        case "lifecycle.close_windows":
            wireAction = "close_windows"
        default:
            wireAction = action
        }

        let connected = isConnectedToOwod
        do {
            if connected {
                let call = ServiceCallParams(
                    serviceId: FrameController.canonicalServiceId,
                    action: wireAction,
                    arguments: arguments
                ).withAutoIdempotencyKey(prefix: "frame")
                return try controlCaller(call)
            } else {
                return try controller.handleServiceCall(action: wireAction, arguments: arguments)
            }
        } catch let err as FrameError where err == .accessibilityPermissionDenied {
            if triggerPermissionPromptIfDenied {
                _ = controller.permissions.handleActionTimeMissingPermission(.accessibility)
            }
            throw err
        } catch let err as OwoCtlError {
            if triggerPermissionPromptIfDenied,
               case .remoteError(let obj) = err,
               obj.code == .forbidden,
               !controller.permissions.isAccessibilityTrusted()
            {
                _ = controller.permissions.handleActionTimeMissingPermission(.accessibility)
            }
            throw err
        }
    }
}

// MARK: - Product Daemon Session Loop

/// Dual-socket `owod` product daemon session (`role: .product`) with `ReconnectMachine`,
/// `kqueue` socket dir watcher, `StateTable` publishing on the serve thread, and clean lifecycle/update handling.
public final class FrameDaemonSession: @unchecked Sendable {
    public typealias ErrorLogger = @Sendable (String, Error) -> Void
    public typealias ConnectionHandler = @Sendable (Bool) -> Void

    private static let maxPendingLogs = 128

    private let lock = NSLock()
    public let socketPath: String
    public let controller: FrameController
    private let standaloneFallback: Bool
    private let onConnectionChanged: ConnectionHandler?
    private let onStateChanged: (@Sendable () -> Void)?
    private let onStopped: (@Sendable () -> Void)?
    private let logError: ErrorLogger
    private var _stopRequested = false
    private var _isRunning = false
    private var _stateDirty = true
    private var _dirEventPending = false
    private var _pendingLogs: [LogEmitParams] = []
    private var _authServiceOnline = false
    private var _wakePipe: WakePipe?

    public init(
        socketPath: String,
        controller: FrameController,
        standaloneFallback: Bool = true,
        onConnectionChanged: ConnectionHandler? = nil,
        onStateChanged: (@Sendable () -> Void)? = nil,
        onStopped: (@Sendable () -> Void)? = nil,
        onError: ErrorLogger? = nil
    ) {
        self.socketPath = socketPath
        self.controller = controller
        self.standaloneFallback = standaloneFallback
        self.onConnectionChanged = onConnectionChanged
        self.onStateChanged = onStateChanged
        self.onStopped = onStopped
        self.logError = onError ?? { event, error in
            Self.printJSON([
                "ok": .bool(false),
                "event": .string(event),
                "error": .string("\(error)"),
            ], toStderr: true)
        }
    }

    public var isRunning: Bool {
        lock.withLock { _isRunning }
    }

    public func requestStop() {
        let wake = lock.withLock { () -> WakePipe? in
            _stopRequested = true
            return _wakePipe
        }
        wake?.signal()
    }

    public func markStateDirty() {
        let wake = lock.withLock { () -> WakePipe? in
            _stateDirty = true
            return _wakePipe
        }
        wake?.signal()
    }

    /// Enqueues a structured `log.emit` frame for non-blocking emission on the daemon serve thread.
    /// Drops the oldest queued record if the ring exceeds `maxPendingLogs` so faults never grow memory unboundedly.
    public func enqueueLog(_ entry: LogEmitParams) {
        let wake = lock.withLock { () -> WakePipe? in
            if _pendingLogs.count >= Self.maxPendingLogs {
                _pendingLogs.removeFirst()
            }
            _pendingLogs.append(entry)
            return _wakePipe
        }
        wake?.signal()
    }

    private func drainPendingLogs() -> [LogEmitParams] {
        lock.withLock {
            guard !_pendingLogs.isEmpty else { return [] }
            let drained = _pendingLogs
            _pendingLogs.removeAll(keepingCapacity: true)
            return drained
        }
    }

    private func isStopRequested() -> Bool {
        lock.withLock { _stopRequested }
    }

    private func consumeStateDirty() -> Bool {
        lock.withLock {
            let was = _stateDirty
            _stateDirty = false
            return was
        }
    }

    private func markDirEvent() {
        let wake = lock.withLock { () -> WakePipe? in
            _dirEventPending = true
            return _wakePipe
        }
        wake?.signal()
    }

    private func waitForWake(timeoutMs: Int32, wakePipe: WakePipe) {
        let fd = wakePipe.readFileDescriptor
        guard fd >= 0 else { return }
        var pfd = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
        while true {
            let rc = Darwin.poll(&pfd, 1, timeoutMs)
            if rc > 0 {
                wakePipe.drain()
                return
            }
            if rc == 0 { return }
            if errno == EINTR { continue }
            return
        }
    }

    private func consumeDirEvent() -> Bool {
        lock.withLock {
            let was = _dirEventPending
            _dirEventPending = false
            return was
        }
    }

    /// Runs the product daemon loop until `requestStop()`, `lifecycle.quit`, or fatal host-security halt.
    /// Connected idle parks at 0 Hz on [`OwoDaemonHost`] plus [`WakePipe`].
    @discardableResult
    public func run(
        pollIntervalMs: Int32 = 25,
        maxConnectedRequests: Int? = nil,
        onConnected: (@Sendable () -> Void)? = nil
    ) -> Int32 {
        // Connected idle parks at 0 Hz on OwoDaemonHost; pollIntervalMs is retained for call-site compatibility.
        _ = pollIntervalMs
        lock.withLock { _isRunning = true }
        defer {
            lock.withLock { _isRunning = false }
            onStopped?()
        }

        controller.setStateChangedHandler { [weak self] in
            self?.markStateDirty()
            self?.onStateChanged?()
        }
        controller.permissions.setSnapshotHandler { [weak self] _ in
            self?.markStateDirty()
            self?.onStateChanged?()
        }

        let wakePipe: WakePipe
        do {
            wakePipe = try WakePipe()
        } catch {
            logError("wake_pipe_failed", error)
            return 1
        }
        lock.withLock { _wakePipe = wakePipe }
        defer {
            lock.withLock { _wakePipe = nil }
            wakePipe.close()
        }

        let dirWatcher = SocketDirectoryWatcher(socketPath: socketPath) { [weak self] in
            self?.markDirEvent()
        }
        dirWatcher.start()
        defer { dirWatcher.stop() }

        var reconnectMachine = ReconnectMachine(
            seed: UInt64(Darwin.getpid()) ^ 0x4F46_524D
        )
        var syncCursor = SyncCursor()
        let idempotencyTable = IdempotencyTable()
        var activeHost: OwoDaemonHost?
        var nextReconnectAtMs: UInt64 = 0
        var handledRequests = 0

        defer {
            activeHost?.close()
            onConnectionChanged?(false)
        }

        func disconnect(closing host: OwoDaemonHost, error: OwoCtlError? = nil) {
            syncCursor = host.cursor
            host.close()
            activeHost = nil
            onConnectionChanged?(false)
            if let error {
                if let delayMs = reconnectMachine.onError(error) {
                    nextReconnectAtMs = controller.clock.nowMs() &+ delayMs
                } else {
                    logError("reconnect_security_halted", error)
                }
            } else {
                let delayMs = reconnectMachine.onFailure()
                nextReconnectAtMs = controller.clock.nowMs() &+ delayMs
            }
        }

        func publishDirty(_ host: OwoDaemonHost) throws {
            for entry in try controller.allStatePublishes() {
                _ = try host.publishState(entry)
            }
            reportAuthPermIfNeeded(host)
        }

        while !isStopRequested() {
            if let maxConnectedRequests, handledRequests >= maxConnectedRequests {
                break
            }

            // Reconnect if not currently connected.
            if activeHost == nil {
                if consumeDirEvent(), !reconnectMachine.isSecurityHalted {
                    reconnectMachine.onDirEvent()
                    if let jitterMs = reconnectMachine.nextWakeJitterMs() {
                        nextReconnectAtMs = min(nextReconnectAtMs, controller.clock.nowMs() &+ jitterMs)
                    }
                }
                if reconnectMachine.isSecurityHalted {
                    if !standaloneFallback { return 1 }
                    waitForWake(timeoutMs: -1, wakePipe: wakePipe)
                    continue
                }
                if controller.clock.nowMs() >= nextReconnectAtMs {
                    reconnectMachine.onConnectStart()
                    do {
                        let host = try connectAndRegister(
                            cursor: syncCursor,
                            idempotency: idempotencyTable
                        )
                        syncCursor = host.cursor
                        reconnectMachine.onHandshakeComplete()
                        activeHost = host
                        _ = consumeStateDirty()
                        onConnectionChanged?(true)
                        onConnected?()
                        continue
                    } catch let err as OwoCtlError {
                        if let delayMs = reconnectMachine.onError(err) {
                            if !standaloneFallback {
                                logError("connect_failed", err)
                                return 1
                            }
                            nextReconnectAtMs = controller.clock.nowMs() &+ delayMs
                        } else {
                            logError("reconnect_security_halted", err)
                            if !standaloneFallback { return 1 }
                        }
                    } catch {
                        if !standaloneFallback {
                            logError("connect_failed", error)
                            return 1
                        }
                        let delayMs = reconnectMachine.onFailure()
                        nextReconnectAtMs = controller.clock.nowMs() &+ delayMs
                    }
                }
                let nowMs = controller.clock.nowMs()
                let waitMs: Int32
                if nextReconnectAtMs > nowMs {
                    waitMs = Int32(min(nextReconnectAtMs &- nowMs, UInt64(Int32.max)))
                } else {
                    waitMs = 0
                }
                waitForWake(timeoutMs: waitMs, wakePipe: wakePipe)
                continue
            }

            guard let host = activeHost else { continue }

            // Publish dirty StateTable entries strictly on the serve thread.
            if consumeStateDirty() {
                do {
                    try publishDirty(host)
                } catch OwoCtlError.remoteError(let errObj) {
                    logError("state_publish_error", OwoCtlError.remoteError(errObj))
                } catch {
                    markStateDirty()
                    logError("state_publish_transport_error", error)
                    disconnect(closing: host, error: error as? OwoCtlError)
                    continue
                }
            }

            // Flush any queued structured log.emit frames non-blockingly on the serve thread.
            let queuedLogs = drainPendingLogs()
            if !queuedLogs.isEmpty {
                do {
                    for entry in queuedLogs {
                        try host.emitLog(entry)
                    }
                } catch {
                    logError("log_emit_transport_error", error)
                    disconnect(closing: host, error: error as? OwoCtlError)
                    continue
                }
            }

            let maybeEvent: OwoDaemonHostEvent?
            do {
                maybeEvent = try host.waitForEvent(timeoutMs: -1, wakeFd: wakePipe.readFileDescriptor)
            } catch {
                logError("transport_closed", error)
                disconnect(closing: host, error: error as? OwoCtlError)
                continue
            }

            guard let event = maybeEvent else { continue }

            switch event {
            case .ping:
                continue

            case .exit(let reason):
                if reason == "lifecycle.quit" {
                    _ = try? controller.handleCommand(name: "lifecycle.quit", arguments: [:])
                    requestStop()
                } else if reason == "hub.draining" {
                    syncCursor = host.cursor
                    host.close()
                    activeHost = nil
                    onConnectionChanged?(false)
                    let waitMs = reconnectMachine.onHubDraining(
                        reconnectAfterMs: host.lastHubDrainingReconnectMs
                    )
                    nextReconnectAtMs = controller.clock.nowMs() &+ waitMs
                } else {
                    disconnect(closing: host, error: nil)
                }

            case .notify(let method, _, _, let params, let sync):
                if sync == .resyncRequired {
                    do {
                        let resync = try host.resyncStateAndConfig()
                        let rev = resync.configRev ?? host.hello.snapshot.configRev
                        _ = try host.publishConfigApplied(
                            serviceId: FrameController.canonicalServiceId,
                            rev: rev
                        )
                    } catch {
                        logError("resync_error", error)
                        _ = try? host.publishConfigApplyError(
                            serviceId: FrameController.canonicalServiceId,
                            attemptedRev: nil,
                            error: "\(error)"
                        )
                    }
                } else {
                    let configPayload: [String: JSONValue]?
                    if method == "config.changed" {
                        configPayload = params
                    } else if (method == "event.emit" || method == "events.emit"),
                              params["topic"]?.stringValue == "config.changed"
                    {
                        configPayload = params["payload"]?.objectValue
                    } else {
                        configPayload = nil
                    }
                    if let rev = configPayload?["config_rev"]?.uintValue {
                        _ = try? host.publishConfigApplied(
                            serviceId: FrameController.canonicalServiceId,
                            rev: rev
                        )
                    }
                }
                continue

            case .request(let id, let method, let params):
                let outcome = handleIncomingRequest(host: host, method: method, params: params)
                let isQuitRequest = Self.isQuitRequest(method: method, params: params)
                do {
                    switch outcome {
                    case .success(let payload):
                        // Publish updated StateTable before replying so CLI/MCP observers see consistent state.
                        if consumeStateDirty() {
                            try publishDirty(host)
                        }
                        try host.replyOk(id: id, result: payload)
                        if isQuitRequest {
                            requestStop()
                        }
                    case .failure(let err):
                        if consumeStateDirty() {
                            try publishDirty(host)
                        }
                        try host.replyErr(id: id, error: err)
                    }
                    handledRequests += 1
                } catch {
                    logError("reply_error", error)
                    disconnect(closing: host, error: error as? OwoCtlError)
                }
            }
        }

        return 0
    }

    private func connectAndRegister(
        cursor: SyncCursor,
        idempotency: IdempotencyTable
    ) throws -> OwoDaemonHost {
        let pid = UInt32(Darwin.getpid())
        let manifest = FrameController.abilityManifest()
        try manifest.validate()
        let host = try OwoDaemonHost.connect(
            path: socketPath,
            hello: HelloParams(
                role: .product,
                client: ClientIdentity(
                    serviceId: FrameController.canonicalServiceId,
                    version: FrameController.canonicalVersion,
                    pid: pid,
                    instanceId: "frame-\(pid)"
                ),
                capabilities: ["commands", "state"]
            ),
            register: RegisterParams(
                serviceId: FrameController.canonicalServiceId,
                version: FrameController.canonicalVersion,
                pid: pid,
                capabilities: ["commands", "state"],
                abilities: manifest
            ),
            cursor: cursor,
            idempotency: idempotency
        )
        do {
            for entry in try controller.allStatePublishes() {
                _ = try host.publishState(entry)
            }
            var appliedRev = host.hello.snapshot.configRev
            do {
                let sub = try host.subscribeEventsWithCursor(topics: ["config.changed"])
                if sub.resyncRequired {
                    let resync = try host.resyncStateAndConfig()
                    if let rev = resync.configRev {
                        appliedRev = max(appliedRev, rev)
                    }
                }
            } catch OwoCtlError.remoteError {
                // Minimal mock hubs without EventBus still accept state.publish.
            }
            _ = try host.publishConfigApplied(
                serviceId: FrameController.canonicalServiceId,
                rev: appliedRev
            )
            controller.permissions.resetAuthPermReportLatch()
            try refreshAuthServiceOnline(host)
            reportAuthPermIfNeeded(host)
            return host
        } catch {
            host.close()
            throw error
        }
    }

    /// Discovers whether `auth` is online. Isolated hubs that reject discover stay report-silent.
    private func refreshAuthServiceOnline(_ host: OwoDaemonHost) throws {
        do {
            let discovered = try host.discoverServices()
            let online = discovered.products.contains { $0.online && $0.serviceId == "auth" }
            lock.withLock { _authServiceOnline = online }
        } catch let err as OwoCtlError {
            switch err {
            case .remoteError, .invalidParams:
                lock.withLock { _authServiceOnline = false }
            default:
                throw err
            }
        }
    }

    /// Best-effort `auth.perm_report` after `service.discover` shows `auth` online.
    private func reportAuthPermIfNeeded(_ host: OwoDaemonHost) {
        guard lock.withLock({ _authServiceOnline }) else { return }
        guard let prepared = controller.permissions.prepareAuthPermReport() else { return }
        do {
            _ = try host.callServiceWithIdempotency(
                ServiceCallParams(
                    serviceId: AuthPermReport.serviceId,
                    action: AuthPermReport.action,
                    arguments: prepared.arguments,
                    timeoutMs: 2_000
                ),
                keyPrefix: "frame-perm"
            )
            controller.permissions.markAuthPermReported(prepared.token)
        } catch {
            logError("auth_perm_report_failed", error)
        }
    }

    private static func isQuitRequest(method: String, params: [String: JSONValue]) -> Bool {
        if method == "lifecycle.quit" {
            return true
        }
        if method == "service.call", params["action"]?.stringValue == "quit" {
            return true
        }
        return false
    }

    private func handleIncomingRequest(
        host: OwoDaemonHost,
        method: String,
        params: [String: JSONValue]
    ) -> Result<[String: JSONValue], ErrorObject> {
        if method == "service.call" {
            return host.dispatchServiceCall(params: params) { call in
                do {
                    guard call.serviceId == FrameController.canonicalServiceId else {
                        throw FrameError.invalidArguments("Unexpected target service_id '\(call.serviceId)'")
                    }
                    guard !call.action.isEmpty, !call.action.contains(".") else {
                        throw FrameError.invalidArguments("Invalid action '\(call.action)'")
                    }
                    return .success(try controller.handleServiceCall(action: call.action, arguments: call.arguments))
                } catch {
                    return .failure(Self.errorObject(for: error))
                }
            }
        }
        do {
            return .success(try controller.handleCommand(name: method, arguments: params))
        } catch {
            return .failure(Self.errorObject(for: error))
        }
    }

    public static func errorObject(for error: Error) -> ErrorObject {
        if let frameErr = error as? FrameError {
            return ErrorObject(code: frameErr.errorCode, message: frameErr.description)
        }
        if let ctlErr = error as? OwoCtlError {
            if case .remoteError(let obj) = ctlErr {
                return obj
            }
            return ErrorObject(code: ctlErr.errorCode, message: ctlErr.description)
        }
        return ErrorObject(code: .internalError, message: "\(error)")
    }

    // MARK: - CLI Diagnostic Helpers (`--doctor`, `--manifest`)

    public static func doctorReport(
        permissions: PermissionCoordinator,
        windowBackend: any FrameWindowBackend,
        socketPath: String?,
        verifySocket: (String) -> Bool = { (try? verifySocketFile($0)) != nil },
        redactPath: (String) -> String = { $0 }
    ) -> [String: JSONValue] {
        let snap = permissions.currentSnapshot()
        let axTrusted = snap.accessibilityGranted
        let srTrusted = permissions.isScreenRecordingTrusted()
        let socketReady = socketPath.map(verifySocket) ?? false
        let screenCount = (try? windowBackend.screens().count) ?? 0

        let status: String
        if !socketReady {
            status = "owod_unreachable"
        } else if !axTrusted {
            status = "accessibility_denied"
        } else {
            status = "ok"
        }

        var report: [String: JSONValue] = [
            "ok": .bool(status == "ok"),
            "status": .string(status),
            "service_id": .string(FrameController.canonicalServiceId),
            "version": .string(FrameController.canonicalVersion),
            "accessibility_trusted": .bool(axTrusted),
            "screen_recording_trusted": .bool(srTrusted),
            "screen_count": .int(Int64(screenCount)),
            "socket_path": socketPath.map { .string(redactPath($0)) } ?? .null,
            "socket_verified": .bool(socketReady),
        ]
        if let encodedPerms = try? encodeToJSONObject(snap) {
            report["permissions"] = .object(encodedPerms)
        }
        return report
    }

    public static func manifestPayload() throws -> [String: JSONValue] {
        let manifest = FrameController.abilityManifest()
        try manifest.validate()
        return [
            "service_id": .string(FrameController.canonicalServiceId),
            "version": .string(FrameController.canonicalVersion),
            "abilities": .object(try encodeToJSONObject(manifest)),
        ]
    }

    public static func printJSON(_ value: [String: JSONValue], toStderr: Bool = false) {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        guard let data = try? encoder.encode(JSONValue.object(value)),
              let line = String(data: data, encoding: .utf8)
        else {
            return
        }
        if toStderr {
            FileHandle.standardError.write(Data((line + "\n").utf8))
        } else {
            FileHandle.standardOutput.write(Data((line + "\n").utf8))
        }
    }
}
