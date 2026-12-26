import Foundation

/// USB HID Usage tuple `(usagePage, usage)` for deterministic hardware keypad decoding.
public struct HidUsageCode: Sendable, Equatable, Hashable, Codable {
    public let usagePage: UInt32
    public let usage: UInt32

    public init(usagePage: UInt32, usage: UInt32) {
        self.usagePage = usagePage
        self.usage = usage
    }
}

/// Deterministic bidirectional mapper between USB HID Keyboard/Keypad (`0x07`) + Consumer (`0x0C`)
/// usages, macOS virtual keycodes (`vk_<N>`), canonical key slugs, and human display labels.
public enum KeyCodeMap {
    public static let usagePageKeyboard: UInt32 = 0x07
    public static let usagePageConsumer: UInt32 = 0x0C

    /// Pure modifier key names ignored as standalone primary keys during press-to-record capture.
    public static let modifierKeyNames: Set<String> = [
        "cmd", "command", "lcmd", "rcmd",
        "shift", "lshift", "rshift",
        "alt", "option", "lalt", "ralt",
        "ctrl", "control", "lctrl", "rctrl",
        "fn", "caps_lock",
    ]

    // MARK: - USB HID Usage -> Canonical Slug

    private static let hidKeyboardToSlug: [UInt32: String] = [
        // Letters A-Z (0x04..0x1D)
        0x04: "a", 0x05: "b", 0x06: "c", 0x07: "d", 0x08: "e", 0x09: "f",
        0x0A: "g", 0x0B: "h", 0x0C: "i", 0x0D: "j", 0x0E: "k", 0x0F: "l",
        0x10: "m", 0x11: "n", 0x12: "o", 0x13: "p", 0x14: "q", 0x15: "r",
        0x16: "s", 0x17: "t", 0x18: "u", 0x19: "v", 0x1A: "w", 0x1B: "x",
        0x1C: "y", 0x1D: "z",
        // Digits 1-9, 0 (0x1E..0x27)
        0x1E: "1", 0x1F: "2", 0x20: "3", 0x21: "4", 0x22: "5",
        0x23: "6", 0x24: "7", 0x25: "8", 0x26: "9", 0x27: "0",
        // Control & punctuation
        0x28: "return",
        0x29: "esc",
        0x2A: "backspace",
        0x2B: "tab",
        0x2C: "space",
        0x2D: "minus",
        0x2E: "equal",
        0x2F: "left_bracket",
        0x30: "right_bracket",
        0x31: "backslash",
        0x33: "semicolon",
        0x34: "quote",
        0x35: "grave",
        0x36: "comma",
        0x37: "period",
        0x38: "slash",
        0x39: "caps_lock",
        // Function keys F1-F12 (0x3A..0x45)
        0x3A: "f1", 0x3B: "f2", 0x3C: "f3", 0x3D: "f4", 0x3E: "f5", 0x3F: "f6",
        0x40: "f7", 0x41: "f8", 0x42: "f9", 0x43: "f10", 0x44: "f11", 0x45: "f12",
        // Navigation & arrows
        0x4A: "home",
        0x4B: "page_up",
        0x4C: "delete",
        0x4D: "end",
        0x4E: "page_down",
        0x4F: "arrow_right",
        0x50: "arrow_left",
        0x51: "arrow_down",
        0x52: "arrow_up",
        // Keypad cluster
        0x54: "kp_divide",
        0x55: "kp_multiply",
        0x56: "kp_minus",
        0x57: "kp_plus",
        0x58: "kp_enter",
        0x59: "kp_1", 0x5A: "kp_2", 0x5B: "kp_3",
        0x5C: "kp_4", 0x5D: "kp_5", 0x5E: "kp_6",
        0x5F: "kp_7", 0x60: "kp_8", 0x61: "kp_9",
        0x62: "kp_0", 0x63: "kp_decimal",
        // Extended Function keys F13-F24 (0x68..0x73)
        0x68: "f13", 0x69: "f14", 0x6A: "f15", 0x6B: "f16",
        0x6C: "f17", 0x6D: "f18", 0x6E: "f19", 0x6F: "f20",
        0x70: "f21", 0x71: "f22", 0x72: "f23", 0x73: "f24",
    ]

    private static let hidConsumerToSlug: [UInt32: String] = [
        0xB5: "media_next",
        0xB6: "media_prev",
        0xB7: "media_stop",
        0xCD: "media_play_pause",
        0xE2: "media_mute",
        0xE9: "media_volume_up",
        0xEA: "media_volume_down",
    ]

