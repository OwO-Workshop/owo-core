import Foundation
import OwoCtlSwift
import OwoKit

/// Monotonic + wall-clock time source for deterministic testing.
public protocol FrameClock: Sendable {
    func nowMs() -> UInt64
    func nowUnixMs() -> UInt64
}

public struct SystemFrameClock: FrameClock {
    public init() {}

    public func nowMs() -> UInt64 {
        UInt64(ProcessInfo.processInfo.systemUptime * 1_000.0)
    }

    public func nowUnixMs() -> UInt64 {
        UInt64(max(0, Date().timeIntervalSince1970 * 1_000.0))
    }
}

public final class ManualFrameClock: FrameClock, @unchecked Sendable {
    private let lock = NSLock()
    private var monoMs: UInt64
    private var unixMs: UInt64

    public init(initialMs: UInt64 = 1_000, initialUnixMs: UInt64 = 1_750_000_000_000) {
        self.monoMs = initialMs
        self.unixMs = initialUnixMs
    }

    public func nowMs() -> UInt64 {
        lock.withLock { monoMs }
    }

    public func nowUnixMs() -> UInt64 {
        lock.withLock { unixMs }
    }

    public func advance(byMs delta: UInt64) {
        lock.withLock {
            monoMs &+= delta
            unixMs &+= delta
        }
    }
}

/// Canonical macOS TCC permission identifiers managed by `OwO Frame`.
public enum FramePermissionId: String, Codable, CaseIterable, Sendable, Equatable, Hashable {
    case accessibility
    case screenRecording = "screen_recording"

    public var label: String {
        switch self {
        case .accessibility: return "Accessibility"
        case .screenRecording: return "Screen Recording"
        }
    }

    public var isRequired: Bool {
        switch self {
        case .accessibility: return true
        case .screenRecording: return false
        }
    }

    public var settingsURL: String {
        switch self {
        case .accessibility:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        case .screenRecording:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        }
    }

    public var affects: [String] {
        switch self {
        case .accessibility:
            return [
                "frame.snap",
                "frame.window_set_bounds",
                "frame.window_list",
                "frame.window_focus",
                "frame.click",
                "frame.scroll",
            ]
        case .screenRecording:
            return ["frame.screenshot"]
        }
    }
}

/// Normalized TCC access status matching OwO v2 `StateTable` `"permissions"` schema v1.
public enum FramePermissionStatus: String, Codable, Sendable, Equatable, Hashable {
    case granted
    case denied
    case notDetermined = "not_determined"
}

/// Supported request modes for `frame.request_permission`.
public enum FramePermissionRequestMode: String, Codable, CaseIterable, Sendable, Equatable, Hashable {
    case auto
    case prompt
    case openSettings = "open_settings"
    case recheck
}

/// Injectable OS TCC permission seam so unit/sim/parity tests never show real system prompts.
public protocol FramePermissionBackend: Sendable {
    func isAccessibilityTrusted() -> Bool
    @discardableResult
    func requestAccessibilityPrompt() -> Bool
    @discardableResult
    func openAccessibilitySettings() -> Bool
    func isScreenRecordingTrusted() -> Bool
    @discardableResult
    func requestScreenRecordingPrompt() -> Bool
    @discardableResult
    func openScreenRecordingSettings() -> Bool
    func activateAppForPrompt()
}

/// Single permission entry inside `StateTable` key `"permissions"` (`schema_version: 1`).
public struct FramePermissionItem: Codable, Sendable, Equatable, Hashable {
    public let id: String
    public let label: String
    public let required: Bool
    public let status: FramePermissionStatus
    public let canPrompt: Bool
    public let settingsUrl: String
    public let requiresRestart: Bool
    public let watching: Bool
    public let affects: [String]
    public let checkedAtUnixMs: UInt64

    enum CodingKeys: String, CodingKey {
        case id
        case label
        case required
        case status
        case canPrompt = "can_prompt"
        case settingsUrl = "settings_url"
        case requiresRestart = "requires_restart"
        case watching
        case affects
        case checkedAtUnixMs = "checked_at_unix_ms"
    }

