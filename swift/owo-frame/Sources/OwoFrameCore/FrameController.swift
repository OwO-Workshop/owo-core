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
public final class FrameController: @unchecked Sendable {
    public static let canonicalServiceId = "frame"
    public static let canonicalVersion = "2.0.0"
    private static let drainFinalizationGraceSeconds: TimeInterval = 2.0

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
    private var _inFlightCaptures: Int = 0
    private var _lastSnapZone: SnapZone?
    private var _snapCount: UInt64 = 0
    private var _onQuitRequested: (@Sendable () -> Void)?
    private var _onCloseWindowsRequested: (@Sendable () -> Void)?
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

    public var inFlightCaptureCount: Int {
        serialLock.withLock { _inFlightCaptures }
    }

    public var snapCount: UInt64 {
        serialLock.withLock { _snapCount }
    }

    public func setQuitHandler(_ handler: (@Sendable () -> Void)?) {
        serialLock.withLock { _onQuitRequested = handler }
    }

    public func setCloseWindowsHandler(_ handler: (@Sendable () -> Void)?) {
        serialLock.withLock { _onCloseWindowsRequested = handler }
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

    // MARK: - AbilityManifest v2

    /// Returns the validated `AbilityManifest` v2 for `service_id: "frame"`.
    public static func abilityManifest() -> AbilityManifest {
        let emptyInput: [String: JSONValue] = [
            "type": .string("object"),
            "additionalProperties": .bool(false),
            "properties": .object([:]),
        ]
        let rectSchema: [String: JSONValue] = [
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

        return AbilityManifest(
            commands: [
                CommandSpec(
                    name: "frame.status",
                    description: "Return read-only health, Accessibility trust, hotkey registration, and display count for OwO Frame.",
                    inputSchema: emptyInput,
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([
                            .string("service_id"),
                            .string("accessibility_trusted"),
                            .string("hotkeys_registered"),
                            .string("hotkey_conflict"),
                        ]),
                        "additionalProperties": .bool(true),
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
                        ]),
                    ],
                    riskTier: .readOnly,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "frame.screen_list",
                    description: "List connected macOS displays with frame and visible_frame in AX global top-left logical points.",
                    inputSchema: emptyInput,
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
                    idempotent: true
                ),
                CommandSpec(
                    name: "frame.window_list",
                    description: "List visible macOS application windows with optional screen_id, app, and on_screen_only filters.",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "screen_id": .object(["type": .string("integer"), "minimum": .int(0)]),
                            "app": .object(["type": .string("string"), "minLength": .int(1)]),
                            "on_screen_only": .object(["type": .string("boolean")]),
                        ]),
                    ],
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
                    idempotent: true
                ),
                CommandSpec(
                    name: "frame.snap",
                    description: "Idempotently snap the focused or specified window to left, right, top, bottom, or maximize.",
                    inputSchema: [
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
                    ],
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
                    idempotent: true
                ),
                CommandSpec(
                    name: "frame.window_set_bounds",
                    description: "Move and resize the focused or specified window to exact AX global logical point bounds.",
                    inputSchema: [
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
                    ],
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
                    idempotent: true
                ),
                CommandSpec(
                    name: "frame.screenshot",
                    description: "Lazily capture a screen, window, or region PNG to ~/.owo/global/captures/ with exact bounds_points and effective_scale metadata.",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "target": .object([
                                "type": .string("string"),
                                "enum": .array(ScreenshotTarget.allCases.map { .string($0.rawValue) }),
                            ]),
                            "screen_id": .object(["type": .string("integer"), "minimum": .int(1)]),
                            "window_id": .object(["type": .string("integer"), "minimum": .int(1)]),
                            "rect": .object(rectSchema),
                            "max_dim": .object(["type": .string("integer"), "minimum": .int(1)]),
                        ]),
                    ],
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
                    idempotent: false
                ),
                CommandSpec(
                    name: "frame.window_focus",
                    description: "Activate and raise a macOS window by window_id or app name/bundle identifier.",
                    inputSchema: [
                        "type": .string("object"),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "window_id": .object(["type": .string("integer"), "minimum": .int(1)]),
                            "app": .object(["type": .string("string"), "minLength": .int(1)]),
                        ]),
                    ],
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
                    idempotent: true
                ),
                CommandSpec(
                    name: "frame.click",
                    description: "Synthesize a mouse click at global AX logical points (requires Accessibility TCC and Allow Agent Input).",
                    inputSchema: [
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
                    ],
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
                    idempotent: false
                ),
                CommandSpec(
                    name: "frame.scroll",
                    description: "Synthesize a pixel scroll event at global AX logical points (requires Accessibility TCC and Allow Agent Input).",
                    inputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("x"), .string("y")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "x": .object(["type": .string("number")]),
                            "y": .object(["type": .string("number")]),
                            "dx": .object(["type": .string("integer")]),
                            "dy": .object(["type": .string("integer")]),
                        ]),
                    ],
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
                    idempotent: false
                ),
                CommandSpec(
                    name: "frame.set_agent_input",
                    description: "Arm or disarm the service-side Allow Agent Input safety gate for frame.click and frame.scroll.",
                    inputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("enabled")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "enabled": .object(["type": .string("boolean")]),
                        ]),
                    ],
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
                    idempotent: true
                ),
                CommandSpec(
                    name: "frame.request_permission",
                    description: "Request, open Settings for, or recheck macOS Accessibility or Screen Recording permissions.",
                    inputSchema: [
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
                            "status": .object(["type": .string("string")]),
                            "action_taken": .object(["type": .string("string")]),
                            "watching": .object(["type": .string("boolean")]),
                            "requires_restart": .object(["type": .string("boolean")]),
                            "settings_url": .object(["type": .string("string")]),
                        ]),
                    ],
                    riskTier: .privileged,
                    requiresApproval: false,
                    idempotent: false
                ),
                CommandSpec(
                    name: "lifecycle.quit",
                    description: "Gracefully terminate OwO Frame.",
                    inputSchema: emptyInput,
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("quitting")]),
                        "additionalProperties": .bool(false),
                        "properties": .object(["quitting": .object(["type": .string("boolean")])]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "lifecycle.close_windows",
                    description: "Close any auxiliary OwO Frame windows while keeping the menu-bar service alive.",
                    inputSchema: emptyInput,
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("closed")]),
                        "additionalProperties": .bool(false),
                        "properties": .object(["closed": .object(["type": .string("boolean")])]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "update.prepare",
                    description: "Verify OwO Frame is ready for an in-place OwO updater swap.",
                    inputSchema: emptyInput,
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("ready")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "ready": .object(["type": .string("boolean")]),
                            "service_id": .object(["type": .string("string")]),
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
                CommandSpec(
                    name: "update.drain",
                    description: "Drain OwO Frame in preparation for an update restart.",
                    inputSchema: emptyInput,
                    outputSchema: [
                        "type": .string("object"),
                        "required": .array([.string("drained")]),
                        "additionalProperties": .bool(false),
                        "properties": .object([
                            "drained": .object(["type": .string("boolean")]),
                            "service_id": .object(["type": .string("string")]),
                        ]),
                    ],
                    riskTier: .write,
                    requiresApproval: false,
                    idempotent: true
                ),
            ]
        )
    }

    // MARK: - Command Dispatch

    /// Handles a `service.call` routed to `service_id: "frame"` (accepting bare `action` or `frame.<action>`).
    public func handleServiceCall(
        action: String,
        arguments: [String: JSONValue]
    ) throws -> [String: JSONValue] {
        let normalized = action.contains(".") ? action : "\(Self.canonicalServiceId).\(action)"
        return try handleCommand(name: normalized, arguments: arguments)
    }

    /// Handles either a fully qualified command (`frame.*`, `lifecycle.*`, `update.*`) or bare `frame` action.
    public func handleCommand(
        name: String,
        arguments: [String: JSONValue]
    ) throws -> [String: JSONValue] {
        switch name {
        case "frame.status":
            try requireNoUnexpectedKeys(arguments, allowed: [], command: name)
            return statusPayload()

        case "frame.screen_list":
            try requireNoUnexpectedKeys(arguments, allowed: [], command: name)
            let screens = try windowBackend.screens()
            let encoded = try screens.map { try JSONValue.object(encodeToJSONObject($0)) }
            return ["screens": .array(encoded)]

        case "frame.window_list":
            try requireNoUnexpectedKeys(arguments, allowed: ["screen_id", "app", "on_screen_only"], command: name)
            let screenID = try optionalUInt32(arguments, key: "screen_id")
            let appFilter = try optionalNonEmptyString(arguments, key: "app")
            let onScreenOnly = try optionalBool(arguments, key: "on_screen_only") ?? true
            let windows = try windowBackend.windows(screenID: screenID, app: appFilter, onScreenOnly: onScreenOnly)
            let encoded = try windows.map { try JSONValue.object(encodeToJSONObject($0)) }
            return ["windows": .array(encoded)]

        case "frame.snap":
            return try handleSnap(arguments: arguments)

        case "frame.window_set_bounds":
            return try handleWindowSetBounds(arguments: arguments)

        case "frame.screenshot":
            return try handleScreenshot(arguments: arguments)

        case "frame.window_focus":
            return try handleWindowFocus(arguments: arguments)

        case "frame.click":
            return try handleClick(arguments: arguments)

        case "frame.scroll":
            return try handleScroll(arguments: arguments)

        case "frame.set_agent_input":
            return try handleSetAgentInput(arguments: arguments)

        case "frame.request_permission":
            return try handleRequestPermission(arguments: arguments)

        case "lifecycle.quit":
            try requireNoUnexpectedKeys(arguments, allowed: [], command: name)
            let quitHandler: (@Sendable () -> Void)? = serialLock.withLock {
                _isDraining = true
                return _onQuitRequested
            }
            _ = waitForInFlightCapturesToDrain()
            quitHandler?()
            notifyStateChanged()
            return ["quitting": .bool(true)]

        case "lifecycle.close_windows":
            try requireNoUnexpectedKeys(arguments, allowed: [], command: name)
            let closeHandler = serialLock.withLock { _onCloseWindowsRequested }
            closeHandler?()
            return ["closed": .bool(true)]

        case "update.prepare":
            try requireNoUnexpectedKeys(arguments, allowed: [], command: name)
            return [
                "ready": .bool(true),
                "service_id": .string(Self.canonicalServiceId),
            ]

        case "update.drain":
            try requireNoUnexpectedKeys(arguments, allowed: [], command: name)
            serialLock.withLock {
                _isDraining = true
            }
            let drained = waitForInFlightCapturesToDrain()
            notifyStateChanged()
            guard drained else {
                throw FrameError.captureTimeout(timeoutMs: captureTimeoutMs)
            }
            return [
                "drained": .bool(true),
                "service_id": .string(Self.canonicalServiceId),
            ]

        default:
            throw OwoCtlError.remoteError(ErrorObject(
                code: .methodNotFound,
                message: "Unknown command '\(name)' for service 'frame'"
            ))
        }
    }

    // MARK: - Mutating Operations (Serialized, Fail-Closed, 1 Effect Per Intent)

    private func handleSnap(arguments: [String: JSONValue]) throws -> [String: JSONValue] {
        try requireNoUnexpectedKeys(arguments, allowed: ["zone", "window_id", "screen_id"], command: "frame.snap")
        guard let zoneRaw = arguments["zone"]?.stringValue, let zone = SnapZone(rawValue: zoneRaw) else {
            throw FrameError.invalidArguments("frame.snap requires valid string 'zone' (left|right|top|bottom|maximize)")
        }
        let requestedWindowId = try optionalPositiveUInt32(arguments, key: "window_id")
        let requestedScreenId = try optionalPositiveUInt32(arguments, key: "screen_id")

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
            if let wid = requestedWindowId {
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
            if let sid = requestedScreenId {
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

    private func handleWindowSetBounds(arguments: [String: JSONValue]) throws -> [String: JSONValue] {
        try requireNoUnexpectedKeys(
            arguments,
            allowed: ["window_id", "x", "y", "width", "height"],
            command: "frame.window_set_bounds"
        )
        let requestedWindowId = try optionalPositiveUInt32(arguments, key: "window_id")
        let x = try requiredFiniteDouble(arguments, key: "x")
        let y = try requiredFiniteDouble(arguments, key: "y")
        let width = try requiredFiniteDouble(arguments, key: "width")
        let height = try requiredFiniteDouble(arguments, key: "height")
        guard width > 0, height > 0 else {
            throw FrameError.invalidArguments("frame.window_set_bounds requires width > 0 and height > 0")
        }
        let targetRect = ScreenRect(x: x, y: y, width: width, height: height)

        let reply: [String: JSONValue] = try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
            guard permissions.isAccessibilityTrusted() else {
                throw FrameError.accessibilityPermissionDenied
            }

            let targetWindow: WindowInfo
            if let wid = requestedWindowId {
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

    private func handleScreenshot(arguments: [String: JSONValue]) throws -> [String: JSONValue] {
        try requireNoUnexpectedKeys(
            arguments,
            allowed: ["target", "screen_id", "window_id", "rect", "max_dim"],
            command: "frame.screenshot"
        )
        let target: ScreenshotTarget
        if let rawTargetVal = arguments["target"], rawTargetVal != .null {
            guard let rawTarget = rawTargetVal.stringValue,
                  let parsed = ScreenshotTarget(rawValue: rawTarget)
            else {
                throw FrameError.invalidArguments("frame.screenshot 'target' must be one of screen|window|region")
            }
            target = parsed
        } else {
            target = .screen
        }

        let screenID = try optionalPositiveUInt32(arguments, key: "screen_id")
        let windowID = try optionalPositiveUInt32(arguments, key: "window_id")
        let rect = try optionalScreenRect(arguments, key: "rect")
        let maxDim = try optionalPositiveInt(arguments, key: "max_dim")

        switch target {
        case .screen:
            if windowID != nil {
                throw FrameError.invalidArguments("frame.screenshot target 'screen' does not accept 'window_id'")
            }
            if rect != nil {
                throw FrameError.invalidArguments("frame.screenshot target 'screen' does not accept 'rect'")
            }
        case .window:
            if rect != nil {
                throw FrameError.invalidArguments("frame.screenshot target 'window' does not accept 'rect'")
            }
        case .region:
            guard let rect, rect.isFiniteAndValid else {
                throw FrameError.invalidArguments("frame.screenshot target 'region' requires a valid positive 'rect'")
            }
            if windowID != nil {
                throw FrameError.invalidArguments("frame.screenshot target 'region' does not accept 'window_id'")
            }
        }

        if isDraining {
            throw FrameError.serviceDraining
        }

        // Strictly lazy Screen Recording TCC preflight.
        guard permissions.isScreenRecordingTrusted() else {
            _ = permissions.handleActionTimeMissingPermission(.screenRecording)
            notifyStateChanged()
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
        if target == .window, windowID == nil, permissions.isAccessibilityTrusted() {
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
                screenID: screenID,
                windowID: windowID,
                resolveFocusedWindowID: resolveFocusedWindowID,
                rect: rect,
                maxDimension: maxDim,
                outputDirectory: captureDirectory,
                clock: clock,
                timeoutMs: captureTimeoutMs
            )
            return try encodeToJSONObject(result)
        } catch let err as FrameError where err == .screenRecordingPermissionDenied {
            _ = permissions.handleActionTimeMissingPermission(.screenRecording)
            notifyStateChanged()
            throw err
        }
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

    private func handleWindowFocus(arguments: [String: JSONValue]) throws -> [String: JSONValue] {
        try requireNoUnexpectedKeys(arguments, allowed: ["window_id", "app"], command: "frame.window_focus")
        let windowID = try optionalPositiveUInt32(arguments, key: "window_id")
        let app = try optionalNonEmptyString(arguments, key: "app")
        guard windowID != nil || app != nil else {
            throw FrameError.invalidArguments("frame.window_focus requires at least one of 'window_id' or 'app'")
        }

        let focused: WindowInfo = try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
            guard permissions.isAccessibilityTrusted() else {
                throw FrameError.accessibilityPermissionDenied
            }
            return try windowBackend.focusWindow(windowID: windowID, app: app)
        }
        return [
            "window_id": .uint(UInt64(focused.windowId)),
            "app": .string(focused.app),
            "title": .string(focused.title),
            "window": .object(try encodeToJSONObject(focused)),
            "reversible": .bool(true),
        ]
    }

    private func handleClick(arguments: [String: JSONValue]) throws -> [String: JSONValue] {
        try requireNoUnexpectedKeys(
            arguments,
            allowed: ["x", "y", "button", "clicks", "modifiers", "restore_cursor"],
            command: "frame.click"
        )
        let x = try requiredFiniteDouble(arguments, key: "x")
        let y = try requiredFiniteDouble(arguments, key: "y")

        let button: MouseButton
        if let rawButtonVal = arguments["button"], rawButtonVal != .null {
            guard let rawButton = rawButtonVal.stringValue,
                  let parsed = MouseButton(rawValue: rawButton)
            else {
                throw FrameError.invalidArguments("frame.click 'button' must be one of left|right|middle")
            }
            button = parsed
        } else {
            button = .left
        }

        let clicks: Int
        if let rawClicksVal = arguments["clicks"], rawClicksVal != .null {
            let parsed = try requiredInt(rawClicksVal, key: "clicks")
            guard (1...3).contains(parsed) else {
                throw FrameError.invalidArguments("frame.click 'clicks' must be in 1...3")
            }
            clicks = parsed
        } else {
            clicks = 1
        }

        let modifiers: [InputModifier]
        if let rawModsVal = arguments["modifiers"], rawModsVal != .null {
            guard let arr = rawModsVal.arrayValue else {
                throw FrameError.invalidArguments("frame.click 'modifiers' must be an array of strings")
            }
            modifiers = try arr.map { elem in
                guard let str = elem.stringValue, let mod = InputModifier(rawValue: str) else {
                    throw FrameError.invalidArguments("frame.click modifier must be one of shift|control|option|command")
                }
                return mod
            }
        } else {
            modifiers = []
        }

        let restoreCursor = try optionalBool(arguments, key: "restore_cursor") ?? true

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
                x: x,
                y: y,
                button: button,
                clicks: clicks,
                modifiers: modifiers,
                restoreCursor: restoreCursor
            )
        }
        return try encodeToJSONObject(result)
    }

    private func handleScroll(arguments: [String: JSONValue]) throws -> [String: JSONValue] {
        try requireNoUnexpectedKeys(arguments, allowed: ["x", "y", "dx", "dy"], command: "frame.scroll")
        let x = try requiredFiniteDouble(arguments, key: "x")
        let y = try requiredFiniteDouble(arguments, key: "y")
        let dx: Int
        if let rawDx = arguments["dx"], rawDx != .null {
            dx = try requiredInt(rawDx, key: "dx")
        } else {
            dx = 0
        }
        let dy: Int
        if let rawDy = arguments["dy"], rawDy != .null {
            dy = try requiredInt(rawDy, key: "dy")
        } else {
            dy = 0
        }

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
            return try inputBackend.scroll(x: x, y: y, deltaX: dx, deltaY: dy)
        }
        return try encodeToJSONObject(result)
    }

    private func handleSetAgentInput(arguments: [String: JSONValue]) throws -> [String: JSONValue] {
        try requireNoUnexpectedKeys(arguments, allowed: ["enabled"], command: "frame.set_agent_input")
        guard let enabledVal = arguments["enabled"], let enabled = enabledVal.boolValue else {
            throw FrameError.invalidArguments("frame.set_agent_input requires boolean 'enabled'")
        }
        try serialLock.withLock {
            if _isDraining {
                throw FrameError.serviceDraining
            }
            _agentInputEnabled = enabled
        }
        notifyStateChanged()
        return [
            "agent_input_enabled": .bool(enabled),
            "reversible": .bool(true),
        ]
    }

    private func handleRequestPermission(arguments: [String: JSONValue]) throws -> [String: JSONValue] {
        try requireNoUnexpectedKeys(arguments, allowed: ["permission", "mode"], command: "frame.request_permission")
        guard let rawPerm = arguments["permission"]?.stringValue,
              let permission = FramePermissionId(rawValue: rawPerm)
        else {
            throw FrameError.invalidArguments("frame.request_permission requires 'permission' (accessibility|screen_recording)")
        }
        let mode: FramePermissionRequestMode
        if let rawModeVal = arguments["mode"], rawModeVal != .null {
            guard let rawMode = rawModeVal.stringValue,
                  let parsed = FramePermissionRequestMode(rawValue: rawMode)
            else {
                throw FrameError.invalidArguments("Unsupported mode (expected auto|prompt|open_settings|recheck)")
            }
            mode = parsed
        } else {
            mode = .auto
        }

        let result = permissions.requestPermission(permission: permission, mode: mode)
        notifyStateChanged()
        return try encodeToJSONObject(result)
    }

    // MARK: - StateTable Projections (strictly <= 4096 B each)

    public func statusPayload() -> [String: JSONValue] {
        let axTrusted = permissions.isAccessibilityTrusted()
        let srTrusted = permissions.isScreenRecordingTrusted()
        let screenCount = (try? windowBackend.screens().count) ?? 0
        let (hotkeysReg, conflict, agentInput, draining, lastZone, snaps) = serialLock.withLock {
            (_hotkeysRegistered, _hotkeyConflict, _agentInputEnabled, _isDraining, _lastSnapZone, _snapCount)
        }
        var payload: [String: JSONValue] = [
            "service_id": .string(Self.canonicalServiceId),
            "version": .string(Self.canonicalVersion),
            "accessibility_trusted": .bool(axTrusted),
            "screen_recording_trusted": .bool(srTrusted),
            "agent_input_enabled": .bool(agentInput),
            "hotkeys_registered": .bool(hotkeysReg),
            "hotkey_conflict": .bool(conflict),
            "draining": .bool(draining),
            "screen_count": .int(Int64(screenCount)),
            "snap_count": .uint(snaps),
        ]
        if let lastZone {
            payload["last_snap_zone"] = .string(lastZone.rawValue)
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

    // MARK: - Strict Argument Validation Helpers

    private func requireNoUnexpectedKeys(
        _ arguments: [String: JSONValue],
        allowed: Set<String>,
        command: String
    ) throws {
        for key in arguments.keys where !allowed.contains(key) {
            throw FrameError.invalidArguments("\(command) received unexpected argument '\(key)'")
        }
    }

    private func optionalUInt32(_ arguments: [String: JSONValue], key: String) throws -> UInt32? {
        guard let val = arguments[key], val != .null else { return nil }
        guard let raw = val.uintValue, let parsed = UInt32(exactly: raw) else {
            throw FrameError.invalidArguments("'\(key)' must be an unsigned 32-bit integer")
        }
        return parsed
    }

    private func optionalPositiveUInt32(_ arguments: [String: JSONValue], key: String) throws -> UInt32? {
        guard let val = try optionalUInt32(arguments, key: key) else { return nil }
        guard val > 0 else {
            throw FrameError.invalidArguments("'\(key)' must be >= 1")
        }
        return val
    }

    private func optionalNonEmptyString(_ arguments: [String: JSONValue], key: String) throws -> String? {
        guard let val = arguments[key], val != .null else { return nil }
        guard let str = val.stringValue, !str.isEmpty else {
            throw FrameError.invalidArguments("'\(key)' must be a non-empty string")
        }
        return str
    }

    private func optionalBool(_ arguments: [String: JSONValue], key: String) throws -> Bool? {
        guard let val = arguments[key], val != .null else { return nil }
        guard let b = val.boolValue else {
            throw FrameError.invalidArguments("'\(key)' must be a boolean")
        }
        return b
    }

    private func requiredInt(_ val: JSONValue, key: String) throws -> Int {
        switch val {
        case .int(let i):
            guard i >= Int64(Int.min), i <= Int64(Int.max) else {
                throw FrameError.invalidArguments("'\(key)' is out of integer range")
            }
            return Int(i)
        case .uint(let u):
            guard u <= UInt64(Int.max) else {
                throw FrameError.invalidArguments("'\(key)' is out of integer range")
            }
            return Int(u)
        default:
            throw FrameError.invalidArguments("'\(key)' must be an integer")
        }
    }

    private func optionalPositiveInt(_ arguments: [String: JSONValue], key: String) throws -> Int? {
        guard let val = arguments[key], val != .null else { return nil }
        let parsed: Int
        switch val {
        case .int(let i):
            guard i >= 1, i <= Int64(Int.max) else {
                throw FrameError.invalidArguments("'\(key)' must be an integer >= 1")
            }
            parsed = Int(i)
        case .uint(let u):
            guard u >= 1, u <= UInt64(Int.max) else {
                throw FrameError.invalidArguments("'\(key)' must be an integer >= 1")
            }
            parsed = Int(u)
        default:
            throw FrameError.invalidArguments("'\(key)' must be an integer >= 1")
        }
        return parsed
    }

    private func optionalScreenRect(_ arguments: [String: JSONValue], key: String) throws -> ScreenRect? {
        guard let val = arguments[key], val != .null else { return nil }
        guard let obj = val.objectValue else {
            throw FrameError.invalidArguments("'\(key)' must be an object with x, y, width, height")
        }
        try requireNoUnexpectedKeys(obj, allowed: ["x", "y", "width", "height"], command: key)
        let x = try requiredFiniteDouble(obj, key: "x")
        let y = try requiredFiniteDouble(obj, key: "y")
        let width = try requiredFiniteDouble(obj, key: "width")
        let height = try requiredFiniteDouble(obj, key: "height")
        let rect = ScreenRect(x: x, y: y, width: width, height: height)
        guard rect.isFiniteAndValid else {
            throw FrameError.invalidArguments("'\(key)' must have finite coordinates and positive width and height")
        }
        return rect
    }

    private func requiredFiniteDouble(_ arguments: [String: JSONValue], key: String) throws -> Double {
        guard let val = arguments[key] else {
            throw FrameError.invalidArguments("Missing required numeric argument '\(key)'")
        }
        let parsed: Double
        switch val {
        case .double(let d): parsed = d
        case .int(let i): parsed = Double(i)
        case .uint(let u): parsed = Double(u)
        default:
            throw FrameError.invalidArguments("'\(key)' must be a finite number")
        }
        guard parsed.isFinite else {
            throw FrameError.invalidArguments("'\(key)' must be finite")
        }
        return parsed
    }
}
