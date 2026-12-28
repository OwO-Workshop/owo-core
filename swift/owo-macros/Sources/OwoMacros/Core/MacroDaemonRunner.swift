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

/// Use a separate client role so the daemon stays free to handle the forwarded request.
public func callMacrosControl(_ call: ServiceCallParams, socketPath: String? = nil) async throws -> [String: JSONValue] {
    try await withMacrosControlClient(socketPath: socketPath) { client in
        try client.callService(call)
    }
}

/// Sends a single `config.set` mutation over a separate client-role `owod.sock` connection so
/// the daemon receives `config.changed` and applies the authoritative revision asynchronously.
public func callMacrosConfigSet(
    key: String,
    value: JSONValue,
    expectedRev: UInt64? = nil,
    socketPath: String? = nil
) async throws -> [String: JSONValue] {
    try await withMacrosControlClient(socketPath: socketPath) { client in
        try client.setConfig(ConfigSetParams(
            entries: [ConfigSetEntry(key: key, value: value)],
            clientId: client.clientId,
            expectedRev: expectedRev
        ))
    }
}

private func withMacrosControlClient<T: Sendable>(
    socketPath: String?,
    _ body: @escaping @Sendable (OwoCtlClient<UnixSocketStream>) throws -> T
) async throws -> T {
    try await Task.detached(priority: .userInitiated) {
        let client = try OwoCtlClient.connect(path: socketPath)
        defer { client.close() }
        _ = try client.handshake(HelloParams(
            role: .client,
            client: ClientIdentity(
                serviceId: nil, version: "2.0.0", pid: UInt32(Darwin.getpid()),
                instanceId: "macros-studio-\(UUID().uuidString.lowercased())"
            )
        ))
        return try body(client)
    }.value
}

/// Thread-safe bridge connecting the background `MacroDaemonRunner` poll loop to an optional UI host
/// without ever touching `OwoCtlClient` off the daemon thread or calling `MainActor.assumeIsolated`
/// from background threads.
public final class MacroDaemonRuntimeBridge: @unchecked Sendable {
    private let lock = NSLock()
    private var pendingConfigUpdates: [String: JSONValue] = [:]
    private var _latestConfig: MacroLKGConfig = .default
    private var _isSyncedToOwod: Bool = false
    private var wakeHandler: (@Sendable () -> Void)?

    public var onPauseChanged: (@Sendable (Bool) -> Void)?
    public var onCaptured: KeybindCaptureController.CaptureHandler?
    public var onBindingsChanged: (@Sendable ([MacroBinding]) -> Void)?
    public var onDevicesChanged: (@Sendable ([HidDeviceInfo]) -> Void)?
    public var onInputObserved: (@Sendable (UnifiedInputEvent) -> Void)?
    public var onConnectionChanged: (@Sendable (Bool) -> Void)?
    public var onConfigUpdated: (@Sendable (MacroLKGConfig) -> Void)?
    public var onPermissionsUpdated: (@Sendable (MacroPermissionsSnapshot) -> Void)?

    public init() {}

    public var latestConfig: MacroLKGConfig {
        lock.lock()
        defer { lock.unlock() }
        return _latestConfig
    }

    public var isSyncedToOwod: Bool {
        lock.lock()
        defer { lock.unlock() }
        return _isSyncedToOwod
    }

    /// Applies a local setting change immediately to `dispatcher`, `hidSource`, and `vault` (`0600` LKG),
    /// and queues `config.set` for the daemon loop to push to `owod` when connected.
    public func applyLocalSetting(
        key: String,
        value: JSONValue,
        vault: MacroVault?,
        dispatcher: MacroDispatcher?,
        hidSource: HidKeypadSource?
    ) throws -> MacroLKGConfig {
        lock.lock()
        let base = _latestConfig
        lock.unlock()

        let updated = try base.updating(key: key, value: value, markStandaloneDirty: true)
        if let vault {
            try vault.saveLKGConfig(updated)
        }
        dispatcher?.updateTimingConfig(updated.timingConfig)
        hidSource?.setSeizeWootingUwU(updated.seizeWootingUwU)

        lock.lock()
        _latestConfig = updated
        pendingConfigUpdates[key] = value
        let cb = onConfigUpdated
        let wake = wakeHandler
        lock.unlock()
        cb?(updated)
        wake?()
        return updated
    }

    /// Wakes the daemon runner's blocking `poll(2)` loop immediately (e.g. on app shutdown).
    public func requestWake() {
        lock.lock()
        let wake = wakeHandler
        lock.unlock()
        wake?()
    }

    func setWakeHandler(_ handler: (@Sendable () -> Void)?) {
        lock.lock()
        wakeHandler = handler
        lock.unlock()
    }

    func recordConfigFromDaemon(_ config: MacroLKGConfig) {
        lock.lock()
        _latestConfig = config
        let cb = onConfigUpdated
        lock.unlock()
        cb?(config)
    }

    func recordConnectionChanged(_ connected: Bool) {
        lock.lock()
        _isSyncedToOwod = connected
        let cb = onConnectionChanged
        lock.unlock()
        cb?(connected)
    }

    func recordPermissionsFromDaemon(_ snapshot: MacroPermissionsSnapshot) {
        lock.lock()
        let cb = onPermissionsUpdated
        lock.unlock()
        cb?(snapshot)
    }

    func drainPendingConfigEntries() -> [ConfigSetEntry] {
        lock.lock()
        defer { lock.unlock() }
        guard !pendingConfigUpdates.isEmpty else { return [] }
        let entries = pendingConfigUpdates.keys.sorted().compactMap { key in
            pendingConfigUpdates[key].map { ConfigSetEntry(key: key, value: $0) }
        }
        pendingConfigUpdates.removeAll()
        return entries
    }

    func requeuePendingConfigEntries(_ entries: [ConfigSetEntry]) {
        lock.lock()
        for entry in entries where pendingConfigUpdates[entry.key] == nil {
            pendingConfigUpdates[entry.key] = entry.value
        }
        lock.unlock()
    }
}

private struct HotkeySourceBox: @unchecked Sendable {
    let source: GlobalHotkeySource
    init(_ source: GlobalHotkeySource) { self.source = source }
}

/// Lock-guarded bounded FIFO bridging background `CGEventTap` / `IOHIDManager` callbacks to the
/// daemon poll loop so `OwoCtlClient` is never touched from a `CFRunLoop` thread.
private final class InputEventQueue: @unchecked Sendable {
    private let lock = NSLock()
    private let capacity: Int
    private var buffer: [UnifiedInputEvent] = []

    init(capacity: Int = 1024) {
        self.capacity = capacity
    }