    private static let slugToHidUsage: [String: HidUsageCode] = {
        var map: [String: HidUsageCode] = [:]
        map.reserveCapacity(hidKeyboardToSlug.count + hidConsumerToSlug.count)
        for (usage, slug) in hidKeyboardToSlug {
            map[slug] = HidUsageCode(usagePage: usagePageKeyboard, usage: usage)
        }
        for (usage, slug) in hidConsumerToSlug {
            map[slug] = HidUsageCode(usagePage: usagePageConsumer, usage: usage)
        }
        return map
    }()

    // MARK: - macOS Virtual Keycode (ANSI/Carbon) <-> Canonical Slug

    private static let macKeyCodeToSlug: [UInt16: String] = [
        0: "a", 1: "s", 2: "d", 3: "f", 4: "h", 5: "g", 6: "z", 7: "x", 8: "c", 9: "v",
        11: "b", 12: "q", 13: "w", 14: "e", 15: "r", 16: "y", 17: "t",
        18: "1", 19: "2", 20: "3", 21: "4", 22: "6", 23: "5", 24: "equal", 25: "9",
        26: "7", 27: "minus", 28: "8", 29: "0", 30: "right_bracket", 31: "o", 32: "u",
        33: "left_bracket", 34: "i", 35: "p", 36: "return", 37: "l", 38: "j", 39: "quote",
        40: "k", 41: "semicolon", 42: "backslash", 43: "comma", 44: "slash", 45: "n",
        46: "m", 47: "period", 48: "tab", 49: "space", 50: "grave", 51: "backspace", 53: "esc",
        // Modifier virtual keycodes (recognized so capture ignores pure modifier presses)
        54: "rcmd", 55: "cmd", 56: "shift", 57: "caps_lock", 58: "alt", 59: "ctrl",
        60: "rshift", 61: "ralt", 62: "rctrl", 63: "fn",
        // Keypad
        65: "kp_decimal", 67: "kp_multiply", 69: "kp_plus", 75: "kp_divide", 76: "kp_enter",
        78: "kp_minus", 82: "kp_0", 83: "kp_1", 84: "kp_2", 85: "kp_3", 86: "kp_4",
        87: "kp_5", 88: "kp_6", 89: "kp_7", 91: "kp_8", 92: "kp_9",
        // Function keys F1-F20
        122: "f1", 120: "f2", 99: "f3", 118: "f4", 96: "f5", 97: "f6",
        98: "f7", 100: "f8", 101: "f9", 109: "f10", 103: "f11", 111: "f12",
        105: "f13", 107: "f14", 113: "f15", 106: "f16", 64: "f17", 79: "f18",
        80: "f19", 90: "f20",
        // Navigation & arrows
        115: "home", 116: "page_up", 117: "delete", 119: "end", 121: "page_down",
        123: "arrow_left", 124: "arrow_right", 125: "arrow_down", 126: "arrow_up",
    ]

    private static let slugToMacKeyCode: [String: UInt16] = {
        var map: [String: UInt16] = [:]
        map.reserveCapacity(macKeyCodeToSlug.count)
        for (code, slug) in macKeyCodeToSlug {
            map[slug] = code
        }
        return map
    }()

    // MARK: - Lookup APIs

    /// Converts a USB HID `(usagePage, usage)` pair into a canonical slug (e.g. `"z"`, `"f13"`, `"media_play_pause"`).
    public static func canonicalKey(usagePage: UInt32, usage: UInt32) -> String? {
        switch usagePage {
        case usagePageKeyboard:
            return hidKeyboardToSlug[usage]
        case usagePageConsumer:
            return hidConsumerToSlug[usage]
        default:
            return nil
        }
    }

    /// Converts a canonical slug back into its USB HID `(usagePage, usage)` pair, if known.
    public static func hidUsage(forCanonicalKey slug: String) -> HidUsageCode? {
        slugToHidUsage[normalizeKey(slug)]
    }

    /// Converts a macOS virtual keycode (`CGKeyCode`) into a canonical slug (e.g. `6 -> "z"`, `105 -> "f13"`).
    public static func canonicalKey(fromMacKeyCode keyCode: UInt16) -> String? {
        macKeyCodeToSlug[keyCode]
    }