    public init(
        id: String,
        label: String,
        required: Bool,
        status: FramePermissionStatus,
        canPrompt: Bool,
        settingsUrl: String,
        requiresRestart: Bool,
        watching: Bool,
        affects: [String],
        checkedAtUnixMs: UInt64
    ) {
        self.id = id
        self.label = label
        self.required = required
        self.status = status
        self.canPrompt = canPrompt
        self.settingsUrl = settingsUrl
        self.requiresRestart = requiresRestart
        self.watching = watching
        self.affects = affects
        self.checkedAtUnixMs = checkedAtUnixMs
    }

    public func isEquivalentIgnoringTimestamp(to other: FramePermissionItem) -> Bool {
        id == other.id
            && label == other.label
            && required == other.required
            && status == other.status
            && canPrompt == other.canPrompt
            && settingsUrl == other.settingsUrl
            && requiresRestart == other.requiresRestart
            && watching == other.watching
            && affects == other.affects
    }
}

/// Unified `StateTable` `"permissions"` payload (`schema_version: 1`) for `service_id: "frame"`.
public struct FramePermissionsSnapshot: Codable, Sendable, Equatable {
    public static let stateKey = "permissions"
    public static let currentSchemaVersion = 1

    public let schemaVersion: Int
    public let serviceId: String
    public let guiCapable: Bool
    public let items: [FramePermissionItem]

    enum CodingKeys: String, CodingKey {
        case schemaVersion = "schema_version"
        case serviceId = "service_id"
        case guiCapable = "gui_capable"
        case items
    }

    public init(
        schemaVersion: Int = FramePermissionsSnapshot.currentSchemaVersion,
        serviceId: String = FrameController.canonicalServiceId,
        guiCapable: Bool,
        items: [FramePermissionItem]
    ) {
        self.schemaVersion = schemaVersion
        self.serviceId = serviceId
        self.guiCapable = guiCapable
        self.items = items
    }

    public func item(for id: FramePermissionId) -> FramePermissionItem? {
        items.first { $0.id == id.rawValue }
    }

    public var accessibilityGranted: Bool {
        item(for: .accessibility)?.status == .granted
    }

    public var summaryState: SummaryState {
        let needsAttention = items.contains { $0.requiresRestart || ($0.required && $0.status != .granted) }
        return needsAttention ? .alert : .idle
    }

    public func isEquivalentIgnoringTimestamps(to other: FramePermissionsSnapshot) -> Bool {
        guard schemaVersion == other.schemaVersion,
            serviceId == other.serviceId,
            guiCapable == other.guiCapable,
            items.count == other.items.count
        else {
            return false
        }
        return zip(items, other.items).allSatisfy { $0.isEquivalentIgnoringTimestamp(to: $1) }
    }

    public static func make(
        accessibilityTrusted: Bool,
        screenRecordingTrusted: Bool,
        guiCapable: Bool,
        watchingAccessibility: Bool = false,
        watchingScreenRecording: Bool = false,
        canPromptAccessibility: Bool = true,
        canPromptScreenRecording: Bool = true,
        screenRecordingRequiresRestart: Bool = false,
        checkedAtUnixMs: UInt64
    ) -> FramePermissionsSnapshot {
        let axItem = FramePermissionItem(
            id: FramePermissionId.accessibility.rawValue,
            label: FramePermissionId.accessibility.label,
            required: true,
            status: accessibilityTrusted ? .granted : .denied,
            canPrompt: guiCapable && !accessibilityTrusted && canPromptAccessibility,
            settingsUrl: FramePermissionId.accessibility.settingsURL,
            requiresRestart: false,
            watching: watchingAccessibility && !accessibilityTrusted,
            affects: FramePermissionId.accessibility.affects,
            checkedAtUnixMs: checkedAtUnixMs
        )
        let srItem = FramePermissionItem(
            id: FramePermissionId.screenRecording.rawValue,
            label: FramePermissionId.screenRecording.label,
            required: false,
            status: screenRecordingTrusted ? .granted : .notDetermined,
            canPrompt: guiCapable && !screenRecordingTrusted && canPromptScreenRecording,
            settingsUrl: FramePermissionId.screenRecording.settingsURL,
            requiresRestart: screenRecordingRequiresRestart && !screenRecordingTrusted,
            watching: watchingScreenRecording && !screenRecordingTrusted,
            affects: FramePermissionId.screenRecording.affects,
            checkedAtUnixMs: checkedAtUnixMs
        )
        return FramePermissionsSnapshot(
            schemaVersion: currentSchemaVersion,
            serviceId: FrameController.canonicalServiceId,
            guiCapable: guiCapable,
            items: [axItem, srItem]
        )
    }
}

