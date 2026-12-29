import Foundation
import OwoCtlSwift

/// Typed domain errors raised by `FrameController` and `FrameWindowBackend`.
public enum FrameError: Error, Sendable, Equatable, CustomStringConvertible {
    case accessibilityPermissionDenied
    case screenRecordingPermissionDenied
    case agentInputDisabled
    case noFocusedWindow
    case windowNotFound(UInt32)
    case appNotFound(String)
    case screenNotFound(UInt32)
    case noDisplaysAvailable
    case windowNotModifiable(reason: String)
    case axTimeout(String)
    case axOperationFailed(String)
    case captureBackendUnavailable
    case captureTimeout(timeoutMs: Int)
    case captureFailed(String)
    case inputBackendUnavailable
    case inputOperationFailed(String)
    case invalidArguments(String)
    case serviceDraining

    public var errorCode: ErrorCode {
        switch self {
        case .accessibilityPermissionDenied, .screenRecordingPermissionDenied, .agentInputDisabled:
            return .forbidden
        case .noFocusedWindow, .noDisplaysAvailable, .axOperationFailed, .captureBackendUnavailable,
             .captureFailed, .inputBackendUnavailable, .inputOperationFailed, .serviceDraining:
            return .unavailable
        case .windowNotFound, .appNotFound, .screenNotFound, .invalidArguments:
            return .invalidParams
        case .windowNotModifiable:
            return .conflict
        case .axTimeout, .captureTimeout:
            return .timeout
        }
    }

    public var description: String {
        switch self {
        case .accessibilityPermissionDenied:
            return "Accessibility permission is required to inspect or snap windows."
        case .screenRecordingPermissionDenied:
            return "Screen Recording permission is required for frame.screenshot. Grant Screen Recording in System Settings (macOS may require relaunching OwO Frame after granting)."
        case .agentInputDisabled:
            return "Agent input is disabled; enable 'Allow Agent Input' in the OwO Frame menu bar."
        case .noFocusedWindow:
            return "No focused standard window is available to snap."
        case .windowNotFound(let id):
            return "Window \(id) was not found."
        case .appNotFound(let app):
            return "No running application window matched '\(app)'."
        case .screenNotFound(let id):
            return "Display \(id) was not found."
        case .noDisplaysAvailable:
            return "No active displays are available."
        case .windowNotModifiable(let reason):
            return "Window cannot be moved or resized: \(reason)"
        case .axTimeout(let detail):
            return "Accessibility request timed out: \(detail)"
        case .axOperationFailed(let detail):
            return "Accessibility operation failed: \(detail)"
        case .captureBackendUnavailable:
            return "Screenshot capture backend is not configured."
        case .captureTimeout(let timeoutMs):
            return "Screenshot capture timed out after \(timeoutMs)ms."
        case .captureFailed(let detail):
            return "Screenshot capture failed: \(detail)"
        case .inputBackendUnavailable:
            return "Desktop input backend is not configured."
        case .inputOperationFailed(let detail):
            return "Desktop input operation failed: \(detail)"
        case .invalidArguments(let detail):
            return detail
        case .serviceDraining:
            return "OwO Frame is draining for update or shutdown."
        }
    }
}

/// Injectable windowing & display backend seam (purely mocked in tests; backed by AXUIElement + NSScreen in app).
public protocol FrameWindowBackend: Sendable {
    func screens() throws -> [DisplayInfo]
    func windows(screenID: UInt32?, app: String?, onScreenOnly: Bool) throws -> [WindowInfo]
    /// Targeted AX inspection for a single window ID (reads live `minSize` and `resizable` without a full OS scan).
    func window(windowID: UInt32) throws -> WindowInfo?
    func focusedWindow() throws -> WindowInfo?
    /// Activates and raises a window by `windowID` or `app` name/bundle identifier via Accessibility.
    func focusWindow(windowID: UInt32?, app: String?) throws -> WindowInfo
    /// Applies `targetAXRect` to `windowID`, optionally applying a core-computed settled origin adjustment
    /// within the same AX transaction, and returns the settled AX bounds read back from the OS.
    func applyBounds(
        windowID: UInt32,
        targetAXRect: ScreenRect,
        settleOrigin: (@Sendable (ScreenRect) -> ScreenPoint?)?
    ) throws -> ScreenRect
}

