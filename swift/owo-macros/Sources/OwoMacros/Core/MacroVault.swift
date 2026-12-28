import AppKit
import ApplicationServices
import CoreGraphics
import Darwin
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

// MARK: - Asynchronous Action Executor (Off Hot Dispatch Path)

/// Injectable executor running shell commands, clipboard actions, and keystrokes off the hot `MacroDispatcher` lock.
public protocol MacroActionExecutor: AnyObject, Sendable {
    func executeShellCommand(
        command: String,
        args: [String],
        cwd: String?,
        completion: @escaping @Sendable (Result<Int32, Error>) -> Void
    )

    func executeClipboardText(
        text: String,
        autoPaste: Bool,
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    )

    func executeKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    )

    /// Gives a swallowed global shortcut back to the focused app, past every session event tap.
    func repostKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    )
}

/// Telemetry for bounded shell execution on `SystemMacroActionExecutor`.
public protocol MacroActionExecutorTelemetry: AnyObject {
    var shellTimeoutCount: UInt64 { get }
    var shellFailureCount: UInt64 { get }
}

/// Production `MacroActionExecutor` backed by `Foundation.Process`, `NSPasteboard`, and fail-closed `Cmd+V`.
public final class SystemMacroActionExecutor: MacroActionExecutor, MacroActionExecutorTelemetry, @unchecked Sendable {
    public typealias AccessibilityChecker = @Sendable () -> Bool
    public typealias AppleEventsChecker = @Sendable (String) -> MacroPermissionStatus

    /// Default shell deadline (`30 s`) so a hung macro cannot stall later work forever.
    public static let defaultShellTimeoutMs: UInt64 = 30_000

    private let fastQueue = DispatchQueue(label: "dev.owo.macros.action-executor.fast", qos: .userInitiated)
    private let shellQueue = DispatchQueue(label: "dev.owo.macros.action-executor.shell", qos: .userInitiated)
    private let pasteboardLock = NSLock()
    private let statsLock = NSLock()
    private let accessibilityChecker: AccessibilityChecker
    private let appleEventsChecker: AppleEventsChecker
    private let shellTimeoutMs: UInt64
    private var _shellTimeoutCount: UInt64 = 0
    private var _shellFailureCount: UInt64 = 0

    public var shellTimeoutCount: UInt64 {
        statsLock.lock()
        defer { statsLock.unlock() }
        return _shellTimeoutCount
    }

    public var shellFailureCount: UInt64 {
        statsLock.lock()
        defer { statsLock.unlock() }
        return _shellFailureCount
    }

    public init(
        accessibilityChecker: @escaping AccessibilityChecker = { LiveSystemTCCAdapter().isAccessibilityTrusted() },
        appleEventsChecker: @escaping AppleEventsChecker = { LiveSystemTCCAdapter().automationStatus(targetBundleId: $0) },
        shellTimeoutMs: UInt64 = SystemMacroActionExecutor.defaultShellTimeoutMs
    ) {
        self.accessibilityChecker = accessibilityChecker
        self.appleEventsChecker = appleEventsChecker
        self.shellTimeoutMs = shellTimeoutMs
    }

    public convenience init(
        tccAdapter: any SystemTCCAdapter,
        shellTimeoutMs: UInt64 = SystemMacroActionExecutor.defaultShellTimeoutMs
    ) {
        self.init(
            accessibilityChecker: { tccAdapter.isAccessibilityTrusted() },
            appleEventsChecker: { tccAdapter.automationStatus(targetBundleId: $0) },
            shellTimeoutMs: shellTimeoutMs
        )
    }

    public func accessibilityTrustedForTests() -> Bool {
        accessibilityChecker()
    }

