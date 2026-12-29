import Foundation
import OwoCtlSwift
import OwoKit

/// Host callbacks published by `MacroDaemonSession` to a headless or window adapter.
public protocol MacroSessionHostAdapter: AnyObject, Sendable {
    func openPanel(tab: String?) -> Bool
    func closePanel() -> Bool
    func relaunch() -> Bool
    func quit()
    func publishPause(_ paused: Bool)
    func publishCaptured(_ trigger: KeybindTrigger?)
    func publishBindings(_ bindings: [MacroBinding])
    func publishDevices(_ devices: [HidDeviceInfo])
    func publishInput(_ event: UnifiedInputEvent)
    func publishConnection(_ connected: Bool)
    func publishConfig(_ config: MacroLKGConfig)
    func publishPermissions(_ snapshot: MacroPermissionsSnapshot)
}

/// Headless host adapter: panel and relaunch stay unavailable; publications are ignored.
public final class HeadlessMacroSessionHostAdapter: MacroSessionHostAdapter, @unchecked Sendable {
    public init() {}
    public func openPanel(tab: String?) -> Bool { false }
    public func closePanel() -> Bool { false }
    public func relaunch() -> Bool { false }
    public func quit() {}
    public func publishPause(_ paused: Bool) {}
    public func publishCaptured(_ trigger: KeybindTrigger?) {}
    public func publishBindings(_ bindings: [MacroBinding]) {}
    public func publishDevices(_ devices: [HidDeviceInfo]) {}
    public func publishInput(_ event: UnifiedInputEvent) {}
    public func publishConnection(_ connected: Bool) {}
    public func publishConfig(_ config: MacroLKGConfig) {}
    public func publishPermissions(_ snapshot: MacroPermissionsSnapshot) {}
}

/// Recording host adapter for deterministic session tests.
public final class RecordingMacroSessionHostAdapter: MacroSessionHostAdapter, @unchecked Sendable {
    private let lock = NSLock()
    public var panelOpenResult = true
    public var panelCloseResult = true
    public var relaunchResult = false
    public private(set) var openedTabs: [String?] = []
    public private(set) var closeCount = 0
    public private(set) var quitCount = 0
    public private(set) var lastConfig: MacroLKGConfig?
    public private(set) var lastBindings: [MacroBinding] = []
    public private(set) var connected = false
    public var onConnectionChanged: (@Sendable (Bool) -> Void)?
    public var onBindingsChanged: (@Sendable ([MacroBinding]) -> Void)?
    public var onPauseChanged: (@Sendable (Bool) -> Void)?
    public var onConfigUpdated: (@Sendable (MacroLKGConfig) -> Void)?
    public var onPermissionsUpdated: (@Sendable (MacroPermissionsSnapshot) -> Void)?

    public init() {}

    public func openPanel(tab: String?) -> Bool {
        lock.lock()
        openedTabs.append(tab)
        lock.unlock()
        return panelOpenResult
    }

    public func closePanel() -> Bool {
        lock.lock()
        closeCount += 1
        lock.unlock()
        return panelCloseResult
    }

    public func relaunch() -> Bool { relaunchResult }
    public func quit() {
        lock.lock()
        quitCount += 1
        lock.unlock()
    }
    public func publishPause(_ paused: Bool) {
        onPauseChanged?(paused)
    }
    public func publishCaptured(_ trigger: KeybindTrigger?) {}
    public func publishBindings(_ bindings: [MacroBinding]) {
        lock.lock()
        lastBindings = bindings
        let cb = onBindingsChanged
        lock.unlock()
        cb?(bindings)
    }
    public func publishDevices(_ devices: [HidDeviceInfo]) {}
    public func publishInput(_ event: UnifiedInputEvent) {}
    public func publishConnection(_ connected: Bool) {
        lock.lock()
        self.connected = connected
        let cb = onConnectionChanged
        lock.unlock()
        cb?(connected)
    }
    public func publishConfig(_ config: MacroLKGConfig) {
        lock.lock()
        lastConfig = config
        let cb = onConfigUpdated
        lock.unlock()
        cb?(config)
    }
    public func publishPermissions(_ snapshot: MacroPermissionsSnapshot) {
        onPermissionsUpdated?(snapshot)
    }
}

/// In-memory control-plane sink used by `MacroDaemonSession` tests.
public final class InMemoryMacroSessionTransport: ControlPlaneSink, @unchecked Sendable {
    public let clientId: String? = "cli_inmemory"
    private let lock = NSLock()
    public private(set) var logs: [LogEmitParams] = []
    public private(set) var calls: [ServiceCallParams] = []

    public init() {}

    public func emitObservationLog(_ params: LogEmitParams) throws {
        lock.lock()
        logs.append(params)
        lock.unlock()
    }

    public func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        lock.lock()
        calls.append(params)
        lock.unlock()
        return ["ok": .bool(true)]
    }
}

/// Deep daemon session owning dispatcher resolution, host publication, config mutation,
/// and telemetry. Headless, window, and tests share this seam.
public final class MacroDaemonSession: @unchecked Sendable {
    public let clock: MacroClock
    public let dispatcher: MacroDispatcher
    public let hostAdapter: MacroSessionHostAdapter
    public let vault: MacroVault?
    public let actionExecutor: MacroActionExecutor

