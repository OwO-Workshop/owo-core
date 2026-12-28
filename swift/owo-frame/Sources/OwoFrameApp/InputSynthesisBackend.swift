import ApplicationServices
import CoreGraphics
import Foundation
import OwoFrameCore

/// Live macOS desktop input backend powered strictly by `CGEvent` click/scroll synthesis.
/// Shares Accessibility TCC (zero extra permission) and fails closed if untrusted.
public final class LiveInputSynthesisBackend: FrameInputBackend, @unchecked Sendable {
    public init() {}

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