    public func executeShellCommand(
        command: String,
        args: [String],
        cwd: String?,
        completion: @escaping @Sendable (Result<Int32, Error>) -> Void
    ) {
        shellQueue.async { [appleEventsChecker, shellTimeoutMs] in
            let trimmed = command.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else {
                self.recordShellFailure()
                completion(.failure(OwoCtlError.invalidParams("shell_command requires non-empty command")))
                return
            }
            if let targetBundleId = AppleEventsPreflight.inferredTargetBundleId(command: trimmed, args: args),
                appleEventsChecker(targetBundleId) == .denied
            {
                self.recordShellFailure()
                completion(.failure(MacroAutomationError.appleEventsPermissionDenied(targetBundleId: targetBundleId)))
                return
            }
            let process = Process()
            if trimmed.hasPrefix("/") {
                process.executableURL = URL(fileURLWithPath: trimmed)
                process.arguments = args
            } else {
                process.executableURL = URL(fileURLWithPath: "/usr/bin/env")
                process.arguments = [trimmed] + args
            }
            if let cwd {
                let trimmedCwd = cwd.trimmingCharacters(in: .whitespacesAndNewlines)
                if !trimmedCwd.isEmpty {
                    let expanded = (trimmedCwd as NSString).expandingTildeInPath
                    process.currentDirectoryURL = URL(fileURLWithPath: expanded)
                }
            }
            process.standardInput = FileHandle.nullDevice
            process.standardOutput = FileHandle.nullDevice
            process.standardError = FileHandle.nullDevice
            do {
                try process.run()
                let finished = DispatchSemaphore(value: 0)
                DispatchQueue.global(qos: .userInitiated).async {
                    process.waitUntilExit()
                    finished.signal()
                }
                let timeoutNs = Int(min(shellTimeoutMs, UInt64(Int.max / 1_000_000))) * 1_000_000
                if finished.wait(timeout: .now() + .nanoseconds(timeoutNs)) == .timedOut {
                    process.terminate()
                    _ = finished.wait(timeout: .now() + .milliseconds(250))
                    if process.isRunning {
                        kill(process.processIdentifier, SIGKILL)
                    }
                    self.recordShellTimeout()
                    completion(.failure(OwoCtlError.ioError(
                        context: "shell_command",
                        code: ETIMEDOUT,
                        message: "shell command exceeded \(shellTimeoutMs) ms"
                    )))
                    return
                }
                completion(.success(process.terminationStatus))
            } catch {
                self.recordShellFailure()
                completion(.failure(error))
            }
        }
    }

    private func recordShellTimeout() {
        statsLock.lock()
        _shellTimeoutCount &+= 1
        statsLock.unlock()
    }

    private func recordShellFailure() {
        statsLock.lock()
        _shellFailureCount &+= 1
        statsLock.unlock()
    }

    public func executeClipboardText(
        text: String,
        autoPaste: Bool,
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        fastQueue.async { [pasteboardLock, accessibilityChecker] in
            pasteboardLock.lock()
            let pasteboard = NSPasteboard.general
            pasteboard.clearContents()
            let wrote = pasteboard.setString(text, forType: .string)
            pasteboardLock.unlock()

            guard wrote else {
                completion(.failure(OwoCtlError.ioError(
                    context: "NSPasteboard.setString",
                    code: EIO,
                    message: "failed to write clipboard text"
                )))
                return
            }

            if autoPaste {
                guard accessibilityChecker() else {
                    completion(.failure(GlobalHotkeyError.accessibilityPermissionDenied))
                    return
                }
                guard let source = CGEventSource(stateID: .hidSystemState),
                    let vDown = CGEvent(keyboardEventSource: source, virtualKey: 9, keyDown: true),
                    let vUp = CGEvent(keyboardEventSource: source, virtualKey: 9, keyDown: false)
                else {
                    completion(.failure(GlobalHotkeyError.eventTapCreationFailed))
                    return
                }
                vDown.flags = .maskCommand
                vUp.flags = .maskCommand
                vDown.post(tap: .cghidEventTap)
                vUp.post(tap: .cghidEventTap)
            }
            completion(.success(()))
        }
    }

    public func executeKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        postKeystroke(key: key, modifiers: modifiers, tapLocation: .cghidEventTap, completion: completion)
    }

    public func repostKeystroke(
        key: String,
        modifiers: [String],
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        // After session taps, so neither our tap nor another app's re-swallows the key.
        postKeystroke(
            key: key,
            modifiers: modifiers,
            tapLocation: .cgAnnotatedSessionEventTap,
            sourceUserData: CGEventTapHotkeySource.repostedEventMarker,
            completion: completion
        )
    }

    private func postKeystroke(
        key: String,
        modifiers: [String],
        tapLocation: CGEventTapLocation,
        sourceUserData: Int64 = 0,
        completion: @escaping @Sendable (Result<Void, Error>) -> Void
    ) {
        fastQueue.async { [accessibilityChecker] in
            guard accessibilityChecker() else {
                completion(.failure(GlobalHotkeyError.accessibilityPermissionDenied))
                return
            }
            let normalized = KeyCodeMap.normalizeKey(key)
            guard let virtualKey = KeyCodeMap.macKeyCode(forCanonicalKey: normalized) else {
                completion(.failure(OwoCtlError.invalidParams("unsupported keystroke key '\(key)'")))
                return
            }
            var flags = CGEventFlags()
            for mod in modifiers {
                switch mod.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
                case "cmd", "command": flags.insert(.maskCommand)
                case "shift": flags.insert(.maskShift)
                case "alt", "option": flags.insert(.maskAlternate)
                case "ctrl", "control": flags.insert(.maskControl)
                default: break
                }
            }
            // Use `.privateState` so physically held modifiers cannot bleed into synthetic keystrokes.
            guard let source = CGEventSource(stateID: .privateState),
                let keyDown = CGEvent(keyboardEventSource: source, virtualKey: virtualKey, keyDown: true),
                let keyUp = CGEvent(keyboardEventSource: source, virtualKey: virtualKey, keyDown: false)
            else {
                completion(.failure(GlobalHotkeyError.eventTapCreationFailed))
                return
            }
            for event in [keyDown, keyUp] {
                event.flags = flags
                event.setIntegerValueField(.eventSourceUserData, value: sourceUserData)
                event.post(tap: tapLocation)
            }
            completion(.success(()))
        }
    }
}

