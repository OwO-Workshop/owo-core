import Darwin
import Foundation
import OwoCtlSwift

/// Seam abstracting the `owod` Observation (`log.emit`) and Control (`service.call`) paths.
public protocol ControlPlaneSink: AnyObject {
    var clientId: String? { get }
    func emitObservationLog(_ params: LogEmitParams) throws
    func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue]
}

/// Production `ControlPlaneSink` adapter backed by `OwoCtlClient`.
public final class OwoCtlControlPlaneSink<Transport: OwoCtlTransport>: ControlPlaneSink {
    private let client: OwoCtlClient<Transport>

    public init(client: OwoCtlClient<Transport>) {
        self.client = client
    }

    public var clientId: String? {
        client.clientId
    }

    public func emitObservationLog(_ params: LogEmitParams) throws {
        try client.emitLog(params)
    }

    public func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        try client.callService(params)
    }
}

/// Offline `ControlPlaneSink` used in standalone LKG mode when `owod.sock` is absent.
/// Local `shellCommand`, `clipboardText`, and `observeOnly` bindings keep firing while
/// `service.call` cleanly reports `ENOTCONN` without crashing or blocking the daemon.
public final class StandaloneControlPlaneSink: ControlPlaneSink, @unchecked Sendable {
    public init() {}

    public var clientId: String? { nil }

    public func emitObservationLog(_ params: LogEmitParams) throws {
        // Offline standalone mode: no owod log stream to write to.
    }

    public func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        throw OwoCtlError.ioError(
            context: "service.call",
            code: ENOTCONN,
            message: "owod disconnected (standalone mode)"
        )
    }
}

/// Thread-safe `ControlPlaneSink` wrapper allowing live promotion from standalone mode to `owod`
/// (and graceful demotion back to standalone on disconnect) without recreating `MacroDispatcher`.
public final class SwitchableControlPlaneSink: ControlPlaneSink, @unchecked Sendable {
    private let lock = NSLock()
    private var active: ControlPlaneSink

    public init(initial: ControlPlaneSink = StandaloneControlPlaneSink()) {
        self.active = initial
    }

    public func replace(with sink: ControlPlaneSink) {
        lock.lock()
        active = sink
        lock.unlock()
    }

    public var clientId: String? {
        lock.lock()
        let current = active
        lock.unlock()
        return current.clientId
    }

    public func emitObservationLog(_ params: LogEmitParams) throws {
        lock.lock()
        let current = active
        lock.unlock()
        try current.emitObservationLog(params)
    }

    public func invokeServiceCall(_ params: ServiceCallParams) throws -> [String: JSONValue] {
        lock.lock()
        let current = active
        lock.unlock()
        return try current.invokeServiceCall(params)
    }
}

/// Result of dispatching a single resolved gesture through the unified pipeline.
public struct DispatchOutcome: Sendable, Equatable {
    public let gesture: ResolvedGesture
    public let layerId: String?
    public let bindingId: String?
    public let observationEmitted: Bool
    public let controlCallDispatched: Bool
    /// End-to-end dispatch duration in nanoseconds (for `< 150 us` p99 verification).
    public let dispatchLatencyNs: UInt64

    public init(
        gesture: ResolvedGesture,
        layerId: String?,
        bindingId: String?,
        observationEmitted: Bool,
        controlCallDispatched: Bool,
        dispatchLatencyNs: UInt64
    ) {
        self.gesture = gesture
        self.layerId = layerId
        self.bindingId = bindingId
        self.observationEmitted = observationEmitted
        self.controlCallDispatched = controlCallDispatched
        self.dispatchLatencyNs = dispatchLatencyNs
    }
}

/// Immutable host capabilities injected into `MacroDispatcher` at init.
/// Session and tests supply devices, trust, panel, permission, relaunch, and deadline hooks
/// without post-init mutable callback properties.
public protocol MacroDispatcherHostPort: AnyObject, Sendable {
    func devices() -> [HidDeviceInfo]
    func trustStatus() -> (accessibility: Bool, inputMonitoring: Bool)
    func permissionsSnapshot() -> MacroPermissionsSnapshot?
    func openPanel(tab: String?) -> Bool
    func closePanel() -> Bool
    func requestPermission(
        _ permission: MacroPermissionId,
        mode: MacroPermissionRequestMode
    ) throws -> MacroPermissionRequestResult?
    func permissionRequired(_ permission: MacroPermissionId)
    func relaunch() -> Bool
    func deadlineChanged()
    func bindingsChanged(_ bindings: [MacroBinding])
    func reportRepostFailure(_ error: Error, key: String)
}

/// No-op host used by unit tests that only exercise gesture resolution.
public final class NullMacroDispatcherHostPort: MacroDispatcherHostPort, @unchecked Sendable {
    public init() {}
    public func devices() -> [HidDeviceInfo] { [] }
    public func trustStatus() -> (accessibility: Bool, inputMonitoring: Bool) {
        (accessibility: false, inputMonitoring: false)
    }
    public func permissionsSnapshot() -> MacroPermissionsSnapshot? { nil }
    public func openPanel(tab: String?) -> Bool { false }
    public func closePanel() -> Bool { false }
    public func requestPermission(
        _ permission: MacroPermissionId,
        mode: MacroPermissionRequestMode
    ) throws -> MacroPermissionRequestResult? { nil }
    public func permissionRequired(_ permission: MacroPermissionId) {}
    public func relaunch() -> Bool { false }
    public func deadlineChanged() {}
    public func bindingsChanged(_ bindings: [MacroBinding]) {}
    public func reportRepostFailure(_ error: Error, key: String) {}
}

/// Closure-backed host port for tests and daemon wiring.
public final class ClosureMacroDispatcherHostPort: MacroDispatcherHostPort, @unchecked Sendable {
    public var devicesHandler: MacroDispatcher.DevicesProvider?
    public var trustStatusHandler: MacroDispatcher.TrustStatusProvider?
    public var permissionsSnapshotHandler: MacroDispatcher.PermissionsSnapshotProvider?
    public var openPanelHandler: MacroDispatcher.PanelOpenTabHook?
    public var closePanelHandler: MacroDispatcher.PanelHook?
    public var requestPermissionHandler: MacroDispatcher.PermissionRequestHandler?
    public var permissionRequiredHandler: MacroDispatcher.PermissionRequiredHandler?
    public var relaunchHandler: MacroDispatcher.RelaunchHandler?
    public var deadlineChangedHandler: (@Sendable () -> Void)?
    public var bindingsChangedHandler: MacroDispatcher.BindingsChangedHandler?
    public var repostFailureHandler: (@Sendable (Error, String) -> Void)?

    public init() {}

    public func devices() -> [HidDeviceInfo] { devicesHandler?() ?? [] }
    public func trustStatus() -> (accessibility: Bool, inputMonitoring: Bool) {
        trustStatusHandler?() ?? (accessibility: false, inputMonitoring: false)
    }
    public func permissionsSnapshot() -> MacroPermissionsSnapshot? { permissionsSnapshotHandler?() }
    public func openPanel(tab: String?) -> Bool { openPanelHandler?(tab) ?? false }
    public func closePanel() -> Bool { closePanelHandler?() ?? false }
    public func requestPermission(
        _ permission: MacroPermissionId,
        mode: MacroPermissionRequestMode
    ) throws -> MacroPermissionRequestResult? {
        try requestPermissionHandler?(permission, mode)
    }
    public func permissionRequired(_ permission: MacroPermissionId) {
        permissionRequiredHandler?(permission)
    }
    public func relaunch() -> Bool { relaunchHandler?() ?? false }
    public func deadlineChanged() { deadlineChangedHandler?() }
    public func bindingsChanged(_ bindings: [MacroBinding]) { bindingsChangedHandler?(bindings) }
    public func reportRepostFailure(_ error: Error, key: String) {
        repostFailureHandler?(error, key)
    }
}

/// Unified, thread-safe `OwO Macros` input dispatcher converging `hw.input.key`, `IOHIDManager`
/// USB keypads (Wooting UwU), `CGEventTap`, and in-process `macros.inject` with split Observation
/// (`log.emit("macro.fired")`) + Control (`service.call`) planes, off-lock async shell/clipboard
/// execution, press-to-record capture, and all 4 infinite-loop guardrails (`CHARTER.md` §6).
public final class MacroDispatcher: @unchecked Sendable {
    public typealias DispatchErrorHandler = @Sendable (MacroBinding, Error) -> Void
    public typealias PanelHook = @Sendable () -> Bool
    public typealias PanelOpenTabHook = @Sendable (String?) -> Bool
    public typealias DevicesProvider = @Sendable () -> [HidDeviceInfo]
    public typealias TrustStatusProvider = @Sendable () -> (accessibility: Bool, inputMonitoring: Bool)
    public typealias PermissionsSnapshotProvider = @Sendable () -> MacroPermissionsSnapshot
    public typealias PermissionRequestHandler = @Sendable (MacroPermissionId, MacroPermissionRequestMode) throws -> MacroPermissionRequestResult
    public typealias PermissionRequiredHandler = @Sendable (MacroPermissionId) -> Void
    public typealias RelaunchHandler = @Sendable () -> Bool
    public typealias BindingsChangedHandler = @Sendable ([MacroBinding]) -> Void

