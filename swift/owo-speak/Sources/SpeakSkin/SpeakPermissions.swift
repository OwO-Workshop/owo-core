import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore

/// Snapshot of the virtual-camera extension and capture pipeline, excluding TCC probes.
public struct CameraExtensionSnapshot: Sendable, Equatable {
    public var extensionStatus: CameraExtensionStatus
    public var devicePresent: Bool
    public var capturing: Bool
    public var subscribers: Int
    public var lastErrorMessage: String?

    public init(
        extensionStatus: CameraExtensionStatus,
        devicePresent: Bool = false,
        capturing: Bool = false,
        subscribers: Int = 0,
        lastErrorMessage: String? = nil
    ) {
        self.extensionStatus = extensionStatus
        self.devicePresent = devicePresent
        self.capturing = capturing
        self.subscribers = subscribers
        self.lastErrorMessage = lastErrorMessage
    }
}

/// Narrow camera-extension seam. TCC prompts and Settings URLs stay on `TccOsAdapter`.
public protocol CameraExtensionPort: Sendable {
    func status() -> CameraExtensionSnapshot
    func activate(completion: @escaping @Sendable () -> Void)
    func recheckCameraAccess()
}

/// Headless / test camera-extension port with no OSSystemExtension calls.
public final class StaticCameraExtensionPort: CameraExtensionPort, @unchecked Sendable {
    private let lock = NSLock()
    private var snapshotValue: CameraExtensionSnapshot
    public private(set) var activateCount = 0
    private var pendingActivate: (@Sendable () -> Void)?
    public var holdActivate = false

    public init(snapshot: CameraExtensionSnapshot = CameraExtensionSnapshot(extensionStatus: .devBuildNoExtension)) {
        self.snapshotValue = snapshot
    }

    public func setSnapshot(_ snapshot: CameraExtensionSnapshot) {
        lock.withLock { snapshotValue = snapshot }
    }

    public func status() -> CameraExtensionSnapshot {
        lock.withLock { snapshotValue }
    }

    public func activate(completion: @escaping @Sendable () -> Void) {
        let held: Bool = lock.withLock {
            activateCount += 1
            if holdActivate {
                pendingActivate = completion
                return true
            }
            return false
        }
        if !held {
            completion()
        }
    }

    public func completeActivate() {
        let cb = lock.withLock { () -> (@Sendable () -> Void)? in
            let current = pendingActivate
            pendingActivate = nil
            return current
        }
        cb?()
    }

    public func recheckCameraAccess() {}
}

/// Single owner of Speak TCC probing, prompt serialization, RPC fail-closed gating,
/// 60 s auto-resume, `StateTable` `"permissions"` projection, and `auth.perm_report`.
public final class SpeakPermissions: @unchecked Sendable {
    public static let defaultResumeTTLMs: UInt64 = 60_000

    private struct PendingEntry {
        let action: PendingUserAction
        let expiresAtMs: UInt64
    }

    private let lock = NSLock()
    private let adapter: any TccOsAdapter
    private let cameraExtension: any CameraExtensionPort
    public let guiCapable: Bool
    private let clock: any SpeakClock
    private let resumeTTLMs: UInt64
    private let coordinator: TccPermissionCoordinator
    private let activateApp: @Sendable () -> Void
    private let onOpenSettingsTab: @Sendable () -> Void
    private let onExecuteAction: @Sendable (PendingUserAction) -> Void
    private let onPermissionError: @Sendable (String) -> Void
    private let onPermissionsChanged: @Sendable () -> Void
    private let publishState: (@Sendable ([String: JSONValue], Bool) throws -> Void)?
    private let authPermReporter: (@Sendable ([String: JSONValue]) throws -> Void)?
    private let authReportQueue: DispatchQueue?
    private let isStandalone: @Sendable () -> Bool
    private let onAuthPermReportError: (@Sendable (any Error) -> Void)?
    private let onStatePublishError: (@Sendable (any Error) -> Void)?

    private var pendingTarget: SpeakSetupTarget?
    private var pendingEntry: PendingEntry?
    private var audioPromptInFlight = false
    private var cameraPromptInFlight = false
    private var promptedAutoPasteAccessibility = false
    private var promptedCameraSubscriberDenied = false
    private var retryDelaysSec: [TimeInterval] = [2.0, 4.0, 8.0]
    private var reportEpoch: UInt64 = 0
    private var reportSequence: UInt64 = 0

