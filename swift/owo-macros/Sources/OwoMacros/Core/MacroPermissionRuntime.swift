import AppKit
import ApplicationServices
import Foundation
import IOKit.hid
import OwoCtlSwift
import OwoKit

/// Macros TCC seam: shared `TccOsAdapter` probes plus Input Monitoring tri-state,
/// `IOHIDRequestAccess`, and non-prompting Automation preflight.
public protocol SystemTCCAdapter: TccOsAdapter {
    func inputMonitoringStatus() -> MacroPermissionStatus
    @discardableResult
    func requestInputMonitoringPrompt() -> Bool
    func automationStatus(targetBundleId: String) -> MacroPermissionStatus
}

/// Live macOS adapter. Settings open and app activation stay on this seam.
public final class LiveSystemTCCAdapter: SystemTCCAdapter, @unchecked Sendable {
    public typealias OpenSettingsHandler = @Sendable (String) -> Bool
    public typealias ActivateAppHandler = @Sendable () -> Void

    public typealias AutomationStatusHandler = @Sendable (String) -> MacroPermissionStatus

    private let openSettingsURL: OpenSettingsHandler
    private let activateApp: ActivateAppHandler
    private let automationStatusChecker: AutomationStatusHandler

    public init(
        openSettingsURL: @escaping OpenSettingsHandler = LiveSystemTCCAdapter.defaultOpenSettings,
        activateApp: @escaping ActivateAppHandler = LiveSystemTCCAdapter.defaultActivateApp,
        automationStatusChecker: @escaping AutomationStatusHandler = { AppleEventsPreflight.checkStatus(targetBundleId: $0) }
    ) {
        self.openSettingsURL = openSettingsURL
        self.activateApp = activateApp
        self.automationStatusChecker = automationStatusChecker
    }

    public func isAccessibilityTrusted() -> Bool { AXIsProcessTrusted() }
    public func isPostEventAccessTrusted() -> Bool { CGPreflightPostEventAccess() }
    public func isScreenRecordingTrusted() -> Bool { CGPreflightScreenCaptureAccess() }
    public func isInputMonitoringTrusted() -> Bool { inputMonitoringStatus() == .granted }
    public func microphoneStatus() -> PermissionStatusV1 { .notDetermined }
    public func speechStatus() -> PermissionStatusV1 { .notDetermined }
    public func cameraStatus() -> PermissionStatusV1 { .notDetermined }

    public func inputMonitoringStatus() -> MacroPermissionStatus {
        switch IOHIDCheckAccess(kIOHIDRequestTypeListenEvent) {
        case kIOHIDAccessTypeGranted: return .granted
        case kIOHIDAccessTypeUnknown: return .notDetermined
        default: return .denied
        }
    }

    public func automationStatus(targetBundleId: String = AppleEventsPreflight.systemEventsBundleId) -> MacroPermissionStatus {
        automationStatusChecker(targetBundleId)
    }

    @discardableResult
    public func requestAccessibilityPrompt() -> Bool {
        AXIsProcessTrustedWithOptions(["AXTrustedCheckOptionPrompt": true] as CFDictionary)
    }

    @discardableResult
    public func requestScreenRecordingPrompt() -> Bool { CGRequestScreenCaptureAccess() }

    public func requestMicrophone(completion: @escaping @Sendable (PermissionStatusV1) -> Void) {
        completion(.notDetermined)
    }

    public func requestSpeech(completion: @escaping @Sendable (PermissionStatusV1) -> Void) {
        completion(.notDetermined)
    }

    public func requestCamera(completion: @escaping @Sendable (PermissionStatusV1) -> Void) {
        completion(.notDetermined)
    }

    @discardableResult
    public func requestInputMonitoringPrompt() -> Bool {
        IOHIDRequestAccess(kIOHIDRequestTypeListenEvent)
    }

    @discardableResult
    public func openAccessibilitySettings() -> Bool {
        openSettings(url: MacroPermissionId.accessibility.settingsURL)
    }