    func push(_ event: UnifiedInputEvent) {
        lock.lock()
        if buffer.count >= capacity {
            buffer.removeFirst()
        }
        buffer.append(event)
        lock.unlock()
    }

    func drain() -> [UnifiedInputEvent] {
        lock.lock()
        defer { lock.unlock() }
        guard !buffer.isEmpty else { return [] }
        let items = buffer
        buffer.removeAll(keepingCapacity: true)
        return items
    }
}

/// Runs `GlobalHotkeySource` and optional `HidKeypadSource` independently on a dedicated `Thread`
/// with an active `CFRunLoop`. Stays alive even when permissions start denied and live auto-rearms
/// via `rearmNow()`, `com.apple.accessibility.api`, `didBecomeActive`, and a `1 s` unarmed timer
/// that invalidates itself for 0% idle CPU once armed.
final class DaemonInputLoop: @unchecked Sendable {
    typealias ErrorLogger = @Sendable (String, Error, [String: JSONValue]) -> Void
    typealias ArmingStateHandler = @Sendable (_ hotkeyArmed: Bool, _ hidArmed: Bool, _ hidRequiresRestart: Bool) -> Void
    static let accessibilityNotificationName = Notification.Name("com.apple.accessibility.api")

    private final class DistributedNotificationTarget: NSObject, @unchecked Sendable {
        let onFire: @Sendable () -> Void
        init(onFire: @escaping @Sendable () -> Void) { self.onFire = onFire }
        @objc func handleNotification(_ note: Notification) { onFire() }
    }

    private final class State: @unchecked Sendable {
        let lock = NSLock()
        let startedSem = DispatchSemaphore(value: 0)
        let exitedSem = DispatchSemaphore(value: 0)
        let hotkeySource: GlobalHotkeySource
        let hidSource: HidKeypadSource?
        let rearmIntervalSec: TimeInterval
        let onEvent: @Sendable (UnifiedInputEvent) -> Void
        let onDevicesChanged: @Sendable ([HidDeviceInfo]) -> Void
        let onArmingStateChanged: ArmingStateHandler?
        let onArmingPassCompleted: (@Sendable () -> Void)?
        let onError: ErrorLogger
        var runLoop: CFRunLoop?
        var unarmedTimer: CFRunLoopTimer?
        var threadStarted = false
        var stopped = false
        var hotkeyArmed = false
        var hidArmed = false
        var hidRequiresRestart = false
        var lastHotkeyErrorEvent: String?
        var lastHidErrorEvent: String?

        init(
            hotkeySource: GlobalHotkeySource,
            hidSource: HidKeypadSource?,
            rearmIntervalSec: TimeInterval,
            onEvent: @escaping @Sendable (UnifiedInputEvent) -> Void,
            onDevicesChanged: @escaping @Sendable ([HidDeviceInfo]) -> Void,
            onArmingStateChanged: ArmingStateHandler?,
            onArmingPassCompleted: (@Sendable () -> Void)?,
            onError: @escaping ErrorLogger
        ) {
            self.hotkeySource = hotkeySource
            self.hidSource = hidSource
            self.rearmIntervalSec = rearmIntervalSec
            self.onEvent = onEvent
            self.onDevicesChanged = onDevicesChanged
            self.onArmingStateChanged = onArmingStateChanged
            self.onArmingPassCompleted = onArmingPassCompleted
            self.onError = onError
        }
    }

    private let state: State
    private let distributedNotificationCenter: NotificationCenter?
    private let appNotificationCenter: NotificationCenter?
    private let observerLock = NSLock()
    private var axObserverToken: NSObjectProtocol?
    private var axDistributedTarget: DistributedNotificationTarget?
    private var appActiveObserverToken: NSObjectProtocol?

    init(
        hotkeySource: GlobalHotkeySource,
        hidSource: HidKeypadSource?,
        rearmIntervalSec: TimeInterval = 1.0,
        distributedNotificationCenter: NotificationCenter? = DistributedNotificationCenter.default(),
        appNotificationCenter: NotificationCenter? = NotificationCenter.default,
        onEvent: @escaping @Sendable (UnifiedInputEvent) -> Void,
        onDevicesChanged: @escaping @Sendable ([HidDeviceInfo]) -> Void,
        onArmingStateChanged: ArmingStateHandler? = nil,
        onArmingPassCompleted: (@Sendable () -> Void)? = nil,
        onError: @escaping ErrorLogger
    ) {
        self.state = State(
            hotkeySource: hotkeySource,
            hidSource: hidSource,
            rearmIntervalSec: max(0.01, rearmIntervalSec),
            onEvent: onEvent,
            onDevicesChanged: onDevicesChanged,
            onArmingStateChanged: onArmingStateChanged,
            onArmingPassCompleted: onArmingPassCompleted,
            onError: onError
        )
        self.distributedNotificationCenter = distributedNotificationCenter
        self.appNotificationCenter = appNotificationCenter
    }

    deinit {
        stop()
    }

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

    var armingState: (hotkeyArmed: Bool, hidArmed: Bool, hidRequiresRestart: Bool) {
        state.lock.lock()
        defer { state.lock.unlock() }
        return (state.hotkeyArmed, state.hidArmed, state.hidRequiresRestart)
    }

    func start() {
        state.lock.lock()
        if state.threadStarted || state.stopped {
            state.lock.unlock()
            return
        }
        state.threadStarted = true
        state.lock.unlock()

        installObservers()

        let shared = state
        let thread = Thread {
            Self.runWorker(state: shared)
        }
        thread.name = "owo-macros.input-runloop"
        thread.qualityOfService = .userInteractive
        thread.start()
        shared.startedSem.wait()
    }

    /// Triggers an immediate zero-restart re-arm attempt on the `owo-macros.input-runloop` thread.
    func rearmNow() {
        state.lock.lock()
        let rl = state.runLoop
        let isStopped = state.stopped
        state.lock.unlock()
        guard let rl, !isStopped else { return }
        let shared = state
        CFRunLoopPerformBlock(rl, CFRunLoopMode.commonModes.rawValue) {
            Self.attemptArming(state: shared, on: rl)
        }
        CFRunLoopWakeUp(rl)
    }