// MARK: - Vault Documents & Standalone LKG Config

/// Persisted `macros.json` schema inside `~/.owo/products/macros/`.
public struct MacroVaultDocument: Codable, Sendable, Equatable {
    public static let currentSchemaVersion = removeDefaultCmdOCompareSchemaVersion
    /// Existing installs below schema 3 strip the legacy auto-seeded global ⌘O compare bindings once (#36).
    public static let removeDefaultCmdOCompareSchemaVersion = 3
    static let legacyCmdOCompareBindingIds: Set<String> = [
        "global_cmd_o_compare_wispr",
        "global_cmd_o_compare_wispr_stop",
    ]

    public let schemaVersion: Int
    public let bindings: [MacroBinding]

    enum CodingKeys: String, CodingKey {
        case schemaVersion = "schema_version"
        case bindings
    }

    public init(schemaVersion: Int = MacroVaultDocument.currentSchemaVersion, bindings: [MacroBinding]) {
        self.schemaVersion = schemaVersion
        self.bindings = bindings
    }
}

/// Reconciliation plan produced on first connect to `owod` when standalone edits exist.
public struct MacroStandaloneReconciliationPlan: Sendable, Equatable {
    public let entriesToSeed: [ConfigSetEntry]
    public let mergedConfig: MacroLKGConfig

    public init(entriesToSeed: [ConfigSetEntry], mergedConfig: MacroLKGConfig) {
        self.entriesToSeed = entriesToSeed
        self.mergedConfig = mergedConfig
    }
}

/// Persisted `lkg-config.json` schema for standalone resilience and zero-migration `owod` upgrade.
public struct MacroLKGConfig: Codable, Sendable, Equatable {
    public static let chordWindowKey = "macros.chord_window_ms"
    public static let doubleTapWindowKey = "macros.double_tap_window_ms"
    public static let holdThresholdKey = "macros.hold_threshold_ms"
    public static let seizeWootingUwUKey = "macros.seize_wooting_uwu"
    public static let displayBiomeKey = "display.biome"
    public static let appearanceBiomeKey = "appearance.biome"

    public static let defaultDisplayBiome = "slate-dark"

    private static let legacyDisplayPaletteKey = "display.palette"
    private static let legacyAppearancePaletteKey = "appearance.palette"

    public let chordWindowMs: UInt64
    public let doubleTapWindowMs: UInt64
    public let holdThresholdMs: UInt64
    public let seizeWootingUwU: Bool
    public let displayBiome: String
    public let configRev: UInt64
    public let standaloneDirtyKeys: [String]

    enum CodingKeys: String, CodingKey {
        case chordWindowMs = "chord_window_ms"
        case doubleTapWindowMs = "double_tap_window_ms"
        case holdThresholdMs = "hold_threshold_ms"
        case seizeWootingUwU = "seize_wooting_uwu"
        case displayBiome = "display_biome"
        case configRev = "config_rev"
        case standaloneDirtyKeys = "standalone_dirty_keys"
    }

    private enum LegacyCodingKeys: String, CodingKey {
        case displayPalette = "display_palette"
    }

    public static let `default` = MacroLKGConfig()

    public init(
        chordWindowMs: UInt64 = DEFAULT_CHORD_WINDOW_MS,
        doubleTapWindowMs: UInt64 = DEFAULT_DOUBLE_TAP_WINDOW_MS,
        holdThresholdMs: UInt64 = DEFAULT_HOLD_THRESHOLD_MS,
        seizeWootingUwU: Bool = false,
        displayBiome: String = MacroLKGConfig.defaultDisplayBiome,
        configRev: UInt64 = 0,
        standaloneDirtyKeys: [String] = []
    ) {
        self.chordWindowMs = Self.clamp(chordWindowMs, min: 10, max: 200)
        self.doubleTapWindowMs = Self.clamp(doubleTapWindowMs, min: 100, max: 600)
        self.holdThresholdMs = Self.clamp(holdThresholdMs, min: 200, max: 2_000)
        self.seizeWootingUwU = seizeWootingUwU
        self.displayBiome = Self.normalizeToken(displayBiome, fallback: Self.defaultDisplayBiome)
        self.configRev = configRev
        self.standaloneDirtyKeys = Array(Set(standaloneDirtyKeys)).sorted()
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let chord = try c.decodeIfPresent(UInt64.self, forKey: .chordWindowMs) ?? DEFAULT_CHORD_WINDOW_MS
        let doubleTap = try c.decodeIfPresent(UInt64.self, forKey: .doubleTapWindowMs) ?? DEFAULT_DOUBLE_TAP_WINDOW_MS
        let hold = try c.decodeIfPresent(UInt64.self, forKey: .holdThresholdMs) ?? DEFAULT_HOLD_THRESHOLD_MS
        let seize = try c.decodeIfPresent(Bool.self, forKey: .seizeWootingUwU) ?? false
        let decodedBiome = Self.nonEmptyTrimmed(try c.decodeIfPresent(String.self, forKey: .displayBiome))
        let biome: String
        if let decodedBiome {
            biome = decodedBiome
        } else {
            let legacy = try decoder.container(keyedBy: LegacyCodingKeys.self)
            biome = Self.nonEmptyTrimmed(try legacy.decodeIfPresent(String.self, forKey: .displayPalette))
                ?? Self.defaultDisplayBiome
        }
        let rev = try c.decodeIfPresent(UInt64.self, forKey: .configRev) ?? 0
        let dirty = try c.decodeIfPresent([String].self, forKey: .standaloneDirtyKeys) ?? []
        self.init(
            chordWindowMs: chord,
            doubleTapWindowMs: doubleTap,
            holdThresholdMs: hold,
            seizeWootingUwU: seize,
            displayBiome: biome,
            configRev: rev,
            standaloneDirtyKeys: dirty
        )
    }