/// Output payload returned by `frame.request_permission`.
public struct FramePermissionRequestResult: Codable, Sendable, Equatable {
    public let permission: String
    public let status: FramePermissionStatus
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
        status: FramePermissionStatus,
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

/// Coordinates macOS Accessibility & lazy Screen Recording status, `frame.request_permission`,
/// 5 s action-time prompt debouncing, and OwO v1 `StateTable` `"permissions"` snapshots.
/// Never prompts on startup and never triggers GUI prompts when `!guiCapable`.
public final class PermissionCoordinator: @unchecked Sendable {
    public static let defaultWatchTTLMs: UInt64 = 120_000
    public static let defaultActionPromptDebounceMs: UInt64 = 5_000

    public typealias SnapshotHandler = @Sendable (FramePermissionsSnapshot) -> Void
    public typealias RecheckHandler = @Sendable () -> Void

    private let lock = NSLock()
    private let backend: any FramePermissionBackend
    private let clock: any FrameClock
    public let guiCapable: Bool
    private let watchTTLMs: UInt64
    private let actionPromptDebounceMs: UInt64
    private var onSnapshotChanged: SnapshotHandler?
    private var onRecheckRequested: RecheckHandler?

    private var watchingUntilMs: [FramePermissionId: UInt64] = [:]
    private var lastActionPromptAtMs: [FramePermissionId: UInt64] = [:]
    private var hasPromptedAccessibility = false
    private var hasPromptedScreenRecording = false
    private var lastNotifiedSnapshot: FramePermissionsSnapshot?
    private var snapshotRevision: UInt64 = 0
    private var lastNotifiedRevision: UInt64 = 0
    private var screenRecordingRequiresRestart = false
    private let authPermLatch = AuthPermReportLatch()

    public init(
        backend: any FramePermissionBackend,
        clock: any FrameClock = SystemFrameClock(),
        guiCapable: Bool = false,
        watchTTLMs: UInt64 = PermissionCoordinator.defaultWatchTTLMs,
        actionPromptDebounceMs: UInt64 = PermissionCoordinator.defaultActionPromptDebounceMs,
        onSnapshotChanged: SnapshotHandler? = nil,
        onRecheckRequested: RecheckHandler? = nil
    ) {
        self.backend = backend
        self.clock = clock
        self.guiCapable = guiCapable
        self.watchTTLMs = watchTTLMs
        self.actionPromptDebounceMs = actionPromptDebounceMs
        self.onSnapshotChanged = onSnapshotChanged
        self.onRecheckRequested = onRecheckRequested
    }

    public func setSnapshotHandler(_ handler: SnapshotHandler?) {
        lock.withLock { onSnapshotChanged = handler }
    }

    public func setRecheckHandler(_ handler: RecheckHandler?) {
        lock.withLock { onRecheckRequested = handler }
    }

    public func isAccessibilityTrusted() -> Bool {
        backend.isAccessibilityTrusted()
    }

    public func isScreenRecordingTrusted() -> Bool {
        backend.isScreenRecordingTrusted()
    }

    /// Read-only snapshot of current TCC states (never prompts).
    public func currentSnapshot(nowMs: UInt64? = nil) -> FramePermissionsSnapshot {
        let monoNow = nowMs ?? clock.nowMs()
        let axTrusted = backend.isAccessibilityTrusted()
        let srTrusted = backend.isScreenRecordingTrusted()
        let checkedAt = clock.nowUnixMs()

        let (axWatching, srWatching, canPromptAx, canPromptSr): (Bool, Bool, Bool, Bool) = lock.withLock {
            if axTrusted {
                watchingUntilMs.removeValue(forKey: .accessibility)
                hasPromptedAccessibility = false
            }
            if srTrusted {
                watchingUntilMs.removeValue(forKey: .screenRecording)
                hasPromptedScreenRecording = false
            }
            return (
                isWatchingLocked(.accessibility, nowMs: monoNow),
                isWatchingLocked(.screenRecording, nowMs: monoNow),
                !hasPromptedAccessibility,
                !hasPromptedScreenRecording
            )
        }

        return FramePermissionsSnapshot.make(
            accessibilityTrusted: axTrusted,
            screenRecordingTrusted: srTrusted,
            guiCapable: guiCapable,
            watchingAccessibility: axWatching,
            watchingScreenRecording: srWatching,
            canPromptAccessibility: canPromptAx,
            canPromptScreenRecording: canPromptSr,
            screenRecordingRequiresRestart: lock.withLock { screenRecordingRequiresRestart },
            checkedAtUnixMs: checkedAt
        )
    }