/// Serialized, single-owner domain controller for `OwO Frame` (`service_id: "frame"`).
///
/// Guarantees:
/// - Strictly 1 backend mutation (`applyBounds`) per successful mutating intent (`frame.snap` / `frame.window_set_bounds`).
/// - Strictly 0 backend mutations on rejected, unauthorized, invalid, or draining calls.
/// - Strictly idempotent snapping: snapping to the same zone twice keeps the exact target zone frame.
/// - Single-owner schema, strict decoding, permission gating, and drain/rollback enforcement via `FrameCommandRegistry`.
public final class FrameController: @unchecked Sendable {
    public static let canonicalServiceId = "frame"
    public static let canonicalVersion = "2.0.0"
    private static let drainFinalizationGraceSeconds: TimeInterval = 2.0
    /// UTF-8 byte cap for `frame.status.last_error` so published StateTable payloads stay under `MAX_STATE_PAYLOAD_BYTES`.
    private static let maxRecordedErrorUTF8Bytes = 200
    /// UTF-8 byte cap for `frame.status.last_error_op_id`.
    private static let maxRecordedOpIdUTF8Bytes = 64

    private let serialLock = NSCondition()
    public let windowBackend: any FrameWindowBackend
    public let captureBackend: (any FrameCaptureBackend)?
    public let inputBackend: (any FrameInputBackend)?
    public let captureDirectory: URL
    public let captureTimeoutMs: Int
    public let permissions: PermissionCoordinator
    public let clock: any FrameClock

    private var _hotkeysRegistered: Bool = false
    private var _hotkeyConflict: Bool = false
    private var _agentInputEnabled: Bool
    private var _isDraining: Bool = false
    private var _isQuitting: Bool = false
    private var _inFlightCaptures: Int = 0
    private var _lastSnapZone: SnapZone?
    private var _snapCount: UInt64 = 0
    private var _errorCount: UInt64 = 0
    private var _lastCommandLatencyUs: UInt64 = 0
    private var _lastError: String?
    private var _lastErrorOpId: String?
    private var _onQuitRequested: (@Sendable () -> Void)?
    private var _onCloseWindowsRequested: (@Sendable () -> Void)?
    private var _onDrainStateChanged: (@Sendable (Bool) -> Void)?
    private var _onStateChanged: (@Sendable () -> Void)?

    public init(
        windowBackend: any FrameWindowBackend,
        captureBackend: (any FrameCaptureBackend)? = nil,
        inputBackend: (any FrameInputBackend)? = nil,
        captureDirectory: URL = FrameCaptureStorage.defaultCaptureDirectory(),
        captureTimeoutMs: Int = FrameCapturePipeline.defaultTimeoutMs,
        agentInputEnabled: Bool = false,
        permissions: PermissionCoordinator,
        clock: any FrameClock = SystemFrameClock(),
        onQuitRequested: (@Sendable () -> Void)? = nil,
        onCloseWindowsRequested: (@Sendable () -> Void)? = nil,
        onDrainStateChanged: (@Sendable (Bool) -> Void)? = nil,
        onStateChanged: (@Sendable () -> Void)? = nil
    ) {
        self.windowBackend = windowBackend
        self.captureBackend = captureBackend
        self.inputBackend = inputBackend
        self.captureDirectory = captureDirectory
        self.captureTimeoutMs = max(1, captureTimeoutMs)
        self._agentInputEnabled = agentInputEnabled
        self.permissions = permissions
        self.clock = clock
        self._onQuitRequested = onQuitRequested
        self._onCloseWindowsRequested = onCloseWindowsRequested
        self._onDrainStateChanged = onDrainStateChanged
        self._onStateChanged = onStateChanged
    }

    public var agentInputEnabled: Bool {
        serialLock.withLock { _agentInputEnabled }
    }

    public var hotkeysRegistered: Bool {
        serialLock.withLock { _hotkeysRegistered }
    }

    public var hotkeyConflict: Bool {
        serialLock.withLock { _hotkeyConflict }
    }

    public var isDraining: Bool {
        serialLock.withLock { _isDraining }
    }

    public var isQuitting: Bool {
        serialLock.withLock { _isQuitting }
    }

    public var inFlightCaptureCount: Int {
        serialLock.withLock { _inFlightCaptures }
    }

    public var snapCount: UInt64 {
        serialLock.withLock { _snapCount }
    }

    public var errorCount: UInt64 {
        serialLock.withLock { _errorCount }
    }

