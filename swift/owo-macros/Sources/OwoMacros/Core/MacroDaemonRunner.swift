import AppKit
import CoreFoundation
import Darwin
import Foundation
import OwoCtlSwift
import OwoKit

/// Parse errors raised by `MacrosCLIOptions.parse(_:)`.
public enum MacrosCLIParseError: Error, Sendable, Equatable, CustomStringConvertible {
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

/// Parsed CLI mode for `owo-macrosd` supporting `.app/Contents/MacOS/` auto-`--window`
/// and macOS LaunchServices `-psn_*` filtering while staying 100% backwards-compatible.
public enum MacrosCLIOptions: Sendable, Equatable {
    case help
    case validateManifest(path: String)
    case doctor
    case selfCheck
    case manifest
    case headless(socketArg: String?, once: Bool)
    case window(socketArg: String?)

    public static func parse(_ arguments: [String]) throws -> MacrosCLIOptions {
        let executablePath = arguments.first ?? ""
        let launchedFromAppBundle = executablePath.contains(".app/Contents/MacOS/")
        let args = arguments.dropFirst().filter { !$0.hasPrefix("-psn_") }

        if args.contains("--help") || args.contains("-h") {
            return .help
        }

        if let idx = args.firstIndex(of: "--validate-manifest") {
            guard idx + 1 < args.count else {
                throw MacrosCLIParseError.missingValue("--validate-manifest")
            }
            return .validateManifest(path: args[idx + 1])
        }
        if args.contains("--doctor") {
            return .doctor
        }
        if args.contains("--self-check") {
            return .selfCheck
        }
        if args.contains("--manifest") {
            return .manifest
        }

        var socketArg: String?
        var explicitWindow = false
        var explicitHeadless = false
        var once = false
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
            case "--once":
                once = true
                i += 1
            case "--socket":
                guard i + 1 < args.count else {
                    throw MacrosCLIParseError.missingValue("--socket")
                }
                socketArg = args[i + 1]
                i += 2
            default:
                unknown.append(arg)
                i += 1
            }
        }

        if !unknown.isEmpty {
            throw MacrosCLIParseError.unknownArguments(unknown)
        }

        if explicitWindow {
            return .window(socketArg: socketArg)
        }
        if explicitHeadless || once {
            return .headless(socketArg: socketArg, once: once)
        }
        if launchedFromAppBundle {
            return .window(socketArg: socketArg)
        }
        if let socketArg {
            return .headless(socketArg: socketArg, once: false)
        }
        return .help
    }
}

private let macrosRoleClientPools = OwoSharedRoleClientPoolCache(
    version: "2.0.0",
    instancePrefix: "macros-studio"
)

/// Routes UI `service.call` mutations over a persistent pooled `role=client` connection so the
/// product daemon stays free to handle forwarded requests without dialing a fresh socket per click.
public func callMacrosControl(_ call: ServiceCallParams, socketPath: String? = nil) async throws -> [String: JSONValue] {
    try await Task.detached(priority: .userInitiated) {
        let pool = try macrosRoleClientPools.pool(for: socketPath)
        return try pool.callService(slot: "ui", call, idempotencyPrefix: "macros-ui")
    }.value
}

/// Sends a single `config.set` mutation over a persistent pooled `role=client` connection so
/// the daemon receives `config.changed` and applies the authoritative revision asynchronously.
public func callMacrosConfigSet(
    key: String,
    value: JSONValue,
    expectedRev: UInt64? = nil,
    socketPath: String? = nil
) async throws -> [String: JSONValue] {
    try await Task.detached(priority: .userInitiated) {
        let pool = try macrosRoleClientPools.pool(for: socketPath)
        return try pool.setConfig(
            slot: "config",
            entries: [ConfigSetEntry(key: key, value: value)],
            expectedRev: expectedRev,
            includeClientId: true
        )
    }.value
}

/// Dumb `USER_INTERACTIVE` `CFRunLoop` host. TCC policy lives in `MacroPermissionRuntime`.
final class DaemonInputLoop: MacroInputArmingPort, @unchecked Sendable {
    typealias ErrorLogger = @Sendable (String, Error, [String: JSONValue]) -> Void
    typealias ArmingPass = @Sendable () -> Void
    static let accessibilityNotificationName = MacroPermissionRuntime.accessibilityNotificationName

    private final class State: @unchecked Sendable {
        let lock = NSLock()
        let startedSem = DispatchSemaphore(value: 0)
        let exitedSem = DispatchSemaphore(value: 0)
        let hotkeySource: GlobalHotkeySource
        let hidSource: HidKeypadSource?
        let rearmIntervalSec: TimeInterval
        let onEvent: @Sendable (UnifiedInputEvent) -> Void
        let onDevicesChanged: @Sendable ([HidDeviceInfo]) -> Void
        let onError: ErrorLogger
        var armingPass: ArmingPass?
        var runLoop: CFRunLoop?
        var unarmedTimer: CFRunLoopTimer?
        var threadStarted = false
        var stopped = false
        var hotkeyArmed = false
        var hidArmed = false
        var lastHotkeyErrorEvent: String?
        var lastHidErrorEvent: String?

        init(
            hotkeySource: GlobalHotkeySource,
            hidSource: HidKeypadSource?,
            rearmIntervalSec: TimeInterval,
            onEvent: @escaping @Sendable (UnifiedInputEvent) -> Void,
            onDevicesChanged: @escaping @Sendable ([HidDeviceInfo]) -> Void,
            onError: @escaping ErrorLogger
        ) {
            self.hotkeySource = hotkeySource
            self.hidSource = hidSource
            self.rearmIntervalSec = rearmIntervalSec
            self.onEvent = onEvent
            self.onDevicesChanged = onDevicesChanged
            self.onError = onError
        }
    }

    private let state: State

    init(
        hotkeySource: GlobalHotkeySource,
        hidSource: HidKeypadSource?,
        rearmIntervalSec: TimeInterval = 1.0,
        onEvent: @escaping @Sendable (UnifiedInputEvent) -> Void,
        onDevicesChanged: @escaping @Sendable ([HidDeviceInfo]) -> Void,
        onError: @escaping ErrorLogger
    ) {
        self.state = State(
            hotkeySource: hotkeySource,
            hidSource: hidSource,
            rearmIntervalSec: max(0.01, rearmIntervalSec),
            onEvent: onEvent,
            onDevicesChanged: onDevicesChanged,
            onError: onError
        )
    }

    deinit { stop() }

    var isRunning: Bool {
        state.lock.lock()
        defer { state.lock.unlock() }
        return state.runLoop != nil && !state.stopped
    }

    var isUnarmedTimerActive: Bool {
        state.lock.lock()
        defer { state.lock.unlock() }
        return state.unarmedTimer != nil
    }

    var isHotkeyArmed: Bool {
        state.lock.lock()
        defer { state.lock.unlock() }
        return state.hotkeyArmed
    }

    var isHidArmed: Bool {
        state.lock.lock()
        defer { state.lock.unlock() }
        return state.hidArmed
    }

    var armingState: (hotkeyArmed: Bool, hidArmed: Bool) {
        (isHotkeyArmed, isHidArmed)
    }

    func setArmingPass(_ pass: ArmingPass?) {
        state.lock.lock()
        state.armingPass = pass
        state.lock.unlock()
    }

    func scheduleArmingPass(_ pass: @escaping @Sendable () -> Void) {
        state.lock.lock()
        let rl = state.runLoop
        let isStopped = state.stopped
        state.lock.unlock()
        guard let rl, !isStopped else {
            pass()
            return
        }
        CFRunLoopPerformBlock(rl, CFRunLoopMode.commonModes.rawValue) {
            pass()
        }
        CFRunLoopWakeUp(rl)
    }

    func start() {
        state.lock.lock()
        if state.threadStarted || state.stopped {
            state.lock.unlock()
            return
        }
        state.threadStarted = true
        state.lock.unlock()

        let shared = state
        let thread = Thread {
            Self.runWorker(state: shared)
        }
        thread.name = "owo-macros.input-runloop"
        thread.qualityOfService = .userInteractive
        thread.start()
        shared.startedSem.wait()
    }

    func rearmNow() {
        state.lock.lock()
        let rl = state.runLoop
        let isStopped = state.stopped
        state.lock.unlock()
        guard let rl, !isStopped else { return }
        let shared = state
        CFRunLoopPerformBlock(rl, CFRunLoopMode.commonModes.rawValue) {
            shared.armingPass?()
        }
        CFRunLoopWakeUp(rl)
    }