    @discardableResult
    public func openScreenRecordingSettings() -> Bool {
        openSettings(url: "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
    }

    @discardableResult
    public func openSettings(url: String) -> Bool {
        openSettingsURL(url)
    }

    public func activateAppForPrompt() {
        activateApp()
    }

    public static func defaultOpenSettings(_ urlString: String) -> Bool {
        guard let url = URL(string: urlString) else { return false }
        if Thread.isMainThread {
            return MainActor.assumeIsolated { NSWorkspace.shared.open(url) }
        }
        final class OpenResult: @unchecked Sendable {
            private let lock = NSLock()
            var opened = false
            func set(_ value: Bool) { lock.lock(); opened = value; lock.unlock() }
            func get() -> Bool { lock.lock(); defer { lock.unlock() }; return opened }
        }
        let result = OpenResult()
        let sem = DispatchSemaphore(value: 0)
        DispatchQueue.main.async {
            result.set(NSWorkspace.shared.open(url))
            sem.signal()
        }
        _ = sem.wait(timeout: .now() + .milliseconds(500))
        return result.get()
    }

    public static func defaultActivateApp() {
        if Thread.isMainThread {
            MainActor.assumeIsolated { NSApp.activate(ignoringOtherApps: true) }
            return
        }
        let sem = DispatchSemaphore(value: 0)
        DispatchQueue.main.async {
            NSApp.activate(ignoringOtherApps: true)
            sem.signal()
        }
        _ = sem.wait(timeout: .now() + .milliseconds(250))
    }
}

/// Deterministic fake adapter for runtime tests. Never shows OS popups.
public final class FakeSystemTCCAdapter: SystemTCCAdapter, @unchecked Sendable {
    private let lock = NSLock()
    public var accessibilityTrusted: Bool
    public var inputMonitoring: MacroPermissionStatus
    public var automation: MacroPermissionStatus
    public var promptGrantsImmediately: Bool
    public private(set) var accessibilityPromptCount = 0
    public private(set) var inputMonitoringPromptCount = 0
    public private(set) var activateCount = 0
    public private(set) var openedSettingsURLs: [String] = []

    public init(
        accessibilityTrusted: Bool = false,
        inputMonitoring: MacroPermissionStatus = .denied,
        automation: MacroPermissionStatus = .notDetermined,
        promptGrantsImmediately: Bool = false
    ) {
        self.accessibilityTrusted = accessibilityTrusted
        self.inputMonitoring = inputMonitoring
        self.automation = automation
        self.promptGrantsImmediately = promptGrantsImmediately
    }

    public func isAccessibilityTrusted() -> Bool { lock.withLock { accessibilityTrusted } }
    public func isPostEventAccessTrusted() -> Bool { isAccessibilityTrusted() }
    public func isScreenRecordingTrusted() -> Bool { false }
    public func isInputMonitoringTrusted() -> Bool { inputMonitoringStatus() == .granted }
    public func microphoneStatus() -> PermissionStatusV1 { .notDetermined }
    public func speechStatus() -> PermissionStatusV1 { .notDetermined }
    public func cameraStatus() -> PermissionStatusV1 { .notDetermined }
    public func inputMonitoringStatus() -> MacroPermissionStatus { lock.withLock { inputMonitoring } }
    public func automationStatus(targetBundleId: String) -> MacroPermissionStatus { lock.withLock { automation } }

    @discardableResult
    public func requestAccessibilityPrompt() -> Bool {
        lock.withLock {
            accessibilityPromptCount += 1
            if promptGrantsImmediately { accessibilityTrusted = true }
            return accessibilityTrusted
        }
    }

    @discardableResult
    public func requestScreenRecordingPrompt() -> Bool { false }
    public func requestMicrophone(completion: @escaping @Sendable (PermissionStatusV1) -> Void) { completion(.notDetermined) }
    public func requestSpeech(completion: @escaping @Sendable (PermissionStatusV1) -> Void) { completion(.notDetermined) }
    public func requestCamera(completion: @escaping @Sendable (PermissionStatusV1) -> Void) { completion(.notDetermined) }

    @discardableResult
    public func requestInputMonitoringPrompt() -> Bool {
        lock.withLock {
            inputMonitoringPromptCount += 1
            if promptGrantsImmediately { inputMonitoring = .granted }
            return inputMonitoring == .granted
        }
    }

