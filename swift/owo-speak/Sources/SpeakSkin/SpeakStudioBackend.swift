import AppKit
import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import SpeakCameraContract

/// Polled live non-RPC status fields owned by the host app and `OwodProductLink`.
public struct SpeakStudioLiveStatus: Sendable, Equatable {
    /// Latest macOS TCC snapshot (microphone, speech, accessibility, camera).
    public let permissions: SpeakPermissionsSnapshot
    /// Latest virtual camera system-extension activation status.
    public let cameraExtensionStatus: CameraExtensionStatus
    /// Whether the product daemon currently holds a live `owod` connection.
    public let isSyncedToOwod: Bool
    /// Latest `owod` configuration revision applied locally by `OwodProductLink`.
    public let appliedConfigRev: UInt64

    /// Creates a live status bundle from host permission, extension, and control-plane state.
    public init(
        permissions: SpeakPermissionsSnapshot,
        cameraExtensionStatus: CameraExtensionStatus,
        isSyncedToOwod: Bool,
        appliedConfigRev: UInt64
    ) {
        self.permissions = permissions
        self.cameraExtensionStatus = cameraExtensionStatus
        self.isSyncedToOwod = isSyncedToOwod
        self.appliedConfigRev = appliedConfigRev
    }
}

/// Authoritative result of a Studio setting or display-biome write.
public struct SpeakStudioSettingUpdateResult: Sendable, Equatable {
    /// Committed `owod` config revision returned by connected `config.set`, or `nil` in standalone mode.
    public let savedConfigRev: UInt64?
    /// Locally committed config in standalone mode; always `nil` in connected mode so `SpeakStudioStore`
    /// waits for authoritative `config.changed` instead of mutating local state optimistically.
    public let appliedConfig: SpeakRuntimeConfig?
    /// Locally resolved theme in standalone mode; always `nil` in connected mode.
    public let appliedTheme: SpeakStudioThemeState?
    /// Locally resolved `NATIVE_MINIMAL_ONLY` enforcement flag in standalone mode; always `nil` in connected mode.
    public let appliedNativeMinimalOnlyEnforced: Bool?

    /// Creates a setting/theme mutation result.
    public init(
        savedConfigRev: UInt64? = nil,
        appliedConfig: SpeakRuntimeConfig? = nil,
        appliedTheme: SpeakStudioThemeState? = nil,
        appliedNativeMinimalOnlyEnforced: Bool? = nil
    ) {
        self.savedConfigRev = savedConfigRev
        self.appliedConfig = appliedConfig
        self.appliedTheme = appliedTheme
        self.appliedNativeMinimalOnlyEnforced = appliedNativeMinimalOnlyEnforced
    }
}

/// Per-category vault list refresh outcomes so one failing list never discards the others.
public struct SpeakStudioVaultRefreshResult: Sendable {
    /// Outcome of `speak.dictation_list`.
    public let dictations: Result<[SpeakRecord], Error>
    /// Outcome of `speak.meeting_list`.
    public let meetings: Result<[SpeakRecord], Error>
    /// Outcome of `speak.snippet_list`.
    public let snippets: Result<[SpeakSnippetRecord], Error>

    /// Creates a combined refresh result for all three Studio vault lists.
    public init(
        dictations: Result<[SpeakRecord], Error>,
        meetings: Result<[SpeakRecord], Error>,
        snippets: Result<[SpeakSnippetRecord], Error>
    ) {
        self.dictations = dictations
        self.meetings = meetings
        self.snippets = snippets
    }
}

/// Narrow `@MainActor` seam between `SpeakStudioStore` and the Control plane / host shell.
///
/// Connected adapters MUST fail closed on transport errors or disconnects without retrying or
/// falling back to local standalone mutation.
@MainActor
public protocol SpeakStudioBackend: AnyObject {
    /// Latest authoritative daemon snapshot held by the backend.
    var currentSnapshot: SpeakStudioDaemonSnapshot { get }
    /// Callback invoked by the backend whenever an external daemon snapshot arrives.
    var onSnapshot: (@MainActor (SpeakStudioDaemonSnapshot) -> Void)? { get set }

    /// Synchronizes `SpeakStudioStore`'s authoritative snapshot back onto the backend without re-emitting `onSnapshot`.
    func syncSnapshot(_ snapshot: SpeakStudioDaemonSnapshot)

    /// Reads current local non-RPC status (permissions, virtual camera extension, connection, and applied config rev).
    func currentLiveStatus() -> SpeakStudioLiveStatus

