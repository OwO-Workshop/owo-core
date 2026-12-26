import Foundation

/// Snapshot of press-to-record capture state exposed via `macros.capture_start` / `macros.capture_stop` / `macros.status`.
public struct KeybindCaptureStatus: Codable, Sendable, Equatable {
    public let active: Bool
    public let captured: KeybindTrigger?
    public let startedAtMs: UInt64?

    enum CodingKeys: String, CodingKey {
        case active
        case captured
        case startedAtMs = "started_at_ms"
    }

    public init(active: Bool, captured: KeybindTrigger? = nil, startedAtMs: UInt64? = nil) {
        self.active = active
        self.captured = captured
        self.startedAtMs = startedAtMs
    }
}

/// Thread-safe one-shot press-to-record controller spanning USB HID keypads and global `CGEventTap`.
/// Auto-scopes to `.device` when pressed on Wooting UwU or any external USB HID keypad, and `.global`
/// for main-keyboard shortcuts.
public final class KeybindCaptureController: @unchecked Sendable {
    public static let defaultTimeoutMs: UInt64 = 15_000
    public typealias CaptureHandler = @Sendable (KeybindTrigger) -> Void

    private let lock = NSLock()
    private var active: Bool = false
    private var startedAtMs: UInt64?
    private var deadlineMs: UInt64?
    private var lastCaptured: KeybindTrigger?
    private var onCaptured: CaptureHandler?

    public init() {}

    public var isCapturing: Bool {
        lock.lock()
        defer { lock.unlock() }
        return active
    }

    public func status() -> KeybindCaptureStatus {
        lock.lock()
        defer { lock.unlock() }
        return KeybindCaptureStatus(active: active, captured: lastCaptured, startedAtMs: startedAtMs)
    }

    /// Arms one-shot press-to-record capture until the next non-modifier keydown or `timeoutMs` elapses.
    @discardableResult
    public func startCapture(
        nowMs: UInt64,
        timeoutMs: UInt64 = KeybindCaptureController.defaultTimeoutMs,
        onCaptured: CaptureHandler? = nil
    ) -> KeybindCaptureStatus {
        lock.lock()
        active = true
        startedAtMs = nowMs
        let (sum, ov) = nowMs.addingReportingOverflow(timeoutMs)
        deadlineMs = ov ? UInt64.max : sum
        lastCaptured = nil
        self.onCaptured = onCaptured
        let snap = KeybindCaptureStatus(active: true, captured: nil, startedAtMs: nowMs)
        lock.unlock()
        return snap
    }

    /// Cancels any in-flight capture and returns the final capture status.
    @discardableResult
    public func stopCapture() -> KeybindCaptureStatus {
        lock.lock()
        active = false
        startedAtMs = nil
        deadlineMs = nil
        onCaptured = nil
        let snap = KeybindCaptureStatus(active: false, captured: lastCaptured, startedAtMs: nil)
        lock.unlock()
        return snap
    }

    /// Expires an active capture session if `nowMs` has passed its timeout deadline.
    public func tick(nowMs: UInt64) {
        lock.lock()
        if active, let deadline = deadlineMs, nowMs >= deadline {
            active = false
            startedAtMs = nil
            deadlineMs = nil
            onCaptured = nil
        }
        lock.unlock()
    }

    /// Returns milliseconds remaining until an active capture session times out relative to `nowMs`
    /// (`0` if already expired, `nil` when capture is inactive).
    public func nextDeadlineMs(nowMs: UInt64) -> UInt64? {
        lock.lock()
        defer { lock.unlock() }
        guard active, let deadline = deadlineMs else { return nil }
        return deadline > nowMs ? (deadline - nowMs) : 0
    }

    /// Intercepts an incoming `UnifiedInputEvent` when press-to-record is active.
    /// Returns `true` if the event was consumed by capture (suppressing normal macro dispatch).
    public func intercept(_ event: UnifiedInputEvent) -> Bool {
        var callback: CaptureHandler?
        var capturedTrigger: KeybindTrigger?

        lock.lock()
        guard active else {
            lock.unlock()
            return false
        }
        if let deadline = deadlineMs, event.timestampMs >= deadline {
            active = false
            startedAtMs = nil
            deadlineMs = nil
            onCaptured = nil
            lock.unlock()
            return false
        }

        // Consume key-up events while capture is active without finalizing.
        guard event.phase == .down else {
            lock.unlock()
            return true
        }

        let canonicalKey = KeyCodeMap.normalizeKey(event.key)
        // Ignore pure modifier presses (wait for the primary key).
        guard !canonicalKey.isEmpty, !KeyCodeMap.isModifierKey(canonicalKey) else {
            lock.unlock()
            return true
        }

        let isDeviceEvent = event.source == .hidKeypad || event.deviceVid != nil
        let trigger: KeybindTrigger
        if isDeviceEvent {
            trigger = KeybindTrigger(
                scope: .device,
                deviceVid: event.deviceVid,
                devicePid: event.devicePid,
                deviceName: event.deviceName,
                key: canonicalKey,
                modifiers: event.modifiers,
                gesture: .singleTap
            )
        } else {
            trigger = KeybindTrigger(
                scope: .global,
                deviceVid: nil,
                devicePid: nil,
                deviceName: nil,
                key: canonicalKey,
                modifiers: event.modifiers,
                gesture: .singleTap
            )
        }

        lastCaptured = trigger
        active = false
        startedAtMs = nil
        deadlineMs = nil
        callback = onCaptured
        onCaptured = nil
        capturedTrigger = trigger
        lock.unlock()

        if let callback, let capturedTrigger {
            callback(capturedTrigger)
        }
        return true
    }
}
