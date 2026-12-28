import Foundation
import OwoCtlSwift

/// Origin of a unified macro input event.
public enum InputSource: String, Codable, Sendable, Equatable {
    /// Physical or virtual hardware key arriving over `owod` as `hw.input.key`.
    case hardwareKey = "hw.input.key"
    /// External USB HID keypad/keyboard event arriving via `IOHIDManager` (e.g. Wooting UwU).
    case hidKeypad = "hid_keypad"
    /// Host global hotkey intercepted via macOS `CGEventTap`.
    case globalHotkey = "cg_event_tap"
    /// In-process synthetic input delivered via `macros.inject` (`OwO-Workshop/owo-core#2`).
    case injected = "macros.inject"
}

/// Edge transition for a key press or release.
public enum KeyEventPhase: String, Codable, Sendable, Equatable {
    case down
    case up
}

/// Normalized input event converged across `hw.input.key`, `IOHIDManager`, `CGEventTap`, and `macros.inject`.
public struct UnifiedInputEvent: Sendable, Equatable {
    public let source: InputSource
    public let key: String
    public let modifiers: Set<String>
    public let phase: KeyEventPhase
    public let timestampMs: UInt64
    public let deviceVid: UInt16?
    public let devicePid: UInt16?
    public let deviceName: String?

    public init(
        source: InputSource,
        key: String,
        modifiers: Set<String> = [],
        phase: KeyEventPhase,
        timestampMs: UInt64,
        deviceVid: UInt16? = nil,
        devicePid: UInt16? = nil,
        deviceName: String? = nil
    ) {
        self.source = source
        self.key = key
        self.modifiers = modifiers
        self.phase = phase
        self.timestampMs = timestampMs
        self.deviceVid = deviceVid
        self.devicePid = devicePid
        self.deviceName = deviceName
    }
}

/// Per-key capability bitmask governing which gestures a key is permitted to trigger.
public struct KeyCapabilityMask: OptionSet, Sendable, Equatable, Hashable {
    public let rawValue: UInt8

    public init(rawValue: UInt8) {
        self.rawValue = rawValue
    }

    public static let none = KeyCapabilityMask([])
    public static let singleTap = KeyCapabilityMask(rawValue: 1 << 0)
    public static let doubleTap = KeyCapabilityMask(rawValue: 1 << 1)
    public static let hold = KeyCapabilityMask(rawValue: 1 << 2)
    public static let chord = KeyCapabilityMask(rawValue: 1 << 3)
    /// Emits immediately on key-down (`0 ms` lag) without waiting for chord/double-tap/hold windows.
    public static let immediateDown = KeyCapabilityMask(rawValue: 1 << 4)

    /// Standard full gesture set (`singleTap`, `doubleTap`, `hold`, `chord`).
    public static let allGestures: KeyCapabilityMask = [.singleTap, .doubleTap, .hold, .chord]
}

/// Resolved gesture emitted by `GestureEngine`.
public enum GestureKind: Sendable, Equatable, Hashable {
    case keyDown
    case singleTap
    case doubleTap
    case hold
    case chord(keys: [String])

    public var wireName: String {
        switch self {
        case .keyDown: return "key_down"
        case .singleTap: return "single_tap"
        case .doubleTap: return "double_tap"
        case .hold: return "hold"
        case .chord: return "chord"
        }
    }
}

/// Deterministic output from the gesture state machine.
public struct ResolvedGesture: Sendable, Equatable {
    public let key: String
    public let keys: [String]
    public let modifiers: Set<String>
    public let kind: GestureKind
    public let source: InputSource
    public let resolvedAtMs: UInt64
    /// Elapsed milliseconds between initiating key-down and gesture emission (`0` for `keyDown` layers).
    public let latencyMs: UInt64
    public let deviceVid: UInt16?
    public let devicePid: UInt16?
    public let deviceName: String?

    public init(
        key: String,
        keys: [String],
        modifiers: Set<String>,
        kind: GestureKind,
        source: InputSource,
        resolvedAtMs: UInt64,
        latencyMs: UInt64,
        deviceVid: UInt16? = nil,
        devicePid: UInt16? = nil,
        deviceName: String? = nil
    ) {
        self.key = key
        self.keys = keys
        self.modifiers = modifiers
        self.kind = kind
        self.source = source
        self.resolvedAtMs = resolvedAtMs
        self.latencyMs = latencyMs
        self.deviceVid = deviceVid
        self.devicePid = devicePid
        self.deviceName = deviceName
    }
}

/// Parser converting `owod` `event.emit` frames on topic `hw.input.key` into `UnifiedInputEvent`.
/// Always stamps `timestampMs` from the local monotonic `MacroClock` (`nowMs`) so external
/// Unix-epoch timestamps never corrupt monotonic TTL leases or hold timers.
/// Ignores any broker `chord` field; `GestureEngine` classifies from raw `key_id` + `pressed`.
public enum HwInputKeyParser {
    public static let topicName = "hw.input.key"

    public static func parse(
        _ event: EventEmitParams,
        nowMs: UInt64
    ) throws -> UnifiedInputEvent {
        guard event.topic == topicName else {
            throw OwoCtlError.invalidParams("expected topic '\(topicName)', got '\(event.topic)'")
        }
        let rawKey = event.payload["key_id"]?.stringValue ?? event.payload["key"]?.stringValue
        guard let key = rawKey, !key.isEmpty else {
            throw OwoCtlError.invalidParams("hw.input.key payload missing non-empty 'key_id'")
        }
        guard let pressed = event.payload["pressed"]?.boolValue else {
            throw OwoCtlError.invalidParams("hw.input.key payload missing boolean 'pressed'")
        }
        var modifiers = Set<String>()
        if let modArray = event.payload["modifiers"]?.arrayValue {
            for item in modArray {
                if let modStr = item.stringValue, !modStr.isEmpty {
                    modifiers.insert(modStr)
                }
            }
        }
        return UnifiedInputEvent(
            source: .hardwareKey,
            key: key,
            modifiers: modifiers,
            phase: pressed ? .down : .up,
            timestampMs: nowMs
        )
    }
}

/// Errors raised when initializing the macOS `CGEventTap` global hotkey adapter.
public enum GlobalHotkeyError: Error, Sendable, Equatable, CustomStringConvertible {
    case accessibilityPermissionDenied
    case eventTapCreationFailed

    public var description: String {
        switch self {
        case .accessibilityPermissionDenied:
            return "ACCESSIBILITY_DENIED: macOS Accessibility permission is required for CGEventTap (fail-closed)"
        case .eventTapCreationFailed:
            return "EVENT_TAP_FAILED: failed to create passive CGEventTap"
        }
    }
}

/// Normalized key + modifier chord eligible for selective swallowing in `CGEventTap`.
public struct GlobalShortcutMatch: Sendable, Equatable, Hashable {
    public let key: String
    public let modifiers: Set<String>

    public init(key: String, modifiers: Set<String> = []) {
        self.key = KeyCodeMap.normalizeKey(key)
        self.modifiers = Set(modifiers.map { $0.lowercased() })
    }
}

/// Injectable seam for macOS `CGEventTap` global hotkeys so headless tests require zero TCC permissions.
public protocol GlobalHotkeySource: AnyObject {
    func updateSwallowedShortcuts(_ shortcuts: Set<GlobalShortcutMatch>)
    func start(handler: @escaping @Sendable (UnifiedInputEvent) -> Void) throws
    func stop()
}

public extension GlobalHotkeySource {
    func updateSwallowedShortcuts(_ shortcuts: Set<GlobalShortcutMatch>) {}
}