    public init(
        adapter: any TccOsAdapter,
        cameraExtension: any CameraExtensionPort,
        guiCapable: Bool,
        clock: any SpeakClock = SystemUptimeClock(),
        resumeTTLMs: UInt64 = SpeakPermissions.defaultResumeTTLMs,
        activateAppForPrompt: @escaping @Sendable () -> Void = {},
        onOpenSettingsTab: @escaping @Sendable () -> Void = {},
        onExecuteAction: @escaping @Sendable (PendingUserAction) -> Void = { _ in },
        onPermissionError: @escaping @Sendable (String) -> Void = { _ in },
        onPermissionsChanged: @escaping @Sendable () -> Void = {},
        publishState: (@Sendable ([String: JSONValue], Bool) throws -> Void)? = nil,
        authPermReporter: (@Sendable ([String: JSONValue]) throws -> Void)? = nil,
        authReportQueue: DispatchQueue? = nil,
        isStandalone: @escaping @Sendable () -> Bool = { true },
        onAuthPermReportError: (@Sendable (any Error) -> Void)? = nil,
        onStatePublishError: (@Sendable (any Error) -> Void)? = nil
    ) {
        self.adapter = adapter
        self.cameraExtension = cameraExtension
        self.guiCapable = guiCapable
        self.clock = clock
        self.resumeTTLMs = resumeTTLMs
        self.activateApp = activateAppForPrompt
        self.onOpenSettingsTab = onOpenSettingsTab
        self.onExecuteAction = onExecuteAction
        self.onPermissionError = onPermissionError
        self.onPermissionsChanged = onPermissionsChanged
        self.publishState = publishState
        self.authPermReporter = authPermReporter
        self.authReportQueue = authReportQueue
        self.isStandalone = isStandalone
        self.onAuthPermReportError = onAuthPermReportError
        self.onStatePublishError = onStatePublishError
        self.coordinator = TccPermissionCoordinator(
            adapter: adapter,
            descriptors: [
                .init(
                    id: "accessibility",
                    label: SpeakSetupTarget.accessibility.label,
                    required: false,
                    settingsUrl: SpeakSetupTarget.accessibility.settingsURL,
                    affects: SpeakSetupTarget.accessibility.affects,
                    requiresPostEvent: true
                ),
            ],
            serviceId: SpeakConstants.serviceID,
            bundleId: SpeakPermissionsSnapshot.canonicalBundleId,
            guiCapable: guiCapable
        )
    }