    func stop() {
        state.lock.lock()
        if state.stopped {
            state.lock.unlock()
            return
        }
        state.stopped = true
        let shouldWait = state.threadStarted
        let rl = state.runLoop
        state.lock.unlock()

        if let rl {
            CFRunLoopStop(rl)
            CFRunLoopWakeUp(rl)
        }
        if shouldWait {
            state.exitedSem.wait()
        } else {
            state.hotkeySource.stop()
            state.hidSource?.stop()
        }
    }

    func armHotkey() throws {
        try runOnLoopAndWait {
            do {
                try self.state.hotkeySource.start(handler: self.state.onEvent)
                self.state.lock.lock()
                self.state.hotkeyArmed = true
                self.state.lastHotkeyErrorEvent = nil
                self.state.lock.unlock()
            } catch {
                let event: String
                if let hotkeyError = error as? GlobalHotkeyError,
                    case .accessibilityPermissionDenied = hotkeyError
                {
                    event = "accessibility_denied"
                } else {
                    event = "event_tap_failed"
                }
                self.state.lock.lock()
                let shouldLog = self.state.lastHotkeyErrorEvent != event
                self.state.lastHotkeyErrorEvent = event
                self.state.hotkeyArmed = false
                self.state.lock.unlock()
                if shouldLog {
                    self.state.onError(event, error, [:])
                }
                throw error
            }
        }
    }

    func disarmHotkey() {
        runOnLoopAndWaitNoThrow {
            self.state.hotkeySource.stop()
            self.state.lock.lock()
            self.state.hotkeyArmed = false
            self.state.lock.unlock()
        }
    }

    func armHid() throws {
        guard let hidSource = state.hidSource else { return }
        try runOnLoopAndWait {
            do {
                try hidSource.start(onEvent: self.state.onEvent, onDevicesChanged: self.state.onDevicesChanged)
                self.state.lock.lock()
                self.state.hidArmed = true
                self.state.lastHidErrorEvent = nil
                self.state.lock.unlock()
            } catch {
                let event: String
                if let hidError = error as? HidKeypadError,
                    case .inputMonitoringPermissionDenied = hidError
                {
                    event = "input_monitoring_denied"
                } else {
                    event = "hid_open_failed"
                }
                self.state.lock.lock()
                let shouldLog = self.state.lastHidErrorEvent != event
                self.state.lastHidErrorEvent = event
                self.state.hidArmed = false
                self.state.lock.unlock()
                if shouldLog {
                    self.state.onError(event, error, [:])
                }
                throw error
            }
        }
    }

    func disarmHid() {
        runOnLoopAndWaitNoThrow {
            self.state.hidSource?.stop()
            self.state.lock.lock()
            self.state.hidArmed = false
            self.state.lock.unlock()
        }
    }

    func setUnarmedTimerEnabled(_ enabled: Bool) {
        runOnLoopAndWaitNoThrow {
            self.state.lock.lock()
            let rl = self.state.runLoop
            if !enabled {
                if let timer = self.state.unarmedTimer {
                    CFRunLoopTimerInvalidate(timer)
                    self.state.unarmedTimer = nil
                }
                self.state.lock.unlock()
                return
            }
            if self.state.unarmedTimer == nil, let rl, !self.state.stopped {
                let interval = self.state.rearmIntervalSec
                let shared = self.state
                let timer = CFRunLoopTimerCreateWithHandler(
                    kCFAllocatorDefault,
                    CFAbsoluteTimeGetCurrent() + interval,
                    interval,
                    0,
                    0
                ) { _ in
                    shared.armingPass?()
                }
                if let timer {
                    CFRunLoopAddTimer(rl, timer, .commonModes)
                    self.state.unarmedTimer = timer
                }
            }
            self.state.lock.unlock()
        }
    }

    private func runOnLoopAndWait(_ body: @escaping () throws -> Void) throws {
        if isOnInputLoop() {
            try body()
            return
        }
        state.lock.lock()
        let rl = state.runLoop
        let stopped = state.stopped
        state.lock.unlock()
        guard let rl, !stopped else {
            try body()
            return
        }
        final class Box: @unchecked Sendable {
            var error: Error?
        }
        let box = Box()
        let sem = DispatchSemaphore(value: 0)
        CFRunLoopPerformBlock(rl, CFRunLoopMode.commonModes.rawValue) {
            do { try body() } catch { box.error = error }
            sem.signal()
        }
        CFRunLoopWakeUp(rl)
        sem.wait()
        if let error = box.error { throw error }
    }

    private func runOnLoopAndWaitNoThrow(_ body: @escaping () -> Void) {
        do {
            try runOnLoopAndWait { body() }
        } catch {
            state.onError("input_loop_command_error", error, [:])
        }
    }

    private func isOnInputLoop() -> Bool {
        state.lock.lock()
        let rl = state.runLoop
        state.lock.unlock()
        guard let rl else { return false }
        return CFRunLoopGetCurrent() == rl
    }

    private static func runWorker(state: State) {
        let qosRc = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0)
        if qosRc != 0 {
            state.onError(
                "input_qos_error",
                OwoCtlError.ioError(
                    context: "pthread_set_qos_class_self_np",
                    code: qosRc,
                    message: String(cString: Darwin.strerror(qosRc))
                ),
                [:]
            )
        }
        var signaledStart = false
        func signalStartOnce() {
            if !signaledStart {
                signaledStart = true
                state.startedSem.signal()
            }
        }

        defer {
            state.lock.lock()
            let timer = state.unarmedTimer
            state.unarmedTimer = nil
            state.runLoop = nil
            state.lock.unlock()
            if let timer {
                CFRunLoopTimerInvalidate(timer)
            }
            state.hotkeySource.stop()
            state.hidSource?.stop()
            signalStartOnce()
            state.exitedSem.signal()
        }

        guard let rl = CFRunLoopGetCurrent() else {
            state.onError("event_tap_failed", GlobalHotkeyError.eventTapCreationFailed, [:])
            return
        }

        var timerContext = CFRunLoopTimerContext()
        let keepAlive = CFRunLoopTimerCreate(
            kCFAllocatorDefault,
            CFAbsoluteTimeGetCurrent() + 86_400 * 365,
            86_400 * 365,
            0,
            0,
            { _, _ in },
            &timerContext
        )
        if let keepAlive {
            CFRunLoopAddTimer(rl, keepAlive, .commonModes)
        }
        defer {
            if let keepAlive {
                CFRunLoopTimerInvalidate(keepAlive)
            }
        }

        state.lock.lock()
        let alreadyStopped = state.stopped
        if !alreadyStopped {
            state.runLoop = rl
        }
        state.lock.unlock()
        if alreadyStopped {
            return
        }

        state.armingPass?()

        CFRunLoopPerformBlock(rl, CFRunLoopMode.commonModes.rawValue) {
            state.lock.lock()
            let stoppedEarly = state.stopped
            state.lock.unlock()
            signalStartOnce()
            if stoppedEarly {
                CFRunLoopStop(rl)
            }
        }
        CFRunLoopWakeUp(rl)
        CFRunLoopRun()
    }
}

/// Testable live daemon runner for `owo-macrosd` supporting injectable `GlobalHotkeySource` +
/// `HidKeypadSource`, `MacroVault` LKG standalone boot fallback + background `ReconnectMachine`,
/// dynamic `service.discover` `macro_layers[]` registration, and live `config.changed` hot-reload.
public enum MacroDaemonRunner {
    public static let configChangedTopic = "config.changed"
    public typealias ErrorLogger = @Sendable (String, Error, [String: JSONValue]) -> Void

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

    public static func logDaemonError(
        _ event: String,
        _ error: Error,
        extra: [String: JSONValue] = [:]
    ) {
        var payload = extra
        payload["ok"] = .bool(false)
        payload["event"] = .string(event)
        payload["error"] = .string("\(error)")
        printJSON(payload, toStderr: true)
    }