    private let lock = NSLock()
    private var latestConfigStorage: MacroLKGConfig
    private var syncedToOwod = false
    private var pendingConfigUpdates: [String: JSONValue] = [:]
    private var wakeHandler: (@Sendable () -> Void)?
    private var inputQueueDrops: UInt64 = 0
    private var securityHalted = false
    private let hostPort: ClosureMacroDispatcherHostPort

    public var latestConfig: MacroLKGConfig {
        lock.lock()
        defer { lock.unlock() }
        return latestConfigStorage
    }

    public var isSyncedToOwod: Bool {
        lock.lock()
        defer { lock.unlock() }
        return syncedToOwod
    }

    public var inputQueueDropCount: UInt64 {
        lock.lock()
        defer { lock.unlock() }
        return inputQueueDrops
    }

    public var isSecurityHalted: Bool {
        lock.lock()
        defer { lock.unlock() }
        return securityHalted
    }

    public init(
        clock: MacroClock,
        sink: ControlPlaneSink,
        hostAdapter: MacroSessionHostAdapter = HeadlessMacroSessionHostAdapter(),
        vault: MacroVault? = nil,
        baseBindings: [MacroBinding] = [],
        actionExecutor: MacroActionExecutor = SystemMacroActionExecutor(),
        hidSource: HidKeypadSource? = nil,
        hotkeySource: GlobalHotkeySource? = nil,
        permissionCoordinator: MacroPermissionCoordinator? = nil,
        permissionRuntime: MacroPermissionRuntime? = nil,
        onCaptured: KeybindCaptureController.CaptureHandler? = nil,
        initialConfig: MacroLKGConfig = .default
    ) {
        self.clock = clock
        self.hostAdapter = hostAdapter
        self.vault = vault
        self.actionExecutor = actionExecutor
        self.latestConfigStorage = initialConfig
        _ = hotkeySource

        let port = ClosureMacroDispatcherHostPort()
        port.openPanelHandler = { tab in hostAdapter.openPanel(tab: tab) }
        port.closePanelHandler = { hostAdapter.closePanel() }
        port.relaunchHandler = { hostAdapter.relaunch() }
        port.bindingsChangedHandler = { bindings in hostAdapter.publishBindings(bindings) }
        port.devicesHandler = { hidSource?.connectedDevices() ?? [] }
        if let permissionRuntime {
            port.trustStatusHandler = {
                (
                    accessibility: permissionRuntime.isAccessibilityTrusted(),
                    inputMonitoring: permissionRuntime.inputMonitoringStatus() == .granted
                )
            }
            port.permissionsSnapshotHandler = { permissionRuntime.currentSnapshot() }
            port.requestPermissionHandler = { permission, mode in
                permissionRuntime.requestPermission(permission: permission, mode: mode)
            }
            port.permissionRequiredHandler = { permission in
                _ = permissionRuntime.handleActionTimeMissingPermission(permission)
            }
        } else {
            let fallbackAdapter = LiveSystemTCCAdapter()
            port.trustStatusHandler = {
                (
                    accessibility: fallbackAdapter.isAccessibilityTrusted(),
                    inputMonitoring: fallbackAdapter.inputMonitoringStatus() == .granted
                )
            }
            if let permissionCoordinator {
                port.permissionsSnapshotHandler = { permissionCoordinator.currentSnapshot() }
                port.requestPermissionHandler = { permission, mode in
                    permissionCoordinator.requestPermission(permission: permission, mode: mode)
                }
                port.permissionRequiredHandler = { permission in
                    _ = permissionCoordinator.handleActionTimeMissingPermission(permission)
                }
            }
        }
        port.repostFailureHandler = { error, key in
            MacroDaemonRunner.logDaemonError("repost_failed", error, extra: ["key": .string(key)])
        }
        self.hostPort = port
        self.dispatcher = MacroDispatcher(
            clock: clock,
            baseBindings: baseBindings,
            sink: sink,
            actionExecutor: actionExecutor,
            vault: vault,
            host: port,
            onCaptured: onCaptured ?? { trigger in hostAdapter.publishCaptured(trigger) },
            onDispatchError: { binding, error in
                MacroDaemonRunner.logDaemonError(
                    "dispatch_error",
                    error,
                    extra: ["binding_id": .string(binding.id)]
                )
            }
        )
        port.deadlineChangedHandler = { [weak self] in self?.requestWake() }
        // Connected `quit` flushes `.resOk(["quitting": true])` in `MacroDaemonRunner` before invoking `hostAdapter.quit()`.
        port.quitHandler = { [weak self] in
            guard let self else { return false }
            if !self.isSyncedToOwod {
                self.hostAdapter.quit()
            }
            return true
        }
    }

