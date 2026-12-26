import ApplicationServices
import Foundation
import OwoKit

/// Canonical macOS TCC permission identifiers managed by `OwO Macros`.
public enum MacroPermissionId: String, Codable, CaseIterable, Sendable, Equatable, Hashable {
    public static let canonicalBundleId = "dev.owo.macrosd"

    case accessibility
    case inputMonitoring = "input_monitoring"
    case automation

    public var label: String {
        switch self {
        case .accessibility: return "Accessibility"
        case .inputMonitoring: return "Input Monitoring"
        case .automation: return "Automation"
        }
    }

    public var settingsURL: String {
        switch self {
        case .accessibility:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        case .inputMonitoring:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"
        case .automation:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_Automation"
        }
    }

    public var affects: [String] {
        switch self {
        case .accessibility:
            return ["macros.hotkeys", "macros.send_keystroke", "macros.auto_paste", "macros.capture"]
        case .inputMonitoring:
            return ["macros.hid_keypad", "macros.capture"]
        case .automation:
            return ["macros.shell_command"]
        }
    }
}

/// Errors raised when pre-flighting native AppleEvents / Automation macros.
public enum MacroAutomationError: Error, Sendable, Equatable, CustomStringConvertible {
    case appleEventsPermissionDenied(targetBundleId: String)

    public var description: String {
        switch self {
        case .appleEventsPermissionDenied(let targetBundleId):
            return "AUTOMATION_DENIED: macOS Automation (AppleEvents) permission for '\(targetBundleId)' is denied (-1743). Enable OwO Macros in System Settings -> Privacy & Security -> Automation."
        }
    }
}

/// Non-prompting native AppleEvents (`AEDeterminePermissionToAutomateTarget(..., false)`) pre-flight helper.
public enum AppleEventsPreflight {
    public static let systemEventsBundleId = "com.apple.systemevents"

    /// Maps Carbon/AE `OSStatus` to canonical `MacroPermissionStatus`.
    /// Only explicit `errAEEventNotPermitted` (-1743) maps to `.denied`; other non-zero errors
    /// (e.g. `errAEEventWouldRequireUserConsent`, `procNotFound`, `paramErr`) map to `.notDetermined`
    /// so unrelated errors are never misreported as a TCC denial.
    public static func mapStatus(_ status: OSStatus) -> MacroPermissionStatus {
        switch status {
        case noErr:
            return .granted
        case OSStatus(errAEEventNotPermitted):
            return .denied
        default:
            return .notDetermined
        }
    }

    /// Pre-flights Automation permission for `targetBundleId` with `askUserIfNeeded = false`
    /// (strictly non-prompting, zero focus stealing).
    public static func checkStatus(targetBundleId: String = systemEventsBundleId) -> MacroPermissionStatus {
        let trimmed = targetBundleId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !trimmed.utf8.contains(0) else { return .notDetermined }
        let bytes = Array(trimmed.utf8)
        var targetDesc = AEAddressDesc()
        let createRc = bytes.withUnsafeBytes { raw -> OSErr in
            AECreateDesc(DescType(typeApplicationBundleID), raw.baseAddress, raw.count, &targetDesc)
        }
        guard createRc == noErr else {
            return .notDetermined
        }
        defer { AEDisposeDesc(&targetDesc) }
        let rc = AEDeterminePermissionToAutomateTarget(
            &targetDesc,
            AEEventClass(typeWildCard),
            AEEventID(typeWildCard),
            false
        )
        return mapStatus(rc)
    }

    private static let shellCommandNames: Set<String> = ["sh", "bash", "zsh", "fish", "env"]

