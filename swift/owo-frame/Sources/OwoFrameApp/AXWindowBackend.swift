import AppKit
import ApplicationServices
import CoreGraphics
import Foundation
import OwoFrameCore

@_silgen_name("_AXUIElementGetWindow")
private func owoAXUIElementGetWindow(_ element: AXUIElement, _ windowID: UnsafeMutablePointer<CGWindowID>) -> AXError

/// Live macOS Accessibility + Screen Recording TCC backend (strictly lazy Screen Recording).
public final class LiveFramePermissionBackend: FramePermissionBackend, @unchecked Sendable {
    public init() {}

    public func isAccessibilityTrusted() -> Bool {
        AXIsProcessTrusted()
    }

    @discardableResult
    public func requestAccessibilityPrompt() -> Bool {
        let options = ["AXTrustedCheckOptionPrompt": true] as CFDictionary
        return AXIsProcessTrustedWithOptions(options)
    }

    @discardableResult
    public func openAccessibilitySettings() -> Bool {
        openSystemSettingsURL(FramePermissionId.accessibility.settingsURL)
    }

    public func isScreenRecordingTrusted() -> Bool {
        CGPreflightScreenCaptureAccess()
    }

    @discardableResult
    public func requestScreenRecordingPrompt() -> Bool {
        CGRequestScreenCaptureAccess()
    }

    @discardableResult
    public func openScreenRecordingSettings() -> Bool {
        openSystemSettingsURL(FramePermissionId.screenRecording.settingsURL)
    }

    public func activateAppForPrompt() {
        let run: @MainActor () -> Void = {
            NSApp?.activate(ignoringOtherApps: true)
        }
        if Thread.isMainThread {
            MainActor.assumeIsolated(run)
        } else {
            DispatchQueue.main.sync {
                MainActor.assumeIsolated(run)
            }
        }
    }

    private func openSystemSettingsURL(_ rawURL: String) -> Bool {
        guard let url = URL(string: rawURL) else { return false }
        let run: @MainActor () -> Bool = {
            NSWorkspace.shared.open(url)
        }
        if Thread.isMainThread {
            return MainActor.assumeIsolated(run)
        }
        return DispatchQueue.main.sync {
            MainActor.assumeIsolated(run)
        }
    }
}

/// Watches macOS Accessibility trust live with 0% idle CPU once trusted:
/// - `DistributedNotificationCenter` `"com.apple.accessibility.api"` (immediate + 250 ms recheck)
/// - `NSApplication.didBecomeActiveNotification`
/// - Bounded 1 s timer while untrusted, cancelled immediately once trusted.
public final class AccessibilityTrustWatcher: @unchecked Sendable {
    public static let accessibilityNotificationName = Notification.Name("com.apple.accessibility.api")

    private final class DistributedTarget: NSObject, @unchecked Sendable {
        let onFire: @Sendable () -> Void
        init(onFire: @escaping @Sendable () -> Void) { self.onFire = onFire }
        @objc func handleNotification(_ note: Notification) { onFire() }
    }

    private let lock = NSLock()
    private let queue = DispatchQueue(label: "dev.owo.frame.ax-trust-watcher")
    private let isTrustedProvider: @Sendable () -> Bool
    private let onTrustChanged: @Sendable (Bool) -> Void
    private let pollIntervalSec: TimeInterval
    private let distributedCenter: NotificationCenter?
    private let appCenter: NotificationCenter?

    private var distributedTarget: DistributedTarget?
    private var distributedToken: NSObjectProtocol?
    private var appActiveToken: NSObjectProtocol?
    private var pollTimer: DispatchSourceTimer?
    private var lastTrusted: Bool?
    private var started = false
    private var stopped = false

    public init(
        isTrustedProvider: @escaping @Sendable () -> Bool,
        onTrustChanged: @escaping @Sendable (Bool) -> Void,
        pollIntervalSec: TimeInterval = 1.0,
        distributedCenter: NotificationCenter? = DistributedNotificationCenter.default(),
        appCenter: NotificationCenter? = NotificationCenter.default
    ) {
        self.isTrustedProvider = isTrustedProvider
        self.onTrustChanged = onTrustChanged
        self.pollIntervalSec = max(0.05, pollIntervalSec)
        self.distributedCenter = distributedCenter
        self.appCenter = appCenter
    }