    /// Converts a canonical slug (or `"vk_<N>"`) into a macOS virtual keycode (`UInt16`), if known.
    public static func macKeyCode(forCanonicalKey slug: String) -> UInt16? {
        let lower = slug.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if lower.hasPrefix("vk_"), let raw = UInt16(lower.dropFirst(3)) {
            return raw
        }
        return slugToMacKeyCode[lower]
    }

    /// Normalizes a raw key string (`"vk_6"`, `"Z"`, `"F13"`, `"ArrowUp"`) into its canonical lowercase slug.
    public static func normalizeKey(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if trimmed.hasPrefix("vk_"), let code = UInt16(trimmed.dropFirst(3)),
            let canonical = macKeyCodeToSlug[code]
        {
            return canonical
        }
        switch trimmed {
        case "enter": return "return"
        case "escape": return "esc"
        case "arrowup": return "arrow_up"
        case "arrowdown": return "arrow_down"
        case "arrowleft": return "arrow_left"
        case "arrowright": return "arrow_right"
        default: return trimmed
        }
    }

    /// Returns `true` if `key` is a pure modifier key rather than a bindable primary key.
    public static func isModifierKey(_ key: String) -> Bool {
        modifierKeyNames.contains(normalizeKey(key))
    }

    // MARK: - Human Display Labels

    /// Formats a single canonical key into a concise badge label (e.g. `"z" -> "Z"`, `"f13" -> "F13"`, `"media_play_pause" -> "⏯"`).
    public static func displayName(forKey rawKey: String) -> String {
        let key = normalizeKey(rawKey)
        switch key {
        case "return": return "↩"
        case "esc": return "Esc"
        case "backspace": return "⌫"
        case "delete": return "⌦"
        case "tab": return "⇥"
        case "space": return "Space"
        case "minus": return "-"
        case "equal": return "="
        case "left_bracket": return "["
        case "right_bracket": return "]"
        case "backslash": return "\\"
        case "semicolon": return ";"
        case "quote": return "'"
        case "grave": return "`"
        case "comma": return ","
        case "period": return "."
        case "slash": return "/"
        case "arrow_up": return "↑"
        case "arrow_down": return "↓"
        case "arrow_left": return "←"
        case "arrow_right": return "→"
        case "home": return "↖"
        case "end": return "↘"
        case "page_up": return "⇞"
        case "page_down": return "⇟"
        case "media_play_pause": return "⏯"
        case "media_next": return "⏭"
        case "media_prev": return "⏮"
        case "media_stop": return "⏹"
        case "media_mute": return "🔇"
        case "media_volume_up": return "🔊"
        case "media_volume_down": return "🔉"
        default:
            if key.hasPrefix("kp_") {
                return "Num " + key.dropFirst(3).uppercased()
            }
            return key.uppercased()
        }
    }

    /// Formats a modifier set into macOS symbol order (`⌘`, `⌃`, `⌥`, `⇧`).
    public static func displayModifiers(_ modifiers: Set<String>) -> String {
        let lowered = Set(modifiers.map { $0.lowercased() })
        var out = ""
        if lowered.contains("cmd") || lowered.contains("command") { out += "⌘" }
        if lowered.contains("ctrl") || lowered.contains("control") { out += "⌃" }
        if lowered.contains("alt") || lowered.contains("option") { out += "⌥" }
        if lowered.contains("shift") { out += "⇧" }
        return out
    }

    /// Formats a keybind into a human badge (`"UwU · Z"` for Wooting UwU device keys, `"⌘⇧F13"` for global chords).
    public static func displayLabel(
        key: String,
        modifiers: Set<String> = [],
        deviceName: String? = nil,
        isDeviceScoped: Bool = false
    ) -> String {
        let modPrefix = displayModifiers(modifiers)
        let keyBadge: String
        if key.contains("+") {
            keyBadge = key.split(separator: "+").map { displayName(forKey: String($0)) }.joined(separator: "+")
        } else {
            keyBadge = displayName(forKey: key)
        }
        let chordText = modPrefix + keyBadge
        if isDeviceScoped {
            let prefix = shortDeviceBadge(deviceName)
            return "\(prefix) · \(chordText)"
        }
        return chordText
    }

    /// Produces a compact device badge (e.g. `"Wooting UwU"` -> `"UwU"`).
    public static func shortDeviceBadge(_ rawName: String?) -> String {
        guard let rawName, !rawName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return "HID"
        }
        let lower = rawName.lowercased()
        if lower.contains("uwu") {
            return "UwU"
        }
        return rawName.trimmingCharacters(in: .whitespacesAndNewlines)
    }
}