    /// Produces the structured JSON payload for `owo-macrosd --doctor` with explicit
    /// `accessibility_trusted`, `input_monitoring_trusted`, `automation_status`, and schema v1 `permissions`.
    public static func doctorReport(
        hotkeySource: GlobalHotkeySource = CGEventTapHotkeySource(),
        hidSource: HidKeypadSource = IOHIDManagerKeypadSource(),
        appleEventsStatusChecker: @escaping @Sendable () -> MacroPermissionStatus = { AppleEventsPreflight.checkStatus() },
        tccAdapter: (any SystemTCCAdapter)? = nil,
        socketPath: String? = try? resolveSocketPath(),
        verifySocket: (String) -> Bool = { (try? verifySocketFile($0)) != nil },
        redactPath: (String) -> String = { $0 }
    ) -> [String: JSONValue] {
        let adapter: any SystemTCCAdapter
        if let tccAdapter {
            adapter = tccAdapter
        } else if hotkeySource is CGEventTapHotkeySource && hidSource is IOHIDManagerKeypadSource {
            adapter = LiveSystemTCCAdapter()
        } else {
            adapter = SourceBackedSystemTCCAdapter(
                hotkeySource: hotkeySource,
                hidSource: hidSource,
                appleEventsStatusChecker: appleEventsStatusChecker
            )
        }
        let accessibilityTrusted = adapter.isAccessibilityTrusted()
        let inputMonitoringStatus = adapter.inputMonitoringStatus()
        let inputMonitoringTrusted = inputMonitoringStatus == .granted
        let automationStatus = adapter.automationStatus(targetBundleId: AppleEventsPreflight.systemEventsBundleId)
        var socketReady = false
        if let socketPath {
            socketReady = verifySocket(socketPath)
        }
        let snapshot = MacroPermissionsSnapshot.make(
            accessibilityTrusted: accessibilityTrusted,
            inputMonitoringStatus: inputMonitoringStatus,
            automationStatus: automationStatus,
            guiCapable: false
        )
        let status: String
        if !socketReady {
            status = "owod_unreachable"
        } else if !accessibilityTrusted {
            status = "accessibility_denied"
        } else if !inputMonitoringTrusted {
            status = "input_monitoring_denied"
        } else {
            status = "ok"
        }
        let healthy = (status == "ok")
        var report: [String: JSONValue] = [
            "ok": .bool(healthy),
            "status": .string(status),
            "service_id": .string(MacroDispatcher.canonicalServiceId),
            "accessibility_trusted": .bool(accessibilityTrusted),
            "accessibility_status": .string(accessibilityTrusted ? MacroPermissionStatus.granted.rawValue : MacroPermissionStatus.denied.rawValue),
            "input_monitoring_trusted": .bool(inputMonitoringTrusted),
            "input_monitoring_status": .string(inputMonitoringStatus.rawValue),
            "automation_status": .string(automationStatus.rawValue),
            "socket_path": socketPath.map { .string(redactPath($0)) } ?? .null,
            "socket_verified": .bool(socketReady),
        ]
        if let encodedPerms = try? encodeToJSONObject(snapshot) {
            report["permissions"] = .object(encodedPerms)
        }
        return report
    }

    /// Maps a doctor report onto a process exit code: `0` only when `ok` is true.
    public static func doctorExitCode(report: [String: JSONValue]) -> Int32 {
        report["ok"]?.boolValue == true ? 0 : 1
    }

    private struct ConnectedSession {
        let host: OwoDaemonHost
        var client: OwoCtlClient<UnixSocketStream> { host.client }
        let hello: HelloResult
        let reg: RegisterResult
        let watchSnapshot: [StateEntry]
    }

    private static func publishPause(_ paused: Bool, to client: OwoCtlClient<UnixSocketStream>) throws {
        _ = try client.publishState(StatePublishParams(
            serviceId: MacroDispatcher.canonicalServiceId, key: "macros.paused", payload: ["paused": .bool(paused)]
        ))
    }

    private static func publishPermissions(
        _ snapshot: MacroPermissionsSnapshot,
        to client: OwoCtlClient<UnixSocketStream>
    ) throws {
        let payload = try snapshot.toStatePayload()
        _ = try client.publishState(StatePublishParams(
            serviceId: MacroDispatcher.canonicalServiceId,
            key: MacroPermissionsSnapshot.stateKey,
            summaryState: snapshot.summaryState,
            payload: payload
        ))
    }

    /// Live StateTable / `auth.perm_report` sink. `MacroPermissionRuntime` owns the latch;
    /// this type only binds the current `owod` client and sends.
    fileprivate final class DaemonMacroPermissionOutboundSink: MacroPermissionOutboundSink, @unchecked Sendable {
        private let lock = NSLock()
        private var client: OwoCtlClient<UnixSocketStream>?
        private let logError: ErrorLogger

        init(logError: @escaping ErrorLogger) {
            self.logError = logError
        }

        func bind(_ client: OwoCtlClient<UnixSocketStream>?) {
            lock.withLock { self.client = client }
        }

        func publishPermissions(_ snapshot: MacroPermissionsSnapshot) throws {
            guard let client = lock.withLock({ self.client }) else {
                throw OwoCtlError.ioError(
                    context: "permissions publish",
                    code: EBADF,
                    message: "macros daemon is not connected"
                )
            }
            try MacroDaemonRunner.publishPermissions(snapshot, to: client)
        }

        func reportToAuthd(_ arguments: [String: JSONValue]) throws {
            guard let client = lock.withLock({ self.client }) else {
                throw OwoCtlError.ioError(
                    context: "auth.perm_report",
                    code: EBADF,
                    message: "macros daemon is not connected"
                )
            }
            let params = ServiceCallParams(
                serviceId: AuthPermReport.serviceId,
                action: AuthPermReport.action,
                arguments: arguments,
                callStack: [MacroDispatcher.canonicalServiceId]
            ).withAutoIdempotencyKey(prefix: "macros-perm")
            do {
                _ = try client.callService(params)
            } catch OwoCtlError.remoteError(let errObj) {
                logError("auth_perm_report_error", OwoCtlError.remoteError(errObj), [:])
                throw OwoCtlError.remoteError(errObj)
            }
        }
    }

    /// Drains runtime-owned StateTable / `auth.perm_report` work. Auth restart fails soft.
    private static func drainRuntimeOutbound(
        _ runtime: MacroPermissionRuntime,
        logError: ErrorLogger
    ) throws {
        do {
            try runtime.drainPendingOutbound()
        } catch OwoCtlError.remoteError(let errObj) {
            logError("permissions_publish_error", OwoCtlError.remoteError(errObj), [:])
        }
    }

    private static func connectAndRegister(
        socketPath: String,
        dispatcher: MacroDispatcher,
        permissionsSnapshot: MacroPermissionsSnapshot,
        cursor: SyncCursor,
        idempotency: IdempotencyTable,
        capabilities: [String] = ["commands", "events", "state"]
    ) throws -> ConnectedSession {
        let pid = UInt32(Darwin.getpid())
        let manifest = MacroDispatcher.defaultAbilityManifest()
        let host = try OwoDaemonHost.connect(
            path: socketPath,
            hello: HelloParams(
                role: .product,
                client: ClientIdentity(
                    serviceId: MacroDispatcher.canonicalServiceId,
                    version: "2.0.0",
                    pid: pid,
                    instanceId: "macros-\(pid)"
                ),
                capabilities: capabilities
            ),
            register: RegisterParams(
                serviceId: MacroDispatcher.canonicalServiceId,
                version: "2.0.0",
                pid: pid,
                capabilities: capabilities,
                abilities: manifest
            ),
            cursor: cursor,
            idempotency: idempotency
        )
        do {
            guard let reg = host.registration else {
                throw OwoCtlError.invalidFrame("OwoDaemonHost.register did not return a registration")
            }
            let hello = host.hello
            try publishPause(dispatcher.isPaused, to: host.client)
            try publishPermissions(permissionsSnapshot, to: host.client)
            _ = try host.subscribeEventsWithCursor(topics: [
                HwInputKeyParser.topicName,
                configChangedTopic,
            ])
            let watchOutcome = try host.watchStateWithCursor()
            return ConnectedSession(
                host: host,
                hello: hello,
                reg: reg,
                watchSnapshot: watchOutcome.result.snapshot
            )
        } catch {
            host.close()
            throw error
        }
    }

