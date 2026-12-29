import Foundation
import OwoCtlSwift
import OwoKit

// MARK: - Strict Codable Command Input Protocol

/// Typed command input decoded strictly from `[String: JSONValue]` with zero unknown keys
/// and co-located JSON Schema metadata.
public protocol FrameCommandInput: Decodable, Sendable {
    static var allowedKeys: Set<String> { get }
    static var inputSchema: [String: JSONValue] { get }
    func validate(command: String) throws
}

public extension FrameCommandInput {
    func validate(command: String) throws {}
}

private struct AnyCodingKey: CodingKey {
    var stringValue: String
    var intValue: Int?

    init?(stringValue: String) {
        self.stringValue = stringValue
        self.intValue = nil
    }

    init?(intValue: Int) {
        self.stringValue = "\(intValue)"
        self.intValue = intValue
    }
}

/// Strictly decoded `ScreenRect` that rejects unknown nested keys and non-finite/non-positive dimensions.
public struct StrictScreenRectInput: Decodable, Sendable, Equatable {
    public let rect: ScreenRect

    private enum CodingKeys: String, CodingKey, CaseIterable {
        case x, y, width, height
    }

    public static let allowedKeys = Set(CodingKeys.allCases.map(\.rawValue))

    public static let schema: [String: JSONValue] = [
        "type": .string("object"),
        "required": .array([.string("x"), .string("y"), .string("width"), .string("height")]),
        "additionalProperties": .bool(false),
        "properties": .object([
            "x": .object(["type": .string("number")]),
            "y": .object(["type": .string("number")]),
            "width": .object(["type": .string("number"), "exclusiveMinimum": .int(0)]),
            "height": .object(["type": .string("number"), "exclusiveMinimum": .int(0)]),
        ]),
    ]

    public init(from decoder: Decoder) throws {
        let rawContainer = try decoder.container(keyedBy: AnyCodingKey.self)
        for key in rawContainer.allKeys where !Self.allowedKeys.contains(key.stringValue) {
            throw DecodingError.dataCorrupted(
                DecodingError.Context(
                    codingPath: decoder.codingPath + [key],
                    debugDescription: "unexpected argument '\(key.stringValue)'"
                )
            )
        }
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let x = try c.decode(Double.self, forKey: .x)
        let y = try c.decode(Double.self, forKey: .y)
        let width = try c.decode(Double.self, forKey: .width)
        let height = try c.decode(Double.self, forKey: .height)
        let decoded = ScreenRect(x: x, y: y, width: width, height: height)
        guard decoded.isFiniteAndValid else {
            throw DecodingError.dataCorrupted(
                DecodingError.Context(
                    codingPath: decoder.codingPath,
                    debugDescription: "rect must have finite coordinates and positive width and height"
                )
            )
        }
        self.rect = decoded
    }
}

/// Decodes `T` strictly from `[String: JSONValue]` using `OwoCtlSwift.decodeFromJSONObject`,
/// rejecting unexpected keys and normalizing all decoding failures to `FrameError.invalidArguments`.
public func decodeStrictCommandInput<T: FrameCommandInput>(
    _ type: T.Type,
    from arguments: [String: JSONValue],
    command: String
) throws -> T {
    for key in arguments.keys.sorted() where !T.allowedKeys.contains(key) {
        throw FrameError.invalidArguments("\(command) received unexpected argument '\(key)'")
    }
    let decoded: T
    do {
        decoded = try decodeFromJSONObject(T.self, from: arguments)
    } catch {
        throw FrameError.invalidArguments("\(command) received invalid arguments: \(error)")
    }
    try decoded.validate(command: command)
    return decoded
}

// MARK: - Typed Command Input Payloads

/// Empty input object (`{}`) for parameterless commands.
public struct EmptyCommandInput: FrameCommandInput, Equatable {
    public static let allowedKeys: Set<String> = []
    public static let inputSchema: [String: JSONValue] = [
        "type": .string("object"),
        "additionalProperties": .bool(false),
        "properties": .object([:]),
    ]
}