    func stop() {
        removeObservers()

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

    private func installObservers() {
        observerLock.lock()
        defer { observerLock.unlock() }
        let handleAccessibilityChange: @Sendable () -> Void = { [weak self] in
            self?.rearmNow()
            // macOS posts com.apple.accessibility.api slightly before AXIsProcessTrusted() flips.
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + .milliseconds(250)) { [weak self] in
                self?.rearmNow()
            }
        }
        if let distCenter = distributedNotificationCenter as? DistributedNotificationCenter, axDistributedTarget == nil {
            let target = DistributedNotificationTarget(onFire: handleAccessibilityChange)
            distCenter.addObserver(
                target,
                selector: #selector(DistributedNotificationTarget.handleNotification(_:)),
                name: Self.accessibilityNotificationName,
                object: nil,
                suspensionBehavior: .deliverImmediately
            )
            axDistributedTarget = target
        } else if let distCenter = distributedNotificationCenter, axObserverToken == nil {
            axObserverToken = distCenter.addObserver(
                forName: Self.accessibilityNotificationName,
                object: nil,
                queue: nil
            ) { _ in
                handleAccessibilityChange()
            }
        }
        if let appCenter = appNotificationCenter, appActiveObserverToken == nil {
            appActiveObserverToken = appCenter.addObserver(
                forName: NSApplication.didBecomeActiveNotification,
                object: nil,
                queue: nil
            ) { [weak self] _ in
                self?.rearmNow()
            }
        }
    }

    private func removeObservers() {
        observerLock.lock()
        let axTok = axObserverToken
        let axTarget = axDistributedTarget
        let appTok = appActiveObserverToken
        axObserverToken = nil
        axDistributedTarget = nil
        appActiveObserverToken = nil
        observerLock.unlock()
        if let axTarget {
            distributedNotificationCenter?.removeObserver(axTarget)
        }
        if let axTok {
            distributedNotificationCenter?.removeObserver(axTok)
        }
        if let appTok {
            appNotificationCenter?.removeObserver(appTok)
        }
    }

