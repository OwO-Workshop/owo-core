import ApplicationServices
import CoreGraphics
import Foundation
import IOKit.hid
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

/// Optional TCC probe surface for sources that still expose injectable trust in tests.
public protocol MacroAccessibilityProbe: AnyObject {
    func isAccessibilityTrusted() -> Bool
    func isInputMonitoringTrusted() -> Bool
    func requestAccessibilityAccess() -> Bool
}

public extension MacroAccessibilityProbe {
    func isInputMonitoringTrusted() -> Bool {
        IOHIDCheckAccess(kIOHIDRequestTypeListenEvent) == kIOHIDAccessTypeGranted
    }

    func requestAccessibilityAccess() -> Bool {
        isAccessibilityTrusted()
    }
}

/// Production macOS `CGEventTap` listener supporting selective swallowing of explicitly bound global
/// shortcuts (never blocking normal typing) with fail-closed Accessibility & Input Monitoring checks.
public final class CGEventTapHotkeySource: GlobalHotkeySource, MacroAccessibilityProbe {
    public typealias TrustChecker = @Sendable () -> Bool

    private let trustChecker: TrustChecker
    private let inputMonitoringChecker: TrustChecker
    private let accessibilityPrompter: TrustChecker
    private let clock: MacroClock
    private let lock = NSLock()
    private var tapPort: CFMachPort?
    private var runLoopSource: CFRunLoopSource?
    private var activeRunLoop: CFRunLoop?
    private var retainedBox: Unmanaged<CallbackBox>?
    private var swallowedShortcuts: Set<GlobalShortcutMatch> = []

    /// Tags keys we re-post so this tap never treats them as a new press.
    public static let repostedEventMarker: Int64 = 0x4F774F52

    private final class CallbackBox: @unchecked Sendable {
        let clock: MacroClock
        let handler: @Sendable (UnifiedInputEvent) -> Void
        let swallowLock = NSLock()
        var swallowed: Set<GlobalShortcutMatch>
        var tapPort: CFMachPort?

        init(
            clock: MacroClock,
            handler: @escaping @Sendable (UnifiedInputEvent) -> Void,
            swallowed: Set<GlobalShortcutMatch>
        ) {
            self.clock = clock
            self.handler = handler
            self.swallowed = swallowed
        }

        func setSwallowed(_ shortcuts: Set<GlobalShortcutMatch>) {
            swallowLock.lock()
            swallowed = shortcuts
            swallowLock.unlock()
        }

        func shouldSwallow(canonicalKey: String, rawVkKey: String, modifiers: Set<String>) -> Bool {
            swallowLock.lock()
            defer { swallowLock.unlock() }
            guard !swallowed.isEmpty else { return false }
            if swallowed.contains(GlobalShortcutMatch(key: canonicalKey, modifiers: modifiers)) {
                return true
            }
            return swallowed.contains(GlobalShortcutMatch(key: rawVkKey, modifiers: modifiers))
        }
    }

    public init(
        clock: MacroClock = UptimeClock(),
        trustChecker: @escaping TrustChecker = { AXIsProcessTrusted() },
        inputMonitoringChecker: @escaping TrustChecker = {
            IOHIDCheckAccess(kIOHIDRequestTypeListenEvent) == kIOHIDAccessTypeGranted
        },
        accessibilityPrompter: @escaping TrustChecker = {
            AXIsProcessTrustedWithOptions(["AXTrustedCheckOptionPrompt": true] as CFDictionary)
        }
    ) {
        self.clock = clock
        self.trustChecker = trustChecker
        self.inputMonitoringChecker = inputMonitoringChecker
        self.accessibilityPrompter = accessibilityPrompter
    }

    /// Mock-safe initializer: callers injecting a custom `trustChecker` default `accessibilityPrompter`
    /// to `trustChecker` so headless tests can never trigger a live OS TCC prompt.
    public convenience init(
        clock: MacroClock = UptimeClock(),
        trustChecker: @escaping TrustChecker,
        inputMonitoringChecker: @escaping TrustChecker = {
            IOHIDCheckAccess(kIOHIDRequestTypeListenEvent) == kIOHIDAccessTypeGranted
        }
    ) {
        self.init(
            clock: clock,
            trustChecker: trustChecker,
            inputMonitoringChecker: inputMonitoringChecker,
            accessibilityPrompter: trustChecker
        )
    }

    deinit {
        stop()
    }

    public func isAccessibilityTrusted() -> Bool {
        trustChecker()
    }

    public func isInputMonitoringTrusted() -> Bool {
        inputMonitoringChecker()
    }

    public func requestAccessibilityAccess() -> Bool {
        accessibilityPrompter()
    }

    /// Updates the set of explicitly bound global shortcuts that `CGEventTap` may selectively swallow.
    /// Normal typing and any key combination not in `shortcuts` are ALWAYS passed through untouched.
    public func updateSwallowedShortcuts(_ shortcuts: Set<GlobalShortcutMatch>) {
        lock.lock()
        swallowedShortcuts = shortcuts
        let box = retainedBox?.takeUnretainedValue()
        lock.unlock()
        box?.setSwallowed(shortcuts)
    }

