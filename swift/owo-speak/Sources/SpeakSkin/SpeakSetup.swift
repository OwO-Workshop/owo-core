import AppKit
import ApplicationServices
@preconcurrency import AVFoundation
import CoreGraphics
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
@preconcurrency import Speech

public enum SpeakSetupTarget: String, Sendable, CaseIterable {
    case microphone, speech, accessibility, camera
    case cameraExtension = "camera_extension"

    public var label: String {
        switch self {
        case .microphone: return "Microphone"
        case .speech: return "Speech Recognition"
        case .accessibility: return "Accessibility"
        case .camera: return "Camera"
        case .cameraExtension: return "Virtual Camera Extension"
        }
    }

    public var isRequired: Bool {
        switch self {
        case .microphone, .speech: return true
        case .accessibility, .camera, .cameraExtension: return false
        }
    }

    public var settingsURL: String {
        switch self {
        case .microphone:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        case .speech:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_SpeechRecognition"
        case .accessibility:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        case .camera:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_Camera"
        case .cameraExtension:
            return "x-apple.systempreferences:com.apple.LoginItems-Settings.extension"
        }
    }

    public var affects: [String] {
        switch self {
        case .microphone, .speech:
            return ["speak.dictation", "speak.meeting"]
        case .accessibility:
            return ["speak.hotkeys", "speak.auto_paste"]
        case .camera, .cameraExtension:
            return ["speak.camera_overlay"]
        }
    }

    /// Canonical `owo-authd` `PERMISSION_CATALOG` slug, or `nil` for non-TCC targets.
    public var authdPermissionID: String? {
        switch self {
        case .microphone: return "microphone"
        case .speech: return "speech_recognition"
        case .accessibility: return "accessibility"
        case .camera: return "camera"
        case .cameraExtension: return nil
        }
    }
}

public enum SpeakPermissionMode: String, Sendable, CaseIterable {
    case auto
    case prompt
    case openSettings = "open_settings"
    case recheck
}

public typealias SpeakPermission = PermissionStatusV1

public extension SpeakPermission {
    var actionTitle: String? {
        switch self {
        case .notDetermined: return "Allow"
        case .denied: return "Settings"
        case .granted, .restricted: return nil
        }
    }
}

extension SpeakPermission {
    var label: String {
        switch self {
        case .notDetermined: return "Not requested"
        case .denied: return "Off"
        case .restricted: return "Restricted"
        case .granted: return "Allowed"
        }
    }
}

public struct SpeakPermissionsSnapshot: Sendable, Hashable {
    public static let canonicalBundleId = "dev.owo-workshop.owo-speak"

    public let microphone, speech, accessibility, camera: SpeakPermission
    public var micGranted: Bool { microphone == .granted }
    public var speechGranted: Bool { speech == .granted }
    public var accessibilityTrusted: Bool { accessibility == .granted }
    public var cameraGranted: Bool { camera == .granted }

    public init(microphone: SpeakPermission, speech: SpeakPermission, accessibility: SpeakPermission, camera: SpeakPermission) {
        self.microphone = microphone
        self.speech = speech
        self.accessibility = accessibility
        self.camera = camera
    }

    public init(micGranted: Bool, speechGranted: Bool, accessibilityTrusted: Bool, cameraGranted: Bool = false) {
        self.init(microphone: micGranted ? .granted : .denied, speech: speechGranted ? .granted : .denied,
                  accessibility: accessibilityTrusted ? .granted : .denied, camera: cameraGranted ? .granted : .denied)
    }

    public static func current() -> Self {
        func media(_ type: AVMediaType) -> SpeakPermission {
            switch AVCaptureDevice.authorizationStatus(for: type) {
            case .authorized: return .granted
            case .notDetermined: return .notDetermined
            case .denied: return .denied
            case .restricted: return .restricted
            @unknown default: return .restricted
            }
        }
        let speech: SpeakPermission
        switch SFSpeechRecognizer.authorizationStatus() {
        case .authorized: speech = .granted
        case .notDetermined: speech = .notDetermined
        case .denied: speech = .denied
        case .restricted: speech = .restricted
        @unknown default: speech = .restricted
        }
        return Self(microphone: media(.audio), speech: speech,
                    accessibility: (AXIsProcessTrusted() && CGPreflightPostEventAccess()) ? .granted : .denied, camera: media(.video))
    }
}

