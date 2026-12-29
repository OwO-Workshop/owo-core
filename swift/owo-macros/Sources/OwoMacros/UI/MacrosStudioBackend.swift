import AppKit
import Foundation
import OwoCtlSwift
import OwoKit
import OwoMacros

/// Immutable capture state projected from the daemon into Studio UI.
public struct MacrosStudioCaptureSnapshot: Sendable, Equatable {
    public let isActive: Bool
    public let captured: KeybindTrigger?

    public static let idle = MacrosStudioCaptureSnapshot(isActive: false, captured: nil)

    public init(isActive: Bool = false, captured: KeybindTrigger? = nil) {
        self.isActive = isActive
        self.captured = captured
    }
}

/// Immutable daemon/control-plane snapshot pushed onto `@MainActor` for pure UI projection.
public struct MacrosStudioDaemonSnapshot: Sendable, Equatable {
    public static let defaultLastKeyEventText = "Press any keypad or keyboard key…"

    public var bindings: [MacroBinding]
    public var connectedDevices: [HidDeviceInfo]
    public var permissions: MacroPermissionsSnapshot
    public var isPaused: Bool
    public var capture: MacrosStudioCaptureSnapshot
    public var isSyncedToOwod: Bool
    public var appliedConfig: MacroLKGConfig
    public var vaultDisplayPath: String
    public var lastKeyEventText: String

    public init(
        bindings: [MacroBinding] = [],
        connectedDevices: [HidDeviceInfo] = [],
        permissions: MacroPermissionsSnapshot = MacroPermissionsSnapshot.make(
            accessibilityTrusted: false,
            inputMonitoringStatus: .denied,
            guiCapable: true
        ),
        isPaused: Bool = false,
        capture: MacrosStudioCaptureSnapshot = .idle,
        isSyncedToOwod: Bool = false,
        appliedConfig: MacroLKGConfig = .default,
        vaultDisplayPath: String = "~/.owo/products/macros",
        lastKeyEventText: String = MacrosStudioDaemonSnapshot.defaultLastKeyEventText
    ) {
        self.bindings = bindings
        self.connectedDevices = connectedDevices
        self.permissions = permissions
        self.isPaused = isPaused
        self.capture = capture
        self.isSyncedToOwod = isSyncedToOwod
        self.appliedConfig = appliedConfig
        self.vaultDisplayPath = vaultDisplayPath
        self.lastKeyEventText = lastKeyEventText
    }

    public static func formatDisplayPath(_ path: String, homeDirectory: String = FileManager.default.homeDirectoryForCurrentUser.path) -> String {
        if path == homeDirectory { return "~" }
        if !homeDirectory.isEmpty, path.hasPrefix(homeDirectory + "/") {
            return "~" + String(path.dropFirst(homeDirectory.count))
        }
        return path
    }

    public static func formatObservedInput(_ event: UnifiedInputEvent) -> String {
        let badge = KeyCodeMap.displayLabel(
            key: event.key,
            modifiers: event.modifiers,
            deviceName: event.deviceName,
            isDeviceScoped: event.source == .hidKeypad || event.deviceVid != nil
        )
        let phaseLabel = event.phase == .down ? "down" : "up"
        return "\(badge) (\(phaseLabel))"
    }
}

/// Authoritative result of a `config.set` / standalone setting mutation.
public struct MacrosSettingUpdateResult: Sendable, Equatable {
    public let savedConfigRev: UInt64
    public let changedKeys: [String]
    public let appliedConfig: MacroLKGConfig?

    public init(
        savedConfigRev: UInt64,
        changedKeys: [String] = [],
        appliedConfig: MacroLKGConfig? = nil
    ) {
        self.savedConfigRev = savedConfigRev
        self.changedKeys = changedKeys
        self.appliedConfig = appliedConfig
    }
}

public struct MacrosPermissionActionResult: Sendable, Equatable {
    public let permission: MacroPermissionId
    public let status: MacroPermissionStatus?
    public let actionTaken: String
    public let watching: Bool
    public let requiresRestart: Bool

    public init(
        permission: MacroPermissionId,
        status: MacroPermissionStatus?,
        actionTaken: String,
        watching: Bool = false,
        requiresRestart: Bool = false
    ) {
        self.permission = permission
        self.status = status
        self.actionTaken = actionTaken
        self.watching = watching
        self.requiresRestart = requiresRestart
    }

