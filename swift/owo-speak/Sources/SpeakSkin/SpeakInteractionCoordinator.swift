import AppKit
import ApplicationServices
import CoreGraphics
import Foundation
import OwoCtlSwift
import OwoSpeakCore

/// Main-actor one-shot timer factory returning a cancellation closure (reused by `SpeakPanelHost` hover-exit grace timer).
public typealias SpeakMainTimerFactory = @MainActor (_ delay: TimeInterval, _ action: @escaping @MainActor () -> Void) -> @MainActor () -> Void

/// Non-isolated dispatch, timer, thread, and callback-bridge helpers so `@MainActor` UI setup
/// never forms `@MainActor`-isolated closures that execute on background queues under Swift 6.
public enum SpeakDetachedDispatch {
    public static func async(
        on queue: DispatchQueue,
        _ work: @escaping @Sendable () -> Void
    ) {
        queue.async(execute: work)
    }

    public static func makeRepeatingTimer(
        on queue: DispatchQueue,
        intervalMs: Int,
        handler: @escaping @Sendable () -> Void
    ) -> DispatchSourceTimer {
        let clampedMs = max(1, intervalMs)
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + .milliseconds(clampedMs), repeating: .milliseconds(clampedMs))
        timer.setEventHandler(handler: handler)
        timer.resume()
        return timer
    }

    @discardableResult
    public static func startThread(
        name: String,
        _ work: @escaping @Sendable () -> Void
    ) -> Thread {
        let thread = Thread {
            work()
        }
        thread.name = name
        thread.start()
        return thread
    }

    public static func makeMainRepeatingTimer(
        intervalMs: Int,
        handler: @escaping @MainActor @Sendable () -> Void
    ) -> DispatchSourceTimer {
        let clampedMs = max(1, intervalMs)
        let timer = DispatchSource.makeTimerSource(queue: .main)
        timer.schedule(deadline: .now() + .milliseconds(clampedMs), repeating: .milliseconds(clampedMs))
        timer.setEventHandler {
            MainActor.assumeIsolated {
                handler()
            }
        }
        timer.resume()
        return timer
    }

    @MainActor
    public static func defaultMainTimerFactory(
        delay: TimeInterval,
        action: @escaping @MainActor () -> Void
    ) -> @MainActor () -> Void {
        let item = DispatchWorkItem {
            MainActor.assumeIsolated {
                action()
            }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + delay, execute: item)
        return {
            item.cancel()
        }
    }

    public static func bridgeToMainActor(
        _ onMain: @escaping @MainActor @Sendable () -> Void
    ) -> @Sendable () -> Void {
        {
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    onMain()
                }
            }
        }
    }

    public static func bridgeToMainActor<T>(
        _ onMain: @escaping @MainActor @Sendable () -> Void
    ) -> @Sendable (T) -> Void {
        { _ in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    onMain()
                }
            }
        }
    }

    public static func bridgeToMainActorValue<T: Sendable>(
        _ onMain: @escaping @MainActor @Sendable (T) -> Void
    ) -> @Sendable (T) -> Void {
        { value in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    onMain(value)
                }
            }
        }
    }
}

// MARK: - Injectable Timer Scheduler & Lifecycle Timer Controller

/// Cancellable handle returned by `SpeakTimerScheduler`.
public protocol SpeakTimerHandle: AnyObject, Sendable {
    func cancel()
}

/// Injectable timer scheduler powering `SpeakLifecycleTimerController` and pending Fn double-tap timeouts
/// uniformly across headless, window, and deterministic `ManualSpeakClock` test modes.
public protocol SpeakTimerScheduler: Sendable {
    func scheduleOnce(afterMs delayMs: UInt64, handler: @escaping @Sendable () -> Void) -> any SpeakTimerHandle
    func scheduleRepeating(everyMs intervalMs: UInt64, handler: @escaping @Sendable () -> Void) -> any SpeakTimerHandle
}

/// Production `DispatchSourceTimer`-backed `SpeakTimerScheduler` (runs at 0 Hz when no timers are armed).
public final class DispatchSpeakTimerScheduler: SpeakTimerScheduler, @unchecked Sendable {
    private final class Handle: SpeakTimerHandle, @unchecked Sendable {
        private let lock = NSLock()
        private var timer: DispatchSourceTimer?

        init(timer: DispatchSourceTimer) {
            self.timer = timer
        }

        func cancel() {
            let active: DispatchSourceTimer? = lock.withLock {
                let current = timer
                timer = nil
                return current
            }
            active?.cancel()
        }

        deinit {
            cancel()
        }
    }

    private let queue: DispatchQueue

    public init(queue: DispatchQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.lifecycle-timers")) {
        self.queue = queue
    }

    public func scheduleOnce(afterMs delayMs: UInt64, handler: @escaping @Sendable () -> Void) -> any SpeakTimerHandle {
        let timer = DispatchSource.makeTimerSource(queue: queue)
        let clampedMs = Int(min(delayMs, UInt64(Int.max / 2)))
        timer.schedule(deadline: .now() + .milliseconds(max(1, clampedMs)), repeating: .never)
        timer.setEventHandler(handler: handler)
        timer.resume()
        return Handle(timer: timer)
    }

    public func scheduleRepeating(everyMs intervalMs: UInt64, handler: @escaping @Sendable () -> Void) -> any SpeakTimerHandle {
        let clampedMs = Int(max(1, min(intervalMs, UInt64(Int.max / 2))))
        let timer = SpeakDetachedDispatch.makeRepeatingTimer(on: queue, intervalMs: clampedMs, handler: handler)
        return Handle(timer: timer)
    }
}

/// Unified `SpeakClock`-driven lifecycle timer engine:
/// - Runs 50 ms listening ticks ONLY while `.listening` (strictly 0 active timers while `.idle` or `.transcribing`).
/// - Schedules `.done` (1.8 s) and `.error` (5.0 s) auto-reset uniformly across headless, window, and test modes.
/// - Cancels pending terminal resets immediately when a newer session starts.
public final class SpeakLifecycleTimerController: @unchecked Sendable {
    public static let defaultListeningTickIntervalMs: UInt64 = 50
    public static let defaultDoneResetDelayMs: UInt64 = 1_800
    public static let defaultErrorResetDelayMs: UInt64 = 5_000

    private enum TerminalResetKind: Equatable {
        case done
        case error
    }

    private let lock = NSLock()
    private let clock: any SpeakClock
    private let scheduler: any SpeakTimerScheduler
    public let listeningTickIntervalMs: UInt64
    public let doneResetDelayMs: UInt64
    public let errorResetDelayMs: UInt64
    private let onListeningTick: @Sendable () -> Void
    private let onResetTerminalState: @Sendable () -> Void

    private var listeningTickHandle: (any SpeakTimerHandle)?
    private var terminalResetHandle: (any SpeakTimerHandle)?
    private var terminalResetKind: TerminalResetKind?
    private var terminalResetDeadlineMs: UInt64?
    private var terminalResetGeneration: UInt64 = 0
    private var stopped = false

    public init(
        clock: any SpeakClock,
        scheduler: any SpeakTimerScheduler = DispatchSpeakTimerScheduler(),
        listeningTickIntervalMs: UInt64 = SpeakLifecycleTimerController.defaultListeningTickIntervalMs,
        doneResetDelayMs: UInt64 = SpeakLifecycleTimerController.defaultDoneResetDelayMs,
        errorResetDelayMs: UInt64 = SpeakLifecycleTimerController.defaultErrorResetDelayMs,
        onListeningTick: @escaping @Sendable () -> Void,
        onResetTerminalState: @escaping @Sendable () -> Void
    ) {
        self.clock = clock
        self.scheduler = scheduler
        self.listeningTickIntervalMs = listeningTickIntervalMs
        self.doneResetDelayMs = doneResetDelayMs
        self.errorResetDelayMs = errorResetDelayMs
        self.onListeningTick = onListeningTick
        self.onResetTerminalState = onResetTerminalState
    }

    deinit {
        stop()
    }

    public var isListeningTickActive: Bool {
        lock.withLock { listeningTickHandle != nil }
    }

    public var hasPendingTerminalReset: Bool {
        lock.withLock { terminalResetHandle != nil }
    }

    public var activeTimerCount: Int {
        lock.withLock { (listeningTickHandle != nil ? 1 : 0) + (terminalResetHandle != nil ? 1 : 0) }
    }