    private static func attemptArming(state: State, on rl: CFRunLoop) {
        state.lock.lock()
        if state.stopped {
            state.lock.unlock()
            return
        }
        var hotkeyArmed = state.hotkeyArmed
        var hidArmed = state.hidArmed
        var hidRequiresRestart = state.hidRequiresRestart
        let prevHotkeyArmed = hotkeyArmed
        let prevHidArmed = hidArmed
        let prevHidRequiresRestart = hidRequiresRestart
        var lastHotkeyErr = state.lastHotkeyErrorEvent
        var lastHidErr = state.lastHidErrorEvent
        state.lock.unlock()

        // Detect live permission revocation so the loop tears down dead taps and resumes auto-rearming.
        if hotkeyArmed && !state.hotkeySource.isAccessibilityTrusted() {
            state.hotkeySource.stop()
            hotkeyArmed = false
            lastHotkeyErr = nil
        }

        if !hotkeyArmed {
            do {
                try state.hotkeySource.start(handler: state.onEvent)
                hotkeyArmed = true
                lastHotkeyErr = nil
            } catch let err as GlobalHotkeyError {
                let eventName: String
                switch err {
                case .accessibilityPermissionDenied:
                    eventName = "accessibility_denied"
                case .eventTapCreationFailed:
                    eventName = "event_tap_failed"
                }
                if lastHotkeyErr != eventName {
                    lastHotkeyErr = eventName
                    state.onError(eventName, err, [:])
                }
            } catch {
                if lastHotkeyErr != "hotkey_start_error" {
                    lastHotkeyErr = "hotkey_start_error"
                    state.onError("hotkey_start_error", error, [:])
                }
            }
        }

        if let hidSource = state.hidSource {
            if hidArmed && hidSource.inputMonitoringAccessStatus() != .granted {
                hidSource.stop()
                hidArmed = false
                hidRequiresRestart = false
                lastHidErr = nil
            }
            if !hidArmed {
                do {
                    try hidSource.start(onEvent: state.onEvent, onDevicesChanged: state.onDevicesChanged)
                    hidArmed = true
                    hidRequiresRestart = false
                    lastHidErr = nil
                } catch let err as HidKeypadError {
                    let eventName: String
                    switch err {
                    case .inputMonitoringPermissionDenied:
                        eventName = "input_monitoring_denied"
                        // macOS 15 can cache an earlier Input Monitoring denial even after TCC reports granted.
                        if hidSource.inputMonitoringAccessStatus() == .granted {
                            hidRequiresRestart = true
                        }
                    case .hidManagerOpenFailed:
                        eventName = "hid_open_failed"
                    }
                    if lastHidErr != eventName {
                        lastHidErr = eventName
                        state.onError(eventName, err, [:])
                    }
                } catch {
                    if lastHidErr != "hid_start_error" {
                        lastHidErr = "hid_start_error"
                        state.onError("hid_start_error", error, [:])
                    }
                }
            }
        }

        let needsRearmTimer = !hotkeyArmed || (state.hidSource != nil && !hidArmed && !hidRequiresRestart)

        state.lock.lock()
        state.hotkeyArmed = hotkeyArmed
        state.hidArmed = hidArmed
        state.hidRequiresRestart = hidRequiresRestart
        state.lastHotkeyErrorEvent = lastHotkeyErr
        state.lastHidErrorEvent = lastHidErr

        if !needsRearmTimer {
            if let timer = state.unarmedTimer {
                CFRunLoopTimerInvalidate(timer)
                state.unarmedTimer = nil
            }
        } else if state.unarmedTimer == nil && !state.stopped {
            let interval = state.rearmIntervalSec
            let timer = CFRunLoopTimerCreateWithHandler(
                kCFAllocatorDefault,
                CFAbsoluteTimeGetCurrent() + interval,
                interval,
                0,
                0
            ) { _ in
                Self.attemptArming(state: state, on: rl)
            }
            if let timer {
                CFRunLoopAddTimer(rl, timer, .commonModes)
                state.unarmedTimer = timer
            }
        }
        state.lock.unlock()

        if hotkeyArmed != prevHotkeyArmed || hidArmed != prevHidArmed || hidRequiresRestart != prevHidRequiresRestart {
            state.onArmingStateChanged?(hotkeyArmed, hidArmed, hidRequiresRestart)
        }
        state.onArmingPassCompleted?()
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

        attemptArming(state: state, on: rl)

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
    public static let themeChangedTopic = "owo.theme.changed"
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
        appleEventsStatusChecker: MacroPermissionCoordinator.AppleEventsStatusChecker = { AppleEventsPreflight.checkStatus() },
        socketPath: String? = try? resolveSocketPath(),
        verifySocket: (String) -> Bool = { (try? verifySocketFile($0)) != nil },
        redactPath: (String) -> String = { $0 }
    ) -> [String: JSONValue] {
        let accessibilityTrusted = hotkeySource.isAccessibilityTrusted()
        let inputMonitoringStatus = hidSource.inputMonitoringAccessStatus()
        let inputMonitoringTrusted = inputMonitoringStatus == .granted
        let automationStatus = appleEventsStatusChecker()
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

    private struct ConnectedSession {
        let client: OwoCtlClient<UnixSocketStream>
        let hello: HelloResult
        let reg: RegisterResult
        let watchSnapshot: [StateEntry]
    }

    private final class PendingPermissionsPublish: @unchecked Sendable {
        private let lock = NSLock()
        private var pending: MacroPermissionsSnapshot?

        func set(_ snapshot: MacroPermissionsSnapshot) {
            lock.lock()
            pending = snapshot
            lock.unlock()
        }

        func setIfEmpty(_ snapshot: MacroPermissionsSnapshot) {
            lock.lock()
            if pending == nil {
                pending = snapshot
            }
            lock.unlock()
        }

        func take() -> MacroPermissionsSnapshot? {
            lock.lock()
            defer { lock.unlock() }
            let snap = pending
            pending = nil
            return snap
        }
    }

    private final class ReconnectWakeFlag: @unchecked Sendable {
        private let lock = NSLock()
        private var triggered = false

        func mark() {
            lock.lock()
            triggered = true
            lock.unlock()
        }

        func consume() -> Bool {
            lock.lock()
            defer { lock.unlock() }
            let was = triggered
            triggered = false
            return was
        }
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

    /// Publishes `permissions` to `owod` `StateTable` and, when `auth` is online, forwards live
    /// TCC status to `owo-authd` via `auth.perm_report`.
    private static func publishAndReportPermissions(
        _ snapshot: MacroPermissionsSnapshot,
        to client: OwoCtlClient<UnixSocketStream>,
        authServiceOnline: Bool,
        authPermLatch: AuthPermReportLatch,
        logError: ErrorLogger
    ) throws {
        try publishPermissions(snapshot, to: client)
        if authServiceOnline {
            try reportPermissionsToAuthd(
                snapshot,
                to: client,
                latch: authPermLatch,
                logError: logError
            )
        }
    }

    /// Reports live non-prompting TCC status to `owo-authd` via `auth.perm_report` using its
    /// exact canonical `PermReportRequest` schema (`bundle_id` + `permissions[{permission, status}]`).
    /// Fails soft on `OwoCtlError.remoteError` (e.g. `auth` restarting) while propagating transport errors.
    private static func reportPermissionsToAuthd<Transport: OwoCtlTransport>(
        _ snapshot: MacroPermissionsSnapshot,
        to client: OwoCtlClient<Transport>,
        latch: AuthPermReportLatch,
        logError: ErrorLogger
    ) throws {
        guard let prepared = latch.prepareIfChanged(
            bundleId: MacroPermissionId.canonicalBundleId,
            snapshot: snapshot
        ) else {
            return
        }
        let params = ServiceCallParams(
            serviceId: AuthPermReport.serviceId,
            action: AuthPermReport.action,
            arguments: prepared.arguments,
            callStack: [MacroDispatcher.canonicalServiceId]
        )
        do {
            _ = try client.callService(params)
            latch.markReported(prepared.token)
        } catch OwoCtlError.remoteError(let errObj) {
            logError("auth_perm_report_error", OwoCtlError.remoteError(errObj), [:])
        }
    }

    private static func connectAndRegister(
        socketPath: String,
        dispatcher: MacroDispatcher,
        permissionsSnapshot: MacroPermissionsSnapshot,
        capabilities: [String] = ["commands", "events", "state"]
    ) throws -> ConnectedSession {
        let client = try OwoCtlClient.connect(path: socketPath)
        do {
            let pid = UInt32(Darwin.getpid())
            let hello = try client.handshake(HelloParams(
                role: .product,
                client: ClientIdentity(
                    serviceId: MacroDispatcher.canonicalServiceId,
                    version: "2.0.0",
                    pid: pid,
                    instanceId: "macros-\(pid)"
                ),
                capabilities: capabilities
            ))

            let manifest = MacroDispatcher.defaultAbilityManifest()
            let reg = try client.register(RegisterParams(
                serviceId: MacroDispatcher.canonicalServiceId,
                version: "2.0.0",
                pid: pid,
                capabilities: capabilities,
                abilities: manifest
            ))

            try publishPause(dispatcher.isPaused, to: client)
            try publishPermissions(permissionsSnapshot, to: client)
            _ = try client.subscribeEvents(EventSubscribeParams(topics: [
                HwInputKeyParser.topicName,
                configChangedTopic,
                themeChangedTopic,
            ]))
            let watchRes = try client.watchState(StateWatchParams())
            return ConnectedSession(client: client, hello: hello, reg: reg, watchSnapshot: watchRes.snapshot)
        } catch {
            client.close()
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
        authPermLatch: AuthPermReportLatch,
        initialLKG: MacroLKGConfig,
        syncConfig: Bool,
        runtimeBridge: MacroDaemonRuntimeBridge?,
        logError: ErrorLogger
    ) throws -> ConnectedSession {
        let session = try connectAndRegister(
            socketPath: socketPath,
            dispatcher: dispatcher,
            permissionsSnapshot: permissionsSnapshot
        )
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
            authPermLatch.reset()
            if discoveredAuthOnline {
                try reportPermissionsToAuthd(
                    permissionsSnapshot,
                    to: session.client,
                    latch: authPermLatch,
                    logError: logError
                )
            }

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

            if syncConfig {
                let synced = try syncConfigWithOwod(
                    client: session.client,
                    vault: vault,
                    dispatcher: dispatcher,
                    hidSource: hidSource,
                    logError: logError
                )
                runtimeBridge?.recordConfigFromDaemon(synced)
            } else {
                let hinted = applyHelloThemeHint(session.hello.snapshot.themePreset, to: initialLKG)
                if hinted != initialLKG {
                    runtimeBridge?.recordConfigFromDaemon(hinted)
                }
            }
            return session
        } catch {
            session.client.close()
            throw error
        }
    }

    /// Applies an incoming `owo.theme.changed` payload dictionary onto `baseConfig`,
    /// treating `biome` / `display.biome` as authoritative and falling back to legacy `palette`
    /// only when no biome key is present.
    public static func applyThemeChangedPayload(
        _ payload: [String: JSONValue],
        baseConfig: MacroLKGConfig
    ) -> MacroLKGConfig {
        let biome = MacroLKGConfig.nonEmptyTrimmed(payload["biome"]?.stringValue)
            ?? MacroLKGConfig.parseDisplayBiome(in: payload)
            ?? MacroLKGConfig.nonEmptyTrimmed(payload["palette"]?.stringValue)
        return baseConfig.withDisplayTheme(biome: biome)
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
        if let localLKG, !localLKG.standaloneDirtyKeys.isEmpty {
            let plan = MacroLKGConfig.reconcileStandalone(localLKG: localLKG, remoteConfigResult: rawRemote)
            if !plan.entriesToSeed.isEmpty {
                do {
                    _ = try client.setConfig(ConfigSetParams(
                        entries: plan.entriesToSeed,
                        clientId: client.clientId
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

    static func pollTimeoutMs(
        dispatcher: MacroDispatcher,
        nowMs: UInt64,
        reconnectDeadlineMs: UInt64?
    ) -> Int32 {
        var earliest = dispatcher.nextDeadlineMs(nowMs: nowMs)
        if let reconnectDeadlineMs {
            let reconnectWait = reconnectDeadlineMs > nowMs ? (reconnectDeadlineMs - nowMs) : 0
            earliest = earliest.map { min($0, reconnectWait) } ?? reconnectWait
        }
        guard let waitMs = earliest else { return -1 }
        return Int32(min(waitMs, UInt64(Int32.max)))
    }

    /// Runs the live `owo-macrosd` session against `socketPath` with optional standalone LKG fallback,
    /// `IOHIDManager` USB keypad ingestion, live auto-rearming `DaemonInputLoop`, background `ReconnectMachine`
    /// with directory/wake acceleration, and live `config.changed` / `permissions` sync.
    public static func run(
        socketPath: String,
        once: Bool,
        hotkeySource: GlobalHotkeySource = CGEventTapHotkeySource(),
        hidSource: HidKeypadSource? = nil,
        baseBindings: [MacroBinding] = MacroDispatcher.defaultBaseBindings(),
        vault: MacroVault? = nil,
        actionExecutor: MacroActionExecutor = SystemMacroActionExecutor(),
        standaloneFallback: Bool = false,
        reconnectOnDisconnect: Bool = false,
        syncConfigOnConnect: Bool = false,
        seedWootingDefaultsIfMissing: Bool = false,
        guiCapable: Bool = false,
        appleEventsStatusChecker: @escaping MacroPermissionCoordinator.AppleEventsStatusChecker = { AppleEventsPreflight.checkStatus() },
        openSettingsURL: @escaping MacroPermissionCoordinator.OpenSettingsHandler = { _ in false },
        activateAppBeforePrompt: @escaping MacroPermissionCoordinator.ActivateAppHandler = {},
        rearmIntervalSec: TimeInterval = 1.0,
        distributedNotificationCenter: NotificationCenter? = DistributedNotificationCenter.default(),
        appNotificationCenter: NotificationCenter? = NotificationCenter.default,
        wakeNotificationCenter: NotificationCenter? = nil,
        onPanelOpen: MacroDispatcher.PanelHook? = nil,
        onPanelOpenTab: MacroDispatcher.PanelOpenTabHook? = nil,
        onPanelClose: MacroDispatcher.PanelHook? = nil,
        onRelaunch: MacroDispatcher.RelaunchHandler? = nil,
        runtimeBridge: MacroDaemonRuntimeBridge? = nil,
        shouldContinue: (@Sendable () -> Bool)? = nil,
        onDispatcherReady: (@Sendable (MacroDispatcher) -> Void)? = nil,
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
                var loadedLKG = try vault.loadLKGConfig() ?? .default
                if let globalBiome = vault.loadGlobalDisplayConfig() {
                    loadedLKG = loadedLKG.withDisplayTheme(biome: globalBiome)
                }
                initialLKG = loadedLKG
                if seedWootingDefaultsIfMissing {
                    initialBindings = try vault.loadOrSeedDefaultBindings()
                } else {
                    initialBindings = try vault.loadBindings() ?? baseBindings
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

        let clock = UptimeClock()
        let wakePipe: WakePipe
        do {
            wakePipe = try WakePipe()
        } catch {
            logError("wake_pipe_init_error", error, [:])
            return 1
        }
        defer { wakePipe.close() }
        runtimeBridge?.setWakeHandler { wakePipe.signal() }
        defer { runtimeBridge?.setWakeHandler(nil) }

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
        let authPermLatch = AuthPermReportLatch()
        var activeClient: OwoCtlClient<UnixSocketStream>? = nil
        var reconnectMachine = ReconnectMachine(
            seed: UInt64(Darwin.getpid()) ^ 0x4D41_4352_4F53
        )
        var nextReconnectAtMs: UInt64 = 0
        var startedInStandalone = false

        let switchableSink = SwitchableControlPlaneSink(initial: StandaloneControlPlaneSink())
        let gestureEngine = GestureEngine(config: initialLKG.timingConfig)
        let dispatcher = MacroDispatcher(
            clock: clock,
            gestureEngine: gestureEngine,
            layerManager: layerManager,
            baseBindings: initialBindings,
            sink: switchableSink,
            actionExecutor: actionExecutor,
            vault: vault,
            onCaptured: runtimeBridge?.onCaptured,
            onPanelOpen: onPanelOpen,
            onPanelClose: onPanelClose,
            onDispatchError: { binding, error in
                logError("dispatch_error", error, ["binding_id": .string(binding.id)])
            }
        )
        dispatcher.onPanelOpenTab = onPanelOpenTab
        dispatcher.onRelaunch = onRelaunch
        dispatcher.onDeadlineChanged = { wakePipe.signal() }
        defer { dispatcher.onDeadlineChanged = nil }

        let hotkeyBox = HotkeySourceBox(hotkeySource)
        let pendingPermissions = PendingPermissionsPublish()
        let permissionCoordinator = MacroPermissionCoordinator(
            hotkeySource: hotkeySource,
            hidSource: hidSource,
            clock: clock,
            guiCapable: guiCapable,
            appleEventsStatusChecker: appleEventsStatusChecker,
            hasDeviceBindings: { [weak dispatcher] in
                dispatcher?.currentBindings().contains(where: { $0.enabled && $0.trigger?.scope == .device }) ?? false
            },
            openSettingsURL: openSettingsURL,
            activateAppBeforePrompt: activateAppBeforePrompt,
            onSnapshotChanged: { snapshot in
                pendingPermissions.set(snapshot)
                wakePipe.signal()
                runtimeBridge?.recordPermissionsFromDaemon(snapshot)
            }
        )

        dispatcher.devicesProvider = { [hidSource] in
            hidSource?.connectedDevices() ?? []
        }
        dispatcher.trustStatusProvider = { [hotkeyBox, hidSource] in
            (
                accessibility: hotkeyBox.source.isAccessibilityTrusted(),
                inputMonitoring: hidSource?.isInputMonitoringTrusted() ?? hotkeyBox.source.isInputMonitoringTrusted()
            )
        }
        dispatcher.permissionsSnapshotProvider = {
            permissionCoordinator.currentSnapshot()
        }
        dispatcher.onRequestPermission = { permission, mode in
            permissionCoordinator.requestPermission(permission: permission, mode: mode)
        }
        dispatcher.onPermissionRequired = { permission in
            _ = permissionCoordinator.handleActionTimeMissingPermission(permission)
        }
        dispatcher.onBindingsChanged = { [hotkeyBox, weak dispatcher, runtimeBridge] updated in
            if let shortcuts = dispatcher?.globalSwallowedShortcuts() {
                hotkeyBox.source.updateSwallowedShortcuts(shortcuts)
            }
            _ = permissionCoordinator.refreshAndNotifyIfChanged()
            runtimeBridge?.onBindingsChanged?(updated)
        }
        hotkeySource.updateSwallowedShortcuts(dispatcher.globalSwallowedShortcuts())
        hidSource?.setSeizeWootingUwU(initialLKG.seizeWootingUwU)
        runtimeBridge?.recordConfigFromDaemon(initialLKG)
        let initialPermissions = permissionCoordinator.refreshAndNotifyIfChanged(force: true)
        _ = pendingPermissions.take()

        func demoteToStandalone(closing client: OwoCtlClient<UnixSocketStream>, error: OwoCtlError? = nil) {
            client.close()
            activeClient = nil
            authServiceOnline = false
            authPermLatch.reset()
            switchableSink.replace(with: StandaloneControlPlaneSink())
            runtimeBridge?.recordConnectionChanged(false)
            if let error {
                if let delayMs = reconnectMachine.onError(error) {
                    nextReconnectAtMs = clock.nowMs() &+ delayMs
                } else {
                    logError("reconnect_security_halted", error, [:])
                }
            } else {
                let delayMs = reconnectMachine.onFailure()
                nextReconnectAtMs = clock.nowMs() &+ delayMs
            }
        }

        // Attempt initial connection to `owod.sock` (transactional: never leaves half-open `activeClient`).
        do {
            reconnectMachine.onConnectStart()
            let session = try establishConnectedSession(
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
                authPermLatch: authPermLatch,
                initialLKG: initialLKG,
                syncConfig: syncConfigOnConnect || !initialLKG.standaloneDirtyKeys.isEmpty,
                runtimeBridge: runtimeBridge,
                logError: logError
            )
            reconnectMachine.onHandshakeComplete()
            activeClient = session.client
            switchableSink.replace(with: OwoCtlControlPlaneSink(client: session.client))
            runtimeBridge?.recordConnectionChanged(true)

            if once {
                printJSON([
                    "ok": .bool(true),
                    "registered": .bool(session.reg.registered),
                    "service_id": .string(session.reg.serviceId),
                    "registry_rev": .int(Int64(clamping: session.reg.registryRev)),
                ])
                session.client.close()
                activeClient = nil
                return 0
            }
        } catch let err as OwoCtlError {
            if !once && standaloneFallback && !isSecurityError(err) {
                startedInStandalone = true
                runtimeBridge?.recordConnectionChanged(false)
                logError("standalone_fallback", err, [:])
                let delayMs = reconnectMachine.onError(err) ?? 0
                nextReconnectAtMs = clock.nowMs() &+ delayMs
            } else {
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
            activeClient?.close()
        }

        let inputQueue = InputEventQueue()
        let inputLoop = DaemonInputLoop(
            hotkeySource: hotkeySource,
            hidSource: hidSource,
            rearmIntervalSec: rearmIntervalSec,
            distributedNotificationCenter: distributedNotificationCenter,
            appNotificationCenter: appNotificationCenter,
            onEvent: { event in
                inputQueue.push(event)
                wakePipe.signal()
            },
            onDevicesChanged: { devices in
                runtimeBridge?.onDevicesChanged?(devices)
            },
            onArmingStateChanged: { [weak dispatcher] hotkeyArmed, _, hidRequiresRestart in
                permissionCoordinator.updateHidRequiresRestart(hidRequiresRestart)
                if hotkeyArmed {
                    dispatcher?.retryPendingPermissionActionsIfTrusted()
                }
            },
            onArmingPassCompleted: {
                _ = permissionCoordinator.refreshAndNotifyIfChanged()
            },
            onError: logError
        )
        permissionCoordinator.setRearmHandler { [weak inputLoop] in
            inputLoop?.rearmNow()
        }
        defer { permissionCoordinator.setRearmHandler(nil) }
        inputLoop.start()
        defer { inputLoop.stop() }
        if let hidSource {
            runtimeBridge?.onDevicesChanged?(hidSource.connectedDevices())
        }

        let reconnectWakeFlag = ReconnectWakeFlag()
        let dirWatcher = SocketDirectoryWatcher(
            socketPath: socketPath,
            queueLabel: "dev.owo.macros.socket-dir-watcher"
        ) {
            reconnectWakeFlag.mark()
            wakePipe.signal()
        }
        dirWatcher.start()
        defer { dirWatcher.stop() }

        let wakeObserverToken = wakeNotificationCenter?.addObserver(
            forName: NSWorkspace.didWakeNotification,
            object: nil,
            queue: nil
        ) { _ in
            reconnectWakeFlag.mark()
            wakePipe.signal()
        }
        defer {
            if let wakeObserverToken {
                wakeNotificationCenter?.removeObserver(wakeObserverToken)
            }
        }

        onDispatcherReady?(dispatcher)

        while true {
            // Drain before inspecting shutdown/queues/flags/deadlines so concurrent producers cannot lose a wakeup.
            wakePipe.drain()
            guard shouldContinue?() ?? true else { break }

            for inputEvent in inputQueue.drain() {
                runtimeBridge?.onInputObserved?(inputEvent)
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
            if let client = activeClient, let bridge = runtimeBridge {
                let entries = bridge.drainPendingConfigEntries()
                if !entries.isEmpty {
                    do {
                        _ = try client.setConfig(ConfigSetParams(entries: entries, clientId: client.clientId))
                        let cleaned = bridge.latestConfig.clearingStandaloneDirtyKeys()
                        if let vault {
                            try? vault.saveLKGConfig(cleaned)
                        }
                        bridge.recordConfigFromDaemon(cleaned)
                    } catch {
                        bridge.requeuePendingConfigEntries(entries)
                        logError("config_push_error", error, [:])
                    }
                }
            }

            // Flush any updated `permissions` StateTable snapshot and report to `owo-authd` on the daemon loop thread.
            if let client = activeClient, let updatedPermissions = pendingPermissions.take() {
                do {
                    try publishAndReportPermissions(
                        updatedPermissions,
                        to: client,
                        authServiceOnline: authServiceOnline,
                        authPermLatch: authPermLatch,
                        logError: logError
                    )
                } catch OwoCtlError.remoteError(let errObj) {
                    logError("permissions_publish_error", OwoCtlError.remoteError(errObj), [:])
                } catch {
                    pendingPermissions.setIfEmpty(updatedPermissions)
                    logError("permissions_publish_error", error, [:])
                    if reconnectOnDisconnect || startedInStandalone {
                        demoteToStandalone(closing: client, error: error as? OwoCtlError)
                        continue
                    }
                }
            }

            // Standalone mode: honor `SocketDirectoryWatcher` / `didWakeNotification` hooks and attempt background promotion.
            guard let client = activeClient else {
                if reconnectWakeFlag.consume(), !reconnectMachine.isSecurityHalted {
                    reconnectMachine.onDirEvent()
                    if let jitterMs = reconnectMachine.nextWakeJitterMs() {
                        nextReconnectAtMs = min(nextReconnectAtMs, clock.nowMs() &+ jitterMs)
                    }
                }
                if !reconnectMachine.isSecurityHalted && clock.nowMs() >= nextReconnectAtMs {
                    reconnectMachine.onConnectStart()
                    do {
                        let permSnapshot = permissionCoordinator.refreshAndNotifyIfChanged()
                        _ = pendingPermissions.take()
                        let session = try establishConnectedSession(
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
                            authPermLatch: authPermLatch,
                            initialLKG: runtimeBridge?.latestConfig ?? initialLKG,
                            syncConfig: true,
                            runtimeBridge: runtimeBridge,
                            logError: logError
                        )
                        reconnectMachine.onHandshakeComplete()
                        activeClient = session.client
                        switchableSink.replace(with: OwoCtlControlPlaneSink(client: session.client))
                        runtimeBridge?.recordConnectionChanged(true)
                        continue
                    } catch let err as OwoCtlError {
                        if let delayMs = reconnectMachine.onError(err) {
                            nextReconnectAtMs = clock.nowMs() &+ delayMs
                        } else {
                            logError("reconnect_security_halted", err, [:])
                        }
                    } catch {
                        let delayMs = reconnectMachine.onFailure()
                        nextReconnectAtMs = clock.nowMs() &+ delayMs
                    }
                }
                let timeoutMs = pollTimeoutMs(
                    dispatcher: dispatcher,
                    nowMs: clock.nowMs(),
                    reconnectDeadlineMs: reconnectMachine.isSecurityHalted ? nil : nextReconnectAtMs
                )
                onPollWait?(timeoutMs)
                do {
                    _ = try pollSocketOrWake(socketFD: nil, wakePipe: wakePipe, timeoutMs: timeoutMs)
                } catch {
                    logError("wake_poll_error", error, [:])
                    return 1
                }
                continue
            }

            let frame: WireFrame
            do {
                let timeoutMs: Int32
                if !client.hasBufferedIncoming {
                    timeoutMs = pollTimeoutMs(
                        dispatcher: dispatcher,
                        nowMs: clock.nowMs(),
                        reconnectDeadlineMs: nil
                    )
                    onPollWait?(timeoutMs)
                } else {
                    timeoutMs = 0
                }
                guard let nextFrame = try waitForFrameOrWake(
                    client: client,
                    wakePipe: wakePipe,
                    timeoutMs: timeoutMs
                ) else {
                    continue
                }
                guard shouldContinue?() ?? true else { break }
                frame = nextFrame
            } catch {
                if case OwoCtlError.ioError("poll(wakePipe)", _, _) = error {
                    logError("wake_poll_error", error, [:])
                    return 1
                }
                guard shouldContinue?() ?? true else { break }
                logError("transport_closed", error, [:])
                if reconnectOnDisconnect || startedInStandalone {
                    demoteToStandalone(closing: client, error: error as? OwoCtlError)
                    continue
                }
                return 0
            }

            switch frame {
            case .control(.ping(let tsMs)):
                do {
                    try client.sendEnvelope(.pong(tsMs: tsMs))
                } catch {
                    logError("pong_error", error, [:])
                    if reconnectOnDisconnect || startedInStandalone {
                        demoteToStandalone(closing: client, error: error as? OwoCtlError)
                        continue
                    }
                    return 0
                }

            case .control(.notify("event.emit", _, _, let params)):
                let ev: EventEmitParams
                do {
                    ev = try decodeFromJSONObject(EventEmitParams.self, from: params)
                } catch {
                    logError("event_emit_error", error, [:])
                    continue
                }
                if ev.topic == HwInputKeyParser.topicName {
                    do {
                        _ = try dispatcher.handleHwInputKeyEvent(ev)
                    } catch {
                        logError("hw_input_error", error, [:])
                    }
                } else if ev.topic == themeChangedTopic {
                    let base = runtimeBridge?.latestConfig ?? initialLKG
                    let patched = applyThemeChangedPayload(ev.payload, baseConfig: base)
                    if patched != base {
                        runtimeBridge?.recordConfigFromDaemon(patched)
                        if let vault {
                            try? vault.saveLKGConfig(patched)
                        }
                    } else if let synced = try? syncConfigWithOwod(
                        client: client,
                        vault: vault,
                        dispatcher: dispatcher,
                        hidSource: hidSource,
                        logError: logError
                    ) {
                        runtimeBridge?.recordConfigFromDaemon(synced)
                    }
                } else if ev.topic == configChangedTopic {
                    let changedKeys = ev.payload["changed_keys"]?.arrayValue?.compactMap { $0.stringValue } ?? []
                    do {
                        try handleConfigChanged(
                            originClientId: ev.payload["origin_client_id"]?.stringValue,
                            changedKeys: changedKeys,
                            client: client,
                            vault: vault,
                            dispatcher: dispatcher,
                            hidSource: hidSource,
                            layerManager: layerManager,
                            defaultLayersById: defaultLayersById,
                            discoveredLayerIds: &discoveredLayerIds,
                            cachedState: cachedState,
                            authServiceOnline: &authServiceOnline,
                            authPermLatch: authPermLatch,
                            permissionCoordinator: permissionCoordinator,
                            runtimeBridge: runtimeBridge,
                            logError: logError
                        )
                    } catch {
                        logError("transport_closed", error, [:])
                        if reconnectOnDisconnect || startedInStandalone {
                            demoteToStandalone(closing: client, error: error as? OwoCtlError)
                            continue
                        }
                        return 0
                    }
                }

            case .control(.notify(themeChangedTopic, _, _, let params)):
                let base = runtimeBridge?.latestConfig ?? initialLKG
                let patched = applyThemeChangedPayload(params, baseConfig: base)
                if patched != base {
                    runtimeBridge?.recordConfigFromDaemon(patched)
                    if let vault {
                        try? vault.saveLKGConfig(patched)
                    }
                } else if let synced = try? syncConfigWithOwod(
                    client: client,
                    vault: vault,
                    dispatcher: dispatcher,
                    hidSource: hidSource,
                    logError: logError
                ) {
                    runtimeBridge?.recordConfigFromDaemon(synced)
                }

            case .control(.notify(configChangedTopic, _, _, let params)):
                let changedKeys = params["changed_keys"]?.arrayValue?.compactMap { $0.stringValue } ?? []
                do {
                    try handleConfigChanged(
                        originClientId: params["origin_client_id"]?.stringValue,
                        changedKeys: changedKeys,
                        client: client,
                        vault: vault,
                        dispatcher: dispatcher,
                        hidSource: hidSource,
                        layerManager: layerManager,
                        defaultLayersById: defaultLayersById,
                        discoveredLayerIds: &discoveredLayerIds,
                        cachedState: cachedState,
                        authServiceOnline: &authServiceOnline,
                        authPermLatch: authPermLatch,
                        permissionCoordinator: permissionCoordinator,
                        runtimeBridge: runtimeBridge,
                        logError: logError
                    )
                } catch {
                    logError("transport_closed", error, [:])
                    if reconnectOnDisconnect || startedInStandalone {
                        demoteToStandalone(closing: client, error: error as? OwoCtlError)
                        continue
                    }
                    return 0
                }

            case .control(.notify("state.delta", _, _, let params)):
                var authAppeared = false
                do {
                    let delta = try decodeFromJSONObject(StateDeltaParams.self, from: params)
                    let cacheKey = stateCacheKey(serviceId: delta.serviceId, key: delta.key)
                    if delta.removed {
                        cachedState.removeValue(forKey: cacheKey)
                        if delta.serviceId == "auth" && delta.key == "permissions.local" {
                            authServiceOnline = false
                            authPermLatch.reset()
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
                    do {
                        try reportPermissionsToAuthd(
                            permissionCoordinator.currentSnapshot(),
                            to: client,
                            latch: authPermLatch,
                            logError: logError
                        )
                    } catch {
                        logError("transport_closed", error, [:])
                        if reconnectOnDisconnect || startedInStandalone {
                            demoteToStandalone(closing: client, error: error as? OwoCtlError)
                            continue
                        }
                        return 0
                    }
                }

            case .control(.req(let id, "service.call", let params)):
                let callResult: Result<(action: String, payload: [String: JSONValue]), Error>
                do {
                    let call = try decodeFromJSONObject(ServiceCallParams.self, from: params)
                    let payload = try dispatcher.handleServiceCall(
                        action: call.action,
                        arguments: call.arguments,
                        callStack: call.callStack
                    )
                    callResult = .success((call.action, payload))
                } catch {
                    callResult = .failure(error)
                }

                do {
                    switch callResult {
                    case .success(let ok):
                        if ok.action == "set_paused" {
                            let paused = dispatcher.isPaused
                            runtimeBridge?.onPauseChanged?(paused)
                            try publishPause(paused, to: client)
                        } else if ok.action == "request_permission" {
                            if let updatedPerms = pendingPermissions.take() {
                                try publishAndReportPermissions(
                                    updatedPerms,
                                    to: client,
                                    authServiceOnline: authServiceOnline,
                                    authPermLatch: authPermLatch,
                                    logError: logError
                                )
                            }
                        }
                        try client.sendEnvelope(.resOk(id: id, result: ok.payload))
                    case .failure(let err):
                        let errorObj: ErrorObject
                        if let ctlErr = err as? OwoCtlError {
                            if case .remoteError(let obj) = ctlErr {
                                errorObj = obj
                            } else {
                                errorObj = ErrorObject(code: ctlErr.errorCode, message: ctlErr.description)
                            }
                        } else {
                            errorObj = ErrorObject(code: .internalError, message: "\(err)")
                        }
                        try client.sendEnvelope(.resErr(id: id, error: errorObj))
                    }
                } catch {
                    logError("service_call_reply_error", error, [:])
                    if reconnectOnDisconnect || startedInStandalone {
                        demoteToStandalone(closing: client, error: error as? OwoCtlError)
                        continue
                    }
                    return 0
                }

            default:
                continue
            }
        }
        return 0
    }

    private static func stateCacheKey(serviceId: String, key: String) -> String {
        "\(serviceId)\0\(key)"
    }

    private static func handleConfigChanged<Transport: OwoCtlTransport>(
        originClientId: String?,
        changedKeys: [String],
        client: OwoCtlClient<Transport>,
        vault: MacroVault?,
        dispatcher: MacroDispatcher,
        hidSource: HidKeypadSource?,
        layerManager: MacroLayerManager,
        defaultLayersById: [String: RegisteredMacroLayer],
        discoveredLayerIds: inout Set<String>,
        cachedState: [String: StateEntry],
        authServiceOnline: inout Bool,
        authPermLatch: AuthPermReportLatch,
        permissionCoordinator: MacroPermissionCoordinator,
        runtimeBridge: MacroDaemonRuntimeBridge?,
        logError: ErrorLogger
    ) throws {
        if let originClientId, let mine = client.clientId, originClientId == mine {
            return
        }
        let discoveredAuthOnline = try discoverAndSyncLayers(
            client: client,
            layerManager: layerManager,
            defaultLayersById: defaultLayersById,
            discoveredLayerIds: &discoveredLayerIds,
            cachedState: cachedState,
            replayCachedState: true,
            errorEvent: "config_changed_discover_error",
            logError: logError
        )
        let authBecameOnline = discoveredAuthOnline && (!authServiceOnline || authPermLatch.lastReportedPairs == nil)
        authServiceOnline = discoveredAuthOnline
        if !discoveredAuthOnline {
            authPermLatch.reset()
        } else if authBecameOnline {
            try reportPermissionsToAuthd(
                permissionCoordinator.currentSnapshot(),
                to: client,
                latch: authPermLatch,
                logError: logError
            )
        }
        let hasRelevantConfigChange = changedKeys.isEmpty || changedKeys.contains { key in
            key == MacroLKGConfig.chordWindowKey
                || key == MacroLKGConfig.doubleTapWindowKey
                || key == MacroLKGConfig.holdThresholdKey
                || key == MacroLKGConfig.seizeWootingUwUKey
                || MacroLKGConfig.isDisplayOrAppearanceKey(key)
        }
        if hasRelevantConfigChange {
            let synced = try syncConfigWithOwod(
                client: client,
                vault: vault,
                dispatcher: dispatcher,
                hidSource: hidSource,
                logError: logError
            )
            runtimeBridge?.recordConfigFromDaemon(synced)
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