    @discardableResult
    public func refreshAndNotifyIfChanged(force: Bool = false) -> FramePermissionsSnapshot {
        let snapshot = currentSnapshot()
        let revision: UInt64 = lock.withLock {
            snapshotRevision &+= 1
            return snapshotRevision
        }
        let callback: SnapshotHandler? = lock.withLock {
            let changed = force || lastNotifiedSnapshot.map { !$0.isEquivalentIgnoringTimestamps(to: snapshot) } ?? true
            if changed, revision >= lastNotifiedRevision {
                lastNotifiedSnapshot = snapshot
                lastNotifiedRevision = revision
                return onSnapshotChanged
            }
            return nil
        }
        callback?(snapshot)
        return snapshot
    }

    /// Prepares a reconnect-safe `auth.perm_report` for `dev.owo.frame`.
    public func prepareAuthPermReport() -> AuthPermReportLatch.PreparedReport? {
        let snap = currentSnapshot()
        let kit = PermissionsSnapshotV1(
            serviceId: snap.serviceId,
            guiCapable: snap.guiCapable,
            items: snap.items.map { item in
                PermissionItemV1(
                    id: item.id,
                    label: item.label,
                    required: item.required,
                    status: PermissionStatusV1(rawValue: item.status.rawValue) ?? .denied,
                    canPrompt: item.canPrompt,
                    settingsUrl: item.settingsUrl,
                    requiresRestart: item.requiresRestart,
                    watching: item.watching,
                    affects: item.affects,
                    checkedAtUnixMs: item.checkedAtUnixMs
                )
            }
        )
        return authPermLatch.prepareIfChanged(bundleId: "dev.owo.frame", snapshot: kit)
    }

    public func markAuthPermReported(_ token: AuthPermReportLatch.Token) {
        _ = authPermLatch.markReported(token)
    }

    public func resetAuthPermReportLatch() {
        authPermLatch.reset()
    }

    /// Action-time missing permission handler with strict 5 s debounce so rapid hotkey presses
    /// never spam OS Accessibility prompts or System Settings launches.
    @discardableResult
    public func handleActionTimeMissingPermission(_ permission: FramePermissionId) -> FramePermissionRequestResult? {
        let nowMs = clock.nowMs()
        let allowed: Bool = lock.withLock {
            if let last = lastActionPromptAtMs[permission], nowMs &- last < actionPromptDebounceMs {
                return false
            }
            lastActionPromptAtMs[permission] = nowMs
            return true
        }
        guard allowed else { return nil }
        return requestPermission(permission: permission, mode: .auto)
    }

