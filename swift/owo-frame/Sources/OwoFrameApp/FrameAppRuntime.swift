import AppKit
import Foundation
import OwoCtlSwift
import OwoFrameCore

/// Structured error event emitted whenever a UI or hotkey action fails to dispatch.
public struct FrameRuntimeErrorEvent: Sendable, Equatable {
    public let opId: String
    public let surface: String
    public let action: String
    public let errorCode: String
    public let message: String
    public let timestampUnixMs: UInt64

    public init(
        opId: String,
        surface: String,
        action: String,
        errorCode: String,
        message: String,
        timestampUnixMs: UInt64
    ) {
        self.opId = opId
        self.surface = surface
        self.action = action
        self.errorCode = errorCode
        self.message = message
        self.timestampUnixMs = timestampUnixMs
    }

    public func toLogEmitParams() -> LogEmitParams {
        LogEmitParams(
            tsMs: timestampUnixMs,
            level: .error,
            service: FrameController.canonicalServiceId,
            opId: opId,
            kind: .error,
            message: "\(surface) dispatch '\(action)' failed (\(errorCode)): \(message)",
            payload: .object([
                "op_id": .string(opId),
                "surface": .string(surface),
                "action": .string(action),
                "error_code": .string(errorCode),
                "message": .string(message),
            ])
        )
    }

    public func toJSONObject() -> [String: JSONValue] {
        [
            "ok": .bool(false),
            "event": .string("dispatch_error"),
            "op_id": .string(opId),
            "surface": .string(surface),
            "action": .string(action),
            "error_code": .string(errorCode),
            "message": .string(message),
            "ts_ms": .uint(timestampUnixMs),
        ]
    }
}

/// Deep, testable application runtime wiring `FrameController`, `FrameActionRouter`,
/// `FrameHotkeySource`, `FrameStatusItemController`, `AccessibilityTrustWatcher`,
/// and `FrameDaemonSession` behind injectable seams.
///
/// Guarantees:
/// - All Menu Bar and global hotkey intents (including `Quit`) traverse `FrameActionRouter`
///   (`owod` when connected, local `FrameController` only when standalone; never falls back locally on failure).
/// - Zero silent `_ = try?` error discarding: every failure receives a monotonic `op_id`,
///   increments `frame.status` failure telemetry, emits a structured `FrameRuntimeErrorEvent`,
///   and queues non-blocking `log.emit` over `owod` when connected.
/// - `Allow Agent Input` toggles resolve against commit-time authoritative `controller.agentInputEnabled`
///   inside the serialized dispatch queue rather than stale UI snapshots.
/// - `update.drain` unregisters hotkeys synchronously and `rollbackDrain()` / `update.drain(rollback: true)`
///   restores hotkey registration cleanly.
public final class FrameAppRuntime: @unchecked Sendable {
    public typealias ErrorSink = @Sendable (FrameRuntimeErrorEvent) -> Void

    private let lock = NSLock()
    private let dispatchQueue: DispatchQueue

    public let controller: FrameController
    public let router: FrameActionRouter
    public let hotkeySource: any FrameHotkeySource
    public let statusController: FrameStatusItemController
    public let session: FrameDaemonSession?

    private var trustWatcher: AccessibilityTrustWatcher?
    private let wakeNotificationCenter: NotificationCenter?
    private var _wakeObserver: (any NSObjectProtocol)?
    private let errorSink: ErrorSink
    private let onTerminate: @MainActor () -> Void

    private var _opSequence: UInt64 = 0
    private var _stopped = false
    private var _quitConfirmed = false
    private var _didTerminate = false
    private var _daemonThread: Thread?