    /// Fetches all three Studio vault lists (`dictation_list`, `meeting_list`, `snippet_list`), isolating per-category failures.
    func fetchVaultLists() async -> SpeakStudioVaultRefreshResult

    /// Deletes a dictation, meeting, or snippet via `speak.dictation_delete` / `speak.meeting_delete` / `speak.snippet_delete`.
    /// Throws on rejected or lost-reply Control plane calls without mutating local state.
    func deleteVaultItem(action: String, id: String) async throws -> Bool

    /// Creates or updates a snippet via `speak.snippet_upsert`.
    /// Throws on validation, rejection, or transport failure without retrying.
    func addSnippet(trigger: String, expansion: String) async throws -> SpeakSnippetRecord

    /// Routes Studio dock start/stop dictation and meeting intents through the interaction coordinator / Control plane.
    func sendUIEvent(_ event: SpeakInteractionEvent)

    /// Writes one validated `speak.*` key via connected `owod` `config.set` (or local standalone owner when offline).
    /// Connected failures throw without mutating local config optimistically.
    func updateSetting(
        key: String,
        value: JSONValue,
        expectedRev: UInt64?
    ) async throws -> SpeakStudioSettingUpdateResult

    /// Writes validated global `display.*` (and optional stale `speak.skin = "auto"` heal) entries via connected
    /// `owod` `config.set` (or local standalone owner when offline).
    func updateDisplayBiome(
        _ biome: String,
        entries: [ConfigSetEntry],
        expectedRev: UInt64?
    ) async throws -> SpeakStudioSettingUpdateResult

    /// Toggles the virtual camera overlay via `speak.camera_overlay_set` (running interactive camera TCC preflight if needed).
    func setCameraOverlay(_ enabled: Bool) async throws

    /// Requests a macOS TCC or virtual camera extension setup target via `speak.request_permission`.
    func requestPermission(_ target: SpeakSetupTarget, mode: SpeakPermissionMode) async throws

    /// Copies `text` to the host clipboard; returns `false` if the pasteboard refuses the write.
    func copyToClipboard(_ text: String) -> Bool

    /// Reveals the Speak vault directory in Finder.
    func revealVault()
}

/// Production `SpeakStudioBackend` routing connected edits strictly through `owod` Control plane
/// (`role=client` `config.set` and `service.call`) with zero optimistic local fallback on failure,
/// and routing standalone edits through injectable local owner hooks only when genuinely disconnected.
@MainActor
public final class SpeakStudioControlBackend: SpeakStudioBackend {
    /// Connected `role=client` `config.set` transport closure.
    public typealias ConfigSetCall = @MainActor (_ entries: [ConfigSetEntry], _ expectedRev: UInt64?) async throws -> [String: JSONValue]
    /// Connected or standalone `service.call` closure for Speak RPC actions.
    public typealias ServiceCall = @MainActor (_ action: String, _ arguments: [String: JSONValue]) async throws -> [String: JSONValue]
    /// Standalone-only `speak.*` setting mutation closure.
    public typealias StandaloneSettingUpdate = @MainActor (_ key: String, _ value: JSONValue) async throws -> SpeakStudioSettingUpdateResult
    /// Standalone-only global `display.biome` mutation closure.
    public typealias StandaloneDisplayBiomeUpdate = @MainActor (_ biome: String) async throws -> SpeakStudioSettingUpdateResult
    /// Provider for current local non-RPC live status.
    public typealias LiveStatusProvider = @MainActor (_ current: SpeakStudioDaemonSnapshot) -> SpeakStudioLiveStatus

    /// Latest authoritative daemon snapshot mirrored by `SpeakStudioStore`.
    public private(set) var currentSnapshot: SpeakStudioDaemonSnapshot
    /// Callback invoked when external snapshots are pushed from the backend.
    public var onSnapshot: (@MainActor (SpeakStudioDaemonSnapshot) -> Void)?

    private let configSetCall: ConfigSetCall
    private let connectedServiceCall: ServiceCall
    private let standaloneServiceCall: ServiceCall?
    private let liveConnectedProvider: (@MainActor () -> Bool)?
    private let standaloneUpdateSetting: StandaloneSettingUpdate?
    private let standaloneUpdateDisplayBiome: StandaloneDisplayBiomeUpdate?
    private let cameraOverlayHandler: (@MainActor (_ enabled: Bool, _ isConnected: Bool) async throws -> Void)?
    private let uiEventHandler: @MainActor (SpeakInteractionEvent) -> Void
    private let liveStatusProvider: LiveStatusProvider?
    private let copyToClipboardHandler: @MainActor (String) -> Bool
    private let revealVaultHandler: @MainActor () -> Void
    private let onVaultMutatedHandler: @MainActor () -> Void