    /// Transactionally connects, registers, discovers layers, replays state snapshot, and syncs config.
    /// Closes the socket before rethrowing on ANY error so callers never leak a half-open `activeClient`.
    private static func establishConnectedSession(
        socketPath: String,
        dispatcher: MacroDispatcher,
        permissionsSnapshot: MacroPermissionsSnapshot,
        vault: MacroVault?,
        hidSource: HidKeypadSource?,
        layerManager: MacroLayerManager,
        defaultLayersById: [String: RegisteredMacroLayer],
        discoveredLayerIds: inout Set<String>,
        cachedState: inout [String: StateEntry],
        authServiceOnline: inout Bool,
        permissionRuntime: MacroPermissionRuntime,
        outboundSink: DaemonMacroPermissionOutboundSink,
        initialLKG: MacroLKGConfig,
        syncConfig: Bool,
        cursor: SyncCursor,
        idempotency: IdempotencyTable,
        daemonSession: MacroDaemonSession?,
        logError: ErrorLogger
    ) throws -> ConnectedSession {
        let session = try connectAndRegister(
            socketPath: socketPath,
            dispatcher: dispatcher,
            permissionsSnapshot: permissionsSnapshot,
            cursor: cursor,
            idempotency: idempotency
        )
        permissionRuntime.discardPendingSnapshot()
        do {
            let discoveredAuthOnline = try discoverAndSyncLayers(
                client: session.client,
                layerManager: layerManager,
                defaultLayersById: defaultLayersById,
                discoveredLayerIds: &discoveredLayerIds,
                cachedState: cachedState,
                replayCachedState: false,
                errorEvent: "service_discover_error",
                logError: logError
            )
            authServiceOnline = discoveredAuthOnline
            outboundSink.bind(session.client)
            permissionRuntime.onSessionReset()
            permissionRuntime.onAuthOnlineChanged(discoveredAuthOnline)
            try drainRuntimeOutbound(permissionRuntime, logError: logError)

            for entry in session.watchSnapshot {
                cachedState[stateCacheKey(serviceId: entry.serviceId, key: entry.key)] = entry
                do {
                    try layerManager.applyStateEntry(entry)
                } catch {
                    logError(
                        "state_snapshot_error",
                        error,
                        ["service_id": .string(entry.serviceId), "key": .string(entry.key)]
                    )
                }
            }

            var appliedRev = session.hello.snapshot.configRev
            if syncConfig {
                let synced = try syncConfigWithOwod(
                    client: session.client,
                    vault: vault,
                    dispatcher: dispatcher,
                    hidSource: hidSource,
                    logError: logError
                )
                daemonSession?.recordConfigFromDaemon(synced)
                appliedRev = max(appliedRev, synced.configRev)
            } else {
                let hinted = applyHelloThemeHint(session.hello.snapshot.themePreset, to: initialLKG)
                if hinted != initialLKG {
                    daemonSession?.recordConfigFromDaemon(hinted)
                }
            }
            _ = try? session.host.publishConfigApplied(
                serviceId: MacroDispatcher.canonicalServiceId,
                rev: appliedRev
            )
            return session
        } catch {
            outboundSink.bind(nil)
            session.host.close()
            throw error
        }
    }

    /// Applies an optional `HelloSnapshot.themePreset` hint when `owod` `config.get` did not supply display keys.
    public static func applyHelloThemeHint(
        _ themePreset: String?,
        to config: MacroLKGConfig
    ) -> MacroLKGConfig {
        guard let raw = themePreset?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
              !raw.isEmpty,
              raw != "owo_brass",
              raw != "owo-brass",
              raw != "default"
        else {
            return config
        }
        return config.withDisplayTheme(biome: raw)
    }

    /// Hydrates `config.get` from `owod`, reconciles `macros.*` `standalone_dirty_keys` via `config.set`,
    /// hot-applies timing + Wooting UwU seize config, and saves clean `0600` LKG to `vault`.
    @discardableResult
    public static func syncConfigWithOwod<Transport: OwoCtlTransport>(
        client: OwoCtlClient<Transport>,
        vault: MacroVault?,
        dispatcher: MacroDispatcher,
        hidSource: HidKeypadSource?,
        logError: ErrorLogger
    ) throws -> MacroLKGConfig {
        let localLKG: MacroLKGConfig?
        if let vault {
            localLKG = try vault.loadLKGConfig()
        } else {
            localLKG = nil
        }

        let rawRemote: [String: JSONValue]
        do {
            rawRemote = try client.getConfig(ConfigGetParams())
        } catch OwoCtlError.remoteError(let errObj) {
            logError("config_get_error", OwoCtlError.remoteError(errObj), [:])
            let fallback = localLKG ?? .default
            applyConfig(fallback, dispatcher: dispatcher, hidSource: hidSource)
            return fallback
        }

        var finalConfig = MacroLKGConfig.parse(fromConfigResult: rawRemote)
        let remoteRev = rawRemote["config_rev"]?.uintValue
        if let localLKG, !localLKG.standaloneDirtyKeys.isEmpty {
            let plan = MacroLKGConfig.reconcileStandalone(localLKG: localLKG, remoteConfigResult: rawRemote)
            if !plan.entriesToSeed.isEmpty {
                do {
                    _ = try client.setConfig(ConfigSetParams(
                        entries: plan.entriesToSeed,
                        clientId: client.clientId,
                        expectedRev: (remoteRev ?? 0) > 0 ? remoteRev : nil
                    ))
                    finalConfig = plan.mergedConfig
                } catch OwoCtlError.remoteError(let errObj) {
                    logError("config_reconcile_error", OwoCtlError.remoteError(errObj), [:])
                    finalConfig = plan.mergedConfig.withStandaloneDirtyKeys(plan.entriesToSeed.map(\.key))
                }
            } else {
                finalConfig = plan.mergedConfig
            }
        }

        applyConfig(finalConfig, dispatcher: dispatcher, hidSource: hidSource)
        if let vault {
            do {
                try vault.saveLKGConfig(finalConfig)
            } catch {
                logError("lkg_save_error", error, [:])
            }
        }
        return finalConfig
    }

    private static func applyConfig(
        _ config: MacroLKGConfig,
        dispatcher: MacroDispatcher,
        hidSource: HidKeypadSource?
    ) {
        dispatcher.updateTimingConfig(config.timingConfig)
        hidSource?.setSeizeWootingUwU(config.seizeWootingUwU)
    }

    private struct MacroDaemonClockAdapter: OwoDaemonClock {
        let clock: MacroClock
        func nowMs() -> UInt64 { clock.nowMs() }
    }