    /// Pure helper evaluating whether a key event matches the active selective-swallow table.
    public func shouldSwallow(key: String, modifiers: Set<String>) -> Bool {
        lock.lock()
        let current = swallowedShortcuts
        lock.unlock()
        guard !current.isEmpty else { return false }
        return current.contains(GlobalShortcutMatch(key: key, modifiers: modifiers))
    }

    public func start(handler: @escaping @Sendable (UnifiedInputEvent) -> Void) throws {
        // Tear down any existing tap first so repeated start() never leaks ports or frees an active box.
        stop()

        // Fail closed when macOS Accessibility permissions are missing (AGENTS.md §2).
        guard trustChecker() else {
            throw GlobalHotkeyError.accessibilityPermissionDenied
        }

        lock.lock()
        let initialSwallowed = swallowedShortcuts
        lock.unlock()

        let box = CallbackBox(clock: clock, handler: handler, swallowed: initialSwallowed)
        let retained = Unmanaged.passRetained(box)
        let userInfo = retained.toOpaque()
        let mask: CGEventMask = (1 << CGEventType.keyDown.rawValue) | (1 << CGEventType.keyUp.rawValue)

        let callback: CGEventTapCallBack = { _, type, event, refcon in
            guard let refcon else { return Unmanaged.passUnretained(event) }
            let box = Unmanaged<CallbackBox>.fromOpaque(refcon).takeUnretainedValue()
            if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
                if let port = box.tapPort {
                    CGEvent.tapEnable(tap: port, enable: true)
                }
                return Unmanaged.passUnretained(event)
            }
            if type == .keyDown || type == .keyUp,
                event.getIntegerValueField(.eventSourceUserData) != CGEventTapHotkeySource.repostedEventMarker
            {
                let keyCode = event.getIntegerValueField(.keyboardEventKeycode)
                let rawVkKey = "vk_\(keyCode)"
                let canonicalKey = UInt16(exactly: keyCode)
                    .flatMap { KeyCodeMap.canonicalKey(fromMacKeyCode: $0) } ?? rawVkKey
                let mods = CGEventTapHotkeySource.extractModifiers(event.flags)
                let unified = UnifiedInputEvent(
                    source: .globalHotkey,
                    key: canonicalKey,
                    modifiers: mods,
                    phase: (type == .keyDown) ? .down : .up,
                    timestampMs: box.clock.nowMs()
                )
                box.handler(unified)
                if box.shouldSwallow(canonicalKey: canonicalKey, rawVkKey: rawVkKey, modifiers: mods) {
                    return nil
                }
            }
            return Unmanaged.passUnretained(event)
        }

        // Prefer `.defaultTap` so explicitly bound global shortcuts can be selectively swallowed
        // (unmatched keys always pass through); fall back to `.listenOnly` if `.defaultTap` fails.
        let createdPort = CGEvent.tapCreate(
            tap: .cgSessionEventTap,
            place: .headInsertEventTap,
            options: .defaultTap,
            eventsOfInterest: mask,
            callback: callback,
            userInfo: userInfo
        ) ?? CGEvent.tapCreate(
            tap: .cgSessionEventTap,
            place: .headInsertEventTap,
            options: .listenOnly,
            eventsOfInterest: mask,
            callback: callback,
            userInfo: userInfo
        )

        guard let port = createdPort else {
            retained.release()
            throw GlobalHotkeyError.eventTapCreationFailed
        }

        guard let source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, port, 0) else {
            CFMachPortInvalidate(port)
            retained.release()
            throw GlobalHotkeyError.eventTapCreationFailed
        }

        box.tapPort = port
        let currentRunLoop = CFRunLoopGetCurrent()

        lock.lock()
        self.retainedBox = retained
        self.tapPort = port
        self.runLoopSource = source
        self.activeRunLoop = currentRunLoop
        lock.unlock()

        CFRunLoopAddSource(currentRunLoop, source, .commonModes)
        CGEvent.tapEnable(tap: port, enable: true)
    }

    public func stop() {
        lock.lock()
        let port = tapPort
        let source = runLoopSource
        let runLoop = activeRunLoop
        let boxRef = retainedBox
        tapPort = nil
        runLoopSource = nil
        activeRunLoop = nil
        retainedBox = nil
        lock.unlock()

        // Disable, invalidate, and detach from RunLoop BEFORE releasing retained CallbackBox.
        if let port {
            CGEvent.tapEnable(tap: port, enable: false)
            CFMachPortInvalidate(port)
        }
        if let source, let runLoop {
            CFRunLoopRemoveSource(runLoop, source, .commonModes)
        }
        if let boxRef {
            boxRef.takeUnretainedValue().tapPort = nil
            boxRef.release()
        }
    }

    static func extractModifiers(_ flags: CGEventFlags) -> Set<String> {
        var result = Set<String>()
        if flags.contains(.maskCommand) { result.insert("cmd") }
        if flags.contains(.maskShift) { result.insert("shift") }
        if flags.contains(.maskAlternate) { result.insert("alt") }
        if flags.contains(.maskControl) { result.insert("ctrl") }
        return result
    }
}