    public static let canonicalServiceId = "macros"
    public static let macroFiredLogMessage = "macro.fired"
    /// Retry TTL for `sendKeystroke` / `autoPaste` actions queued when Accessibility is denied (`15 s`).
    public static let pendingPermissionActionTTLMs: UInt64 = 15_000
    private static let maxPendingPermissionActions = 16

    public let serviceId: String
    public let clock: MacroClock
    public let gestureEngine: GestureEngine
    public let layerManager: MacroLayerManager
    public let captureController: KeybindCaptureController
    private let sink: ControlPlaneSink
    private let actionExecutor: MacroActionExecutor
    private let host: MacroDispatcherHostPort
    /// Test seam invoked inside `mutationLock` after an upsert is built and before persist.
    var mutationBarrierForTests: (() -> Void)?

    /// Off-lock work for a fired binding. `passThroughShortcut` is the swallowed global key the
    /// action may hand back by exiting with `passThroughExitCode`; `nil` when no key press fired it.
    private typealias PendingAsyncAction = (
        binding: MacroBinding,
        action: MacroAction,
        passThroughShortcut: GlobalShortcutMatch?,
        allowPermissionRetry: Bool
    )
    private struct PendingPermissionRetry {
        let binding: MacroBinding
        let action: MacroAction
        let expiresAtMs: UInt64
    }
    private let onCaptured: KeybindCaptureController.CaptureHandler?
    private let vault: MacroVault?
    private let onDispatchError: DispatchErrorHandler?
    private let lock = NSLock()
    /// Serializes vault-backed binding mutations (`upsert`/`delete`) without holding hot dispatch `lock` during disk I/O.
    private let mutationLock = NSLock()

    private var _baseBindings: [MacroBinding]
    private var _isPaused: Bool = false
    private var _suppressedSelfLogCount: UInt64 = 0
    private var _observedExternalLogCount: UInt64 = 0
    private var _pendingPermissionRetries: [PendingPermissionRetry] = []
    private var _bindingsObservers: [UUID: BindingsChangedHandler] = [:]

    public var isPaused: Bool {
        get { lock.lock(); defer { lock.unlock() }; return _isPaused }
        set {
            lock.lock()
            if newValue { gestureEngine.cancelPendingInput() }
            let changed = _isPaused != newValue
            _isPaused = newValue
            let bindings = _baseBindings
            lock.unlock()
            // Observers push `globalSwallowedShortcuts()` to the tap, so a paused daemon swallows nothing.
            if changed {
                notifyBindingsObservers(bindings)
                if !newValue {
                    host.deadlineChanged()
                    retryPendingPermissionActionsIfTrusted()
                }
            }
        }
    }

    public func setPaused(_ paused: Bool) {
        isPaused = paused
    }

    public var suppressedSelfLogCount: UInt64 {
        lock.lock()
        defer { lock.unlock() }
        return _suppressedSelfLogCount
    }

    public var observedExternalLogCount: UInt64 {
        lock.lock()
        defer { lock.unlock() }
        return _observedExternalLogCount
    }

