import CoreGraphics
import Darwin
import Foundation
import OwoCtlSwift
import OwoFrameCore
@testable import owo_frame

/// Thread-safe value box for strict Swift 6 concurrency assertions in tests.
final class TestAtomicBox<Value: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var value: Value

    init(_ initial: Value) {
        self.value = initial
    }

    func get() -> Value {
        lock.withLock { value }
    }

    func set(_ newValue: Value) {
        lock.withLock { value = newValue }
    }

    @discardableResult
    func mutate<R>(_ body: (inout Value) -> R) -> R {
        lock.withLock { body(&value) }
    }
}

final class MockPermissionBackend: FramePermissionBackend, @unchecked Sendable {
    private let lock = NSLock()
    private var _axTrusted: Bool
    private var _srTrusted: Bool
    var promptGrantsImmediately: Bool
    var openSettingsSucceeds: Bool

    private var _promptCalls = 0
    private var _srPromptCalls = 0
    private var _openAXSettingsCalls = 0
    private var _openSRSettingsCalls = 0
    private var _activateCalls = 0

    init(
        accessibilityTrusted: Bool = true,
        screenRecordingTrusted: Bool = false,
        promptGrantsImmediately: Bool = false,
        openSettingsSucceeds: Bool = true
    ) {
        self._axTrusted = accessibilityTrusted
        self._srTrusted = screenRecordingTrusted
        self.promptGrantsImmediately = promptGrantsImmediately
        self.openSettingsSucceeds = openSettingsSucceeds
    }

    var accessibilityTrusted: Bool {
        get { lock.withLock { _axTrusted } }
        set { lock.withLock { _axTrusted = newValue } }
    }

    var screenRecordingTrusted: Bool {
        get { lock.withLock { _srTrusted } }
        set { lock.withLock { _srTrusted = newValue } }
    }

    var promptCalls: Int { lock.withLock { _promptCalls } }
    var srPromptCalls: Int { lock.withLock { _srPromptCalls } }
    var openAXSettingsCalls: Int { lock.withLock { _openAXSettingsCalls } }
    var openSRSettingsCalls: Int { lock.withLock { _openSRSettingsCalls } }
    var activateCalls: Int { lock.withLock { _activateCalls } }

    func isAccessibilityTrusted() -> Bool {
        lock.withLock { _axTrusted }
    }

    func requestAccessibilityPrompt() -> Bool {
        lock.withLock {
            _promptCalls += 1
            if promptGrantsImmediately {
                _axTrusted = true
            }
            return _axTrusted
        }
    }

    func openAccessibilitySettings() -> Bool {
        lock.withLock {
            _openAXSettingsCalls += 1
            return openSettingsSucceeds
        }
    }

    func isScreenRecordingTrusted() -> Bool {
        lock.withLock { _srTrusted }
    }

    func requestScreenRecordingPrompt() -> Bool {
        lock.withLock {
            _srPromptCalls += 1
            if promptGrantsImmediately {
                _srTrusted = true
            }
            return _srTrusted
        }
    }

    func openScreenRecordingSettings() -> Bool {
        lock.withLock {
            _openSRSettingsCalls += 1
            return openSettingsSucceeds
        }
    }

    func activateAppForPrompt() {
        lock.withLock { _activateCalls += 1 }
    }
}

final class MockWindowBackend: FrameWindowBackend, @unchecked Sendable {
    private let lock = NSLock()
    private var _screens: [DisplayInfo]
    private var _windows: [UInt32: WindowInfo]
    private var _focusedWindowId: UInt32?
    private var _mutationCount = 0
    private var _focusCount = 0
    private var _windowsCallCount = 0
    private var _windowLookupCount = 0
    private var _appliedBounds: [(windowId: UInt32, rect: ScreenRect)] = []
    private var _injectedError: FrameError?
    /// Optional character-grid cell size (simulates Ghostty/Terminal rounding down).
    var terminalCellSize: ScreenSize?
    /// Test hook for negative Tier 5 parity test: injects an extra duplicate mutation.
    var injectDuplicateMutation = false

    init(
        screens: [DisplayInfo] = [MockWindowBackend.defaultPrimaryDisplay],
        windows: [WindowInfo] = [MockWindowBackend.defaultWindow],
        focusedWindowId: UInt32? = 101
    ) {
        self._screens = screens
        self._windows = Dictionary(uniqueKeysWithValues: windows.map { ($0.windowId, $0) })
        self._focusedWindowId = focusedWindowId
    }