    @MainActor
    public init(
        controller: FrameController,
        router: FrameActionRouter,
        hotkeySource: any FrameHotkeySource,
        statusController: FrameStatusItemController,
        socketPath: String? = nil,
        standaloneFallback: Bool = true,
        trustWatcher: AccessibilityTrustWatcher? = nil,
        wakeNotificationCenter: NotificationCenter? = nil,
        errorSink: ErrorSink? = nil,
        onTerminate: @escaping @MainActor () -> Void = { NSApp.terminate(nil) }
    ) {
        self.dispatchQueue = DispatchQueue(label: "dev.owo.frame.runtime-dispatch", qos: .userInteractive)
        self.controller = controller
        self.router = router
        self.hotkeySource = hotkeySource
        self.statusController = statusController
        self.trustWatcher = trustWatcher
        self.wakeNotificationCenter = wakeNotificationCenter
        self.onTerminate = onTerminate

        // Capture a weak-box bridge so FrameDaemonSession callbacks can reference `self` after init.
        final class RuntimeBox: @unchecked Sendable {
            weak var runtime: FrameAppRuntime?
        }
        let box = RuntimeBox()

        self.errorSink = errorSink ?? { event in
            // Connected sessions enqueue `log.emit` in `handleDispatchFailure`; emit stderr JSON when standalone.
            if box.runtime?.router.isConnectedToOwod != true {
                FrameDaemonSession.printJSON(event.toJSONObject(), toStderr: true)
            }
        }

        if let socketPath {
            self.session = FrameDaemonSession(
                socketPath: socketPath,
                controller: controller,
                standaloneFallback: standaloneFallback,
                onConnectionChanged: { connected in
                    box.runtime?.handleConnectionChanged(connected)
                },
                onStateChanged: {
                    box.runtime?.refreshStatusUI()
                },
                onStopped: {
                    box.runtime?.handleSessionStopped()
                }
            )
        } else {
            self.session = nil
        }

        box.runtime = self
        wireCallbacks()
    }

    deinit {
        removeWakeObserver()
    }

    /// Starts hotkey registration, optional Accessibility trust watching, sleep-wake observer, and optional daemon thread.
    @MainActor
    public func start(
        startDaemon: Bool = true,
        pollIntervalMs: Int32 = 25,
        onConnected: (@Sendable () -> Void)? = nil
    ) {
        let watcher = lock.withLock { trustWatcher }
        watcher?.start()
        installWakeObserverIfNeeded()
        registerHotkeys()

        if startDaemon, let session {
            let thread = Thread {
                _ = session.run(pollIntervalMs: pollIntervalMs, onConnected: onConnected)
            }
            thread.name = "dev.owo.frame.daemon"
            lock.withLock { _daemonThread = thread }
            thread.start()
        }
    }

    /// Stops trust watching, unregisters hotkeys, removes sleep-wake observer, requests daemon stop, and removes the status item.
    public func stop() {
        let watcher = lock.withLock { () -> AccessibilityTrustWatcher? in
            _stopped = true
            return trustWatcher
        }
        watcher?.stop()
        removeWakeObserver()
        unregisterHotkeys()
        session?.requestStop()
        removeStatusItemOnMain()
    }

    /// Invoked from OS termination signals (`SIGINT`/`SIGTERM`) for clean shutdown.
    public func shutdownFromSignal() {
        let watcher = lock.withLock { () -> AccessibilityTrustWatcher? in
            _stopped = true
            return trustWatcher
        }
        watcher?.stop()
        removeWakeObserver()
        unregisterHotkeys()
        session?.requestStop()
        performAppTeardownOnce()
    }

    private func installWakeObserverIfNeeded() {
        guard let center = wakeNotificationCenter, let session else { return }
        let skip = lock.withLock { _stopped || _wakeObserver != nil }
        guard !skip else { return }
        let token = center.addObserver(
            forName: NSWorkspace.didWakeNotification,
            object: nil,
            queue: nil
        ) { _ in
            session.signalWake()
        }
        let discard: (any NSObjectProtocol)? = lock.withLock {
            if !_stopped && _wakeObserver == nil {
                _wakeObserver = token
                return nil
            }
            return token
        }
        if let discard {
            center.removeObserver(discard)
        }
    }

    private func removeWakeObserver() {
        let token: (any NSObjectProtocol)? = lock.withLock {
            let current = _wakeObserver
            _wakeObserver = nil
            return current
        }
        if let token {
            wakeNotificationCenter?.removeObserver(token)
        }
    }

    /// Attaches an `AccessibilityTrustWatcher` whose callback refreshes permissions and status UI.
    public func attachTrustWatcher(_ watcher: AccessibilityTrustWatcher) {
        lock.withLock { trustWatcher = watcher }
    }

    /// Triggers a permission recheck and marks `FrameDaemonSession` state dirty (called by trust watchers).
    public func handleAccessibilityTrustChanged() {
        _ = controller.permissions.refreshAndNotifyIfChanged(force: true)
        session?.markStateDirty()
        refreshStatusUI()
    }

    /// Reverses an active `update.drain` on the controller and re-registers hotkeys cleanly.
    public func rollbackDrain() throws {
        try controller.rollbackDrain()
    }