    public var pendingPermissionRetryCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return _pendingPermissionRetries.count
    }

    /// Registers an additional thread-safe observer invoked whenever bindings change
    /// (from UI actions OR external `owod` `macros.upsert` / `macros.delete` calls).
    @discardableResult
    public func addBindingsObserver(_ observer: @escaping BindingsChangedHandler) -> UUID {
        let token = UUID()
        lock.lock()
        _bindingsObservers[token] = observer
        lock.unlock()
        return token
    }

    /// Removes a previously registered bindings observer.
    public func removeBindingsObserver(_ token: UUID) {
        lock.lock()
        _bindingsObservers.removeValue(forKey: token)
        lock.unlock()
    }

    private func notifyBindingsObservers(_ updated: [MacroBinding]) {
        lock.lock()
        let observers = Array(_bindingsObservers.values)
        lock.unlock()
        host.bindingsChanged(updated)
        for observer in observers {
            observer(updated)
        }
    }

    public init(
        serviceId: String = MacroDispatcher.canonicalServiceId,
        clock: MacroClock,
        gestureEngine: GestureEngine = GestureEngine(),
        layerManager: MacroLayerManager? = nil,
        baseBindings: [MacroBinding] = [],
        sink: ControlPlaneSink,
        actionExecutor: MacroActionExecutor = SystemMacroActionExecutor(),
        captureController: KeybindCaptureController = KeybindCaptureController(),
        vault: MacroVault? = nil,
        host: MacroDispatcherHostPort = NullMacroDispatcherHostPort(),
        onCaptured: KeybindCaptureController.CaptureHandler? = nil,
        onPanelOpen: PanelHook? = nil,
        onPanelClose: PanelHook? = nil,
        onDispatchError: DispatchErrorHandler? = nil
    ) {
        self.serviceId = serviceId
        self.clock = clock
        self.gestureEngine = gestureEngine
        self.layerManager = layerManager ?? MacroLayerManager(clock: clock)
        self._baseBindings = baseBindings
        self.sink = sink
        self.actionExecutor = actionExecutor
        self.captureController = captureController
        self.vault = vault
        if let onPanelOpen {
            let closureHost = (host as? ClosureMacroDispatcherHostPort) ?? ClosureMacroDispatcherHostPort()
            closureHost.openPanelHandler = { _ in onPanelOpen() }
            if let onPanelClose {
                closureHost.closePanelHandler = onPanelClose
            }
            self.host = closureHost
        } else if let onPanelClose {
            let closureHost = (host as? ClosureMacroDispatcherHostPort) ?? ClosureMacroDispatcherHostPort()
            closureHost.closePanelHandler = onPanelClose
            self.host = closureHost
        } else {
            self.host = host
        }
        self.onCaptured = onCaptured
        self.onDispatchError = onDispatchError
    }

    // MARK: - Hot-Swappable Bindings & Timing Config

    public func currentBindings() -> [MacroBinding] {
        lock.lock()
        defer { lock.unlock() }
        return _baseBindings
    }

    public func connectedDevices() -> [HidDeviceInfo] {
        host.devices()
    }

    public func trustStatus() -> (accessibility: Bool, inputMonitoring: Bool) {
        host.trustStatus()
    }

    public func permissionsSnapshot() -> MacroPermissionsSnapshot? {
        host.permissionsSnapshot()
    }

    /// Replaces the active base bindings table safely under lock.
    public func replaceBaseBindings(_ bindings: [MacroBinding]) {
        lock.lock()
        _baseBindings = bindings
        lock.unlock()
        notifyBindingsObservers(bindings)
    }

    /// Replaces the active base bindings table and atomically persists to `MacroVault` when configured.
    @discardableResult
    public func resetBindings(_ bindings: [MacroBinding]) throws -> [MacroBinding] {
        try resetBindings { bindings }
    }

    private func resetBindings(_ makeBindings: () -> [MacroBinding]) throws -> [MacroBinding] {
        mutationLock.lock()
        defer { mutationLock.unlock() }

        let bindings = makeBindings()
        if let vault {
            try vault.saveBindings(bindings)
        }
        replaceBaseBindings(bindings)
        return bindings
    }

    /// Hot-swaps `GestureTimingConfig` on `gestureEngine` safely under lock.
    public func updateTimingConfig(_ config: GestureTimingConfig) {
        lock.lock()
        gestureEngine.updateConfig(config)
        lock.unlock()
    }

    /// Inserts or updates a macro binding by `id`, persisting to `MacroVault` when configured.
    @discardableResult
    public func upsertBinding(_ binding: MacroBinding) throws -> [MacroBinding] {
        guard !binding.id.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OwoCtlError.invalidParams("macro binding id must be non-empty")
        }
        guard !binding.key.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OwoCtlError.invalidParams("macro binding key must be non-empty")
        }

        mutationLock.lock()
        defer { mutationLock.unlock() }

        lock.lock()
        var updated = _baseBindings
        if let idx = updated.firstIndex(where: { $0.id == binding.id }) {
            updated[idx] = binding
        } else {
            updated.append(binding)
        }
        lock.unlock()

        if let vault {
            try vault.saveBindings(updated)
        }

        lock.lock()
        _baseBindings = updated
        lock.unlock()
        notifyBindingsObservers(updated)
        return updated
    }

    /// Deletes a macro binding by `id`, persisting to `MacroVault` when configured.
    @discardableResult
    public func deleteBinding(id: String) throws -> Bool {
        guard !id.isEmpty else {
            throw OwoCtlError.invalidParams("macro binding id must be non-empty")
        }

        mutationLock.lock()
        defer { mutationLock.unlock() }

        lock.lock()
        var updated = _baseBindings
        let before = updated.count
        updated.removeAll { $0.id == id }
        let removed = updated.count != before
        lock.unlock()

        guard removed else { return false }

        if let vault {
            try vault.saveBindings(updated)
        }

        lock.lock()
        _baseBindings = updated
        lock.unlock()
        notifyBindingsObservers(updated)
        return true
    }

    /// Computes the set of explicitly bound global shortcuts eligible for selective `CGEventTap` swallowing.
    public func globalSwallowedShortcuts() -> Set<GlobalShortcutMatch> {
        lock.lock()
        defer { lock.unlock() }
        return _isPaused ? [] : Self.swallowedShortcuts(in: _baseBindings)
    }

    private static func swallowedShortcuts(in bindings: [MacroBinding]) -> Set<GlobalShortcutMatch> {
        Set(bindings.compactMap { binding in
            guard binding.enabled, let trigger = binding.trigger, trigger.scope == .global else { return nil }
            return GlobalShortcutMatch(key: trigger.key, modifiers: trigger.modifiers)
        })
    }

    /// A swallowed global press that no binding used goes back to the focused app, once.
    private func repostIfSwallowedLocked(_ gesture: ResolvedGesture) {
        guard let shortcut = Self.passThroughShortcut(for: gesture),
            Self.swallowedShortcuts(in: _baseBindings).contains(shortcut)
        else { return }
        repost(shortcut)
    }

    private func repost(_ shortcut: GlobalShortcutMatch) {
        actionExecutor.repostKeystroke(key: shortcut.key, modifiers: shortcut.modifiers.sorted()) { [host] result in
            if case .failure(let error) = result {
                host.reportRepostFailure(error, key: shortcut.key)
            }
        }
    }

    /// A key-press-fired global single tap or hold whose shell action exits with this code
    /// (or cannot launch) gives the swallowed key back to the focused app.
    public static let passThroughExitCode: Int32 = 3

    private static func passThroughShortcut(for gesture: ResolvedGesture) -> GlobalShortcutMatch? {
        guard gesture.source == .globalHotkey, gesture.kind == .singleTap || gesture.kind == .hold else { return nil }
        return GlobalShortcutMatch(key: gesture.key, modifiers: gesture.modifiers)
    }

    /// Directly fires a binding by `id` (used by `macros.trigger` RPC and UI "Run Now" buttons).
    public func triggerBinding(
        id: String,
        callStack: [String] = [],
        reactionDepth: Int = 0
    ) throws -> DispatchOutcome {
        try enforceReactionDepthGuard(reactionDepth)

        var dispatchErrors: [(MacroBinding, Error)] = []
        var pendingAsyncActions: [PendingAsyncAction] = []
        defer {
            executeAsyncActions(pendingAsyncActions)
            if let onDispatchError {
                for (binding, err) in dispatchErrors {
                    onDispatchError(binding, err)
                }
            }
        }

        let planned: PlannedDispatch
        lock.lock()
        do {
            let nowMs = clock.nowMs()
            let activeLayers = layerManager.activeLayers(nowMs: nowMs)
            var targetLayerId: String?
            var targetBinding: MacroBinding?
            for layer in activeLayers {
                if let hit = layer.bindings.first(where: { $0.id == id }) {
                    targetLayerId = layer.layerId
                    targetBinding = hit
                    break
                }
            }
            if targetBinding == nil {
                targetBinding = _baseBindings.first(where: { $0.id == id })
            }
            guard let binding = targetBinding else {
                lock.unlock()
                throw OwoCtlError.invalidParams("unknown macro binding '\(id)'")
            }

            let syntheticGesture = ResolvedGesture(
                key: binding.key,
                keys: binding.key.contains("+") ? binding.key.split(separator: "+").map(String.init) : [binding.key],
                modifiers: binding.modifiers,
                kind: binding.gesture,
                source: .injected,
                resolvedAtMs: nowMs,
                latencyMs: 0,
                deviceVid: binding.trigger?.deviceVid,
                devicePid: binding.trigger?.devicePid,
                deviceName: binding.trigger?.deviceName
            )

            planned = try planSingleBindingLocked(
                binding: binding,
                matchedLayerId: targetLayerId,
                gesture: syntheticGesture,
                callStack: callStack,
                asyncActions: &pendingAsyncActions
            )
            lock.unlock()
        } catch {
            lock.unlock()
            throw error
        }

        return executePlannedDispatch(planned, errors: &dispatchErrors)
    }

    // MARK: - Default Hardware Bindings & Layers

    /// Pre-seeded 5-binding Wooting UwU (`VID 0x31E3`) keypad layout seeded on first run when
    /// `~/.owo/products/macros/macros.json` does not exist yet (leaving all other buttons blank).
    public static func defaultWootingUwUBindings() -> [MacroBinding] {
        let uwuVid = HidDeviceInfo.wootingVendorId
        return [
            MacroBinding(
                id: "uwu_left_speak_tap",
                name: "OwO Speak (Tap)",
                enabled: true,
                trigger: KeybindTrigger(
                    scope: .device,
                    deviceVid: uwuVid,
                    devicePid: nil,
                    deviceName: "Wooting UwU",
                    key: "z",
                    modifiers: [],
                    gesture: .singleTap
                ),
                action: .serviceCall(serviceId: "speak", action: "dictation_toggle", arguments: [:])
            ),
            MacroBinding(
                id: "uwu_left_speak_double",
                name: "OwO Speak (Dictate)",
                enabled: true,
                trigger: KeybindTrigger(
                    scope: .device,
                    deviceVid: uwuVid,
                    devicePid: nil,
                    deviceName: "Wooting UwU",
                    key: "z",
                    modifiers: [],
                    gesture: .doubleTap
                ),
                action: .serviceCall(serviceId: "speak", action: "dictation_start", arguments: [:])
            ),
            MacroBinding(
                id: "uwu_middle_tab",
                name: "Tab",
                enabled: true,
                trigger: KeybindTrigger(
                    scope: .device,
                    deviceVid: uwuVid,
                    devicePid: nil,
                    deviceName: "Wooting UwU",
                    key: "x",
                    modifiers: [],
                    gesture: .singleTap
                ),
                action: .sendKeystroke(key: "tab", modifiers: [])
            ),
            MacroBinding(
                id: "uwu_right_enter",
                name: "Enter",
                enabled: true,
                trigger: KeybindTrigger(
                    scope: .device,
                    deviceVid: uwuVid,
                    devicePid: nil,
                    deviceName: "Wooting UwU",
                    key: "c",
                    modifiers: [],
                    gesture: .singleTap
                ),
                action: .sendKeystroke(key: "return", modifiers: [])
            ),
            MacroBinding(
                id: "uwu_bottom_left_ticket",
                name: "ticket",
                enabled: true,
                trigger: KeybindTrigger(
                    scope: .device,
                    deviceVid: uwuVid,
                    devicePid: nil,
                    deviceName: "Wooting UwU",
                    key: "f13",
                    modifiers: [],
                    gesture: .singleTap
                ),
                action: .observeOnly(label: "ticket")
            ),
        ]
    }

    /// Bindings written to `macros.json` on first run: only device-scoped Wooting UwU defaults
    /// (zero global shortcut hijacks such as ⌘O).
    public static func defaultFirstRunBindings() -> [MacroBinding] {
        defaultWootingUwUBindings()
    }

    /// Default hardware `K1`/`K2`/`K3` macro bindings routed over `owod` `service.call`.
    public static func defaultBaseBindings() -> [MacroBinding] {
        [
            MacroBinding(
                id: "hw-k1-single-tap",
                key: "k1",
                gesture: .singleTap,
                action: .serviceCall(serviceId: "speak", action: "dictation_toggle", arguments: [:])
            ),
            MacroBinding(
                id: "hw-k1-double-tap",
                key: "k1",
                gesture: .doubleTap,
                action: .serviceCall(serviceId: "speak", action: "dictation_cancel", arguments: [:])
            ),
            MacroBinding(
                id: "hw-k2-single-tap",
                key: "k2",
                gesture: .singleTap,
                action: .serviceCall(
                    serviceId: "mux",
                    action: "inject",
                    arguments: [
                        "surface": .string("mux"),
                        "events": .array([
                            .object([
                                "kind": .string("key_tap"),
                                "key": .string("ArrowDown"),
                                "modifiers": .array([.string("cmd")]),
                                "count": .int(1),
                            ])
                        ]),
                    ]
                )
            ),
            MacroBinding(
                id: "hw-k2-double-tap",
                key: "k2",
                gesture: .doubleTap,
                action: .serviceCall(
                    serviceId: "buddy",
                    action: "minigame_start",
                    arguments: ["game_id": .string("crabby-jump")]
                )
            ),
            MacroBinding(
                id: "hw-k2-hold",
                key: "k2",
                gesture: .hold,
                action: .serviceCall(
                    serviceId: "buddy",
                    action: "minigame_start",
                    arguments: ["game_id": .string("crabby-jump")]
                )
            ),
            MacroBinding(
                id: "hw-k3-single-tap",
                key: "k3",
                gesture: .singleTap,
                action: .serviceCall(
                    serviceId: "buddy",
                    action: "care",
                    arguments: ["action": .string("pet")]
                )
            ),
            MacroBinding(
                id: "hw-k3-double-tap",
                key: "k3",
                gesture: .doubleTap,
                action: .serviceCall(
                    serviceId: "buddy",
                    action: "care",
                    arguments: ["action": .string("feed")]
                )
            ),
            MacroBinding(
                id: "hw-k1-k2-k3-chord",
                key: "k1+k2+k3",
                gesture: .chord(keys: ["k1", "k2", "k3"]),
                action: .serviceCall(
                    serviceId: "buddy",
                    action: "minigame_start",
                    arguments: ["game_id": .string("crabby-jump")]
                )
            ),
        ]
    }

    /// Default `StateTable`-triggered `macro_layers[]` registered on `owo-macrosd` boot.
    public static func defaultRegisteredLayers() -> [RegisteredMacroLayer] {
        [
            RegisteredMacroLayer(
                spec: MacroLayerSpec(
                    layerId: "minigame",
                    whenState: MacroLayerTrigger(
                        serviceId: "buddy",
                        key: "buddy.minigame",
                        summaryState: .working
                    ),
                    ttlMs: 300_000,
                    priority: 2
                ),
                bindings: [
                    MacroBinding(
                        id: "minigame-k1-jump",
                        key: "k1",
                        gesture: .keyDown,
                        action: .serviceCall(
                            serviceId: "buddy",
                            action: "minigame_input",
                            arguments: ["input": .string("jump")]
                        )
                    ),
                    MacroBinding(
                        id: "minigame-k2-action",
                        key: "k2",
                        gesture: .keyDown,
                        action: .serviceCall(
                            serviceId: "buddy",
                            action: "minigame_input",
                            arguments: ["input": .string("action")]
                        )
                    ),
                    MacroBinding(
                        id: "minigame-k3-stop",
                        key: "k3",
                        gesture: .keyDown,
                        action: .serviceCall(
                            serviceId: "buddy",
                            action: "minigame_stop",
                            arguments: [:]
                        )
                    ),
                ],
                zeroDownLag: true
            )
        ]
    }

    /// Builds the v2 `AbilityManifest` for `service_id: "macros"` with Draft 2020-12 satisfiable schemas.
    public static func defaultAbilityManifest() -> AbilityManifest {
        let pauseSchema: [String: JSONValue] = [
            "type": .string("object"),
            "required": .array([.string("paused")]),
            "additionalProperties": .bool(false),
            "properties": .object(["paused": .object(["type": .string("boolean")])]),
        ]
        return AbilityManifest(
            commands: [
                CommandSpec(
                    name: "macros.inject",
                    description: "Inject synthetic key or hardware input events in-process without OS-global CGEvent synthesis.",
                    inputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("events")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "surface": .object(["type": .string("string")]),
                            "events": .object([
                                "type": .string("array"),
                                "minItems": .int(1),
                                "maxItems": .int(256),
                            ]),
                        ]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("dispatched")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "dispatched": .object(["type": .string("integer"), "minimum": .int(0)])
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: false
                ),
                CommandSpec(
                    name: "macros.list_layers",
                    description: "List active StateTable-triggered macro_layers[] sorted by priority.",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([:]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("layers")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "layers": .object([
                                "type": .string("array"),
                                "items": .object(["type": .string("string")]),
                            ])
                        ]),
                    ],
                    riskTier: .readOnly,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.set_paused",
                    description: "Suspend or resume input gestures without changing bindings.",
                    inputSchema: pauseSchema,
                    outputSchema: pauseSchema,
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.reset_wooting",
                    description: "Restore the Wooting UwU preset and keep other macro IDs.",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([:]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("total")]),
                        "properties": .object(["total": .object(["type": .string("integer")])]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.status",
                    description: "Return read-only health, TCC trust, device count, and loop-guardrail telemetry for owo-macrosd.",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([:]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("service_id"), .string("active_layers")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "service_id": .object(["type": .string("string")]),
                            "active_layers": .object(["type": .string("integer"), "minimum": .int(0)]),
                            "suppressed_self_logs": .object(["type": .string("integer"), "minimum": .int(0)]),
                            "binding_count": .object(["type": .string("integer"), "minimum": .int(0)]),
                            "connected_devices": .object(["type": .string("integer"), "minimum": .int(0)]),
                            "paused": .object(["type": .string("boolean")]),
                            "capturing": .object(["type": .string("boolean")]),
                            "accessibility_trusted": .object(["type": .string("boolean")]),
                            "input_monitoring_trusted": .object(["type": .string("boolean")]),
                        ]),
                    ],
                    riskTier: .readOnly,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.list",
                    description: "List all configured user and default macro bindings.",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([:]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("bindings")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "bindings": .object(["type": .string("array")])
                        ]),
                    ],
                    riskTier: .readOnly,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.upsert",
                    description: "Create or update a macro binding (auto-generates id if omitted, merges partial edits by id, supports shell_command script/cwd or command/args) and persist atomically to macros.json.",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(true),
                        "properties": .object([
                            "binding": .object([
                                "type": .string("object"),
                                "description": .string("Macro binding payload (or pass fields directly at top level)."),
                            ]),
                            "id": .object([
                                "type": .string("string"),
                                "description": .string("Existing macro id to edit in-place, or omit to auto-generate a slug id on create."),
                            ]),
                            "name": .object(["type": .string("string")]),
                            "enabled": .object(["type": .string("boolean")]),
                            "key": .object(["type": .string("string")]),
                            "modifiers": .object([
                                "type": .string("array"),
                                "items": .object(["type": .string("string")]),
                            ]),
                            "gesture": .object(["type": .string("string")]),
                            "trigger": .object(["type": .string("object")]),
                            "action": .object([
                                "type": .string("object"),
                                "description": .string("Action object: shell_command ({kind:'shell_command', script:'...', cwd?}) or legacy command+args, service_call, send_keystroke, clipboard_text, or observe_only."),
                                "properties": .object([
                                    "kind": .object([
                                        "type": .string("string"),
                                        "enum": .array([
                                            .string("shell_command"),
                                            .string("service_call"),
                                            .string("send_keystroke"),
                                            .string("clipboard_text"),
                                            .string("observe_only"),
                                        ]),
                                    ]),
                                    "script": .object(["type": .string("string")]),
                                    "command": .object(["type": .string("string")]),
                                    "args": .object([
                                        "type": .string("array"),
                                        "items": .object(["type": .string("string")]),
                                    ]),
                                    "cwd": .object(["type": .string("string")]),
                                    "service_id": .object(["type": .string("string")]),
                                    "action": .object(["type": .string("string")]),
                                    "arguments": .object(["type": .string("object")]),
                                    "key": .object(["type": .string("string")]),
                                    "modifiers": .object([
                                        "type": .string("array"),
                                        "items": .object(["type": .string("string")]),
                                    ]),
                                    "text": .object(["type": .string("string")]),
                                    "auto_paste": .object(["type": .string("boolean")]),
                                    "label": .object(["type": .string("string")]),
                                ]),
                            ]),
                        ]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("binding"), .string("total")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "binding": .object(["type": .string("object")]),
                            "total": .object(["type": .string("integer"), "minimum": .int(0)]),
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.delete",
                    description: "Delete a macro binding by id and persist atomically to macros.json.",
                    inputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("id")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "id": .object(["type": .string("string"), "minLength": .int(1)])
                        ]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("deleted"), .string("id")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "deleted": .object(["type": .string("boolean")]),
                            "id": .object(["type": .string("string")]),
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.trigger",
                    description: "Immediately trigger a macro binding by id.",
                    inputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("id")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "id": .object(["type": .string("string"), "minLength": .int(1)])
                        ]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("triggered"), .string("binding_id")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "triggered": .object(["type": .string("boolean")]),
                            "binding_id": .object(["type": .string("string")]),
                            "control_dispatched": .object(["type": .string("boolean")]),
                            "observation_emitted": .object(["type": .string("boolean")]),
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: false
                ),
                CommandSpec(
                    name: "macros.devices",
                    description: "List attached external USB HID keypads (including Wooting UwU) and Input Monitoring status.",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([:]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("devices")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "devices": .object(["type": .string("array")]),
                            "input_monitoring_trusted": .object(["type": .string("boolean")]),
                        ]),
                    ],
                    riskTier: .readOnly,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.capture_start",
                    description: "Start one-shot press-to-record keybind capture across HID keypads and global hotkeys.",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "timeout_ms": .object(["type": .string("integer"), "minimum": .int(500), "maximum": .int(60_000)])
                        ]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("active")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "active": .object(["type": .string("boolean")]),
                            "started_at_ms": .object(["type": .string("integer"), "minimum": .int(0)]),
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: false
                ),
                CommandSpec(
                    name: "macros.capture_stop",
                    description: "Stop press-to-record capture and return any captured KeybindTrigger.",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([:]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("active")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "active": .object(["type": .string("boolean")]),
                            "captured": .object(["type": .array([.string("object"), .string("null")])]),
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.panel_open",
                    description: "Open the OwO Macros management panel (when running with a UI host).",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "tab": .object([
                                "type": .string("string"),
                                "enum": .array([.string("macros"), .string("keypad"), .string("settings")]),
                            ])
                        ]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("opened")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "opened": .object(["type": .string("boolean")])
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.panel_close",
                    description: "Close the OwO Macros management panel (when running with a UI host).",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([:]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("closed")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "closed": .object(["type": .string("boolean")])
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.request_permission",
                    description: "Prompt, open System Settings for, or recheck macOS Accessibility, Input Monitoring, or Automation TCC permissions.",
                    inputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("permission")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "permission": .object([
                                "type": .string("string"),
                                "enum": .array([.string("accessibility"), .string("input_monitoring"), .string("automation")]),
                            ]),
                            "mode": .object([
                                "type": .string("string"),
                                "enum": .array([
                                    .string("auto"),
                                    .string("prompt"),
                                    .string("open_settings"),
                                    .string("recheck"),
                                ]),
                            ]),
                        ]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([
                            .string("permission"),
                            .string("status"),
                            .string("action_taken"),
                            .string("watching"),
                            .string("requires_restart"),
                            .string("settings_url"),
                        ]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "permission": .object(["type": .string("string")]),
                            "status": .object([
                                "type": .string("string"),
                                "enum": .array([.string("granted"), .string("denied"), .string("not_determined")]),
                            ]),
                            "action_taken": .object(["type": .string("string")]),
                            "watching": .object(["type": .string("boolean")]),
                            "requires_restart": .object(["type": .string("boolean")]),
                            "settings_url": .object(["type": .string("string")]),
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "macros.relaunch",
                    description: "Cleanly relaunch OwO Macros (for example after granting macOS Input Monitoring when process restart is required).",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([:]),
                    ],
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("relaunching"), .string("reason")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "relaunching": .object(["type": .string("boolean")]),
                            "reason": .object(["type": .string("string")]),
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
            ],
            events: [
                EventSpec(
                    topic: "macros.fired",
                    description: "Emitted when a macro binding resolves and dispatches."
                ),
                EventSpec(
                    topic: "macros.layer_changed",
                    description: "Emitted when a StateTable-triggered macro layer activates or pops."
                ),
            ],
            surfaces: [
                SurfaceSpec(
                    surface: "macros",
                    title: "OwO Macros",
                    description: "Input macro dispatcher supporting Wooting UwU HID, selective CGEventTap, and macros.inject.",
                    supportsCapture: true,
                    supportsInject: true
                )
            ],
            macroLayers: []
        )
    }

    // MARK: - RPC Command Router (`service.call` parity)

    /// Handles an incoming `service.call` action targeting `service_id == "macros"`.
    public func handleServiceCall(
        action: String,
        arguments: [String: JSONValue],
        callStack: [String] = []
    ) throws -> [String: JSONValue] {
        switch action {
        case "inject":
            let batch = try decodeFromJSONObject(InjectBatchParams.self, from: arguments)
            let outcomes = try handleInjectBatch(batch, callStack: callStack)
            return ["dispatched": .int(Int64(outcomes.count))]

        case "list_layers":
            let ids = layerManager.activeLayers().map { JSONValue.string($0.layerId) }
            return ["layers": .array(ids)]

        case "set_paused":
            guard let paused = arguments["paused"]?.boolValue else {
                throw OwoCtlError.invalidParams("macros.set_paused requires boolean 'paused'")
            }
            setPaused(paused)
            return ["paused": .bool(paused)]

        case "reset_wooting":
            let bindings = try resetBindings {
                let preset = Self.defaultWootingUwUBindings()
                let reserved = Set(preset.map(\.id)).union(["uwu_middle_session_next"])
                // First match wins. An explicit reset gives preset gestures priority over overlapping user bindings.
                return preset + currentBindings().filter { !reserved.contains($0.id) }
            }
            return ["total": .int(Int64(bindings.count))]

        case "status":
            let activeCount = layerManager.activeLayers().count
            let devices = host.devices()
            let trust = host.trustStatus()
            return [
                "service_id": .string(serviceId),
                "active_layers": .int(Int64(activeCount)),
                "suppressed_self_logs": .int(Int64(clamping: suppressedSelfLogCount)),
                "binding_count": .int(Int64(currentBindings().count)),
                "connected_devices": .int(Int64(devices.count)),
                "paused": .bool(isPaused),
                "capturing": .bool(captureController.isCapturing),
                "accessibility_trusted": .bool(trust.accessibility),
                "input_monitoring_trusted": .bool(trust.inputMonitoring),
            ]

        case "list":
            let encoded = try currentBindings().map { JSONValue.object(try encodeToJSONObject($0)) }
            return ["bindings": .array(encoded)]

        case "upsert":
            let rawObj: [String: JSONValue]
            if let nested = arguments["binding"]?.objectValue {
                rawObj = nested
            } else {
                rawObj = arguments
            }
            let (binding, all) = try upsertPartialBinding(from: rawObj)
            return [
                "binding": .object(try encodeToJSONObject(binding)),
                "total": .int(Int64(all.count)),
            ]

        case "delete":
            guard let id = arguments["id"]?.stringValue, !id.isEmpty else {
                throw OwoCtlError.invalidParams("macros.delete requires non-empty string 'id'")
            }
            let deleted = try deleteBinding(id: id)
            return [
                "deleted": .bool(deleted),
                "id": .string(id),
            ]

        case "trigger":
            guard let id = arguments["id"]?.stringValue, !id.isEmpty else {
                throw OwoCtlError.invalidParams("macros.trigger requires non-empty string 'id'")
            }
            let outcome = try triggerBinding(id: id, callStack: callStack)
            return [
                "triggered": .bool(true),
                "binding_id": .string(outcome.bindingId ?? id),
                "control_dispatched": .bool(outcome.controlCallDispatched),
                "observation_emitted": .bool(outcome.observationEmitted),
            ]

        case "devices":
            let devices = host.devices()
            let trust = host.trustStatus()
            let encoded = try devices.map { JSONValue.object(try encodeToJSONObject($0)) }
            return [
                "devices": .array(encoded),
                "input_monitoring_trusted": .bool(trust.inputMonitoring),
            ]

        case "capture_start":
            let timeoutMs = arguments["timeout_ms"]?.uintValue ?? KeybindCaptureController.defaultTimeoutMs
            let boundedTimeout = max(500, min(60_000, timeoutMs))
            let status = captureController.startCapture(nowMs: clock.nowMs(), timeoutMs: boundedTimeout, onCaptured: onCaptured)
            host.deadlineChanged()
            if !host.trustStatus().accessibility {
                host.permissionRequired(.accessibility)
            }
            var out: [String: JSONValue] = ["active": .bool(status.active)]
            if let started = status.startedAtMs {
                out["started_at_ms"] = .int(Int64(clamping: started))
            }
            return out

        case "capture_stop":
            let status = captureController.stopCapture()
            let capturedValue: JSONValue
            if let trig = status.captured {
                capturedValue = .object(try encodeToJSONObject(trig))
            } else {
                capturedValue = .null
            }
            return [
                "active": .bool(status.active),
                "captured": capturedValue,
            ]

        case "panel_open":
            let requestedTab = arguments["tab"]?.stringValue
            let opened = host.openPanel(tab: requestedTab)
            return ["opened": .bool(opened)]

        case "panel_close":
            let closed = host.closePanel()
            return ["closed": .bool(closed)]

        case "request_permission":
            guard let rawPerm = arguments["permission"]?.stringValue,
                let permission = MacroPermissionId(rawValue: rawPerm)
            else {
                throw OwoCtlError.invalidParams(
                    "macros.request_permission requires 'permission' in ['accessibility', 'input_monitoring', 'automation']"
                )
            }
            let mode: MacroPermissionRequestMode
            if let rawMode = arguments["mode"]?.stringValue {
                guard let parsed = MacroPermissionRequestMode(rawValue: rawMode) else {
                    throw OwoCtlError.invalidParams(
                        "macros.request_permission 'mode' must be one of auto|prompt|open_settings|recheck"
                    )
                }
                mode = parsed
            } else if arguments["mode"] != nil && arguments["mode"] != .null {
                throw OwoCtlError.invalidParams("macros.request_permission 'mode' must be a string")
            } else {
                mode = .auto
            }
            let result: MacroPermissionRequestResult
            if let handled = try host.requestPermission(permission, mode: mode) {
                result = handled
            } else {
                let trust = host.trustStatus()
                let fallbackStatus: MacroPermissionStatus
                switch permission {
                case .accessibility: fallbackStatus = trust.accessibility ? .granted : .denied
                case .inputMonitoring: fallbackStatus = trust.inputMonitoring ? .granted : .denied
                case .automation: fallbackStatus = .notDetermined
                }
                let granted = fallbackStatus == .granted
                result = MacroPermissionRequestResult(
                    permission: permission.rawValue,
                    status: fallbackStatus,
                    actionTaken: granted ? "already_granted" : (mode == .recheck ? "rechecked" : "settings_url_returned"),
                    watching: false,
                    requiresRestart: false,
                    settingsUrl: permission.settingsURL
                )
            }
            if result.status == .granted {
                retryPendingPermissionActionsIfTrusted()
            }
            return try encodeToJSONObject(result)

        case "relaunch":
            let relaunching = host.relaunch()
            return [
                "relaunching": .bool(relaunching),
                "reason": .string(relaunching ? "relaunch_scheduled" : "relaunch_unavailable"),
            ]

        default:
            throw OwoCtlError.remoteError(
                ErrorObject(code: .methodNotFound, message: "unknown macros action '\(action)'")
            )
        }
    }

    // MARK: - Unified Input Entry Points

    /// Converges `hw.input.key` events from `owo-hw-broker` through the unified pipeline.
    public func handleHwInputKeyEvent(
        _ event: EventEmitParams,
        callStack: [String] = [],
        reactionDepth: Int = 0
    ) throws -> [DispatchOutcome] {
        let unified = try HwInputKeyParser.parse(event, nowMs: clock.nowMs())
        return try processInput(unified, callStack: callStack, reactionDepth: reactionDepth)
    }

    /// Converges `CGEventTap` global hotkey events through the unified pipeline.
    public func handleGlobalHotkey(
        _ event: UnifiedInputEvent,
        callStack: [String] = [],
        reactionDepth: Int = 0
    ) throws -> [DispatchOutcome] {
        return try processInput(event, callStack: callStack, reactionDepth: reactionDepth)
    }

    /// Converges `IOHIDManager` USB HID keypad events (e.g. Wooting UwU) through the unified pipeline.
    public func handleHidKeypadEvent(
        _ event: UnifiedInputEvent,
        callStack: [String] = [],
        reactionDepth: Int = 0
    ) throws -> [DispatchOutcome] {
        return try processInput(event, callStack: callStack, reactionDepth: reactionDepth)
    }

    /// Executes an in-process `macros.inject` batch (`OwO-Workshop/owo-core#2`) with zero
    /// OS-global `CGEvent` synthesis. Tracks a deterministic virtual timestamp offset so
    /// `.keyHold` and `.advanceMs` work identically under both `ManualClock` and `UptimeClock`.
    public func handleInjectBatch(
        _ batch: InjectBatchParams,
        callStack: [String] = [],
        reactionDepth: Int = 0
    ) throws -> [DispatchOutcome] {
        try batch.validate()
        var outcomes: [DispatchOutcome] = []
        let manualClock = clock as? ManualClock
        var virtualOffsetMs: UInt64 = 0

        func currentInjectMs() -> UInt64 {
            if let manualClock {
                return manualClock.nowMs()
            }
            let (sum, overflow) = clock.nowMs().addingReportingOverflow(virtualOffsetMs)
            return overflow ? UInt64.max : sum
        }

        func advanceInject(ms: UInt64) {
            if let manualClock {
                manualClock.advance(ms: ms)
            } else {
                let (sum, overflow) = virtualOffsetMs.addingReportingOverflow(ms)
                virtualOffsetMs = overflow ? UInt64.max : sum
            }
        }

        for ev in batch.events {
            switch ev {
            case .keyDown(let key, let mods):
                let input = UnifiedInputEvent(
                    source: .injected,
                    key: key,
                    modifiers: Set(mods),
                    phase: .down,
                    timestampMs: currentInjectMs()
                )
                outcomes.append(
                    contentsOf: try processInput(input, callStack: callStack, reactionDepth: reactionDepth)
                )

            case .keyUp(let key, let mods):
                let input = UnifiedInputEvent(
                    source: .injected,
                    key: key,
                    modifiers: Set(mods),
                    phase: .up,
                    timestampMs: currentInjectMs()
                )
                outcomes.append(
                    contentsOf: try processInput(input, callStack: callStack, reactionDepth: reactionDepth)
                )

            case .keyTap(let key, let mods, let count):
                let modSet = Set(mods)
                for idx in 0..<count {
                    let down = UnifiedInputEvent(
                        source: .injected,
                        key: key,
                        modifiers: modSet,
                        phase: .down,
                        timestampMs: currentInjectMs()
                    )
                    outcomes.append(
                        contentsOf: try processInput(down, callStack: callStack, reactionDepth: reactionDepth)
                    )
                    advanceInject(ms: 10)
                    let up = UnifiedInputEvent(
                        source: .injected,
                        key: key,
                        modifiers: modSet,
                        phase: .up,
                        timestampMs: currentInjectMs()
                    )
                    outcomes.append(
                        contentsOf: try processInput(up, callStack: callStack, reactionDepth: reactionDepth)
                    )
                    if idx + 1 < count {
                        advanceInject(ms: 40)
                    }
                }

            case .keyHold(let key, let mods, let durationMs):
                let modSet = Set(mods)
                let down = UnifiedInputEvent(
                    source: .injected,
                    key: key,
                    modifiers: modSet,
                    phase: .down,
                    timestampMs: currentInjectMs()
                )
                outcomes.append(
                    contentsOf: try processInput(down, callStack: callStack, reactionDepth: reactionDepth)
                )
                advanceInject(ms: durationMs)
                outcomes.append(
                    contentsOf: try tick(
                        atMs: currentInjectMs(),
                        callStack: callStack,
                        reactionDepth: reactionDepth
                    )
                )
                let up = UnifiedInputEvent(
                    source: .injected,
                    key: key,
                    modifiers: modSet,
                    phase: .up,
                    timestampMs: currentInjectMs()
                )
                outcomes.append(
                    contentsOf: try processInput(up, callStack: callStack, reactionDepth: reactionDepth)
                )

            case .hardwareKey(let keyId, let pressed):
                let input = UnifiedInputEvent(
                    source: .injected,
                    key: keyId,
                    modifiers: [],
                    phase: pressed ? .down : .up,
                    timestampMs: currentInjectMs()
                )
                outcomes.append(
                    contentsOf: try processInput(input, callStack: callStack, reactionDepth: reactionDepth)
                )

            case .advanceMs(let ms):
                advanceInject(ms: ms)
                outcomes.append(
                    contentsOf: try tick(
                        atMs: currentInjectMs(),
                        callStack: callStack,
                        reactionDepth: reactionDepth
                    )
                )
            }
        }
        return outcomes
    }

    /// Processes a single normalized input event through press-to-record capture, gesture resolution,
    /// layer lookup, loop guardrails, and split Observation + Control dispatch.
    public func processInput(
        _ event: UnifiedInputEvent,
        callStack: [String] = [],
        reactionDepth: Int = 0
    ) throws -> [DispatchOutcome] {
        try enforceReactionDepthGuard(reactionDepth)

        // One-shot press-to-record capture consumes events before macro dispatch.
        if captureController.intercept(event) {
            return []
        }

        var dispatchErrors: [(MacroBinding, Error)] = []
        var pendingAsyncActions: [PendingAsyncAction] = []
        defer {
            executeAsyncActions(pendingAsyncActions)
            if let onDispatchError {
                for (binding, err) in dispatchErrors {
                    onDispatchError(binding, err)
                }
            }
        }
        let planned: [PlannedDispatch]
        lock.lock()
        do {
            guard !_isPaused else {
                lock.unlock()
                return []
            }
            let zeroDownLag = layerManager.requiresZeroDownLag(
                forKey: event.key,
                modifiers: event.modifiers,
                nowMs: event.timestampMs
            )
            var gestures = KeyCapabilityMask.allGestures
            if event.source == .hidKeypad, event.phase == .down, !zeroDownLag {
                let layers = layerManager.activeLayers(nowMs: event.timestampMs)
                let assigned = (layers.flatMap(\.bindings) + _baseBindings).reduce(into: KeyCapabilityMask.none) {
                    $0.formUnion($1.capability(for: event))
                }
                if assigned.contains(.singleTap) { gestures = assigned }
            }
            let resolved = gestureEngine.process(event, zeroDownLag: zeroDownLag, assignedGestures: gestures)
            planned = try planResolvedLocked(
                resolved,
                callStack: callStack,
                asyncActions: &pendingAsyncActions
            )
            lock.unlock()
        } catch {
            lock.unlock()
            throw error
        }
        return executePlannedDispatches(planned, errors: &dispatchErrors)
    }

    /// Advances time-based gesture timers, capture timeouts, and lease expirations at `atMs`.
    public func tick(
        atMs: UInt64? = nil,
        callStack: [String] = [],
        reactionDepth: Int = 0
    ) throws -> [DispatchOutcome] {
        try enforceReactionDepthGuard(reactionDepth)
        var dispatchErrors: [(MacroBinding, Error)] = []
        var pendingAsyncActions: [PendingAsyncAction] = []
        let nowMs = atMs ?? clock.nowMs()
        defer {
            executeAsyncActions(pendingAsyncActions)
            if let onDispatchError {
                for (binding, err) in dispatchErrors {
                    onDispatchError(binding, err)
                }
            }
        }
        let planned: [PlannedDispatch]
        lock.lock()
        do {
            captureController.tick(nowMs: nowMs)
            _ = layerManager.expireLeases(nowMs: nowMs)
            let resolved = gestureEngine.tick(nowMs: nowMs)
            planned = try planResolvedLocked(
                resolved,
                callStack: callStack,
                asyncActions: &pendingAsyncActions
            )
            lock.unlock()
        } catch {
            lock.unlock()
            throw error
        }
        let outcomes = executePlannedDispatches(planned, errors: &dispatchErrors)
        let pendingRetries = collectReadyPermissionRetries(nowMs: nowMs)
        if !pendingRetries.isEmpty {
            pendingAsyncActions.append(contentsOf: pendingRetries)
        }
        return outcomes
    }

    /// Returns milliseconds remaining until the earliest pending gesture timer, capture timeout,
    /// layer lease expiration, or permission-retry TTL relative to `nowMs` (`0` if already due,
    /// `nil` when completely idle so the daemon loop can block in `poll(-1)`).
    public func nextDeadlineMs(nowMs: UInt64? = nil) -> UInt64? {
        let now = nowMs ?? clock.nowMs()
        lock.lock()
        defer { lock.unlock() }

        var earliest = gestureEngine.nextDeadlineMs(nowMs: now)
        if let captureWait = captureController.nextDeadlineMs(nowMs: now) {
            earliest = earliest.map { min($0, captureWait) } ?? captureWait
        }
        if let layerWait = layerManager.nextDeadlineMs(nowMs: now) {
            earliest = earliest.map { min($0, layerWait) } ?? layerWait
        }
        for retry in _pendingPermissionRetries {
            let remaining = retry.expiresAtMs > now ? (retry.expiresAtMs - now) : 0
            earliest = earliest.map { min($0, remaining) } ?? remaining
        }
        return earliest
    }

    /// Replays unexpired `sendKeystroke` / `autoPaste` actions queued on `accessibilityPermissionDenied`
    /// as soon as Accessibility becomes trusted (never while paused, and never evaluating TCC IPC under `lock`).
    public func retryPendingPermissionActionsIfTrusted(atMs: UInt64? = nil) {
        let nowMs = atMs ?? clock.nowMs()
        let ready = collectReadyPermissionRetries(nowMs: nowMs)
        if !ready.isEmpty {
            executeAsyncActions(ready)
        }
    }

    private func enqueuePermissionRetry(binding: MacroBinding, action: MacroAction) {
        let nowMs = clock.nowMs()
        let (expires, overflow) = nowMs.addingReportingOverflow(Self.pendingPermissionActionTTLMs)
        let expiresAtMs = overflow ? UInt64.max : expires
        lock.lock()
        _pendingPermissionRetries.removeAll { $0.expiresAtMs <= nowMs }
        if _pendingPermissionRetries.count >= Self.maxPendingPermissionActions {
            _pendingPermissionRetries.removeFirst()
        }
        _pendingPermissionRetries.append(PendingPermissionRetry(binding: binding, action: action, expiresAtMs: expiresAtMs))
        lock.unlock()
        host.deadlineChanged()
        host.permissionRequired(.accessibility)
    }

    private func collectReadyPermissionRetries(nowMs: UInt64) -> [PendingAsyncAction] {
        lock.lock()
        guard !_pendingPermissionRetries.isEmpty else {
            lock.unlock()
            return []
        }
        _pendingPermissionRetries.removeAll { $0.expiresAtMs <= nowMs }
        guard !_pendingPermissionRetries.isEmpty, !_isPaused else {
            lock.unlock()
            return []
        }
        lock.unlock()

        // Evaluate TCC trust outside `lock` so Mach IPC never blocks hot input dispatch.
        guard host.trustStatus().accessibility else { return [] }

        lock.lock()
        defer { lock.unlock() }
        _pendingPermissionRetries.removeAll { $0.expiresAtMs <= nowMs }
        guard !_isPaused, !_pendingPermissionRetries.isEmpty else { return [] }
        let items = _pendingPermissionRetries
        _pendingPermissionRetries.removeAll(keepingCapacity: true)
        return items.map { ($0.binding, $0.action, nil, false) }
    }

    // MARK: - Loop Guardrail #2: Self-Log Suppression

    /// Returns `true` iff `record` originated from this daemon (`service == "macros"` or matching
    /// `origin_client_id`) and MUST be suppressed to prevent observation feedback loops.
    public func shouldSuppressObservedLog(_ record: LogRecord) -> Bool {
        if record.service == serviceId {
            return true
        }
        if let mine = sink.clientId,
            let origin = record.payload.objectValue?["origin_client_id"]?.stringValue,
            origin == mine
        {
            return true
        }
        return false
    }

    /// Passive `log.subscribe` observer enforcing self-log suppression and wildcard -> `nil`
    /// (never emits `service.call` mutations in response to log streams).
    @discardableResult
    public func observeLogRecord(_ record: LogRecord) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if shouldSuppressObservedLog(record) {
            _suppressedSelfLogCount += 1
            return false
        }
        _observedExternalLogCount += 1
        return true
    }

    // MARK: - Internal Resolution & Dual Observation/Control Dispatch

    private func enforceReactionDepthGuard(_ reactionDepth: Int) throws {
        // Loop Guardrail #4: `reaction_depth == 0` fail-closed.
        if reactionDepth != 0 {
            throw OwoCtlError.cycleDetected(
                "reaction_depth \(reactionDepth) must be 0 to prevent recursive macro chains"
            )
        }
    }

    private struct PlannedDispatch {
        let gesture: ResolvedGesture
        let layerId: String?
        let binding: MacroBinding?
        let startNs: UInt64
        let serviceCall: ServiceCallParams?
        let unmatchedRepost: GlobalShortcutMatch?
        let emitObservation: Bool
    }

    private func planResolvedLocked(
        _ gestures: [ResolvedGesture],
        callStack: [String],
        asyncActions: inout [PendingAsyncAction]
    ) throws -> [PlannedDispatch] {
        var planned: [PlannedDispatch] = []
        planned.reserveCapacity(gestures.count)

        for gesture in gestures {
            let startNs = clock.nowNs()
            let (matchedLayerId, matchedBinding) = resolveBinding(for: gesture)

            // Loop Guardrail #3: wildcard unmatched gestures return nil (zero fallback RPC mutations).
            guard let binding = matchedBinding else {
                let shortcut: GlobalShortcutMatch?
                if let candidate = Self.passThroughShortcut(for: gesture),
                    Self.swallowedShortcuts(in: _baseBindings).contains(candidate)
                {
                    shortcut = candidate
                } else {
                    shortcut = nil
                }
                planned.append(
                    PlannedDispatch(
                        gesture: gesture,
                        layerId: matchedLayerId,
                        binding: nil,
                        startNs: startNs,
                        serviceCall: nil,
                        unmatchedRepost: shortcut,
                        emitObservation: false
                    )
                )
                continue
            }

            planned.append(
                try planSingleBindingLocked(
                    binding: binding,
                    matchedLayerId: matchedLayerId,
                    gesture: gesture,
                    startNs: startNs,
                    callStack: callStack,
                    asyncActions: &asyncActions
                )
            )
        }

        return planned
    }

    private func planSingleBindingLocked(
        binding: MacroBinding,
        matchedLayerId: String?,
        gesture: ResolvedGesture,
        startNs: UInt64? = nil,
        callStack: [String],
        asyncActions: inout [PendingAsyncAction]
    ) throws -> PlannedDispatch {
        let t0 = startNs ?? clock.nowNs()
        var serviceCall: ServiceCallParams?
        let emitObservation = true

        switch binding.action {
        case .serviceCall(let targetService, let action, let arguments):
            // Loop Guardrail #4: mirror `owod/src/registry.rs` — push `serviceId` only if not
            // already pushed by `owod` on an incoming forwarded `service.call`, then validate
            // `targetService` against cycles and depth >= 8.
            let outgoingStack: [String]
            if callStack.last == serviceId {
                outgoingStack = callStack
            } else {
                outgoingStack = try validateCallStack(callStack, targetService: serviceId)
            }
            _ = try validateCallStack(outgoingStack, targetService: targetService)
            serviceCall = ServiceCallParams(
                serviceId: targetService,
                action: action,
                arguments: arguments,
                callStack: outgoingStack
            )

        case .shellCommand, .clipboardText, .sendKeystroke:
            // Defer shell/clipboard/keystroke work until after lock release so hot dispatch stays < 150 us.
            asyncActions.append((binding, binding.action, Self.passThroughShortcut(for: gesture), true))

        case .observeOnly:
            break
        }

        return PlannedDispatch(
            gesture: gesture,
            layerId: matchedLayerId,
            binding: binding,
            startNs: t0,
            serviceCall: serviceCall,
            unmatchedRepost: nil,
            emitObservation: emitObservation
        )
    }

    private func executePlannedDispatches(
        _ planned: [PlannedDispatch],
        errors: inout [(MacroBinding, Error)]
    ) -> [DispatchOutcome] {
        planned.map { executePlannedDispatch($0, errors: &errors) }
    }

    private func executePlannedDispatch(
        _ planned: PlannedDispatch,
        errors: inout [(MacroBinding, Error)]
    ) -> DispatchOutcome {
        if let shortcut = planned.unmatchedRepost {
            repost(shortcut)
        }
        guard let binding = planned.binding else {
            let elapsedNs = clock.nowNs() &- planned.startNs
            return DispatchOutcome(
                gesture: planned.gesture,
                layerId: planned.layerId,
                bindingId: nil,
                observationEmitted: false,
                controlCallDispatched: false,
                dispatchLatencyNs: elapsedNs
            )
        }

        var controlDispatched = false
        var rpcFailed = false
        if let callParams = planned.serviceCall {
            do {
                _ = try sink.invokeServiceCall(callParams)
                controlDispatched = true
            } catch {
                rpcFailed = true
                errors.append((binding, error))
            }
        } else if case .shellCommand = binding.action {
            controlDispatched = true
        } else if case .clipboardText = binding.action {
            controlDispatched = true
        } else if case .sendKeystroke = binding.action {
            controlDispatched = true
        }

        if rpcFailed {
            let elapsedNs = clock.nowNs() &- planned.startNs
            return DispatchOutcome(
                gesture: planned.gesture,
                layerId: planned.layerId,
                bindingId: binding.id,
                observationEmitted: false,
                controlCallDispatched: false,
                dispatchLatencyNs: elapsedNs
            )
        }

        var observationEmitted = false
        if planned.emitObservation {
            var logPayload: [String: JSONValue] = [
                "binding_id": .string(binding.id),
                "key": .string(planned.gesture.key),
                "keys": .array(planned.gesture.keys.map { .string($0) }),
                "gesture": .string(planned.gesture.kind.wireName),
                "source": .string(planned.gesture.source.rawValue),
                "latency_ms": .int(Int64(clamping: planned.gesture.latencyMs)),
            ]
            if let layerId = planned.layerId {
                logPayload["layer_id"] = .string(layerId)
            }
            if let cid = sink.clientId {
                logPayload["origin_client_id"] = .string(cid)
            }
            let logParams = LogEmitParams(
                tsMs: clock.unixEpochMs(),
                tsMonoNs: planned.startNs,
                level: .info,
                service: serviceId,
                kind: .event,
                message: Self.macroFiredLogMessage,
                payload: .object(logPayload)
            )
            do {
                try sink.emitObservationLog(logParams)
                observationEmitted = true
            } catch {
                errors.append((binding, error))
            }
        }

        let elapsedNs = clock.nowNs() &- planned.startNs
        return DispatchOutcome(
            gesture: planned.gesture,
            layerId: planned.layerId,
            bindingId: binding.id,
            observationEmitted: observationEmitted,
            controlCallDispatched: controlDispatched,
            dispatchLatencyNs: elapsedNs
        )
    }

    private func executeAsyncActions(_ actions: [PendingAsyncAction]) {
        guard !actions.isEmpty else { return }
        let errHandler = onDispatchError
        for (binding, action, passThroughShortcut, allowPermissionRetry) in actions {
            switch action {
            case .shellCommand:
                if let invocation = action.resolvedShellInvocation {
                    actionExecutor.executeShellCommand(
                        command: invocation.command,
                        args: invocation.args,
                        cwd: invocation.cwd
                    ) { [weak self] result in
                        let passesKeyThrough: Bool
                        switch result {
                        case .success(let exitCode):
                            passesKeyThrough = exitCode == Self.passThroughExitCode
                        case .failure(let err):
                            if err is MacroAutomationError {
                                self?.host.permissionRequired(.automation)
                            }
                            errHandler?(binding, err)
                            passesKeyThrough = true
                        }
                        if passesKeyThrough, let passThroughShortcut {
                            self?.repost(passThroughShortcut)
                        }
                    }
                }
            case .clipboardText(let text, let autoPaste):
                actionExecutor.executeClipboardText(text: text, autoPaste: autoPaste) { [weak self] result in
                    if case .failure(let err) = result {
                        if allowPermissionRetry, autoPaste,
                            let hkErr = err as? GlobalHotkeyError, hkErr == .accessibilityPermissionDenied
                        {
                            self?.enqueuePermissionRetry(binding: binding, action: action)
                        }
                        errHandler?(binding, err)
                    }
                }
            case .sendKeystroke(let key, let modifiers):
                actionExecutor.executeKeystroke(key: key, modifiers: modifiers) { [weak self] result in
                    if case .failure(let err) = result {
                        if allowPermissionRetry,
                            let hkErr = err as? GlobalHotkeyError, hkErr == .accessibilityPermissionDenied
                        {
                            self?.enqueuePermissionRetry(binding: binding, action: action)
                        }
                        errHandler?(binding, err)
                    }
                }
            case .serviceCall, .observeOnly:
                break
            }
        }
    }

    /// Generates a safe unique slug identifier for newly created macros when callers omit `id`.
    public static func generateBindingId(fromName name: String?) -> String {
        let raw = (name ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let slug = raw
            .lowercased()
            .map { $0.isLetter || $0.isNumber ? $0 : "_" }
        let cleanSlug = String(slug).trimmingCharacters(in: CharacterSet(charactersIn: "_"))
        let base = cleanSlug.isEmpty ? "item" : cleanSlug
        return "macro_\(base)_\(UUID().uuidString.prefix(6).lowercased())"
    }

    /// Builds and persists a partial `macros.upsert` entirely inside `mutationLock`.
    private func upsertPartialBinding(from raw: [String: JSONValue]) throws -> (MacroBinding, [MacroBinding]) {
        mutationLock.lock()
        defer { mutationLock.unlock() }

        lock.lock()
        let snapshot = _baseBindings
        lock.unlock()

        let binding = try buildUpsertBinding(from: raw, existingBindings: snapshot)
        mutationBarrierForTests?()
        let all = try persistUpsertLocked(binding)
        return (binding, all)
    }

    /// Persists `binding` while `mutationLock` is already held.
    private func persistUpsertLocked(_ binding: MacroBinding) throws -> [MacroBinding] {
        guard !binding.id.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OwoCtlError.invalidParams("macro binding id must be non-empty")
        }
        guard !binding.key.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw OwoCtlError.invalidParams("macro binding key must be non-empty")
        }

        lock.lock()
        var updated = _baseBindings
        if let idx = updated.firstIndex(where: { $0.id == binding.id }) {
            updated[idx] = binding
        } else {
            updated.append(binding)
        }
        lock.unlock()

        if let vault {
            try vault.saveBindings(updated)
        }

        lock.lock()
        _baseBindings = updated
        lock.unlock()
        notifyBindingsObservers(updated)
        return updated
    }

    private func buildUpsertBinding(
        from raw: [String: JSONValue],
        existingBindings: [MacroBinding]
    ) throws -> MacroBinding {
        let suppliedId = raw["id"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines)
        let existing: MacroBinding?
        if let suppliedId, !suppliedId.isEmpty {
            existing = existingBindings.first(where: { $0.id == suppliedId })
        } else {
            existing = nil
        }

        if let existing {
            let name = raw["name"]?.stringValue.flatMap {
                $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : $0
            } ?? existing.name
            let enabled = raw["enabled"]?.boolValue ?? existing.enabled

            let action: MacroAction
            if let actionObj = raw["action"]?.objectValue {
                action = try decodeFromJSONObject(MacroAction.self, from: actionObj)
            } else if raw["action"] != nil {
                throw OwoCtlError.invalidParams("macros.upsert 'action' must be an object")
            } else {
                action = existing.action
            }

            let decodedTrigger: KeybindTrigger?
            if let trigObj = raw["trigger"]?.objectValue {
                decodedTrigger = try decodeFromJSONObject(KeybindTrigger.self, from: trigObj)
            } else if raw["trigger"] != nil && raw["trigger"] != .null {
                throw OwoCtlError.invalidParams("macros.upsert 'trigger' must be an object")
            } else {
                decodedTrigger = nil
            }

            let decodedGesture: GestureKind?
            if let gestureVal = raw["gesture"], gestureVal != .null {
                let data = try JSONEncoder().encode(gestureVal)
                decodedGesture = try JSONDecoder().decode(GestureKind.self, from: data)
            } else {
                decodedGesture = nil
            }

            let decodedModifiers: Set<String>?
            if let modsArr = raw["modifiers"]?.arrayValue {
                decodedModifiers = Set(modsArr.compactMap(\.stringValue))
            } else {
                decodedModifiers = nil
            }

            let suppliedKey = raw["key"]?.stringValue?.trimmingCharacters(in: .whitespacesAndNewlines)

            let finalTrigger: KeybindTrigger?
            let finalKey: String
            let finalModifiers: Set<String>
            let finalGesture: GestureKind

            if let trig = decodedTrigger {
                finalTrigger = trig
                finalKey = trig.key
                finalModifiers = trig.modifiers
                finalGesture = decodedGesture ?? trig.gesture
            } else if let prevTrig = existing.trigger {
                let nextKey = (suppliedKey?.isEmpty == false) ? suppliedKey! : prevTrig.key
                let nextMods = decodedModifiers ?? prevTrig.modifiers
                let nextGesture = decodedGesture ?? prevTrig.gesture
                finalTrigger = KeybindTrigger(
                    scope: prevTrig.scope,
                    deviceVid: prevTrig.deviceVid,
                    devicePid: prevTrig.devicePid,
                    deviceName: prevTrig.deviceName,
                    key: nextKey,
                    modifiers: nextMods,
                    gesture: nextGesture
                )
                finalKey = nextKey
                finalModifiers = nextMods
                finalGesture = nextGesture
            } else {
                finalTrigger = nil
                finalKey = (suppliedKey?.isEmpty == false) ? suppliedKey! : existing.key
                finalModifiers = decodedModifiers ?? existing.modifiers
                finalGesture = decodedGesture ?? existing.gesture
            }

            return MacroBinding(
                id: existing.id,
                name: name,
                enabled: enabled,
                key: finalKey,
                modifiers: finalModifiers,
                gesture: finalGesture,
                trigger: finalTrigger,
                action: action
            )
        }

        // Create path: auto-generate slug `id` when omitted or empty.
        var normalized = raw
        if suppliedId == nil || suppliedId?.isEmpty == true {
            normalized["id"] = .string(Self.generateBindingId(fromName: raw["name"]?.stringValue))
        }
        return try decodeFromJSONObject(MacroBinding.self, from: normalized)
    }

    private func resolveBinding(for gesture: ResolvedGesture) -> (String?, MacroBinding?) {
        let activeLayers = layerManager.activeLayers(nowMs: gesture.resolvedAtMs)
        for layer in activeLayers {
            if let hit = layer.bindings.first(where: { $0.matches(gesture) }) {
                return (layer.layerId, hit)
            }
        }
        if let baseHit = _baseBindings.first(where: { $0.matches(gesture) }) {
            return (nil, baseHit)
        }
        return (activeLayers.first?.layerId, nil)
    }
}
