import AppKit
import ApplicationServices
import CoreGraphics
import Darwin
import Foundation
import OwoCtlSwift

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
