import Darwin
import Foundation
import OwoCtlSwift
import OwoKit

@_silgen_name("flock")
private func framePosixFlock(_ fd: Int32, _ operation: Int32) -> Int32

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

// MARK: - Single-Instance 0600 Flock Guard

public enum FrameInstanceLockError: Error, Sendable, Equatable, CustomStringConvertible {
    case alreadyRunning(pid: Int32?, lockPath: String)
    case ioError(context: String, code: Int32, path: String)

    public var description: String {
        switch self {
        case .alreadyRunning(let pid, let path):
            if let pid {
                return "Another OwO Frame instance (pid \(pid)) already holds \(path)."
            }
            return "Another OwO Frame instance already holds \(path)."
        case .ioError(let context, let code, let path):
            return "Instance lock failed in \(context) at '\(path)': errno=\(code) (\(String(cString: Darwin.strerror(code))))"
        }
    }
}

/// Exclusive non-blocking POSIX `flock(2)` guard at `~/.owo/products/frame/frame.lock` (`0700` dir / `0600` file).
public final class FrameInstanceLock: @unchecked Sendable {
    private let lock = NSLock()
    private var fd: Int32
    public let lockURL: URL

    public static func defaultProductDir(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        let owoHome: URL
        if let raw = environment["OWO_HOME"], !raw.isEmpty {
            owoHome = URL(fileURLWithPath: raw, isDirectory: true)
        } else if let home = environment["HOME"], !home.isEmpty {
            owoHome = URL(fileURLWithPath: home, isDirectory: true)
                .appendingPathComponent(".owo", isDirectory: true)
        } else {
            owoHome = FileManager.default.homeDirectoryForCurrentUser
                .appendingPathComponent(".owo", isDirectory: true)
        }
        return owoHome
            .appendingPathComponent("products", isDirectory: true)
            .appendingPathComponent("frame", isDirectory: true)
    }

    public static func defaultLockURL(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        defaultProductDir(environment: environment)
            .appendingPathComponent("frame.lock", isDirectory: false)
    }

    public static func acquire(
        at lockURL: URL = defaultLockURL(),
        pid: Int32 = ProcessInfo.processInfo.processIdentifier
    ) throws -> FrameInstanceLock {
        let parentDir = lockURL.deletingLastPathComponent().path
        try ensureSocketDir(parentDir)

        let opened = Darwin.open(lockURL.path, O_CREAT | O_RDWR | O_NOFOLLOW | O_CLOEXEC, mode_t(0o600))
        guard opened >= 0 else {
            let code = errno
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(lockURL.path)
            }
            throw FrameInstanceLockError.ioError(context: "open", code: code, path: lockURL.path)
        }

        var st = Darwin.stat()
        guard Darwin.fstat(opened, &st) == 0 else {
            let code = errno
            _ = Darwin.close(opened)
            throw FrameInstanceLockError.ioError(context: "fstat", code: code, path: lockURL.path)
        }
        guard (st.st_mode & S_IFMT) == S_IFREG else {
            _ = Darwin.close(opened)
            throw FrameInstanceLockError.ioError(context: "fstat(non-regular)", code: EINVAL, path: lockURL.path)
        }
        let expectedUid = Darwin.geteuid()
        guard st.st_uid == expectedUid else {
            _ = Darwin.close(opened)
            throw OwoCtlError.insecurePermissions(
                path: lockURL.path,
                mode: UInt32(st.st_mode & 0o777),
                uid: st.st_uid,
                expectedUid: expectedUid,
                reason: "lock file owner uid \(st.st_uid) does not match current uid \(expectedUid)"
            )
        }
        guard Darwin.fchmod(opened, mode_t(0o600)) == 0 else {
            let code = errno
            _ = Darwin.close(opened)
            throw FrameInstanceLockError.ioError(context: "fchmod", code: code, path: lockURL.path)
        }
        if framePosixFlock(opened, LOCK_EX | LOCK_NB) != 0 {
            let code = errno
            let existingPid = Self.readPid(fd: opened)
            _ = Darwin.close(opened)
            if code == EWOULDBLOCK || code == EAGAIN {
                throw FrameInstanceLockError.alreadyRunning(pid: existingPid, lockPath: lockURL.path)
            }
            throw FrameInstanceLockError.ioError(context: "flock", code: code, path: lockURL.path)
        }