    /// Creates a configurable Control plane backend; omits default socket dialing so unconfigured tests fail closed.
    public init(
        initialSnapshot: SpeakStudioDaemonSnapshot = SpeakStudioDaemonSnapshot(),
        configSet: ConfigSetCall? = nil,
        serviceCall: ServiceCall? = nil,
        standaloneServiceCall: ServiceCall? = nil,
        liveConnectedProvider: (@MainActor () -> Bool)? = nil,
        standaloneUpdateSetting: StandaloneSettingUpdate? = nil,
        standaloneUpdateDisplayBiome: StandaloneDisplayBiomeUpdate? = nil,
        setCameraOverlay: (@MainActor (_ enabled: Bool, _ isConnected: Bool) async throws -> Void)? = nil,
        onUIEvent: @escaping @MainActor (SpeakInteractionEvent) -> Void = { _ in },
        liveStatusProvider: LiveStatusProvider? = nil,
        copyToClipboard: @escaping @MainActor (String) -> Bool = SpeakStudioControlBackend.defaultCopyToClipboard,
        revealVault: @escaping @MainActor () -> Void = {},
        onVaultMutated: @escaping @MainActor () -> Void = {}
    ) {
        self.currentSnapshot = initialSnapshot
        // Fail closed when no Control plane closures are supplied so tests never dial host owod.sock.
        self.configSetCall = configSet ?? { _, _ in
            throw OwoCtlError.remoteError(ErrorObject(
                code: .unavailable,
                message: "control config.set handler required for connected Studio edit"
            ))
        }
        self.connectedServiceCall = serviceCall ?? { action, _ in
            throw OwoCtlError.remoteError(ErrorObject(
                code: .unavailable,
                message: "control service.call handler required for connected Studio action '\(action)'"
            ))
        }
        self.standaloneServiceCall = standaloneServiceCall ?? serviceCall
        self.liveConnectedProvider = liveConnectedProvider
        self.standaloneUpdateSetting = standaloneUpdateSetting
        self.standaloneUpdateDisplayBiome = standaloneUpdateDisplayBiome
        self.cameraOverlayHandler = setCameraOverlay
        self.uiEventHandler = onUIEvent
        self.liveStatusProvider = liveStatusProvider
        self.copyToClipboardHandler = copyToClipboard
        self.revealVaultHandler = revealVault
        self.onVaultMutatedHandler = onVaultMutated
    }