    /// Runs the live `owo-macrosd` session against `socketPath` backed by shared [`OwoDaemonLifecycle`]
    /// + [`OwoDaemonHost`], supporting standalone LKG fallback, `IOHIDManager` USB keypad ingestion,
    /// `DaemonInputLoop` hosting, `MacroPermissionRuntime` auto-rearm, `hub.draining` + sleep-wake
    /// + directory-watch reconnect recovery, and normalized `config.changed` / `permissions` sync.
    public static func run(
        socketPath: String,
        once: Bool,
        hotkeySource: GlobalHotkeySource = CGEventTapHotkeySource(),
        hidSource: HidKeypadSource? = nil,
        baseBindings: [MacroBinding] = MacroDispatcher.defaultBaseBindings(),
        vault: MacroVault? = nil,
        actionExecutor: MacroActionExecutor? = nil,
        standaloneFallback: Bool = false,
        reconnectOnDisconnect: Bool = false,
        syncConfigOnConnect: Bool = false,
        seedWootingDefaultsIfMissing: Bool = false,
        guiCapable: Bool = false,
        appleEventsStatusChecker: @escaping @Sendable () -> MacroPermissionStatus = { AppleEventsPreflight.checkStatus() },
        openSettingsURL: @escaping @Sendable (String) -> Bool = { _ in false },
        activateAppBeforePrompt: @escaping @Sendable () -> Void = {},
        rearmIntervalSec: TimeInterval = 1.0,
        distributedNotificationCenter: NotificationCenter? = DistributedNotificationCenter.default(),
        appNotificationCenter: NotificationCenter? = NotificationCenter.default,
        wakeNotificationCenter: NotificationCenter? = nil,
        onPanelOpen: MacroDispatcher.PanelHook? = nil,
        onPanelOpenTab: MacroDispatcher.PanelOpenTabHook? = nil,
        onPanelClose: MacroDispatcher.PanelHook? = nil,
        onRelaunch: MacroDispatcher.RelaunchHandler? = nil,
        session: MacroDaemonSession? = nil,
        hostAdapter: MacroSessionHostAdapter? = nil,
        clock: MacroClock = UptimeClock(),
        shouldContinue: (@Sendable () -> Bool)? = nil,
        onDispatcherReady: (@Sendable (MacroDispatcher) -> Void)? = nil,
        onSessionReady: (@Sendable (MacroDaemonSession) -> Void)? = nil,
        onError: ErrorLogger? = nil,
        onPollWait: (@Sendable (Int32) -> Void)? = nil
    ) -> Int32 {
        let logError: ErrorLogger = onError ?? { event, error, extra in
            logDaemonError(event, error, extra: extra)
        }

        // Load persisted vault state (fail closed on symlink / permission tampering).
        // When `macros.json` does not exist yet in a vault-backed run, seed only the device-scoped Wooting UwU defaults.
        let initialLKG: MacroLKGConfig
        let initialBindings: [MacroBinding]
        do {
            if let vault {
                initialLKG = try vault.loadLKGConfig() ?? .default
                if seedWootingDefaultsIfMissing {
                    initialBindings = try vault.loadOrSeedDefaultBindings()
                } else {
                    initialBindings = try vault.migrateBindingsIfNeeded() ?? baseBindings
                }
            } else {
                initialLKG = .default
                initialBindings = baseBindings
            }
        } catch let err as OwoCtlError {
            printJSON([
                "ok": .bool(false),
                "code": .string(err.errorCode.rawValue),
                "error": .string(err.description),
            ], toStderr: true)
            return 1
        } catch {
            printJSON([
                "ok": .bool(false),
                "code": .string(ErrorCode.unavailable.rawValue),
                "error": .string("\(error)"),
            ], toStderr: true)
            return 1
        }

        let lifecycle: UnixOwoDaemonLifecycle
        do {
            lifecycle = try UnixOwoDaemonLifecycle(
                seed: UInt64(Darwin.getpid()) ^ 0x4D41_4352_4F53,
                clock: MacroDaemonClockAdapter(clock: clock)
            )
        } catch {
            logError("wake_pipe_init_error", error, [:])
            return 1
        }

        let procWatcher: KqueueProcessWatcher
        do {
            procWatcher = try KqueueProcessWatcher()
        } catch {
            logError("kqueue_init_error", error, [:])
            return 1
        }
        defer { procWatcher.stop() }

        let layerManager = MacroLayerManager(clock: clock, processWatcher: procWatcher)
        let defaultLayers = MacroDispatcher.defaultRegisteredLayers()
        let defaultLayersById = Dictionary(
            uniqueKeysWithValues: defaultLayers.map { ($0.spec.layerId, $0) }
        )
        for layer in defaultLayers {
            do {
                try layerManager.registerLayer(layer)
            } catch {
                logError("layer_register_error", error, ["layer_id": .string(layer.spec.layerId)])
            }
        }

        var discoveredLayerIds = Set<String>()
        var cachedState: [String: StateEntry] = [:]
        var authServiceOnline = false
        var startedInStandalone = false

        let switchableSink = SwitchableControlPlaneSink(initial: StandaloneControlPlaneSink())
        let gestureEngine = GestureEngine(config: initialLKG.timingConfig)
        let adapter = hostAdapter ?? HeadlessMacroSessionHostAdapter()
        let hotkeyHandle = HotkeySourceHandle(hotkeySource)
        let hostPort = ClosureMacroDispatcherHostPort()
        hostPort.openPanelHandler = { tab in
            if let onPanelOpenTab { return onPanelOpenTab(tab) }
            if tab == nil, let onPanelOpen { return onPanelOpen() }
            return adapter.openPanel(tab: tab)
        }
        hostPort.closePanelHandler = {
            if let onPanelClose { return onPanelClose() }
            return adapter.closePanel()
        }
        hostPort.relaunchHandler = {
            if let onRelaunch { return onRelaunch() }
            return adapter.relaunch()
        }
        hostPort.devicesHandler = { hidSource?.connectedDevices() ?? [] }
        let usingLiveSources = hotkeySource is CGEventTapHotkeySource
            && (hidSource == nil || hidSource is IOHIDManagerKeypadSource)
        let tccAdapter: any SystemTCCAdapter
        if usingLiveSources {
            tccAdapter = LiveSystemTCCAdapter(
                openSettingsURL: openSettingsURL,
                activateApp: activateAppBeforePrompt,
                automationStatusChecker: { _ in appleEventsStatusChecker() }
            )
        } else {
            tccAdapter = SourceBackedSystemTCCAdapter(
                hotkeySource: hotkeySource,
                hidSource: hidSource,
                appleEventsStatusChecker: appleEventsStatusChecker,
                openSettingsURL: openSettingsURL,
                activateApp: activateAppBeforePrompt
            )
        }
        hostPort.trustStatusHandler = {
            (
                accessibility: tccAdapter.isAccessibilityTrusted(),
                inputMonitoring: tccAdapter.inputMonitoringStatus() == .granted
            )
        }
        let outboundSink = DaemonMacroPermissionOutboundSink(logError: logError)
        let resolvedActionExecutor = actionExecutor ?? SystemMacroActionExecutor(tccAdapter: tccAdapter)
        let dispatcher = MacroDispatcher(
            clock: clock,
            gestureEngine: gestureEngine,
            layerManager: layerManager,
            baseBindings: initialBindings,
            sink: switchableSink,
            actionExecutor: resolvedActionExecutor,
            vault: vault,
            host: hostPort,
            onCaptured: { trigger in adapter.publishCaptured(trigger) },
            onDispatchError: { binding, error in
                logError("dispatch_error", error, ["binding_id": .string(binding.id)])
            }
        )
        let daemonSession = session ?? MacroDaemonSession(
            clock: clock,
            dispatcher: dispatcher,
            hostAdapter: adapter,
            hostPort: hostPort,
            vault: vault,
            actionExecutor: resolvedActionExecutor,
            initialConfig: initialLKG
        )
        daemonSession.attachDeadlineWake { lifecycle.signalWork() }
        defer { daemonSession.setWakeHandler(nil) }

        let permissionRuntime = MacroPermissionRuntime(
            adapter: tccAdapter,
            clock: clock,
            guiCapable: guiCapable,
            hasDeviceBindings: { [weak dispatcher] in
                dispatcher?.currentBindings().contains(where: { $0.enabled && $0.trigger?.scope == .device }) ?? false
            },
            hasHidSource: hidSource != nil,
            outbound: outboundSink,
            onSnapshotChanged: { snapshot in
                lifecycle.signalWork()
                daemonSession.recordPermissionsFromDaemon(snapshot)
            }
        )
        let permissionObservers = permissionRuntime.installObservers(
            distributedNotificationCenter: distributedNotificationCenter,
            appNotificationCenter: appNotificationCenter
        )
        defer { permissionObservers.remove() }
        hostPort.permissionsSnapshotHandler = { permissionRuntime.currentSnapshot() }
        hostPort.requestPermissionHandler = { permission, mode in
            permissionRuntime.requestPermission(permission: permission, mode: mode)
        }
        hostPort.permissionRequiredHandler = { permission in
            _ = permissionRuntime.handleActionTimeMissingPermission(permission)
        }
        hostPort.bindingsChangedHandler = { [weak dispatcher, hotkeyHandle] updated in
            if let shortcuts = dispatcher?.globalSwallowedShortcuts() {
                hotkeyHandle.source.updateSwallowedShortcuts(shortcuts)
            }
            _ = permissionRuntime.refreshAndNotifyIfChanged()
            daemonSession.hostAdapter.publishBindings(updated)
        }
        hostPort.repostFailureHandler = { error, key in
            logError("repost_failed", error, ["key": .string(key)])
        }
        hotkeySource.updateSwallowedShortcuts(dispatcher.globalSwallowedShortcuts())
        hidSource?.setSeizeWootingUwU(initialLKG.seizeWootingUwU)
        daemonSession.recordConfigFromDaemon(initialLKG)
        let initialPermissions = permissionRuntime.refreshAndNotifyIfChanged(force: true)

        func demoteToStandalone(
            host: OwoDaemonHost,
            exitReason: String? = nil,
            error: Error? = nil
        ) {
            outboundSink.bind(nil)
            let disp = lifecycle.disconnect(host: host, exitReason: exitReason, error: error)
            macrosRoleClientPools.invalidate(socketPath: socketPath, shutdownInFlight: false)
            authServiceOnline = false
            permissionRuntime.onSessionReset()
            switchableSink.replace(with: StandaloneControlPlaneSink())
            daemonSession.recordConnectionChanged(false)
            switch disp {
            case .securityHalted:
                daemonSession.recordSecurityHalted(true)
                if let error {
                    logError("reconnect_security_halted", error, [:])
                }
            case .conflictExit, .quit, .retry:
                break
            }
        }

        // Attempt initial connection to `owod.sock` (transactional: never leaves half-open host).
        do {
            let attempt = lifecycle.beginConnectAttempt()
            let connected = try establishConnectedSession(
                socketPath: socketPath,
                dispatcher: dispatcher,
                permissionsSnapshot: initialPermissions,
                vault: vault,
                hidSource: hidSource,
                layerManager: layerManager,
                defaultLayersById: defaultLayersById,
                discoveredLayerIds: &discoveredLayerIds,
                cachedState: &cachedState,
                authServiceOnline: &authServiceOnline,
                permissionRuntime: permissionRuntime,
                outboundSink: outboundSink,
                initialLKG: initialLKG,
                syncConfig: syncConfigOnConnect || !initialLKG.standaloneDirtyKeys.isEmpty,
                cursor: attempt?.cursor ?? lifecycle.cursor,
                idempotency: attempt?.idempotency ?? lifecycle.idempotency,
                daemonSession: daemonSession,
                logError: logError
            )
            lifecycle.adoptConnectedHost(connected.host)
            switchableSink.replace(with: OwoCtlControlPlaneSink(client: connected.client))
            daemonSession.recordConnectionChanged(true)

            if once {
                printJSON([
                    "ok": .bool(true),
                    "registered": .bool(connected.reg.registered),
                    "service_id": .string(connected.reg.serviceId),
                    "registry_rev": .int(Int64(clamping: connected.reg.registryRev)),
                ])
                _ = lifecycle.disconnect(host: connected.host, exitReason: "lifecycle.quit")
                return 0
            }
        } catch let err as OwoCtlError {
            let disp = lifecycle.recordConnectFailure(err)
            switch disp {
            case .retry where !once && standaloneFallback:
                startedInStandalone = true
                daemonSession.recordConnectionChanged(false)
                logError("standalone_fallback", err, [:])
            case .conflictExit:
                logError("connect_conflict", err, [:])
                return 0
            case .quit:
                return 0
            case .securityHalted, .retry:
                printJSON([
                    "ok": .bool(false),
                    "code": .string(err.errorCode.rawValue),
                    "error": .string(err.description),
                ], toStderr: true)
                return 1
            }
        } catch {
            printJSON([
                "ok": .bool(false),
                "code": .string(ErrorCode.unavailable.rawValue),
                "error": .string("\(error)"),
            ], toStderr: true)
            return 1
        }

        defer {
            _ = lifecycle.disconnect()
            macrosRoleClientPools.invalidate(socketPath: socketPath, shutdownInFlight: false)
        }

        let inputQueue = MacroInputEventQueue()
        let inputLoop = DaemonInputLoop(
            hotkeySource: hotkeySource,
            hidSource: hidSource,
            rearmIntervalSec: rearmIntervalSec,
            onEvent: { event in
                inputQueue.push(event)
                lifecycle.signalWork()
            },
            onDevicesChanged: { devices in
                daemonSession.hostAdapter.publishDevices(devices)
            },
            onError: logError
        )
        permissionRuntime.attachArming(inputLoop)
        inputLoop.setArmingPass { [permissionRuntime, dispatcher, inputLoop] in
            permissionRuntime.performArmingPass()
            if inputLoop.isHotkeyArmed {
                dispatcher.retryPendingPermissionActionsIfTrusted()
            }
        }
        inputLoop.start()
        defer { inputLoop.stop() }
        if let hidSource {
            daemonSession.hostAdapter.publishDevices(hidSource.connectedDevices())
        }

        lifecycle.startDirectoryWatch(
            socketPath: socketPath,
            factory: SocketDirectoryWatcher.factory(queueLabel: "dev.owo.macros.socket-dir-watcher")
        )
        defer { lifecycle.stopDirectoryWatch() }

        let wakeObserverToken = wakeNotificationCenter?.addObserver(
            forName: NSWorkspace.didWakeNotification,
            object: nil,
            queue: nil
        ) { _ in
            lifecycle.signalWake()
        }
        defer {
            if let wakeObserverToken {
                wakeNotificationCenter?.removeObserver(wakeObserverToken)
            }
        }

        onDispatcherReady?(dispatcher)
        onSessionReady?(daemonSession)

        while true {
            // Drain before inspecting shutdown/queues/flags/deadlines so concurrent producers cannot lose a wakeup.
            lifecycle.wakePipe.drain()
            guard shouldContinue?() ?? true, !lifecycle.isStopRequested else { break }

            let drained = inputQueue.drain()
            let drops = inputQueue.dropCount
            if drops > daemonSession.inputQueueDropCount {
                for _ in daemonSession.inputQueueDropCount..<drops {
                    daemonSession.recordInputQueueDrop()
                }
            }
            for inputEvent in drained {
                daemonSession.hostAdapter.publishInput(inputEvent)
                do {
                    if inputEvent.source == .hidKeypad {
                        _ = try dispatcher.handleHidKeypadEvent(inputEvent)
                    } else {
                        _ = try dispatcher.handleGlobalHotkey(inputEvent)
                    }
                } catch {
                    logError("global_hotkey_error", error, ["key": .string(inputEvent.key)])
                }
            }

            do {
                _ = try dispatcher.tick()
            } catch {
                logError("tick_error", error, [:])
            }

            // Flush any queued UI settings changes to `owod` on the daemon loop thread.
            if let host = lifecycle.activeHost {
                let client = host.client
                let entries = daemonSession.drainPendingConfigEntries()
                if !entries.isEmpty {
                    var pushed = false
                    var lastError: Error?
                    for attempt in 0..<2 {
                        let curRev = daemonSession.latestConfig.configRev
                        do {
                            let setRes = try host.setConfig(ConfigSetParams(
                                entries: entries,
                                clientId: client.clientId,
                                expectedRev: curRev > 0 ? curRev : nil
                            ))
                            let newRev = setRes["config_rev"]?.uintValue
                            var cleaned = daemonSession.latestConfig.clearingStandaloneDirtyKeys()
                            if let newRev {
                                cleaned = cleaned.withConfigRev(newRev)
                            }
                            if let vault {
                                try? vault.saveLKGConfig(cleaned)
                            }
                            daemonSession.recordConfigFromDaemon(cleaned)
                            if let newRev {
                                _ = try? host.publishConfigApplied(
                                    serviceId: MacroDispatcher.canonicalServiceId,
                                    rev: newRev
                                )
                            }
                            pushed = true
                            break
                        } catch let ctlErr as OwoCtlError {
                            lastError = ctlErr
                            if case .remoteError(let errObj) = ctlErr,
                               errObj.code == .conflict,
                               attempt == 0
                            {
                                // Refresh authoritative config_rev on CAS CONFLICT before retrying once.
                                if let synced = try? Self.syncConfigWithOwod(
                                    client: client,
                                    vault: vault,
                                    dispatcher: dispatcher,
                                    hidSource: hidSource,
                                    logError: logError
                                ) {
                                    daemonSession.recordConfigFromDaemon(synced)
                                } else if let remoteRev = errObj.data?["current_rev"]?.uintValue {
                                    daemonSession.recordConfigFromDaemon(
                                        daemonSession.latestConfig.withConfigRev(remoteRev)
                                    )
                                }
                                continue
                            }
                            break
                        } catch {
                            lastError = error
                            break
                        }
                    }
                    if !pushed, let error = lastError {
                        // Never spin forever on persistent remote rejections; only requeue
                        // transient transport failures.
                        if case OwoCtlError.remoteError = error {
                            logError("config_push_error", error, [:])
                        } else {
                            daemonSession.requeuePendingConfigEntries(entries)
                            logError("config_push_error", error, [:])
                        }
                    }
                }
            }

            // Flush runtime-owned `permissions` StateTable snapshot and `auth.perm_report` on the daemon loop thread.
            if let host = lifecycle.activeHost {
                do {
                    try drainRuntimeOutbound(permissionRuntime, logError: logError)
                } catch {
                    logError("permissions_publish_error", error, [:])
                    if reconnectOnDisconnect || startedInStandalone {
                        demoteToStandalone(host: host, error: error)
                        continue
                    }
                }
            }

            // Standalone mode: honor `SocketDirectoryWatcher` / `didWakeNotification` hooks and attempt background promotion.
            guard let host = lifecycle.activeHost else {
                _ = lifecycle.consumeReconnectWakeAndClampDeadline()
                if lifecycle.isReconnectDue(), let attempt = lifecycle.beginConnectAttempt() {
                    do {
                        let permSnapshot = permissionRuntime.refreshAndNotifyIfChanged()
                        let connected = try establishConnectedSession(
                            socketPath: socketPath,
                            dispatcher: dispatcher,
                            permissionsSnapshot: permSnapshot,
                            vault: vault,
                            hidSource: hidSource,
                            layerManager: layerManager,
                            defaultLayersById: defaultLayersById,
                            discoveredLayerIds: &discoveredLayerIds,
                            cachedState: &cachedState,
                            authServiceOnline: &authServiceOnline,
                            permissionRuntime: permissionRuntime,
                            outboundSink: outboundSink,
                            initialLKG: daemonSession.latestConfig,
                            syncConfig: true,
                            cursor: attempt.cursor,
                            idempotency: attempt.idempotency,
                            daemonSession: daemonSession,
                            logError: logError
                        )
                        lifecycle.adoptConnectedHost(connected.host)
                        switchableSink.replace(with: OwoCtlControlPlaneSink(client: connected.client))
                        daemonSession.recordConnectionChanged(true)
                        continue
                    } catch {
                        let disp = lifecycle.recordConnectFailure(error)
                        switch disp {
                        case .securityHalted:
                            daemonSession.recordSecurityHalted(true)
                            logError("reconnect_security_halted", error, [:])
                        case .conflictExit:
                            logError("connect_conflict", error, [:])
                            daemonSession.hostAdapter.quit()
                            return 0
                        case .quit:
                            daemonSession.hostAdapter.quit()
                            return 0
                        case .retry:
                            break
                        }
                    }
                }
                do {
                    _ = try lifecycle.waitWhileDisconnected(
                        extraDeadlineMs: dispatcher.nextDeadlineMs(nowMs: clock.nowMs()),
                        onPollWait: onPollWait
                    )
                } catch {
                    logError("wake_poll_error", error, [:])
                    return 1
                }
                continue
            }

            let client = host.client
            let hostEvent: OwoDaemonHostEvent
            do {
                let timeoutMs: Int32
                if !host.hasBufferedEvents {
                    if let waitMs = dispatcher.nextDeadlineMs(nowMs: clock.nowMs()) {
                        timeoutMs = Int32(min(waitMs, UInt64(Int32.max)))
                    } else {
                        timeoutMs = -1
                    }
                } else {
                    timeoutMs = 0
                }
                guard let nextEvent = try lifecycle.waitForEvent(
                    timeoutMs: timeoutMs,
                    onPollWait: onPollWait
                ) else {
                    continue
                }
                guard shouldContinue?() ?? true else { break }
                hostEvent = nextEvent
            } catch {
                if case OwoCtlError.ioError("poll(wakePipe)", _, _) = error {
                    logError("wake_poll_error", error, [:])
                    return 1
                }
                guard shouldContinue?() ?? true else { break }
                logError("transport_closed", error, [:])
                if reconnectOnDisconnect || startedInStandalone {
                    demoteToStandalone(host: host, error: error)
                    continue
                }
                return 0
            }

            switch hostEvent {
            case .ping:
                continue

            case .exit(let reason):
                if reason == "lifecycle.quit" {
                    daemonSession.hostAdapter.quit()
                    return 0
                }
                if reconnectOnDisconnect || startedInStandalone {
                    demoteToStandalone(host: host, exitReason: reason)
                    continue
                }
                return 0

            case .notify(let method, _, _, let params, let sync):
                if sync == .resyncRequired {
                    do {
                        _ = try host.processConfigNotification(
                            serviceId: MacroDispatcher.canonicalServiceId,
                            method: method,
                            params: params,
                            sync: sync,
                            isRelevantKey: { _ in true },
                            onReload: { _ in
                                let resync = try host.resyncStateAndConfig(watchFilters: [(nil, nil)])
                                cachedState.removeAll(keepingCapacity: true)
                                for entry in resync.stateEntries {
                                    cachedState[stateCacheKey(serviceId: entry.serviceId, key: entry.key)] = entry
                                    do {
                                        try layerManager.applyStateEntry(entry)
                                    } catch {
                                        logError("state_snapshot_error", error, [
                                            "service_id": .string(entry.serviceId),
                                            "key": .string(entry.key),
                                        ])
                                    }
                                }
                                let synced = try syncConfigWithOwod(
                                    client: host.client,
                                    vault: vault,
                                    dispatcher: dispatcher,
                                    hidSource: hidSource,
                                    logError: logError
                                )
                                daemonSession.recordConfigFromDaemon(synced)
                                return max(resync.configRev ?? 0, synced.configRev)
                            },
                            onReloadError: { _, error in
                                logError("resync_error", error, [:])
                            }
                        )
                    } catch {
                        logError("resync_transport_error", error, [:])
                        if reconnectOnDisconnect || startedInStandalone {
                            demoteToStandalone(host: host, error: error)
                            continue
                        }
                        return 0
                    }
                    continue
                }

                if method == "state.delta" {
                    var authAppeared = false
                    do {
                        let delta = try decodeFromJSONObject(StateDeltaParams.self, from: params)
                        let cacheKey = stateCacheKey(serviceId: delta.serviceId, key: delta.key)
                        if delta.removed {
                            cachedState.removeValue(forKey: cacheKey)
                            if delta.serviceId == "auth" && delta.key == "permissions.local" {
                                authServiceOnline = false
                                permissionRuntime.onAuthOnlineChanged(false)
                            }
                        } else {
                            cachedState[cacheKey] = StateEntry(
                                serviceId: delta.serviceId,
                                key: delta.key,
                                summaryState: delta.summaryState,
                                payload: delta.payload ?? [:],
                                updatedAtUnixMs: delta.updatedAtUnixMs,
                                hostId: delta.hostId
                            )
                            if delta.serviceId == "auth" && !authServiceOnline {
                                authServiceOnline = true
                                authAppeared = true
                            }
                        }
                        try layerManager.applyStateDelta(delta)
                    } catch {
                        logError("state_delta_error", error, [:])
                    }
                    if authAppeared {
                        permissionRuntime.onAuthOnlineChanged(true)
                        do {
                            try drainRuntimeOutbound(permissionRuntime, logError: logError)
                        } catch {
                            logError("transport_closed", error, [:])
                            if reconnectOnDisconnect || startedInStandalone {
                                demoteToStandalone(host: host, error: error)
                                continue
                            }
                            return 0
                        }
                    }
                    continue
                }

                do {
                    try handleNormalizedNotification(
                        method: method,
                        params: params,
                        host: host,
                        dispatcher: dispatcher,
                        vault: vault,
                        hidSource: hidSource,
                        layerManager: layerManager,
                        defaultLayersById: defaultLayersById,
                        discoveredLayerIds: &discoveredLayerIds,
                        cachedState: cachedState,
                        authServiceOnline: &authServiceOnline,
                        permissionRuntime: permissionRuntime,
                        session: daemonSession,
                        logError: logError
                    )
                } catch {
                    logError("transport_closed", error, [:])
                    if reconnectOnDisconnect || startedInStandalone {
                        demoteToStandalone(host: host, error: error)
                        continue
                    }
                    return 0
                }

            case .request(let id, let method, let params):
                let actionName = params["action"]?.stringValue ?? ""
                do {
                    let didQuit = try lifecycle.replyWithDeferredQuit(
                        host: host,
                        id: id,
                        method: method,
                        params: params,
                        dispatch: { reqMethod, reqParams in
                            if reqMethod == "lifecycle.quit" {
                                guard reqParams.isEmpty else {
                                    return (
                                        .failure(ErrorObject(code: .invalidParams, message: "lifecycle.quit accepts no arguments")),
                                        false
                                    )
                                }
                                return (.success(["quitting": .bool(true)]), true)
                            }
                            if reqMethod == "service.call" {
                                var executed = false
                                let res = host.dispatchServiceCall(params: reqParams) { call in
                                    executed = true
                                    do {
                                        let payload = try daemonSession.handleServiceCall(
                                            action: call.action,
                                            arguments: call.arguments,
                                            callStack: call.callStack,
                                            deferQuitSideEffect: true
                                        )
                                        return .success(payload)
                                    } catch let ctlErr as OwoCtlError {
                                        if case .remoteError(let obj) = ctlErr {
                                            return .failure(obj)
                                        }
                                        return .failure(ErrorObject(code: ctlErr.errorCode, message: ctlErr.description))
                                    } catch {
                                        return .failure(ErrorObject(code: .internalError, message: "\(error)"))
                                    }
                                }
                                return (res, executed)
                            }
                            return (
                                .failure(ErrorObject(code: .methodNotFound, message: "unknown macros request method '\(reqMethod)'")),
                                false
                            )
                        },
                        beforeReply: { isSuccess, executed in
                            guard isSuccess, executed, method == "service.call" else { return }
                            if actionName == "set_paused" {
                                let paused = dispatcher.isPaused
                                daemonSession.hostAdapter.publishPause(paused)
                                try publishPause(paused, to: client)
                            } else if actionName == "request_permission" {
                                try drainRuntimeOutbound(permissionRuntime, logError: logError)
                            }
                        },
                        onQuit: {
                            daemonSession.hostAdapter.quit()
                        }
                    )
                    if didQuit {
                        return 0
                    }
                } catch {
                    logError("service_call_reply_error", error, ["method": .string(method)])
                    if reconnectOnDisconnect || startedInStandalone {
                        demoteToStandalone(host: host, error: error)
                        continue
                    }
                    return 0
                }
            }
        }
        return 0
    }