    @discardableResult
    public func openAccessibilitySettings() -> Bool { openSettings(url: MacroPermissionId.accessibility.settingsURL) }
    @discardableResult
    public func openScreenRecordingSettings() -> Bool { false }

    @discardableResult
    public func openSettings(url: String) -> Bool {
        lock.withLock {
            openedSettingsURLs.append(url)
            return true
        }
    }

    public func activateAppForPrompt() {
        lock.withLock { activateCount += 1 }
    }
}

/// Dumb arming seam. `DaemonInputLoop` implements this; tests use `FakeMacroInputArmingPort`.
public protocol MacroInputArmingPort: AnyObject, Sendable {
    var isHotkeyArmed: Bool { get }
    var isHidArmed: Bool { get }
    var isUnarmedTimerActive: Bool { get }
    func armHotkey() throws
    func disarmHotkey()
    func armHid() throws
    func disarmHid()
    func setUnarmedTimerEnabled(_ enabled: Bool)
    func scheduleArmingPass(_ pass: @escaping @Sendable () -> Void)
}

/// In-memory arming port for Tier 1 runtime tests.
public final class FakeMacroInputArmingPort: MacroInputArmingPort, @unchecked Sendable {
    private let lock = NSLock()
    public var hidStartError: Error?
    public var hotkeyStartError: Error?
    private var hotkeyArmed = false
    private var hidArmed = false
    private var timerActive = false
    public private(set) var leakedTimerAfterArmed = false

    public init() {}

    public var isHotkeyArmed: Bool { lock.withLock { hotkeyArmed } }
    public var isHidArmed: Bool { lock.withLock { hidArmed } }
    public var isUnarmedTimerActive: Bool { lock.withLock { timerActive } }

    public func armHotkey() throws {
        try lock.withLock {
            if let hotkeyStartError { throw hotkeyStartError }
            hotkeyArmed = true
        }
    }

    public func disarmHotkey() {
        lock.withLock { hotkeyArmed = false }
    }

    public func armHid() throws {
        try lock.withLock {
            if let hidStartError { throw hidStartError }
            hidArmed = true
        }
    }

    public func disarmHid() {
        lock.withLock { hidArmed = false }
    }

    public func setUnarmedTimerEnabled(_ enabled: Bool) {
        lock.withLock {
            timerActive = enabled
            if enabled && hotkeyArmed && hidArmed {
                leakedTimerAfterArmed = true
            }
        }
    }

    public func scheduleArmingPass(_ pass: @escaping @Sendable () -> Void) {
        pass()
    }
}

/// Outbound StateTable / auth.perm_report sink. Tests record; the daemon publishes.
public protocol MacroPermissionOutboundSink: AnyObject, Sendable {
    func publishPermissions(_ snapshot: MacroPermissionsSnapshot) throws
    func reportToAuthd(_ arguments: [String: JSONValue]) throws
}

public final class FakeMacroPermissionOutboundSink: MacroPermissionOutboundSink, @unchecked Sendable {
    private let lock = NSLock()
    public private(set) var publishedSnapshots: [MacroPermissionsSnapshot] = []
    public private(set) var authReports: [[String: JSONValue]] = []
    public var failNextReport = false

    public init() {}

    public func publishPermissions(_ snapshot: MacroPermissionsSnapshot) {
        lock.withLock { publishedSnapshots.append(snapshot) }
    }

    public func reportToAuthd(_ arguments: [String: JSONValue]) throws {
        let shouldFail = lock.withLock { () -> Bool in
            if failNextReport {
                failNextReport = false
                return true
            }
            return false
        }
        if shouldFail {
            throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "auth restarting"))
        }
        lock.withLock { authReports.append(arguments) }
    }
}

/// Single owner of macros TCC probing, auto-rearm, `requires_restart`, and `auth.perm_report`.
public final class MacroPermissionRuntime: @unchecked Sendable {
    public static let defaultWatchTTLMs: UInt64 = 120_000
    public static let defaultActionPromptDebounceMs: UInt64 = 5_000
    public static let accessibilityNotificationName = Notification.Name("com.apple.accessibility.api")

    public typealias SnapshotHandler = @Sendable (MacroPermissionsSnapshot) -> Void