    public var timingConfig: GestureTimingConfig {
        GestureTimingConfig(
            chordWindowMs: chordWindowMs,
            doubleTapWindowMs: doubleTapWindowMs,
            holdThresholdMs: holdThresholdMs
        )
    }

    public func clearingStandaloneDirtyKeys() -> MacroLKGConfig {
        MacroLKGConfig(
            chordWindowMs: chordWindowMs,
            doubleTapWindowMs: doubleTapWindowMs,
            holdThresholdMs: holdThresholdMs,
            seizeWootingUwU: seizeWootingUwU,
            displayBiome: displayBiome,
            configRev: configRev,
            standaloneDirtyKeys: []
        )
    }

    public func withStandaloneDirtyKeys(_ keys: [String]) -> MacroLKGConfig {
        MacroLKGConfig(
            chordWindowMs: chordWindowMs,
            doubleTapWindowMs: doubleTapWindowMs,
            holdThresholdMs: holdThresholdMs,
            seizeWootingUwU: seizeWootingUwU,
            displayBiome: displayBiome,
            configRev: configRev,
            standaloneDirtyKeys: keys
        )
    }

    public func withDisplayTheme(biome: String?) -> MacroLKGConfig {
        guard let biome = Self.nonEmptyTrimmed(biome) else {
            return self
        }
        return MacroLKGConfig(
            chordWindowMs: chordWindowMs,
            doubleTapWindowMs: doubleTapWindowMs,
            holdThresholdMs: holdThresholdMs,
            seizeWootingUwU: seizeWootingUwU,
            displayBiome: biome,
            configRev: configRev,
            standaloneDirtyKeys: standaloneDirtyKeys
        )
    }

    public func jsonValue(forMacrosKey key: String) -> JSONValue? {
        switch key {
        case Self.chordWindowKey: return .int(Int64(clamping: chordWindowMs))
        case Self.doubleTapWindowKey: return .int(Int64(clamping: doubleTapWindowMs))
        case Self.holdThresholdKey: return .int(Int64(clamping: holdThresholdMs))
        case Self.seizeWootingUwUKey: return .bool(seizeWootingUwU)
        default: return nil
        }
    }

    public func updating(key: String, value: JSONValue, markStandaloneDirty: Bool) throws -> MacroLKGConfig {
        var chord = chordWindowMs
        var doubleTap = doubleTapWindowMs
        var hold = holdThresholdMs
        var seize = seizeWootingUwU

        switch key {
        case Self.chordWindowKey:
            guard let v = value.uintValue else {
                throw OwoCtlError.invalidParams("\(key) must be an unsigned integer")
            }
            chord = Self.clamp(v, min: 10, max: 200)
        case Self.doubleTapWindowKey:
            guard let v = value.uintValue else {
                throw OwoCtlError.invalidParams("\(key) must be an unsigned integer")
            }
            doubleTap = Self.clamp(v, min: 100, max: 600)
        case Self.holdThresholdKey:
            guard let v = value.uintValue else {
                throw OwoCtlError.invalidParams("\(key) must be an unsigned integer")
            }
            hold = Self.clamp(v, min: 200, max: 2_000)
        case Self.seizeWootingUwUKey:
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("\(key) must be a boolean")
            }
            seize = b
        default:
            throw OwoCtlError.invalidParams("unsupported macros config key '\(key)'")
        }

