import Foundation
import OwoCtlSwift

/// Scope distinguishing device-specific USB HID keypad bindings from host-wide global shortcuts.
public enum KeybindScope: String, Codable, Sendable, Equatable, Hashable {
    case device
    case global
}

/// Alias unifying `MacroGesture` with `GestureKind` across bindings, vault JSON, and RPCs.
public typealias MacroGesture = GestureKind

extension GestureKind: Codable {
    private enum CodingKeys: String, CodingKey {
        case kind
        case keys
    }

    public init(from decoder: Decoder) throws {
        if let single = try? decoder.singleValueContainer(),
            let raw = try? single.decode(String.self)
        {
            switch raw {
            case "key_down": self = .keyDown
            case "single_tap": self = .singleTap
            case "double_tap": self = .doubleTap
            case "hold": self = .hold
            default:
                if raw.hasPrefix("chord:") {
                    let keys = raw.dropFirst(6).split(separator: "+").map(String.init)
                    guard keys.count >= 2 else {
                        throw OwoCtlError.invalidParams("invalid chord gesture '\(raw)'")
                    }
                    self = .chord(keys: keys)
                } else {
                    throw OwoCtlError.invalidParams("unsupported gesture '\(raw)'")
                }
            }
            return
        }
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let kind = try c.decode(String.self, forKey: .kind)
        switch kind {
        case "key_down": self = .keyDown
        case "single_tap": self = .singleTap
        case "double_tap": self = .doubleTap
        case "hold": self = .hold
        case "chord":
            let keys = try c.decode([String].self, forKey: .keys)
            guard keys.count >= 2 else {
                throw OwoCtlError.invalidParams("chord gesture requires at least 2 keys")
            }
            self = .chord(keys: keys)
        default:
            throw OwoCtlError.invalidParams("unsupported gesture kind '\(kind)'")
        }
    }

    public func encode(to encoder: Encoder) throws {
        switch self {
        case .keyDown, .singleTap, .doubleTap, .hold:
            var single = encoder.singleValueContainer()
            try single.encode(wireName)
        case .chord(let keys):
            var c = encoder.container(keyedBy: CodingKeys.self)
            try c.encode("chord", forKey: .kind)
            try c.encode(keys, forKey: .keys)
        }
    }
}

/// Structured keybind trigger supporting both device-scoped HID keypads (e.g. Wooting UwU)
/// and host-wide global keyboard shortcuts.
public struct KeybindTrigger: Codable, Sendable, Equatable, Hashable {
    public let scope: KeybindScope
    public let deviceVid: UInt16?
    public let devicePid: UInt16?
    public let deviceName: String?
    public let key: String
    public let modifiers: Set<String>
    public let gesture: MacroGesture

    enum CodingKeys: String, CodingKey {
        case scope
        case deviceVid = "device_vid"
        case devicePid = "device_pid"
        case deviceName = "device_name"
        case key
        case modifiers
        case gesture
    }

    public init(
        scope: KeybindScope,
        deviceVid: UInt16? = nil,
        devicePid: UInt16? = nil,
        deviceName: String? = nil,
        key: String,
        modifiers: Set<String> = [],
        gesture: MacroGesture = .singleTap
    ) {
        self.scope = scope
        self.deviceVid = deviceVid
        self.devicePid = devicePid
        self.deviceName = deviceName
        self.key = key
        self.modifiers = modifiers
        self.gesture = gesture
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        self.scope = try c.decode(KeybindScope.self, forKey: .scope)
        self.deviceVid = try c.decodeIfPresent(UInt16.self, forKey: .deviceVid)
        self.devicePid = try c.decodeIfPresent(UInt16.self, forKey: .devicePid)
        self.deviceName = try c.decodeIfPresent(String.self, forKey: .deviceName)
        self.key = try c.decode(String.self, forKey: .key)
        let modList = try c.decodeIfPresent([String].self, forKey: .modifiers) ?? []
        self.modifiers = Set(modList)
        self.gesture = try c.decodeIfPresent(MacroGesture.self, forKey: .gesture) ?? .singleTap
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(scope, forKey: .scope)
        try c.encodeIfPresent(deviceVid, forKey: .deviceVid)
        try c.encodeIfPresent(devicePid, forKey: .devicePid)
        try c.encodeIfPresent(deviceName, forKey: .deviceName)
        try c.encode(key, forKey: .key)
        try c.encode(modifiers.sorted(), forKey: .modifiers)
        try c.encode(gesture, forKey: .gesture)
    }

    /// Human-readable display badge (e.g. `"UwU · Z"`, `"⌘⇧F13"`).
    public var displayLabel: String {
        KeyCodeMap.displayLabel(
            key: key,
            modifiers: modifiers,
            deviceName: deviceName,
            isDeviceScoped: scope == .device
        )
    }
}