/// Injectable macOS TCC permission seam so tests stay 100% headless with zero real OS popups.
public protocol SpeakPermissionBackend: Sendable {
    func snapshot() -> SpeakPermissionsSnapshot
    func requestMicrophone(completion: @escaping @Sendable (SpeakPermission) -> Void)
    func requestSpeech(completion: @escaping @Sendable (SpeakPermission) -> Void)
    func requestCamera(completion: @escaping @Sendable (SpeakPermission) -> Void)
    @discardableResult
    func requestAccessibility(prompt: Bool) -> SpeakPermission
    func openSettings(url: String)
    func activateAppForPrompt()
}

/// Live macOS permission backend (instantiated strictly in `--window` mode, never in tests or `--headless`).
public final class LiveMacOSPermissionBackend: SpeakPermissionBackend, @unchecked Sendable {
    private let onWarning: (@Sendable (String) -> Void)?

    public init(onWarning: (@Sendable (String) -> Void)? = nil) {
        self.onWarning = onWarning
    }

    public func snapshot() -> SpeakPermissionsSnapshot {
        SpeakPermissionsSnapshot.current()
    }

    public func activateAppForPrompt() {
        if Thread.isMainThread {
            MainActor.assumeIsolated {
                NSApp.activate(ignoringOtherApps: true)
            }
        } else {
            DispatchQueue.main.sync {
                MainActor.assumeIsolated {
                    NSApp.activate(ignoringOtherApps: true)
                }
            }
        }
    }

    public func requestMicrophone(completion: @escaping @Sendable (SpeakPermission) -> Void) {
        AVCaptureDevice.requestAccess(for: .audio) { granted in
            completion(granted ? .granted : SpeakPermissionsSnapshot.current().microphone)
        }
    }

    public func requestSpeech(completion: @escaping @Sendable (SpeakPermission) -> Void) {
        SFSpeechRecognizer.requestAuthorization { status in
            let mapped: SpeakPermission
            switch status {
            case .authorized: mapped = .granted
            case .notDetermined: mapped = .notDetermined
            case .denied: mapped = .denied
            case .restricted: mapped = .restricted
            @unknown default: mapped = .restricted
            }
            completion(mapped)
        }
    }

    public func requestCamera(completion: @escaping @Sendable (SpeakPermission) -> Void) {
        AVCaptureDevice.requestAccess(for: .video) { granted in
            completion(granted ? .granted : SpeakPermissionsSnapshot.current().camera)
        }
    }

    @discardableResult
    public func requestAccessibility(prompt: Bool) -> SpeakPermission {
        let options = ["AXTrustedCheckOptionPrompt": prompt] as CFDictionary
        _ = AXIsProcessTrustedWithOptions(options)
        return (AXIsProcessTrusted() && CGPreflightPostEventAccess()) ? .granted : .denied
    }

    public func openSettings(url rawURL: String) {
        let warn = onWarning
        DispatchQueue.main.async {
            MainActor.assumeIsolated {
                guard let url = URL(string: rawURL), NSWorkspace.shared.open(url) else {
                    warn?("Warning: could not open System Settings URL '\(rawURL)'")
                    return
                }
            }
        }
    }
}

public struct SpeakSetupStatus: Sendable {
    public let permissions: SpeakPermissionsSnapshot
    public let extensionStatus: CameraExtensionStatus
    public let devicePresent, capturing: Bool
    public let subscribers: Int

    public init(permissions: SpeakPermissionsSnapshot, extensionStatus: CameraExtensionStatus,
                devicePresent: Bool = false, capturing: Bool = false, subscribers: Int = 0) {
        self.permissions = permissions
        self.extensionStatus = extensionStatus
        self.devicePresent = devicePresent
        self.capturing = capturing
        self.subscribers = subscribers
    }