    /// Builds the live production `SpeakStudioControlBackend` wired to `OwodProductLink`, `SpeakPermissions`,
    /// and `CameraExtensionPort`. Connected settings, theme, and service writes run off `@MainActor` over
    /// `role=client` RPCs and fail closed with `ENOTCONN` on disconnect without falling back to standalone dispatch.
    public static func live(
        stack: OwodProductLink,
        permissions: SpeakPermissions?,
        cameraExtension: any CameraExtensionPort,
        fallbackTccAdapter: any TccOsAdapter = LiveMacTccOsAdapter(),
        onWarning: @escaping @Sendable (String) -> Void = { _ in }
    ) -> SpeakStudioControlBackend {
        let dispatcher = stack.dispatcher
        let controller = stack.controller
        let coordinator = stack.coordinator
        let skinRegistry = stack.skinRegistry
        let vaultURL = controller.vault.rootDirectory

        let currentPerms: @MainActor () -> SpeakPermissionsSnapshot = {
            permissions?.snapshot().permissions ?? SpeakPermissionsSnapshot.from(adapter: fallbackTccAdapter)
        }
        let currentCamExt: @MainActor () -> CameraExtensionStatus = {
            cameraExtension.status().extensionStatus
        }

        let initialSnapshot = SpeakStudioDaemonSnapshot(
            speakState: controller.currentState,
            activeMeeting: controller.currentMeeting,
            config: dispatcher.latestConfig,
            theme: SpeakStudioThemeState(from: skinRegistry.currentSkin),
            isNativeMinimalOnlyEnforced: skinRegistry.isNativeMinimalOnlyEnforced,
            isSyncedToOwod: !stack.isStandalone,
            appliedConfigRev: stack.currentAppliedConfigRev,
            permissions: currentPerms(),
            cameraExtensionStatus: currentCamExt(),
            vaultDisplayPath: SpeakStudioDaemonSnapshot.formatDisplayPath(vaultURL.path)
        )

        let rpcQueue = DispatchQueue(
            label: "dev.owo-workshop.owo-speak.studio-rpc",
            qos: .userInitiated,
            attributes: .concurrent
        )
        func runOnRPCQueue<T: Sendable>(
            _ work: @escaping @Sendable () throws -> T
        ) async throws -> T {
            try await withCheckedThrowingContinuation { continuation in
                rpcQueue.async {
                    do {
                        continuation.resume(returning: try work())
                    } catch {
                        continuation.resume(throwing: error)
                    }
                }
            }
        }

        let dispatchConnectedRPC: @Sendable (OwodProductLink?, String, [String: JSONValue]) throws -> [String: JSONValue] = {
            link, action, arguments in
            guard let link, !link.isStandalone else {
                throw OwoCtlError.ioError(context: "service.call", code: ENOTCONN, message: "owod disconnected")
            }
            let request = ServiceCallParams(
                serviceId: SpeakConstants.serviceID,
                action: action,
                arguments: arguments,
                timeoutMs: 30_000,
                idempotencyKey: UUID().uuidString.lowercased()
            )
            return try link.callAsStudioClient(request)
        }

        let dispatchStandaloneRPC: @Sendable (OwodProductLink?, String, [String: JSONValue]) throws -> [String: JSONValue] = {
            link, action, arguments in
            guard let link else {
                throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "standalone dispatcher unavailable"))
            }
            guard link.isStandalone else {
                throw OwoCtlError.ioError(
                    context: "service.call",
                    code: EISCONN,
                    message: "reconnected to owod before standalone \(action) started"
                )
            }
            let request = ServiceCallParams(
                serviceId: SpeakConstants.serviceID,
                action: action,
                arguments: arguments,
                timeoutMs: 30_000,
                idempotencyKey: UUID().uuidString.lowercased()
            )
            return try link.dispatcher.dispatchRequest(
                method: "service.call",
                params: encodeToJSONObject(request)
            )
        }

        return SpeakStudioControlBackend(
            initialSnapshot: initialSnapshot,
            configSet: { [weak stack] entries, expectedRev in
                guard let stack else {
                    throw OwoCtlError.ioError(context: "config.set", code: ENOTCONN, message: "owod link unavailable")
                }
                return try await runOnRPCQueue {
                    try stack.setConfigAsUIClient(entries: entries, expectedRev: expectedRev)
                }
            },
            serviceCall: { [weak stack] action, arguments in
                let captured = stack
                return try await runOnRPCQueue {
                    try dispatchConnectedRPC(captured, action, arguments)
                }
            },
            standaloneServiceCall: { [weak stack] action, arguments in
                let captured = stack
                return try await runOnRPCQueue {
                    try dispatchStandaloneRPC(captured, action, arguments)
                }
            },
            liveConnectedProvider: { [weak stack] in
                guard let stack else { return false }
                return !stack.isStandalone
            },
            standaloneUpdateSetting: { [weak stack] key, value in
                let captured = stack
                return try await runOnRPCQueue {
                    guard let link = captured else {
                        throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "standalone dispatcher unavailable"))
                    }
                    guard link.isStandalone else {
                        throw OwoCtlError.ioError(
                            context: "config.set",
                            code: EISCONN,
                            message: "reconnected to owod before standalone setting update started"
                        )
                    }
                    let updated = try link.dispatcher.applyLocalUserSetting(key: key, value: value)
                    return SpeakStudioSettingUpdateResult(
                        savedConfigRev: nil,
                        appliedConfig: updated,
                        appliedTheme: SpeakStudioThemeState(from: link.skinRegistry.currentSkin),
                        appliedNativeMinimalOnlyEnforced: link.skinRegistry.isNativeMinimalOnlyEnforced
                    )
                }
            },
            standaloneUpdateDisplayBiome: { [weak stack] biome in
                let captured = stack
                return try await runOnRPCQueue {
                    guard let link = captured else {
                        throw OwoCtlError.remoteError(ErrorObject(code: .unavailable, message: "standalone dispatcher unavailable"))
                    }
                    guard link.isStandalone else {
                        throw OwoCtlError.ioError(
                            context: "config.set",
                            code: EISCONN,
                            message: "reconnected to owod before standalone theme update started"
                        )
                    }
                    let updated = try link.dispatcher.applyGlobalDisplayBiome(biome)
                    return SpeakStudioSettingUpdateResult(
                        savedConfigRev: nil,
                        appliedConfig: updated,
                        appliedTheme: SpeakStudioThemeState(from: link.skinRegistry.currentSkin),
                        appliedNativeMinimalOnlyEnforced: link.skinRegistry.isNativeMinimalOnlyEnforced
                    )
                }
            },
            setCameraOverlay: { [weak stack, weak coordinator] enabled, isConnected in
                if enabled, let permissions, permissions.snapshot().permissions.cameraGranted == false {
                    let capturedQueue = coordinator?.actionQueue
                    _ = permissions.ensureCameraAccessForOverlay(isExternalSubscriber: false) { [weak stack] in
                        guard let queue = capturedQueue else { return }
                        let capturedLink = stack
                        SpeakDetachedDispatch.async(on: queue) {
                            do {
                                if isConnected {
                                    _ = try dispatchConnectedRPC(capturedLink, "camera_overlay_set", ["enabled": .bool(true)])
                                } else {
                                    _ = try dispatchStandaloneRPC(capturedLink, "camera_overlay_set", ["enabled": .bool(true)])
                                }
                            } catch {
                                onWarning("Warning: owo-speak failed to enable camera overlay after grant: \(error)")
                            }
                        }
                    }
                    return
                }
                let captured = stack
                _ = try await runOnRPCQueue {
                    if isConnected {
                        return try dispatchConnectedRPC(captured, "camera_overlay_set", ["enabled": .bool(enabled)])
                    }
                    return try dispatchStandaloneRPC(captured, "camera_overlay_set", ["enabled": .bool(enabled)])
                }
            },
            onUIEvent: { [weak coordinator] event in
                _ = coordinator?.handle(event)
            },
            liveStatusProvider: { [weak stack] current in
                SpeakStudioLiveStatus(
                    permissions: currentPerms(),
                    cameraExtensionStatus: currentCamExt(),
                    isSyncedToOwod: stack.map { !$0.isStandalone } ?? current.isSyncedToOwod,
                    appliedConfigRev: stack?.currentAppliedConfigRev ?? current.appliedConfigRev
                )
            },
            revealVault: {
                SpeakStudioControlBackend.defaultRevealVault(vaultURL)
            }
        )
    }

    public func syncSnapshot(_ snapshot: SpeakStudioDaemonSnapshot) {
        currentSnapshot = snapshot
    }

    public func currentLiveStatus() -> SpeakStudioLiveStatus {
        if let liveStatusProvider {
            return liveStatusProvider(currentSnapshot)
        }
        return SpeakStudioLiveStatus(
            permissions: currentSnapshot.permissions,
            cameraExtensionStatus: currentSnapshot.cameraExtensionStatus,
            isSyncedToOwod: currentSnapshot.isSyncedToOwod,
            appliedConfigRev: currentSnapshot.appliedConfigRev
        )
    }

    public func fetchVaultLists() async -> SpeakStudioVaultRefreshResult {
        let useConnected = isConnectedMode()
        let dictations: Result<[SpeakRecord], Error> = await paginatedList("dictation_list", key: "records", useConnected: useConnected)
        let meetings: Result<[SpeakRecord], Error> = await paginatedList("meeting_list", key: "records", useConnected: useConnected)
        let snippets: Result<[SpeakSnippetRecord], Error> = await paginatedList("snippet_list", key: "snippets", useConnected: useConnected)
        return SpeakStudioVaultRefreshResult(
            dictations: dictations,
            meetings: meetings,
            snippets: snippets
        )
    }

    public func deleteVaultItem(action: String, id: String) async throws -> Bool {
        let reply = try await invokeServiceCall(action, arguments: ["id": .string(id)])
        guard let deleted = reply["deleted"]?.boolValue else {
            throw OwoCtlError.invalidParams("missing deletion result")
        }
        if deleted {
            onVaultMutatedHandler()
        }
        return deleted
    }

    public func addSnippet(trigger: String, expansion: String) async throws -> SpeakSnippetRecord {
        let result = try await invokeServiceCall("snippet_upsert", arguments: [
            "trigger": .string(trigger),
            "expansion": .string(expansion),
        ])
        let record = try decodeFromJSONObject(SpeakSnippetRecord.self, from: result)
        onVaultMutatedHandler()
        return record
    }

    public func sendUIEvent(_ event: SpeakInteractionEvent) {
        uiEventHandler(event)
    }

    public func updateSetting(
        key: String,
        value: JSONValue,
        expectedRev: UInt64?
    ) async throws -> SpeakStudioSettingUpdateResult {
        if isConnectedMode() {
            let entry = ConfigSetEntry(key: key, value: value)
            try SpeakRuntimeConfig.validateSpeakConfigEntries([entry])
            let payload = try await configSetCall([entry], expectedRev)
            return SpeakStudioSettingUpdateResult(savedConfigRev: payload["config_rev"]?.uintValue)
        }
        guard let standaloneUpdateSetting else {
            throw OwoCtlError.remoteError(ErrorObject(
                code: .unavailable,
                message: "standalone setting handler unavailable"
            ))
        }
        return try await standaloneUpdateSetting(key, value)
    }

    public func updateDisplayBiome(
        _ biome: String,
        entries: [ConfigSetEntry],
        expectedRev: UInt64?
    ) async throws -> SpeakStudioSettingUpdateResult {
        if isConnectedMode() {
            try SpeakRuntimeConfig.validateGlobalConfigEntries(entries)
            let payload = try await configSetCall(entries, expectedRev)
            return SpeakStudioSettingUpdateResult(savedConfigRev: payload["config_rev"]?.uintValue)
        }
        guard let standaloneUpdateDisplayBiome else {
            throw OwoCtlError.remoteError(ErrorObject(
                code: .unavailable,
                message: "standalone display biome handler unavailable"
            ))
        }
        return try await standaloneUpdateDisplayBiome(biome)
    }

    public func setCameraOverlay(_ enabled: Bool) async throws {
        let connected = isConnectedMode()
        if let cameraOverlayHandler {
            try await cameraOverlayHandler(enabled, connected)
            return
        }
        _ = try await invokeServiceCall("camera_overlay_set", arguments: ["enabled": .bool(enabled)], useConnected: connected)
    }

    public func requestPermission(_ target: SpeakSetupTarget, mode: SpeakPermissionMode) async throws {
        _ = try await invokeServiceCall("request_permission", arguments: [
            "permission": .string(target.rawValue),
            "mode": .string(mode.rawValue),
        ])
    }

    public func copyToClipboard(_ text: String) -> Bool {
        copyToClipboardHandler(text)
    }

    public func revealVault() {
        revealVaultHandler()
    }

    private func isConnectedMode() -> Bool {
        currentSnapshot.isSyncedToOwod || (liveConnectedProvider?() == true)
    }

    private func invokeServiceCall(
        _ action: String,
        arguments: [String: JSONValue],
        useConnected: Bool? = nil
    ) async throws -> [String: JSONValue] {
        if useConnected ?? isConnectedMode() {
            return try await connectedServiceCall(action, arguments)
        }
        guard let standaloneServiceCall else {
            throw OwoCtlError.remoteError(ErrorObject(
                code: .unavailable,
                message: "standalone service handler unavailable for '\(action)'"
            ))
        }
        return try await standaloneServiceCall(action, arguments)
    }

    private func paginatedList<Item: Decodable & Sendable>(
        _ action: String,
        key: String,
        useConnected: Bool
    ) async -> Result<[Item], Error> {
        do {
            var items: [Item] = []
            while true {
                let reply = try await invokeServiceCall(
                    action,
                    arguments: ["offset": .int(Int64(items.count))],
                    useConnected: useConnected
                )
                let page = try JSONDecoder().decode([Item].self, from: try (reply[key] ?? .null).encodeUTF8())
                items.append(contentsOf: page)
                guard let next = reply["next_offset"] else { return .success(items) }
                guard !page.isEmpty, next.intValue == Int64(items.count) else {
                    throw OwoCtlError.invalidParams("unexpected vault page offset")
                }
            }
        } catch {
            return .failure(error)
        }
    }

    /// Writes `text` as a UTF-8 string to the general macOS pasteboard.
    public static func defaultCopyToClipboard(_ text: String) -> Bool {
        let pb = NSPasteboard.general
        pb.clearContents()
        return pb.setString(text, forType: .string)
    }

    /// Opens Finder selecting the vault directory `url`.
    public static func defaultRevealVault(_ url: URL) {
        NSWorkspace.shared.activateFileViewerSelecting([url])
    }
}
