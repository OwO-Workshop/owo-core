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

private let frameRoleClientPools = OwoSharedRoleClientPoolCache(
    version: FrameController.canonicalVersion,
    instancePrefix: "frame-ui"
)

/// Outbound pooled `role: .client` call helper so Menu Bar UI and Carbon Hotkeys route through `owod`
/// without blocking the inbound `role: .product` serve loop or dialing a fresh socket per click.
public func callFrameControl(
    _ call: ServiceCallParams,
    socketPath: String? = nil,
    timeoutMs: UInt64 = HANDSHAKE_TIMEOUT_MS
) throws -> [String: JSONValue] {
    let pool = try frameRoleClientPools.pool(for: socketPath)
    return try pool.callService(
        slot: "ui",
        call,
        idempotencyPrefix: "frame",
        timeoutMs: timeoutMs
    )
}

/// Routes human UI/Hotkey intents through `owod` when connected (Tier 5 Control parity)
/// and falls back to the local `FrameController` ONLY when standalone (disconnected from `owod`).
/// Never retries locally when a connected `owod` call fails, is rejected, or times out.
public final class FrameActionRouter: @unchecked Sendable {
    public typealias ControlCaller = @Sendable (ServiceCallParams) throws -> [String: JSONValue]

    private let lock = NSLock()
    private let controller: FrameController
    private let socketPath: String?
    private var _isConnectedToOwod: Bool
    private let controlCaller: ControlCaller

    public init(
        controller: FrameController,
        isConnectedToOwod: Bool = false,
        socketPath: String? = nil,
        controlCaller: ControlCaller? = nil
    ) {
        self.controller = controller
        self.socketPath = socketPath
        self._isConnectedToOwod = isConnectedToOwod
        self.controlCaller = controlCaller ?? { call in
            try callFrameControl(call, socketPath: socketPath)
        }
    }

    public var isConnectedToOwod: Bool {
        lock.withLock { _isConnectedToOwod }
    }