    /// Registers global hotkeys through the injectable `FrameHotkeySource` seam.
    @discardableResult
    public func registerHotkeys() -> Bool {
        let ok = hotkeySource.register { [weak self] zone in
            self?.dispatchSnap(zone, surface: "hotkey")
        }
        controller.updateHotkeyStatus(
            registered: hotkeySource.isRegistered,
            conflict: hotkeySource.hasConflict
        )
        refreshStatusUI()
        return ok
    }

    /// Unregisters global hotkeys through the injectable `FrameHotkeySource` seam.
    public func unregisterHotkeys() {
        hotkeySource.unregister()
        controller.updateHotkeyStatus(
            registered: hotkeySource.isRegistered,
            conflict: hotkeySource.hasConflict
        )
        refreshStatusUI()
    }

    /// Synchronously applies the latest controller/permission/hotkey state to `statusController`.
    @MainActor
    public func syncStatusUI() {
        statusController.apply(
            accessibilityTrusted: controller.permissions.isAccessibilityTrusted(),
            hotkeyConflict: hotkeySource.hasConflict,
            agentInputEnabled: controller.agentInputEnabled
        )
    }

    /// Blocks until every queued UI/hotkey dispatch has completed (for deterministic headless tests).
    public func waitForPendingDispatches() {
        dispatchQueue.sync {}
    }

    // MARK: - Wiring & Serialized Action Dispatch

    @MainActor
    private func wireCallbacks() {
        controller.setDrainStateChangedHandler { [weak self] draining in
            self?.handleDrainStateChanged(draining)
        }
        controller.setQuitHandler { [weak self] in
            self?.handleControllerQuit()
        }

        statusController.onSnap = { [weak self] zone in
            self?.dispatchSnap(zone, surface: "menu_bar")
        }
        statusController.onToggleAgentInput = { [weak self] in
            self?.dispatchToggleAgentInput(surface: "menu_bar")
        }
        statusController.onGrantAccessibility = { [weak self] in
            self?.dispatchGrantAccessibility(surface: "menu_bar")
        }
        statusController.onRetryHotkeys = { [weak self] in
            _ = self?.registerHotkeys()
        }
        statusController.onQuit = { [weak self] in
            self?.dispatchQuit(surface: "menu_bar")
        }
    }

    private func dispatchSnap(_ zone: SnapZone, surface: String) {
        enqueueDispatch(
            surface: surface,
            action: "snap",
            argumentsProvider: { ["zone": .string(zone.rawValue)] },
            triggerPermissionPromptIfDenied: true
        )
    }

    private func dispatchToggleAgentInput(surface: String) {
        // Compute target value inside the serialized dispatch queue from authoritative controller state
        // so concurrent CLI/MCP mutations or rapid double-clicks never commit a stale UI snapshot.
        // Direct human clicks in OwO Frame's own Menu Bar self-approve the Pillar 5 challenge
        // minted by `owod` so the toggle works while external CLI/MCP calls remain fail-closed.
        enqueueDispatch(
            surface: surface,
            action: "set_agent_input",
            argumentsProvider: { [controller] in
                ["enabled": .bool(!controller.agentInputEnabled)]
            },
            triggerPermissionPromptIfDenied: false,
            approveOwnerClickIfRequired: true
        )
    }

    private func dispatchGrantAccessibility(surface: String) {
        enqueueDispatch(
            surface: surface,
            action: "request_permission",
            argumentsProvider: {
                [
                    "permission": .string(FramePermissionId.accessibility.rawValue),
                    "mode": .string(FramePermissionRequestMode.auto.rawValue),
                ]
            },
            triggerPermissionPromptIfDenied: false
        )
    }

    private func dispatchQuit(surface: String) {
        enqueueDispatch(
            surface: surface,
            action: "lifecycle.quit",
            argumentsProvider: { [:] },
            triggerPermissionPromptIfDenied: false
        )
    }

