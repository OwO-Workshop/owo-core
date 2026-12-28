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


/// Compatibility facade over `MacroPermissionRuntime` for existing call sites and tests.
/// New code should construct `MacroPermissionRuntime` directly.
public final class MacroPermissionCoordinator: @unchecked Sendable {
    public static let defaultWatchTTLMs: UInt64 = MacroPermissionRuntime.defaultWatchTTLMs
    public static let defaultActionPromptDebounceMs: UInt64 = MacroPermissionRuntime.defaultActionPromptDebounceMs

    public typealias OpenSettingsHandler = @Sendable (String) -> Bool
    public typealias ActivateAppHandler = @Sendable () -> Void
    public typealias RearmHandler = @Sendable () -> Void
    public typealias SnapshotHandler = @Sendable (MacroPermissionsSnapshot) -> Void
    public typealias UnixTimeProvider = @Sendable () -> UInt64
    public typealias AppleEventsStatusChecker = @Sendable () -> MacroPermissionStatus

    private let runtime: MacroPermissionRuntime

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
        _ = unixTimeProvider
        let adapter = SourceBackedSystemTCCAdapter(
            hotkeySource: hotkeySource,
            hidSource: hidSource,
            appleEventsStatusChecker: appleEventsStatusChecker,
            openSettingsURL: openSettingsURL,
            activateApp: activateAppBeforePrompt
        )
        self.runtime = MacroPermissionRuntime(
            adapter: adapter,
            clock: clock,
            guiCapable: guiCapable,
            watchTTLMs: watchTTLMs,
            actionPromptDebounceMs: actionPromptDebounceMs,
            hasDeviceBindings: hasDeviceBindings,
            hasHidSource: hidSource != nil,
            onSnapshotChanged: onSnapshotChanged
        )
        if let onRearmRequested {
            runtime.setRearmHandler(onRearmRequested)
        }
    }

    public func setRearmHandler(_ handler: RearmHandler?) {
        runtime.setRearmHandler(handler)
    }

    public func inputMonitoringStatus() -> MacroPermissionStatus {
        runtime.inputMonitoringStatus()
    }

    public func automationStatus() -> MacroPermissionStatus {
        runtime.automationStatus()
    }

    public func currentSnapshot(nowMs: UInt64? = nil) -> MacroPermissionsSnapshot {
        runtime.currentSnapshot(nowMs: nowMs)
    }

    public func updateHidRequiresRestart(_ requiresRestart: Bool) {
        runtime.setHidRequiresRestart(requiresRestart)
    }

    @discardableResult
    public func refreshAndNotifyIfChanged(force: Bool = false) -> MacroPermissionsSnapshot {
        runtime.refreshAndNotifyIfChanged(force: force)
    }

    @discardableResult
    public func handleActionTimeMissingPermission(_ permission: MacroPermissionId) -> MacroPermissionRequestResult? {
        runtime.handleActionTimeMissingPermission(permission)
    }

    public func requestPermission(
        permission: MacroPermissionId,
        mode: MacroPermissionRequestMode = .auto
    ) -> MacroPermissionRequestResult {
        runtime.requestPermission(permission: permission, mode: mode)
    }
}