    /// Synchronizes active timers to the authoritative `SpeakState`.
    public func syncState(_ state: SpeakState) {
        let toCancel: [any SpeakTimerHandle] = lock.withLock {
            guard !stopped else { return [] }
            var cancelled: [any SpeakTimerHandle] = []

            if state.isListening {
                if let handle = terminalResetHandle {
                    terminalResetHandle = nil
                    terminalResetKind = nil
                    terminalResetDeadlineMs = nil
                    terminalResetGeneration &+= 1
                    cancelled.append(handle)
                }
                if listeningTickHandle == nil {
                    listeningTickHandle = scheduler.scheduleRepeating(everyMs: listeningTickIntervalMs) { [weak self] in
                        guard let self else { return }
                        let active = self.lock.withLock { !self.stopped && self.listeningTickHandle != nil }
                        guard active else { return }
                        self.onListeningTick()
                    }
                }
                return cancelled
            }

            if let tick = listeningTickHandle {
                listeningTickHandle = nil
                cancelled.append(tick)
            }

            let targetKind: TerminalResetKind?
            let delayMs: UInt64
            switch state {
            case .done:
                targetKind = .done
                delayMs = doneResetDelayMs
            case .error:
                targetKind = .error
                delayMs = errorResetDelayMs
            case .idle, .transcribing, .listening:
                targetKind = nil
                delayMs = 0
            }

            guard let targetKind else {
                if let handle = terminalResetHandle {
                    terminalResetHandle = nil
                    terminalResetKind = nil
                    terminalResetDeadlineMs = nil
                    terminalResetGeneration &+= 1
                    cancelled.append(handle)
                }
                return cancelled
            }

            if terminalResetKind == targetKind, terminalResetHandle != nil {
                return cancelled
            }

            if let handle = terminalResetHandle {
                terminalResetHandle = nil
                cancelled.append(handle)
            }

            terminalResetGeneration &+= 1
            let expectedGen = terminalResetGeneration
            let nowMs = clock.nowMs()
            let (deadline, overflow) = nowMs.addingReportingOverflow(delayMs)
            terminalResetKind = targetKind
            terminalResetDeadlineMs = overflow ? UInt64.max : deadline
            terminalResetHandle = scheduleTerminalOneShotLocked(delayMs: delayMs, expectedGen: expectedGen)
            return cancelled
        }

        for handle in toCancel {
            handle.cancel()
        }
    }

    /// Evaluates any pending terminal reset deadline against `clock.nowMs()` (used by `ManualSpeakClock` / `advance_ms`).
    @discardableResult
    public func evaluateDeadlines(onReset overrideReset: (() -> Void)? = nil) -> Bool {
        let (shouldReset, cancelled): (Bool, (any SpeakTimerHandle)?) = lock.withLock {
            guard !stopped,
                  let deadline = terminalResetDeadlineMs,
                  clock.nowMs() >= deadline
            else {
                return (false, nil)
            }
            let handle = terminalResetHandle
            terminalResetHandle = nil
            terminalResetKind = nil
            terminalResetDeadlineMs = nil
            terminalResetGeneration &+= 1
            return (true, handle)
        }
        cancelled?.cancel()
        if shouldReset {
            if let overrideReset {
                overrideReset()
            } else {
                onResetTerminalState()
            }
        }
        return shouldReset
    }

    public func stop() {
        let toCancel: [any SpeakTimerHandle] = lock.withLock {
            stopped = true
            terminalResetGeneration &+= 1
            terminalResetKind = nil
            terminalResetDeadlineMs = nil
            var cancelled: [any SpeakTimerHandle] = []
            if let tick = listeningTickHandle {
                listeningTickHandle = nil
                cancelled.append(tick)
            }
            if let reset = terminalResetHandle {
                terminalResetHandle = nil
                cancelled.append(reset)
            }
            return cancelled
        }
        for handle in toCancel {
            handle.cancel()
        }
    }

    private func scheduleTerminalOneShotLocked(delayMs: UInt64, expectedGen: UInt64) -> any SpeakTimerHandle {
        scheduler.scheduleOnce(afterMs: delayMs) { [weak self] in
            self?.handleTerminalTimerFired(expectedGen: expectedGen)
        }
    }

    private func handleTerminalTimerFired(expectedGen: UInt64) {
        enum Decision {
            case ignore
            case reset((any SpeakTimerHandle)?)
            case rescheduled((any SpeakTimerHandle)?)
        }

        let decision: Decision = lock.withLock {
            guard !stopped, terminalResetGeneration == expectedGen else {
                return .ignore
            }
            let firedHandle = terminalResetHandle
            let nowMs = clock.nowMs()
            if let deadline = terminalResetDeadlineMs, nowMs < deadline {
                // Reschedule if the OS timer fired slightly ahead of `clock.nowMs()`.
                let remaining = deadline - nowMs
                terminalResetHandle = scheduleTerminalOneShotLocked(delayMs: remaining, expectedGen: expectedGen)
                return .rescheduled(firedHandle)
            }
            terminalResetGeneration &+= 1
            terminalResetHandle = nil
            terminalResetKind = nil
            terminalResetDeadlineMs = nil
            return .reset(firedHandle)
        }

        switch decision {
        case .ignore:
            break
        case .rescheduled(let old):
            old?.cancel()
        case .reset(let old):
            old?.cancel()
            onResetTerminalState()
        }
    }
}

// MARK: - Honest Transcript Delivery Adapter

/// Verified outcome of clipboard copy and optional synthetic `Cmd+V` auto-paste.
public struct TranscriptDeliveryOutcome: Sendable, Equatable {
    public let copiedToClipboard: Bool
    public let inserted: Bool
    public let accessibilityTrusted: Bool
    public let pasteAttempted: Bool

    public init(
        copiedToClipboard: Bool,
        inserted: Bool,
        accessibilityTrusted: Bool,
        pasteAttempted: Bool
    ) {
        self.copiedToClipboard = copiedToClipboard
        self.inserted = inserted
        self.accessibilityTrusted = accessibilityTrusted
        self.pasteAttempted = pasteAttempted
    }
}

/// Protocol-backed delivery seam replacing the blind 40 ms `asyncAfter` + premature `inserted: true` lie.
public protocol TranscriptDeliveryAdapter: Sendable {
    func deliver(text: String, autoPaste: Bool) -> TranscriptDeliveryOutcome
}

/// Live macOS delivery adapter that verifies `NSPasteboard.setString` + `changeCount` commitment,
/// Accessibility trust, and `CGEvent` `Cmd+V` synthesis synchronously before reporting `inserted: true`.
public final class MacOSTranscriptDeliveryAdapter: TranscriptDeliveryAdapter, @unchecked Sendable {
    private let writeClipboard: @Sendable (String) -> Bool
    private let isAccessibilityTrusted: @Sendable () -> Bool
    private let postCmdV: @Sendable () -> Bool
    private let onWarning: (@Sendable (String) -> Void)?

    public init(
        writeClipboard: @escaping @Sendable (String) -> Bool = MacOSTranscriptDeliveryAdapter.defaultWriteClipboard,
        isAccessibilityTrusted: @escaping @Sendable () -> Bool = { AXIsProcessTrusted() },
        postCmdV: @escaping @Sendable () -> Bool = MacOSTranscriptDeliveryAdapter.defaultPostCmdV,
        onWarning: (@Sendable (String) -> Void)? = nil
    ) {
        self.writeClipboard = writeClipboard
        self.isAccessibilityTrusted = isAccessibilityTrusted
        self.postCmdV = postCmdV
        self.onWarning = onWarning
    }

    public func deliver(text: String, autoPaste: Bool) -> TranscriptDeliveryOutcome {
        let trusted = isAccessibilityTrusted()
        guard writeClipboard(text) else {
            onWarning?("Warning: owo-speak failed to copy transcript to clipboard.")
            return TranscriptDeliveryOutcome(
                copiedToClipboard: false,
                inserted: false,
                accessibilityTrusted: trusted,
                pasteAttempted: false
            )
        }
        guard autoPaste else {
            return TranscriptDeliveryOutcome(
                copiedToClipboard: true,
                inserted: false,
                accessibilityTrusted: trusted,
                pasteAttempted: false
            )
        }
        guard trusted else {
            return TranscriptDeliveryOutcome(
                copiedToClipboard: true,
                inserted: false,
                accessibilityTrusted: false,
                pasteAttempted: false
            )
        }
        let posted = postCmdV()
        if !posted {
            onWarning?("Warning: owo-speak failed to synthesize Cmd+V for auto-paste.")
        }
        return TranscriptDeliveryOutcome(
            copiedToClipboard: true,
            inserted: posted,
            accessibilityTrusted: true,
            pasteAttempted: true
        )
    }

    public static func defaultWriteClipboard(_ text: String) -> Bool {
        let pasteboard = NSPasteboard.general
        let beforeCount = pasteboard.changeCount
        pasteboard.clearContents()
        guard pasteboard.setString(text, forType: .string) else {
            return false
        }
        return pasteboard.changeCount != beforeCount && pasteboard.string(forType: .string) == text
    }