    /// Adopts an already-built dispatcher so the live runner can share one session owner.
    public init(
        clock: MacroClock,
        dispatcher: MacroDispatcher,
        hostAdapter: MacroSessionHostAdapter,
        hostPort: ClosureMacroDispatcherHostPort,
        vault: MacroVault?,
        actionExecutor: MacroActionExecutor,
        initialConfig: MacroLKGConfig = .default
    ) {
        self.clock = clock
        self.dispatcher = dispatcher
        self.hostAdapter = hostAdapter
        self.hostPort = hostPort
        self.vault = vault
        self.actionExecutor = actionExecutor
        self.latestConfigStorage = initialConfig
        hostPort.deadlineChangedHandler = { [weak self] in self?.requestWake() }
        hostPort.quitHandler = { [weak self] in
            guard let self else { return false }
            if !self.isSyncedToOwod {
                self.hostAdapter.quit()
            }
            return true
        }
    }

    public func attachDeadlineWake(_ handler: @escaping @Sendable () -> Void) {
        hostPort.deadlineChangedHandler = handler
        setWakeHandler(handler)
    }

    public func recordInputQueueDrop() {
        lock.lock()
        inputQueueDrops &+= 1
        lock.unlock()
    }

    public func recordSecurityHalted(_ halted: Bool) {
        lock.lock()
        securityHalted = halted
        lock.unlock()
    }

    public func handleServiceCall(
        action: String,
        arguments: [String: JSONValue],
        callStack: [String] = []
    ) throws -> [String: JSONValue] {
        var payload = try dispatcher.handleServiceCall(
            action: action,
            arguments: arguments,
            callStack: callStack
        )
        if action == "status" {
            payload["input_queue_drops"] = .int(Int64(clamping: inputQueueDropCount))
            payload["security_halted"] = .bool(isSecurityHalted)
            if let telemetry = actionExecutor as? MacroActionExecutorTelemetry {
                payload["action_timeouts"] = .int(Int64(clamping: telemetry.shellTimeoutCount))
                payload["action_failures"] = .int(Int64(clamping: telemetry.shellFailureCount))
            } else {
                payload["action_timeouts"] = .int(0)
                payload["action_failures"] = .int(0)
            }
        }
        if action == "set_paused" {
            hostAdapter.publishPause(dispatcher.isPaused)
        }
        return payload
    }

    /// Applies a local setting under one session lock. Disk I/O stays inside the same owner.
    public func applyLocalSetting(
        key: String,
        value: JSONValue,
        hidSource: HidKeypadSource?
    ) throws -> MacroLKGConfig {
        lock.lock()
        let updated: MacroLKGConfig
        do {
            updated = try latestConfigStorage.updating(key: key, value: value, markStandaloneDirty: true)
            if let vault {
                try vault.saveLKGConfig(updated)
            }
            dispatcher.updateTimingConfig(updated.timingConfig)
            hidSource?.setSeizeWootingUwU(updated.seizeWootingUwU)
            latestConfigStorage = updated
            pendingConfigUpdates[key] = value
        } catch {
            lock.unlock()
            throw error
        }
        let wake = wakeHandler
        lock.unlock()
        hostAdapter.publishConfig(updated)
        wake?()
        return updated
    }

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
        latestConfigStorage = config
        lock.unlock()
        hostAdapter.publishConfig(config)
    }

    func recordConnectionChanged(_ connected: Bool) {
        lock.lock()
        syncedToOwod = connected
        lock.unlock()
        hostAdapter.publishConnection(connected)
    }

    func recordPermissionsFromDaemon(_ snapshot: MacroPermissionsSnapshot) {
        hostAdapter.publishPermissions(snapshot)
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

    /// Unified notification router for `event.emit` and direct theme/config topics.
    public static func handleNormalizedNotification(
        method: String,
        params: [String: JSONValue]
    ) -> (topic: String, payload: [String: JSONValue])? {
        normalizedNotificationTopic(method: method, params: params)
    }

    /// Normalizes `event.emit` and direct topic notifications onto one router.
    public static func normalizedNotificationTopic(
        method: String,
        params: [String: JSONValue]
    ) -> (topic: String, payload: [String: JSONValue])? {
        if method == "event.emit" {
            guard let topic = params["topic"]?.stringValue else { return nil }
            let payload = params["payload"]?.objectValue ?? params
            return (topic, payload)
        }
        if method == MacroDaemonRunner.configChangedTopic {
            return (method, params)
        }
        return nil
    }
}

/// Bounded input FIFO that counts dropped oldest events.
final class MacroInputEventQueue: @unchecked Sendable {
    private let lock = NSLock()
    private let capacity: Int
    private var buffer: [UnifiedInputEvent] = []
    private var drops: UInt64 = 0

    init(capacity: Int = 1024) {
        self.capacity = capacity
    }

    var dropCount: UInt64 {
        lock.lock()
        defer { lock.unlock() }
        return drops
    }

    func push(_ event: UnifiedInputEvent) {
        lock.lock()
        if buffer.count >= capacity {
            buffer.removeFirst()
            drops &+= 1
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

/// Sendable handle for a non-Sendable `GlobalHotkeySource` captured by host-port closures.
final class HotkeySourceHandle: @unchecked Sendable {
    let source: GlobalHotkeySource
    init(_ source: GlobalHotkeySource) { self.source = source }
}

final class MacroReconnectWakeFlag: @unchecked Sendable {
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