    public func setConnectedToOwod(_ connected: Bool) {
        let shouldInvalidate: Bool = lock.withLock {
            let was = _isConnectedToOwod
            _isConnectedToOwod = connected
            return was && !connected
        }
        if shouldInvalidate {
            frameRoleClientPools.invalidate(socketPath: socketPath, shutdownInFlight: false)
        }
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
        triggerPermissionPromptIfDenied: Bool = true,
        approvalToken: String? = nil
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
                    arguments: arguments,
                    approvalToken: approvalToken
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

private struct FrameDaemonClockAdapter: OwoDaemonClock {
    let clock: any FrameClock
    func nowMs() -> UInt64 { clock.nowMs() }
}

/// Product daemon session (`role: .product`) built on [`OwoDaemonLifecycle`] + [`OwoDaemonHost`],
/// owning `StateTable` publishing on the serve thread, `hub.draining`, sleep-wake recovery,
/// normalized `config.changed` resync, and deferred quit handling.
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
    private var _deferringQuitStop = false
    private var _isRunning = false
    private var _stateDirty = true
    private var _pendingLogs: [LogEmitParams] = []
    private var _authServiceOnline = false
    private var _lifecycle: UnixOwoDaemonLifecycle?
    private var _wakeSignalsReceived = 0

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

    /// Count of sleep-wake / reconnect wake triggers received by this session (used by diagnostics & tests).
    public var wakeSignalCount: Int {
        lock.withLock { _wakeSignalsReceived }
    }

    public func requestStop() {
        let lifecycle = lock.withLock { () -> UnixOwoDaemonLifecycle? in
            if _deferringQuitStop { return nil }
            _stopRequested = true
            return _lifecycle
        }
        lifecycle?.signalStop()
    }

    /// External sleep-wake trigger (wired from `OwoFrameApp`) accelerating disconnected backoff.
    public func signalWake() {
        let lifecycle = lock.withLock { () -> UnixOwoDaemonLifecycle? in
            _wakeSignalsReceived += 1
            return _lifecycle
        }
        lifecycle?.signalWake()
    }

    public func markStateDirty() {
        let lifecycle = lock.withLock { () -> UnixOwoDaemonLifecycle? in
            _stateDirty = true
            return _lifecycle
        }
        lifecycle?.signalWork()
    }

    /// Enqueues a structured `log.emit` frame for non-blocking emission on the daemon serve thread.
    /// Drops the oldest queued record if the ring exceeds `maxPendingLogs` so faults never grow memory unboundedly.
    public func enqueueLog(_ entry: LogEmitParams) {
        let lifecycle = lock.withLock { () -> UnixOwoDaemonLifecycle? in
            if _pendingLogs.count >= Self.maxPendingLogs {
                _pendingLogs.removeFirst()
            }
            _pendingLogs.append(entry)
            return _lifecycle
        }
        lifecycle?.signalWork()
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

    /// Runs the product daemon loop until `requestStop()`, `lifecycle.quit`, or fatal host-security halt.
    /// Connected and disconnected idle both park at 0 Hz on [`OwoDaemonLifecycle`]'s [`WakePipe`].
    @discardableResult
    public func run(
        pollIntervalMs: Int32 = 25,
        maxConnectedRequests: Int? = nil,
        onConnected: (@Sendable () -> Void)? = nil
    ) -> Int32 {
        // Connected idle parks at 0 Hz on OwoDaemonLifecycle; pollIntervalMs is retained for call-site compatibility.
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

        let lifecycle: UnixOwoDaemonLifecycle
        do {
            lifecycle = try UnixOwoDaemonLifecycle(
                seed: UInt64(Darwin.getpid()) ^ 0x4F46_524D,
                clock: FrameDaemonClockAdapter(clock: controller.clock)
            )
        } catch {
            logError("wake_pipe_failed", error)
            return 1
        }
        let alreadyStopped: Bool = lock.withLock {
            _lifecycle = lifecycle
            return _stopRequested
        }
        if alreadyStopped {
            lifecycle.signalStop()
        }
        defer {
            lock.withLock { _lifecycle = nil }
            lifecycle.stopDirectoryWatch()
            _ = lifecycle.disconnect()
            onConnectionChanged?(false)
        }

        lifecycle.startDirectoryWatch(
            socketPath: socketPath,
            factory: SocketDirectoryWatcher.factory(queueLabel: "dev.owo.frame.socket-dir-watcher")
        )

        var handledRequests = 0

        func disconnectHost(
            _ host: OwoDaemonHost,
            exitReason: String? = nil,
            error: Error? = nil
        ) {
            let disp = lifecycle.disconnect(host: host, exitReason: exitReason, error: error)
            onConnectionChanged?(false)
            if disp == .securityHalted, let error {
                logError("reconnect_security_halted", error)
            }
        }

        func publishDirty(_ host: OwoDaemonHost) throws {
            for entry in try controller.allStatePublishes() {
                _ = try host.publishState(entry)
            }
            reportAuthPermIfNeeded(host)
        }

        while !isStopRequested() && !lifecycle.isStopRequested {
            if let maxConnectedRequests, handledRequests >= maxConnectedRequests {
                break
            }

            if lifecycle.activeHost == nil {
                _ = lifecycle.consumeReconnectWakeAndClampDeadline()
                if lifecycle.isSecurityHalted {
                    if !standaloneFallback { return 1 }
                    do {
                        _ = try lifecycle.waitWhileDisconnected()
                    } catch {
                        if isStopRequested() || lifecycle.isStopRequested { break }
                        logError("wake_poll_error", error)
                        return 1
                    }
                    continue
                }
                if lifecycle.isReconnectDue(), let attempt = lifecycle.beginConnectAttempt() {
                    do {
                        let host = try connectAndRegister(
                            cursor: attempt.cursor,
                            idempotency: attempt.idempotency
                        )
                        lifecycle.adoptConnectedHost(host)
                        _ = consumeStateDirty()
                        onConnectionChanged?(true)
                        onConnected?()
                        continue
                    } catch {
                        let disp = lifecycle.recordConnectFailure(error)
                        switch disp {
                        case .securityHalted:
                            logError("reconnect_security_halted", error)
                            if !standaloneFallback { return 1 }
                        case .conflictExit:
                            logError("connect_conflict", error)
                            return 0
                        case .retry, .quit:
                            if !standaloneFallback {
                                logError("connect_failed", error)
                                return 1
                            }
                        }
                    }
                }
                do {
                    _ = try lifecycle.waitWhileDisconnected()
                } catch {
                    if isStopRequested() || lifecycle.isStopRequested { break }
                    logError("wake_poll_error", error)
                    return 1
                }
                continue
            }

            guard let host = lifecycle.activeHost else { continue }

            // Publish dirty StateTable entries strictly on the serve thread.
            if consumeStateDirty() {
                do {
                    try publishDirty(host)
                } catch OwoCtlError.remoteError(let errObj) {
                    logError("state_publish_error", OwoCtlError.remoteError(errObj))
                } catch {
                    markStateDirty()
                    logError("state_publish_transport_error", error)
                    disconnectHost(host, error: error)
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
                    disconnectHost(host, error: error)
                    continue
                }
            }

            let maybeEvent: OwoDaemonHostEvent?
            do {
                maybeEvent = try lifecycle.waitForEvent(timeoutMs: -1)
            } catch {
                logError("transport_closed", error)
                disconnectHost(host, error: error)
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
                }
                disconnectHost(host, exitReason: reason)

            case .notify(let method, _, _, let params, let sync):
                do {
                    _ = try host.processConfigNotification(
                        serviceId: FrameController.canonicalServiceId,
                        method: method,
                        params: params,
                        sync: sync,
                        isRelevantKey: { _ in false },
                        onReload: { _ in
                            let resync = try host.resyncStateAndConfig()
                            return resync.configRev ?? host.hello.snapshot.configRev
                        },
                        onReloadError: { _, error in
                            self.logError("resync_error", error)
                        }
                    )
                } catch {
                    logError("config_notify_transport_error", error)
                    disconnectHost(host, error: error)
                }
                continue

            case .request(let id, let method, let params):
                do {
                    let didQuit = try lifecycle.replyWithDeferredQuit(
                        host: host,
                        id: id,
                        method: method,
                        params: params,
                        dispatch: { method, params in
                            // Defer `requestStop()` invoked by controller quit handler until after `replyOk` flushes.
                            self.lock.withLock { self._deferringQuitStop = true }
                            defer { self.lock.withLock { self._deferringQuitStop = false } }
                            return self.handleIncomingRequest(host: host, method: method, params: params)
                        },
                        beforeReply: { _, _ in
                            // Publish updated StateTable before replying so CLI/MCP observers see consistent state.
                            if self.consumeStateDirty() {
                                try publishDirty(host)
                            }
                        },
                        onQuit: {
                            self.requestStop()
                        }
                    )
                    handledRequests += 1
                    if didQuit {
                        break
                    }
                } catch {
                    logError("reply_error", error)
                    disconnectHost(host, error: error)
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

    private func handleIncomingRequest(
        host: OwoDaemonHost,
        method: String,
        params: [String: JSONValue]
    ) -> (outcome: Result<[String: JSONValue], ErrorObject>, executed: Bool) {
        if method == "service.call" {
            var executed = false
            let outcome = host.dispatchServiceCall(params: params) { call in
                executed = true
                do {
                    guard call.serviceId == FrameController.canonicalServiceId else {
                        throw FrameError.invalidArguments("Unexpected target service_id '\(call.serviceId)'")
                    }
                    return .success(try controller.handleServiceCall(action: call.action, arguments: call.arguments))
                } catch {
                    return .failure(Self.errorObject(for: error))
                }
            }
            return (outcome, executed)
        }
        do {
            return (.success(try controller.handleCommand(name: method, arguments: params)), true)
        } catch {
            return (.failure(Self.errorObject(for: error)), true)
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