    public static func parse(
        permission: MacroPermissionId,
        from payload: [String: JSONValue]
    ) -> MacrosPermissionActionResult {
        MacrosPermissionActionResult(
            permission: permission,
            status: payload["status"]?.stringValue.flatMap(MacroPermissionStatus.init(rawValue:)),
            actionTaken: payload["action_taken"]?.stringValue ?? "",
            watching: payload["watching"]?.boolValue ?? false,
            requiresRestart: payload["requires_restart"]?.boolValue ?? false
        )
    }
}

/// Narrow `@MainActor` seam between OwO Macros Studio UI and the daemon/control plane.
@MainActor
public protocol MacrosStudioBackend: AnyObject {
    var currentSnapshot: MacrosStudioDaemonSnapshot { get }
    var onSnapshot: (@MainActor (MacrosStudioDaemonSnapshot) -> Void)? { get set }

    func refreshSnapshot()

    func upsertBinding(_ binding: MacroBinding) async throws -> MacroBinding
    func deleteBinding(id: String) async throws -> Bool
    func triggerBinding(id: String) async throws
    func setPaused(_ paused: Bool) async throws -> Bool
    func startCapture() async throws
    func stopCapture() async throws
    func resetWootingDefaults() async throws
    func requestPermission(
        _ permission: MacroPermissionId,
        mode: MacroPermissionRequestMode
    ) async throws -> MacrosPermissionActionResult
    func relaunchApp() async throws -> Bool
    func openPanel(tab: MacrosPanelTab?) async throws -> Bool
    func closePanel() async throws -> Bool
    func quit() async throws -> Bool
    func updateSetting(
        key: String,
        value: JSONValue,
        expectedRev: UInt64?
    ) async throws -> MacrosSettingUpdateResult

    func copyToClipboard(_ text: String) -> Bool
    func openSystemSettings(_ permission: MacroPermissionId)
    func revealVault()
}

/// Production `MacrosStudioBackend` routing connected commands through `owod` RPCs (`service.call`
/// and `config.set`) and standalone commands through injectable local owner hooks, with zero direct
/// references to daemon core or vault internals.
@MainActor
public final class MacrosStudioControlBackend: MacrosStudioBackend {
    public typealias ControlCall = @MainActor (ServiceCallParams) async throws -> [String: JSONValue]
    public typealias ConfigSetCall = @MainActor (_ key: String, _ value: JSONValue, _ expectedRev: UInt64?) async throws -> [String: JSONValue]
    public typealias StandaloneServiceCall = @MainActor (_ action: String, _ arguments: [String: JSONValue]) throws -> [String: JSONValue]
    public typealias StandaloneSettingUpdate = @MainActor (_ key: String, _ value: JSONValue) throws -> MacroLKGConfig
    public typealias SnapshotRefreshProvider = @MainActor (_ current: MacrosStudioDaemonSnapshot) -> MacrosStudioDaemonSnapshot

    public static let canonicalServiceId = "macros"

    public private(set) var currentSnapshot: MacrosStudioDaemonSnapshot
    public var onSnapshot: (@MainActor (MacrosStudioDaemonSnapshot) -> Void)?

    private let serviceId: String
    private let controlCall: ControlCall
    private let configSetCall: ConfigSetCall
    private let standaloneCall: StandaloneServiceCall?
    private let standaloneUpdateSetting: StandaloneSettingUpdate?
    private let refreshProvider: SnapshotRefreshProvider?
    private let copyToClipboardHandler: @MainActor (String) -> Bool
    private let openSystemSettingsHandler: @MainActor (MacroPermissionId) -> Void
    private let revealVaultHandler: @MainActor () -> Void