    static let defaultPrimaryDisplay = DisplayInfo(
        displayId: 1,
        name: "Built-in Retina Display",
        frame: ScreenRect(x: 0, y: 0, width: 1512, height: 982),
        visibleFrame: ScreenRect(x: 0, y: 38, width: 1512, height: 874),
        scale: 2.0,
        primary: true
    )

    static let defaultWindow = WindowInfo(
        windowId: 101,
        pid: 4242,
        app: "Ghostty",
        title: "owo-frame",
        bounds: ScreenRect(x: 120, y: 100, width: 900, height: 600),
        screenId: 1,
        focused: true,
        minSize: ScreenSize(width: 300, height: 200),
        resizable: true
    )

    var mutationCount: Int { lock.withLock { _mutationCount } }
    var focusCount: Int { lock.withLock { _focusCount } }
    var windowsCallCount: Int { lock.withLock { _windowsCallCount } }
    var windowLookupCount: Int { lock.withLock { _windowLookupCount } }
    var appliedBounds: [(windowId: UInt32, rect: ScreenRect)] { lock.withLock { _appliedBounds } }

    func setInjectedError(_ error: FrameError?) {
        lock.withLock { _injectedError = error }
    }

    func setScreens(_ screens: [DisplayInfo]) {
        lock.withLock { _screens = screens }
    }

    func setWindow(_ window: WindowInfo, focused: Bool? = nil) {
        lock.withLock {
            _windows[window.windowId] = window
            if focused == true {
                _focusedWindowId = window.windowId
            }
        }
    }

    func window(id: UInt32) -> WindowInfo? {
        lock.withLock { _windows[id] }
    }

    func resetCounters() {
        lock.withLock {
            _mutationCount = 0
            _focusCount = 0
            _windowsCallCount = 0
            _windowLookupCount = 0
            _appliedBounds.removeAll()
        }
    }

    func screens() throws -> [DisplayInfo] {
        lock.withLock { _screens }
    }

    func windows(screenID: UInt32?, app: String?, onScreenOnly: Bool) throws -> [WindowInfo] {
        lock.withLock {
            _windowsCallCount += 1
            let needle = app?.lowercased()
            return _windows.values
                .sorted { $0.windowId < $1.windowId }
                .filter { win in
                    if let screenID, win.screenId != screenID { return false }
                    if let needle, !win.app.lowercased().contains(needle) { return false }
                    return true
                }
                // Mirror AXWindowBackend.windows(...): CGWindowListCopyWindowInfo omits AXMinSize & AXSize settability.
                .map { win in
                    WindowInfo(
                        windowId: win.windowId,
                        pid: win.pid,
                        app: win.app,
                        title: win.title,
                        bounds: win.bounds,
                        screenId: win.screenId,
                        focused: win.windowId == _focusedWindowId,
                        minSize: nil,
                        resizable: true
                    )
                }
        }
    }

    func window(windowID: UInt32) throws -> WindowInfo? {
        try lock.withLock {
            if let err = _injectedError { throw err }
            _windowLookupCount += 1
            guard let win = _windows[windowID] else { return nil }
            return projectFocusLocked(win)
        }
    }

    func focusedWindow() throws -> WindowInfo? {
        try lock.withLock {
            if let err = _injectedError { throw err }
            guard let fid = _focusedWindowId, let win = _windows[fid] else { return nil }
            return projectFocusLocked(win)
        }
    }

    private func projectFocusLocked(_ win: WindowInfo) -> WindowInfo {
        WindowInfo(
            windowId: win.windowId,
            pid: win.pid,
            app: win.app,
            title: win.title,
            bounds: win.bounds,
            screenId: win.screenId,
            focused: win.windowId == _focusedWindowId,
            minSize: win.minSize,
            resizable: win.resizable
        )
    }

    func focusWindow(windowID: UInt32?, app: String?) throws -> WindowInfo {
        try lock.withLock {
            if let err = _injectedError { throw err }
            let target: WindowInfo
            if let wid = windowID {
                guard let found = _windows[wid] else {
                    throw FrameError.windowNotFound(wid)
                }
                target = found
            } else if let appQuery = app {
                let needle = appQuery.lowercased()
                let sorted = _windows.values.sorted { $0.windowId < $1.windowId }
                guard let found = sorted.first(where: { $0.app.lowercased().contains(needle) }) else {
                    throw FrameError.appNotFound(appQuery)
                }
                target = found
            } else {
                throw FrameError.invalidArguments("window_id or app required")
            }

            let focused = WindowInfo(
                windowId: target.windowId,
                pid: target.pid,
                app: target.app,
                title: target.title,
                bounds: target.bounds,
                screenId: target.screenId,
                focused: true,
                minSize: target.minSize,
                resizable: target.resizable
            )
            _windows[target.windowId] = focused
            _focusedWindowId = target.windowId
            _focusCount += 1
            return focused
        }
    }