    public var cameraReady: Bool { extensionStatus == .active && devicePresent && permissions.cameraGranted }

    public var allRequiredPermissionsGranted: Bool {
        permissions.micGranted && permissions.speechGranted
    }

    func canRequest(_ target: SpeakSetupTarget) -> Bool {
        switch target {
        case .cameraExtension:
            return permissions.cameraGranted && CameraExtensionActivationGuard.canActivate(extensionStatus)
        case .camera: return permissions.camera.actionTitle != nil
        case .speech: return permissions.speech.actionTitle != nil
        case .microphone: return permissions.microphone.actionTitle != nil
        case .accessibility: return permissions.accessibility.actionTitle != nil
        }
    }

    public func permissionStatus(for target: SpeakSetupTarget) -> SpeakPermission {
        switch target {
        case .microphone: return permissions.microphone
        case .speech: return permissions.speech
        case .accessibility: return permissions.accessibility
        case .camera: return permissions.camera
        case .cameraExtension:
            switch extensionStatus {
            case .active: return .granted
            case .notInstalled, .activating: return .notDetermined
            case .needsApproval, .activationFailed, .restartRequired: return .denied
            case .unsupportedLocation, .devBuildNoExtension: return .restricted
            }
        }
    }

    public func canPrompt(_ target: SpeakSetupTarget) -> Bool {
        switch target {
        case .microphone: return permissions.microphone == .notDetermined
        case .speech: return permissions.speech == .notDetermined
        case .camera: return permissions.camera == .notDetermined
        case .accessibility: return !permissions.accessibilityTrusted
        case .cameraExtension:
            return permissions.cameraGranted && CameraExtensionActivationGuard.canActivate(extensionStatus)
                && extensionStatus != .needsApproval
        }
    }

    public func requiresRestart(_ target: SpeakSetupTarget) -> Bool {
        target == .cameraExtension && extensionStatus == .restartRequired
    }

    /// Builds the typed `OwoKit.PermissionsSnapshotV1` (`schema_version: 1`) matching the
    /// `owo-core`/`owo-hw-broker`/`owo-macros` `⌘M` System Health & Permissions contract.
    public func permissionsSnapshotV1(
        guiCapable: Bool = true,
        watchingTargets: Set<SpeakSetupTarget> = [],
        checkedAtUnixMs: UInt64 = SpeakWallClock.nowUnixMs()
    ) -> PermissionsSnapshotV1 {
        let items: [PermissionItemV1] = SpeakSetupTarget.allCases.map { target in
            PermissionItemV1(
                id: target.rawValue,
                label: target.label,
                required: target.isRequired,
                status: permissionStatus(for: target),
                canPrompt: canPrompt(target),
                settingsUrl: target.settingsURL,
                requiresRestart: requiresRestart(target),
                watching: watchingTargets.contains(target),
                affects: target.affects,
                checkedAtUnixMs: checkedAtUnixMs,
                extensionStatus: target == .cameraExtension ? extensionStatus.rawValue : nil
            )
        }
        return PermissionsSnapshotV1(
            serviceId: OwoCtlConstants.speakServiceID,
            guiCapable: guiCapable,
            items: items
        )
    }

    var payload: [String: JSONValue] {
        [
            "extension_status": .string(extensionStatus.rawValue),
            "device_present": .bool(devicePresent),
            "camera_ready": .bool(cameraReady),
            "capturing": .bool(capturing),
            "subscribers": .int(Int64(subscribers)),
            "permissions": .object([
                "camera": .string(permissions.camera.rawValue),
                "microphone": .string(permissions.microphone.rawValue),
                "speech": .string(permissions.speech.rawValue),
                "accessibility": .string(permissions.accessibility.rawValue),
            ]),
            "available_requests": .array(SpeakSetupTarget.allCases.filter(canRequest).map { .string($0.rawValue) }),
        ]
    }
}

/// Only the window owner installs a coordinator. Readiness reads never prompt the user.
public final class SpeakSetupCoordinator: @unchecked Sendable {
    public typealias Perform = @Sendable (SpeakSetupTarget, @escaping @Sendable () -> Void) -> Void
    public typealias PerformMode = @Sendable (SpeakSetupTarget, SpeakPermissionMode, @escaping @Sendable () -> Void) -> Void