    public static func defaultPostCmdV() -> Bool {
        // Use `.privateState` so physically held Option/Shift keys cannot bleed into synthetic Cmd+V.
        guard let source = CGEventSource(stateID: .privateState),
              let keyDown = CGEvent(keyboardEventSource: source, virtualKey: 9, keyDown: true),
              let keyUp = CGEvent(keyboardEventSource: source, virtualKey: 9, keyDown: false)
        else {
            return false
        }
        keyDown.flags = .maskCommand
        keyUp.flags = .maskCommand
        keyDown.post(tap: .cghidEventTap)
        keyUp.post(tap: .cghidEventTap)
        return true
    }
}

// MARK: - Hotkey State Machine & Thin OS Adapter

/// Action emitted by `LiveHotkeyStateMachine` for global/local keyboard dictation and meeting triggers.
public enum LiveHotkeyAction: Sendable, Equatable {
    case none
    case startDictation(trigger: String)
    case stopDictation
    case cancelDictation
    case toggleMeeting(trigger: String)
}

/// Decision emitted for a `keyDown` event, pairing the controller action with whether `CGEventTap` must swallow the event.
public struct LiveHotkeyDecision: Sendable, Equatable {
    public let action: LiveHotkeyAction
    public let shouldConsume: Bool

    public init(action: LiveHotkeyAction, shouldConsume: Bool) {
        self.action = action
        self.shouldConsume = shouldConsume
    }
}

/// Pure, testable push-to-talk (`Fn` hold), double-tap `Fn` / `⌘⇧D` hands-free toggle, triple-tap `Fn` meeting toggle, and `Esc` cancel state machine.
public struct LiveHotkeyStateMachine: Sendable, Equatable {
    public static let fnKeyCode: UInt16 = 63
    /// `D`: ⌘⇧D toggles dictation. ⌘O belongs to OwO Macros, so Speak never touches it.
    public static let dictationKeyCode: UInt16 = 2
    public static let escKeyCode: UInt16 = 53
    public static let defaultMinHoldDurationMs: UInt64 = 180
    public static let defaultDoubleTapWindowMs: UInt64 = 350
    private static let relevantModifiers: NSEvent.ModifierFlags = [.function, .option, .command, .control, .shift]

    private enum Mode: Sendable, Equatable {
        case idle
        case holdFn(pressedAtMs: UInt64)
        case pendingFnDoubleTap(releasedAtMs: UInt64)
        case dictationChordToggle(
            startedAtMs: UInt64?,
            lockedHandsFree: Bool,
            fnSecondTapPressedAtMs: UInt64? = nil,
            fnSecondTapReleasedAtMs: UInt64? = nil
        )
        case meetingActive(fnTapCount: Int, fnPressedAtMs: UInt64?, lastTapReleasedAtMs: UInt64?)
    }

    public let minHoldDurationMs: UInt64
    public let doubleTapWindowMs: UInt64
    private var mode: Mode = .idle

    public init(
        minHoldDurationMs: UInt64 = LiveHotkeyStateMachine.defaultMinHoldDurationMs,
        doubleTapWindowMs: UInt64 = LiveHotkeyStateMachine.defaultDoubleTapWindowMs
    ) {
        self.minHoldDurationMs = minHoldDurationMs
        self.doubleTapWindowMs = doubleTapWindowMs
    }

    public var isLockedHandsFree: Bool {
        if case .dictationChordToggle(_, let locked, _, _) = mode {
            return locked
        }
        return false
    }

    public var isPendingFnDoubleTap: Bool {
        if case .pendingFnDoubleTap = mode {
            return true
        }
        return false
    }

    public var isMeetingActive: Bool {
        if case .meetingActive = mode {
            return true
        }
        return false
    }

    public func pendingFnDoubleTapRemainingMs(nowMs: UInt64) -> UInt64? {
        guard case .pendingFnDoubleTap(let releasedAtMs) = mode else {
            return nil
        }
        if nowMs < releasedAtMs {
            return doubleTapWindowMs
        }
        let elapsedMs = nowMs - releasedAtMs
        return elapsedMs >= doubleTapWindowMs ? 0 : (doubleTapWindowMs - elapsedMs)
    }

    /// Maps `CGEventFlags` onto the `NSEvent.ModifierFlags` bits evaluated by `LiveHotkeyStateMachine`.
    public static func modifierFlags(from cgFlags: CGEventFlags) -> NSEvent.ModifierFlags {
        var flags: NSEvent.ModifierFlags = []
        if cgFlags.contains(.maskCommand) { flags.insert(.command) }
        if cgFlags.contains(.maskShift) { flags.insert(.shift) }
        if cgFlags.contains(.maskAlternate) { flags.insert(.option) }
        if cgFlags.contains(.maskControl) { flags.insert(.control) }
        if cgFlags.contains(.maskSecondaryFn) { flags.insert(.function) }
        return flags
    }

    public mutating func reset() {
        mode = .idle
    }

    public mutating func syncExternalState(isListening: Bool, isMeetingActive: Bool = false) {
        if isMeetingActive {
            if case .meetingActive = mode {
                return
            }
            mode = .meetingActive(fnTapCount: 0, fnPressedAtMs: nil, lastTapReleasedAtMs: nil)
            return
        }
        if isListening {
            switch mode {
            case .idle, .meetingActive:
                mode = .dictationChordToggle(startedAtMs: nil, lockedHandsFree: true)
            case .holdFn, .pendingFnDoubleTap, .dictationChordToggle:
                break
            }
        } else {
            mode = .idle
        }
    }

    public mutating func handlePendingFnDoubleTapTimeout(nowMs: UInt64) -> LiveHotkeyAction {
        guard case .pendingFnDoubleTap(let releasedAtMs) = mode else {
            return .none
        }
        guard nowMs >= releasedAtMs, (nowMs - releasedAtMs) >= doubleTapWindowMs else {
            return .none
        }
        mode = .idle
        return .cancelDictation
    }

    public mutating func handleFlagsChanged(
        keyCode: UInt16,
        modifiers: NSEvent.ModifierFlags,
        nowMs: UInt64
    ) -> LiveHotkeyAction {
        let masked = modifiers.intersection(Self.relevantModifiers)
        // Check `.function` release before keyCode so overlapping modifier events never wedge hold or tap tracking.
        if !masked.contains(.function) {
            switch mode {
            case .holdFn(let pressedAtMs):
                let heldMs = nowMs >= pressedAtMs ? (nowMs - pressedAtMs) : 0
                if heldMs < minHoldDurationMs {
                    guard doubleTapWindowMs > 0 else {
                        mode = .idle
                        return .cancelDictation
                    }
                    // Keep listening active across the double-tap window so a 2nd Fn press locks hands-free without bouncing.
                    mode = .pendingFnDoubleTap(releasedAtMs: nowMs)
                    return .none
                }
                mode = .idle
                return .stopDictation
            case .dictationChordToggle(let startedAtMs, let lockedHandsFree, let secondTapPressedAtMs?, _):
                let heldMs = nowMs >= secondTapPressedAtMs ? (nowMs - secondTapPressedAtMs) : 0
                let secondTapReleasedAtMs: UInt64? =
                    (masked.isEmpty && heldMs < minHoldDurationMs && doubleTapWindowMs > 0) ? nowMs : nil
                mode = .dictationChordToggle(
                    startedAtMs: startedAtMs,
                    lockedHandsFree: lockedHandsFree,
                    fnSecondTapPressedAtMs: nil,
                    fnSecondTapReleasedAtMs: secondTapReleasedAtMs
                )
                return .none
            case .meetingActive(let tapCount, let pressedAtMs?, _):
                let heldMs = nowMs >= pressedAtMs ? (nowMs - pressedAtMs) : 0
                if masked.isEmpty && heldMs < minHoldDurationMs && doubleTapWindowMs > 0 {
                    let nextCount = tapCount + 1
                    if nextCount >= 3 {
                        mode = .idle
                        return .toggleMeeting(trigger: "hotkey:fn_triple")
                    }
                    mode = .meetingActive(
                        fnTapCount: nextCount,
                        fnPressedAtMs: nil,
                        lastTapReleasedAtMs: nowMs
                    )
                } else {
                    mode = .meetingActive(fnTapCount: 0, fnPressedAtMs: nil, lastTapReleasedAtMs: nil)
                }
                return .none
            case .idle, .pendingFnDoubleTap, .dictationChordToggle, .meetingActive:
                break
            }
        }
        if !masked.isEmpty && masked != .function {
            switch mode {
            case .meetingActive:
                mode = .meetingActive(fnTapCount: 0, fnPressedAtMs: nil, lastTapReleasedAtMs: nil)
            case .dictationChordToggle(let startedAtMs, let lockedHandsFree, _, _):
                mode = .dictationChordToggle(startedAtMs: startedAtMs, lockedHandsFree: lockedHandsFree)
            case .idle, .holdFn, .pendingFnDoubleTap:
                break
            }
            return .none
        }
        guard keyCode == Self.fnKeyCode else { return .none }
        if masked == .function {
            switch mode {
            case .idle:
                mode = .holdFn(pressedAtMs: nowMs)
                return .startDictation(trigger: "hotkey:fn_hold")
            case .pendingFnDoubleTap(let releasedAtMs):
                if nowMs >= releasedAtMs, (nowMs - releasedAtMs) <= doubleTapWindowMs {
                    mode = .dictationChordToggle(
                        startedAtMs: nowMs,
                        lockedHandsFree: true,
                        fnSecondTapPressedAtMs: nowMs,
                        fnSecondTapReleasedAtMs: nil
                    )
                    return .none
                }
                mode = .holdFn(pressedAtMs: nowMs)
                return .none
            case .dictationChordToggle(_, let lockedHandsFree, let secondTapPressedAtMs, let secondTapReleasedAtMs)
                where lockedHandsFree:
                guard secondTapPressedAtMs == nil else { return .none }
                if let releasedAtMs = secondTapReleasedAtMs,
                   nowMs >= releasedAtMs,
                   (nowMs - releasedAtMs) <= doubleTapWindowMs
                {
                    mode = .meetingActive(fnTapCount: 0, fnPressedAtMs: nil, lastTapReleasedAtMs: nil)
                    return .toggleMeeting(trigger: "hotkey:fn_triple")
                }
                mode = .idle
                return .stopDictation
            case .meetingActive(let tapCount, let pressedAtMs, let lastTapReleasedAtMs):
                guard pressedAtMs == nil else { return .none }
                let validCount: Int
                if tapCount > 0,
                   let lastRelease = lastTapReleasedAtMs,
                   nowMs >= lastRelease,
                   (nowMs - lastRelease) <= doubleTapWindowMs
                {
                    validCount = tapCount
                } else {
                    validCount = 0
                }
                mode = .meetingActive(fnTapCount: validCount, fnPressedAtMs: nowMs, lastTapReleasedAtMs: nil)
                return .none
            case .holdFn, .dictationChordToggle:
                return .none
            }
        }
        return .none
    }