    public var lastCommandLatencyUs: UInt64 {
        serialLock.withLock { _lastCommandLatencyUs }
    }

    public var lastError: String? {
        serialLock.withLock { _lastError }
    }

    public var lastErrorOpId: String? {
        serialLock.withLock { _lastErrorOpId }
    }

    public func setQuitHandler(_ handler: (@Sendable () -> Void)?) {
        serialLock.withLock { _onQuitRequested = handler }
    }

    public func setCloseWindowsHandler(_ handler: (@Sendable () -> Void)?) {
        serialLock.withLock { _onCloseWindowsRequested = handler }
    }

    public func setDrainStateChangedHandler(_ handler: (@Sendable (Bool) -> Void)?) {
        serialLock.withLock { _onDrainStateChanged = handler }
    }

    public func setStateChangedHandler(_ handler: (@Sendable () -> Void)?) {
        serialLock.withLock { _onStateChanged = handler }
    }

    public func updateHotkeyStatus(registered: Bool, conflict: Bool) {
        let notify: (@Sendable () -> Void)? = serialLock.withLock {
            let changed = (_hotkeysRegistered != registered || _hotkeyConflict != conflict)
            _hotkeysRegistered = registered
            _hotkeyConflict = conflict
            return changed ? _onStateChanged : nil
        }
        notify?()
    }

    /// Records a UI/runtime dispatch failure (e.g. `owod` `policyDenied` or timeout before reaching `handleCommand`)
    /// into `frame.status` telemetry so zero errors vanish silently.
    public func recordOperationError(
        opId: String,
        action: String,
        error: Error,
        incrementCount: Bool = true
    ) {
        let summary = Self.boundedUTF8String("\(action): \(error)", limit: Self.maxRecordedErrorUTF8Bytes)
        let boundedOp = Self.boundedUTF8String(opId, limit: Self.maxRecordedOpIdUTF8Bytes)
        serialLock.withLock {
            if incrementCount {
                _errorCount &+= 1
            }
            _lastError = summary
            _lastErrorOpId = boundedOp
        }
        notifyStateChanged()
    }

    /// Reverses an active `update.drain` after an aborted update, restoring command acceptance and hotkeys.
    /// Fails closed once `lifecycle.quit` has committed.
    public func rollbackDrain() throws {
        let drainHandler: (@Sendable (Bool) -> Void)? = try serialLock.withLock {
            if _isQuitting {
                throw FrameError.serviceDraining
            }
            _isDraining = false
            return _onDrainStateChanged
        }
        drainHandler?(false)
        notifyStateChanged()
    }

    // MARK: - AbilityManifest v2

    /// Returns the validated `AbilityManifest` v2 derived directly from `FrameCommandRegistry`.
    public static func abilityManifest() -> AbilityManifest {
        FrameCommandRegistry.abilityManifest()
    }

    // MARK: - Command Dispatch

    /// Handles a `service.call` routed to `service_id: "frame"` (mapping bare actions including `quit`/`close_windows`).
    public func handleServiceCall(
        action: String,
        arguments: [String: JSONValue]
    ) throws -> [String: JSONValue] {
        let normalized = FrameCommandRegistry.canonicalCommandName(forServiceAction: action)
        return try handleCommand(name: normalized, arguments: arguments)
    }

    /// Handles any registered `frame.*`, `lifecycle.*`, or `update.*` command through `FrameCommandRegistry`.
    public func handleCommand(
        name: String,
        arguments: [String: JSONValue]
    ) throws -> [String: JSONValue] {
        let startedNs = DispatchTime.now().uptimeNanoseconds
        guard let descriptor = FrameCommandRegistry.byName[name] else {
            let err = OwoCtlError.remoteError(ErrorObject(
                code: .methodNotFound,
                message: "Unknown command '\(name)' for service 'frame'"
            ))
            recordCommandOutcome(command: name, startedNs: startedNs, error: err)
            throw err
        }

        do {
            try enforceDeclaredPolicies(descriptor)
            let result = try descriptor.invoke(self, arguments)
            recordCommandOutcome(command: name, startedNs: startedNs, error: nil)
            return result
        } catch {
            recordCommandOutcome(command: name, startedNs: startedNs, error: error)
            throw error
        }
    }