        var dirty = Set(standaloneDirtyKeys)
        if markStandaloneDirty {
            dirty.insert(key)
        }
        return MacroLKGConfig(
            chordWindowMs: chord,
            doubleTapWindowMs: doubleTap,
            holdThresholdMs: hold,
            seizeWootingUwU: seize,
            displayBiome: displayBiome,
            configRev: configRev,
            standaloneDirtyKeys: Array(dirty)
        )
    }

    /// Parses `macros.*` and authoritative `display.biome` (with legacy `display.palette` fallback only
    /// when `display.biome` is absent) from an `owod` `config.get` result dictionary.
    public static func parse(fromConfigResult raw: [String: JSONValue]) -> MacroLKGConfig {
        let map = raw["config"]?.objectValue ?? raw
        let rev = raw["config_rev"]?.uintValue ?? 0
        let chord = lookup(key: chordWindowKey, in: map)?.uintValue ?? DEFAULT_CHORD_WINDOW_MS
        let doubleTap = lookup(key: doubleTapWindowKey, in: map)?.uintValue ?? DEFAULT_DOUBLE_TAP_WINDOW_MS
        let hold = lookup(key: holdThresholdKey, in: map)?.uintValue ?? DEFAULT_HOLD_THRESHOLD_MS
        let seize = lookup(key: seizeWootingUwUKey, in: map)?.boolValue ?? false
        let biome = parseDisplayBiome(in: map) ?? defaultDisplayBiome
        return MacroLKGConfig(
            chordWindowMs: chord,
            doubleTapWindowMs: doubleTap,
            holdThresholdMs: hold,
            seizeWootingUwU: seize,
            displayBiome: biome,
            configRev: rev,
            standaloneDirtyKeys: []
        )
    }

    public static func isDisplayOrAppearanceKey(_ key: String) -> Bool {
        key.hasPrefix("display.") || key.hasPrefix("appearance.")
    }

    /// Resolves `display.biome` (falling back to `appearance.biome`, then legacy `display.palette` /
    /// `appearance.palette` only when biome is absent) across flat dotted and nested maps.
    static func parseDisplayBiome(in map: [String: JSONValue]) -> String? {
        lookupNonEmptyString(key: displayBiomeKey, in: map)
            ?? lookupNonEmptyString(key: appearanceBiomeKey, in: map)
            ?? lookupNonEmptyString(key: legacyDisplayPaletteKey, in: map)
            ?? lookupNonEmptyString(key: legacyAppearancePaletteKey, in: map)
    }

    static func nonEmptyTrimmed(_ raw: String?) -> String? {
        guard let trimmed = raw?.trimmingCharacters(in: .whitespacesAndNewlines),
              !trimmed.isEmpty
        else {
            return nil
        }
        return trimmed
    }

    private static func lookupNonEmptyString(key: String, in map: [String: JSONValue]) -> String? {
        if let direct = nonEmptyTrimmed(map[key]?.stringValue) {
            return direct
        }
        let parts = key.split(separator: ".", maxSplits: 1)
        if parts.count == 2 {
            return nonEmptyTrimmed(map[String(parts[0])]?.objectValue?[String(parts[1])]?.stringValue)
        }
        return nil
    }

    private static func normalizeToken(_ raw: String, fallback: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return trimmed.isEmpty ? fallback : trimmed
    }

    /// Reconciles local standalone dirty `macros.*` edits against remote `owod` `config.get` on first connect:
    /// only `macros.*` keys present in `localLKG.standaloneDirtyKeys` and NOT explicitly set on `owod` are seeded.
    public static func reconcileStandalone(
        localLKG: MacroLKGConfig,
        remoteConfigResult: [String: JSONValue]
    ) -> MacroStandaloneReconciliationPlan {
        let map = remoteConfigResult["config"]?.objectValue ?? remoteConfigResult
        var merged = parse(fromConfigResult: remoteConfigResult)
        var entriesToSeed: [ConfigSetEntry] = []

        for key in localLKG.standaloneDirtyKeys where key.hasPrefix("macros.") {
            guard lookup(key: key, in: map) == nil,
                let localVal = localLKG.jsonValue(forMacrosKey: key)
            else {
                continue
            }
            entriesToSeed.append(ConfigSetEntry(key: key, value: localVal))
            if let applied = try? merged.updating(key: key, value: localVal, markStandaloneDirty: false) {
                merged = applied
            }
        }
        return MacroStandaloneReconciliationPlan(
            entriesToSeed: entriesToSeed,
            mergedConfig: merged.clearingStandaloneDirtyKeys()
        )
    }

    private static func lookup(key: String, in map: [String: JSONValue]) -> JSONValue? {
        if let direct = map[key], direct != .null {
            return direct
        }
        let parts = key.split(separator: ".", maxSplits: 1)
        if parts.count == 2,
            let nested = map[String(parts[0])]?.objectValue?[String(parts[1])],
            nested != .null
        {
            return nested
        }
        return nil
    }

    private static func clamp(_ value: UInt64, min lo: UInt64, max hi: UInt64) -> UInt64 {
        Swift.max(lo, Swift.min(hi, value))
    }
}

