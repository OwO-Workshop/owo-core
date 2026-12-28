import ApplicationServices
@preconcurrency import AVFoundation
import CoreGraphics
import Foundation
@preconcurrency import Speech

/// Injectable macOS TCC seam so unit/sim tests never show OS permission popups.
public protocol TccOsAdapter: Sendable {
    /// Raw Accessibility trust (`AXIsProcessTrusted`).
    func isAccessibilityTrusted() -> Bool
    /// PostEvent / input-synthesis trust (`CGPreflightPostEventAccess`).
    func isPostEventAccessTrusted() -> Bool
    /// Screen Recording preflight.
    func isScreenRecordingTrusted() -> Bool
    /// Input Monitoring preflight when the product declares HID listening.
    func isInputMonitoringTrusted() -> Bool
    /// Microphone TCC status.
    func microphoneStatus() -> PermissionStatusV1
    /// Speech Recognition TCC status.
    func speechStatus() -> PermissionStatusV1
    /// Camera TCC status.
    func cameraStatus() -> PermissionStatusV1
    /// Shows the Accessibility prompt when the OS still allows it.
    @discardableResult
    func requestAccessibilityPrompt() -> Bool
    /// Shows the Screen Recording prompt when the OS still allows it.
    @discardableResult
    func requestScreenRecordingPrompt() -> Bool
    /// Shows the Microphone prompt when the OS still allows it.
    func requestMicrophone(completion: @escaping @Sendable (PermissionStatusV1) -> Void)
    /// Shows the Speech Recognition prompt when the OS still allows it.
    func requestSpeech(completion: @escaping @Sendable (PermissionStatusV1) -> Void)
    /// Shows the Camera prompt when the OS still allows it.
    func requestCamera(completion: @escaping @Sendable (PermissionStatusV1) -> Void)
    /// Opens System Settings for Accessibility.
    @discardableResult
    func openAccessibilitySettings() -> Bool
    /// Opens System Settings for Screen Recording.
    @discardableResult
    func openScreenRecordingSettings() -> Bool
    /// Opens a System Settings URL without AppKit focus APIs.
    @discardableResult
    func openSettings(url: String) -> Bool
    /// Activates the app so a TCC prompt can appear.
    func activateAppForPrompt()
}

/// Live macOS adapter. Compound Accessibility requires PostEvent when `requiresPostEvent` is true.
public struct LiveMacTccOsAdapter: TccOsAdapter {
    public init() {}

    public func isAccessibilityTrusted() -> Bool { AXIsProcessTrusted() }
    public func isPostEventAccessTrusted() -> Bool { CGPreflightPostEventAccess() }
    public func isScreenRecordingTrusted() -> Bool { CGPreflightScreenCaptureAccess() }
    public func isInputMonitoringTrusted() -> Bool { CGPreflightListenEventAccess() }
    public func microphoneStatus() -> PermissionStatusV1 { mapAVStatus(AVCaptureDevice.authorizationStatus(for: .audio)) }
    public func speechStatus() -> PermissionStatusV1 { mapSpeechStatus(SFSpeechRecognizer.authorizationStatus()) }
    public func cameraStatus() -> PermissionStatusV1 { mapAVStatus(AVCaptureDevice.authorizationStatus(for: .video)) }

    @discardableResult
    public func requestAccessibilityPrompt() -> Bool {
        let options = ["AXTrustedCheckOptionPrompt": true] as CFDictionary
        return AXIsProcessTrustedWithOptions(options)
    }

    @discardableResult
    public func requestScreenRecordingPrompt() -> Bool {
        CGRequestScreenCaptureAccess()
    }

    public func requestMicrophone(completion: @escaping @Sendable (PermissionStatusV1) -> Void) {
        AVCaptureDevice.requestAccess(for: .audio) { granted in
            completion(granted ? .granted : self.microphoneStatus())
        }
    }