    private let lock = NSLock()
    private var pending: SpeakSetupTarget?
    let status: @Sendable () -> SpeakSetupStatus
    private let performWithMode: PerformMode
    private var _onStatusChanged: (@Sendable () -> Void)?

    public var onStatusChanged: (@Sendable () -> Void)? {
        get { lock.withLock { _onStatusChanged } }
        set { lock.withLock { _onStatusChanged = newValue } }
    }

    public init(status: @escaping @Sendable () -> SpeakSetupStatus, perform: @escaping Perform) {
        self.status = status
        self.performWithMode = { target, _, completion in
            perform(target, completion)
        }
    }

    public init(status: @escaping @Sendable () -> SpeakSetupStatus, performWithMode: @escaping PerformMode) {
        self.status = status
        self.performWithMode = performWithMode
    }

    public var pendingTarget: SpeakSetupTarget? {
        lock.withLock { pending }
    }

    var payload: [String: JSONValue] {
        var result = status().payload
        if let pending = lock.withLock({ pending }) {
            result["pending"] = .string(pending.rawValue)
            result["available_requests"] = .array([])
        }
        return result
    }

    public func currentStatus() -> SpeakSetupStatus {
        status()
    }

    func request(_ target: SpeakSetupTarget) throws {
        try lock.withLock {
            guard pending == nil, status().canRequest(target) else {
                throw OwoCtlError.invalidParams("Setup action unavailable. Check speak.camera_status for available requests.")
            }
            pending = target
        }
        performWithMode(target, .auto) { [weak self] in
            guard let self else { return }
            let cb = self.lock.withLock { () -> (@Sendable () -> Void)? in
                self.pending = nil
                return self._onStatusChanged
            }
            cb?()
        }
    }

    /// Unified Tier 5 `speak.request_permission` entry point supporting `auto`, `prompt`, `open_settings`, and `recheck`.
    public func requestPermission(
        _ target: SpeakSetupTarget,
        mode: SpeakPermissionMode = .auto
    ) throws -> [String: JSONValue] {
        let current = status()
        let permStatus = current.permissionStatus(for: target)

        if mode == .recheck {
            let cb = lock.withLock { _onStatusChanged }
            cb?()
            let updated = status()
            return [
                "permission": .string(target.rawValue),
                "status": .string(updated.permissionStatus(for: target).rawValue),
                "action_taken": .string("rechecked"),
                "watching": .bool(lock.withLock { pending == target } || target == .accessibility),
                "requires_restart": .bool(updated.requiresRestart(target)),
                "settings_url": .string(target.settingsURL),
            ]
        }

        if permStatus == .granted && mode != .openSettings {
            return [
                "permission": .string(target.rawValue),
                "status": .string(permStatus.rawValue),
                "action_taken": .string("already_granted"),
                "watching": .bool(false),
                "requires_restart": .bool(current.requiresRestart(target)),
                "settings_url": .string(target.settingsURL),
            ]
        }

        let actionTaken: String
        let effectiveMode: SpeakPermissionMode
        switch mode {
        case .openSettings:
            effectiveMode = .openSettings
            actionTaken = "opened_settings"
        case .prompt:
            guard current.canPrompt(target) else {
                let canOpenSettings = target == .cameraExtension
                    ? current.extensionStatus == .needsApproval
                    : permStatus == .denied
                effectiveMode = canOpenSettings ? .openSettings : .recheck
                actionTaken = canOpenSettings ? "opened_settings" : "unavailable"
                break
            }
            effectiveMode = .prompt
            actionTaken = target == .cameraExtension ? "activated" : "prompted"
        case .auto:
            if target == .cameraExtension {
                if current.extensionStatus == .needsApproval {
                    effectiveMode = .openSettings
                    actionTaken = "opened_settings"
                } else if current.canRequest(.cameraExtension) {
                    effectiveMode = .prompt
                    actionTaken = "activated"
                } else {
                    effectiveMode = .recheck
                    actionTaken = "unavailable"
                }
            } else if current.canPrompt(target) {
                effectiveMode = .prompt
                actionTaken = "prompted"
            } else if permStatus == .denied {
                effectiveMode = .openSettings
                actionTaken = "opened_settings"
            } else {
                effectiveMode = .recheck
                actionTaken = "unavailable"
            }
        case .recheck:
            effectiveMode = .recheck
            actionTaken = "rechecked"
        }

        if actionTaken == "unavailable" {
            return [
                "permission": .string(target.rawValue),
                "status": .string(permStatus.rawValue),
                "action_taken": .string("unavailable"),
                "watching": .bool(false),
                "requires_restart": .bool(current.requiresRestart(target)),
                "settings_url": .string(target.settingsURL),
            ]
        }

        try lock.withLock {
            guard pending == nil else {
                throw OwoCtlError.invalidParams("Another permission request is already in flight.")
            }
            pending = target
        }

        performWithMode(target, effectiveMode) { [weak self] in
            guard let self else { return }
            let cb = self.lock.withLock { () -> (@Sendable () -> Void)? in
                self.pending = nil
                return self._onStatusChanged
            }
            cb?()
        }

        let after = status()
        return [
            "permission": .string(target.rawValue),
            "status": .string(after.permissionStatus(for: target).rawValue),
            "action_taken": .string(actionTaken),
            "watching": .bool(lock.withLock { pending == target } || target == .accessibility),
            "requires_restart": .bool(after.requiresRestart(target)),
            "settings_url": .string(target.settingsURL),
        ]
    }
}