/// Typed input for `frame.window_list`.
public struct WindowListInput: FrameCommandInput, Equatable {
    public let screenId: UInt32?
    public let app: String?
    public let onScreenOnly: Bool?

    enum CodingKeys: String, CodingKey, CaseIterable {
        case screenId = "screen_id"
        case app
        case onScreenOnly = "on_screen_only"
    }

    public static let allowedKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public static let inputSchema: [String: JSONValue] = [
        "type": .string("object"),
        "additionalProperties": .bool(false),
        "properties": .object([
            "screen_id": .object(["type": .string("integer"), "minimum": .int(0)]),
            "app": .object(["type": .string("string"), "minLength": .int(1)]),
            "on_screen_only": .object(["type": .string("boolean")]),
        ]),
    ]

    public func validate(command: String) throws {
        if let app, app.isEmpty {
            throw FrameError.invalidArguments("\(command) 'app' must be a non-empty string")
        }
    }
}

/// Typed input for `frame.snap`.
public struct SnapInput: FrameCommandInput, Equatable {
    public let zone: SnapZone
    public let windowId: UInt32?
    public let screenId: UInt32?

    enum CodingKeys: String, CodingKey, CaseIterable {
        case zone
        case windowId = "window_id"
        case screenId = "screen_id"
    }

    public static let allowedKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public static let inputSchema: [String: JSONValue] = [
        "type": .string("object"),
        "required": .array([.string("zone")]),
        "additionalProperties": .bool(false),
        "properties": .object([
            "zone": .object([
                "type": .string("string"),
                "enum": .array(SnapZone.allCases.map { .string($0.rawValue) }),
            ]),
            "window_id": .object(["type": .string("integer"), "minimum": .int(1)]),
            "screen_id": .object(["type": .string("integer"), "minimum": .int(1)]),
        ]),
    ]

    public func validate(command: String) throws {
        if let windowId, windowId == 0 {
            throw FrameError.invalidArguments("\(command) 'window_id' must be >= 1")
        }
        if let screenId, screenId == 0 {
            throw FrameError.invalidArguments("\(command) 'screen_id' must be >= 1")
        }
    }
}

/// Typed input for `frame.window_set_bounds`.
public struct WindowSetBoundsInput: FrameCommandInput, Equatable {
    public let windowId: UInt32?
    public let x: Double
    public let y: Double
    public let width: Double
    public let height: Double

    enum CodingKeys: String, CodingKey, CaseIterable {
        case windowId = "window_id"
        case x, y, width, height
    }

    public static let allowedKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public static let inputSchema: [String: JSONValue] = [
        "type": .string("object"),
        "required": .array([.string("x"), .string("y"), .string("width"), .string("height")]),
        "additionalProperties": .bool(false),
        "properties": .object([
            "window_id": .object(["type": .string("integer"), "minimum": .int(1)]),
            "x": .object(["type": .string("number")]),
            "y": .object(["type": .string("number")]),
            "width": .object(["type": .string("number"), "exclusiveMinimum": .int(0)]),
            "height": .object(["type": .string("number"), "exclusiveMinimum": .int(0)]),
        ]),
    ]

    public var targetRect: ScreenRect {
        ScreenRect(x: x, y: y, width: width, height: height)
    }

    public func validate(command: String) throws {
        if let windowId, windowId == 0 {
            throw FrameError.invalidArguments("\(command) 'window_id' must be >= 1")
        }
        guard targetRect.isFiniteAndValid else {
            throw FrameError.invalidArguments("\(command) requires finite coordinates with width > 0 and height > 0")
        }
    }
}

/// Typed input for `frame.screenshot`.
public struct ScreenshotInput: FrameCommandInput, Equatable {
    public let target: ScreenshotTarget?
    public let screenId: UInt32?
    public let windowId: UInt32?
    public let rect: StrictScreenRectInput?
    public let maxDim: Int?
    public let outPath: String?

    enum CodingKeys: String, CodingKey, CaseIterable {
        case target
        case screenId = "screen_id"
        case windowId = "window_id"
        case rect
        case maxDim = "max_dim"
        case outPath = "out_path"
    }