    public mutating func evaluateKeyDown(
        keyCode: UInt16,
        modifiers: NSEvent.ModifierFlags,
        isRepeat: Bool,
        nowMs: UInt64
    ) -> LiveHotkeyDecision {
        // Active meetings pass Esc, Cmd+Shift+D, and all other keys through without interrupting the recording.
        if case .meetingActive = mode {
            mode = .meetingActive(fnTapCount: 0, fnPressedAtMs: nil, lastTapReleasedAtMs: nil)
            return LiveHotkeyDecision(action: .none, shouldConsume: false)
        }

        let masked = modifiers.intersection(Self.relevantModifiers)

        // Esc cancels active dictation without pasting (only intercepted while listening).
        if keyCode == Self.escKeyCode && masked.isEmpty {
            guard mode != .idle else {
                return LiveHotkeyDecision(action: .none, shouldConsume: false)
            }
            if isRepeat {
                return LiveHotkeyDecision(action: .none, shouldConsume: true)
            }
            mode = .idle
            return LiveHotkeyDecision(action: .cancelDictation, shouldConsume: true)
        }

        // Strict ⌘⇧D interception: plain 'd' and every other D chord (⌘D, ⌘⌥⇧D, etc.) always pass through.
        let isHoldingFn: Bool
        if case .holdFn = mode { isHoldingFn = true } else { isHoldingFn = false }
        let dictationModifiers: NSEvent.ModifierFlags = [.command, .shift]
        let isDictationChord = (keyCode == Self.dictationKeyCode)
            && (masked == dictationModifiers || (isHoldingFn && masked == dictationModifiers.union(.function)))
        guard isDictationChord else {
            if case .dictationChordToggle(let startedAtMs, let lockedHandsFree, _, _) = mode {
                mode = .dictationChordToggle(startedAtMs: startedAtMs, lockedHandsFree: lockedHandsFree)
            }
            return LiveHotkeyDecision(action: .none, shouldConsume: false)
        }

        // Always swallow ⌘⇧D (including repeats and double-tap lock) so the focused app never sees it.
        guard !isRepeat else {
            return LiveHotkeyDecision(action: .none, shouldConsume: true)
        }

        switch mode {
        case .idle:
            mode = .dictationChordToggle(startedAtMs: nowMs, lockedHandsFree: false)
            return LiveHotkeyDecision(action: .startDictation(trigger: "hotkey:cmd_shift_d"), shouldConsume: true)
        case .holdFn, .pendingFnDoubleTap:
            // Promote to hands-free locked toggle so releasing Fn or pending timeout does not cut off dictation.
            mode = .dictationChordToggle(startedAtMs: nowMs, lockedHandsFree: true)
            return LiveHotkeyDecision(action: .none, shouldConsume: true)
        case .dictationChordToggle(let startedAtMs, let lockedHandsFree, _, _):
            // 2nd ⌘⇧D (or 2nd D while holding ⌘⇧) within doubleTapWindowMs locks hands-free instead of immediately stopping.
            if !lockedHandsFree,
               let startMs = startedAtMs,
               nowMs >= startMs,
               (nowMs - startMs) <= doubleTapWindowMs
            {
                mode = .dictationChordToggle(startedAtMs: startMs, lockedHandsFree: true)
                return LiveHotkeyDecision(action: .none, shouldConsume: true)
            }
            mode = .idle
            return LiveHotkeyDecision(action: .stopDictation, shouldConsume: true)
        case .meetingActive:
            return LiveHotkeyDecision(action: .none, shouldConsume: false)
        }
    }

    public mutating func handleKeyDown(
        keyCode: UInt16,
        modifiers: NSEvent.ModifierFlags,
        isRepeat: Bool,
        nowMs: UInt64 = 0
    ) -> LiveHotkeyAction {
        evaluateKeyDown(keyCode: keyCode, modifiers: modifiers, isRepeat: isRepeat, nowMs: nowMs).action
    }
}

/// Thin OS global hotkey adapter owning ONLY `CGEventTap` / `NSEvent` lifecycle, Accessibility trust live-upgrade,
/// and event-consumption return value. All gesture FSM state and action dispatch live in `SpeakInteractionCoordinator`.
@MainActor
public final class LiveHotkeyMonitor {
    private final class TapCallbackBox {
        weak var monitor: LiveHotkeyMonitor?
        var tapPort: CFMachPort?

        init(monitor: LiveHotkeyMonitor) {
            self.monitor = monitor
        }
    }

    private var onEvent: (@MainActor (SpeakInteractionEvent) -> Bool)?
    private var tapPort: CFMachPort?
    private var runLoopSource: CFRunLoopSource?
    private var retainedBox: Unmanaged<TapCallbackBox>?

    private var globalMonitor: Any?
    private var localMonitor: Any?
    private var hasFallbackInstalled = false
    private let trustChecker: @MainActor () -> Bool
    private let customTapInstaller: (@MainActor () -> Bool)?
    private let customFallbackInstaller: (@MainActor () -> Void)?
    private let customFallbackTeardown: (@MainActor () -> Void)?

    public private(set) var isUsingEventTap = false
    public private(set) var isStarted = false

    public init(
        trustChecker: @escaping @MainActor () -> Bool = { AXIsProcessTrusted() },
        eventTapInstaller: (@MainActor () -> Bool)? = nil,
        fallbackInstaller: (@MainActor () -> Void)? = nil,
        fallbackTeardown: (@MainActor () -> Void)? = nil
    ) {
        self.trustChecker = trustChecker
        self.customTapInstaller = eventTapInstaller
        self.customFallbackInstaller = fallbackInstaller
        self.customFallbackTeardown = fallbackTeardown
    }

    @discardableResult
    public func start(
        onEvent: @escaping @MainActor (SpeakInteractionEvent) -> Bool,
        onFallbackWarning: ((String) -> Void)? = nil
    ) -> Bool {
        stop()
        self.onEvent = onEvent
        self.isStarted = true

        let installed = customTapInstaller?() ?? installCGEventTap()
        if installed {
            isUsingEventTap = true
            return true
        }

        isUsingEventTap = false
        onFallbackWarning?(
            "Warning: CGEventTap unavailable (grant Accessibility permission to swallow ⌘⇧D); falling back to NSEvent monitor."
        )
        if let customFallbackInstaller {
            customFallbackInstaller()
        } else {
            installNSEventFallbackMonitors()
        }
        hasFallbackInstalled = true
        return false
    }

    /// Live-upgrades an active `NSEvent` fallback monitor to `CGEventTap` once Accessibility trust is granted,
    /// without dropping the coordinator event handler.
    @discardableResult
    public func upgradeToEventTapIfTrusted() -> Bool {
        guard isStarted, !isUsingEventTap, trustChecker() else {
            return false
        }
        let installed = customTapInstaller?() ?? installCGEventTap()
        guard installed else {
            return false
        }
        teardownNSEventFallbackMonitors()
        isUsingEventTap = true
        return true
    }