    func applyBounds(
        windowID: UInt32,
        targetAXRect: ScreenRect,
        settleOrigin: (@Sendable (ScreenRect) -> ScreenPoint?)?
    ) throws -> ScreenRect {
        try lock.withLock {
            if let err = _injectedError { throw err }
            guard let existing = _windows[windowID] else {
                throw FrameError.windowNotFound(windowID)
            }
            guard existing.resizable else {
                throw FrameError.windowNotModifiable(reason: "window is not resizable")
            }

            var settled = targetAXRect
            if let cell = terminalCellSize, cell.isFiniteAndPositive {
                let snappedW = max(cell.width, floor(targetAXRect.width / cell.width) * cell.width)
                let snappedH = max(cell.height, floor(targetAXRect.height / cell.height) * cell.height)
                settled = ScreenRect(x: targetAXRect.x, y: targetAXRect.y, width: snappedW, height: snappedH)
            }
            if let aligned = settleOrigin?(settled) {
                settled = ScreenRect(x: aligned.x, y: aligned.y, width: settled.width, height: settled.height)
            }

            let newScreen = FrameGeometry.displayContaining(rect: settled, displays: _screens)?.displayId ?? existing.screenId
            let updated = WindowInfo(
                windowId: existing.windowId,
                pid: existing.pid,
                app: existing.app,
                title: existing.title,
                bounds: settled,
                screenId: newScreen,
                focused: existing.focused,
                minSize: existing.minSize,
                resizable: existing.resizable
            )
            _windows[windowID] = updated
            _mutationCount += 1
            _appliedBounds.append((windowID, settled))
            if injectDuplicateMutation {
                _mutationCount += 1
                _appliedBounds.append((windowID, settled))
            }
            return settled
        }
    }
}

final class MockHotkeySource: FrameHotkeySource, @unchecked Sendable {
    private let lock = NSLock()
    private var _handler: (@Sendable (SnapZone) -> Void)?
    private var _isRegistered = false
    private var _hasConflict = false
    var simulateConflict = false

    var isRegistered: Bool { lock.withLock { _isRegistered } }
    var hasConflict: Bool { lock.withLock { _hasConflict } }

    @discardableResult
    func register(handler: @escaping @Sendable (SnapZone) -> Void) -> Bool {
        lock.withLock {
            _handler = handler
            _hasConflict = simulateConflict
            _isRegistered = !simulateConflict
            return !simulateConflict
        }
    }

    func unregister() {
        lock.withLock {
            _handler = nil
            _isRegistered = false
            _hasConflict = false
        }
    }

    func fire(_ zone: SnapZone) {
        let cb = lock.withLock { _handler }
        cb?(zone)
    }
}

final class MockCaptureBackend: FrameCaptureBackend, @unchecked Sendable {
    struct DisplayCaptureRequest: Equatable, Sendable {
        let displayID: UInt32
        let pixelWidth: Int
        let pixelHeight: Int
        let downscaled: Bool
    }

    private struct Snapshot: FrameCaptureSnapshot {
        let surfaces: CaptureSurfaceSnapshot
        let backend: MockCaptureBackend

        func captureDisplayImage(
            displayID: UInt32,
            pixelWidth: Int,
            pixelHeight: Int,
            downscaled: Bool
        ) async throws -> RawCaptureImage {
            try await backend.captureDisplayImage(
                from: surfaces,
                displayID: displayID,
                pixelWidth: pixelWidth,
                pixelHeight: pixelHeight,
                downscaled: downscaled
            )
        }

        func captureWindowImage(
            windowID: UInt32,
            maxDimension: Int?
        ) async throws -> RawCaptureImage {
            try await backend.captureWindowImage(
                from: surfaces,
                windowID: windowID,
                maxDimension: maxDimension
            )
        }
    }

    private let lock = NSLock()
    private let windowBackend: MockWindowBackend
    private var _captureCount = 0
    private var _cancelledCount = 0
    private var _displayRequests: [DisplayCaptureRequest] = []
    private var _injectedError: FrameError?
    private var _delayMs: UInt64 = 0
    private var _surfacesOverride: CaptureSurfaceSnapshot?
    private var _onCaptureEntered: (@Sendable () -> Void)?
    private var _releaseContinuation: CheckedContinuation<Void, Error>?
    private var _gateArmed = false