    public static let allowedKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public static let inputSchema: [String: JSONValue] = [
        "type": .string("object"),
        "additionalProperties": .bool(false),
        "properties": .object([
            "target": .object([
                "type": .string("string"),
                "enum": .array(ScreenshotTarget.allCases.map { .string($0.rawValue) }),
            ]),
            "screen_id": .object(["type": .string("integer"), "minimum": .int(1)]),
            "window_id": .object(["type": .string("integer"), "minimum": .int(1)]),
            "rect": .object(StrictScreenRectInput.schema),
            "max_dim": .object(["type": .string("integer"), "minimum": .int(1)]),
            "out_path": .object([
                "type": .string("string"),
                "minLength": .int(2),
                "maxLength": .int(1024),
            ]),
        ]),
    ]

    public var effectiveTarget: ScreenshotTarget {
        target ?? .screen
    }

    public func validate(command: String) throws {
        if let screenId, screenId == 0 {
            throw FrameError.invalidArguments("\(command) 'screen_id' must be >= 1")
        }
        if let windowId, windowId == 0 {
            throw FrameError.invalidArguments("\(command) 'window_id' must be >= 1")
        }
        if let maxDim, maxDim < 1 {
            throw FrameError.invalidArguments("\(command) 'max_dim' must be >= 1")
        }
        if let outPath {
            do {
                _ = try CaptureStagingStore.validateOutPathSyntax(outPath)
            } catch {
                throw FrameError.invalidArguments("\(command) invalid 'out_path': \(error)")
            }
        }
        switch effectiveTarget {
        case .screen:
            if windowId != nil {
                throw FrameError.invalidArguments("\(command) target 'screen' does not accept 'window_id'")
            }
            if rect != nil {
                throw FrameError.invalidArguments("\(command) target 'screen' does not accept 'rect'")
            }
        case .window:
            if rect != nil {
                throw FrameError.invalidArguments("\(command) target 'window' does not accept 'rect'")
            }
        case .region:
            guard let rect, rect.rect.isFiniteAndValid else {
                throw FrameError.invalidArguments("\(command) target 'region' requires a valid positive 'rect'")
            }
            if windowId != nil {
                throw FrameError.invalidArguments("\(command) target 'region' does not accept 'window_id'")
            }
        }
    }
}

/// Typed input for `frame.window_focus`.
public struct WindowFocusInput: FrameCommandInput, Equatable {
    public let windowId: UInt32?
    public let app: String?

    enum CodingKeys: String, CodingKey, CaseIterable {
        case windowId = "window_id"
        case app
    }

    public static let allowedKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public static let inputSchema: [String: JSONValue] = [
        "type": .string("object"),
        "additionalProperties": .bool(false),
        "anyOf": .array([
            .object(["required": .array([.string("window_id")])]),
            .object(["required": .array([.string("app")])]),
        ]),
        "properties": .object([
            "window_id": .object(["type": .string("integer"), "minimum": .int(1)]),
            "app": .object(["type": .string("string"), "minLength": .int(1)]),
        ]),
    ]

    public func validate(command: String) throws {
        if let windowId, windowId == 0 {
            throw FrameError.invalidArguments("\(command) 'window_id' must be >= 1")
        }
        if let app, app.isEmpty {
            throw FrameError.invalidArguments("\(command) 'app' must be a non-empty string")
        }
        guard windowId != nil || app != nil else {
            throw FrameError.invalidArguments("\(command) requires at least one of 'window_id' or 'app'")
        }
    }
}

/// Typed input for `frame.click`.
public struct ClickInput: FrameCommandInput, Equatable {
    public let x: Double
    public let y: Double
    public let button: MouseButton?
    public let clicks: Int?
    public let modifiers: [InputModifier]?
    public let restoreCursor: Bool?

    enum CodingKeys: String, CodingKey, CaseIterable {
        case x, y, button, clicks, modifiers
        case restoreCursor = "restore_cursor"
    }