    public func stop() {
        if let port = tapPort {
            CGEvent.tapEnable(tap: port, enable: false)
            CFMachPortInvalidate(port)
            tapPort = nil
        }
        if let source = runLoopSource {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), source, .commonModes)
            runLoopSource = nil
        }
        if let boxRef = retainedBox {
            retainedBox = nil
            boxRef.release()
        }
        teardownNSEventFallbackMonitors()
        isUsingEventTap = false
        isStarted = false
        onEvent = nil
    }

    @discardableResult
    public func handleFlagsChanged(keyCode: UInt16, modifiers: NSEvent.ModifierFlags) -> Bool {
        onEvent?(.hotkeyFlagsChanged(keyCode: keyCode, modifiers: modifiers)) ?? false
    }

    @discardableResult
    public func handleKeyDown(
        keyCode: UInt16,
        modifiers: NSEvent.ModifierFlags,
        isRepeat: Bool = false
    ) -> Bool {
        onEvent?(.hotkeyKeyDown(keyCode: keyCode, modifiers: modifiers, isRepeat: isRepeat)) ?? false
    }

    private func teardownNSEventFallbackMonitors() {
        if hasFallbackInstalled {
            hasFallbackInstalled = false
            customFallbackTeardown?()
        }
        if let token = globalMonitor {
            NSEvent.removeMonitor(token)
            globalMonitor = nil
        }
        if let token = localMonitor {
            NSEvent.removeMonitor(token)
            localMonitor = nil
        }
    }

    private func installCGEventTap() -> Bool {
        let box = TapCallbackBox(monitor: self)
        let retained = Unmanaged.passRetained(box)
        let mask: CGEventMask = (1 << CGEventType.keyDown.rawValue) | (1 << CGEventType.flagsChanged.rawValue)

        let callback: CGEventTapCallBack = { _, type, event, refcon in
            guard let refcon else { return Unmanaged.passUnretained(event) }
            let box = Unmanaged<TapCallbackBox>.fromOpaque(refcon).takeUnretainedValue()
            if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
                if let port = box.tapPort {
                    CGEvent.tapEnable(tap: port, enable: true)
                }
                return Unmanaged.passUnretained(event)
            }
            let rawKeyCode = event.getIntegerValueField(.keyboardEventKeycode)
            guard rawKeyCode >= 0, rawKeyCode <= Int64(UInt16.max) else {
                return Unmanaged.passUnretained(event)
            }
            let keyCode = UInt16(rawKeyCode)
            let modifiers = LiveHotkeyStateMachine.modifierFlags(from: event.flags)
            let isRepeat = (type == .keyDown) ? (event.getIntegerValueField(.keyboardEventAutorepeat) != 0) : false

            let shouldConsume = MainActor.assumeIsolated { () -> Bool in
                guard let monitor = box.monitor else { return false }
                switch type {
                case .flagsChanged:
                    return monitor.handleFlagsChanged(keyCode: keyCode, modifiers: modifiers)
                case .keyDown:
                    return monitor.handleKeyDown(keyCode: keyCode, modifiers: modifiers, isRepeat: isRepeat)
                default:
                    return false
                }
            }
            return shouldConsume ? nil : Unmanaged.passUnretained(event)
        }

        guard let port = CGEvent.tapCreate(
            tap: .cgSessionEventTap,
            place: .headInsertEventTap,
            options: .defaultTap,
            eventsOfInterest: mask,
            callback: callback,
            userInfo: retained.toOpaque()
        ) else {
            retained.release()
            return false
        }

        guard let source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, port, 0) else {
            CFMachPortInvalidate(port)
            retained.release()
            return false
        }

        box.tapPort = port
        self.tapPort = port
        self.runLoopSource = source
        self.retainedBox = retained

        CFRunLoopAddSource(CFRunLoopGetMain(), source, .commonModes)
        CGEvent.tapEnable(tap: port, enable: true)
        return true
    }

    private func installNSEventFallbackMonitors() {
        globalMonitor = NSEvent.addGlobalMonitorForEvents(matching: [.flagsChanged, .keyDown]) { [weak self] event in
            let type = event.type
            let keyCode = event.keyCode
            let flags = event.modifierFlags
            let isRepeat = (type == .keyDown) ? event.isARepeat : false
            MainActor.assumeIsolated {
                switch type {
                case .flagsChanged:
                    _ = self?.handleFlagsChanged(keyCode: keyCode, modifiers: flags)
                case .keyDown:
                    _ = self?.handleKeyDown(keyCode: keyCode, modifiers: flags, isRepeat: isRepeat)
                default:
                    break
                }
            }
        }
        localMonitor = NSEvent.addLocalMonitorForEvents(matching: [.flagsChanged, .keyDown]) { [weak self] event in
            let type = event.type
            let keyCode = event.keyCode
            let flags = event.modifierFlags
            let isRepeat = (type == .keyDown) ? event.isARepeat : false
            let consume = MainActor.assumeIsolated { () -> Bool in
                guard let self else { return false }
                switch type {
                case .flagsChanged:
                    return self.handleFlagsChanged(keyCode: keyCode, modifiers: flags)
                case .keyDown:
                    return self.handleKeyDown(keyCode: keyCode, modifiers: flags, isRepeat: isRepeat)
                default:
                    return false
                }
            }
            return consume ? nil : event
        }
    }
}

// MARK: - Unified Interaction Events, Commands & Coordinator

/// Unified interaction event seam feeding OS hotkeys (`LiveHotkeyMonitor`), Pill (`SpeakPanelHost`),
/// Studio (`SpeakStudioViewModel`), Menu Bar (`SpeakStatusItemController`), and `SpeakInputInjector`.
public enum SpeakInteractionEvent: Sendable, Equatable {
    case hotkeyFlagsChanged(keyCode: UInt16, modifiers: NSEvent.ModifierFlags)
    case hotkeyKeyDown(keyCode: UInt16, modifiers: NSEvent.ModifierFlags, isRepeat: Bool)
    case uiStartDictation(target: String)
    case uiStopDictation
    case uiStartMeeting(title: String, target: String)
    case uiStopMeeting
    case uiCancel
    case toggleDictationCommand(target: String)
    case resetTerminalStateToIdle
}

/// Canonical serialized command emitted by `SpeakInteractionCoordinator` onto its action queue.
public enum SpeakCoordinatorCommand: Sendable, Equatable {
    case startDictation(activeTarget: String, language: String)
    case stopDictation
    case cancelDictation
    case toggleDictation(activeTarget: String, language: String)
    case startMeeting(title: String, language: String, promoteFromDictation: Bool)
    case stopMeeting
    case resetTerminalStateToIdle

    public var requiresAudioPermission: Bool {
        switch self {
        case .startDictation, .startMeeting:
            return true
        case .stopDictation, .cancelDictation, .toggleDictation, .stopMeeting, .resetTerminalStateToIdle:
            return false
        }
    }
}

/// Immediate synchronous return value for `SpeakInteractionCoordinator.handle(_:)`.
public struct SpeakInteractionResult: Sendable, Equatable {
    public let command: SpeakCoordinatorCommand?
    public let shouldConsume: Bool
    public let enqueuedEpoch: UInt64?

    public init(command: SpeakCoordinatorCommand?, shouldConsume: Bool, enqueuedEpoch: UInt64?) {
        self.command = command
        self.shouldConsume = shouldConsume
        self.enqueuedEpoch = enqueuedEpoch
    }
}

/// Synchronous execution result for `SpeakInputInjector` (`speak.inject`).
public struct SpeakInteractionSyncResult: Sendable, Equatable {
    public let command: SpeakCoordinatorCommand?
    public let shouldConsume: Bool
    public let lastRecordID: String?

    public init(command: SpeakCoordinatorCommand?, shouldConsume: Bool, lastRecordID: String?) {
        self.command = command
        self.shouldConsume = shouldConsume
        self.lastRecordID = lastRecordID
    }
}

/// Single deep interaction coordinator for OwO Speak owning:
/// - `LiveHotkeyStateMachine` + `SpeakClock`-driven pending Fn double-tap timeout
/// - Serialized outbound action queue + monotonic transition epoch (retiring `#574` manual refcounts)
/// - Unified `SpeakLifecycleTimerController` (0 Hz idle, 50 ms listening ticks, 1.8 s `.done` / 5.0 s `.error` auto-reset)
/// - Testable `TranscriptDeliveryAdapter` (verified clipboard write + AX trust + `CGEvent` readiness)
public final class SpeakInteractionCoordinator: @unchecked Sendable {
    private let stateLock = NSLock()
    public let controller: SpeakController
    public let clock: any SpeakClock
    public let actionQueue: DispatchQueue
    private let timerScheduler: any SpeakTimerScheduler
    public private(set) var lifecycleTimers: SpeakLifecycleTimerController!

    private var hotkeyMachine: LiveHotkeyStateMachine
    private var nextEpoch: UInt64 = 0
    private var completedEpoch: UInt64 = 0
    private var pendingFnTimerGeneration: UInt64 = 0
    private var pendingFnTimerHandle: (any SpeakTimerHandle)?
    private var stopped = false