    deinit {
        stop()
    }

    public var isPollingTimerActive: Bool {
        lock.withLock { pollTimer != nil }
    }

    public func start() {
        let shouldInstall: Bool = lock.withLock {
            guard !started, !stopped else { return false }
            started = true
            return true
        }
        guard shouldInstall else { return }
        installObservers()
        recheckNow()
    }

    public func stop() {
        let (target, distTok, appTok, timer): (DistributedTarget?, NSObjectProtocol?, NSObjectProtocol?, DispatchSourceTimer?) =
            lock.withLock {
                stopped = true
                let t = distributedTarget
                let d = distributedToken
                let a = appActiveToken
                let p = pollTimer
                distributedTarget = nil
                distributedToken = nil
                appActiveToken = nil
                pollTimer = nil
                return (t, d, a, p)
            }
        timer?.cancel()
        if let target {
            distributedCenter?.removeObserver(target)
        }
        if let distTok {
            distributedCenter?.removeObserver(distTok)
        }
        if let appTok {
            appCenter?.removeObserver(appTok)
        }
    }

    public func recheckNow() {
        let trusted = isTrustedProvider()
        let shouldNotify: Bool = lock.withLock {
            guard !stopped else { return false }
            if trusted {
                pollTimer?.cancel()
                pollTimer = nil
            } else {
                startPollingLocked()
            }
            let changed = lastTrusted != trusted
            lastTrusted = trusted
            return changed
        }
        if shouldNotify {
            onTrustChanged(trusted)
        }
    }

    private func installObservers() {
        let handleAXNote: @Sendable () -> Void = { [weak self] in
            self?.recheckNow()
            // macOS posts com.apple.accessibility.api slightly before AXIsProcessTrusted() flips.
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + .milliseconds(250)) { [weak self] in
                self?.recheckNow()
            }
        }
        lock.withLock {
            guard !stopped else { return }
            if let distCenter = distributedCenter as? DistributedNotificationCenter {
                let target = DistributedTarget(onFire: handleAXNote)
                distCenter.addObserver(
                    target,
                    selector: #selector(DistributedTarget.handleNotification(_:)),
                    name: Self.accessibilityNotificationName,
                    object: nil,
                    suspensionBehavior: .deliverImmediately
                )
                distributedTarget = target
            } else if let distCenter = distributedCenter {
                distributedToken = distCenter.addObserver(
                    forName: Self.accessibilityNotificationName,
                    object: nil,
                    queue: nil
                ) { _ in
                    handleAXNote()
                }
            }
            if let appCenter {
                appActiveToken = appCenter.addObserver(
                    forName: NSApplication.didBecomeActiveNotification,
                    object: nil,
                    queue: nil
                ) { [weak self] _ in
                    self?.recheckNow()
                }
            }
        }
    }

    private func startPollingLocked() {
        guard !stopped, pollTimer == nil else { return }
        let timer = DispatchSource.makeTimerSource(queue: queue)
        let intervalMs = Int(max(50, pollIntervalSec * 1_000.0))
        timer.schedule(
            deadline: .now() + .milliseconds(intervalMs),
            repeating: .milliseconds(intervalMs),
            leeway: .milliseconds(100)
        )
        timer.setEventHandler { [weak self] in
            self?.recheckNow()
        }
        pollTimer = timer
        timer.resume()
    }
}

/// Live macOS windowing backend powered by `NSScreen`, `CGWindowListCopyWindowInfo`, and `AXUIElement`.
public final class AXWindowBackend: FrameWindowBackend, @unchecked Sendable {
    public static let axTimeoutSeconds: Float = 0.5

    /// System processes whose windows must never be snapped.
    private static let ignoredBundleIDs: Set<String> = [
        "com.apple.dock",
        "com.apple.WindowManager",
        "com.apple.notificationcenterui",
        "com.apple.Spotlight",
        "com.apple.controlcenter",
        "com.apple.SystemUIServer",
    ]

    /// Chromium/Electron bundle IDs where `AXEnhancedUserInterface` causes slow or broken resize animations
    /// if restored to `true` after snapping (mirrors Rectangle behavior).
    private static let chromiumBundleIDs: Set<String> = [
        "com.google.Chrome",
        "com.google.Chrome.canary",
        "com.brave.Browser",
        "com.microsoft.edgemac",
        "org.chromium.Chromium",
        "company.thebrowser.Browser",
        "com.vivaldi.Vivaldi",
        "com.operasoftware.Opera",
    ]