    public static let allowedKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public static let inputSchema: [String: JSONValue] = [
        "type": .string("object"),
        "required": .array([.string("x"), .string("y")]),
        "additionalProperties": .bool(false),
        "properties": .object([
            "x": .object(["type": .string("number")]),
            "y": .object(["type": .string("number")]),
            "button": .object([
                "type": .string("string"),
                "enum": .array(MouseButton.allCases.map { .string($0.rawValue) }),
            ]),
            "clicks": .object(["type": .string("integer"), "minimum": .int(1), "maximum": .int(3)]),
            "modifiers": .object([
                "type": .string("array"),
                "items": .object([
                    "type": .string("string"),
                    "enum": .array(InputModifier.allCases.map { .string($0.rawValue) }),
                ]),
            ]),
            "restore_cursor": .object(["type": .string("boolean")]),
        ]),
    ]

    public func validate(command: String) throws {
        guard x.isFinite, y.isFinite else {
            throw FrameError.invalidArguments("\(command) requires finite 'x' and 'y'")
        }
        if let clicks, !(1...3).contains(clicks) {
            throw FrameError.invalidArguments("\(command) 'clicks' must be in 1...3")
        }
    }
}

/// Typed input for `frame.scroll`.
public struct ScrollInput: FrameCommandInput, Equatable {
    public let x: Double
    public let y: Double
    public let dx: Int?
    public let dy: Int?

    enum CodingKeys: String, CodingKey, CaseIterable {
        case x, y, dx, dy
    }

    public static let allowedKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public static let inputSchema: [String: JSONValue] = [
        "type": .string("object"),
        "required": .array([.string("x"), .string("y")]),
        "additionalProperties": .bool(false),
        "properties": .object([
            "x": .object(["type": .string("number")]),
            "y": .object(["type": .string("number")]),
            "dx": .object(["type": .string("integer")]),
            "dy": .object(["type": .string("integer")]),
        ]),
    ]

    public func validate(command: String) throws {
        guard x.isFinite, y.isFinite else {
            throw FrameError.invalidArguments("\(command) requires finite 'x' and 'y'")
        }
    }
}

/// Typed input for `frame.set_agent_input`.
public struct SetAgentInputInput: FrameCommandInput, Equatable {
    public let enabled: Bool

    enum CodingKeys: String, CodingKey, CaseIterable {
        case enabled
    }

    public static let allowedKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public static let inputSchema: [String: JSONValue] = [
        "type": .string("object"),
        "required": .array([.string("enabled")]),
        "additionalProperties": .bool(false),
        "properties": .object([
            "enabled": .object(["type": .string("boolean")]),
        ]),
    ]
}

/// Typed input for `frame.request_permission`.
public struct RequestPermissionInput: FrameCommandInput, Equatable {
    public let permission: FramePermissionId
    public let mode: FramePermissionRequestMode?

    enum CodingKeys: String, CodingKey, CaseIterable {
        case permission
        case mode
    }

    public static let allowedKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public static let inputSchema: [String: JSONValue] = [
        "type": .string("object"),
        "required": .array([.string("permission")]),
        "additionalProperties": .bool(false),
        "properties": .object([
            "permission": .object([
                "type": .string("string"),
                "enum": .array(FramePermissionId.allCases.map { .string($0.rawValue) }),
            ]),
            "mode": .object([
                "type": .string("string"),
                "enum": .array(FramePermissionRequestMode.allCases.map { .string($0.rawValue) }),
            ]),
        ]),
    ]
}

/// Typed input for `update.drain` (default drains; `rollback: true` un-drains an aborted update).
public struct UpdateDrainInput: FrameCommandInput, Equatable {
    public let rollback: Bool?

    enum CodingKeys: String, CodingKey, CaseIterable {
        case rollback
    }

    public static let allowedKeys = Set(CodingKeys.allCases.map(\.rawValue))
    public static let inputSchema: [String: JSONValue] = [
        "type": .string("object"),
        "additionalProperties": .bool(false),
        "properties": .object([
            "rollback": .object(["type": .string("boolean")]),
        ]),
    ]
}