    public init(
        initialSnapshot: MacrosStudioDaemonSnapshot = MacrosStudioDaemonSnapshot(),
        serviceId: String = MacrosStudioControlBackend.canonicalServiceId,
        socketPath: String? = nil,
        controlCall: ControlCall? = nil,
        configSet: ConfigSetCall? = nil,
        standaloneCall: StandaloneServiceCall? = nil,
        standaloneUpdateSetting: StandaloneSettingUpdate? = nil,
        refreshProvider: SnapshotRefreshProvider? = nil,
        copyToClipboard: @escaping @MainActor (String) -> Bool = MacrosStudioControlBackend.defaultCopyToClipboard,
        openSystemSettings: @escaping @MainActor (MacroPermissionId) -> Void = { permission in
            _ = LiveSystemTCCAdapter.defaultOpenSettings(permission.settingsURL)
        },
        revealVault: @escaping @MainActor () -> Void = {}
    ) {
        self.currentSnapshot = initialSnapshot
        self.serviceId = serviceId
        // Fail closed when neither an explicit socketPath nor a closure is supplied so tests
        // can never accidentally dial the host's live ~/.owo/global/run/owod.sock.
        self.controlCall = controlCall ?? { call in
            guard let socketPath else {
                throw OwoCtlError.remoteError(ErrorObject(
                    code: .unavailable,
                    message: "control socketPath required for connected macros call"
                ))
            }
            return try await callMacrosControl(call, socketPath: socketPath)
        }
        self.configSetCall = configSet ?? { key, value, expectedRev in
            guard let socketPath else {
                throw OwoCtlError.remoteError(ErrorObject(
                    code: .unavailable,
                    message: "control socketPath required for connected config.set"
                ))
            }
            return try await callMacrosConfigSet(key: key, value: value, expectedRev: expectedRev, socketPath: socketPath)
        }
        self.standaloneCall = standaloneCall
        self.standaloneUpdateSetting = standaloneUpdateSetting
        self.refreshProvider = refreshProvider
        self.copyToClipboardHandler = copyToClipboard
        self.openSystemSettingsHandler = openSystemSettings
        self.revealVaultHandler = revealVault
    }

    public func refreshSnapshot() {
        guard let refreshProvider else { return }
        pushSnapshot(refreshProvider(currentSnapshot))
    }

    public func pushSnapshot(_ next: MacrosStudioDaemonSnapshot) {
        guard next != currentSnapshot else { return }
        currentSnapshot = next
        onSnapshot?(next)
    }

    public func updateSnapshot(_ mutate: (inout MacrosStudioDaemonSnapshot) -> Void) {
        var next = currentSnapshot
        mutate(&next)
        pushSnapshot(next)
    }

    public func pushBindings(_ bindings: [MacroBinding]) {
        updateSnapshot { $0.bindings = bindings }
    }

    public func pushDevices(_ devices: [HidDeviceInfo]) {
        updateSnapshot { $0.connectedDevices = devices }
    }

    public func pushPause(_ paused: Bool) {
        updateSnapshot { $0.isPaused = paused }
    }

    public func pushCapture(_ capture: MacrosStudioCaptureSnapshot) {
        updateSnapshot { $0.capture = capture }
    }

    public func pushConfig(_ config: MacroLKGConfig) {
        updateSnapshot { $0.appliedConfig = config }
    }

    public func pushConnection(isSynced: Bool) {
        updateSnapshot { $0.isSyncedToOwod = isSynced }
    }

    public func pushPermissions(_ permissions: MacroPermissionsSnapshot) {
        updateSnapshot { $0.permissions = permissions }
    }

    public func pushObservedInput(_ event: UnifiedInputEvent) {
        let formatted = MacrosStudioDaemonSnapshot.formatObservedInput(event)
        updateSnapshot { $0.lastKeyEventText = formatted }
    }

    // MARK: - Commands

    public func upsertBinding(_ binding: MacroBinding) async throws -> MacroBinding {
        let payload = try await invokeServiceAction("upsert", arguments: try encodeToJSONObject(binding))
        if let rawBinding = payload["binding"]?.objectValue,
           let decoded = try? decodeFromJSONObject(MacroBinding.self, from: rawBinding)
        {
            return decoded
        }
        return binding
    }

    public func deleteBinding(id: String) async throws -> Bool {
        let payload = try await invokeServiceAction("delete", arguments: ["id": .string(id)])
        return payload["deleted"]?.boolValue ?? false
    }

    public func triggerBinding(id: String) async throws {
        _ = try await invokeServiceAction("trigger", arguments: ["id": .string(id)])
    }

    public func setPaused(_ paused: Bool) async throws -> Bool {
        let payload = try await invokeServiceAction("set_paused", arguments: ["paused": .bool(paused)])
        let confirmed = payload["paused"]?.boolValue ?? paused
        if !currentSnapshot.isSyncedToOwod {
            pushPause(confirmed)
        }
        return confirmed
    }