    private var _configProvider: @Sendable () -> SpeakRuntimeConfig
    private var _actionExecutor: @Sendable (SpeakCoordinatorCommand) throws -> Void
    private var _deliveryAdapter: any TranscriptDeliveryAdapter
    private var _permissionGuard: SpeakActionPermissionGuard?
    private var _onActionError: @Sendable (SpeakCoordinatorCommand, any Error) -> Void
    private var _onAutoPasteAccessibilityMissing: @Sendable (_ isInteractive: Bool) -> Void
    private var _onTickError: @Sendable (any Error) -> Void

    public init(
        controller: SpeakController,
        configProvider: @escaping @Sendable () -> SpeakRuntimeConfig = { .defaultConfig },
        timerScheduler: any SpeakTimerScheduler = DispatchSpeakTimerScheduler(),
        deliveryAdapter: any TranscriptDeliveryAdapter = MacOSTranscriptDeliveryAdapter(),
        actionQueue: DispatchQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.interaction-actions"),
        hotkeyMachine: LiveHotkeyStateMachine = LiveHotkeyStateMachine(),
        listeningTickIntervalMs: UInt64 = SpeakLifecycleTimerController.defaultListeningTickIntervalMs,
        doneResetDelayMs: UInt64 = SpeakLifecycleTimerController.defaultDoneResetDelayMs,
        errorResetDelayMs: UInt64 = SpeakLifecycleTimerController.defaultErrorResetDelayMs,
        actionExecutor: (@Sendable (SpeakCoordinatorCommand) throws -> Void)? = nil,
        onActionError: @escaping @Sendable (SpeakCoordinatorCommand, any Error) -> Void = { _, _ in },
        onAutoPasteAccessibilityMissing: @escaping @Sendable (_ isInteractive: Bool) -> Void = { _ in },
        onTickError: @escaping @Sendable (any Error) -> Void = { _ in }
    ) {
        self.controller = controller
        self.clock = controller.clock
        self.actionQueue = actionQueue
        self.timerScheduler = timerScheduler
        self.hotkeyMachine = hotkeyMachine
        self._configProvider = configProvider
        self._deliveryAdapter = deliveryAdapter
        self._onActionError = onActionError
        self._onAutoPasteAccessibilityMissing = onAutoPasteAccessibilityMissing
        self._onTickError = onTickError
        self._actionExecutor = actionExecutor ?? { [weak controller] command in
            guard let controller else { return }
            _ = try Self.executeDirectly(command, on: controller, context: nil)
        }

        self.lifecycleTimers = SpeakLifecycleTimerController(
            clock: controller.clock,
            scheduler: timerScheduler,
            listeningTickIntervalMs: listeningTickIntervalMs,
            doneResetDelayMs: doneResetDelayMs,
            errorResetDelayMs: errorResetDelayMs,
            onListeningTick: { [weak self] in
                self?.performScheduledListeningTick()
            },
            onResetTerminalState: { [weak self] in
                _ = self?.handle(.resetTerminalStateToIdle)
            }
        )
    }

    deinit {
        stop()
    }

    /// Configures a `SpeakUIActions`-backed executor so UI and hotkey intents route through `owod` (Tier 5 Control Parity).
    public func configureUIActions(
        _ actions: SpeakUIActions,
        onError: (@Sendable (SpeakCoordinatorCommand, any Error) -> Void)? = nil
    ) {
        stateLock.withLock {
            if let onError {
                _onActionError = onError
            }
            let controllerRef = controller
            _actionExecutor = { command in
                switch command {
                case .startDictation(let activeTarget, let language):
                    _ = try actions.call("dictation_start", [
                        "active_target": .string(activeTarget),
                        "language": .string(language),
                    ])
                case .stopDictation:
                    _ = try actions.call("dictation_stop")
                case .cancelDictation:
                    _ = try actions.call("dictation_cancel")
                case .toggleDictation(let activeTarget, let language):
                    _ = try actions.call("dictation_toggle", [
                        "active_target": .string(activeTarget),
                        "language": .string(language),
                    ])
                case .startMeeting(let title, let language, let promoteFromDictation):
                    var args: [String: JSONValue] = [
                        "title": .string(title),
                        "language": .string(language),
                    ]
                    if promoteFromDictation {
                        args["promote_from_dictation"] = .bool(true)
                    }
                    _ = try actions.call("meeting_start", args)
                case .stopMeeting:
                    _ = try actions.call("meeting_stop")
                case .resetTerminalStateToIdle:
                    if !controllerRef.resetDoneToIdleIfNeeded() {
                        _ = controllerRef.resetErrorToIdleIfNeeded()
                    }
                }
            }
        }
    }

    public func configureDelivery(
        adapter: any TranscriptDeliveryAdapter,
        onAutoPasteAccessibilityMissing: (@Sendable (_ isInteractive: Bool) -> Void)? = nil
    ) {
        stateLock.withLock {
            _deliveryAdapter = adapter
            if let onAutoPasteAccessibilityMissing {
                _onAutoPasteAccessibilityMissing = onAutoPasteAccessibilityMissing
            }
        }
    }

    public func setConfigProvider(_ provider: @escaping @Sendable () -> SpeakRuntimeConfig) {
        stateLock.withLock {
            _configProvider = provider
        }
    }

    public func setTickErrorHandler(_ handler: @escaping @Sendable (any Error) -> Void) {
        stateLock.withLock {
            _onTickError = handler
        }
    }

    public var permissionGuard: SpeakActionPermissionGuard? {
        get { stateLock.withLock { _permissionGuard } }
        set { stateLock.withLock { _permissionGuard = newValue } }
    }

    public var isPendingFnDoubleTap: Bool { stateLock.withLock { hotkeyMachine.isPendingFnDoubleTap } }
    public var isLockedHandsFree: Bool { stateLock.withLock { hotkeyMachine.isLockedHandsFree } }
    public var isMeetingActive: Bool { stateLock.withLock { hotkeyMachine.isMeetingActive } }
    public var hasPendingFnDoubleTapTimer: Bool { stateLock.withLock { pendingFnTimerHandle != nil } }
    public var currentEpoch: UInt64 { stateLock.withLock { nextEpoch } }
    public var lastCompletedEpoch: UInt64 { stateLock.withLock { completedEpoch } }
    public var hasInFlightIntents: Bool { stateLock.withLock { completedEpoch < nextEpoch } }

    /// Evaluates an asynchronous interaction event (OS hotkey, Pill, Studio, or Menu Bar),
    /// returning `shouldConsume` immediately for `CGEventTap` while serializing any command onto `actionQueue`.
    @discardableResult
    public func handle(_ event: SpeakInteractionEvent) -> SpeakInteractionResult {
        let language = stateLock.withLock { _configProvider }.self().language
        let translation = translateEventLocked(event, language: language)
        applyPendingFnTimerOp(translation.timerOp)

        guard let command = translation.command else {
            return SpeakInteractionResult(command: nil, shouldConsume: translation.shouldConsume, enqueuedEpoch: nil)
        }

        let guardRef = stateLock.withLock { _permissionGuard }
        if let guardRef, let pendingAction = pendingPermissionAction(for: command) {
            let allowed = guardRef.runOrRequestAudioPermissions(for: pendingAction)
            if !allowed {
                reconcileHotkeyMachineToAuthoritativeStateIfIdle()
                return SpeakInteractionResult(command: nil, shouldConsume: translation.shouldConsume, enqueuedEpoch: nil)
            }
            // `runOrRequestAudioPermissions` already invoked `onExecuteAction` synchronously when granted.
            let epoch = stateLock.withLock { nextEpoch }
            return SpeakInteractionResult(command: command, shouldConsume: translation.shouldConsume, enqueuedEpoch: epoch)
        }

        let epoch = enqueueCommand(command)
        return SpeakInteractionResult(command: command, shouldConsume: translation.shouldConsume, enqueuedEpoch: epoch)
    }

    /// Executes a `PendingUserAction` resumed by `SpeakActionPermissionGuard` through the single serialized action queue.
    @discardableResult
    public func executePendingUserAction(_ action: PendingUserAction) -> UInt64 {
        let command: SpeakCoordinatorCommand
        switch action {
        case .startDictation(let target, let language):
            command = .startDictation(activeTarget: target ?? "pill:auto_resume", language: language)
        case .toggleDictation(let target, let language):
            command = .toggleDictation(activeTarget: target ?? "pill:status_badge", language: language)
        case .startMeeting(let title, let language):
            command = .startMeeting(title: title, language: language, promoteFromDictation: false)
        }
        return enqueueCommand(command)
    }