// MARK: - Co-located Command Descriptor & Single-Owner Registry

/// Drain policy declared alongside each command descriptor.
public enum FrameDrainPolicy: Sendable, Equatable {
    case allowWhileDraining
    case rejectWhileDraining
}

/// Permission/safety policy declared alongside each command descriptor.
public enum FramePermissionPolicy: Sendable, Equatable {
    case none
    case accessibility
    case screenRecordingLazy
    case accessibilityAndAgentInput
}

/// Single-owner descriptor co-locating `CommandSpec`, typed strict decoder, policy, and handler invocation.
public struct FrameCommandDescriptor: Sendable {
    public let spec: CommandSpec
    public let drainPolicy: FrameDrainPolicy
    public let permissionPolicy: FramePermissionPolicy
    let invoke: @Sendable (FrameController, [String: JSONValue]) throws -> [String: JSONValue]

    static func make<Input: FrameCommandInput>(
        name: String,
        description: String,
        inputType: Input.Type,
        outputSchema: [String: JSONValue],
        riskTier: RiskTier,
        requiresApproval: Bool,
        idempotent: Bool,
        drainPolicy: FrameDrainPolicy,
        permissionPolicy: FramePermissionPolicy,
        handler: @escaping @Sendable (FrameController, Input) throws -> [String: JSONValue]
    ) -> FrameCommandDescriptor {
        FrameCommandDescriptor(
            spec: CommandSpec(
                name: name,
                description: description,
                inputSchema: Input.inputSchema,
                outputSchema: outputSchema,
                riskTier: riskTier,
                requiresApproval: requiresApproval,
                idempotent: idempotent
            ),
            drainPolicy: drainPolicy,
            permissionPolicy: permissionPolicy,
            invoke: { controller, arguments in
                let decoded = try decodeStrictCommandInput(Input.self, from: arguments, command: name)
                return try handler(controller, decoded)
            }
        )
    }
}

/// Single authoritative registry for all 15 `OwO Frame` commands (`11 frame.*`, `2 lifecycle.*`, `2 update.*`).
public enum FrameCommandRegistry {
    private static let rectSchema = StrictScreenRectInput.schema