    public func requestSpeech(completion: @escaping @Sendable (PermissionStatusV1) -> Void) {
        SFSpeechRecognizer.requestAuthorization { status in
            completion(mapSpeechStatus(status))
        }
    }

    public func requestCamera(completion: @escaping @Sendable (PermissionStatusV1) -> Void) {
        AVCaptureDevice.requestAccess(for: .video) { granted in
            completion(granted ? .granted : self.cameraStatus())
        }
    }

    @discardableResult
    public func openAccessibilitySettings() -> Bool {
        openTccSettingsURL("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
    }

    @discardableResult
    public func openScreenRecordingSettings() -> Bool {
        openTccSettingsURL("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
    }

    @discardableResult
    public func openSettings(url: String) -> Bool {
        openTccSettingsURL(url)
    }

    public func activateAppForPrompt() {}
}

/// Deterministic fake adapter for coordinator tests.
public final class FakeTccOsAdapter: TccOsAdapter, @unchecked Sendable {
    private let lock = NSLock()
    public var accessibilityTrusted: Bool
    public var postEventTrusted: Bool
    public var screenRecordingTrusted: Bool
    public var inputMonitoringTrusted: Bool
    public var microphone: PermissionStatusV1
    public var speech: PermissionStatusV1
    public var camera: PermissionStatusV1
    public var promptGrantsImmediately: Bool
    public var holdMediaPrompts: Bool
    public private(set) var accessibilityPromptCount = 0
    public private(set) var screenRecordingPromptCount = 0
    public private(set) var microphonePromptCount = 0
    public private(set) var speechPromptCount = 0
    public private(set) var cameraPromptCount = 0
    public private(set) var openAccessibilitySettingsCount = 0
    public private(set) var openScreenRecordingSettingsCount = 0
    public private(set) var openedSettingsURLs: [String] = []
    private var pendingMicrophone: (@Sendable (PermissionStatusV1) -> Void)?
    private var pendingSpeech: (@Sendable (PermissionStatusV1) -> Void)?
    private var pendingCamera: (@Sendable (PermissionStatusV1) -> Void)?

    public init(
        accessibilityTrusted: Bool = false,
        postEventTrusted: Bool = false,
        screenRecordingTrusted: Bool = false,
        inputMonitoringTrusted: Bool = false,
        microphone: PermissionStatusV1 = .notDetermined,
        speech: PermissionStatusV1 = .notDetermined,
        camera: PermissionStatusV1 = .notDetermined,
        promptGrantsImmediately: Bool = false,
        holdMediaPrompts: Bool = false
    ) {
        self.accessibilityTrusted = accessibilityTrusted
        self.postEventTrusted = postEventTrusted
        self.screenRecordingTrusted = screenRecordingTrusted
        self.inputMonitoringTrusted = inputMonitoringTrusted
        self.microphone = microphone
        self.speech = speech
        self.camera = camera
        self.promptGrantsImmediately = promptGrantsImmediately
        self.holdMediaPrompts = holdMediaPrompts
    }

    public func isAccessibilityTrusted() -> Bool { lock.withLock { accessibilityTrusted } }
    public func isPostEventAccessTrusted() -> Bool { lock.withLock { postEventTrusted } }
    public func isScreenRecordingTrusted() -> Bool { lock.withLock { screenRecordingTrusted } }
    public func isInputMonitoringTrusted() -> Bool { lock.withLock { inputMonitoringTrusted } }
    public func microphoneStatus() -> PermissionStatusV1 { lock.withLock { microphone } }
    public func speechStatus() -> PermissionStatusV1 { lock.withLock { speech } }
    public func cameraStatus() -> PermissionStatusV1 { lock.withLock { camera } }

    @discardableResult
    public func requestAccessibilityPrompt() -> Bool {
        lock.withLock {
            accessibilityPromptCount += 1
            if promptGrantsImmediately {
                accessibilityTrusted = true
                postEventTrusted = true
            }
            return accessibilityTrusted && postEventTrusted
        }
    }

    @discardableResult
    public func requestScreenRecordingPrompt() -> Bool {
        lock.withLock {
            screenRecordingPromptCount += 1
            if promptGrantsImmediately {
                screenRecordingTrusted = true
            }
            return screenRecordingTrusted
        }
    }

    public func requestMicrophone(completion: @escaping @Sendable (PermissionStatusV1) -> Void) {
        let immediate: PermissionStatusV1? = lock.withLock {
            microphonePromptCount += 1
            if promptGrantsImmediately {
                microphone = .granted
            }
            if holdMediaPrompts {
                pendingMicrophone = completion
                return nil
            }
            return microphone
        }
        if let immediate {
            completion(immediate)
        }
    }

    public func completeMicrophonePrompt(_ status: PermissionStatusV1) {
        let cb = lock.withLock { () -> (@Sendable (PermissionStatusV1) -> Void)? in
            microphone = status
            let current = pendingMicrophone
            pendingMicrophone = nil
            return current
        }
        cb?(status)
    }

    public func requestSpeech(completion: @escaping @Sendable (PermissionStatusV1) -> Void) {
        let immediate: PermissionStatusV1? = lock.withLock {
            speechPromptCount += 1
            if promptGrantsImmediately {
                speech = .granted
            }
            if holdMediaPrompts {
                pendingSpeech = completion
                return nil
            }
            return speech
        }
        if let immediate {
            completion(immediate)
        }
    }

    public func completeSpeechPrompt(_ status: PermissionStatusV1) {
        let cb = lock.withLock { () -> (@Sendable (PermissionStatusV1) -> Void)? in
            speech = status
            let current = pendingSpeech
            pendingSpeech = nil
            return current
        }
        cb?(status)
    }

    public func requestCamera(completion: @escaping @Sendable (PermissionStatusV1) -> Void) {
        let immediate: PermissionStatusV1? = lock.withLock {
            cameraPromptCount += 1
            if promptGrantsImmediately {
                camera = .granted
            }
            if holdMediaPrompts {
                pendingCamera = completion
                return nil
            }
            return camera
        }
        if let immediate {
            completion(immediate)
        }
    }

    public func completeCameraPrompt(_ status: PermissionStatusV1) {
        let cb = lock.withLock { () -> (@Sendable (PermissionStatusV1) -> Void)? in
            camera = status
            let current = pendingCamera
            pendingCamera = nil
            return current
        }
        cb?(status)
    }

    @discardableResult
    public func openAccessibilitySettings() -> Bool {
        lock.withLock {
            openAccessibilitySettingsCount += 1
            openedSettingsURLs.append("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
            return true
        }
    }

    @discardableResult
    public func openScreenRecordingSettings() -> Bool {
        lock.withLock {
            openScreenRecordingSettingsCount += 1
            openedSettingsURLs.append("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
            return true
        }
    }

    @discardableResult
    public func openSettings(url: String) -> Bool {
        lock.withLock {
            openedSettingsURLs.append(url)
            return true
        }
    }

    public func activateAppForPrompt() {}
}

/// Shared TCC coordinator: compound probes, atomic prompt latch, debounce, watch TTL,
/// `requires_restart` latch, and reconnect-safe `auth.perm_report` preparation.
public final class TccPermissionCoordinator: @unchecked Sendable {
    public static let defaultWatchTTLMs: UInt64 = 120_000
    public static let defaultActionPromptDebounceMs: UInt64 = 5_000

    public struct Descriptor: Sendable, Equatable {
        public let id: String
        public let label: String
        public let required: Bool
        public let settingsUrl: String
        public let affects: [String]
        public let requiresPostEvent: Bool
        public let restartIfDeniedAfterRequest: Bool

        public init(
            id: String,
            label: String,
            required: Bool,
            settingsUrl: String,
            affects: [String],
            requiresPostEvent: Bool = false,
            restartIfDeniedAfterRequest: Bool = false
        ) {
            self.id = id
            self.label = label
            self.required = required
            self.settingsUrl = settingsUrl
            self.affects = affects
            self.requiresPostEvent = requiresPostEvent
            self.restartIfDeniedAfterRequest = restartIfDeniedAfterRequest
        }
    }

    public struct RequestResult: Sendable, Equatable {
        public let permission: String
        public let status: PermissionStatusV1
        public let actionTaken: String
        public let watching: Bool
        public let requiresRestart: Bool
        public let settingsUrl: String
    }

    private let lock = NSLock()
    private let adapter: any TccOsAdapter
    private let descriptors: [Descriptor]
    private let serviceId: String
    public let guiCapable: Bool
    private let watchTTLMs: UInt64
    private let actionPromptDebounceMs: UInt64
    private let bundleId: String
    private let reportLatch = AuthPermReportLatch()

    private var prompted: Set<String> = []
    private var watchingUntilMs: [String: UInt64] = [:]
    private var lastActionPromptAtMs: [String: UInt64] = [:]
    private var restartLatched: Set<String> = []
    private var snapshotRevision: UInt64 = 0
    private var lastNotified: PermissionsSnapshotV1?
    private var lastNotifiedRevision: UInt64 = 0

    public init(
        adapter: any TccOsAdapter,
        descriptors: [Descriptor],
        serviceId: String,
        bundleId: String,
        guiCapable: Bool,
        watchTTLMs: UInt64 = TccPermissionCoordinator.defaultWatchTTLMs,
        actionPromptDebounceMs: UInt64 = TccPermissionCoordinator.defaultActionPromptDebounceMs
    ) {
        self.adapter = adapter
        self.descriptors = descriptors
        self.serviceId = serviceId
        self.bundleId = bundleId
        self.guiCapable = guiCapable
        self.watchTTLMs = watchTTLMs
        self.actionPromptDebounceMs = actionPromptDebounceMs
    }

    /// Compound Accessibility is granted only when every declared probe is trusted.
    public func isGranted(_ permissionId: String) -> Bool {
        status(for: permissionId) == .granted
    }

    public func currentSnapshot(nowMs: UInt64, nowUnixMs: UInt64) -> PermissionsSnapshotV1 {
        let items: [PermissionItemV1] = descriptors.map { desc in
            let granted = probeGranted(desc)
            let watching: Bool
            let canPrompt: Bool
            let restart: Bool
            lock.lock()
            if granted {
                watchingUntilMs.removeValue(forKey: desc.id)
                prompted.remove(desc.id)
                restartLatched.remove(desc.id)
            }
            watching = isWatchingLocked(desc.id, nowMs: nowMs)
            canPrompt = guiCapable && !granted && !prompted.contains(desc.id)
            restart = restartLatched.contains(desc.id)
            lock.unlock()
            return PermissionItemV1(
                id: desc.id,
                label: desc.label,
                required: desc.required,
                status: granted ? .granted : (desc.required ? .denied : .notDetermined),
                canPrompt: canPrompt,
                settingsUrl: desc.settingsUrl,
                requiresRestart: restart,
                watching: watching && !granted,
                affects: desc.affects,
                checkedAtUnixMs: nowUnixMs
            )
        }
        return PermissionsSnapshotV1(serviceId: serviceId, guiCapable: guiCapable, items: items)
    }

    /// Concurrent callers share one lock so the OS prompt fires at most once.
    public func requestPermission(
        _ permissionId: String,
        mode: String,
        nowMs: UInt64,
        nowUnixMs: UInt64
    ) -> RequestResult {
        guard let desc = descriptors.first(where: { $0.id == permissionId }) else {
            return RequestResult(
                permission: permissionId,
                status: .denied,
                actionTaken: "unknown_permission",
                watching: false,
                requiresRestart: false,
                settingsUrl: ""
            )
        }

        if mode == "recheck" {
            let snap = currentSnapshot(nowMs: nowMs, nowUnixMs: nowUnixMs)
            return result(desc: desc, status: snap.item(id: desc.id)?.status ?? .denied, action: "rechecked", snap: snap)
        }

        if isGranted(permissionId) {
            lock.lock()
            watchingUntilMs.removeValue(forKey: permissionId)
            prompted.remove(permissionId)
            restartLatched.remove(permissionId)
            lock.unlock()
            let snap = currentSnapshot(nowMs: nowMs, nowUnixMs: nowUnixMs)
            return result(desc: desc, status: .granted, action: "already_granted", snap: snap)
        }

        setWatching(permissionId, nowMs: nowMs)

        let action: String
        if !guiCapable {
            action = "settings_url_returned"
        } else if mode == "open_settings" {
            action = openSettings(desc) ? "opened_settings" : "settings_url_returned"
        } else {
            let shouldPrompt: Bool = lock.withLock {
                if mode == "auto", prompted.contains(permissionId) {
                    return false
                }
                prompted.insert(permissionId)
                return true
            }
            if !shouldPrompt {
                action = openSettings(desc) ? "opened_settings" : "settings_url_returned"
            } else {
                adapter.activateAppForPrompt()
                _ = requestPrompt(desc)
                if isGranted(permissionId) {
                    lock.lock()
                    watchingUntilMs.removeValue(forKey: permissionId)
                    prompted.remove(permissionId)
                    restartLatched.remove(permissionId)
                    lock.unlock()
                    action = "rearmed"
                } else {
                    if desc.restartIfDeniedAfterRequest {
                        lock.lock()
                        restartLatched.insert(permissionId)
                        lock.unlock()
                    }
                    action = "prompted"
                }
            }
        }

        let snap = currentSnapshot(nowMs: nowMs, nowUnixMs: nowUnixMs)
        let status = snap.item(id: desc.id)?.status ?? .denied
        return result(desc: desc, status: status, action: action, snap: snap)
    }

    /// 5 s action-time debounce so rapid calls never double-prompt.
    public func handleActionTimeMissingPermission(
        _ permissionId: String,
        nowMs: UInt64,
        nowUnixMs: UInt64
    ) -> RequestResult? {
        let allowed: Bool = lock.withLock {
            if let last = lastActionPromptAtMs[permissionId], nowMs &- last < actionPromptDebounceMs {
                return false
            }
            lastActionPromptAtMs[permissionId] = nowMs
            return true
        }
        guard allowed else { return nil }
        return requestPermission(permissionId, mode: "auto", nowMs: nowMs, nowUnixMs: nowUnixMs)
    }

    /// Publishes only newer revisions so concurrent refreshes cannot deliver a stale snapshot.
    @discardableResult
    public func refreshAndNotifyIfChanged(
        nowMs: UInt64,
        nowUnixMs: UInt64,
        force: Bool = false,
        notify: (PermissionsSnapshotV1) -> Void
    ) -> PermissionsSnapshotV1 {
        let snapshot = currentSnapshot(nowMs: nowMs, nowUnixMs: nowUnixMs)
        let revision: UInt64 = lock.withLock {
            snapshotRevision &+= 1
            return snapshotRevision
        }
        let shouldNotify: Bool = lock.withLock {
            let changed = force || lastNotified.map { !$0.isEquivalentIgnoringTimestamps(to: snapshot) } ?? true
            if changed, revision >= lastNotifiedRevision {
                lastNotified = snapshot
                lastNotifiedRevision = revision
                return true
            }
            return false
        }
        if shouldNotify {
            notify(snapshot)
        }
        return snapshot
    }

    /// Prepares a reconnect-safe `auth.perm_report` payload; caller commits after a successful send.
    public func prepareAuthPermReport(
        snapshot: PermissionsSnapshotV1,
        permissionId: (PermissionItemV1) -> String? = { $0.id }
    ) -> AuthPermReportLatch.PreparedReport? {
        reportLatch.prepareIfChanged(bundleId: bundleId, snapshot: snapshot, permissionId: permissionId)
    }

    public func markAuthPermReported(_ token: AuthPermReportLatch.Token) -> Bool {
        reportLatch.markReported(token)
    }

    /// Clears the report latch so reconnect replays `auth.perm_report`.
    public func resetAuthPermReportLatch() {
        reportLatch.reset()
    }

    public var activeWatchCount: Int {
        lock.withLock { watchingUntilMs.count }
    }

    private func status(for permissionId: String) -> PermissionStatusV1 {
        guard let desc = descriptors.first(where: { $0.id == permissionId }) else { return .denied }
        if probeGranted(desc) { return .granted }
        return desc.required ? .denied : .notDetermined
    }

    private func probeGranted(_ desc: Descriptor) -> Bool {
        switch desc.id {
        case "accessibility":
            let ax = adapter.isAccessibilityTrusted()
            if desc.requiresPostEvent {
                return ax && adapter.isPostEventAccessTrusted()
            }
            return ax
        case "screen_recording":
            return adapter.isScreenRecordingTrusted()
        case "input_monitoring":
            return adapter.isInputMonitoringTrusted()
        case "microphone":
            return adapter.microphoneStatus() == .granted
        case "speech", "speech_recognition":
            return adapter.speechStatus() == .granted
        case "camera":
            return adapter.cameraStatus() == .granted
        default:
            return false
        }
    }

    private func requestPrompt(_ desc: Descriptor) -> Bool {
        switch desc.id {
        case "accessibility": return adapter.requestAccessibilityPrompt()
        case "screen_recording": return adapter.requestScreenRecordingPrompt()
        default: return false
        }
    }

    private func openSettings(_ desc: Descriptor) -> Bool {
        switch desc.id {
        case "accessibility": return adapter.openAccessibilitySettings()
        case "screen_recording": return adapter.openScreenRecordingSettings()
        default: return adapter.openSettings(url: desc.settingsUrl)
        }
    }

    private func setWatching(_ permissionId: String, nowMs: UInt64) {
        lock.lock()
        let (until, overflow) = nowMs.addingReportingOverflow(watchTTLMs)
        watchingUntilMs[permissionId] = overflow ? UInt64.max : until
        lock.unlock()
    }

    private func isWatchingLocked(_ permissionId: String, nowMs: UInt64) -> Bool {
        guard let until = watchingUntilMs[permissionId] else { return false }
        if nowMs >= until {
            watchingUntilMs.removeValue(forKey: permissionId)
            return false
        }
        return true
    }

    private func result(
        desc: Descriptor,
        status: PermissionStatusV1,
        action: String,
        snap: PermissionsSnapshotV1
    ) -> RequestResult {
        RequestResult(
            permission: desc.id,
            status: status,
            actionTaken: action,
            watching: snap.item(id: desc.id)?.watching ?? false,
            requiresRestart: snap.item(id: desc.id)?.requiresRestart ?? false,
            settingsUrl: desc.settingsUrl
        )
    }
}

private func mapAVStatus(_ status: AVAuthorizationStatus) -> PermissionStatusV1 {
    switch status {
    case .authorized: return .granted
    case .notDetermined: return .notDetermined
    case .denied: return .denied
    case .restricted: return .restricted
    @unknown default: return .restricted
    }
}

private func mapSpeechStatus(_ status: SFSpeechRecognizerAuthorizationStatus) -> PermissionStatusV1 {
    switch status {
    case .authorized: return .granted
    case .notDetermined: return .notDetermined
    case .denied: return .denied
    case .restricted: return .restricted
    @unknown default: return .restricted
    }
}

private func openTccSettingsURL(_ raw: String) -> Bool {
    guard URL(string: raw) != nil else { return false }
    let process = Process()
    process.executableURL = URL(fileURLWithPath: "/usr/bin/open")
    process.arguments = [raw]
    do {
        try process.run()
        process.waitUntilExit()
        return process.terminationStatus == 0
    } catch {
        return false
    }
}