    /// Applies the registry-owned drain and permission policy before handler invocation.
    /// Handlers still re-check under `serialLock` so the commit-time gate cannot race a concurrent drain.
    private func enforceDeclaredPolicies(_ descriptor: FrameCommandDescriptor) throws {
        if descriptor.drainPolicy == .rejectWhileDraining, isDraining {
            throw FrameError.serviceDraining
        }
        switch descriptor.permissionPolicy {
        case .none:
            break
        case .accessibility:
            guard permissions.isAccessibilityTrusted() else {
                throw FrameError.accessibilityPermissionDenied
            }
        case .screenRecordingLazy:
            guard permissions.isScreenRecordingTrusted() else {
                _ = permissions.handleActionTimeMissingPermission(.screenRecording)
                throw FrameError.screenRecordingPermissionDenied
            }
        case .accessibilityAndAgentInput:
            guard permissions.isAccessibilityTrusted() else {
                throw FrameError.accessibilityPermissionDenied
            }
            guard agentInputEnabled else {
                throw FrameError.agentInputDisabled
            }
        }
    }

    // MARK: - Typed Command Handlers (Invoked by FrameCommandRegistry)

    func handleScreenList() throws -> [String: JSONValue] {
        let screens = try windowBackend.screens()
        let encoded = try screens.map { try JSONValue.object(encodeToJSONObject($0)) }
        return ["screens": .array(encoded)]
    }

