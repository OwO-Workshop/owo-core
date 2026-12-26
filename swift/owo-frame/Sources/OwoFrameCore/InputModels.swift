import Foundation

/// Mouse buttons supported by `frame.click`.
public enum MouseButton: String, Codable, Sendable, CaseIterable, Equatable, Hashable {
    case left
    case right
    case middle
}

/// Keyboard modifier flags supported by `frame.click`.
public enum InputModifier: String, Codable, Sendable, CaseIterable, Equatable, Hashable {
    case shift
    case control
    case option
    case command
}

/// Typed output payload returned by `frame.click` and `frame.scroll`.
public struct InputActionResult: Codable, Sendable, Equatable, Hashable {
    public let action: String
    public let x: Double
    public let y: Double
    public let button: String?
    public let clicks: Int?
    public let modifiers: [String]?
    public let restoreCursor: Bool?
    public let dx: Int?
    public let dy: Int?
    public let reversible: Bool

    enum CodingKeys: String, CodingKey {
        case action
        case x
        case y
        case button
        case clicks
        case modifiers
        case restoreCursor = "restore_cursor"
        case dx
        case dy
        case reversible
    }

    public init(
        action: String,
        x: Double,
        y: Double,
        button: String? = nil,
        clicks: Int? = nil,
        modifiers: [String]? = nil,
        restoreCursor: Bool? = nil,
        dx: Int? = nil,
        dy: Int? = nil,
        reversible: Bool = false
    ) {
        self.action = action
        self.x = x
        self.y = y
        self.button = button
        self.clicks = clicks
        self.modifiers = modifiers
        self.restoreCursor = restoreCursor
        self.dx = dx
        self.dy = dy
        self.reversible = reversible
    }
}

/// Injectable desktop input synthesis seam (mocked in tests; backed by AXUIElement + CGEvent in app).
public protocol FrameInputBackend: Sendable {
    func focusWindow(windowID: UInt32?, app: String?) throws -> WindowInfo
    func click(
        x: Double,
        y: Double,
        button: MouseButton,
        clicks: Int,
        modifiers: [InputModifier],
        restoreCursor: Bool
    ) throws -> InputActionResult
    func scroll(
        x: Double,
        y: Double,
        deltaX: Int,
        deltaY: Int
    ) throws -> InputActionResult
}