/// Deferred user dictation/meeting action stored while awaiting macOS Microphone + Speech permission grants.
public enum PendingUserAction: Sendable, Equatable {
    case startDictation(activeTarget: String?, language: String)
    case toggleDictation(activeTarget: String?, language: String)
    case startMeeting(title: String, language: String)
}

/// Structured fail-closed error returned when an `owod` RPC lacks required macOS TCC permissions.
public struct SpeakPermissionDeniedError: Error, Sendable, Equatable, CustomStringConvertible {
    public let action: String
    public let missingPermissions: [SpeakSetupTarget]
    public let statuses: [SpeakSetupTarget: SpeakPermission]

    public init(
        action: String,
        missingPermissions: [SpeakSetupTarget],
        statuses: [SpeakSetupTarget: SpeakPermission]
    ) {
        self.action = action
        self.missingPermissions = missingPermissions
        self.statuses = statuses
    }

    internal var settingsURLs: [String] {
        missingPermissions.map(\.settingsURL)
    }

    internal var remediation: String {
        let names = missingPermissions.map(\.label).joined(separator: ", ")
        return "Allow \(names) via speak.request_permission or macOS System Settings -> Privacy & Security."
    }

    public var description: String {
        let details = missingPermissions.map { target -> String in
            let st = statuses[target]?.rawValue ?? SpeakPermission.denied.rawValue
            return "\(target.label) (\(st))"
        }.joined(separator: ", ")
        return "PERMISSION_DENIED: \(details) required for \(action). \(remediation)"
    }

    public var errorObject: ErrorObject {
        var permMap: [String: JSONValue] = [:]
        for target in missingPermissions {
            permMap[target.rawValue] = .string((statuses[target] ?? .denied).rawValue)
        }
        let message = description.utf8.count <= 1024 ? description : String(description.prefix(1000))
        return ErrorObject(
            code: .forbidden,
            message: message,
            retryable: false,
            data: [
                "action": .string(action),
                "error_code": .string(SpeakErrorCode.permissionDenied.rawValue),
                "missing_permissions": .array(missingPermissions.map { .string($0.rawValue) }),
                "permissions": .object(permMap),
                "settings_urls": .array(settingsURLs.map(JSONValue.string)),
                "remediation": .string(remediation),
            ]
        )
    }
}

