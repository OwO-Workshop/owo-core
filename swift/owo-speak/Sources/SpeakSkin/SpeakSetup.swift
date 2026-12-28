import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore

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

    public static func from(adapter: any TccOsAdapter) -> Self {
        let accessibility: SpeakPermission =
            (adapter.isAccessibilityTrusted() && adapter.isPostEventAccessTrusted()) ? .granted : .denied
        return Self(
            microphone: adapter.microphoneStatus(),
            speech: adapter.speechStatus(),
            accessibility: accessibility,
            camera: adapter.cameraStatus()
        )
    }

    public static func current() -> Self {
        from(adapter: LiveMacTccOsAdapter())
    }
}

public struct SpeakSetupStatus: Sendable {
    public let permissions: SpeakPermissionsSnapshot
    public let extensionStatus: CameraExtensionStatus
    public let devicePresent, capturing: Bool
    public let subscribers: Int
    public let lastErrorMessage: String?

    public init(permissions: SpeakPermissionsSnapshot, extensionStatus: CameraExtensionStatus,
                devicePresent: Bool = false, capturing: Bool = false, subscribers: Int = 0,
                lastErrorMessage: String? = nil) {
        self.permissions = permissions
        self.extensionStatus = extensionStatus
        self.devicePresent = devicePresent
        self.capturing = capturing
        self.subscribers = subscribers
        self.lastErrorMessage = lastErrorMessage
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
            "last_error": lastErrorMessage.map { .string($0) } ?? .null,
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
        if let lastError = status.lastErrorMessage, !lastError.isEmpty {
            lines.append("WARN: camera last_error=\(lastError)")
        }
        return lines
    }
}