    public var pendingSetupTarget: SpeakSetupTarget? {
        lock.withLock { pendingTarget }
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

    public var authPermRetryDelaysSec: [TimeInterval] {
        get { lock.withLock { retryDelaysSec } }
        set { lock.withLock { retryDelaysSec = newValue } }
    }

    public func snapshot() -> SpeakSetupStatus {
        let camera = cameraExtension.status()
        return SpeakSetupStatus(
            permissions: SpeakPermissionsSnapshot.from(adapter: adapter),
            extensionStatus: camera.extensionStatus,
            devicePresent: camera.devicePresent,
            capturing: camera.capturing,
            subscribers: camera.subscribers,
            lastErrorMessage: camera.lastErrorMessage
        )
    }

    public func cameraStatusPayload() -> [String: JSONValue] {
        var result = snapshot().payload
        if let pending = pendingSetupTarget {
            result["pending"] = .string(pending.rawValue)
            result["available_requests"] = .array([])
        }
        return result
    }

    public func requestSetup(_ target: SpeakSetupTarget) throws {
        try lock.withLock {
            guard pendingTarget == nil, !audioPromptInFlight, !cameraPromptInFlight, snapshot().canRequest(target) else {
                throw OwoCtlError.invalidParams("Setup action unavailable. Check speak.camera_status for available requests.")
            }
            pendingTarget = target
        }
        perform(target, mode: .auto) { [weak self] in
            self?.finishPending()
        }
    }

    public func requestPermission(
        _ target: SpeakSetupTarget,
        mode: SpeakPermissionMode = .auto
    ) throws -> [String: JSONValue] {
        let current = snapshot()
        let permStatus = current.permissionStatus(for: target)

        if mode == .recheck {
            onPermissionsChanged()
            let updated = snapshot()
            return permissionReply(target: target, status: updated.permissionStatus(for: target), action: "rechecked", watching: pendingSetupTarget == target || target == .accessibility, restart: updated.requiresRestart(target))
        }

        if permStatus == .granted && mode != .openSettings {
            return permissionReply(target: target, status: permStatus, action: "already_granted", watching: false, restart: current.requiresRestart(target))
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
            return permissionReply(target: target, status: permStatus, action: "unavailable", watching: false, restart: current.requiresRestart(target))
        }

        try lock.withLock {
            guard pendingTarget == nil, !audioPromptInFlight, !cameraPromptInFlight else {
                throw OwoCtlError.invalidParams("Another permission request is already in flight.")
            }
            pendingTarget = target
        }

        perform(target, mode: effectiveMode) { [weak self] in
            self?.finishPending()
        }

        let after = snapshot()
        return permissionReply(
            target: target,
            status: after.permissionStatus(for: target),
            action: actionTaken,
            watching: pendingSetupTarget == target || target == .accessibility,
            restart: after.requiresRestart(target)
        )
    }

    public func preflightAudioForRPC(action: String) throws {
        let snap = SpeakPermissionsSnapshot.from(adapter: adapter)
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

    public func preflightCameraForRPC(action: String) throws {
        let snap = SpeakPermissionsSnapshot.from(adapter: adapter)
        guard snap.cameraGranted else {
            onPermissionsChanged()
            throw SpeakPermissionDeniedError(
                action: action,
                missingPermissions: [.camera],
                statuses: [.camera: snap.camera]
            )
        }
    }

    @discardableResult
    public func runOrRequestAudio(for action: PendingUserAction) -> Bool {
        let snap = SpeakPermissionsSnapshot.from(adapter: adapter)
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
            let promptBusy = pendingTarget != nil || audioPromptInFlight || cameraPromptInFlight
            if pendingTarget == nil, snap.microphone == .notDetermined || snap.speech == .notDetermined {
                pendingTarget = snap.microphone == .notDetermined ? .microphone : .speech
            }
            if promptBusy || audioPromptInFlight {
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

    @discardableResult
    public func recheckAndResumeIfReady() -> Bool {
        onPermissionsChanged()
        let snap = SpeakPermissionsSnapshot.from(adapter: adapter)
        guard snap.micGranted && snap.speechGranted else {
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

    @discardableResult
    public func ensureCameraAccessForOverlay(
        isExternalSubscriber: Bool,
        onGranted: (@Sendable () -> Void)? = nil
    ) -> Bool {
        let snap = SpeakPermissionsSnapshot.from(adapter: adapter)
        if snap.cameraGranted {
            lock.withLock { promptedCameraSubscriberDenied = false }
            onGranted?()
            return true
        }
        if snap.camera == .notDetermined {
            let shouldPrompt: Bool = lock.withLock {
                guard !cameraPromptInFlight, pendingTarget == nil, !audioPromptInFlight else { return false }
                cameraPromptInFlight = true
                pendingTarget = .camera
                return true
            }
            guard shouldPrompt else { return false }
            if guiCapable {
                activateApp()
            }
            adapter.requestCamera { [weak self] next in
                guard let self else { return }
                self.lock.withLock {
                    self.cameraPromptInFlight = false
                    if self.pendingTarget == .camera { self.pendingTarget = nil }
                }
                self.onPermissionsChanged()
                if next == .granted {
                    self.lock.withLock { self.promptedCameraSubscriberDenied = false }
                    onGranted?()
                } else if self.guiCapable {
                    self.onOpenSettingsTab()
                    if next == .denied {
                        _ = self.adapter.openSettings(url: SpeakSetupTarget.camera.settingsURL)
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
        if guiCapable {
            onOpenSettingsTab()
            if snap.camera == .denied {
                _ = adapter.openSettings(url: SpeakSetupTarget.camera.settingsURL)
            }
        }
        return false
    }

    @discardableResult
    public func checkAutoPasteAccessibility(isInteractive: Bool) -> Bool {
        let snap = SpeakPermissionsSnapshot.from(adapter: adapter)
        if snap.accessibilityTrusted { return true }
        guard isInteractive, guiCapable else {
            onPermissionsChanged()
            return false
        }
        let shouldPrompt: Bool = lock.withLock {
            guard !promptedAutoPasteAccessibility else { return false }
            promptedAutoPasteAccessibility = true
            return true
        }
        guard shouldPrompt else { return false }
        activateApp()
        _ = coordinator.requestPermission(
            "accessibility",
            mode: "prompt",
            nowMs: clock.nowMs(),
            nowUnixMs: SpeakWallClock.nowUnixMs()
        )
        onPermissionsChanged()
        let granted = SpeakPermissionsSnapshot.from(adapter: adapter).accessibilityTrusted
        if !granted {
            onOpenSettingsTab()
        }
        return granted
    }

    public func onAppActivatedOrAXChanged() {
        cameraExtension.recheckCameraAccess()
        _ = recheckAndResumeIfReady()
    }

    public func onOwodSessionReset() {
        resetAuthPermReportLatch()
        publishSnapshot()
    }

    public func resetAuthPermReportLatch() {
        lock.withLock {
            reportEpoch &+= 1
            coordinator.resetAuthPermReportLatch()
        }
    }

    public func publishSnapshot(
        status explicitStatus: SpeakSetupStatus? = nil,
        guiCapable explicitGui: Bool? = nil,
        watchingTargets explicitWatching: Set<SpeakSetupTarget>? = nil,
        checkedAtUnixMs: UInt64 = SpeakWallClock.nowUnixMs()
    ) {
        let resolved = explicitStatus ?? snapshot()
        let resolvedGui = explicitGui ?? guiCapable
        let watching: Set<SpeakSetupTarget>
        if let explicitWatching {
            watching = explicitWatching
        } else {
            var set: Set<SpeakSetupTarget> = [.accessibility]
            if let pending = pendingSetupTarget {
                set.insert(pending)
            }
            watching = set
        }
        let snapshotV1 = resolved.permissionsSnapshotV1(
            guiCapable: resolvedGui,
            watchingTargets: watching,
            checkedAtUnixMs: checkedAtUnixMs
        )
        do {
            let payload = try snapshotV1.toStatePayload()
            try publishState?(payload, resolved.allRequiredPermissionsGranted)
        } catch {
            onStatePublishError?(error)
        }
        reportPermissionsToAuthd(snapshotV1)
    }

    private func finishPending() {
        lock.withLock { pendingTarget = nil }
        onPermissionsChanged()
        continuePendingAudioIfNeeded()
    }

    /// After an RPC/setup prompt finishes, continue a stored dictation/meeting action
    /// through the same sequential Mic → Speech chain used by `runOrRequestAudio`.
    private func continuePendingAudioIfNeeded() {
        guard lock.withLock({ pendingEntry != nil }) else { return }
        let snap = SpeakPermissionsSnapshot.from(adapter: adapter)
        if snap.micGranted && snap.speechGranted {
            _ = recheckAndResumeIfReady()
            return
        }
        guard snap.microphone == .notDetermined || snap.speech == .notDetermined else { return }
        let shouldStart: Bool = lock.withLock {
            guard pendingEntry != nil, pendingTarget == nil, !audioPromptInFlight, !cameraPromptInFlight else {
                return false
            }
            audioPromptInFlight = true
            pendingTarget = snap.microphone == .notDetermined ? .microphone : .speech
            return true
        }
        if shouldStart {
            runSequentialAudioPrompts(initialSnapshot: snap)
        }
    }

    private func perform(
        _ target: SpeakSetupTarget,
        mode: SpeakPermissionMode,
        completion: @escaping @Sendable () -> Void
    ) {
        if mode == .recheck {
            completion()
            return
        }
        let state = snapshot()
        if mode == .openSettings {
            if guiCapable {
                _ = adapter.openSettings(url: target.settingsURL)
            }
            completion()
            return
        }
        if !guiCapable {
            completion()
            return
        }
        switch target {
        case .camera, .microphone:
            let camera = target == .camera
            let permission = camera ? state.permissions.camera : state.permissions.microphone
            if permission == .notDetermined {
                activateApp()
                let finish: @Sendable (SpeakPermission) -> Void = { _ in completion() }
                if camera {
                    adapter.requestCamera(completion: finish)
                } else {
                    adapter.requestMicrophone(completion: finish)
                }
                return
            }
            if permission == .denied {
                _ = adapter.openSettings(url: target.settingsURL)
            }
        case .speech:
            if state.permissions.speech == .notDetermined {
                activateApp()
                adapter.requestSpeech { _ in completion() }
                return
            }
            if state.permissions.speech == .denied {
                _ = adapter.openSettings(url: target.settingsURL)
            }
        case .accessibility:
            activateApp()
            _ = coordinator.requestPermission(
                "accessibility",
                mode: mode == .prompt ? "prompt" : "auto",
                nowMs: clock.nowMs(),
                nowUnixMs: SpeakWallClock.nowUnixMs()
            )
            let trusted = SpeakPermissionsSnapshot.from(adapter: adapter).accessibilityTrusted
            if !trusted && mode != .prompt {
                _ = adapter.openSettings(url: target.settingsURL)
            }
        case .cameraExtension:
            if state.extensionStatus == .needsApproval {
                _ = adapter.openSettings(url: target.settingsURL)
            } else if state.permissions.cameraGranted && CameraExtensionActivationGuard.canActivate(state.extensionStatus) {
                cameraExtension.activate(completion: completion)
                return
            }
        }
        completion()
    }

    private func runSequentialAudioPrompts(initialSnapshot: SpeakPermissionsSnapshot) {
        let finishPrompts: @Sendable () -> Void = { [weak self] in
            guard let self else { return }
            self.lock.withLock {
                self.audioPromptInFlight = false
                if self.pendingTarget == .microphone || self.pendingTarget == .speech {
                    self.pendingTarget = nil
                }
            }
            self.onPermissionsChanged()
            let updated = SpeakPermissionsSnapshot.from(adapter: self.adapter)
            if updated.micGranted && updated.speechGranted {
                _ = self.recheckAndResumeIfReady()
            } else {
                self.handleAudioDenial(snapshot: updated)
            }
        }

        let promptSpeechIfNeeded: @Sendable () -> Void = { [weak self] in
            guard let self else { return }
            let latest = SpeakPermissionsSnapshot.from(adapter: self.adapter)
            if latest.speech == .notDetermined {
                self.lock.withLock { self.pendingTarget = .speech }
                if self.guiCapable {
                    self.activateApp()
                }
                self.adapter.requestSpeech { _ in
                    finishPrompts()
                }
            } else {
                finishPrompts()
            }
        }

        if initialSnapshot.microphone == .notDetermined {
            if guiCapable {
                activateApp()
            }
            adapter.requestMicrophone { _ in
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
        if guiCapable {
            onOpenSettingsTab()
            if snapshot.microphone == .denied {
                _ = adapter.openSettings(url: SpeakSetupTarget.microphone.settingsURL)
            } else if snapshot.speech == .denied {
                _ = adapter.openSettings(url: SpeakSetupTarget.speech.settingsURL)
            }
        }
    }

    private func permissionReply(
        target: SpeakSetupTarget,
        status: SpeakPermission,
        action: String,
        watching: Bool,
        restart: Bool
    ) -> [String: JSONValue] {
        [
            "permission": .string(target.rawValue),
            "status": .string(status.rawValue),
            "action_taken": .string(action),
            "watching": .bool(watching),
            "requires_restart": .bool(restart),
            "settings_url": .string(target.settingsURL),
        ]
    }

    private func reportPermissionsToAuthd(
        _ snapshot: PermissionsSnapshotV1,
        retryAttempt: Int = 0,
        expectedGeneration: UInt64? = nil,
        expectedSequence: UInt64? = nil
    ) {
        guard !isStandalone() else { return }
        guard let reporter = authPermReporter else { return }
        let (startEpoch, startSeq): (UInt64, UInt64) = lock.withLock {
            let epoch = expectedGeneration ?? reportEpoch
            if let expectedSequence {
                return (epoch, expectedSequence)
            }
            reportSequence &+= 1
            return (epoch, reportSequence)
        }

        let sendIfChanged: @Sendable () -> Void = { [weak self] in
            guard let self, !self.isStandalone() else { return }
            guard let prepared = self.lock.withLock({
                guard self.reportEpoch == startEpoch && self.reportSequence == startSeq else {
                    return nil as AuthPermReportLatch.PreparedReport?
                }
                return self.coordinator.prepareAuthPermReport(
                    snapshot: snapshot,
                    permissionId: { SpeakSetupTarget(rawValue: $0.id)?.authdPermissionID }
                )
            }) else { return }
            do {
                try reporter(prepared.arguments)
                _ = self.coordinator.markAuthPermReported(prepared.token)
            } catch {
                self.onAuthPermReportError?(error)
                let delays = self.authPermRetryDelaysSec
                if case OwoCtlError.remoteError = error,
                   let queue = self.authReportQueue,
                   retryAttempt < delays.count {
                    let delay = delays[retryAttempt]
                    queue.asyncAfter(deadline: .now() + delay) { [weak self] in
                        guard let self else { return }
                        guard self.lock.withLock({ self.reportEpoch == startEpoch && self.reportSequence == startSeq }) else { return }
                        self.reportPermissionsToAuthd(
                            snapshot,
                            retryAttempt: retryAttempt + 1,
                            expectedGeneration: startEpoch,
                            expectedSequence: startSeq
                        )
                    }
                }
            }
        }

        if let authReportQueue {
            authReportQueue.async(execute: sendIfChanged)
        } else {
            sendIfChanged()
        }
    }
}