/// Action-time TCC pre-flight guard with 60s `PendingUserAction` auto-resume TTL,
/// non-prompting `owod` RPC pre-flight checks, Camera overlay/CMIO subscriber prompt guard,
/// and Auto-Paste Accessibility prompt helper.
public final class SpeakActionPermissionGuard: @unchecked Sendable {
    public static let defaultResumeTTLMs: UInt64 = 60_000

    private struct PendingEntry {
        let action: PendingUserAction
        let expiresAtMs: UInt64
    }

    private let lock = NSLock()
    private let backend: any SpeakPermissionBackend
    private let clock: any SpeakClock
    private let resumeTTLMs: UInt64
    private let onOpenSettingsTab: @Sendable () -> Void
    private let onExecuteAction: @Sendable (PendingUserAction) -> Void
    private let onPermissionError: @Sendable (String) -> Void
    private let onPermissionsChanged: @Sendable () -> Void

    private var pendingEntry: PendingEntry?
    private var audioPromptInFlight = false
    private var cameraPromptInFlight = false
    private var promptedAutoPasteAccessibility = false
    private var promptedCameraSubscriberDenied = false

    public init(
        backend: any SpeakPermissionBackend,
        clock: any SpeakClock = SystemUptimeClock(),
        resumeTTLMs: UInt64 = SpeakActionPermissionGuard.defaultResumeTTLMs,
        onOpenSettingsTab: @escaping @Sendable () -> Void = {},
        onExecuteAction: @escaping @Sendable (PendingUserAction) -> Void,
        onPermissionError: @escaping @Sendable (String) -> Void = { _ in },
        onPermissionsChanged: @escaping @Sendable () -> Void = {}
    ) {
        self.backend = backend
        self.clock = clock
        self.resumeTTLMs = resumeTTLMs
        self.onOpenSettingsTab = onOpenSettingsTab
        self.onExecuteAction = onExecuteAction
        self.onPermissionError = onPermissionError
        self.onPermissionsChanged = onPermissionsChanged
    }

    public var pendingAction: PendingUserAction? {
        lock.withLock {
            guard let entry = pendingEntry else { return nil }
            if clock.nowMs() > entry.expiresAtMs {
                pendingEntry = nil
                return nil
            }
            return entry.action
        }
    }

    /// Non-prompting pre-flight for `owod` audio RPCs (`speak.dictation_start`, `speak.dictation_toggle` when idle,
    /// `speak.meeting_start`). Never activates the app, triggers OS TCC dialogs, opens System Settings, or queues UI auto-resume.
    public func preflightAudioForRPC(action: String) throws {
        let snap = backend.snapshot()
        var missing: [SpeakSetupTarget] = []
        var statuses: [SpeakSetupTarget: SpeakPermission] = [:]
        if !snap.micGranted {
            missing.append(.microphone)
            statuses[.microphone] = snap.microphone
        }
        if !snap.speechGranted {
            missing.append(.speech)
            statuses[.speech] = snap.speech
        }
        guard missing.isEmpty else {
            onPermissionsChanged()
            throw SpeakPermissionDeniedError(action: action, missingPermissions: missing, statuses: statuses)
        }
    }

    /// Non-prompting pre-flight for `speak.camera_overlay_set(enabled: true)` over `owod`.
    /// Never activates the app, triggers OS TCC dialogs, or opens System Settings.
    public func preflightCameraForRPC(action: String) throws {
        let snap = backend.snapshot()
        guard snap.cameraGranted else {
            onPermissionsChanged()
            throw SpeakPermissionDeniedError(
                action: action,
                missingPermissions: [.camera],
                statuses: [.camera: snap.camera]
            )
        }
    }