    init(windowBackend: MockWindowBackend) {
        self.windowBackend = windowBackend
    }

    var captureCount: Int { lock.withLock { _captureCount } }
    var cancelledCount: Int { lock.withLock { _cancelledCount } }
    var displayRequests: [DisplayCaptureRequest] { lock.withLock { _displayRequests } }

    func setInjectedError(_ error: FrameError?) {
        lock.withLock { _injectedError = error }
    }

    func setDelayMs(_ delayMs: UInt64) {
        lock.withLock { _delayMs = delayMs }
    }

    func setSurfacesOverride(_ snapshot: CaptureSurfaceSnapshot?) {
        lock.withLock { _surfacesOverride = snapshot }
    }

    func setOnCaptureEntered(_ handler: (@Sendable () -> Void)?) {
        lock.withLock { _onCaptureEntered = handler }
    }

    func armCaptureGate() {
        lock.withLock { _gateArmed = true }
    }

    func releaseCaptureGate() {
        let cont: CheckedContinuation<Void, Error>? = lock.withLock {
            _gateArmed = false
            let c = _releaseContinuation
            _releaseContinuation = nil
            return c
        }
        cont?.resume()
    }

    func openSnapshot() async throws -> any FrameCaptureSnapshot {
        let surfaces: CaptureSurfaceSnapshot
        if let override = lock.withLock({ _surfacesOverride }) {
            surfaces = override
        } else {
            let screens = try windowBackend.screens()
            let windows = try windowBackend.windows(screenID: nil, app: nil, onScreenOnly: false).map { win in
                CaptureWindowSurface(windowId: win.windowId, bounds: win.bounds)
            }
            surfaces = CaptureSurfaceSnapshot(displays: screens, windows: windows)
        }
        return Snapshot(surfaces: surfaces, backend: self)
    }

    fileprivate func captureDisplayImage(
        from surfaces: CaptureSurfaceSnapshot,
        displayID: UInt32,
        pixelWidth: Int,
        pixelHeight: Int,
        downscaled: Bool
    ) async throws -> RawCaptureImage {
        try await waitIfConfigured()
        guard let display = surfaces.displays.first(where: { $0.displayId == displayID }) else {
            throw FrameError.screenNotFound(displayID)
        }
        let image = try Self.makeSyntheticImage(width: pixelWidth, height: pixelHeight)
        lock.withLock {
            _displayRequests.append(DisplayCaptureRequest(
                displayID: displayID,
                pixelWidth: pixelWidth,
                pixelHeight: pixelHeight,
                downscaled: downscaled
            ))
            _captureCount += 1
        }
        return RawCaptureImage(image: image, backingScale: display.scale)
    }

    fileprivate func captureWindowImage(
        from surfaces: CaptureSurfaceSnapshot,
        windowID: UInt32,
        maxDimension: Int?
    ) async throws -> RawCaptureImage {
        try await waitIfConfigured()
        guard let win = surfaces.windows.first(where: { $0.windowId == windowID }) else {
            throw FrameError.windowNotFound(windowID)
        }
        let scale = FrameGeometry.displayContaining(rect: win.bounds, displays: surfaces.displays)?.scale ?? 1.0
        let nativeW = max(1, Int((win.bounds.width * scale).rounded()))
        let nativeH = max(1, Int((win.bounds.height * scale).rounded()))
        let dims = FrameCaptureMath.scaledPixelDimensions(
            nativeWidth: nativeW,
            nativeHeight: nativeH,
            maxDimension: maxDimension
        )
        let image = try Self.makeSyntheticImage(width: dims.width, height: dims.height)
        lock.withLock { _captureCount += 1 }
        return RawCaptureImage(image: image, backingScale: scale)
    }