    /// Synchronously executes an interaction event for `speak.inject` through the EXACT same
    /// `LiveHotkeyStateMachine` transitions and command mapping as live hotkeys and UI controls.
    public func handleInjectEvent(
        _ event: SpeakInteractionEvent,
        context: CallContext? = nil,
        preflightAudio: (@Sendable () throws -> Void)? = nil
    ) throws -> SpeakInteractionSyncResult {
        let language = stateLock.withLock { _configProvider }.self().language
        let translation = translateEventLocked(event, language: language)
        applyPendingFnTimerOp(translation.timerOp)

        guard let command = translation.command else {
            return SpeakInteractionSyncResult(command: nil, shouldConsume: translation.shouldConsume, lastRecordID: nil)
        }

        if let preflightAudio, shouldPreflightAudio(for: command) {
            do {
                try preflightAudio()
            } catch {
                reconcileHotkeyMachineToAuthoritativeStateIfIdle()
                throw error
            }
        }

        let epoch: UInt64 = stateLock.withLock {
            nextEpoch &+= 1
            return nextEpoch
        }

        do {
            let recordID = try Self.executeDirectly(command, on: controller, context: context)
            finishEpochAndReconcile(epoch: epoch)
            return SpeakInteractionSyncResult(
                command: command,
                shouldConsume: translation.shouldConsume,
                lastRecordID: recordID
            )
        } catch {
            finishEpochAndReconcile(epoch: epoch)
            throw error
        }
    }

    /// Advances clock-driven coordinator timers deterministically after `ManualSpeakClock.advance(byMs:)` (`speak.inject` `advance_ms`).
    public func handleClockAdvanced(context: CallContext? = nil) throws {
        let timedOutAction: LiveHotkeyAction = stateLock.withLock {
            let action = hotkeyMachine.handlePendingFnDoubleTapTimeout(nowMs: clock.nowMs())
            if action != .none {
                pendingFnTimerGeneration &+= 1
                let handle = pendingFnTimerHandle
                pendingFnTimerHandle = nil
                handle?.cancel()
            }
            return action
        }
        if timedOutAction == .cancelDictation {
            let epoch: UInt64 = stateLock.withLock {
                nextEpoch &+= 1
                return nextEpoch
            }
            _ = try Self.executeDirectly(.cancelDictation, on: controller, context: context)
            finishEpochAndReconcile(epoch: epoch)
        }
        if controller.currentState.isListening {
            try controller.tick(context: context)
        }
        _ = lifecycleTimers.evaluateDeadlines { [weak self] in
            guard let self else { return }
            let epoch: UInt64 = self.stateLock.withLock {
                self.nextEpoch &+= 1
                return self.nextEpoch
            }
            _ = try? Self.executeDirectly(.resetTerminalStateToIdle, on: self.controller, context: context)
            self.finishEpochAndReconcile(epoch: epoch)
        }
    }

    /// Synchronizes coordinator timers and `LiveHotkeyStateMachine` with an external controller state observation.
    /// While serialized intents are in flight (`completedEpoch < nextEpoch`) or `sourceEpoch < completedEpoch`,
    /// stale callbacks never overwrite `LiveHotkeyStateMachine`.
    public func handleExternalStateChange(
        _ state: SpeakState,
        isMeetingActive: Bool,
        sourceEpoch: UInt64? = nil
    ) {
        let (shouldSyncTimers, cancelledPendingFn): (Bool, (any SpeakTimerHandle)?) = stateLock.withLock {
            guard !stopped else { return (false, nil) }
            if let sourceEpoch, sourceEpoch < completedEpoch {
                return (false, nil)
            }
            var cancelledHandle: (any SpeakTimerHandle)?
            if completedEpoch == nextEpoch {
                hotkeyMachine.syncExternalState(isListening: state.isListening, isMeetingActive: isMeetingActive)
                if !state.isListening || isMeetingActive {
                    pendingFnTimerGeneration &+= 1
                    cancelledHandle = pendingFnTimerHandle
                    pendingFnTimerHandle = nil
                }
            }
            return (true, cancelledHandle)
        }
        cancelledPendingFn?.cancel()
        if shouldSyncTimers {
            lifecycleTimers.syncState(state)
        }
    }

    /// Reads authoritative `(controller.currentState, controller.currentMeeting != nil)` and applies `handleExternalStateChange`.
    public func syncFromController() {
        let state = controller.currentState
        let hasMeeting = controller.currentMeeting != nil
        handleExternalStateChange(state, isMeetingActive: hasMeeting)
    }

    /// Delivers a finalized dictation transcript via `TranscriptDeliveryAdapter` and triggers non-blocking
    /// AX permission hooks off `controller.lifecycleLock` when `autoPaste` lacks Accessibility trust.
    public func deliverDictation(_ record: SpeakRecord) -> Bool {
        if ShadowCapture.shouldSkipDelivery(for: record) {
            return false
        }
        let (configProvider, adapter, axMissingHook) = stateLock.withLock {
            (_configProvider, _deliveryAdapter, _onAutoPasteAccessibilityMissing)
        }
        let autoPaste = configProvider().autoPaste
        let outcome = adapter.deliver(text: record.text, autoPaste: autoPaste)
        if autoPaste && !outcome.accessibilityTrusted {
            let isInteractive = Self.isInteractiveUITarget(record.activeTarget)
            // Dispatch off `controller.lifecycleLock` so interactive AX prompting never blocks `serveThread`.
            DispatchQueue.global(qos: .userInitiated).async {
                axMissingHook(isInteractive)
            }
        }
        return outcome.inserted
    }

    public static func isInteractiveUITarget(_ activeTarget: String?) -> Bool {
        guard let target = activeTarget else { return false }
        return target.hasPrefix("pill:")
            || target.hasPrefix("studio:")
            || target.hasPrefix("menubar:")
            || target.hasPrefix("hotkey:")
    }

    /// Blocks until all previously enqueued asynchronous intents finish executing on `actionQueue`.
    public func drainPendingActions() {
        actionQueue.sync {}
    }

    /// Stops all lifecycle and pending-gesture timers and resets hotkey FSM state.
    public func stop() {
        let pendingHandle: (any SpeakTimerHandle)? = stateLock.withLock {
            stopped = true
            pendingFnTimerGeneration &+= 1
            let handle = pendingFnTimerHandle
            pendingFnTimerHandle = nil
            hotkeyMachine.reset()
            return handle
        }
        pendingHandle?.cancel()
        lifecycleTimers.stop()
    }

    // MARK: - Private Serialized Coordinator Helpers

    private enum PendingFnTimerOp {
        case none
        case schedule(delayMs: UInt64)
        case cancel
    }

    private struct EventTranslation {
        let command: SpeakCoordinatorCommand?
        let shouldConsume: Bool
        let timerOp: PendingFnTimerOp
    }

    private func translateEventLocked(_ event: SpeakInteractionEvent, language: String) -> EventTranslation {
        stateLock.withLock {
            switch event {
            case .hotkeyFlagsChanged(let keyCode, let modifiers):
                let wasPending = hotkeyMachine.isPendingFnDoubleTap
                let action = hotkeyMachine.handleFlagsChanged(
                    keyCode: keyCode,
                    modifiers: modifiers,
                    nowMs: clock.nowMs()
                )
                let isPending = hotkeyMachine.isPendingFnDoubleTap
                let timerOp: PendingFnTimerOp
                if !wasPending && isPending {
                    timerOp = .schedule(delayMs: hotkeyMachine.doubleTapWindowMs)
                } else if wasPending && !isPending {
                    timerOp = .cancel
                } else {
                    timerOp = .none
                }
                let command = translateHotkeyActionLocked(action, language: language)
                return EventTranslation(command: command, shouldConsume: false, timerOp: timerOp)

            case .hotkeyKeyDown(let keyCode, let modifiers, let isRepeat):
                let wasPending = hotkeyMachine.isPendingFnDoubleTap
                let decision = hotkeyMachine.evaluateKeyDown(
                    keyCode: keyCode,
                    modifiers: modifiers,
                    isRepeat: isRepeat,
                    nowMs: clock.nowMs()
                )
                let timerOp: PendingFnTimerOp = (wasPending && !hotkeyMachine.isPendingFnDoubleTap) ? .cancel : .none
                let command = translateHotkeyActionLocked(decision.action, language: language)
                return EventTranslation(command: command, shouldConsume: decision.shouldConsume, timerOp: timerOp)

            case .uiStartDictation(let target):
                return EventTranslation(
                    command: .startDictation(activeTarget: target, language: language),
                    shouldConsume: false,
                    timerOp: .none
                )
            case .uiStopDictation:
                return EventTranslation(command: .stopDictation, shouldConsume: false, timerOp: .cancel)
            case .uiStartMeeting(let title, _):
                return EventTranslation(
                    command: .startMeeting(title: title, language: language, promoteFromDictation: false),
                    shouldConsume: false,
                    timerOp: .cancel
                )
            case .uiStopMeeting:
                return EventTranslation(command: .stopMeeting, shouldConsume: false, timerOp: .cancel)
            case .uiCancel:
                return EventTranslation(command: .cancelDictation, shouldConsume: false, timerOp: .cancel)
            case .toggleDictationCommand(let target):
                return EventTranslation(
                    command: .toggleDictation(activeTarget: target, language: language),
                    shouldConsume: false,
                    timerOp: .none
                )
            case .resetTerminalStateToIdle:
                return EventTranslation(command: .resetTerminalStateToIdle, shouldConsume: false, timerOp: .none)
            }
        }
    }