    private func enqueueDispatch(
        surface: String,
        action: String,
        argumentsProvider: @escaping @Sendable () -> [String: JSONValue],
        triggerPermissionPromptIfDenied: Bool,
        approveOwnerClickIfRequired: Bool = false
    ) {
        let opId = nextOpId()
        let approvalsDir = OwoApprovalStore.approvalsDir(forSocketPath: session?.socketPath)
        dispatchQueue.async { [weak self] in
            guard let self else { return }
            let arguments = argumentsProvider()
            let controllerErrorsBefore = self.controller.errorCount
            do {
                do {
                    _ = try self.router.dispatch(
                        action: action,
                        arguments: arguments,
                        triggerPermissionPromptIfDenied: triggerPermissionPromptIfDenied
                    )
                } catch let ctlErr as OwoCtlError
                    where approveOwnerClickIfRequired
                {
                    if case .remoteError(let obj) = ctlErr,
                       obj.code == .approvalRequired,
                       let aprId = obj.approvalId
                    {
                        try OwoApprovalStore.approvePendingRecord(
                            approvalsDir: approvalsDir,
                            approvalId: aprId
                        )
                        _ = try self.router.dispatch(
                            action: action,
                            arguments: arguments,
                            triggerPermissionPromptIfDenied: triggerPermissionPromptIfDenied,
                            approvalToken: aprId
                        )
                    } else {
                        throw ctlErr
                    }
                }
            } catch {
                self.handleDispatchFailure(
                    opId: opId,
                    surface: surface,
                    action: action,
                    error: error,
                    controllerErrorsBefore: controllerErrorsBefore
                )
            }
            self.refreshStatusUI()
        }
    }

    private func handleDispatchFailure(
        opId: String,
        surface: String,
        action: String,
        error: Error,
        controllerErrorsBefore: UInt64
    ) {
        let errObj = FrameDaemonSession.errorObject(for: error)
        let event = FrameRuntimeErrorEvent(
            opId: opId,
            surface: surface,
            action: action,
            errorCode: errObj.code.rawValue,
            message: errObj.message,
            timestampUnixMs: controller.clock.nowUnixMs()
        )
        let shouldIncrement = controller.errorCount == controllerErrorsBefore
        controller.recordOperationError(
            opId: opId,
            action: action,
            error: error,
            incrementCount: shouldIncrement
        )
        if let session, router.isConnectedToOwod {
            session.enqueueLog(event.toLogEmitParams())
        }
        errorSink(event)
    }

    private func handleConnectionChanged(_ connected: Bool) {
        router.setConnectedToOwod(connected)
        refreshStatusUI()
    }

    private func handleDrainStateChanged(_ draining: Bool) {
        if draining {
            unregisterHotkeys()
        } else {
            _ = registerHotkeys()
        }
    }

    private func handleControllerQuit() {
        lock.withLock { _quitConfirmed = true }
        session?.requestStop()
        // When no daemon loop is running, tear down immediately; otherwise wait for `handleSessionStopped()`
        // so `FrameDaemonSession` flushes its `.resOk(["quitting": true])` reply before terminating the app.
        if !(session?.isRunning ?? false) {
            performAppTeardownOnce()
        }
    }

    private func handleSessionStopped() {
        let shouldTerminate = lock.withLock { _quitConfirmed }
        if shouldTerminate {
            performAppTeardownOnce()
        }
    }

    private func performAppTeardownOnce() {
        let shouldRun: Bool = lock.withLock {
            _stopped = true
            guard !_didTerminate else { return false }
            _didTerminate = true
            return true
        }
        guard shouldRun else { return }

        let watcher = lock.withLock { trustWatcher }
        watcher?.stop()
        removeWakeObserver()
        unregisterHotkeys()
        let runOnMain: @MainActor () -> Void = { [statusController, onTerminate] in
            statusController.remove()
            onTerminate()
        }
        if Thread.isMainThread {
            MainActor.assumeIsolated(runOnMain)
        } else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated(runOnMain)
            }
        }
    }

    private func removeStatusItemOnMain() {
        let remove: @MainActor () -> Void = { [statusController] in
            statusController.remove()
        }
        if Thread.isMainThread {
            MainActor.assumeIsolated(remove)
        } else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated(remove)
            }
        }
    }

    private func refreshStatusUI() {
        let trusted = controller.permissions.isAccessibilityTrusted()
        let conflict = hotkeySource.hasConflict
        let agentInput = controller.agentInputEnabled
        let apply: @MainActor () -> Void = { [statusController] in
            statusController.apply(
                accessibilityTrusted: trusted,
                hotkeyConflict: conflict,
                agentInputEnabled: agentInput
            )
        }
        if Thread.isMainThread {
            MainActor.assumeIsolated(apply)
        } else {
            DispatchQueue.main.async {
                MainActor.assumeIsolated(apply)
            }
        }
    }

    private func nextOpId() -> String {
        let seq: UInt64 = lock.withLock {
            _opSequence &+= 1
            return _opSequence
        }
        return "frame-op-\(seq)"
    }
}