    private let lock = NSLock()
    private let adapter: any SystemTCCAdapter
    private var arming: (any MacroInputArmingPort)?
    private let clock: MacroClock
    public let guiCapable: Bool
    private let watchTTLMs: UInt64
    private let actionPromptDebounceMs: UInt64
    private let hasDeviceBindings: @Sendable () -> Bool
    private let hasHidSource: Bool
    private let coordinator: TccPermissionCoordinator
    private let outbound: (any MacroPermissionOutboundSink)?
    private let onSnapshotChanged: SnapshotHandler?

    private var hidRequiresRestartStorage = false
    private var hasPromptedAccessibility = false
    private var watchingUntilMs: [MacroPermissionId: UInt64] = [:]
    private var lastActionPromptAtMs: [MacroPermissionId: UInt64] = [:]
    private var lastNotifiedSnapshot: MacroPermissionsSnapshot?
    private var pendingSnapshot: MacroPermissionsSnapshot?
    private var authOnline = false
    private var pendingAuthReport: AuthPermReportLatch.PreparedReport?
    private var rearmHandler: (@Sendable () -> Void)?

    public var hidRequiresRestart: Bool {
        lock.withLock { hidRequiresRestartStorage }
    }

    public init(
        adapter: any SystemTCCAdapter,
        arming: (any MacroInputArmingPort)? = nil,
        clock: MacroClock = UptimeClock(),
        guiCapable: Bool = false,
        watchTTLMs: UInt64 = MacroPermissionRuntime.defaultWatchTTLMs,
        actionPromptDebounceMs: UInt64 = MacroPermissionRuntime.defaultActionPromptDebounceMs,
        hasDeviceBindings: @escaping @Sendable () -> Bool = { true },
        hasHidSource: Bool = false,
        outbound: (any MacroPermissionOutboundSink)? = nil,
        onSnapshotChanged: SnapshotHandler? = nil
    ) {
        self.adapter = adapter
        self.arming = arming
        self.clock = clock
        self.guiCapable = guiCapable
        self.watchTTLMs = watchTTLMs
        self.actionPromptDebounceMs = actionPromptDebounceMs
        self.hasDeviceBindings = hasDeviceBindings
        self.hasHidSource = hasHidSource
        self.outbound = outbound
        self.onSnapshotChanged = onSnapshotChanged
        self.coordinator = TccPermissionCoordinator(
            adapter: adapter,
            descriptors: [
                .init(
                    id: MacroPermissionId.accessibility.rawValue,
                    label: MacroPermissionId.accessibility.label,
                    required: true,
                    settingsUrl: MacroPermissionId.accessibility.settingsURL,
                    affects: MacroPermissionId.accessibility.affects
                ),
                .init(
                    id: MacroPermissionId.inputMonitoring.rawValue,
                    label: MacroPermissionId.inputMonitoring.label,
                    required: true,
                    settingsUrl: MacroPermissionId.inputMonitoring.settingsURL,
                    affects: MacroPermissionId.inputMonitoring.affects
                ),
                .init(
                    id: MacroPermissionId.automation.rawValue,
                    label: MacroPermissionId.automation.label,
                    required: false,
                    settingsUrl: MacroPermissionId.automation.settingsURL,
                    affects: MacroPermissionId.automation.affects
                ),
            ],
            serviceId: MacroDispatcher.canonicalServiceId,
            bundleId: MacroPermissionId.canonicalBundleId,
            guiCapable: guiCapable,
            watchTTLMs: watchTTLMs,
            actionPromptDebounceMs: actionPromptDebounceMs
        )
    }

    public func isAccessibilityTrusted() -> Bool { adapter.isAccessibilityTrusted() }
    public func inputMonitoringStatus() -> MacroPermissionStatus { adapter.inputMonitoringStatus() }
    public func automationStatus(targetBundleId: String = AppleEventsPreflight.systemEventsBundleId) -> MacroPermissionStatus {
        adapter.automationStatus(targetBundleId: targetBundleId)
    }