        _ = Darwin.ftruncate(opened, 0)
        _ = Darwin.lseek(opened, 0, SEEK_SET)
        let pidBytes = Array("\(pid)\n".utf8)
        _ = pidBytes.withUnsafeBytes { raw in
            Darwin.write(opened, raw.baseAddress, raw.count)
        }
        return FrameInstanceLock(fd: opened, lockURL: lockURL)
    }

    private static func readPid(fd: Int32) -> Int32? {
        _ = Darwin.lseek(fd, 0, SEEK_SET)
        var buf = [UInt8](repeating: 0, count: 64)
        let n = Darwin.read(fd, &buf, buf.count)
        guard n > 0 else { return nil }
        let text = String(bytes: buf[0..<n], encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let text, let parsed = Int32(text), parsed > 0 else { return nil }
        return parsed
    }

    private init(fd: Int32, lockURL: URL) {
        self.fd = fd
        self.lockURL = lockURL
    }

    public func release() {
        let fdToClose: Int32 = lock.withLock {
            let current = fd
            fd = -1
            return current
        }
        if fdToClose >= 0 {
            _ = framePosixFlock(fdToClose, LOCK_UN)
            _ = Darwin.close(fdToClose)
        }
    }

    deinit {
        release()
    }
}

// MARK: - kqueue Socket Directory Watcher

/// Watches the parent directory of `owod.sock` (or nearest existing ancestor) using `O_EVTONLY`
/// `DispatchSourceFileSystemObject` so `ReconnectMachine.onDirEvent()` wakes immediately when `owod` starts.
public final class SocketDirectoryWatcher: @unchecked Sendable {
    private let lock = NSLock()
    private let queue = DispatchQueue(label: "dev.owo.frame.socket-dir-watcher")
    private let targetDirPath: String
    private let onDirEvent: @Sendable () -> Void
    private var watchedPath: String?
    private var source: DispatchSourceFileSystemObject?
    private var stopped = false

    public init(socketPath: String, onDirEvent: @escaping @Sendable () -> Void) {
        self.targetDirPath = URL(fileURLWithPath: socketPath)
            .deletingLastPathComponent()
            .standardizedFileURL
            .path
        self.onDirEvent = onDirEvent
    }

    deinit {
        stop()
    }

    public func start() {
        lock.withLock {
            guard !stopped else { return }
            installWatchLocked(forceReopen: false)
        }
    }

    public func stop() {
        let src: DispatchSourceFileSystemObject? = lock.withLock {
            stopped = true
            let current = source
            source = nil
            watchedPath = nil
            return current
        }
        src?.cancel()
    }

    private func openWatchableDirectory() -> (path: String, fd: Int32)? {
        var current = URL(fileURLWithPath: targetDirPath, isDirectory: true).standardizedFileURL
        for _ in 0..<16 {
            let fd = Darwin.open(current.path, O_EVTONLY | O_CLOEXEC)
            if fd >= 0 {
                var st = stat()
                if Darwin.fstat(fd, &st) == 0, (st.st_mode & S_IFMT) == S_IFDIR {
                    return (current.path, fd)
                }
                _ = Darwin.close(fd)
            }
            let parent = current.deletingLastPathComponent()
            if parent.path == current.path {
                break
            }
            current = parent
        }
        return nil
    }