    public func startCapture() async throws {
        // Clear any stale captured trigger before awaiting so a fast keypress arriving
        // while `capture_start` is in-flight is never overwritten by the RPC return.
        updateSnapshot { $0.capture = MacrosStudioCaptureSnapshot(isActive: false, captured: nil) }
        _ = try await invokeServiceAction("capture_start", arguments: [:])
        if currentSnapshot.capture.captured == nil {
            updateSnapshot { $0.capture = MacrosStudioCaptureSnapshot(isActive: true, captured: nil) }
        }
    }

    public func stopCapture() async throws {
        _ = try await invokeServiceAction("capture_stop", arguments: [:])
        updateSnapshot { $0.capture = .idle }
    }

    public func resetWootingDefaults() async throws {
        _ = try await invokeServiceAction("reset_wooting", arguments: [:])
    }

    public func requestPermission(
        _ permission: MacroPermissionId,
        mode: MacroPermissionRequestMode
    ) async throws -> MacrosPermissionActionResult {
        let payload = try await invokeServiceAction(
            "request_permission",
            arguments: [
                "permission": .string(permission.rawValue),
                "mode": .string(mode.rawValue),
            ]
        )
        return MacrosPermissionActionResult.parse(permission: permission, from: payload)
    }

    public func relaunchApp() async throws -> Bool {
        let payload = try await invokeServiceAction("relaunch", arguments: [:])
        return payload["relaunching"]?.boolValue ?? false
    }

    public func openPanel(tab: MacrosPanelTab?) async throws -> Bool {
        var args: [String: JSONValue] = [:]
        if let tab {
            args["tab"] = .string(tab.rawValue)
        }
        let payload = try await invokeServiceAction("panel_open", arguments: args)
        return payload["opened"]?.boolValue ?? false
    }

    public func closePanel() async throws -> Bool {
        let payload = try await invokeServiceAction("panel_close", arguments: [:])
        return payload["closed"]?.boolValue ?? false
    }

    public func quit() async throws -> Bool {
        let payload = try await invokeServiceAction("quit", arguments: [:])
        return payload["quitting"]?.boolValue ?? false
    }

    public func updateSetting(
        key: String,
        value: JSONValue,
        expectedRev: UInt64?
    ) async throws -> MacrosSettingUpdateResult {
        if currentSnapshot.isSyncedToOwod {
            // Connected mode routes strictly through owod `config.set`; never mutate local state synchronously.
            let payload = try await configSetCall(key, value, expectedRev)
            let rev = payload["config_rev"]?.uintValue ?? currentSnapshot.appliedConfig.configRev
            let changed = payload["changed_keys"]?.arrayValue?.compactMap(\.stringValue) ?? []
            return MacrosSettingUpdateResult(savedConfigRev: rev, changedKeys: changed, appliedConfig: nil)
        }

        guard let standaloneUpdateSetting else {
            throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "standalone setting handler unavailable"))
        }
        let updated = try standaloneUpdateSetting(key, value)
        pushConfig(updated)
        return MacrosSettingUpdateResult(
            savedConfigRev: updated.configRev,
            changedKeys: [key],
            appliedConfig: updated
        )
    }

    // MARK: - Host Shell Effects

    public func copyToClipboard(_ text: String) -> Bool {
        copyToClipboardHandler(text)
    }

    public func openSystemSettings(_ permission: MacroPermissionId) {
        openSystemSettingsHandler(permission)
    }

    public func revealVault() {
        revealVaultHandler()
    }

    // MARK: - Private

    private func invokeServiceAction(
        _ action: String,
        arguments: [String: JSONValue]
    ) async throws -> [String: JSONValue] {
        if currentSnapshot.isSyncedToOwod {
            let call = ServiceCallParams(serviceId: serviceId, action: action, arguments: arguments)
                .withAutoIdempotencyKey(prefix: "macros-studio")
            return try await controlCall(call)
        }
        guard let standaloneCall else {
            throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "standalone macros service handler unavailable"))
        }
        let result = try standaloneCall(action, arguments)
        refreshSnapshot()
        return result
    }

    public static func defaultCopyToClipboard(_ text: String) -> Bool {
        let pb = NSPasteboard.general
        pb.clearContents()
        return pb.setString(text, forType: .string)
    }

    public static func defaultRevealVault(at url: URL) {
        try? FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        NSWorkspace.shared.activateFileViewerSelecting([url])
    }
}