    private func waitIfConfigured() async throws {
        let (err, delayMs, gated, entered) = lock.withLock {
            (_injectedError, _delayMs, _gateArmed, _onCaptureEntered)
        }
        entered?()
        if let err { throw err }
        if gated {
            try await withTaskCancellationHandler {
                try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, Error>) in
                    let shouldResumeImmediately: Bool = lock.withLock {
                        if !_gateArmed {
                            return true
                        }
                        _releaseContinuation = cont
                        return false
                    }
                    if shouldResumeImmediately {
                        cont.resume()
                    }
                }
            } onCancel: {
                let cont: CheckedContinuation<Void, Error>? = lock.withLock {
                    _cancelledCount += 1
                    let c = _releaseContinuation
                    _releaseContinuation = nil
                    return c
                }
                cont?.resume(throwing: CancellationError())
            }
        } else if delayMs > 0 {
            do {
                try await Task.sleep(nanoseconds: delayMs * 1_000_000)
            } catch is CancellationError {
                lock.withLock { _cancelledCount += 1 }
                throw CancellationError()
            }
        }
    }

    static func makeSyntheticImage(width: Int, height: Int) throws -> CGImage {
        let colorSpace = CGColorSpaceCreateDeviceRGB()
        guard let ctx = CGContext(
            data: nil,
            width: max(1, width),
            height: max(1, height),
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else {
            throw FrameError.captureFailed("failed to allocate synthetic CGContext")
        }
        ctx.setFillColor(red: 0.15, green: 0.35, blue: 0.65, alpha: 1.0)
        ctx.fill(CGRect(x: 0, y: 0, width: max(1, width), height: max(1, height)))
        guard let image = ctx.makeImage() else {
            throw FrameError.captureFailed("failed to render synthetic CGImage")
        }
        return image
    }
}

final class MockInputBackend: FrameInputBackend, @unchecked Sendable {
    struct ClickRecord: Equatable, Sendable {
        let x: Double
        let y: Double
        let button: MouseButton
        let clicks: Int
        let modifiers: [InputModifier]
        let restoreCursor: Bool
    }

    struct ScrollRecord: Equatable, Sendable {
        let x: Double
        let y: Double
        let deltaX: Int
        let deltaY: Int
    }

    private let lock = NSLock()
    private var _clicks: [ClickRecord] = []
    private var _scrolls: [ScrollRecord] = []
    private var _injectedError: FrameError?

    init() {}

    var clicks: [ClickRecord] { lock.withLock { _clicks } }
    var scrolls: [ScrollRecord] { lock.withLock { _scrolls } }
    var totalEffectCount: Int { lock.withLock { _clicks.count + _scrolls.count } }

    func setInjectedError(_ error: FrameError?) {
        lock.withLock { _injectedError = error }
    }

    func click(
        x: Double,
        y: Double,
        button: MouseButton,
        clicks: Int,
        modifiers: [InputModifier],
        restoreCursor: Bool
    ) throws -> InputActionResult {
        if let err = lock.withLock({ _injectedError }) {
            throw err
        }
        lock.withLock {
            _clicks.append(ClickRecord(
                x: x,
                y: y,
                button: button,
                clicks: clicks,
                modifiers: modifiers,
                restoreCursor: restoreCursor
            ))
        }
        return InputActionResult(
            action: "click",
            x: x,
            y: y,
            button: button.rawValue,
            clicks: clicks,
            modifiers: modifiers.map(\.rawValue),
            restoreCursor: restoreCursor,
            reversible: false
        )
    }

    func scroll(x: Double, y: Double, deltaX: Int, deltaY: Int) throws -> InputActionResult {
        if let err = lock.withLock({ _injectedError }) {
            throw err
        }
        lock.withLock {
            _scrolls.append(ScrollRecord(x: x, y: y, deltaX: deltaX, deltaY: deltaY))
        }
        return InputActionResult(
            action: "scroll",
            x: x,
            y: y,
            dx: deltaX,
            dy: deltaY,
            reversible: false
        )
    }
}

private struct SendableStreamBox: @unchecked Sendable {
    let stream: UnixSocketStream
}

/// Real isolated `AF_UNIX` mock `owod` hub (`0700`/`0600`, `LOCAL_PEERTOKEN`) forwarding `role: .client`
/// `service.call` RPCs directly to a connected `role: .product` `FrameDaemonSession` and storing `StateTable` entries.
final class MockOwodHub: @unchecked Sendable {
    private let lock = NSLock()
    private let dirURL: URL
    public let socketPath: String
    private let listener: UnixSocketListener
    private let productConnLock = NSLock()
    private var productConn: UnixSocketStream?
    private var nextServerReqId: UInt64 = 2
    private var stopped = false
    private var acceptThread: Thread?

    private var _registeredManifest: AbilityManifest?
    private var _stateTable: [String: StatePublishParams] = [:]
    private var _forwardedClientCalls: [(instanceId: String, call: ServiceCallParams)] = []
    private var _emittedLogs: [LogEmitParams] = []
    private var _rejectNextClientError: ErrorObject?
    private var _dropNextClientCallWithoutReply = false
    private var _authServiceOnline = false
    private var _permReports: [[String: JSONValue]] = []