    public func requestPermission(
        permission: FramePermissionId,
        mode: FramePermissionRequestMode = .auto
    ) -> FramePermissionRequestResult {
        let nowMs = clock.nowMs()
        let recheck = lock.withLock { onRecheckRequested }

        func currentStatus() -> FramePermissionStatus {
            switch permission {
            case .accessibility:
                return backend.isAccessibilityTrusted() ? .granted : .denied
            case .screenRecording:
                return backend.isScreenRecordingTrusted() ? .granted : .notDetermined
            }
        }

        let initial = currentStatus()

        if mode == .openSettings {
            if initial != .granted {
                setWatching(permission, nowMs: nowMs)
            }
            let opened: Bool
            if guiCapable {
                opened = (permission == .accessibility)
                    ? backend.openAccessibilitySettings()
                    : backend.openScreenRecordingSettings()
            } else {
                opened = false
            }
            let snap = refreshAndNotifyIfChanged()
            return FramePermissionRequestResult(
                permission: permission.rawValue,
                status: currentStatus(),
                actionTaken: opened ? "opened_settings" : "settings_url_returned",
                watching: snap.item(for: permission)?.watching ?? false,
                requiresRestart: false,
                settingsUrl: permission.settingsURL
            )
        }

        if initial == .granted {
            recheck?()
            lock.withLock {
                _ = watchingUntilMs.removeValue(forKey: permission)
                if permission == .accessibility {
                    hasPromptedAccessibility = false
                } else if permission == .screenRecording {
                    hasPromptedScreenRecording = false
                }
            }
            let snap = refreshAndNotifyIfChanged()
            return FramePermissionRequestResult(
                permission: permission.rawValue,
                status: .granted,
                actionTaken: "already_granted",
                watching: snap.item(for: permission)?.watching ?? false,
                requiresRestart: false,
                settingsUrl: permission.settingsURL
            )
        }

        if mode == .recheck {
            recheck?()
            let snap = refreshAndNotifyIfChanged()
            return FramePermissionRequestResult(
                permission: permission.rawValue,
                status: currentStatus(),
                actionTaken: "rechecked",
                watching: snap.item(for: permission)?.watching ?? false,
                requiresRestart: false,
                settingsUrl: permission.settingsURL
            )
        }

        setWatching(permission, nowMs: nowMs)

        let actionTaken: String
        if !guiCapable {
            // Headless mode never triggers GUI TCC popups; return settings_url for the caller.
            actionTaken = "settings_url_returned"
        } else {
            switch permission {
            case .accessibility:
                let alreadyPrompted: Bool = lock.withLock {
                    if mode == .auto && hasPromptedAccessibility {
                        return true
                    }
                    hasPromptedAccessibility = true
                    return false
                }
                if alreadyPrompted {
                    actionTaken = backend.openAccessibilitySettings()
                        ? "opened_settings"
                        : "settings_url_returned"
                } else {
                    backend.activateAppForPrompt()
                    let grantedNow = backend.requestAccessibilityPrompt()
                    if grantedNow || backend.isAccessibilityTrusted() {
                        lock.withLock {
                            _ = watchingUntilMs.removeValue(forKey: .accessibility)
                            hasPromptedAccessibility = false
                        }
                        actionTaken = "rearmed"
                    } else {
                        actionTaken = "prompted"
                    }
                }

            case .screenRecording:
                let alreadyPrompted: Bool = lock.withLock {
                    if mode == .auto && hasPromptedScreenRecording {
                        return true
                    }
                    hasPromptedScreenRecording = true
                    return false
                }
                if alreadyPrompted {
                    actionTaken = backend.openScreenRecordingSettings()
                        ? "opened_settings"
                        : "settings_url_returned"
                } else {
                    backend.activateAppForPrompt()
                    let grantedNow = backend.requestScreenRecordingPrompt()
                    if grantedNow || backend.isScreenRecordingTrusted() {
                        lock.withLock {
                            _ = watchingUntilMs.removeValue(forKey: .screenRecording)
                            hasPromptedScreenRecording = false
                            screenRecordingRequiresRestart = false
                        }
                        actionTaken = "rearmed"
                    } else {
                        lock.withLock { screenRecordingRequiresRestart = true }
                        actionTaken = "prompted"
                    }
                }
            }
        }

        let finalStatus = currentStatus()
        if finalStatus == .granted {
            recheck?()
        }
        let snap = refreshAndNotifyIfChanged()
        let requiresRestart = (permission == .screenRecording && finalStatus != .granted)
        return FramePermissionRequestResult(
            permission: permission.rawValue,
            status: finalStatus,
            actionTaken: actionTaken,
            watching: snap.item(for: permission)?.watching ?? false,
            requiresRestart: requiresRestart,
            settingsUrl: permission.settingsURL
        )
    }

    private func setWatching(_ permission: FramePermissionId, nowMs: UInt64) {
        lock.withLock {
            let (until, overflow) = nowMs.addingReportingOverflow(watchTTLMs)
            watchingUntilMs[permission] = overflow ? UInt64.max : until
        }
    }

    private func isWatchingLocked(_ permission: FramePermissionId, nowMs: UInt64) -> Bool {
        guard let deadline = watchingUntilMs[permission] else { return false }
        if nowMs >= deadline {
            watchingUntilMs.removeValue(forKey: permission)
            return false
        }
        return true
    }
}