// MARK: - MacroVault (`~/.owo/products/macros/`, 0700/0600, O_NOFOLLOW + Ancestor Symlink Refusal)

/// Hardened local JSON vault storing `macros.json` and `lkg-config.json` under `~/.owo/products/macros/`
/// with `0700` directory, `0600` atomic file writes, `O_NOFOLLOW`, and ancestor symlink refusal.
public final class MacroVault: Sendable {
    public static let macrosFileName = "macros.json"
    public static let lkgConfigFileName = "lkg-config.json"
    public static let maxVaultFileBytes = 2 * 1024 * 1024

    /// System-managed Darwin root aliases (`/var -> private/var`, `/tmp -> private/tmp`, `/etc -> private/etc`)
    /// are excluded from ancestor symlink refusal so temporary directories remain testable.
    private static let darwinSystemRootAliases: Set<String> = ["/var", "/tmp", "/etc"]

    public let directoryURL: URL

    public var macrosFileURL: URL {
        directoryURL.appendingPathComponent(Self.macrosFileName, isDirectory: false)
    }

    public var lkgConfigFileURL: URL {
        directoryURL.appendingPathComponent(Self.lkgConfigFileName, isDirectory: false)
    }

    public init(directoryURL: URL = MacroVault.defaultDirectoryURL()) {
        self.directoryURL = directoryURL.standardizedFileURL
    }