    /// Pre-flights BOTH Microphone and Speech Recognition before starting dictation or meeting capture.
    /// - Returns `true` if both are already granted and `action` was dispatched immediately.
    /// - Returns `false` if a permission prompt or System Settings deep-link was triggered (with 60s auto-resume).
    @discardableResult
    public func runOrRequestAudioPermissions(for action: PendingUserAction) -> Bool {
        let snap = backend.snapshot()
        if snap.micGranted && snap.speechGranted {
            lock.withLock { pendingEntry = nil }
            onExecuteAction(action)
            return true
        }

        let now = clock.nowMs()
        let (expiresAt, overflow) = now.addingReportingOverflow(resumeTTLMs)
        let deadline = overflow ? UInt64.max : expiresAt

        enum AudioPreflightDecision {
            case startPrompt
            case alreadyInFlight
            case denied
        }

        let decision: AudioPreflightDecision = lock.withLock {
            pendingEntry = PendingEntry(action: action, expiresAtMs: deadline)
            if audioPromptInFlight {
                return .alreadyInFlight
            }
            if snap.microphone == .notDetermined || snap.speech == .notDetermined {
                audioPromptInFlight = true
                return .startPrompt
            }
            return .denied
        }

        switch decision {
        case .startPrompt:
            runSequentialAudioPrompts(initialSnapshot: snap)
        case .alreadyInFlight:
            break
        case .denied:
            handleAudioDenial(snapshot: snap)
        }
        return false
    }

    /// Re-checks TCC permissions (called on `NSApplication.didBecomeActiveNotification`) and auto-resumes
    /// any non-expired `PendingUserAction` once both Microphone and Speech Recognition are granted.
    @discardableResult
    public func recheckAndResumeIfReady() -> Bool {
        onPermissionsChanged()
        let snap = backend.snapshot()
        guard snap.micGranted && snap.speechGranted else {
            // Expire stale pending action if TTL elapsed.
            lock.withLock {
                if let entry = pendingEntry, clock.nowMs() > entry.expiresAtMs {
                    pendingEntry = nil
                }
            }
            return false
        }
        let actionToResume: PendingUserAction? = lock.withLock {
            guard let entry = pendingEntry else { return nil }
            pendingEntry = nil
            guard clock.nowMs() <= entry.expiresAtMs else { return nil }
            return entry.action
        }
        guard let actionToResume else { return false }
        onExecuteAction(actionToResume)
        return true
    }

    /// Ensures Camera permission when the user enables Camera Overlay or an external CMIO subscriber connects.
    /// - Returns `true` if Camera is already granted.
    @discardableResult
    public func ensureCameraAccessForOverlay(
        isExternalSubscriber: Bool,
        onGranted: (@Sendable () -> Void)? = nil
    ) -> Bool {
        let snap = backend.snapshot()
        if snap.cameraGranted {
            lock.withLock { promptedCameraSubscriberDenied = false }
            onGranted?()
            return true
        }
        if snap.camera == .notDetermined {
            let shouldPrompt: Bool = lock.withLock {
                guard !cameraPromptInFlight else { return false }
                cameraPromptInFlight = true
                return true
            }
            guard shouldPrompt else { return false }
            backend.activateAppForPrompt()
            backend.requestCamera { [weak self] next in
                guard let self else { return }
                self.lock.withLock { self.cameraPromptInFlight = false }
                self.onPermissionsChanged()
                if next == .granted {
                    self.lock.withLock { self.promptedCameraSubscriberDenied = false }
                    onGranted?()
                } else {
                    self.onOpenSettingsTab()
                    if next == .denied {
                        self.backend.openSettings(url: SpeakSetupTarget.camera.settingsURL)
                    }
                }
            }
            return false
        }

        if isExternalSubscriber {
            let alreadyGuided: Bool = lock.withLock {
                if promptedCameraSubscriberDenied { return true }
                promptedCameraSubscriberDenied = true
                return false
            }
            if alreadyGuided { return false }
        }
        onOpenSettingsTab()
        if snap.camera == .denied {
            backend.openSettings(url: SpeakSetupTarget.camera.settingsURL)
        }
        return false
    }

    /// Triggered when Auto-Paste is enabled on a live dictation but Accessibility trust is missing.
    /// Prompts macOS Accessibility once per session so Auto-Paste does not silently downgrade.
    @discardableResult
    public func handleAutoPasteAccessibilityMissing() -> Bool {
        let snap = backend.snapshot()
        if snap.accessibilityTrusted { return true }
        let shouldPrompt: Bool = lock.withLock {
            guard !promptedAutoPasteAccessibility else { return false }
            promptedAutoPasteAccessibility = true
            return true
        }
        guard shouldPrompt else { return false }
        backend.activateAppForPrompt()
        let next = backend.requestAccessibility(prompt: true)
        onPermissionsChanged()
        if next != .granted {
            onOpenSettingsTab()
        }
        return next == .granted
    }