    init() throws {
        let dirName = "owo-frame-\(UUID().uuidString.prefix(8))"
        self.dirURL = URL(fileURLWithPath: "/tmp", isDirectory: true).appendingPathComponent(dirName, isDirectory: true)
        self.socketPath = dirURL.appendingPathComponent("owod.sock").path
        self.listener = try UnixSocketListener.bind(path: socketPath)
    }

    deinit {
        stop()
    }

    var registeredManifest: AbilityManifest? {
        lock.withLock { _registeredManifest }
    }

    var stateTable: [String: StatePublishParams] {
        lock.withLock { _stateTable }
    }

    var forwardedClientCalls: [(instanceId: String, call: ServiceCallParams)] {
        lock.withLock { _forwardedClientCalls }
    }

    var emittedLogs: [LogEmitParams] {
        lock.withLock { _emittedLogs }
    }

    func setRejectNextClientError(_ error: ErrorObject?) {
        lock.withLock { _rejectNextClientError = error }
    }

    func setDropNextClientCallWithoutReply(_ drop: Bool) {
        lock.withLock { _dropNextClientCallWithoutReply = drop }
    }

    func setAuthServiceOnline(_ online: Bool) {
        lock.withLock { _authServiceOnline = online }
    }

    var permReports: [[String: JSONValue]] {
        lock.withLock { _permReports }
    }

    func start() {
        let thread = Thread { [weak self] in
            self?.acceptLoop()
        }
        thread.name = "mock-owod-hub"
        lock.withLock { acceptThread = thread }
        thread.start()
    }

    func stop() {
        lock.withLock {
            if stopped { return }
            stopped = true
        }
        productConnLock.withLock {
            productConn?.close()
            productConn = nil
        }
        listener.close()
        try? FileManager.default.removeItem(at: dirURL)
    }

    func waitForProductRegistration(timeoutSec: TimeInterval = 3.0) -> Bool {
        let deadline = Date().addingTimeInterval(timeoutSec)
        while Date() < deadline {
            drainProductFrames()
            if registeredManifest != nil && stateTable["status"] != nil && stateTable["permissions"] != nil {
                return true
            }
            usleep(10_000)
        }
        return false
    }

    func waitForEmittedLogs(count: Int, timeoutSec: TimeInterval = 2.0) -> Bool {
        let deadline = Date().addingTimeInterval(timeoutSec)
        while Date() < deadline {
            drainProductFrames()
            if emittedLogs.count >= count {
                return true
            }
            usleep(10_000)
        }
        drainProductFrames()
        return emittedLogs.count >= count
    }

    /// Sends a direct server RPC (e.g. `lifecycle.quit`, `update.prepare`, `update.drain`) to the connected product.
    func sendDirectProductRequest(method: String, params: [String: JSONValue] = [:]) throws -> WireEnvelope {
        try productConnLock.withLock {
            guard let conn = productConn else {
                throw OwoCtlError.ioError(context: "sendDirectProductRequest", code: ENOTCONN, message: "no product connected")
            }
            let reqId = allocateServerReqId()
            try writeEnvelope(.req(id: reqId, method: method, params: params), to: conn)
            return try readUntilResponse(id: reqId, on: conn)
        }
    }

    private func allocateServerReqId() -> UInt64 {
        let id = nextServerReqId
        nextServerReqId &+= 2
        return id
    }

    private func isStopped() -> Bool {
        lock.withLock { stopped }
    }

    private func acceptLoop() {
        while !isStopped() {
            let conn: UnixSocketStream
            do {
                conn = try listener.acceptVerified(timeoutMs: 100)
            } catch {
                continue
            }
            handleConnection(conn)
        }
    }

    private func handleConnection(_ conn: UnixSocketStream) {
        do {
            let first = try readEnvelope(from: conn)
            guard case .req(let id, "hello", let params) = first else {
                conn.close()
                return
            }
            let hello = try decodeFromJSONObject(HelloParams.self, from: params)
            let result = HelloResult(
                daemonVersion: "2.0.0",
                sessionId: "ses_1122334455667788",
                pingIntervalMs: 0,
                idleTimeoutMs: 45_000,
                clientId: "cli_\(hello.role.rawValue)_\(UUID().uuidString.prefix(6))",
                hubEpoch: 1
            )
            try writeEnvelope(.resOk(id: id, result: try encodeToJSONObject(result)), to: conn)

            switch hello.role {
            case .product:
                productConnLock.withLock {
                    self.productConn = conn
                }
                // Consume initial registration and state publishes on this loop while keeping conn open for forwarding.
                pumpInitialProductRegistration(conn)

            case .client:
                let boxed = SendableStreamBox(stream: conn)
                DispatchQueue.global(qos: .userInitiated).async { [weak self] in
                    defer { boxed.stream.close() }
                    self?.serveClientConnection(boxed.stream, instanceId: hello.client.instanceId)
                }
            }
        } catch {
            conn.close()
        }
    }

