import AppKit
import ApplicationServices
import CoreGraphics
import Foundation
import OwoFrameCore

@_silgen_name("_AXUIElementGetWindow")
private func owoInputAXUIElementGetWindow(_ element: AXUIElement, _ windowID: UnsafeMutablePointer<CGWindowID>) -> AXError

/// Live macOS desktop input backend powered by `AXUIElement` focus/raise and `CGEvent` click/scroll.
/// Shares Accessibility TCC (zero extra permission) and fails closed if untrusted.
public final class LiveInputSynthesisBackend: FrameInputBackend, @unchecked Sendable {
    public static let axTimeoutSeconds: Float = 0.5
    private let windowBackend: any FrameWindowBackend

    public init(windowBackend: any FrameWindowBackend = AXWindowBackend()) {
        self.windowBackend = windowBackend
    }

    public func focusWindow(windowID: UInt32?, app: String?) throws -> WindowInfo {
        guard AXIsProcessTrusted() else {
            throw FrameError.accessibilityPermissionDenied
        }

        let candidates = try windowBackend.windows(screenID: nil, app: nil, onScreenOnly: false)
        let target: WindowInfo
        if let wid = windowID {
            guard let found = candidates.first(where: { $0.windowId == wid }) else {
                throw FrameError.windowNotFound(wid)
            }
            target = found
        } else if let appQuery = app {
            let needle = appQuery.lowercased()
            guard let found = candidates.first(where: { win in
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
            target = found
        } else {
            throw FrameError.invalidArguments("frame.window_focus requires either 'window_id' or 'app'")
        }

        let appElement = AXUIElementCreateApplication(target.pid)
        AXUIElementSetMessagingTimeout(appElement, Self.axTimeoutSeconds)

        var listRef: CFTypeRef?
        let listErr = AXUIElementCopyAttributeValue(appElement, kAXWindowsAttribute as CFString, &listRef)
        if listErr == .cannotComplete {
            throw FrameError.axTimeout("enumerate app windows for focus")
        }
        if listErr == .apiDisabled {
            throw FrameError.accessibilityPermissionDenied
        }

        let axWindows = (listRef as? [AXUIElement]) ?? []
        let targetAXWindow = axWindows.first { candidate in
            AXUIElementSetMessagingTimeout(candidate, Self.axTimeoutSeconds)
            var wid: CGWindowID = 0
            return owoInputAXUIElementGetWindow(candidate, &wid) == .success && wid == target.windowId
        }

        let activateApp: @MainActor () -> Void = {
            NSRunningApplication(processIdentifier: target.pid)?.activate()
        }
        if Thread.isMainThread {
            MainActor.assumeIsolated(activateApp)
        } else {
            DispatchQueue.main.sync {
                MainActor.assumeIsolated(activateApp)
            }
        }

        if let axWin = targetAXWindow {
            AXUIElementSetMessagingTimeout(axWin, Self.axTimeoutSeconds)
            _ = AXUIElementSetAttributeValue(axWin, kAXMainAttribute as CFString, kCFBooleanTrue)
            let raiseErr = AXUIElementPerformAction(axWin, kAXRaiseAction as CFString)
            if raiseErr == .cannotComplete {
                throw FrameError.axTimeout("AXRaise on window \(target.windowId)")
            }
            if raiseErr == .apiDisabled {
                throw FrameError.accessibilityPermissionDenied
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

    public func click(
        x: Double,
        y: Double,
        button: MouseButton,
        clicks: Int,
        modifiers: [InputModifier],
        restoreCursor: Bool
    ) throws -> InputActionResult {
        guard AXIsProcessTrusted() && CGPreflightPostEventAccess() else {
            throw FrameError.accessibilityPermissionDenied
        }
        guard x.isFinite && y.isFinite else {
            throw FrameError.invalidArguments("frame.click requires finite coordinates")
        }
        guard (1...3).contains(clicks) else {
            throw FrameError.invalidArguments("frame.click 'clicks' must be in 1...3")
        }
        guard let source = CGEventSource(stateID: .privateState) else {
            throw FrameError.inputOperationFailed("failed to create private CGEventSource")
        }

        let savedCursor = CGEvent(source: nil)?.location
        let point = CGPoint(x: x, y: y)
        let cgFlags = Self.eventFlags(for: modifiers)

        let (cgButton, downType, upType): (CGMouseButton, CGEventType, CGEventType) = switch button {
        case .left: (.left, .leftMouseDown, .leftMouseUp)
        case .right: (.right, .rightMouseDown, .rightMouseUp)
        case .middle: (.center, .otherMouseDown, .otherMouseUp)
        }

        guard let moveEvent = CGEvent(
            mouseEventSource: source,
            mouseType: .mouseMoved,
            mouseCursorPosition: point,
            mouseButton: cgButton
        ) else {
            throw FrameError.inputOperationFailed("failed to create mouseMoved CGEvent")
        }
        moveEvent.flags = cgFlags
        moveEvent.post(tap: .cghidEventTap)

        for clickState in 1...clicks {
            guard let down = CGEvent(
                mouseEventSource: source,
                mouseType: downType,
                mouseCursorPosition: point,
                mouseButton: cgButton
            ),
            let up = CGEvent(
                mouseEventSource: source,
                mouseType: upType,
                mouseCursorPosition: point,
                mouseButton: cgButton
            ) else {
                throw FrameError.inputOperationFailed("failed to create mouse click CGEvent")
            }
            down.setIntegerValueField(.mouseEventClickState, value: Int64(clickState))
            down.flags = cgFlags
            up.setIntegerValueField(.mouseEventClickState, value: Int64(clickState))
            up.flags = cgFlags

            down.post(tap: .cghidEventTap)
            up.post(tap: .cghidEventTap)
        }

        if restoreCursor, let savedCursor {
            CGWarpMouseCursorPosition(savedCursor)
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

    public func scroll(
        x: Double,
        y: Double,
        deltaX: Int,
        deltaY: Int
    ) throws -> InputActionResult {
        guard AXIsProcessTrusted() && CGPreflightPostEventAccess() else {
            throw FrameError.accessibilityPermissionDenied
        }
        guard x.isFinite && y.isFinite else {
            throw FrameError.invalidArguments("frame.scroll requires finite coordinates")
        }
        guard let source = CGEventSource(stateID: .privateState) else {
            throw FrameError.inputOperationFailed("failed to create private CGEventSource")
        }

        let point = CGPoint(x: x, y: y)
        guard let moveEvent = CGEvent(
            mouseEventSource: source,
            mouseType: .mouseMoved,
            mouseCursorPosition: point,
            mouseButton: .left
        ) else {
            throw FrameError.inputOperationFailed("failed to create mouseMoved CGEvent before scroll")
        }
        moveEvent.post(tap: .cghidEventTap)

        guard let scrollEvent = CGEvent(
            scrollWheelEvent2Source: source,
            units: .pixel,
            wheelCount: 2,
            wheel1: Int32(clamping: deltaY),
            wheel2: Int32(clamping: deltaX),
            wheel3: 0
        ) else {
            throw FrameError.inputOperationFailed("failed to create scrollWheel CGEvent")
        }
        scrollEvent.location = point
        scrollEvent.post(tap: .cghidEventTap)

        return InputActionResult(
            action: "scroll",
            x: x,
            y: y,
            dx: deltaX,
            dy: deltaY,
            reversible: false
        )
    }

    private static func eventFlags(for modifiers: [InputModifier]) -> CGEventFlags {
        var flags: CGEventFlags = []
        for modifier in modifiers {
            switch modifier {
            case .shift: flags.insert(.maskShift)
            case .control: flags.insert(.maskControl)
            case .option: flags.insert(.maskAlternate)
            case .command: flags.insert(.maskCommand)
            }
        }
        return flags
    }
}