    public static func defaultDirectoryURL(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        let base: URL
        if let owoHome = environment["OWO_HOME"], !owoHome.isEmpty {
            base = URL(fileURLWithPath: owoHome, isDirectory: true)
        } else if let home = environment["HOME"], !home.isEmpty {
            base = URL(fileURLWithPath: home, isDirectory: true)
                .appendingPathComponent(".owo", isDirectory: true)
        } else {
            base = URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true)
                .appendingPathComponent(".owo", isDirectory: true)
        }
        return base
            .appendingPathComponent("products", isDirectory: true)
            .appendingPathComponent("macros", isDirectory: true)
    }

    /// Loads persisted bindings from `macros.json` with zero disk writes.
    /// Returns `nil` only when `macros.json` does not exist (`ENOENT`).
    public func loadBindings() throws -> [MacroBinding]? {
        try loadDocument()?.bindings
    }

    /// Applies one-time schema < 3 cleanup of the legacy auto-seeded global ⌘O compare bindings.
    /// Writes `macros.json` only when a migration is required.
    @discardableResult
    public func migrateBindingsIfNeeded() throws -> [MacroBinding]? {
        try loadAndMigrateDocument()?.bindings
    }

    private func loadDocument() throws -> MacroVaultDocument? {
        guard let data = try readFile0600NoFollow(at: macrosFileURL) else {
            return nil
        }
        return try JSONDecoder().decode(MacroVaultDocument.self, from: data)
    }

    private func loadAndMigrateDocument() throws -> MacroVaultDocument? {
        guard let doc = try loadDocument() else { return nil }
        guard doc.schemaVersion < MacroVaultDocument.removeDefaultCmdOCompareSchemaVersion else {
            return doc
        }
        // Only strip legacy auto-seeded compare bindings that still hijack global Cmd+O;
        // preserve any binding the user edited in-place to a different key or scope.
        let cleaned = doc.bindings.filter { binding in
            guard MacroVaultDocument.legacyCmdOCompareBindingIds.contains(binding.id) else {
                return true
            }
            let isGlobalCmdO = binding.trigger?.scope == .global
                && binding.key.lowercased() == "o"
                && binding.modifiers == ["cmd"]
            return !isGlobalCmdO
        }
        try saveBindings(cleaned)
        return MacroVaultDocument(schemaVersion: MacroVaultDocument.currentSchemaVersion, bindings: cleaned)
    }

    /// Loads persisted bindings when `macros.json` exists, stripping legacy auto-seeded global ⌘O
    /// compare bindings once on schema < 3, or seeds and atomically saves `0600` first-run defaults.
    public func loadOrSeedDefaultBindings(
        seedProvider: () -> [MacroBinding] = MacroDispatcher.defaultFirstRunBindings
    ) throws -> [MacroBinding] {
        if let migrated = try migrateBindingsIfNeeded() {
            return migrated
        }
        let seeded = seedProvider()
        try saveBindings(seeded)
        return seeded
    }

    /// Atomically persists bindings to `macros.json` with `0700` dir and `0600` file permissions.
    public func saveBindings(_ bindings: [MacroBinding]) throws {
        let doc = MacroVaultDocument(bindings: bindings)
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(doc)
        try atomicWrite0600NoFollow(data: data, to: macrosFileURL)
    }

    /// Loads persisted standalone config from `lkg-config.json`. Returns `nil` only on `ENOENT`.
    public func loadLKGConfig() throws -> MacroLKGConfig? {
        guard let data = try readFile0600NoFollow(at: lkgConfigFileURL) else {
            return nil
        }
        return try JSONDecoder().decode(MacroLKGConfig.self, from: data)
    }

    /// Atomically persists standalone config to `lkg-config.json` with `0700` dir and `0600` file permissions.
    public func saveLKGConfig(_ config: MacroLKGConfig) throws {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        let data = try encoder.encode(config)
        try atomicWrite0600NoFollow(data: data, to: lkgConfigFileURL)
    }

    /// Best-effort read of `~/.owo/global/config.json` (respecting `OWO_HOME` or vault parent root)
    /// for standalone `display.biome` hydration when `owod.sock` is unavailable.
    public func loadGlobalDisplayConfig(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> String? {
        let owoHomeURL: URL
        if let envHome = environment["OWO_HOME"], !envHome.isEmpty {
            owoHomeURL = URL(fileURLWithPath: envHome, isDirectory: true)
        } else {
            // If vault lives at `<owoHome>/products/macros`, derive `<owoHome>` directly (works in tests too).
            let parent = directoryURL.deletingLastPathComponent()
            if parent.lastPathComponent == "products" {
                owoHomeURL = parent.deletingLastPathComponent()
            } else if let home = environment["HOME"], !home.isEmpty {
                owoHomeURL = URL(fileURLWithPath: home, isDirectory: true).appendingPathComponent(".owo", isDirectory: true)
            } else {
                owoHomeURL = URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true).appendingPathComponent(".owo", isDirectory: true)
            }
        }
        let globalConfigURL = owoHomeURL
            .appendingPathComponent("global", isDirectory: true)
            .appendingPathComponent("config.json", isDirectory: false)
        return Self.readOptionalGlobalDisplayConfig(at: globalConfigURL)
    }

    /// Safely reads `display.biome` (with legacy `palette` fallback only when `biome` is absent)
    /// from a JSON config file, refusing symlinks and ignoring ENOENT.
    public static func readOptionalGlobalDisplayConfig(
        at url: URL
    ) -> String? {
        let path = url.standardizedFileURL.path
        guard (try? verifyNoAncestorSymlinks(forPath: path)) != nil else {
            return nil
        }
        let fd = Darwin.open(path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else { return nil }
        defer { Darwin.close(fd) }

        var st = stat()
        guard Darwin.fstat(fd, &st) == 0,
              (st.st_mode & S_IFMT) == S_IFREG,
              st.st_size > 0,
              st.st_size <= Int64(maxVaultFileBytes)
        else {
            return nil
        }

        var data = Data()
        data.reserveCapacity(Int(st.st_size))
        var buf = [UInt8](repeating: 0, count: 8_192)
        while true {
            let n = buf.withUnsafeMutableBytes { raw -> Int in
                guard let base = raw.baseAddress else { return -1 }
                return Darwin.read(fd, base, raw.count)
            }
            if n > 0 {
                if data.count + n > maxVaultFileBytes { return nil }
                data.append(buf, count: n)
            } else if n == 0 {
                break
            } else if errno == EINTR {
                continue
            } else {
                return nil
            }
        }

        guard let decoded = try? JSONDecoder().decode([String: JSONValue].self, from: data) else {
            return nil
        }
        let map = decoded["config"]?.objectValue ?? decoded
        return MacroLKGConfig.parseDisplayBiome(in: map)
    }

    // MARK: - Low-level Hardened POSIX Storage Helpers

    /// Rejects any symlink along existing ancestors of `path` (ignoring Darwin's `/var`, `/tmp`, `/etc` root aliases).
    public static func verifyNoAncestorSymlinks(forPath path: String) throws {
        let components = path.split(separator: "/", omittingEmptySubsequences: true)
        var current = ""
        for comp in components {
            current += "/\(comp)"
            if darwinSystemRootAliases.contains(current) {
                continue
            }
            var st = stat()
            if Darwin.lstat(current, &st) != 0 {
                let code = errno
                if code == ENOENT {
                    // Remaining components do not exist yet; stop walking.
                    return
                }
                throw OwoCtlError.ioError(
                    context: "lstat \(current)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
            if (st.st_mode & S_IFMT) == S_IFLNK {
                throw OwoCtlError.symlinkRefused(current)
            }
        }
    }

    private func ensureVaultDirectory() throws {
        let dirPath = directoryURL.path
        try Self.verifyNoAncestorSymlinks(forPath: dirPath)
        try ensureSocketDir(dirPath)
        try verifySocketDir(dirPath)
    }

    private func readFile0600NoFollow(at url: URL) throws -> Data? {
        let filePath = url.path
        try Self.verifyNoAncestorSymlinks(forPath: filePath)

        let fd = Darwin.open(filePath, O_RDONLY | O_NOFOLLOW | O_CLOEXEC)
        if fd < 0 {
            let code = errno
            if code == ENOENT {
                return nil
            }
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(filePath)
            }
            throw OwoCtlError.ioError(
                context: "open \(filePath)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
        defer { Darwin.close(fd) }

        var st = stat()
        if Darwin.fstat(fd, &st) != 0 {
            let code = errno
            throw OwoCtlError.ioError(
                context: "fstat \(filePath)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }
        guard (st.st_mode & S_IFMT) == S_IFREG else {
            throw OwoCtlError.invalidPath(path: filePath, reason: "vault file is not a regular file")
        }
        let expectedUid = Darwin.geteuid()
        let mode = UInt32(st.st_mode) & 0o7777
        if st.st_uid != expectedUid {
            throw OwoCtlError.insecurePermissions(
                path: filePath,
                mode: mode,
                uid: st.st_uid,
                expectedUid: expectedUid,
                reason: "vault file is not owned by the current effective user"
            )
        }
        if (mode & 0o077) != 0 {
            throw OwoCtlError.insecurePermissions(
                path: filePath,
                mode: mode,
                uid: st.st_uid,
                expectedUid: expectedUid,
                reason: "vault file exposes group or world permission bits (must be 0600)"
            )
        }
        if st.st_size < 0 || st.st_size > Int64(Self.maxVaultFileBytes) {
            throw OwoCtlError.frameTooLarge(len: Int(max(0, st.st_size)), max: Self.maxVaultFileBytes)
        }

        var data = Data()
        data.reserveCapacity(Int(st.st_size))
        var buf = [UInt8](repeating: 0, count: 16_384)
        while true {
            let n = buf.withUnsafeMutableBytes { raw -> Int in
                guard let base = raw.baseAddress else { return -1 }
                return Darwin.read(fd, base, raw.count)
            }
            if n > 0 {
                if data.count + n > Self.maxVaultFileBytes {
                    throw OwoCtlError.frameTooLarge(len: data.count + n, max: Self.maxVaultFileBytes)
                }
                data.append(buf, count: n)
            } else if n == 0 {
                break
            } else {
                let code = errno
                if code == EINTR { continue }
                throw OwoCtlError.ioError(
                    context: "read \(filePath)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
        }
        return data
    }

    private func atomicWrite0600NoFollow(data: Data, to url: URL) throws {
        try ensureVaultDirectory()
        let finalPath = url.path
        try Self.verifyNoAncestorSymlinks(forPath: finalPath)

        // Refuse if target already exists as a symlink or non-regular file.
        var existing = stat()
        if Darwin.lstat(finalPath, &existing) == 0 {
            let ftype = existing.st_mode & S_IFMT
            if ftype == S_IFLNK {
                throw OwoCtlError.symlinkRefused(finalPath)
            }
            if ftype != S_IFREG {
                throw OwoCtlError.invalidPath(path: finalPath, reason: "refusing to overwrite non-regular file")
            }
        }

        let tmpName = ".\(url.lastPathComponent).tmp.\(UUID().uuidString.prefix(12))"
        let tmpPath = directoryURL.appendingPathComponent(tmpName, isDirectory: false).path
        let fd = Darwin.open(tmpPath, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        if fd < 0 {
            let code = errno
            if code == ELOOP {
                throw OwoCtlError.symlinkRefused(tmpPath)
            }
            throw OwoCtlError.ioError(
                context: "open temp \(tmpPath)",
                code: code,
                message: String(cString: Darwin.strerror(code))
            )
        }

        var renamed = false
        defer {
            if !renamed {
                _ = Darwin.unlink(tmpPath)
            }
        }

        do {
            if Darwin.fchmod(fd, 0o600) != 0 {
                let code = errno
                Darwin.close(fd)
                throw OwoCtlError.ioError(
                    context: "fchmod 0600 \(tmpPath)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }

            var written = 0
            let total = data.count
            while written < total {
                let n = data.withUnsafeBytes { raw -> Int in
                    guard let base = raw.baseAddress else { return -1 }
                    return Darwin.write(fd, base.advanced(by: written), total - written)
                }
                if n > 0 {
                    written += n
                } else {
                    let code = errno
                    if code == EINTR { continue }
                    Darwin.close(fd)
                    throw OwoCtlError.ioError(
                        context: "write \(tmpPath)",
                        code: code,
                        message: String(cString: Darwin.strerror(code))
                    )
                }
            }

            if Darwin.fsync(fd) != 0 {
                let code = errno
                Darwin.close(fd)
                throw OwoCtlError.ioError(
                    context: "fsync \(tmpPath)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
            if Darwin.close(fd) != 0 {
                let code = errno
                throw OwoCtlError.ioError(
                    context: "close \(tmpPath)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }

            if Darwin.rename(tmpPath, finalPath) != 0 {
                let code = errno
                throw OwoCtlError.ioError(
                    context: "rename \(tmpPath) -> \(finalPath)",
                    code: code,
                    message: String(cString: Darwin.strerror(code))
                )
            }
            renamed = true
        }
    }
}