    private func pumpInitialProductRegistration(_ conn: UnixSocketStream) {
        productConnLock.withLock {
            // Expect service.register + 3 initial state.publish frames (status, permissions, screens).
            for _ in 0..<4 {
                guard let env = try? readEnvelope(from: conn) else { break }
                handleProductFrame(env, on: conn)
            }
            // Reply to the follow-up service.discover / auth.perm_report that Frame sends
            // before connectAndRegister returns, so the product socket is not left waiting.
            var extra = 0
            while extra < 8 {
                guard (try? conn.pollReadable(timeoutMs: 200)) == true else { break }
                guard let env = try? readEnvelope(from: conn) else { break }
                handleProductFrame(env, on: conn)
                extra += 1
            }
        }
    }

    private func handleProductFrame(_ env: WireEnvelope, on conn: UnixSocketStream) {
        switch env {
        case .req(let id, "service.register", let params):
            if let reg = try? decodeFromJSONObject(RegisterParams.self, from: params) {
                lock.withLock { _registeredManifest = reg.abilities }
                let res = RegisterResult(registered: true, serviceId: reg.serviceId, registryRev: 1)
                if let obj = try? encodeToJSONObject(res) {
                    try? writeEnvelope(.resOk(id: id, result: obj), to: conn)
                }
            }
        case .req(let id, "state.publish", let params):
            if let st = try? decodeFromJSONObject(StatePublishParams.self, from: params) {
                lock.withLock { _stateTable[st.key] = st }
                try? writeEnvelope(.resOk(id: id, result: ["ok": .bool(true)]), to: conn)
            }
        case .req(let id, "events.subscribe", let params):
            let topics = params["topics"]?.arrayValue?.compactMap(\.stringValue) ?? []
            try? writeEnvelope(.resOk(id: id, result: [
                "subscribed": .array(topics.map { .string($0) }),
                "hub_epoch": .uint(1),
                "seq": .uint(1),
            ]), to: conn)
        case .req(let id, "config.get", _):
            try? writeEnvelope(.resOk(id: id, result: [
                "config_rev": .uint(1),
                "config": .object([:]),
            ]), to: conn)
        case .notify("log.emit", _, _, let params):
            if let log = try? decodeFromJSONObject(LogEmitParams.self, from: params) {
                lock.withLock { _emittedLogs.append(log) }
            }
        case .req(let id, "service.discover", _):
            let online = lock.withLock { _authServiceOnline }
            let products: [ProductAbilitiesRecord] = online
                ? [ProductAbilitiesRecord(serviceId: "auth", version: "2.0.0", online: true, capabilities: ["commands"])]
                : []
            if let obj = try? encodeToJSONObject(ServiceDiscoverResult(products: products)) {
                try? writeEnvelope(.resOk(id: id, result: obj), to: conn)
            }
        case .req(let id, "service.call", let params):
            if let call = try? decodeFromJSONObject(ServiceCallParams.self, from: params),
               call.serviceId == "auth",
               call.action == "perm_report" {
                lock.withLock { _permReports.append(call.arguments) }
                try? writeEnvelope(.resOk(id: id, result: ["reported_count": .int(2)]), to: conn)
            } else {
                try? writeEnvelope(
                    .resErr(id: id, error: ErrorObject(code: .unavailable, message: "service unavailable on mock hub")),
                    to: conn
                )
            }
        default:
            break
        }
    }

    private func drainProductFrames() {
        productConnLock.withLock {
            guard let pConn = productConn else { return }
            while (try? pConn.pollReadable(timeoutMs: 0)) == true {
                if let pending = try? readEnvelope(from: pConn) {
                    handleProductFrame(pending, on: pConn)
                } else {
                    break
                }
            }
        }
    }