    public static let all: [FrameCommandDescriptor] = [
        FrameCommandDescriptor.make(
            name: "frame.status",
            description: "Return read-only health, Accessibility trust, hotkey registration, display count, and operation telemetry for OwO Frame.",
            inputType: EmptyCommandInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([
                    .string("service_id"),
                    .string("version"),
                    .string("accessibility_trusted"),
                    .string("screen_recording_trusted"),
                    .string("agent_input_enabled"),
                    .string("hotkeys_registered"),
                    .string("hotkey_conflict"),
                    .string("draining"),
                    .string("screen_count"),
                    .string("snap_count"),
                    .string("in_flight_operations"),
                    .string("error_count"),
                    .string("last_command_latency_us"),
                ]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "service_id": .object(["type": .string("string")]),
                    "version": .object(["type": .string("string")]),
                    "accessibility_trusted": .object(["type": .string("boolean")]),
                    "screen_recording_trusted": .object(["type": .string("boolean")]),
                    "agent_input_enabled": .object(["type": .string("boolean")]),
                    "hotkeys_registered": .object(["type": .string("boolean")]),
                    "hotkey_conflict": .object(["type": .string("boolean")]),
                    "draining": .object(["type": .string("boolean")]),
                    "screen_count": .object(["type": .string("integer"), "minimum": .int(0)]),
                    "snap_count": .object(["type": .string("integer"), "minimum": .int(0)]),
                    "last_snap_zone": .object([
                        "type": .string("string"),
                        "enum": .array(SnapZone.allCases.map { .string($0.rawValue) }),
                    ]),
                    "in_flight_operations": .object(["type": .string("integer"), "minimum": .int(0)]),
                    "error_count": .object(["type": .string("integer"), "minimum": .int(0)]),
                    "last_command_latency_us": .object(["type": .string("integer"), "minimum": .int(0)]),
                    "last_error": .object(["type": .string("string")]),
                    "last_error_op_id": .object(["type": .string("string")]),
                ]),
            ],
            riskTier: .readOnly,
            requiresApproval: false,
            idempotent: true,
            drainPolicy: .allowWhileDraining,
            permissionPolicy: .none
        ) { controller, _ in
            controller.statusPayload()
        },

        FrameCommandDescriptor.make(
            name: "frame.screen_list",
            description: "List connected macOS displays with frame and visible_frame in AX global top-left logical points.",
            inputType: EmptyCommandInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([.string("screens")]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "screens": .object(["type": .string("array")]),
                ]),
            ],
            riskTier: .readOnly,
            requiresApproval: false,
            idempotent: true,
            drainPolicy: .allowWhileDraining,
            permissionPolicy: .none
        ) { controller, _ in
            try controller.handleScreenList()
        },

        FrameCommandDescriptor.make(
            name: "frame.window_list",
            description: "List visible macOS application windows with optional screen_id, app, and on_screen_only filters (requires Accessibility TCC).",
            inputType: WindowListInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([.string("windows")]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "windows": .object(["type": .string("array")]),
                ]),
            ],
            riskTier: .readOnly,
            requiresApproval: false,
            idempotent: true,
            drainPolicy: .rejectWhileDraining,
            permissionPolicy: .accessibility
        ) { controller, input in
            try controller.handleWindowList(input)
        },

        FrameCommandDescriptor.make(
            name: "frame.snap",
            description: "Idempotently snap the focused or specified window to left, right, top, bottom, or maximize.",
            inputType: SnapInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([
                    .string("window_id"),
                    .string("screen_id"),
                    .string("zone"),
                    .string("requested"),
                    .string("bounds"),
                ]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "window_id": .object(["type": .string("integer")]),
                    "screen_id": .object(["type": .string("integer")]),
                    "zone": .object(["type": .string("string")]),
                    "requested": .object(rectSchema),
                    "bounds": .object(rectSchema),
                    "reversible": .object(["type": .string("boolean")]),
                ]),
            ],
            riskTier: .write,
            requiresApproval: false,
            idempotent: true,
            drainPolicy: .rejectWhileDraining,
            permissionPolicy: .accessibility
        ) { controller, input in
            try controller.handleSnap(input)
        },

        FrameCommandDescriptor.make(
            name: "frame.window_set_bounds",
            description: "Move and resize the focused or specified window to exact AX global logical point bounds.",
            inputType: WindowSetBoundsInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([.string("window_id"), .string("requested"), .string("bounds")]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "window_id": .object(["type": .string("integer")]),
                    "requested": .object(rectSchema),
                    "bounds": .object(rectSchema),
                    "reversible": .object(["type": .string("boolean")]),
                ]),
            ],
            riskTier: .write,
            requiresApproval: false,
            idempotent: true,
            drainPolicy: .rejectWhileDraining,
            permissionPolicy: .accessibility
        ) { controller, input in
            try controller.handleWindowSetBounds(input)
        },

        FrameCommandDescriptor.make(
            name: "frame.screenshot",
            description: "Lazily capture a screen, window, or region PNG to ~/.owo/global/captures/ with exact bounds_points and effective_scale metadata.",
            inputType: ScreenshotInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([
                    .string("path"),
                    .string("bounds_points"),
                    .string("image_width"),
                    .string("image_height"),
                    .string("backing_scale"),
                    .string("effective_scale_x"),
                    .string("effective_scale_y"),
                    .string("target"),
                ]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "path": .object(["type": .string("string")]),
                    "bounds_points": .object(rectSchema),
                    "image_width": .object(["type": .string("integer"), "minimum": .int(1)]),
                    "image_height": .object(["type": .string("integer"), "minimum": .int(1)]),
                    "backing_scale": .object(["type": .string("number")]),
                    "effective_scale_x": .object(["type": .string("number")]),
                    "effective_scale_y": .object(["type": .string("number")]),
                    "target": .object(["type": .string("string")]),
                    "screen_id": .object(["type": .string("integer")]),
                    "window_id": .object(["type": .string("integer")]),
                ]),
            ],
            riskTier: .readOnly,
            requiresApproval: false,
            idempotent: false,
            drainPolicy: .rejectWhileDraining,
            permissionPolicy: .screenRecordingLazy
        ) { controller, input in
            try controller.handleScreenshot(input)
        },

        FrameCommandDescriptor.make(
            name: "frame.window_focus",
            description: "Activate and raise a macOS window by window_id or app name/bundle identifier.",
            inputType: WindowFocusInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([.string("window_id"), .string("app"), .string("window"), .string("reversible")]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "window_id": .object(["type": .string("integer")]),
                    "app": .object(["type": .string("string")]),
                    "title": .object(["type": .string("string")]),
                    "window": .object(["type": .string("object")]),
                    "reversible": .object(["type": .string("boolean")]),
                ]),
            ],
            riskTier: .write,
            requiresApproval: false,
            idempotent: true,
            drainPolicy: .rejectWhileDraining,
            permissionPolicy: .accessibility
        ) { controller, input in
            try controller.handleWindowFocus(input)
        },

        FrameCommandDescriptor.make(
            name: "frame.click",
            description: "Synthesize a mouse click at global AX logical points (requires Accessibility TCC and Allow Agent Input).",
            inputType: ClickInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([
                    .string("action"),
                    .string("x"),
                    .string("y"),
                    .string("button"),
                    .string("clicks"),
                    .string("restore_cursor"),
                    .string("reversible"),
                ]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "action": .object(["type": .string("string")]),
                    "x": .object(["type": .string("number")]),
                    "y": .object(["type": .string("number")]),
                    "button": .object(["type": .string("string")]),
                    "clicks": .object(["type": .string("integer")]),
                    "modifiers": .object(["type": .string("array")]),
                    "restore_cursor": .object(["type": .string("boolean")]),
                    "reversible": .object(["type": .string("boolean")]),
                ]),
            ],
            riskTier: .privileged,
            requiresApproval: true,
            idempotent: false,
            drainPolicy: .rejectWhileDraining,
            permissionPolicy: .accessibilityAndAgentInput
        ) { controller, input in
            try controller.handleClick(input)
        },

        FrameCommandDescriptor.make(
            name: "frame.scroll",
            description: "Synthesize a pixel scroll event at global AX logical points (requires Accessibility TCC and Allow Agent Input).",
            inputType: ScrollInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([
                    .string("action"),
                    .string("x"),
                    .string("y"),
                    .string("dx"),
                    .string("dy"),
                    .string("reversible"),
                ]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "action": .object(["type": .string("string")]),
                    "x": .object(["type": .string("number")]),
                    "y": .object(["type": .string("number")]),
                    "dx": .object(["type": .string("integer")]),
                    "dy": .object(["type": .string("integer")]),
                    "reversible": .object(["type": .string("boolean")]),
                ]),
            ],
            riskTier: .privileged,
            requiresApproval: true,
            idempotent: false,
            drainPolicy: .rejectWhileDraining,
            permissionPolicy: .accessibilityAndAgentInput
        ) { controller, input in
            try controller.handleScroll(input)
        },

        FrameCommandDescriptor.make(
            name: "frame.set_agent_input",
            description: "Arm or disarm the service-side Allow Agent Input safety gate for frame.click and frame.scroll.",
            inputType: SetAgentInputInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([.string("agent_input_enabled"), .string("reversible")]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "agent_input_enabled": .object(["type": .string("boolean")]),
                    "reversible": .object(["type": .string("boolean")]),
                ]),
            ],
            riskTier: .privileged,
            requiresApproval: true,
            idempotent: true,
            drainPolicy: .rejectWhileDraining,
            permissionPolicy: .none
        ) { controller, input in
            try controller.handleSetAgentInput(input)
        },

        FrameCommandDescriptor.make(
            name: "frame.request_permission",
            description: "Request, open Settings for, or recheck macOS Accessibility or Screen Recording permissions.",
            inputType: RequestPermissionInput.self,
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
                    "status": .object(["type": .string("string")]),
                    "action_taken": .object(["type": .string("string")]),
                    "watching": .object(["type": .string("boolean")]),
                    "requires_restart": .object(["type": .string("boolean")]),
                    "settings_url": .object(["type": .string("string")]),
                ]),
            ],
            riskTier: .privileged,
            requiresApproval: false,
            idempotent: false,
            drainPolicy: .rejectWhileDraining,
            permissionPolicy: .none
        ) { controller, input in
            try controller.handleRequestPermission(input)
        },

        FrameCommandDescriptor.make(
            name: "lifecycle.quit",
            description: "Gracefully drain and terminate OwO Frame.",
            inputType: EmptyCommandInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([.string("quitting")]),
                "additionalProperties": .bool(false),
                "properties": .object(["quitting": .object(["type": .string("boolean")])]),
            ],
            riskTier: .write,
            requiresApproval: false,
            idempotent: true,
            drainPolicy: .allowWhileDraining,
            permissionPolicy: .none
        ) { controller, _ in
            controller.handleLifecycleQuit()
        },

        FrameCommandDescriptor.make(
            name: "lifecycle.close_windows",
            description: "Close any auxiliary OwO Frame windows while keeping the menu-bar service alive.",
            inputType: EmptyCommandInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([.string("closed")]),
                "additionalProperties": .bool(false),
                "properties": .object(["closed": .object(["type": .string("boolean")])]),
            ],
            riskTier: .write,
            requiresApproval: false,
            idempotent: true,
            drainPolicy: .allowWhileDraining,
            permissionPolicy: .none
        ) { controller, _ in
            controller.handleLifecycleCloseWindows()
        },

        FrameCommandDescriptor.make(
            name: "update.prepare",
            description: "Report whether OwO Frame is idle and ready for an in-place OwO updater swap.",
            inputType: EmptyCommandInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([
                    .string("ready"),
                    .string("service_id"),
                    .string("draining"),
                    .string("in_flight_operations"),
                ]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "ready": .object(["type": .string("boolean")]),
                    "service_id": .object(["type": .string("string")]),
                    "draining": .object(["type": .string("boolean")]),
                    "in_flight_operations": .object(["type": .string("integer"), "minimum": .int(0)]),
                ]),
            ],
            riskTier: .write,
            requiresApproval: false,
            idempotent: true,
            drainPolicy: .allowWhileDraining,
            permissionPolicy: .none
        ) { controller, _ in
            controller.handleUpdatePrepare()
        },

        FrameCommandDescriptor.make(
            name: "update.drain",
            description: "Drain OwO Frame (unregistering hotkeys and waiting for in-flight captures) or pass rollback=true to un-drain after an aborted update.",
            inputType: UpdateDrainInput.self,
            outputSchema: [
                "type": .string("object"),
                "required": .array([.string("drained"), .string("service_id")]),
                "additionalProperties": .bool(false),
                "properties": .object([
                    "drained": .object(["type": .string("boolean")]),
                    "service_id": .object(["type": .string("string")]),
                ]),
            ],
            riskTier: .write,
            requiresApproval: false,
            idempotent: true,
            drainPolicy: .allowWhileDraining,
            permissionPolicy: .none
        ) { controller, input in
            try controller.handleUpdateDrain(input)
        },
    ]

    public static let byName: [String: FrameCommandDescriptor] = Dictionary(
        uniqueKeysWithValues: all.map { ($0.spec.name, $0) }
    )

    public static func abilityManifest() -> AbilityManifest {
        AbilityManifest(commands: all.map(\.spec))
    }

    /// Maps a `service.call` bare action (or qualified name) to its canonical descriptor name.
    public static func canonicalCommandName(forServiceAction action: String) -> String {
        switch action {
        case "quit", "lifecycle.quit":
            return "lifecycle.quit"
        case "close_windows", "lifecycle.close_windows":
            return "lifecycle.close_windows"
        default:
            return action.contains(".") ? action : "\(FrameController.canonicalServiceId).\(action)"
        }
    }
}