    private func translateHotkeyActionLocked(_ action: LiveHotkeyAction, language: String) -> SpeakCoordinatorCommand? {
        switch action {
        case .none:
            return nil
        case .startDictation(let trigger):
            return .startDictation(activeTarget: trigger, language: language)
        case .stopDictation:
            return .stopDictation
        case .cancelDictation:
            return .cancelDictation
        case .toggleMeeting:
            if hotkeyMachine.isMeetingActive {
                return .startMeeting(title: "Local Meeting", language: language, promoteFromDictation: true)
            }
            return .stopMeeting
        }
    }

    private func shouldPreflightAudio(for command: SpeakCoordinatorCommand) -> Bool {
        switch command {
        case .startDictation:
            return true
        case .startMeeting(_, _, let promoteFromDictation):
            if promoteFromDictation && controller.currentState.isListening && controller.currentMeeting == nil {
                return false
            }
            return true
        case .toggleDictation:
            return !controller.currentState.isListening
        case .stopDictation, .cancelDictation, .stopMeeting, .resetTerminalStateToIdle:
            return false
        }
    }

    private func pendingPermissionAction(for command: SpeakCoordinatorCommand) -> PendingUserAction? {
        switch command {
        case .startDictation(let target, let language):
            return .startDictation(activeTarget: target, language: language)
        case .toggleDictation(let target, let language):
            return controller.currentState.isListening ? nil : .toggleDictation(activeTarget: target, language: language)
        case .startMeeting(let title, let language, let promoteFromDictation):
            // Triple-Fn promotion follows a speculative dictation that already passed audio permission preflight.
            let alreadySpeculating = promoteFromDictation
                && (hasInFlightIntents || (controller.currentState.isListening && controller.currentMeeting == nil))
            return alreadySpeculating ? nil : .startMeeting(title: title, language: language)
        case .stopDictation, .cancelDictation, .stopMeeting, .resetTerminalStateToIdle:
            return nil
        }
    }

    @discardableResult
    private func enqueueCommand(_ command: SpeakCoordinatorCommand) -> UInt64 {
        let epoch: UInt64 = stateLock.withLock {
            nextEpoch &+= 1
            return nextEpoch
        }
        SpeakDetachedDispatch.async(on: actionQueue) { [weak self] in
            guard let self else { return }
            let (executor, onError) = self.stateLock.withLock {
                (self._actionExecutor, self._onActionError)
            }
            do {
                try executor(command)
            } catch {
                onError(command, error)
            }
            self.finishEpochAndReconcile(epoch: epoch)
        }
        return epoch
    }

    private func finishEpochAndReconcile(epoch: UInt64) {
        let latestState = controller.currentState
        let latestMeeting = controller.currentMeeting != nil
        let cancelledPendingFn: (any SpeakTimerHandle)? = stateLock.withLock {
            if epoch > completedEpoch {
                completedEpoch = epoch
            }
            guard !stopped, completedEpoch == nextEpoch else {
                return nil
            }
            hotkeyMachine.syncExternalState(isListening: latestState.isListening, isMeetingActive: latestMeeting)
            if !latestState.isListening || latestMeeting {
                pendingFnTimerGeneration &+= 1
                let handle = pendingFnTimerHandle
                pendingFnTimerHandle = nil
                return handle
            }
            return nil
        }
        cancelledPendingFn?.cancel()
        lifecycleTimers.syncState(latestState)
    }

    private func reconcileHotkeyMachineToAuthoritativeStateIfIdle() {
        let latestState = controller.currentState
        let latestMeeting = controller.currentMeeting != nil
        let cancelledHandle: (any SpeakTimerHandle)? = stateLock.withLock {
            guard !stopped, completedEpoch == nextEpoch else { return nil }
            hotkeyMachine.syncExternalState(isListening: latestState.isListening, isMeetingActive: latestMeeting)
            if !latestState.isListening || latestMeeting {
                pendingFnTimerGeneration &+= 1
                let handle = pendingFnTimerHandle
                pendingFnTimerHandle = nil
                return handle
            }
            return nil
        }
        cancelledHandle?.cancel()
    }

    private func applyPendingFnTimerOp(_ op: PendingFnTimerOp) {
        switch op {
        case .none:
            return
        case .cancel:
            let old: (any SpeakTimerHandle)? = stateLock.withLock {
                pendingFnTimerGeneration &+= 1
                let handle = pendingFnTimerHandle
                pendingFnTimerHandle = nil
                return handle
            }
            old?.cancel()
        case .schedule(let delayMs):
            schedulePendingFnTimer(delayMs: delayMs)
        }
    }

    private func schedulePendingFnTimer(delayMs: UInt64) {
        let (old, expectedGen): ((any SpeakTimerHandle)?, UInt64) = stateLock.withLock {
            guard !stopped else { return (nil, 0) }
            pendingFnTimerGeneration &+= 1
            let previous = pendingFnTimerHandle
            pendingFnTimerHandle = nil
            return (previous, pendingFnTimerGeneration)
        }
        old?.cancel()
        guard expectedGen != 0 else { return }

        let handle = timerScheduler.scheduleOnce(afterMs: delayMs) { [weak self] in
            self?.handlePendingFnTimerFired(expectedGen: expectedGen)
        }
        let shouldCancelImmediately: Bool = stateLock.withLock {
            if stopped || pendingFnTimerGeneration != expectedGen {
                return true
            }
            pendingFnTimerHandle = handle
            return false
        }
        if shouldCancelImmediately {
            handle.cancel()
        }
    }

    private func handlePendingFnTimerFired(expectedGen: UInt64) {
        enum TimerDecision {
            case ignore
            case cancelDictation((any SpeakTimerHandle)?)
            case reschedule(UInt64, (any SpeakTimerHandle)?)
        }

        let decision: TimerDecision = stateLock.withLock {
            guard !stopped, pendingFnTimerGeneration == expectedGen else {
                return .ignore
            }
            pendingFnTimerGeneration &+= 1
            let firedHandle = pendingFnTimerHandle
            pendingFnTimerHandle = nil
            let nowMs = clock.nowMs()
            let action = hotkeyMachine.handlePendingFnDoubleTapTimeout(nowMs: nowMs)
            if action == .cancelDictation {
                return .cancelDictation(firedHandle)
            }
            if let remaining = hotkeyMachine.pendingFnDoubleTapRemainingMs(nowMs: nowMs), remaining > 0 {
                return .reschedule(remaining, firedHandle)
            }
            return .ignore
        }

        switch decision {
        case .ignore:
            break
        case .cancelDictation(let old):
            old?.cancel()
            _ = enqueueCommand(.cancelDictation)
        case .reschedule(let remainingMs, let old):
            old?.cancel()
            schedulePendingFnTimer(delayMs: remainingMs)
        }
    }

    private func performScheduledListeningTick() {
        let isStopped = stateLock.withLock { stopped }
        guard !isStopped else { return }
        guard controller.currentState.isListening else {
            lifecycleTimers.syncState(controller.currentState)
            return
        }
        do {
            try controller.tick()
        } catch {
            let errHandler = stateLock.withLock { _onTickError }
            errHandler(error)
        }
    }

    @discardableResult
    private static func executeDirectly(
        _ command: SpeakCoordinatorCommand,
        on controller: SpeakController,
        context: CallContext?
    ) throws -> String? {
        switch command {
        case .startDictation(let activeTarget, let language):
            _ = try controller.startDictation(activeTarget: activeTarget, language: language, context: context)
            return nil
        case .stopDictation:
            let rec = try controller.stopDictation()
            return rec.id
        case .cancelDictation:
            controller.cancelDictation()
            return nil
        case .toggleDictation(let activeTarget, let language):
            let outcome = try controller.toggleDictationWithOutcome(
                activeTarget: activeTarget,
                language: language,
                context: context
            )
            if case .stopped(let rec) = outcome {
                return rec.id
            }
            return nil
        case .startMeeting(let title, let language, let promoteFromDictation):
            _ = try controller.startMeeting(
                title: title,
                language: language,
                promoteFromDictation: promoteFromDictation,
                context: context
            )
            return nil
        case .stopMeeting:
            let rec = try controller.stopMeeting()
            return rec.id
        case .resetTerminalStateToIdle:
            if !controller.resetDoneToIdleIfNeeded() {
                _ = controller.resetErrorToIdleIfNeeded()
            }
            return nil
        }
    }
}