    private func runSequentialAudioPrompts(initialSnapshot: SpeakPermissionsSnapshot) {
        let finishPrompts: @Sendable () -> Void = { [weak self] in
            guard let self else { return }
            self.lock.withLock { self.audioPromptInFlight = false }
            self.onPermissionsChanged()
            let updated = self.backend.snapshot()
            if updated.micGranted && updated.speechGranted {
                _ = self.recheckAndResumeIfReady()
            } else {
                self.handleAudioDenial(snapshot: updated)
            }
        }

        let promptSpeechIfNeeded: @Sendable () -> Void = { [weak self] in
            guard let self else { return }
            let latest = self.backend.snapshot()
            if latest.speech == .notDetermined {
                self.backend.activateAppForPrompt()
                self.backend.requestSpeech { _ in
                    finishPrompts()
                }
            } else {
                finishPrompts()
            }
        }

        if initialSnapshot.microphone == .notDetermined {
            backend.activateAppForPrompt()
            backend.requestMicrophone { _ in
                promptSpeechIfNeeded()
            }
        } else {
            promptSpeechIfNeeded()
        }
    }

    private func handleAudioDenial(snapshot: SpeakPermissionsSnapshot) {
        let missingMic = !snapshot.micGranted
        let missingSpeech = !snapshot.speechGranted
        let message: String
        if missingMic && missingSpeech {
            message = "Microphone and Speech Recognition permissions required — allow in Settings."
        } else if missingMic {
            message = "Microphone permission required — allow in Settings."
        } else {
            message = "Speech Recognition permission required — allow in Settings."
        }
        onPermissionError(message)
        onOpenSettingsTab()
        if snapshot.microphone == .denied {
            backend.openSettings(url: SpeakSetupTarget.microphone.settingsURL)
        } else if snapshot.speech == .denied {
            backend.openSettings(url: SpeakSetupTarget.speech.settingsURL)
        }
    }
}

/// Pure formatting helper for `owo-speak --doctor` permission & extension diagnostics.
public enum SpeakDoctorReport {
    public static func formatPermissionLines(status: SpeakSetupStatus) -> [String] {
        var lines: [String] = []
        let targets: [(SpeakSetupTarget, String, String)] = [
            (.microphone, "Grant Microphone access in System Settings -> Privacy & Security -> Microphone.", "required for dictation"),
            (.speech, "Grant Speech Recognition access in System Settings -> Privacy & Security -> Speech Recognition.", "required for on-device ASR"),
            (.accessibility, "Grant Accessibility access in System Settings -> Privacy & Security -> Accessibility.", "enables global CGEventTap hotkeys and Auto-Paste"),
            (.camera, "Grant Camera access in System Settings -> Privacy & Security -> Camera.", "optional, required only for Virtual Camera Overlay"),
            (.cameraExtension, "Install full signed OwO Speak.app in /Applications and approve under Login Items & Extensions.", "optional virtual camera system extension"),
        ]
        for (target, fixHint, detail) in targets {
            let perm = status.permissionStatus(for: target)
            if target == .cameraExtension {
                let ext = status.extensionStatus.rawValue
                if status.extensionStatus == .active {
                    lines.append("OK: permission \(target.rawValue)=granted (extension_status=\(ext))")
                } else {
                    lines.append("INFO: permission \(target.rawValue)=\(perm.rawValue) (extension_status=\(ext), \(detail); \(fixHint))")
                }
            } else if perm == .granted {
                lines.append("OK: permission \(target.rawValue)=granted")
            } else if target.isRequired {
                lines.append("WARN: permission \(target.rawValue)=\(perm.rawValue) (\(detail); \(fixHint))")
            } else {
                lines.append("INFO: permission \(target.rawValue)=\(perm.rawValue) (\(detail); \(fixHint))")
            }
        }
        return lines
    }
}