    func handleWindowList(_ input: WindowListInput) throws -> [String: JSONValue] {
        let windows: [WindowInfo] = try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
            guard permissions.isAccessibilityTrusted() else {
                throw FrameError.accessibilityPermissionDenied
            }
            return try windowBackend.windows(
                screenID: input.screenId,
                app: input.app,
                onScreenOnly: input.onScreenOnly ?? true
            )
        }
        let encoded = try windows.map { try JSONValue.object(encodeToJSONObject($0)) }
        return ["windows": .array(encoded)]
    }

    func handleSnap(_ input: SnapInput) throws -> [String: JSONValue] {
        let zone = input.zone
        let reply: [String: JSONValue] = try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
            guard permissions.isAccessibilityTrusted() else {
                throw FrameError.accessibilityPermissionDenied
            }

            let screens = try windowBackend.screens()
            guard !screens.isEmpty else {
                throw FrameError.noDisplaysAvailable
            }

            let targetWindow: WindowInfo
            if let wid = input.windowId {
                guard let found = try windowBackend.window(windowID: wid) else {
                    throw FrameError.windowNotFound(wid)
                }
                targetWindow = found
            } else {
                guard let focused = try windowBackend.focusedWindow() else {
                    throw FrameError.noFocusedWindow
                }
                targetWindow = focused
            }

            guard targetWindow.resizable else {
                throw FrameError.windowNotModifiable(reason: "window is not resizable")
            }

            let targetScreen: DisplayInfo
            if let sid = input.screenId {
                guard let found = screens.first(where: { $0.displayId == sid }) else {
                    throw FrameError.screenNotFound(sid)
                }
                targetScreen = found
            } else if let currentSid = targetWindow.screenId,
                      let found = screens.first(where: { $0.displayId == currentSid })
            {
                targetScreen = found
            } else if let inferred = FrameGeometry.displayContaining(rect: targetWindow.bounds, displays: screens) {
                targetScreen = inferred
            } else {
                targetScreen = screens[0]
            }

            let visibleFrame = targetScreen.visibleFrame
            let targetRect = FrameGeometry.targetFrame(
                zone: zone,
                visibleFrame: visibleFrame,
                minSize: targetWindow.minSize
            )
            let settled = try windowBackend.applyBounds(
                windowID: targetWindow.windowId,
                targetAXRect: targetRect,
                settleOrigin: { settledRect in
                    FrameGeometry.alignSettledOrigin(
                        zone: zone,
                        requested: targetRect,
                        settled: settledRect,
                        visibleFrame: visibleFrame
                    )
                }
            )
            _lastSnapZone = zone
            _snapCount &+= 1

            return [
                "window_id": .uint(UInt64(targetWindow.windowId)),
                "screen_id": .uint(UInt64(targetScreen.displayId)),
                "zone": .string(zone.rawValue),
                "requested": .object(try encodeToJSONObject(targetRect)),
                "bounds": .object(try encodeToJSONObject(settled)),
                "reversible": .bool(true),
            ]
        }
        notifyStateChanged()
        return reply
    }

    func handleWindowSetBounds(_ input: WindowSetBoundsInput) throws -> [String: JSONValue] {
        let targetRect = input.targetRect
        let reply: [String: JSONValue] = try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
            guard permissions.isAccessibilityTrusted() else {
                throw FrameError.accessibilityPermissionDenied
            }

            let targetWindow: WindowInfo
            if let wid = input.windowId {
                guard let found = try windowBackend.window(windowID: wid) else {
                    throw FrameError.windowNotFound(wid)
                }
                targetWindow = found
            } else {
                guard let focused = try windowBackend.focusedWindow() else {
                    throw FrameError.noFocusedWindow
                }
                targetWindow = focused
            }

            guard targetWindow.resizable else {
                throw FrameError.windowNotModifiable(reason: "window is not resizable")
            }

            let settled = try windowBackend.applyBounds(
                windowID: targetWindow.windowId,
                targetAXRect: targetRect,
                settleOrigin: nil
            )
            return [
                "window_id": .uint(UInt64(targetWindow.windowId)),
                "requested": .object(try encodeToJSONObject(targetRect)),
                "bounds": .object(try encodeToJSONObject(settled)),
                "reversible": .bool(true),
            ]
        }
        notifyStateChanged()
        return reply
    }

    func handleScreenshot(_ input: ScreenshotInput) throws -> [String: JSONValue] {
        let target = input.effectiveTarget
        if isDraining {
            throw FrameError.serviceDraining
        }

        // Strictly lazy Screen Recording TCC preflight.
        guard permissions.isScreenRecordingTrusted() else {
            _ = permissions.handleActionTimeMissingPermission(.screenRecording)
            throw FrameError.screenRecordingPermissionDenied
        }

        guard let captureBackend else {
            throw FrameError.captureBackendUnavailable
        }

        // Fence capture admission atomically against `_isDraining` under `serialLock`
        // so `update.drain` blocks new captures and waits cleanly for active ones.
        try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
            _inFlightCaptures += 1
        }
        defer {
            serialLock.withLock {
                _inFlightCaptures = max(0, _inFlightCaptures - 1)
                if _inFlightCaptures == 0 {
                    serialLock.broadcast()
                }
            }
        }

        let resolveFocusedWindowID: (@Sendable () -> UInt32?)?
        if target == .window, input.windowId == nil, permissions.isAccessibilityTrusted() {
            let wb = self.windowBackend
            resolveFocusedWindowID = {
                // Deliberate fallback: if AX focus lookup fails or times out, fall back to frontmost SCWindow.
                do {
                    return try wb.focusedWindow()?.windowId
                } catch {
                    return nil
                }
            }
        } else {
            resolveFocusedWindowID = nil
        }

        do {
            let result = try FrameCapturePipeline.capture(
                backend: captureBackend,
                target: target,
                screenID: input.screenId,
                windowID: input.windowId,
                resolveFocusedWindowID: resolveFocusedWindowID,
                rect: input.rect?.rect,
                maxDimension: input.maxDim,
                outputDirectory: captureDirectory,
                requestedOutPath: input.outPath,
                clock: clock,
                timeoutMs: captureTimeoutMs
            )
            return try encodeToJSONObject(result)
        } catch let err as FrameError where err == .screenRecordingPermissionDenied {
            _ = permissions.handleActionTimeMissingPermission(.screenRecording)
            throw err
        }
    }

    func handleWindowFocus(_ input: WindowFocusInput) throws -> [String: JSONValue] {
        let focused: WindowInfo = try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
            guard permissions.isAccessibilityTrusted() else {
                throw FrameError.accessibilityPermissionDenied
            }
            return try windowBackend.focusWindow(windowID: input.windowId, app: input.app)
        }
        return [
            "window_id": .uint(UInt64(focused.windowId)),
            "app": .string(focused.app),
            "title": .string(focused.title),
            "window": .object(try encodeToJSONObject(focused)),
            "reversible": .bool(true),
        ]
    }

    func handleClick(_ input: ClickInput) throws -> [String: JSONValue] {
        let result: InputActionResult = try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
            guard permissions.isAccessibilityTrusted() else {
                throw FrameError.accessibilityPermissionDenied
            }
            guard _agentInputEnabled else {
                throw FrameError.agentInputDisabled
            }
            guard let inputBackend else {
                throw FrameError.inputBackendUnavailable
            }
            return try inputBackend.click(
                x: input.x,
                y: input.y,
                button: input.button ?? .left,
                clicks: input.clicks ?? 1,
                modifiers: input.modifiers ?? [],
                restoreCursor: input.restoreCursor ?? true
            )
        }
        return try encodeToJSONObject(result)
    }

    func handleScroll(_ input: ScrollInput) throws -> [String: JSONValue] {
        let result: InputActionResult = try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
            guard permissions.isAccessibilityTrusted() else {
                throw FrameError.accessibilityPermissionDenied
            }
            guard _agentInputEnabled else {
                throw FrameError.agentInputDisabled
            }
            guard let inputBackend else {
                throw FrameError.inputBackendUnavailable
            }
            return try inputBackend.scroll(
                x: input.x,
                y: input.y,
                deltaX: input.dx ?? 0,
                deltaY: input.dy ?? 0
            )
        }
        return try encodeToJSONObject(result)
    }

    func handleSetAgentInput(_ input: SetAgentInputInput) throws -> [String: JSONValue] {
        try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
            _agentInputEnabled = input.enabled
        }
        notifyStateChanged()
        return [
            "agent_input_enabled": .bool(input.enabled),
            "reversible": .bool(true),
        ]
    }

    func handleRequestPermission(_ input: RequestPermissionInput) throws -> [String: JSONValue] {
        try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
        }
        let result = permissions.requestPermission(
            permission: input.permission,
            mode: input.mode ?? .auto
        )
        notifyStateChanged()
        return try encodeToJSONObject(result)
    }

    func handleLifecycleQuit() -> [String: JSONValue] {
        let (drainHandler, quitHandler): ((@Sendable (Bool) -> Void)?, (@Sendable () -> Void)?) =
            serialLock.withLock {
                _isDraining = true
                _isQuitting = true
                return (_onDrainStateChanged, _onQuitRequested)
            }
        drainHandler?(true)
        _ = waitForInFlightCapturesToDrain()
        quitHandler?()
        notifyStateChanged()
        return ["quitting": .bool(true)]
    }

    func handleLifecycleCloseWindows() -> [String: JSONValue] {
        let closeHandler = serialLock.withLock { _onCloseWindowsRequested }
        closeHandler?()
        return ["closed": .bool(true)]
    }

    func handleUpdatePrepare() -> [String: JSONValue] {
        let (draining, inFlight) = serialLock.withLock { (_isDraining, _inFlightCaptures) }
        return [
            "ready": .bool(!draining && inFlight == 0),
            "service_id": .string(Self.canonicalServiceId),
            "draining": .bool(draining),
            "in_flight_operations": .int(Int64(inFlight)),
        ]
    }

    func handleUpdateDrain(_ input: UpdateDrainInput) throws -> [String: JSONValue] {
        if input.rollback == true {
            try rollbackDrain()
            return [
                "drained": .bool(false),
                "service_id": .string(Self.canonicalServiceId),
            ]
        }
        let drainHandler: (@Sendable (Bool) -> Void)? = serialLock.withLock {
            _isDraining = true
            return _onDrainStateChanged
        }
        drainHandler?(true)
        let drained = waitForInFlightCapturesToDrain()
        notifyStateChanged()
        guard drained else {
            throw FrameError.captureTimeout(timeoutMs: captureTimeoutMs)
        }
        return [
            "drained": .bool(true),
            "service_id": .string(Self.canonicalServiceId),
        ]
    }

    private func waitForInFlightCapturesToDrain() -> Bool {
        let deadline = Date().addingTimeInterval(
            Double(captureTimeoutMs) / 1_000.0 + Self.drainFinalizationGraceSeconds
        )
        serialLock.lock()
        defer { serialLock.unlock() }
        while _inFlightCaptures > 0 {
            if !serialLock.wait(until: deadline) {
                return false
            }
        }
        return true
    }

    private func recordCommandOutcome(command: String, startedNs: UInt64, error: Error?) {
        let elapsedUs = (DispatchTime.now().uptimeNanoseconds &- startedNs) / 1_000
        let shouldNotify: Bool = serialLock.withLock {
            _lastCommandLatencyUs = elapsedUs
            if let error {
                _errorCount &+= 1
                _lastError = Self.boundedUTF8String("\(command): \(error)", limit: Self.maxRecordedErrorUTF8Bytes)
                return true
            }
            return false
        }
        if shouldNotify {
            notifyStateChanged()
        }
    }

    /// Truncates `value` to at most `limit` UTF-8 bytes without splitting an extended grapheme cluster.
    private static func boundedUTF8String(_ value: String, limit: Int) -> String {
        if value.utf8.count <= limit {
            return value
        }
        var end = value.startIndex
        var used = 0
        while end < value.endIndex {
            let next = value.index(after: end)
            let added = value[end..<next].utf8.count
            if used + added > limit {
                break
            }
            used += added
            end = next
        }
        return String(value[..<end])
    }

    // MARK: - StateTable Projections (strictly <= 4096 B each)

    public func statusPayload() -> [String: JSONValue] {
        let axTrusted = permissions.isAccessibilityTrusted()
        let srTrusted = permissions.isScreenRecordingTrusted()
        let screenCount = (try? windowBackend.screens().count) ?? 0
        let snap = serialLock.withLock {
            (
                hotkeysReg: _hotkeysRegistered,
                conflict: _hotkeyConflict,
                agentInput: _agentInputEnabled,
                draining: _isDraining,
                lastZone: _lastSnapZone,
                snaps: _snapCount,
                inFlight: _inFlightCaptures,
                errors: _errorCount,
                latencyUs: _lastCommandLatencyUs,
                lastErr: _lastError,
                lastErrOpId: _lastErrorOpId
            )
        }
        var payload: [String: JSONValue] = [
            "service_id": .string(Self.canonicalServiceId),
            "version": .string(Self.canonicalVersion),
            "accessibility_trusted": .bool(axTrusted),
            "screen_recording_trusted": .bool(srTrusted),
            "agent_input_enabled": .bool(snap.agentInput),
            "hotkeys_registered": .bool(snap.hotkeysReg),
            "hotkey_conflict": .bool(snap.conflict),
            "draining": .bool(snap.draining),
            "screen_count": .int(Int64(screenCount)),
            "snap_count": .uint(snap.snaps),
            "in_flight_operations": .int(Int64(snap.inFlight)),
            "error_count": .uint(snap.errors),
            "last_command_latency_us": .uint(snap.latencyUs),
        ]
        if let lastZone = snap.lastZone {
            payload["last_snap_zone"] = .string(lastZone.rawValue)
        }
        if let lastErr = snap.lastErr {
            payload["last_error"] = .string(lastErr)
        }
        if let lastErrOpId = snap.lastErrOpId {
            payload["last_error_op_id"] = .string(lastErrOpId)
        }
        return payload
    }

    public func statusStatePublish() -> StatePublishParams {
        let payload = statusPayload()
        let axTrusted = payload["accessibility_trusted"]?.boolValue ?? false
        let conflict = payload["hotkey_conflict"]?.boolValue ?? false
        let summary: SummaryState = (!axTrusted || conflict) ? .alert : .idle
        return StatePublishParams(
            serviceId: Self.canonicalServiceId,
            key: "status",
            summaryState: summary,
            payload: payload
        )
    }

    public func permissionsStatePublish() throws -> StatePublishParams {
        let snap = permissions.currentSnapshot()
        let payload = try encodeToJSONObject(snap)
        return StatePublishParams(
            serviceId: Self.canonicalServiceId,
            key: FramePermissionsSnapshot.stateKey,
            summaryState: snap.summaryState,
            payload: payload
        )
    }

    public func screensStatePublish() -> StatePublishParams {
        let screens = (try? windowBackend.screens()) ?? []
        var encoded: [JSONValue] = []
        for display in screens {
            if let obj = try? encodeToJSONObject(display) {
                let candidatePayload: [String: JSONValue] = [
                    "count": .int(Int64(screens.count)),
                    "screens": .array(encoded + [.object(obj)]),
                ]
                if let bytes = try? JSONValue.object(candidatePayload).encodeUTF8(),
                   bytes.count <= MAX_STATE_PAYLOAD_BYTES
                {
                    encoded.append(.object(obj))
                } else {
                    break
                }
            }
        }
        return StatePublishParams(
            serviceId: Self.canonicalServiceId,
            key: "screens",
            summaryState: nil,
            payload: [
                "count": .int(Int64(screens.count)),
                "screens": .array(encoded),
            ]
        )
    }

    public func allStatePublishes() throws -> [StatePublishParams] {
        [
            statusStatePublish(),
            try permissionsStatePublish(),
            screensStatePublish(),
        ]
    }

    private func notifyStateChanged() {
        let handler = serialLock.withLock { _onStateChanged }
        handler?()
    }
}