    private static func stateCacheKey(serviceId: String, key: String) -> String {
        "\(serviceId)\0\(key)"
    }

    private static func isMacrosRelevantConfigKey(_ key: String) -> Bool {
        key == MacroLKGConfig.chordWindowKey
            || key == MacroLKGConfig.doubleTapWindowKey
            || key == MacroLKGConfig.holdThresholdKey
            || key == MacroLKGConfig.seizeWootingUwUKey
            || MacroLKGConfig.isDisplayOrAppearanceKey(key)
    }

    internal static func handleNormalizedNotification<Transport: OwoCtlTransport>(
        method: String,
        params: [String: JSONValue],
        host: OwoDaemonHostSession<Transport>,
        dispatcher: MacroDispatcher,
        vault: MacroVault?,
        hidSource: HidKeypadSource?,
        layerManager: MacroLayerManager,
        defaultLayersById: [String: RegisteredMacroLayer],
        discoveredLayerIds: inout Set<String>,
        cachedState: [String: StateEntry],
        authServiceOnline: inout Bool,
        permissionRuntime: MacroPermissionRuntime,
        session: MacroDaemonSession,
        logError: @escaping ErrorLogger
    ) throws {
        guard let norm = OwoNormalizedNotification.normalize(method: method, params: params) else {
            return
        }

        if norm.topic == HwInputKeyParser.topicName {
            do {
                let hwEvent = EventEmitParams(
                    topic: norm.topic,
                    sourceService: params["source_service"]?.stringValue ?? "hw",
                    payload: norm.payload,
                    hubEpoch: params["hub_epoch"]?.uintValue,
                    seq: params["seq"]?.uintValue
                )
                _ = try dispatcher.handleHwInputKeyEvent(hwEvent)
            } catch {
                logError("hw_input_error", error, [:])
            }
            return
        }

        if norm.topic == configChangedTopic {
            var nextDiscoveredLayerIds = discoveredLayerIds
            var nextAuthOnline = authServiceOnline
            defer {
                discoveredLayerIds = nextDiscoveredLayerIds
                authServiceOnline = nextAuthOnline
            }
            _ = try host.processConfigNotification(
                serviceId: MacroDispatcher.canonicalServiceId,
                method: method,
                params: params,
                sync: .accepted,
                isRelevantKey: isMacrosRelevantConfigKey,
                onSelfEcho: { rev, published in
                    if published, let rev {
                        session.recordConfigFromDaemon(session.latestConfig.withConfigRev(rev))
                    }
                },
                onBeforeReloadCheck: { _ in
                    let discoveredAuth = try discoverAndSyncLayers(
                        client: host.client,
                        layerManager: layerManager,
                        defaultLayersById: defaultLayersById,
                        discoveredLayerIds: &nextDiscoveredLayerIds,
                        cachedState: cachedState,
                        replayCachedState: true,
                        errorEvent: "config_changed_discover_error",
                        logError: logError
                    )
                    nextAuthOnline = discoveredAuth
                    permissionRuntime.onAuthOnlineChanged(discoveredAuth)
                    if discoveredAuth {
                        try drainRuntimeOutbound(permissionRuntime, logError: logError)
                    }
                },
                onUnrelated: { rev, published in
                    if published {
                        session.recordConfigFromDaemon(session.latestConfig.withConfigRev(rev))
                    }
                },
                onReload: { change in
                    let synced = try syncConfigWithOwod(
                        client: host.client,
                        vault: vault,
                        dispatcher: dispatcher,
                        hidSource: hidSource,
                        logError: logError
                    )
                    session.recordConfigFromDaemon(synced)
                    return max(change?.configRev ?? 0, synced.configRev)
                },
                onReloadError: { _, error in
                    throw error
                }
            )
        }
    }