    /// Infers a target bundle identifier when a shell macro invokes `osascript` against a known app
    /// (e.g. `tell application "System Events"`, `"Finder"`, or `tell application id "<bundleId>"`).
    public static func inferredTargetBundleId(command: String, args: [String]) -> String? {
        let lowerCmd = (command as NSString).lastPathComponent.lowercased()
        let argsText = args.joined(separator: " ")
        let invokesOsascript: Bool
        if lowerCmd == "osascript" {
            invokesOsascript = true
        } else if shellCommandNames.contains(lowerCmd),
            let regex = try? NSRegularExpression(pattern: #"(?:^|[\s;/&|(`'"=])(?:[^\s;/&|(`'"=]*/)?osascript(?=$|[\s;/&|)'"`])"#, options: [.caseInsensitive])
        {
            invokesOsascript = regex.firstMatch(in: argsText, range: NSRange(argsText.startIndex..., in: argsText)) != nil
        } else {
            invokesOsascript = false
        }
        guard invokesOsascript else { return nil }

        let joined = ([command] + args).joined(separator: " ")
        if let explicitId = extractExplicitApplicationId(from: joined) {
            return explicitId
        }
        let lowerJoined = joined.lowercased()
        if lowerJoined.contains("system events") {
            return systemEventsBundleId
        }
        if let finderRegex = try? NSRegularExpression(pattern: #"application\s+\\?["']finder\\?["']"#, options: [.caseInsensitive]),
            finderRegex.firstMatch(in: joined, range: NSRange(joined.startIndex..., in: joined)) != nil
        {
            return "com.apple.finder"
        }
        return nil
    }

    private static func extractExplicitApplicationId(from text: String) -> String? {
        let pattern = #"application\s+id\s+\\?["']([A-Za-z0-9._-]+)\\?["']"#
        guard let regex = try? NSRegularExpression(pattern: pattern, options: [.caseInsensitive]),
            let match = regex.firstMatch(in: text, range: NSRange(text.startIndex..., in: text)),
            match.numberOfRanges >= 2,
            let range = Range(match.range(at: 1), in: text)
        else {
            return nil
        }
        let candidate = String(text[range])
        guard candidate.contains("."),
            !candidate.hasPrefix("."),
            !candidate.hasSuffix("."),
            !candidate.contains("..")
        else {
            return nil
        }
        return candidate
    }
}

/// Normalized TCC access status matching OwO v2 `StateTable` `permissions` schema v1.
public typealias MacroPermissionStatus = PermissionStatusV1

/// Supported request modes for `macros.request_permission`.
public enum MacroPermissionRequestMode: String, Codable, Sendable, Equatable, Hashable {
    case auto
    case prompt
    case openSettings = "open_settings"
    case recheck
}

/// Single permission entry inside `StateTable` key `"permissions"` (`schema_version: 1`).
public typealias MacroPermissionItem = PermissionItemV1

/// Unified `StateTable` `"permissions"` payload (`schema_version: 1`) for `service_id: "macros"`.
public typealias MacroPermissionsSnapshot = PermissionsSnapshotV1

extension PermissionsSnapshotV1 {
    public func item(for id: MacroPermissionId) -> PermissionItemV1? {
        item(id: id.rawValue)
    }

    public static func make(
        accessibilityTrusted: Bool,
        inputMonitoringStatus: MacroPermissionStatus,
        automationStatus: MacroPermissionStatus = .notDetermined,
        guiCapable: Bool = false,
        inputMonitoringRequired: Bool = true,
        inputMonitoringRequiresRestart: Bool = false,
        canPromptAccessibility: Bool = true,
        watchingAccessibility: Bool = false,
        watchingInputMonitoring: Bool = false,
        watchingAutomation: Bool = false,
        checkedAtUnixMs: UInt64 = UInt64(max(0, Date().timeIntervalSince1970 * 1_000))
    ) -> MacroPermissionsSnapshot {
        let axStatus: MacroPermissionStatus = accessibilityTrusted ? .granted : .denied
        let axItem = MacroPermissionItem(
            id: MacroPermissionId.accessibility.rawValue,
            label: MacroPermissionId.accessibility.label,
            required: true,
            status: axStatus,
            canPrompt: guiCapable && !accessibilityTrusted && canPromptAccessibility,
            settingsUrl: MacroPermissionId.accessibility.settingsURL,
            requiresRestart: false,
            watching: watchingAccessibility && !accessibilityTrusted,
            affects: MacroPermissionId.accessibility.affects,
            checkedAtUnixMs: checkedAtUnixMs
        )
        let hidItem = MacroPermissionItem(
            id: MacroPermissionId.inputMonitoring.rawValue,
            label: MacroPermissionId.inputMonitoring.label,
            required: inputMonitoringRequired,
            status: inputMonitoringStatus,
            canPrompt: guiCapable && inputMonitoringStatus == .notDetermined,
            settingsUrl: MacroPermissionId.inputMonitoring.settingsURL,
            requiresRestart: inputMonitoringRequiresRestart,
            watching: watchingInputMonitoring && (inputMonitoringStatus != .granted || inputMonitoringRequiresRestart),
            affects: MacroPermissionId.inputMonitoring.affects,
            checkedAtUnixMs: checkedAtUnixMs
        )
        let automationItem = MacroPermissionItem(
            id: MacroPermissionId.automation.rawValue,
            label: MacroPermissionId.automation.label,
            required: false,
            status: automationStatus,
            canPrompt: false,
            settingsUrl: MacroPermissionId.automation.settingsURL,
            requiresRestart: false,
            watching: watchingAutomation && automationStatus != .granted,
            affects: MacroPermissionId.automation.affects,
            checkedAtUnixMs: checkedAtUnixMs
        )
        return MacroPermissionsSnapshot(
            schemaVersion: currentSchemaVersion,
            serviceId: MacroDispatcher.canonicalServiceId,
            guiCapable: guiCapable,
            items: [axItem, hidItem, automationItem]
        )
    }
}

/// Output payload returned by `macros.request_permission`.
public struct MacroPermissionRequestResult: Codable, Sendable, Equatable {
    public let permission: String
    public let status: MacroPermissionStatus
    public let actionTaken: String
    public let watching: Bool
    public let requiresRestart: Bool
    public let settingsUrl: String

    enum CodingKeys: String, CodingKey {
        case permission
        case status
        case actionTaken = "action_taken"
        case watching
        case requiresRestart = "requires_restart"
        case settingsUrl = "settings_url"
    }

    public init(
        permission: String,
        status: MacroPermissionStatus,
        actionTaken: String,
        watching: Bool,
        requiresRestart: Bool,
        settingsUrl: String
    ) {
        self.permission = permission
        self.status = status
        self.actionTaken = actionTaken
        self.watching = watching
        self.requiresRestart = requiresRestart
        self.settingsUrl = settingsUrl
    }
}

/// Coordinates TCC status checks, `macros.request_permission`, action-time prompt debouncing,
/// `requires_restart` detection for macOS 15 Input Monitoring caching, and `StateTable` snapshots.
/// All OS side effects (`requestAccessibilityAccess`, `requestInputMonitoringAccess`, `openSettingsURL`,
/// `activateAppBeforePrompt`) are injectable so headless tests never trigger real TCC popups.
public final class MacroPermissionCoordinator: @unchecked Sendable {
    public static let defaultWatchTTLMs: UInt64 = 120_000
    public static let defaultActionPromptDebounceMs: UInt64 = 5_000

    public typealias OpenSettingsHandler = @Sendable (String) -> Bool
    public typealias ActivateAppHandler = @Sendable () -> Void
    public typealias RearmHandler = @Sendable () -> Void
    public typealias SnapshotHandler = @Sendable (MacroPermissionsSnapshot) -> Void
    public typealias UnixTimeProvider = @Sendable () -> UInt64
    public typealias AppleEventsStatusChecker = @Sendable () -> MacroPermissionStatus

    private let lock = NSLock()
    private let hotkeySource: GlobalHotkeySource
    private let hidSource: HidKeypadSource?
    private let clock: MacroClock
    private let guiCapable: Bool
    private let watchTTLMs: UInt64
    private let actionPromptDebounceMs: UInt64
    private let appleEventsStatusChecker: AppleEventsStatusChecker
    private let hasDeviceBindings: @Sendable () -> Bool
    private let openSettingsURL: OpenSettingsHandler
    private let activateAppBeforePrompt: ActivateAppHandler
    private let unixTimeProvider: UnixTimeProvider

    private var onRearmRequested: RearmHandler?
    private var onSnapshotChanged: SnapshotHandler?
    private var hidRequiresRestart: Bool = false
    private var hasPromptedAccessibility: Bool = false
    private var watchingUntilMs: [MacroPermissionId: UInt64] = [:]
    private var lastActionPromptAtMs: [MacroPermissionId: UInt64] = [:]
    private var lastNotifiedSnapshot: MacroPermissionsSnapshot?

    public init(
        hotkeySource: GlobalHotkeySource,
        hidSource: HidKeypadSource? = nil,
        clock: MacroClock = UptimeClock(),
        guiCapable: Bool = false,
        watchTTLMs: UInt64 = MacroPermissionCoordinator.defaultWatchTTLMs,
        actionPromptDebounceMs: UInt64 = MacroPermissionCoordinator.defaultActionPromptDebounceMs,
        appleEventsStatusChecker: @escaping AppleEventsStatusChecker = { AppleEventsPreflight.checkStatus() },
        hasDeviceBindings: @escaping @Sendable () -> Bool = { true },
        openSettingsURL: @escaping OpenSettingsHandler = { _ in false },
        activateAppBeforePrompt: @escaping ActivateAppHandler = {},
        unixTimeProvider: @escaping UnixTimeProvider = { UInt64(max(0, Date().timeIntervalSince1970 * 1_000)) },
        onRearmRequested: RearmHandler? = nil,
        onSnapshotChanged: SnapshotHandler? = nil
    ) {
        self.hotkeySource = hotkeySource
        self.hidSource = hidSource
        self.clock = clock
        self.guiCapable = guiCapable
        self.watchTTLMs = watchTTLMs
        self.actionPromptDebounceMs = actionPromptDebounceMs
        self.appleEventsStatusChecker = appleEventsStatusChecker
        self.hasDeviceBindings = hasDeviceBindings
        self.openSettingsURL = openSettingsURL
        self.activateAppBeforePrompt = activateAppBeforePrompt
        self.unixTimeProvider = unixTimeProvider
        self.onRearmRequested = onRearmRequested
        self.onSnapshotChanged = onSnapshotChanged
    }

    public func setRearmHandler(_ handler: RearmHandler?) {
        lock.lock()
        onRearmRequested = handler
        lock.unlock()
    }

    public func inputMonitoringStatus() -> MacroPermissionStatus {
        if let hidSource {
            return hidSource.inputMonitoringAccessStatus()
        }
        return hotkeySource.isInputMonitoringTrusted() ? .granted : .denied
    }

    public func automationStatus() -> MacroPermissionStatus {
        appleEventsStatusChecker()
    }

    public func currentSnapshot(nowMs: UInt64? = nil) -> MacroPermissionsSnapshot {
        let monoNow = nowMs ?? clock.nowMs()
        let axTrusted = hotkeySource.isAccessibilityTrusted()
        let hidStatus = inputMonitoringStatus()
        let autoStatus = automationStatus()
        let deviceRequired = hasDeviceBindings()
        let checkedAt = unixTimeProvider()

        lock.lock()
        if axTrusted {
            watchingUntilMs.removeValue(forKey: .accessibility)
            hasPromptedAccessibility = false
        }
        if hidStatus == .granted && !hidRequiresRestart {
            watchingUntilMs.removeValue(forKey: .inputMonitoring)
        }
        if autoStatus == .granted {
            watchingUntilMs.removeValue(forKey: .automation)
        }
        let axWatching = isWatchingLocked(.accessibility, nowMs: monoNow)
        let hidWatching = isWatchingLocked(.inputMonitoring, nowMs: monoNow)
        let autoWatching = isWatchingLocked(.automation, nowMs: monoNow)
        let canPromptAx = !hasPromptedAccessibility
        let restart = hidRequiresRestart
        lock.unlock()

        return MacroPermissionsSnapshot.make(
            accessibilityTrusted: axTrusted,
            inputMonitoringStatus: hidStatus,
            automationStatus: autoStatus,
            guiCapable: guiCapable,
            inputMonitoringRequired: deviceRequired,
            inputMonitoringRequiresRestart: restart,
            canPromptAccessibility: canPromptAx,
            watchingAccessibility: axWatching,
            watchingInputMonitoring: hidWatching,
            watchingAutomation: autoWatching,
            checkedAtUnixMs: checkedAt
        )
    }

    public func updateHidRequiresRestart(_ requiresRestart: Bool) {
        lock.lock()
        hidRequiresRestart = requiresRestart
        lock.unlock()
        refreshAndNotifyIfChanged()
    }

    @discardableResult
    public func refreshAndNotifyIfChanged(force: Bool = false) -> MacroPermissionsSnapshot {
        let snapshot = currentSnapshot()
        lock.lock()
        let changed = force || lastNotifiedSnapshot.map { !$0.isEquivalentIgnoringTimestamps(to: snapshot) } ?? true
        if changed {
            lastNotifiedSnapshot = snapshot
        }
        let cb = changed ? onSnapshotChanged : nil
        lock.unlock()
        cb?(snapshot)
        return snapshot
    }

    /// Non-focus-stealing action-time permission check triggered when `sendKeystroke`, `autoPaste`,
    /// or `capture_start` encounters missing TCC permissions.
    /// Never calls `activateAppBeforePrompt` or opens System Settings from background retries, and
    /// latches `hasPromptedAccessibility` so denied retries never loop on a 5-second prompt cycle.
    @discardableResult
    public func handleActionTimeMissingPermission(_ permission: MacroPermissionId) -> MacroPermissionRequestResult? {
        lock.lock()
        let nowMs = clock.nowMs()
        if let last = lastActionPromptAtMs[permission], nowMs <= last || (nowMs - last) < actionPromptDebounceMs {
            lock.unlock()
            return nil
        }
        lastActionPromptAtMs[permission] = nowMs
        let alreadyPromptedAx = hasPromptedAccessibility
        lock.unlock()

        if (permission == .accessibility && alreadyPromptedAx) || permission == .automation {
            return requestPermissionInternal(
                permission: permission,
                mode: .recheck,
                allowAppActivation: false,
                allowSettingsLaunch: false
            )
        }
        return requestPermissionInternal(
            permission: permission,
            mode: .auto,
            allowAppActivation: false,
            allowSettingsLaunch: false
        )
    }

    public func requestPermission(
        permission: MacroPermissionId,
        mode: MacroPermissionRequestMode = .auto
    ) -> MacroPermissionRequestResult {
        requestPermissionInternal(
            permission: permission,
            mode: mode,
            allowAppActivation: true,
            allowSettingsLaunch: true
        )
    }

    private func requestPermissionInternal(
        permission: MacroPermissionId,
        mode: MacroPermissionRequestMode,
        allowAppActivation: Bool,
        allowSettingsLaunch: Bool
    ) -> MacroPermissionRequestResult {
        let nowMs = clock.nowMs()
        lock.lock()
        let rearm = onRearmRequested
        lock.unlock()

        func currentStatus() -> MacroPermissionStatus {
            switch permission {
            case .accessibility:
                return hotkeySource.isAccessibilityTrusted() ? .granted : .denied
            case .inputMonitoring:
                return inputMonitoringStatus()
            case .automation:
                return automationStatus()
            }
        }

        let initialStatus = currentStatus()

        if mode == .openSettings {
            lock.lock()
            let restart = (permission == .inputMonitoring) ? hidRequiresRestart : false
            if initialStatus != .granted || restart {
                let (until, overflow) = nowMs.addingReportingOverflow(watchTTLMs)
                watchingUntilMs[permission] = overflow ? UInt64.max : until
            }
            lock.unlock()

            let actionTaken = (guiCapable && allowSettingsLaunch && openSettingsURL(permission.settingsURL))
                ? "opened_settings"
                : "settings_url_returned"
            let snap = refreshAndNotifyIfChanged()
            let item = snap.item(for: permission)
            return MacroPermissionRequestResult(
                permission: permission.rawValue,
                status: currentStatus(),
                actionTaken: actionTaken,
                watching: item?.watching ?? false,
                requiresRestart: item?.requiresRestart ?? false,
                settingsUrl: permission.settingsURL
            )
        }

        if initialStatus == .granted {
            rearm?()
            lock.lock()
            let restart = (permission == .inputMonitoring) ? hidRequiresRestart : false
            if !restart {
                watchingUntilMs.removeValue(forKey: permission)
            }
            if permission == .accessibility {
                hasPromptedAccessibility = false
            }
            lock.unlock()
            let snap = refreshAndNotifyIfChanged()
            let item = snap.item(for: permission)
            return MacroPermissionRequestResult(
                permission: permission.rawValue,
                status: .granted,
                actionTaken: restart ? "rechecked" : "already_granted",
                watching: item?.watching ?? false,
                requiresRestart: restart,
                settingsUrl: permission.settingsURL
            )
        }

        if mode == .recheck {
            rearm?()
            let snap = refreshAndNotifyIfChanged()
            let item = snap.item(for: permission)
            return MacroPermissionRequestResult(
                permission: permission.rawValue,
                status: currentStatus(),
                actionTaken: "rechecked",
                watching: item?.watching ?? false,
                requiresRestart: item?.requiresRestart ?? false,
                settingsUrl: permission.settingsURL
            )
        }

        lock.lock()
        let (until, overflow) = nowMs.addingReportingOverflow(watchTTLMs)
        watchingUntilMs[permission] = overflow ? UInt64.max : until
        let shouldPromptAccessibility: Bool
        if guiCapable && permission == .accessibility {
            if mode == .auto && hasPromptedAccessibility {
                shouldPromptAccessibility = false
            } else {
                hasPromptedAccessibility = true
                shouldPromptAccessibility = true
            }
        } else {
            shouldPromptAccessibility = false
        }
        lock.unlock()

        var actionTaken: String
        if !guiCapable {
            // Headless daemons must never pop OS GUI TCC dialogs; return settings_url for the caller.
            actionTaken = "settings_url_returned"
        } else {
            switch permission {
            case .accessibility:
                if !shouldPromptAccessibility {
                    // Already prompted once: deep-link System Settings only for explicit user clicks.
                    actionTaken = (allowSettingsLaunch && openSettingsURL(permission.settingsURL))
                        ? "opened_settings"
                        : "settings_url_returned"
                } else {
                    if allowAppActivation {
                        activateAppBeforePrompt()
                    }
                    let grantedNow = hotkeySource.requestAccessibilityAccess()
                    if grantedNow || hotkeySource.isAccessibilityTrusted() {
                        lock.lock()
                        watchingUntilMs.removeValue(forKey: .accessibility)
                        hasPromptedAccessibility = false
                        lock.unlock()
                        actionTaken = "rearmed"
                    } else {
                        actionTaken = "prompted"
                    }
                }

            case .inputMonitoring:
                if initialStatus == .notDetermined {
                    if allowAppActivation {
                        activateAppBeforePrompt()
                    }
                    let grantedNow = hidSource?.requestInputMonitoringAccess() ?? false
                    if grantedNow || inputMonitoringStatus() == .granted {
                        lock.lock()
                        if !hidRequiresRestart {
                            watchingUntilMs.removeValue(forKey: .inputMonitoring)
                        }
                        lock.unlock()
                        actionTaken = "rearmed"
                    } else {
                        actionTaken = "prompted"
                    }
                } else {
                    // Once denied on macOS, IOHIDRequestAccess does not re-show a prompt; deep-link Settings.
                    actionTaken = (allowSettingsLaunch && openSettingsURL(permission.settingsURL))
                        ? "opened_settings"
                        : "settings_url_returned"
                }

            case .automation:
                actionTaken = (allowSettingsLaunch && openSettingsURL(permission.settingsURL))
                    ? "opened_settings"
                    : "settings_url_returned"
            }
        }

        let finalStatus = currentStatus()
        if finalStatus == .granted {
            rearm?()
        }
        let snap = refreshAndNotifyIfChanged()
        let item = snap.item(for: permission)
        return MacroPermissionRequestResult(
            permission: permission.rawValue,
            status: finalStatus,
            actionTaken: actionTaken,
            watching: item?.watching ?? false,
            requiresRestart: item?.requiresRestart ?? false,
            settingsUrl: permission.settingsURL
        )
    }

    private func isWatchingLocked(_ permission: MacroPermissionId, nowMs: UInt64) -> Bool {
        guard let deadline = watchingUntilMs[permission] else { return false }
        if nowMs >= deadline {
            watchingUntilMs.removeValue(forKey: permission)
            return false
        }
        return true
    }
}
