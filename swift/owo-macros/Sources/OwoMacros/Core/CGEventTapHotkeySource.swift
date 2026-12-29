import ApplicationServices
import CoreGraphics
import Foundation
import IOKit.hid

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
/// shortcuts (never blocking normal typing) with fail-closed Accessibility checks.
public final class CGEventTapHotkeySource: GlobalHotkeySource {
    public typealias TrustChecker = @Sendable () -> Bool

    private let trustChecker: TrustChecker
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
        trustChecker: @escaping TrustChecker = { AXIsProcessTrusted() }
    ) {
        self.clock = clock
        self.trustChecker = trustChecker
    }

    deinit {
        stop()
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