    @discardableResult
    private static func discoverAndSyncLayers<Transport: OwoCtlTransport>(
        client: OwoCtlClient<Transport>,
        layerManager: MacroLayerManager,
        defaultLayersById: [String: RegisteredMacroLayer],
        discoveredLayerIds: inout Set<String>,
        cachedState: [String: StateEntry],
        replayCachedState: Bool,
        errorEvent: String,
        logError: ErrorLogger
    ) throws -> Bool {
        let discovered: ServiceDiscoverResult
        do {
            discovered = try client.discoverServices()
        } catch let err as OwoCtlError {
            switch err {
            case .remoteError, .invalidParams:
                logError(errorEvent, err, [:])
                return false
            default:
                throw err
            }
        }

        let authOnline = discovered.products.contains { $0.online && $0.serviceId == "auth" }

        var nextDiscovered = Set<String>()
        var seenDefaultOverrides = Set<String>()
        var changedTriggerKeys = Set<String>()

        for product in discovered.products where product.online {
            let ownerPid = product.pid
                .flatMap { Int32(exactly: $0) }
                .flatMap { $0 > 0 ? $0 : nil }
            for spec in product.abilities.macroLayers {
                let existing = layerManager.registeredLayer(id: spec.layerId)
                let defaultLayer = defaultLayersById[spec.layerId]
                let triggerChanged = existing.map { $0.spec.whenState != spec.whenState } ?? false
                let definition = RegisteredMacroLayer(
                    spec: spec,
                    ownerPid: ownerPid,
                    bindings: existing?.bindings ?? defaultLayer?.bindings ?? [],
                    zeroDownLag: existing?.zeroDownLag ?? defaultLayer?.zeroDownLag ?? false
                )
                do {
                    try spec.validate()
                    if triggerChanged {
                        layerManager.unregisterLayer(id: spec.layerId)
                    }
                    try layerManager.registerLayer(definition)
                    if defaultLayer != nil {
                        seenDefaultOverrides.insert(spec.layerId)
                    } else {
                        nextDiscovered.insert(spec.layerId)
                    }
                    if existing == nil || triggerChanged {
                        changedTriggerKeys.insert(
                            stateCacheKey(serviceId: spec.whenState.serviceId, key: spec.whenState.key)
                        )
                    }
                } catch {
                    logError(
                        "layer_register_error",
                        error,
                        ["service_id": .string(product.serviceId), "layer_id": .string(spec.layerId)]
                    )
                }
            }
        }

        for staleId in discoveredLayerIds.subtracting(nextDiscovered) {
            layerManager.unregisterLayer(id: staleId)
        }
        discoveredLayerIds = nextDiscovered

        for (layerId, defaultDef) in defaultLayersById where !seenDefaultOverrides.contains(layerId) {
            if let current = layerManager.registeredLayer(id: layerId), current != defaultDef {
                let triggerChanged = current.spec.whenState != defaultDef.spec.whenState
                if triggerChanged {
                    layerManager.unregisterLayer(id: layerId)
                }
                do {
                    try layerManager.registerLayer(defaultDef)
                    if triggerChanged {
                        changedTriggerKeys.insert(
                            stateCacheKey(serviceId: defaultDef.spec.whenState.serviceId, key: defaultDef.spec.whenState.key)
                        )
                    }
                } catch {
                    logError("layer_register_error", error, ["layer_id": .string(layerId)])
                }
            }
        }

        if replayCachedState {
            for key in changedTriggerKeys {
                guard let entry = cachedState[key] else { continue }
                do {
                    try layerManager.applyStateEntry(entry)
                } catch {
                    logError(
                        "state_replay_error",
                        error,
                        ["service_id": .string(entry.serviceId), "key": .string(entry.key)]
                    )
                }
            }
        }
        return authOnline
    }
}