    private func serveClientConnection(_ clientConn: UnixSocketStream, instanceId: String) {
        while !isStopped() {
            let env: WireEnvelope
            do {
                env = try readEnvelope(from: clientConn)
            } catch {
                break
            }
            guard case .req(let clientReqId, "service.call", let params) = env else {
                continue
            }
            let injectedReject: ErrorObject? = lock.withLock {
                let err = _rejectNextClientError
                _rejectNextClientError = nil
                return err
            }
            if let injectedReject {
                try? writeEnvelope(.resErr(id: clientReqId, error: injectedReject), to: clientConn)
                continue
            }
            let shouldDrop: Bool = lock.withLock {
                let d = _dropNextClientCallWithoutReply
                _dropNextClientCallWithoutReply = false
                return d
            }
            if shouldDrop {
                // Simulate a timed-out call by leaving the client waiting until its socket timeout expires.
                usleep(400_000)
                continue
            }

            guard let call = try? decodeFromJSONObject(ServiceCallParams.self, from: params) else {
                try? writeEnvelope(
                    .resErr(id: clientReqId, error: ErrorObject(code: .invalidParams, message: "bad service.call")),
                    to: clientConn
                )
                continue
            }
            lock.withLock { _forwardedClientCalls.append((instanceId, call)) }

            let reply: WireEnvelope
            do {
                reply = try productConnLock.withLock {
                    guard let pConn = productConn else {
                        return .resErr(
                            id: clientReqId,
                            error: ErrorObject(code: .unavailable, message: "service 'frame' offline")
                        )
                    }
                    // Drain any opportunistic state.publish frames first.
                    while (try? pConn.pollReadable(timeoutMs: 0)) == true {
                        if let pending = try? readEnvelope(from: pConn) {
                            handleProductFrame(pending, on: pConn)
                        } else {
                            break
                        }
                    }
                    let fwdId = allocateServerReqId()
                    // Mirror real owod: push target service_id onto call_stack before forwarding.
                    var forwardedParams = params
                    var nextStack = call.callStack
                    nextStack.append(call.serviceId)
                    forwardedParams["call_stack"] = .array(nextStack.map { .string($0) })
                    try writeEnvelope(.req(id: fwdId, method: "service.call", params: forwardedParams), to: pConn)
                    let productReply = try readUntilResponse(id: fwdId, on: pConn)
                    switch productReply {
                    case .resOk(_, let result):
                        return .resOk(id: clientReqId, result: result)
                    case .resErr(_, let err):
                        return .resErr(id: clientReqId, error: err)
                    default:
                        return .resErr(id: clientReqId, error: ErrorObject(code: .internalError, message: "unexpected frame"))
                    }
                }
            } catch {
                reply = .resErr(id: clientReqId, error: ErrorObject(code: .unavailable, message: "\(error)"))
            }
            try? writeEnvelope(reply, to: clientConn)
        }
    }

    private func readUntilResponse(id expectedId: UInt64, on conn: UnixSocketStream) throws -> WireEnvelope {
        // Poll explicitly instead of relying on acceptVerified(timeoutMs: 100)'s SO_RCVTIMEO
        // so RPCs lasting >100ms (e.g. bounded capture timeouts on busy CI runners) don't false-timeout.
        let deadline = Date().addingTimeInterval(5.0)
        while !isStopped() {
            let remainingMs = deadline.timeIntervalSinceNow * 1_000.0
            guard remainingMs > 0 else {
                throw OwoCtlError.ioError(
                    context: "readUntilResponse",
                    code: ETIMEDOUT,
                    message: "product did not reply within timeout"
                )
            }
            let waitSlice = Int32(min(100.0, max(1.0, remainingMs)))
            guard try conn.pollReadable(timeoutMs: waitSlice) else {
                continue
            }
            let env = try readEnvelope(from: conn)
            switch env {
            case .resOk(let id, _) where id == expectedId,
                 .resErr(let id, _) where id == expectedId:
                return env
            default:
                handleProductFrame(env, on: conn)
            }
        }
        throw OwoCtlError.ioError(context: "readUntilResponse", code: ECONNRESET, message: "hub stopped")
    }

    private func readEnvelope(from conn: UnixSocketStream) throws -> WireEnvelope {
        let hdr = try conn.readExact(count: FRAME_HEADER_LEN)
        let bytes = Array(hdr)
        let headerWord = (UInt32(bytes[0]) << 24)
            | (UInt32(bytes[1]) << 16)
            | (UInt32(bytes[2]) << 8)
            | UInt32(bytes[3])
        let len = try WireCodec.validateJsonFrameHeader(headerWord)
        return try WireCodec.decodePayload(try conn.readExact(count: len))
    }

    private func writeEnvelope(_ env: WireEnvelope, to conn: UnixSocketStream) throws {
        try conn.writeAll(try WireCodec.encodeEnvelope(env))
    }
}