    private static let disallowedRoles: Set<String> = [
        kAXSheetRole as String,
        kAXPopoverRole as String,
        "AXDrawer",
        "AXMenu",
        "AXScrollArea",
    ]

    private static let disallowedSubroles: Set<String> = [
        kAXSystemDialogSubrole as String,
        "AXSystemFloatingWindow",
        "AXUnknown",
    ]

    public init() {}

    public func screens() throws -> [DisplayInfo] {
        let capture: @MainActor () -> [DisplayInfo] = {
            let screens = NSScreen.screens
            guard let primaryHeight = screens.first?.frame.height else {
                return []
            }
            return screens.enumerated().map { idx, screen in
                let displayId = (screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value
                    ?? UInt32(idx + 1)
                let frameAppKit = ScreenRect(
                    x: Double(screen.frame.origin.x),
                    y: Double(screen.frame.origin.y),
                    width: Double(screen.frame.size.width),
                    height: Double(screen.frame.size.height)
                )
                let visibleAppKit = ScreenRect(
                    x: Double(screen.visibleFrame.origin.x),
                    y: Double(screen.visibleFrame.origin.y),
                    width: Double(screen.visibleFrame.size.width),
                    height: Double(screen.visibleFrame.size.height)
                )
                return DisplayInfo(
                    displayId: displayId,
                    name: screen.localizedName,
                    frame: FrameGeometry.appKitRectToAXRect(frameAppKit, primaryScreenHeight: Double(primaryHeight)),
                    visibleFrame: FrameGeometry.appKitRectToAXRect(visibleAppKit, primaryScreenHeight: Double(primaryHeight)),
                    scale: Double(screen.backingScaleFactor),
                    primary: idx == 0
                )
            }
        }
        if Thread.isMainThread {
            return MainActor.assumeIsolated(capture)
        }
        return DispatchQueue.main.sync {
            MainActor.assumeIsolated(capture)
        }
    }

    public func windows(screenID: UInt32?, app: String?, onScreenOnly: Bool) throws -> [WindowInfo] {
        let displays = try screens()
        let focusedId = focusedWindowIDBestEffort()

        var options: CGWindowListOption = [.excludeDesktopElements]
        if onScreenOnly {
            options.insert(.optionOnScreenOnly)
        }
        guard let rawList = CGWindowListCopyWindowInfo(options, kCGNullWindowID) as? [[String: Any]] else {
            return []
        }

        let appNeedle = app?.lowercased()
        var results: [WindowInfo] = []
        results.reserveCapacity(rawList.count)

        for entry in rawList {
            guard let layer = entry[kCGWindowLayer as String] as? Int, layer == 0 else {
                continue
            }
            guard let widNum = entry[kCGWindowNumber as String] as? NSNumber,
                  let pidNum = entry[kCGWindowOwnerPID as String] as? NSNumber,
                  let boundsDict = entry[kCGWindowBounds as String] as? [String: Any],
                  let cgRect = CGRect(dictionaryRepresentation: boundsDict as CFDictionary)
            else {
                continue
            }
            let pid = pidNum.int32Value
            let ownerName = (entry[kCGWindowOwnerName as String] as? String) ?? ""
            if let running = NSRunningApplication(processIdentifier: pid),
               let bundleId = running.bundleIdentifier,
               Self.ignoredBundleIDs.contains(bundleId)
            {
                continue
            }
            if let appNeedle, !ownerName.lowercased().contains(appNeedle) {
                continue
            }

            let bounds = ScreenRect(
                x: Double(cgRect.origin.x),
                y: Double(cgRect.origin.y),
                width: Double(cgRect.size.width),
                height: Double(cgRect.size.height)
            )
            guard bounds.width >= 1, bounds.height >= 1 else { continue }

            let display = FrameGeometry.displayContaining(rect: bounds, displays: displays)
            if let screenID, display?.displayId != screenID {
                continue
            }

            let wid = widNum.uint32Value
            let title = (entry[kCGWindowName as String] as? String) ?? ""
            results.append(WindowInfo(
                windowId: wid,
                pid: pid,
                app: ownerName,
                title: title,
                bounds: bounds,
                screenId: display?.displayId,
                focused: focusedId == wid,
                minSize: nil,
                resizable: true
            ))
        }
        return results
    }

    public func window(windowID: UInt32) throws -> WindowInfo? {
        guard AXIsProcessTrusted() else {
            throw FrameError.accessibilityPermissionDenied
        }
        guard let located = try locateAXWindow(windowID: windowID) else {
            return nil
        }
        configureTimeout(located.appElement)
        configureTimeout(located.windowElement)
        return try inspectWindowElement(
            located.windowElement,
            pid: located.pid,
            focused: located.isFocused,
            requireModifiable: false
        )
    }

    public func focusedWindow() throws -> WindowInfo? {
        guard AXIsProcessTrusted() else {
            throw FrameError.accessibilityPermissionDenied
        }
        let systemWide = AXUIElementCreateSystemWide()
        configureTimeout(systemWide)

        var focusedAppRef: CFTypeRef?
        let appErr = AXUIElementCopyAttributeValue(systemWide, kAXFocusedApplicationAttribute as CFString, &focusedAppRef)
        try checkAXError(appErr, context: "read focused application", allowNoValue: true)
        guard let focusedAppRef, CFGetTypeID(focusedAppRef) == AXUIElementGetTypeID() else {
            return nil
        }
        let appElement = unsafeDowncast(focusedAppRef, to: AXUIElement.self)
        configureTimeout(appElement)

        var pid: pid_t = 0
        AXUIElementGetPid(appElement, &pid)
        if let running = NSRunningApplication(processIdentifier: pid),
           let bundleId = running.bundleIdentifier,
           Self.ignoredBundleIDs.contains(bundleId)
        {
            throw FrameError.windowNotModifiable(reason: "system surface (\(bundleId)) cannot be snapped")
        }

        var focusedWinRef: CFTypeRef?
        let winErr = AXUIElementCopyAttributeValue(appElement, kAXFocusedWindowAttribute as CFString, &focusedWinRef)
        try checkAXError(winErr, context: "read focused window", allowNoValue: true)
        guard let focusedWinRef, CFGetTypeID(focusedWinRef) == AXUIElementGetTypeID() else {
            return nil
        }
        let windowElement = unsafeDowncast(focusedWinRef, to: AXUIElement.self)
        configureTimeout(windowElement)

        return try inspectWindowElement(windowElement, pid: pid, focused: true, requireModifiable: true)
    }

    public func focusWindow(windowID: UInt32?, app: String?) throws -> WindowInfo {
        guard AXIsProcessTrusted() else {
            throw FrameError.accessibilityPermissionDenied
        }

        if let wid = windowID {
            if let located = try locateAXWindow(windowID: wid) {
                activateApplication(pid: located.pid)
                try raiseAXWindow(located.windowElement, windowID: wid)
                return try inspectWindowElement(
                    located.windowElement,
                    pid: located.pid,
                    focused: true,
                    requireModifiable: false
                )
            }
            guard let fallback = try cgWindowInfo(windowID: wid) else {
                throw FrameError.windowNotFound(wid)
            }
            activateApplication(pid: fallback.pid)
            return WindowInfo(
                windowId: fallback.windowId,
                pid: fallback.pid,
                app: fallback.app,
                title: fallback.title,
                bounds: fallback.bounds,
                screenId: fallback.screenId,
                focused: true,
                minSize: fallback.minSize,
                resizable: fallback.resizable
            )
        }

        guard let appQuery = app else {
            throw FrameError.invalidArguments("frame.window_focus requires either 'window_id' or 'app'")
        }
        let needle = appQuery.lowercased()
        let candidates = try windows(screenID: nil, app: nil, onScreenOnly: false)
        guard let target = candidates.first(where: { win in
            if win.app.lowercased().contains(needle) { return true }
            if let bundle = NSRunningApplication(processIdentifier: win.pid)?.bundleIdentifier,
               bundle.lowercased().contains(needle)
            {
                return true
            }
            return false
        }) else {
            throw FrameError.appNotFound(appQuery)
        }

        let axTarget = try findAXWindowElement(pid: target.pid, windowID: target.windowId)
        activateApplication(pid: target.pid)
        if let axWin = axTarget?.windowElement {
            try raiseAXWindow(axWin, windowID: target.windowId)
            if let inspected = try? inspectWindowElement(axWin, pid: target.pid, focused: true, requireModifiable: false) {
                return inspected
            }
        }

        return WindowInfo(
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
    }

    public func applyBounds(
        windowID: UInt32,
        targetAXRect: ScreenRect,
        settleOrigin: (@Sendable (ScreenRect) -> ScreenPoint?)?
    ) throws -> ScreenRect {
        guard AXIsProcessTrusted() else {
            throw FrameError.accessibilityPermissionDenied
        }
        guard let located = try locateAXWindow(windowID: windowID) else {
            throw FrameError.windowNotFound(windowID)
        }
        let appElement = located.appElement
        let windowElement = located.windowElement
        configureTimeout(appElement)
        configureTimeout(windowElement)

        try validateWindowModifiable(windowElement, pid: located.pid)

        let shouldRestoreEUI = shouldTemporarilyDisableEnhancedUI(appElement: appElement, pid: located.pid)
        if shouldRestoreEUI.wasEnabled {
            _ = AXUIElementSetAttributeValue(appElement, "AXEnhancedUserInterface" as CFString, kCFBooleanFalse)
        }
        defer {
            if shouldRestoreEUI.wasEnabled && shouldRestoreEUI.shouldRestore {
                _ = AXUIElementSetAttributeValue(appElement, "AXEnhancedUserInterface" as CFString, kCFBooleanTrue)
            }
        }

        // 3-step AX move: size -> position -> size (prevents cross-monitor clamp failures on macOS).
        try writeSize(windowElement, width: targetAXRect.width, height: targetAXRect.height)
        try writePosition(windowElement, x: targetAXRect.x, y: targetAXRect.y)
        try writeSize(windowElement, width: targetAXRect.width, height: targetAXRect.height)

        var settled = try readBounds(windowElement)

        if let alignedOrigin = settleOrigin?(settled) {
            try writePosition(windowElement, x: alignedOrigin.x, y: alignedOrigin.y)
            settled = try readBounds(windowElement)
        }

        return settled
    }

    // MARK: - AX Element Helpers

    private func configureTimeout(_ element: AXUIElement) {
        AXUIElementSetMessagingTimeout(element, Self.axTimeoutSeconds)
    }

    private func checkAXError(_ err: AXError, context: String, allowNoValue: Bool = false) throws {
        switch err {
        case .success:
            return
        case .noValue where allowNoValue, .attributeUnsupported where allowNoValue:
            return
        case .cannotComplete:
            throw FrameError.axTimeout(context)
        case .apiDisabled:
            throw FrameError.accessibilityPermissionDenied
        default:
            throw FrameError.axOperationFailed("\(context) (AXError \(err.rawValue))")
        }
    }

    private func focusedWindowIDBestEffort() -> UInt32? {
        guard AXIsProcessTrusted() else { return nil }
        let systemWide = AXUIElementCreateSystemWide()
        configureTimeout(systemWide)
        var appRef: CFTypeRef?
        guard AXUIElementCopyAttributeValue(systemWide, kAXFocusedApplicationAttribute as CFString, &appRef) == .success,
              let appRef, CFGetTypeID(appRef) == AXUIElementGetTypeID()
        else { return nil }
        let appElement = unsafeDowncast(appRef, to: AXUIElement.self)
        configureTimeout(appElement)
        var winRef: CFTypeRef?
        guard AXUIElementCopyAttributeValue(appElement, kAXFocusedWindowAttribute as CFString, &winRef) == .success,
              let winRef, CFGetTypeID(winRef) == AXUIElementGetTypeID()
        else { return nil }
        let winElement = unsafeDowncast(winRef, to: AXUIElement.self)
        var wid: CGWindowID = 0
        guard owoAXUIElementGetWindow(winElement, &wid) == .success, wid > 0 else { return nil }
        return wid
    }

    private func cgWindowEntry(windowID: UInt32) -> [String: Any]? {
        guard windowID > 0,
              let rawList = CGWindowListCopyWindowInfo(.optionIncludingWindow, windowID) as? [[String: Any]],
              let entry = rawList.first(where: { ($0[kCGWindowNumber as String] as? NSNumber)?.uint32Value == windowID })
        else {
            return nil
        }
        return entry
    }

    private func cgWindowInfo(windowID: UInt32) throws -> WindowInfo? {
        guard let entry = cgWindowEntry(windowID: windowID),
              let layer = entry[kCGWindowLayer as String] as? Int, layer == 0,
              let pidNum = entry[kCGWindowOwnerPID as String] as? NSNumber,
              let boundsDict = entry[kCGWindowBounds as String] as? [String: Any],
              let cgRect = CGRect(dictionaryRepresentation: boundsDict as CFDictionary)
        else {
            return nil
        }
        let pid = pidNum.int32Value
        if let running = NSRunningApplication(processIdentifier: pid),
           let bundleId = running.bundleIdentifier,
           Self.ignoredBundleIDs.contains(bundleId)
        {
            return nil
        }
        let bounds = ScreenRect(
            x: Double(cgRect.origin.x),
            y: Double(cgRect.origin.y),
            width: Double(cgRect.size.width),
            height: Double(cgRect.size.height)
        )
        guard bounds.width >= 1, bounds.height >= 1 else { return nil }
        let displays = try screens()
        let display = FrameGeometry.displayContaining(rect: bounds, displays: displays)
        let ownerName = (entry[kCGWindowOwnerName as String] as? String) ?? ""
        let title = (entry[kCGWindowName as String] as? String) ?? ""
        return WindowInfo(
            windowId: windowID,
            pid: pid,
            app: ownerName,
            title: title,
            bounds: bounds,
            screenId: display?.displayId,
            focused: focusedWindowIDBestEffort() == windowID,
            minSize: nil,
            resizable: true
        )
    }

    private func findAXWindowElement(
        pid: pid_t,
        windowID: UInt32
    ) throws -> (appElement: AXUIElement, windowElement: AXUIElement)? {
        let appElement = AXUIElementCreateApplication(pid)
        configureTimeout(appElement)
        var listRef: CFTypeRef?
        let err = AXUIElementCopyAttributeValue(appElement, kAXWindowsAttribute as CFString, &listRef)
        try checkAXError(err, context: "enumerate app windows", allowNoValue: true)
        guard let axWindows = listRef as? [AXUIElement] else {
            return nil
        }
        for candidate in axWindows {
            configureTimeout(candidate)
            var wid: CGWindowID = 0
            if owoAXUIElementGetWindow(candidate, &wid) == .success, wid == windowID {
                return (appElement, candidate)
            }
        }
        return nil
    }

    private func activateApplication(pid: pid_t) {
        let activateApp: @MainActor () -> Void = {
            NSRunningApplication(processIdentifier: pid)?.activate()
        }
        if Thread.isMainThread {
            MainActor.assumeIsolated(activateApp)
        } else {
            DispatchQueue.main.sync {
                MainActor.assumeIsolated(activateApp)
            }
        }
    }

    private func raiseAXWindow(_ windowElement: AXUIElement, windowID: UInt32) throws {
        configureTimeout(windowElement)
        _ = AXUIElementSetAttributeValue(windowElement, kAXMainAttribute as CFString, kCFBooleanTrue)
        let raiseErr = AXUIElementPerformAction(windowElement, kAXRaiseAction as CFString)
        if raiseErr == .cannotComplete {
            throw FrameError.axTimeout("AXRaise on window \(windowID)")
        }
        if raiseErr == .apiDisabled {
            throw FrameError.accessibilityPermissionDenied
        }
    }

    private func locateAXWindow(
        windowID: UInt32
    ) throws -> (pid: pid_t, appElement: AXUIElement, windowElement: AXUIElement, isFocused: Bool)? {
        // Fast path: check focused window first.
        let systemWide = AXUIElementCreateSystemWide()
        configureTimeout(systemWide)
        var focusedAppRef: CFTypeRef?
        if AXUIElementCopyAttributeValue(systemWide, kAXFocusedApplicationAttribute as CFString, &focusedAppRef) == .success,
           let focusedAppRef, CFGetTypeID(focusedAppRef) == AXUIElementGetTypeID()
        {
            let appElement = unsafeDowncast(focusedAppRef, to: AXUIElement.self)
            configureTimeout(appElement)
            var pid: pid_t = 0
            AXUIElementGetPid(appElement, &pid)
            var focusedWinRef: CFTypeRef?
            if AXUIElementCopyAttributeValue(appElement, kAXFocusedWindowAttribute as CFString, &focusedWinRef) == .success,
               let focusedWinRef, CFGetTypeID(focusedWinRef) == AXUIElementGetTypeID()
            {
                let winElement = unsafeDowncast(focusedWinRef, to: AXUIElement.self)
                var wid: CGWindowID = 0
                if owoAXUIElementGetWindow(winElement, &wid) == .success, wid == windowID {
                    return (pid, appElement, winElement, true)
                }
            }
        }

        // Targeted single-window PID lookup via CGWindowListCopyWindowInfo(.optionIncludingWindow, windowID).
        guard let entry = cgWindowEntry(windowID: windowID),
              let pidNum = entry[kCGWindowOwnerPID as String] as? NSNumber
        else {
            return nil
        }
        let pid = pidNum.int32Value
        guard let located = try findAXWindowElement(pid: pid, windowID: windowID) else {
            return nil
        }
        return (pid, located.appElement, located.windowElement, false)
    }

    private func inspectWindowElement(
        _ windowElement: AXUIElement,
        pid: pid_t,
        focused: Bool,
        requireModifiable: Bool
    ) throws -> WindowInfo {
        if requireModifiable {
            try validateWindowModifiable(windowElement, pid: pid)
        }
        var wid: CGWindowID = 0
        let widErr = owoAXUIElementGetWindow(windowElement, &wid)
        if widErr != .success || wid == 0 {
            throw FrameError.axOperationFailed("unable to resolve CGWindowID for window")
        }

        let bounds = try readBounds(windowElement)
        let title = copyStringAttribute(windowElement, attribute: kAXTitleAttribute as String) ?? ""
        let appName = NSRunningApplication(processIdentifier: pid)?.localizedName ?? ""
        let displays = try screens()
        let display = FrameGeometry.displayContaining(rect: bounds, displays: displays)
        let minSize = readMinSize(windowElement)
        let resizable = isAttributeSettable(windowElement, attribute: kAXSizeAttribute as String)
            && isAttributeSettable(windowElement, attribute: kAXPositionAttribute as String)

        return WindowInfo(
            windowId: wid,
            pid: pid,
            app: appName,
            title: title,
            bounds: bounds,
            screenId: display?.displayId,
            focused: focused,
            minSize: minSize,
            resizable: resizable
        )
    }

    private func validateWindowModifiable(_ windowElement: AXUIElement, pid: pid_t) throws {
        if let running = NSRunningApplication(processIdentifier: pid),
           let bundleId = running.bundleIdentifier,
           Self.ignoredBundleIDs.contains(bundleId)
        {
            throw FrameError.windowNotModifiable(reason: "ignored system app '\(bundleId)'")
        }

        if copyBoolAttribute(windowElement, attribute: "AXFullScreen") == true {
            throw FrameError.windowNotModifiable(reason: "window is in fullscreen mode")
        }
        if copyBoolAttribute(windowElement, attribute: kAXMinimizedAttribute as String) == true {
            throw FrameError.windowNotModifiable(reason: "window is minimized")
        }
        if let role = copyStringAttribute(windowElement, attribute: kAXRoleAttribute as String),
           Self.disallowedRoles.contains(role)
        {
            throw FrameError.windowNotModifiable(reason: "unsupported AX role '\(role)'")
        }
        if let subrole = copyStringAttribute(windowElement, attribute: kAXSubroleAttribute as String),
           Self.disallowedSubroles.contains(subrole)
        {
            throw FrameError.windowNotModifiable(reason: "unsupported AX subrole '\(subrole)'")
        }
        guard isAttributeSettable(windowElement, attribute: kAXPositionAttribute as String),
              isAttributeSettable(windowElement, attribute: kAXSizeAttribute as String)
        else {
            throw FrameError.windowNotModifiable(reason: "window position or size is not settable")
        }
    }

    private func shouldTemporarilyDisableEnhancedUI(
        appElement: AXUIElement,
        pid: pid_t
    ) -> (wasEnabled: Bool, shouldRestore: Bool) {
        let assistiveTechActive: Bool = {
            let check: @MainActor () -> Bool = {
                NSWorkspace.shared.isVoiceOverEnabled || NSWorkspace.shared.isSwitchControlEnabled
            }
            if Thread.isMainThread {
                return MainActor.assumeIsolated(check)
            }
            return DispatchQueue.main.sync {
                MainActor.assumeIsolated(check)
            }
        }()
        if assistiveTechActive {
            return (false, false)
        }
        guard copyBoolAttribute(appElement, attribute: "AXEnhancedUserInterface") == true else {
            return (false, false)
        }
        let bundleId = NSRunningApplication(processIdentifier: pid)?.bundleIdentifier ?? ""
        let isChromium = Self.chromiumBundleIDs.contains(bundleId) || bundleId.hasPrefix("com.electron.")
        return (wasEnabled: true, shouldRestore: !isChromium)
    }

    private func readBounds(_ windowElement: AXUIElement) throws -> ScreenRect {
        var posRef: CFTypeRef?
        let posErr = AXUIElementCopyAttributeValue(windowElement, kAXPositionAttribute as CFString, &posRef)
        try checkAXError(posErr, context: "read AXPosition")

        var sizeRef: CFTypeRef?
        let sizeErr = AXUIElementCopyAttributeValue(windowElement, kAXSizeAttribute as CFString, &sizeRef)
        try checkAXError(sizeErr, context: "read AXSize")

        var point = CGPoint.zero
        var size = CGSize.zero
        guard let posRef, CFGetTypeID(posRef) == AXValueGetTypeID(),
              AXValueGetValue(unsafeDowncast(posRef, to: AXValue.self), .cgPoint, &point),
              let sizeRef, CFGetTypeID(sizeRef) == AXValueGetTypeID(),
              AXValueGetValue(unsafeDowncast(sizeRef, to: AXValue.self), .cgSize, &size)
        else {
            throw FrameError.axOperationFailed("failed to unpack AXPosition/AXSize")
        }
        return ScreenRect(
            x: Double(point.x),
            y: Double(point.y),
            width: Double(size.width),
            height: Double(size.height)
        )
    }

    private func readMinSize(_ windowElement: AXUIElement) -> ScreenSize? {
        var ref: CFTypeRef?
        guard AXUIElementCopyAttributeValue(windowElement, "AXMinSize" as CFString, &ref) == .success,
              let ref, CFGetTypeID(ref) == AXValueGetTypeID()
        else {
            return nil
        }
        var size = CGSize.zero
        guard AXValueGetValue(unsafeDowncast(ref, to: AXValue.self), .cgSize, &size),
              size.width > 0, size.height > 0
        else {
            return nil
        }
        return ScreenSize(width: Double(size.width), height: Double(size.height))
    }

    private func writePosition(_ windowElement: AXUIElement, x: Double, y: Double) throws {
        var point = CGPoint(x: x, y: y)
        guard let value = AXValueCreate(.cgPoint, &point) else {
            throw FrameError.axOperationFailed("failed to create AXValue for CGPoint")
        }
        let err = AXUIElementSetAttributeValue(windowElement, kAXPositionAttribute as CFString, value)
        try checkAXError(err, context: "write AXPosition")
    }

    private func writeSize(_ windowElement: AXUIElement, width: Double, height: Double) throws {
        var size = CGSize(width: width, height: height)
        guard let value = AXValueCreate(.cgSize, &size) else {
            throw FrameError.axOperationFailed("failed to create AXValue for CGSize")
        }
        let err = AXUIElementSetAttributeValue(windowElement, kAXSizeAttribute as CFString, value)
        try checkAXError(err, context: "write AXSize")
    }

    private func isAttributeSettable(_ element: AXUIElement, attribute: String) -> Bool {
        var settable = DarwinBoolean(false)
        let err = AXUIElementIsAttributeSettable(element, attribute as CFString, &settable)
        return err == .success && settable.boolValue
    }

    private func copyStringAttribute(_ element: AXUIElement, attribute: String) -> String? {
        var ref: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, attribute as CFString, &ref) == .success else {
            return nil
        }
        return ref as? String
    }

    private func copyBoolAttribute(_ element: AXUIElement, attribute: String) -> Bool? {
        var ref: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, attribute as CFString, &ref) == .success else {
            return nil
        }
        return (ref as? NSNumber)?.boolValue
    }
}