    private func installWatchLocked(forceReopen: Bool) {
        guard !stopped else { return }
        if !forceReopen, watchedPath == targetDirPath, source != nil {
            return
        }
        guard let opened = openWatchableDirectory() else { return }
        if !forceReopen, watchedPath == opened.path, source != nil {
            _ = Darwin.close(opened.fd)
            return
        }

        let oldSource = source
        let fd = opened.fd
        let path = opened.path
        let src = DispatchSource.makeFileSystemObjectSource(
            fileDescriptor: fd,
            eventMask: [.write, .rename, .link, .delete],
            queue: queue
        )
        src.setEventHandler { [weak self] in
            guard let self else { return }
            let eventData = src.data
            self.onDirEvent()
            self.lock.withLock {
                guard !self.stopped, self.source === src else { return }
                let mustReopen = eventData.contains(.rename) || eventData.contains(.delete)
                let needsUpgrade = self.watchedPath != self.targetDirPath
                if mustReopen || needsUpgrade {
                    self.installWatchLocked(forceReopen: mustReopen)
                }
            }
        }
        src.setCancelHandler {
            _ = Darwin.close(fd)
        }
        self.source = src
        self.watchedPath = path
        src.resume()
        oldSource?.cancel()

        if path != targetDirPath, Darwin.access(targetDirPath, F_OK) == 0 {
            installWatchLocked(forceReopen: false)
        }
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
    return try client.callService(call)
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
                )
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
        lock.withLock { _stopRequested = true }
    }

    public func markStateDirty() {
        lock.withLock { _stateDirty = true }
    }

    /// Enqueues a structured `log.emit` frame for non-blocking emission on the daemon serve thread.
    /// Drops the oldest queued record if the ring exceeds `maxPendingLogs` so faults never grow memory unboundedly.
    public func enqueueLog(_ entry: LogEmitParams) {
        lock.withLock {
            if _pendingLogs.count >= Self.maxPendingLogs {
                _pendingLogs.removeFirst()
            }
            _pendingLogs.append(entry)
        }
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
        lock.withLock { _dirEventPending = true }
    }

    private func consumeDirEvent() -> Bool {
        lock.withLock {
            let was = _dirEventPending
            _dirEventPending = false
            return was
        }
    }

    /// Runs the product daemon loop until `requestStop()`, `lifecycle.quit`, or fatal host-security halt.
    @discardableResult
    public func run(
        pollIntervalMs: Int32 = 25,
        maxConnectedRequests: Int? = nil,
        onConnected: (@Sendable () -> Void)? = nil
    ) -> Int32 {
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

        let dirWatcher = SocketDirectoryWatcher(socketPath: socketPath) { [weak self] in
            self?.markDirEvent()
        }
        dirWatcher.start()
        defer { dirWatcher.stop() }

        var reconnectMachine = ReconnectMachine(
            seed: UInt64(Darwin.getpid()) ^ 0x4F46_524D
        )
        var activeClient: OwoCtlClient<UnixSocketStream>?
        var nextReconnectAtMs: UInt64 = 0
        var handledRequests = 0

        defer {
            activeClient?.close()
            onConnectionChanged?(false)
        }

        func disconnect(closing client: OwoCtlClient<UnixSocketStream>, error: OwoCtlError? = nil) {
            client.close()
            activeClient = nil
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

        while !isStopRequested() {
            if let maxConnectedRequests, handledRequests >= maxConnectedRequests {
                break
            }

            // Reconnect if not currently connected.
            if activeClient == nil {
                if consumeDirEvent(), !reconnectMachine.isSecurityHalted {
                    reconnectMachine.onDirEvent()
                    if let jitterMs = reconnectMachine.nextWakeJitterMs() {
                        nextReconnectAtMs = min(nextReconnectAtMs, controller.clock.nowMs() &+ jitterMs)
                    }
                }
                if reconnectMachine.isSecurityHalted {
                    if !standaloneFallback { return 1 }
                    usleep(useconds_t(max(10, pollIntervalMs)) * 1_000)
                    continue
                }
                if controller.clock.nowMs() >= nextReconnectAtMs {
                    reconnectMachine.onConnectStart()
                    do {
                        let client = try connectAndRegister()
                        reconnectMachine.onHandshakeComplete()
                        activeClient = client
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
                usleep(useconds_t(max(10, pollIntervalMs)) * 1_000)
                continue
            }

            guard let client = activeClient else { continue }

            // Publish dirty StateTable entries strictly on the serve thread.
            if consumeStateDirty() {
                do {
                    for entry in try controller.allStatePublishes() {
                        _ = try client.publishState(entry)
                    }
                    reportAuthPermIfNeeded(client)
                } catch OwoCtlError.remoteError(let errObj) {
                    logError("state_publish_error", OwoCtlError.remoteError(errObj))
                } catch {
                    markStateDirty()
                    logError("state_publish_transport_error", error)
                    disconnect(closing: client, error: error as? OwoCtlError)
                    continue
                }
            }

            // Flush any queued structured log.emit frames non-blockingly on the serve thread.
            let queuedLogs = drainPendingLogs()
            if !queuedLogs.isEmpty {
                do {
                    for entry in queuedLogs {
                        try client.emitLog(entry)
                    }
                } catch {
                    logError("log_emit_transport_error", error)
                    disconnect(closing: client, error: error as? OwoCtlError)
                    continue
                }
            }

            let maybeFrame: WireFrame?
            do {
                maybeFrame = try client.waitForNextFrame(timeoutMs: pollIntervalMs)
            } catch {
                logError("transport_closed", error)
                disconnect(closing: client, error: error as? OwoCtlError)
                continue
            }

            guard let frame = maybeFrame else { continue }

            switch frame {
            case .inband:
                continue

            case .control(.ping(let tsMs)):
                do {
                    try client.sendEnvelope(.pong(tsMs: tsMs))
                } catch {
                    logError("pong_error", error)
                    disconnect(closing: client, error: error as? OwoCtlError)
                }

            case .control(.notify(let method, _, _, _)):
                if method == "lifecycle.quit" {
                    _ = try? controller.handleCommand(name: "lifecycle.quit", arguments: [:])
                    requestStop()
                } else if method == "hub.draining" {
                    disconnect(closing: client, error: nil)
                }

            case .control(.req(let id, let method, let params)):
                let outcome = handleIncomingRequest(method: method, params: params)
                let isQuitRequest = Self.isQuitRequest(method: method, params: params)
                do {
                    switch outcome {
                    case .success(let payload):
                        // Publish updated StateTable before replying so CLI/MCP observers see consistent state.
                        if consumeStateDirty() {
                            for entry in try controller.allStatePublishes() {
                                _ = try client.publishState(entry)
                            }
                            reportAuthPermIfNeeded(client)
                        }
                        try client.sendEnvelope(.resOk(id: id, result: payload))
                        if isQuitRequest {
                            requestStop()
                        }
                    case .failure(let err):
                        if consumeStateDirty() {
                            for entry in try controller.allStatePublishes() {
                                _ = try client.publishState(entry)
                            }
                            reportAuthPermIfNeeded(client)
                        }
                        try client.sendEnvelope(.resErr(id: id, error: Self.errorObject(for: err)))
                    }
                    handledRequests += 1
                } catch {
                    logError("reply_error", error)
                    disconnect(closing: client, error: error as? OwoCtlError)
                }

            case .control(.resOk), .control(.resErr), .control(.pong):
                continue
            }
        }

        return 0
    }

    private func connectAndRegister() throws -> OwoCtlClient<UnixSocketStream> {
        let client = try OwoCtlClient.connect(path: socketPath)
        do {
            let pid = UInt32(Darwin.getpid())
            _ = try client.handshake(HelloParams(
                role: .product,
                client: ClientIdentity(
                    serviceId: FrameController.canonicalServiceId,
                    version: FrameController.canonicalVersion,
                    pid: pid,
                    instanceId: "frame-\(pid)"
                ),
                capabilities: ["commands", "state"]
            ))
            let manifest = FrameController.abilityManifest()
            try manifest.validate()
            _ = try client.register(RegisterParams(
                serviceId: FrameController.canonicalServiceId,
                version: FrameController.canonicalVersion,
                pid: pid,
                capabilities: ["commands", "state"],
                abilities: manifest
            ))
            for entry in try controller.allStatePublishes() {
                _ = try client.publishState(entry)
            }
            controller.permissions.resetAuthPermReportLatch()
            try refreshAuthServiceOnline(client)
            reportAuthPermIfNeeded(client)
            return client
        } catch {
            client.close()
            throw error
        }
    }

    /// Discovers whether `auth` is online. Isolated hubs that reject discover stay report-silent.
    private func refreshAuthServiceOnline(_ client: OwoCtlClient<UnixSocketStream>) throws {
        do {
            let discovered = try client.discoverServices()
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
    private func reportAuthPermIfNeeded(_ client: OwoCtlClient<UnixSocketStream>) {
        guard lock.withLock({ _authServiceOnline }) else { return }
        guard let prepared = controller.permissions.prepareAuthPermReport() else { return }
        do {
            _ = try client.callService(ServiceCallParams(
                serviceId: AuthPermReport.serviceId,
                action: AuthPermReport.action,
                arguments: prepared.arguments,
                timeoutMs: 2_000
            ))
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
        method: String,
        params: [String: JSONValue]
    ) -> Result<[String: JSONValue], Error> {
        do {
            if method == "service.call" {
                // owod pushes our service_id onto call_stack before forwarding; skip outbound cycle-check validation.
                let call = try decodeFromJSONObject(ServiceCallParams.self, from: params)
                guard call.serviceId == FrameController.canonicalServiceId else {
                    throw FrameError.invalidArguments("Unexpected target service_id '\(call.serviceId)'")
                }
                guard !call.action.isEmpty, !call.action.contains(".") else {
                    throw FrameError.invalidArguments("Invalid action '\(call.action)'")
                }
                return .success(try controller.handleServiceCall(action: call.action, arguments: call.arguments))
            }
            return .success(try controller.handleCommand(name: method, arguments: params))
        } catch {
            return .failure(error)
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