    public func currentSnapshot(nowMs: UInt64? = nil) -> MacroPermissionsSnapshot {
        let monoNow = nowMs ?? clock.nowMs()
        let axTrusted = adapter.isAccessibilityTrusted()
        let hidStatus = adapter.inputMonitoringStatus()
        let autoStatus = adapter.automationStatus(targetBundleId: AppleEventsPreflight.systemEventsBundleId)
        let deviceRequired = hasDeviceBindings()
        let checkedAt = clock.unixEpochMs()

        lock.lock()
        if axTrusted {
            watchingUntilMs.removeValue(forKey: .accessibility)
            hasPromptedAccessibility = false
        }
        if hidStatus == .granted && !hidRequiresRestartStorage {
            watchingUntilMs.removeValue(forKey: .inputMonitoring)
        }
        if autoStatus == .granted {
            watchingUntilMs.removeValue(forKey: .automation)
        }
        let axWatching = isWatchingLocked(.accessibility, nowMs: monoNow)
        let hidWatching = isWatchingLocked(.inputMonitoring, nowMs: monoNow)
        let autoWatching = isWatchingLocked(.automation, nowMs: monoNow)
        let canPromptAx = !hasPromptedAccessibility
        let restart = hidRequiresRestartStorage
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

    @discardableResult
    public func refreshAndNotifyIfChanged(force: Bool = false) -> MacroPermissionsSnapshot {
        let snapshot = currentSnapshot()
        lock.lock()
        let changed = force || lastNotifiedSnapshot.map { !$0.isEquivalentIgnoringTimestamps(to: snapshot) } ?? true
        if changed {
            lastNotifiedSnapshot = snapshot
            pendingSnapshot = snapshot
        }
        let cb = changed ? onSnapshotChanged : nil
        lock.unlock()
        if changed {
            cb?(snapshot)
        }
        return snapshot
    }

    /// Drops a queued StateTable snapshot after the caller already published it.
    public func discardPendingSnapshot() {
        lock.withLock { pendingSnapshot = nil }
    }

    public func setRearmHandler(_ handler: (@Sendable () -> Void)?) {
        lock.withLock { rearmHandler = handler }
    }

    public func attachArming(_ port: any MacroInputArmingPort) {
        lock.withLock { arming = port }
    }

    public func setHidRequiresRestart(_ requiresRestart: Bool) {
        lock.withLock { hidRequiresRestartStorage = requiresRestart }
        _ = refreshAndNotifyIfChanged()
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

    /// One arming pass: probe TCC, command the dumb input loop, latch macOS 15 restart.
    public func attemptArming() {
        if let rearm = lock.withLock({ rearmHandler }) {
            rearm()
            return
        }
        if let arming = lock.withLock({ arming }) {
            arming.scheduleArmingPass { [weak self] in
                self?.performArmingPass()
            }
            return
        }
        performArmingPass()
    }

    /// Arming policy that must run on the input `CFRunLoop` thread in production.
    public func performArmingPass() {
        guard let arming = lock.withLock({ arming }) else {
            _ = refreshAndNotifyIfChanged()
            return
        }
        let axTrusted = adapter.isAccessibilityTrusted()
        let hidStatus = adapter.inputMonitoringStatus()

        if arming.isHotkeyArmed && !axTrusted {
            arming.disarmHotkey()
        }
        if !arming.isHotkeyArmed {
            do {
                try arming.armHotkey()
            } catch {
                // Fail closed: stay unarmed until the next pass.
            }
        }

        if hasHidSource {
            if arming.isHidArmed && hidStatus != .granted {
                arming.disarmHid()
                lock.withLock { hidRequiresRestartStorage = false }
            }
            if !arming.isHidArmed {
                do {
                    try arming.armHid()
                    lock.withLock { hidRequiresRestartStorage = false }
                } catch let err as HidKeypadError {
                    if case .inputMonitoringPermissionDenied = err, hidStatus == .granted {
                        lock.withLock { hidRequiresRestartStorage = true }
                    }
                } catch {
                    // Stay unarmed.
                }
            }
        }

        let restart = hidRequiresRestart
        let needsTimer = !arming.isHotkeyArmed || (hasHidSource && !arming.isHidArmed && !restart)
        arming.setUnarmedTimerEnabled(needsTimer)
        _ = refreshAndNotifyIfChanged()
    }

    public func onAuthOnlineChanged(_ online: Bool) {
        lock.lock()
        authOnline = online
        if !online {
            coordinator.resetAuthPermReportLatch()
            pendingAuthReport = nil
        }
        lock.unlock()
        if online {
            enqueueAuthReportIfNeeded()
        }
    }

    public func onSessionReset() {
        lock.lock()
        coordinator.resetAuthPermReportLatch()
        pendingAuthReport = nil
        authOnline = false
        lock.unlock()
    }

    public func drainPendingOutbound() throws {
        if let snapshot = lock.withLock({ () -> MacroPermissionsSnapshot? in
            let snap = pendingSnapshot
            pendingSnapshot = nil
            return snap
        }) {
            do {
                try outbound?.publishPermissions(snapshot)
            } catch {
                lock.withLock {
                    if pendingSnapshot == nil {
                        pendingSnapshot = snapshot
                    }
                }
                throw error
            }
        }
        enqueueAuthReportIfNeeded()
        let prepared = lock.withLock { () -> AuthPermReportLatch.PreparedReport? in
            let report = pendingAuthReport
            pendingAuthReport = nil
            return report
        }
        guard let prepared else { return }
        guard let outbound else {
            lock.withLock {
                if pendingAuthReport == nil {
                    pendingAuthReport = prepared
                }
            }
            return
        }
        do {
            try outbound.reportToAuthd(prepared.arguments)
            _ = coordinator.markAuthPermReported(prepared.token)
        } catch {
            lock.withLock {
                if pendingAuthReport == nil {
                    pendingAuthReport = prepared
                }
            }
            throw error
        }
    }

    public func installObservers(
        distributedNotificationCenter: NotificationCenter? = DistributedNotificationCenter.default(),
        appNotificationCenter: NotificationCenter? = NotificationCenter.default
    ) -> MacroPermissionObserverBag {
        MacroPermissionObserverBag(
            runtime: self,
            distributedNotificationCenter: distributedNotificationCenter,
            appNotificationCenter: appNotificationCenter
        )
    }

    private func enqueueAuthReportIfNeeded() {
        let online = lock.withLock { authOnline }
        guard online else { return }
        let snapshot = currentSnapshot()
        guard let prepared = coordinator.prepareAuthPermReport(snapshot: snapshot) else { return }
        lock.withLock { pendingAuthReport = prepared }
    }

    private func requestPermissionInternal(
        permission: MacroPermissionId,
        mode: MacroPermissionRequestMode,
        allowAppActivation: Bool,
        allowSettingsLaunch: Bool
    ) -> MacroPermissionRequestResult {
        let nowMs = clock.nowMs()

        func currentStatus() -> MacroPermissionStatus {
            switch permission {
            case .accessibility:
                return adapter.isAccessibilityTrusted() ? .granted : .denied
            case .inputMonitoring:
                return adapter.inputMonitoringStatus()
            case .automation:
                return adapter.automationStatus(targetBundleId: AppleEventsPreflight.systemEventsBundleId)
            }
        }

        let initialStatus = currentStatus()

        if mode == .openSettings {
            lock.lock()
            let restart = (permission == .inputMonitoring) ? hidRequiresRestartStorage : false
            if initialStatus != .granted || restart {
                let (until, overflow) = nowMs.addingReportingOverflow(watchTTLMs)
                watchingUntilMs[permission] = overflow ? UInt64.max : until
            }
            lock.unlock()
            let actionTaken = (guiCapable && allowSettingsLaunch && adapter.openSettings(url: permission.settingsURL))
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
            attemptArming()
            lock.lock()
            let restart = (permission == .inputMonitoring) ? hidRequiresRestartStorage : false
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
            attemptArming()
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
            if hasPromptedAccessibility {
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
            actionTaken = "settings_url_returned"
        } else {
            switch permission {
            case .accessibility:
                if !shouldPromptAccessibility {
                    actionTaken = (allowSettingsLaunch && adapter.openSettings(url: permission.settingsURL))
                        ? "opened_settings"
                        : "settings_url_returned"
                } else {
                    if allowAppActivation {
                        adapter.activateAppForPrompt()
                    }
                    let grantedNow = adapter.requestAccessibilityPrompt()
                    if grantedNow || adapter.isAccessibilityTrusted() {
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
                        adapter.activateAppForPrompt()
                    }
                    let grantedNow = adapter.requestInputMonitoringPrompt()
                    if grantedNow || adapter.inputMonitoringStatus() == .granted {
                        lock.lock()
                        if !hidRequiresRestartStorage {
                            watchingUntilMs.removeValue(forKey: .inputMonitoring)
                        }
                        lock.unlock()
                        actionTaken = "rearmed"
                    } else {
                        actionTaken = "prompted"
                    }
                } else {
                    actionTaken = (allowSettingsLaunch && adapter.openSettings(url: permission.settingsURL))
                        ? "opened_settings"
                        : "settings_url_returned"
                }
            case .automation:
                actionTaken = (allowSettingsLaunch && adapter.openSettings(url: permission.settingsURL))
                    ? "opened_settings"
                    : "settings_url_returned"
            }
        }

        let finalStatus = currentStatus()
        if finalStatus == .granted {
            attemptArming()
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

/// Owns TCC notification observers for `MacroPermissionRuntime`.
public final class MacroPermissionObserverBag: @unchecked Sendable {
    private let runtime: MacroPermissionRuntime
    private let distributedNotificationCenter: NotificationCenter?
    private let appNotificationCenter: NotificationCenter?
    private let observerLock = NSLock()
    private var axObserverToken: NSObjectProtocol?
    private var axDistributedTarget: DistributedNotificationTarget?
    private var appActiveObserverToken: NSObjectProtocol?
    private var followUpWork: DispatchWorkItem?

    private final class DistributedNotificationTarget: NSObject, @unchecked Sendable {
        let onFire: @Sendable () -> Void
        init(onFire: @escaping @Sendable () -> Void) { self.onFire = onFire }
        @objc func handleNotification(_ note: Notification) { onFire() }
    }

    init(
        runtime: MacroPermissionRuntime,
        distributedNotificationCenter: NotificationCenter?,
        appNotificationCenter: NotificationCenter?
    ) {
        self.runtime = runtime
        self.distributedNotificationCenter = distributedNotificationCenter
        self.appNotificationCenter = appNotificationCenter
        install()
    }

    deinit { remove() }

    private func install() {
        observerLock.lock()
        defer { observerLock.unlock() }
        let handleAccessibilityChange: @Sendable () -> Void = { [weak self] in
            self?.runtime.attemptArming()
            let work = DispatchWorkItem { [weak self] in
                self?.runtime.attemptArming()
            }
            self?.followUpWork?.cancel()
            self?.followUpWork = work
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + .milliseconds(250), execute: work)
        }
        if let distCenter = distributedNotificationCenter as? DistributedNotificationCenter, axDistributedTarget == nil {
            let target = DistributedNotificationTarget(onFire: handleAccessibilityChange)
            distCenter.addObserver(
                target,
                selector: #selector(DistributedNotificationTarget.handleNotification(_:)),
                name: MacroPermissionRuntime.accessibilityNotificationName,
                object: nil,
                suspensionBehavior: .deliverImmediately
            )
            axDistributedTarget = target
        } else if let distCenter = distributedNotificationCenter, axObserverToken == nil {
            axObserverToken = distCenter.addObserver(
                forName: MacroPermissionRuntime.accessibilityNotificationName,
                object: nil,
                queue: nil
            ) { _ in
                handleAccessibilityChange()
            }
        }
        if let appCenter = appNotificationCenter, appActiveObserverToken == nil {
            appActiveObserverToken = appCenter.addObserver(
                forName: NSApplication.didBecomeActiveNotification,
                object: nil,
                queue: nil
            ) { [weak self] _ in
                self?.runtime.attemptArming()
            }
        }
    }

    public func remove() {
        observerLock.lock()
        let axTok = axObserverToken
        let axTarget = axDistributedTarget
        let appTok = appActiveObserverToken
        let work = followUpWork
        axObserverToken = nil
        axDistributedTarget = nil
        appActiveObserverToken = nil
        followUpWork = nil
        observerLock.unlock()
        work?.cancel()
        if let axTarget { distributedNotificationCenter?.removeObserver(axTarget) }
        if let axTok { distributedNotificationCenter?.removeObserver(axTok) }
        if let appTok { appNotificationCenter?.removeObserver(appTok) }
    }
}

/// Bridges existing hotkey/HID fakes onto `SystemTCCAdapter` for older tests.
public final class SourceBackedSystemTCCAdapter: SystemTCCAdapter, @unchecked Sendable {
    private let hotkeySource: GlobalHotkeySource
    private let hidSource: HidKeypadSource?
    private let appleEventsStatusChecker: @Sendable () -> MacroPermissionStatus
    private let openSettingsURL: @Sendable (String) -> Bool
    private let activateApp: @Sendable () -> Void

    public init(
        hotkeySource: GlobalHotkeySource,
        hidSource: HidKeypadSource? = nil,
        appleEventsStatusChecker: @escaping @Sendable () -> MacroPermissionStatus = { AppleEventsPreflight.checkStatus() },
        openSettingsURL: @escaping @Sendable (String) -> Bool = { _ in false },
        activateApp: @escaping @Sendable () -> Void = {}
    ) {
        self.hotkeySource = hotkeySource
        self.hidSource = hidSource
        self.appleEventsStatusChecker = appleEventsStatusChecker
        self.openSettingsURL = openSettingsURL
        self.activateApp = activateApp
    }

    public func isAccessibilityTrusted() -> Bool {
        (hotkeySource as? MacroAccessibilityProbe)?.isAccessibilityTrusted() ?? LiveSystemTCCAdapter().isAccessibilityTrusted()
    }
    public func isPostEventAccessTrusted() -> Bool { isAccessibilityTrusted() }
    public func isScreenRecordingTrusted() -> Bool { false }
    public func isInputMonitoringTrusted() -> Bool { inputMonitoringStatus() == .granted }
    public func microphoneStatus() -> PermissionStatusV1 { .notDetermined }
    public func speechStatus() -> PermissionStatusV1 { .notDetermined }
    public func cameraStatus() -> PermissionStatusV1 { .notDetermined }
    public func inputMonitoringStatus() -> MacroPermissionStatus {
        if let hid = hidSource as? MacroInputMonitoringProbe {
            return hid.inputMonitoringAccessStatus()
        }
        if let hotkey = hotkeySource as? MacroAccessibilityProbe {
            return hotkey.isInputMonitoringTrusted() ? .granted : .denied
        }
        return LiveSystemTCCAdapter().inputMonitoringStatus()
    }
    public func automationStatus(targetBundleId: String) -> MacroPermissionStatus {
        if targetBundleId == AppleEventsPreflight.systemEventsBundleId {
            return appleEventsStatusChecker()
        }
        return AppleEventsPreflight.checkStatus(targetBundleId: targetBundleId)
    }
    @discardableResult
    public func requestAccessibilityPrompt() -> Bool {
        (hotkeySource as? MacroAccessibilityProbe)?.requestAccessibilityAccess()
            ?? LiveSystemTCCAdapter().requestAccessibilityPrompt()
    }
    @discardableResult
    public func requestScreenRecordingPrompt() -> Bool { false }
    public func requestMicrophone(completion: @escaping @Sendable (PermissionStatusV1) -> Void) { completion(.notDetermined) }
    public func requestSpeech(completion: @escaping @Sendable (PermissionStatusV1) -> Void) { completion(.notDetermined) }
    public func requestCamera(completion: @escaping @Sendable (PermissionStatusV1) -> Void) { completion(.notDetermined) }
    @discardableResult
    public func requestInputMonitoringPrompt() -> Bool {
        (hidSource as? MacroInputMonitoringProbe)?.requestInputMonitoringAccess() ?? false
    }
    @discardableResult
    public func openAccessibilitySettings() -> Bool { openSettings(url: MacroPermissionId.accessibility.settingsURL) }
    @discardableResult
    public func openScreenRecordingSettings() -> Bool { false }
    @discardableResult
    public func openSettings(url: String) -> Bool { openSettingsURL(url) }
    public func activateAppForPrompt() { activateApp() }
}
