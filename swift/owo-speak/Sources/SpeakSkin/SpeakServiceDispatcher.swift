import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import OwoSpeakXPC

/// Parsed CLI options for `owo-speak` (`--headless`, `--window`, `--doctor`, `--manifest`, `--self-capture`).
public struct SpeakCLIOptions: Sendable, Equatable {
    public enum Mode: String, Sendable, Equatable {
        case headless
        case window
        case doctor
        case manifest
        case selfCapture
    }

    public var mode: Mode = .headless
    public var skin: String = "native-minimal"
    public var skinWasExplicit = false
    public var biome: String?
    public var palette: String?
    public var phaseMs: UInt64 = 0
    public var state: String = "idle"
    public var collapsed = false
    public var pillMode: String?
    public var outPath: String?
    public var nativeMinimalOnly = false
    public var doctorFix = false
    public var useLiveAudio = false
    public var useFixtureAudio = false
    public var useXpcAsr = false

    public init() {}

    public static func parse(_ args: [String]) throws -> SpeakCLIOptions {
        var opts = SpeakCLIOptions()
        var modeWasExplicit = false
        var explicitLiveAudio = false
        var idx = 1
        while idx < args.count {
            let arg = args[idx]
            if arg.hasPrefix("-psn_") {
                // Ignore macOS LaunchServices process serial number flag when opened as a `.app` bundle.
                idx += 1
                continue
            }
            switch arg {
            case "--headless":
                opts.mode = .headless
                modeWasExplicit = true
            case "--window":
                opts.mode = .window
                modeWasExplicit = true
            case "--doctor":
                opts.mode = .doctor
                modeWasExplicit = true
            case "--fix":
                opts.doctorFix = true
            case "--manifest":
                opts.mode = .manifest
                modeWasExplicit = true
            case "--live-audio":
                explicitLiveAudio = true
            case "--fixture-audio":
                opts.useFixtureAudio = true
            case "--xpc-asr":
                opts.useXpcAsr = true
            case "--self-capture":
                opts.mode = .selfCapture
                modeWasExplicit = true
                if idx + 1 < args.count, !args[idx + 1].hasPrefix("--") {
                    idx += 1
                    opts.outPath = args[idx]
                }
            case "--skin":
                guard idx + 1 < args.count, !args[idx + 1].hasPrefix("--") else {
                    throw SpeakCLIParseError.usage("Missing value for --skin")
                }
                idx += 1
                opts.skin = args[idx]
                opts.skinWasExplicit = true
            case "--biome":
                guard idx + 1 < args.count, !args[idx + 1].hasPrefix("--") else {
                    throw SpeakCLIParseError.usage("Missing value for --biome")
                }
                idx += 1
                opts.biome = args[idx]
            case "--palette":
                guard idx + 1 < args.count, !args[idx + 1].hasPrefix("--") else {
                    throw SpeakCLIParseError.usage("Missing value for --palette")
                }
                idx += 1
                opts.palette = args[idx]
            case "--phase-ms":
                guard idx + 1 < args.count, !args[idx + 1].hasPrefix("--"), let parsedMs = UInt64(args[idx + 1]) else {
                    throw SpeakCLIParseError.usage("Missing or invalid UInt64 value for --phase-ms")
                }
                idx += 1
                opts.phaseMs = parsedMs
            case "--state":
                guard idx + 1 < args.count, !args[idx + 1].hasPrefix("--") else {
                    throw SpeakCLIParseError.usage("Missing value for --state")
                }
                idx += 1
                opts.state = args[idx]
            case "--native-minimal-only":
                opts.nativeMinimalOnly = true
            case "--collapsed":
                opts.collapsed = true
            case "--pill-mode":
                guard idx + 1 < args.count, !args[idx + 1].hasPrefix("--") else {
                    throw SpeakCLIParseError.usage("Missing value for --pill-mode")
                }
                idx += 1
                opts.pillMode = args[idx]
            default:
                throw SpeakCLIParseError.usage(
                    "Unknown argument '\(arg)'. Expected --headless | --window | --doctor [--fix] | --manifest | --self-capture [path] [--skin <id>] [--biome <slug>] [--palette <slug>] [--phase-ms <n>] [--state <idle|listening|transcribing|done|error>] [--collapsed] [--pill-mode <minimized|hover_actions|expanded>] [--native-minimal-only] [--live-audio] [--fixture-audio] [--xpc-asr]"
                )
            }
            idx += 1
        }
        if !modeWasExplicit, let argv0 = args.first, argv0.contains(".app/Contents/MacOS/") {
            opts.mode = .window
        }
        if explicitLiveAudio {
            opts.useLiveAudio = true
        } else if opts.mode == .window && !opts.useFixtureAudio && !opts.useXpcAsr {
            opts.useLiveAudio = true
        } else {
            opts.useLiveAudio = false
        }
        return opts
    }
}

public enum SpeakCLIParseError: Error, Sendable, Equatable, CustomStringConvertible {
    case usage(String)

    public var description: String {
        switch self {
        case .usage(let msg): return msg
        }
    }
}

/// Unified `owod` RPC dispatcher combining `SpeakController` (`speak.dictation_*`, `speak.meeting_*`, `speak.status`),
/// `SpeakSkin` (`speak.capture`, `speak.inject`, `speak.skin_set`), and `stream.open` (`rms.f32x32.v1` `shm`) over `owod.sock`.
public final class SpeakServiceDispatcher: @unchecked Sendable {
    private let callbackLock = NSLock()
    public let controller: SpeakController
    public let skinRegistry: SpeakSkinRegistry
    public let injector: SpeakInputInjector
    public let capturesRoot: URL?
    public let lkgConfigURL: URL?
    public let shmDirectory: URL
    private var nextStreamID: UInt32 = 1
    private var _latestConfig: SpeakRuntimeConfig
    private var _configRefresher: (@Sendable () throws -> SpeakRuntimeConfig)?
    private var _configWriter: (@Sendable ([SpeakConfigEntry]) throws -> Void)?
    private var _globalConfigWriter: (@Sendable ([SpeakConfigEntry]) throws -> Void)?
    private var _authPermReporter: (@Sendable ([String: JSONValue]) throws -> Void)?
    private let authReportQueue: DispatchQueue?
    private var _isStandaloneProvider: (@Sendable () -> Bool)?
    private var _onSkinChange: (@Sendable (any SpeakSkin) -> Void)?
    private var _onConfigApplied: (@Sendable (SpeakRuntimeConfig) -> Void)?
    private var _onConfigRefreshError: (@Sendable (any Error) -> Void)?
    private var _onStatePublishError: (@Sendable (any Error) -> Void)?
    private var _onAuthPermReportError: (@Sendable (any Error) -> Void)?
    private var _onPanelOpen: (@Sendable (SpeakPanelTab?) -> Void)?
    private var _onCameraOverlayChanged: (@Sendable (Bool) -> Void)?
    private var _permissions: SpeakPermissions?
    private let authPermLatch = AuthPermReportLatch()
    private var _authPermRetryDelaysSec: [TimeInterval] = [2.0, 4.0, 8.0]
    fileprivate var inboundPublishQueue: InboundPublishQueue?
    public var permissions: SpeakPermissions? {
        get { callbackLock.withLock { _permissions } }
        set { callbackLock.withLock { _permissions = newValue } }
    }

    /// Builds the single Speak permission owner bound to this dispatcher's StateTable and `auth.perm_report` transport.
    public func makePermissions(
        adapter: any TccOsAdapter,
        cameraExtension: any CameraExtensionPort,
        guiCapable: Bool,
        clock: any SpeakClock,
        activateAppForPrompt: @escaping @Sendable () -> Void = {},
        onOpenSettingsTab: @escaping @Sendable () -> Void = {},
        onExecuteAction: @escaping @Sendable (PendingUserAction) -> Void = { _ in },
        onPermissionError: @escaping @Sendable (String) -> Void = { _ in },
        onPermissionsChanged: @escaping @Sendable () -> Void = {}
    ) -> SpeakPermissions {
        SpeakPermissions(
            adapter: adapter,
            cameraExtension: cameraExtension,
            guiCapable: guiCapable,
            clock: clock,
            activateAppForPrompt: activateAppForPrompt,
            onOpenSettingsTab: onOpenSettingsTab,
            onExecuteAction: onExecuteAction,
            onPermissionError: onPermissionError,
            onPermissionsChanged: onPermissionsChanged,
            publishState: { [weak self] payload, granted in
                self?.controller.publishPermissionsState(payload, allRequiredGranted: granted)
            },
            authPermReporter: { [weak self] arguments in
                guard let self else { return }
                guard let reporter = self.callbackLock.withLock({ self._authPermReporter }) else { return }
                try reporter(arguments)
            },
            authReportQueue: authReportQueue,
            isStandalone: { [weak self] in self?.isStandalone ?? true },
            onAuthPermReportError: { [weak self] error in
                self?.onAuthPermReportError?(error)
            },
            onStatePublishError: { [weak self] error in
                guard let self else { return }
                self.callbackLock.withLock { self._onStatePublishError }?(error)
            }
        )
    }
    public var onAuthPermReportError: (@Sendable (any Error) -> Void)? {
        get { callbackLock.withLock { _onAuthPermReportError } }
        set { callbackLock.withLock { _onAuthPermReportError = newValue } }
    }

    private var _onPanelClose: (@Sendable () -> Void)?
    private var _lastPanelTab: SpeakPanelTab = .dictations
    private let configMutationLock = NSLock()
    private var _didAttemptStaleSkinHeal = false

    public init(
        controller: SpeakController,
        skinRegistry: SpeakSkinRegistry,
        injector: SpeakInputInjector,
        capturesRoot: URL? = nil,
        lkgConfigURL: URL? = nil,
        shmDirectory: URL? = nil,
        configRefresher: (@Sendable () throws -> SpeakRuntimeConfig)? = nil,
        configWriter: (@Sendable ([SpeakConfigEntry]) throws -> Void)? = nil,
        globalConfigWriter: (@Sendable ([SpeakConfigEntry]) throws -> Void)? = nil,
        authPermReporter: (@Sendable ([String: JSONValue]) throws -> Void)? = nil,
        authReportQueue: DispatchQueue? = nil,
        onStatePublishError: (@Sendable (any Error) -> Void)? = nil,
        isStandaloneProvider: (@Sendable () -> Bool)? = nil,
        initialConfig: SpeakRuntimeConfig = .defaultConfig
    ) {
        self.controller = controller
        self.skinRegistry = skinRegistry
        self.injector = injector
        self.capturesRoot = capturesRoot
        self.lkgConfigURL = lkgConfigURL
        self.shmDirectory = shmDirectory ?? controller.vault.rootDirectory.appendingPathComponent("shm", isDirectory: true)
        self._configRefresher = configRefresher
        self._configWriter = configWriter
        self._globalConfigWriter = globalConfigWriter
        self._authPermReporter = authPermReporter
        self.authReportQueue = authReportQueue
        self._onStatePublishError = onStatePublishError
        self._isStandaloneProvider = isStandaloneProvider
        self._latestConfig = initialConfig
        self.inboundPublishQueue = nil
        if initialConfig.nativeMinimalOnly {
            _ = skinRegistry.setConfigNativeMinimalOnly(true)
        }
        controller.setCameraOverlayEnabled(initialConfig.cameraOverlay)
        controller.setPostProcessorConfig(initialConfig.postProcessorConfig)
        let appearance = skinRegistry.overlayAppearanceSnapshot()
        controller.setCameraOverlayAppearance(
            skin: appearance.skinID.rawValue,
            biome: appearance.displayBiome,
            palette: appearance.palette.rawValue,
            reduceMotion: appearance.reduceMotion
        )
    }

    public var latestConfig: SpeakRuntimeConfig {
        callbackLock.withLock { _latestConfig }
    }

    public var isStandalone: Bool {
        let (provider, hasWriter) = callbackLock.withLock {
            (_isStandaloneProvider, _configWriter != nil || _globalConfigWriter != nil)
        }
        return provider?() ?? !hasWriter
    }

    public var onSkinChange: (@Sendable (any SpeakSkin) -> Void)? {
        get { callbackLock.withLock { _onSkinChange } }
        set { callbackLock.withLock { _onSkinChange = newValue } }
    }

    public var onConfigApplied: (@Sendable (SpeakRuntimeConfig) -> Void)? {
        get { callbackLock.withLock { _onConfigApplied } }
        set { callbackLock.withLock { _onConfigApplied = newValue } }
    }

    public var onConfigRefreshError: (@Sendable (any Error) -> Void)? {
        get { callbackLock.withLock { _onConfigRefreshError } }
        set { callbackLock.withLock { _onConfigRefreshError = newValue } }
    }

    public var onPanelOpen: (@Sendable (SpeakPanelTab?) -> Void)? {
        get { callbackLock.withLock { _onPanelOpen } }
        set { callbackLock.withLock { _onPanelOpen = newValue } }
    }

    public var onPanelClose: (@Sendable () -> Void)? {
        get { callbackLock.withLock { _onPanelClose } }
        set { callbackLock.withLock { _onPanelClose = newValue } }
    }

    public var onCameraOverlayChanged: (@Sendable (Bool) -> Void)? {
        get { callbackLock.withLock { _onCameraOverlayChanged } }
        set { callbackLock.withLock { _onCameraOverlayChanged = newValue } }
    }

    /// Publishes unified `StateTable` key `"permissions"` (`schema_version: 1`) and forwards live non-prompting
    /// TCC status to `owo-authd` (`auth.perm_report`) when connected to `owod`.
    public func publishPermissionsSnapshot(
        status explicitStatus: SpeakSetupStatus? = nil,
        guiCapable: Bool? = nil,
        watchingTargets explicitWatching: Set<SpeakSetupTarget>? = nil,
        checkedAtUnixMs: UInt64 = SpeakWallClock.nowUnixMs()
    ) {
        let activePermissions = callbackLock.withLock { _permissions }
        if let activePermissions, explicitStatus == nil {
            activePermissions.publishSnapshot(
                guiCapable: guiCapable,
                watchingTargets: explicitWatching,
                checkedAtUnixMs: checkedAtUnixMs
            )
            return
        }
        guard let resolved = explicitStatus ?? activePermissions?.snapshot() else { return }
        let resolvedGuiCapable = guiCapable ?? (activePermissions?.guiCapable ?? false)
        let watching: Set<SpeakSetupTarget>
        if let explicitWatching {
            watching = explicitWatching
        } else if let activePermissions {
            var set: Set<SpeakSetupTarget> = [.accessibility]
            if let pending = activePermissions.pendingSetupTarget {
                set.insert(pending)
            }
            watching = set
        } else {
            watching = []
        }
        let snapshotV1 = resolved.permissionsSnapshotV1(
            guiCapable: resolvedGuiCapable,
            watchingTargets: watching,
            checkedAtUnixMs: checkedAtUnixMs
        )
        do {
            let payload = try snapshotV1.toStatePayload()
            controller.publishPermissionsState(payload, allRequiredGranted: resolved.allRequiredPermissionsGranted)
        } catch {
            let errHandler = callbackLock.withLock { _onStatePublishError }
            errHandler?(error)
        }
        reportPermissionsToAuthd(snapshotV1)
    }

    /// Resets the `auth.perm_report` deduplication latch across session teardown/reconnect.
    internal func resetAuthPermReportGuard() {
        authPermLatch.reset()
        permissions?.resetAuthPermReportLatch()
    }

    internal var authPermRetryDelaysSec: [TimeInterval] {
        get { callbackLock.withLock { _authPermRetryDelaysSec } }
        set { callbackLock.withLock { _authPermRetryDelaysSec = newValue } }
    }

    private func reportPermissionsToAuthd(
        _ snapshot: PermissionsSnapshotV1,
        retryAttempt: Int = 0,
        expectedGeneration: UInt64? = nil
    ) {
        guard !isStandalone else { return }
        guard let reporter = callbackLock.withLock({ _authPermReporter }) else { return }
        let startGeneration = expectedGeneration ?? authPermLatch.currentGeneration

        let sendIfChanged: @Sendable () -> Void = { [weak self] in
            guard let self, !self.isStandalone else { return }
            guard self.authPermLatch.currentGeneration == startGeneration else { return }
            guard let prepared = self.authPermLatch.prepareIfChanged(
                bundleId: SpeakPermissionsSnapshot.canonicalBundleId,
                snapshot: snapshot,
                permissionId: { SpeakSetupTarget(rawValue: $0.id)?.authdPermissionID }
            ) else {
                return
            }
            guard prepared.token.generation == startGeneration else { return }
            do {
                try reporter(prepared.arguments)
                _ = self.authPermLatch.markReported(prepared.token)
            } catch {
                let (errHandler, retryDelays) = self.callbackLock.withLock {
                    (self._onAuthPermReportError, self._authPermRetryDelaysSec)
                }
                errHandler?(error)
                // Bounded backoff retry on transient remoteError (e.g. owo-authd still starting at boot).
                if case OwoCtlError.remoteError = error,
                   let queue = self.authReportQueue,
                   retryAttempt < retryDelays.count {
                    let delay = retryDelays[retryAttempt]
                    queue.asyncAfter(deadline: .now() + delay) { [weak self] in
                        guard let self else { return }
                        guard self.authPermLatch.currentGeneration == startGeneration,
                              self.authPermLatch.lastReportedPairs == nil
                        else { return }
                        self.reportPermissionsToAuthd(
                            snapshot,
                            retryAttempt: retryAttempt + 1,
                            expectedGeneration: startGeneration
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

    /// Updates global `display.biome` across all 14 canonical `BiomePack`s via `role=client` `config.set`
    /// (and resets stale `speak.skin` to `"auto"`), or persists locally in LKG when standalone.
    /// Under `NATIVE_MINIMAL_ONLY`, allows switching among the 4 clean minimal packs while refusing pixel biomes.
    @discardableResult
    public func applyGlobalDisplayBiome(_ rawBiome: String) throws -> SpeakRuntimeConfig {
        let (persisted, callbacks) = try configMutationLock.withLock {
            () throws -> (SpeakRuntimeConfig, AppliedConfigCallbacks) in
            let standalone = isStandalone
            let current = latestConfig
            let next = try current.updatingDisplayBiome(rawBiome)

            if SpeakRuntimeConfig.isPixelBiome(next.displayBiome)
                && (skinRegistry.isNativeMinimalOnlyEnforced || current.nativeMinimalOnly)
            {
                // Enterprise hard floor: never write a pixel biome to display.biome; keep minimal active.
                let healed = clearStaleSkinOverrideIfNeeded(current)
                if let lkgConfigURL, healed != current {
                    try SpeakRuntimeConfig.saveLKG(healed, to: lkgConfigURL)
                }
                return (healed, applyRuntimeConfigLocked(healed))
            }

            var committed = next
            if !standalone {
                guard let writer = callbackLock.withLock({ _globalConfigWriter }) else {
                    throw OwoCtlError.ioError(context: "config.set", code: ENOTCONN, message: "owod global config writer unavailable")
                }
                try writer([SpeakConfigEntry(key: "display.biome", value: .string(next.displayBiome))])
                if current.skinOverride != nil {
                    do {
                        try writer([SpeakConfigEntry(key: "speak.skin", value: .string("auto"))])
                    } catch {
                        let errHandler = callbackLock.withLock { _onConfigRefreshError }
                        errHandler?(error)
                        committed = try current.updatingDisplayBiome(rawBiome, skinOverride: current.skinOverride)
                    }
                }
            }

            let saved = standalone ? committed : committed.clearingStandaloneDirtyKeys()
            if let lkgConfigURL {
                try SpeakRuntimeConfig.saveLKG(saved, to: lkgConfigURL)
            }
            return (saved, applyRuntimeConfigLocked(saved))
        }
        callbacks.fire()
        return persisted
    }

    /// Applies a local user setting for a `speak.*` key (refusing `display.*` cleanly):
    /// - Standalone: updates `SpeakRuntimeConfig`, records `key` in `standaloneDirtyKeys`, persists `0600` LKG, and hot-applies.
    /// - Connected: writes via registered `owod` `config.set`, persists clean LKG, and hot-applies.
    @discardableResult
    public func applyLocalUserSetting(key: String, value: JSONValue) throws -> SpeakRuntimeConfig {
        let (persisted, callbacks) = try configMutationLock.withLock {
            () throws -> (SpeakRuntimeConfig, AppliedConfigCallbacks) in
            let standalone = isStandalone
            let current = latestConfig
            let next = try current.updatingSpeakSetting(key: key, value: value, markStandaloneDirty: standalone)

            if !standalone {
                guard let writer = callbackLock.withLock({ _configWriter }) else {
                    throw OwoCtlError.ioError(context: "config.set", code: ENOTCONN, message: "owod config writer unavailable")
                }
                let wireValue = next.jsonValue(forSpeakKey: key) ?? value
                try writer([SpeakConfigEntry(key: key, value: wireValue)])
            }

            let saved = standalone ? next : next.clearingStandaloneDirtyKeys()
            if let lkgConfigURL {
                try SpeakRuntimeConfig.saveLKG(saved, to: lkgConfigURL)
            }
            return (saved, applyRuntimeConfigLocked(saved))
        }
        callbacks.fire()
        return persisted
    }

    private struct AppliedConfigCallbacks {
        let active: any SpeakSkin
        let config: SpeakRuntimeConfig
        let onSkinChange: (@Sendable (any SpeakSkin) -> Void)?
        let onConfigApplied: (@Sendable (SpeakRuntimeConfig) -> Void)?

        func fire() {
            onSkinChange?(active)
            onConfigApplied?(config)
        }
    }

    private func applyRuntimeConfigLocked(_ config: SpeakRuntimeConfig) -> AppliedConfigCallbacks {
        controller.vault.setEncryptionEnabled(config.encrypt)
        controller.setCameraOverlayEnabled(config.cameraOverlay)
        controller.setPostProcessorConfig(config.postProcessorConfig)
        if let leaseCfg = try? OverlayLeaseConfig(ttlMs: config.overlayTTLMs) {
            controller.hardMute.updateLeaseConfig(leaseCfg)
        }
        return callbackLock.withLock {
            _latestConfig = config
            let selected = skinRegistry.applyConfig(config)
            let appearance = skinRegistry.overlayAppearanceSnapshot()
            controller.setCameraOverlayAppearance(
                skin: appearance.skinID.rawValue,
                biome: appearance.displayBiome,
                palette: appearance.palette.rawValue,
                reduceMotion: appearance.reduceMotion
            )
            controller.setActiveSkinID(selected.id.rawValue)
            return AppliedConfigCallbacks(
                active: selected,
                config: config,
                onSkinChange: _onSkinChange,
                onConfigApplied: _onConfigApplied
            )
        }
    }

    /// Hot-applies a validated `SpeakRuntimeConfig` snapshot to vault, lease TTL, skin registry, and callbacks.
    public func applyRuntimeConfig(_ config: SpeakRuntimeConfig) {
        applyRuntimeConfigLocked(config).fire()
    }

    /// Resets the stale `speak.skin` heal latch across session teardown/reconnect.
    internal func resetStaleSkinHealGuard() {
        callbackLock.withLock { _didAttemptStaleSkinHeal = false }
    }

    /// Self-heals a stale non-`"auto"` `speak.skin` value in `owod` back to `"auto"` once per stale observation.
    /// Logs and recovers cleanly on write failure (`RULE-025`) without retry-looping or blocking display sync.
    private func clearStaleSkinOverrideIfNeeded(_ config: SpeakRuntimeConfig) -> SpeakRuntimeConfig {
        guard config.skinOverride != nil else {
            callbackLock.withLock { _didAttemptStaleSkinHeal = false }
            return config
        }
        guard !isStandalone else { return config }
        let (writer, errHandler): ((@Sendable ([SpeakConfigEntry]) throws -> Void)?, (@Sendable (any Error) -> Void)?) =
            callbackLock.withLock {
                guard !_didAttemptStaleSkinHeal, let resolvedWriter = _configWriter ?? _globalConfigWriter else {
                    return (nil, nil)
                }
                _didAttemptStaleSkinHeal = true
                return (resolvedWriter, _onConfigRefreshError)
            }
        guard let writer else { return config }
        do {
            try writer([SpeakConfigEntry(key: "speak.skin", value: .string("auto"))])
            return config.clearingSkinOverride()
        } catch {
            errHandler?(error)
            return config
        }
    }

    /// Re-fetches `config.get` via the wired refresher, self-heals stale `speak.skin` if present,
    /// updates `0600` LKG on disk, and hot-applies live.
    @discardableResult
    public func refreshRuntimeConfig() throws -> SpeakRuntimeConfig {
        let (fresh, callbacks) = try configMutationLock.withLock {
            () throws -> (SpeakRuntimeConfig, AppliedConfigCallbacks) in
            guard let refresher = callbackLock.withLock({ _configRefresher }) else {
                throw OwoCtlError.invalidParams("no config refresher wired for config.changed reload")
            }
            let fetched = try refresher()
            let healed = clearStaleSkinOverrideIfNeeded(fetched)
            if let lkgConfigURL {
                try SpeakRuntimeConfig.saveLKG(healed, to: lkgConfigURL)
            }
            return (healed, applyRuntimeConfigLocked(healed))
        }
        callbacks.fire()
        return fresh
    }

    public static func isConfigChangedNotification(method: String, params: [String: JSONValue]) -> Bool {
        if method == "config.changed" {
            return true
        }
        if (method == "events.event" || method == "event.emit" || method == "events.emit"),
           params["topic"]?.stringValue == "config.changed" {
            return true
        }
        return false
    }

    /// Dispatches one incoming `WireEnvelope` and returns an optional response envelope (`nil` for notifications/pongs).
    public func handleEnvelope(_ envelope: WireEnvelope) -> WireEnvelope? {
        handleEnvelopeWithSideEffect(envelope).reply
    }

    private struct DispatchOutcome {
        let reply: WireEnvelope?
        let pendingStreamFD: (streamID: UInt32, fd: OwnedFileDescriptor)?
    }

    private func handleEnvelopeWithSideEffect(_ envelope: WireEnvelope) -> DispatchOutcome {
        switch envelope {
        case .ping(let tsMs):
            return DispatchOutcome(reply: .pong(tsMs: tsMs), pendingStreamFD: nil)
        case .req(let id, let method, let params):
            if method == "stream.open" {
                do {
                    let (result, streamID, ownedFD) = try openRmsShmStream(params: params)
                    return DispatchOutcome(
                        reply: .resOk(id: id, result: try JSONValue.fromEncodable(result)),
                        pendingStreamFD: (streamID, ownedFD)
                    )
                } catch let ctlErr as OwoCtlError {
                    return DispatchOutcome(
                        reply: .resErr(id: id, error: ErrorObject(code: ctlErr.errorCode, message: ctlErr.description, retryable: false)),
                        pendingStreamFD: nil
                    )
                } catch {
                    return DispatchOutcome(
                        reply: .resErr(id: id, error: ErrorObject(code: .internalError, message: String(describing: error), retryable: false)),
                        pendingStreamFD: nil
                    )
                }
            }
            do {
                let result = try dispatchRequest(method: method, params: params)
                return DispatchOutcome(reply: .resOk(id: id, result: result), pendingStreamFD: nil)
            } catch let permErr as SpeakPermissionDeniedError {
                return DispatchOutcome(
                    reply: .resErr(id: id, error: permErr.errorObject),
                    pendingStreamFD: nil
                )
            } catch let ctlErr as OwoCtlError {
                return DispatchOutcome(
                    reply: .resErr(id: id, error: ErrorObject(code: ctlErr.errorCode, message: ctlErr.description, retryable: false)),
                    pendingStreamFD: nil
                )
            } catch let muteErr as HardMuteError {
                return DispatchOutcome(
                    reply: .resErr(id: id, error: ErrorObject(code: .unavailable, message: muteErr.description, retryable: true)),
                    pendingStreamFD: nil
                )
            } catch {
                return DispatchOutcome(
                    reply: .resErr(id: id, error: ErrorObject(code: .internalError, message: String(describing: error), retryable: false)),
                    pendingStreamFD: nil
                )
            }
        case .notify(let method, _, _, let params):
            if Self.isConfigChangedNotification(method: method, params: params),
               callbackLock.withLock({ _configRefresher != nil }) {
                do {
                    _ = try refreshRuntimeConfig()
                } catch {
                    let errHandler = callbackLock.withLock { _onConfigRefreshError }
                    errHandler?(error)
                }
            }
            return DispatchOutcome(reply: nil, pendingStreamFD: nil)
        case .resOk, .resErr, .pong:
            return DispatchOutcome(reply: nil, pendingStreamFD: nil)
        }
    }

    /// Allocates and attaches an unlinked `0600` 4 KiB `rms.f32x32.v1` `shm` slot for `stream.open`.
    public func openRmsShmStream(
        params: [String: JSONValue]
    ) throws -> (result: SpeakStreamOpenResult, streamID: UInt32, fd: OwnedFileDescriptor) {
        let parsed = try SpeakStreamOpenParams.parse(from: params)
        guard parsed.serviceId == OwoCtlConstants.speakServiceID else {
            throw OwoCtlError.invalidParams("stream.open target service_id '\(parsed.serviceId)' does not match 'speak'")
        }
        guard parsed.transports.contains(.shm) else {
            throw OwoCtlError.invalidParams("rms stream requires 'shm' transport")
        }
        guard parsed.format == OwoCtlConstants.rmsShmFormat || parsed.purpose == "rms" || parsed.purpose == OwoCtlConstants.rmsShmFormat else {
            throw OwoCtlError.invalidParams("unsupported speak stream format '\(parsed.format)' (expected '\(OwoCtlConstants.rmsShmFormat)')")
        }
        if let maxBytes = parsed.maxBytes, maxBytes < UInt64(RmsShmSlot.totalBytes) {
            throw OwoCtlError.invalidParams("rms.f32x32.v1 shm requires at least \(RmsShmSlot.totalBytes) bytes")
        }
        let (slot, ownedFD) = try RmsShmSlot.createUnlinked(in: shmDirectory, totalBytes: RmsShmSlot.totalBytes)
        let streamID: UInt32 = callbackLock.withLock {
            let id = nextStreamID
            nextStreamID = (nextStreamID == UInt32.max) ? 1 : (nextStreamID + 1)
            return id
        }
        guard controller.attachRmsShmStream(streamID: streamID, slot: slot) else {
            throw OwoCtlError.invalidParams("maximum concurrent rms.f32x32.v1 shm streams (\(SpeakController.maxAttachedRmsStreams)) reached")
        }
        let res = SpeakStreamOpenResult(
            streamId: streamID,
            transport: .shm,
            kind: "shm",
            fdKind: .shm,
            format: OwoCtlConstants.rmsShmFormat,
            shmBytes: UInt64(slot.mappedBytes)
        )
        return (res, streamID, ownedFD)
    }

    public func dispatchRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
        let commandName: String
        let arguments: [String: JSONValue]
        var callContext: CallContext?

        if method == "service.call" {
            let call = try JSONValue.object(params).decode(ServiceCallParams.self)
            commandName = "\(call.serviceId).\(call.action)"
            arguments = call.arguments
            let stack = call.callStack + (call.callStack.contains(OwoCtlConstants.speakServiceID) ? [] : [OwoCtlConstants.speakServiceID])
            callContext = CallContext(callStack: stack, deadlineUnixMs: call.deadlineUnixMs)
        } else {
            commandName = method
            arguments = params
        }

        switch commandName {
        case "speak.capture":
            let req = try JSONValue.object(arguments).decode(CaptureRequest.self)
            let studioSnapshot: SpeakStudioCaptureSnapshot?
            if req.surface == SpeakOffscreenRenderer.studioPanelSurface {
                let (tab, cfg) = callbackLock.withLock { (_lastPanelTab, _latestConfig) }
                let dictations = (try? controller.vault.listRecords(kind: .dictation)) ?? []
                let meetings = (try? controller.vault.listRecords(kind: .meeting)) ?? []
                let snippets = (try? controller.vault.listSnippets()) ?? []
                let setupStatus = permissions?.snapshot()
                studioSnapshot = SpeakStudioCaptureSnapshot(
                    selectedTab: tab,
                    isPinned: false,
                    state: controller.currentState,
                    activeMeeting: controller.currentMeeting,
                    dictations: dictations.sorted { $0.createdAtMs > $1.createdAtMs },
                    meetings: meetings.sorted { $0.createdAtMs > $1.createdAtMs },
                    snippets: snippets.sorted { $0.updated_at_ms > $1.updated_at_ms },
                    config: cfg,
                    isNativeMinimalOnlyEnforced: skinRegistry.isNativeMinimalOnlyEnforced,
                    permissions: setupStatus?.permissions ?? SpeakPermissionsSnapshot.from(adapter: LiveMacTccOsAdapter()),
                    cameraExtensionStatus: setupStatus?.extensionStatus ?? .devBuildNoExtension
                )
            } else {
                studioSnapshot = nil
            }
            let res = try SpeakOffscreenRenderer.capture(
                request: req,
                skin: skinRegistry.currentSkin,
                state: controller.currentState,
                capturesRoot: capturesRoot,
                studioSnapshot: studioSnapshot
            )
            return try JSONValue.fromEncodable(res)

        case "speak.inject":
            let batch = try JSONValue.object(arguments).decode(SpeakInjectBatchParams.self)
            var preflightAudio: (@Sendable () throws -> Void)?
            if let guardRef = permissions {
                preflightAudio = { try guardRef.preflightAudioForRPC(action: "speak.inject") }
            }
            let report = try injector.inject(batch: batch, context: callContext, preflightAudio: preflightAudio)
            return try JSONValue.fromEncodable(report)

        case "speak.skin_set":
            guard let requested = arguments["skin"]?.stringValue else {
                throw OwoCtlError.invalidParams("speak.skin_set requires string 'skin'")
            }
            let normalized = requested.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            let targetBiome: String?
            if SpeakRuntimeConfig.supportedBiomes.contains(normalized) {
                targetBiome = normalized
            } else {
                switch normalized {
                case "native-minimal":
                    targetBiome = SpeakRuntimeConfig.defaultDisplayBiome
                case "pixel-biome":
                    let currentBiome = latestConfig.displayBiome
                    targetBiome = SpeakRuntimeConfig.isPixelBiome(currentBiome)
                        ? currentBiome
                        : SpeakRuntimeConfig.defaultPixelBiome
                case "auto":
                    targetBiome = nil
                default:
                    throw OwoCtlError.invalidParams(
                        "unsupported speak.skin_set value '\(requested)' (expected one of the 14 BiomePack slugs, 'native-minimal', 'pixel-biome', or 'auto')"
                    )
                }
            }

            if let targetBiome {
                _ = try applyGlobalDisplayBiome(targetBiome)
            } else {
                // "auto": clear stale speak.skin without altering global display.biome.
                let callbacks = try configMutationLock.withLock { () throws -> AppliedConfigCallbacks in
                    let standalone = isStandalone
                    let current = latestConfig
                    if !standalone, current.skinOverride != nil {
                        guard let writer = callbackLock.withLock({ _configWriter ?? _globalConfigWriter }) else {
                            throw OwoCtlError.ioError(context: "config.set", code: ENOTCONN, message: "owod config writer unavailable")
                        }
                        try writer([SpeakConfigEntry(key: "speak.skin", value: .string("auto"))])
                    }
                    let cleared = current.clearingSkinOverride()
                    if let lkgConfigURL, cleared != current {
                        try SpeakRuntimeConfig.saveLKG(cleared, to: lkgConfigURL)
                    }
                    return applyRuntimeConfigLocked(cleared)
                }
                callbacks.fire()
            }

            let active = skinRegistry.currentSkin
            let appearance = skinRegistry.overlayAppearanceSnapshot()
            return [
                "skin": .string(active.id.rawValue),
                "display_biome": .string(appearance.displayBiome),
                "display_mode": .string(active.displayMode),
                "native_minimal_only": .bool(appearance.isNativeMinimalOnlyEnforced),
            ]

        case "speak.panel_open":
            let parsedTab: SpeakPanelTab?
            if let rawTab = arguments["tab"]?.stringValue {
                guard let tab = SpeakPanelTab(rawValue: rawTab) else {
                    throw OwoCtlError.invalidParams("unsupported panel tab '\(rawTab)'")
                }
                parsedTab = tab
            } else if let tabVal = arguments["tab"], tabVal != .null {
                throw OwoCtlError.invalidParams("speak.panel_open 'tab' must be a string")
            } else {
                parsedTab = nil
            }
            let callback = callbackLock.withLock { () -> (@Sendable (SpeakPanelTab?) -> Void)? in
                if let parsedTab {
                    _lastPanelTab = parsedTab
                }
                return _onPanelOpen
            }
            callback?(parsedTab)
            return [
                "open": .bool(true),
                "tab": parsedTab.map { .string($0.rawValue) } ?? .null,
            ]

        case "speak.panel_close":
            let callback = callbackLock.withLock { _onPanelClose }
            callback?()
            return ["open": .bool(false)]

        case "speak.camera_status", "camera.status":
            return try currentCameraStatusPayload()

        case "speak.request_permission":
            let allowedKeys: Set<String> = ["permission", "mode"]
            guard !arguments.isEmpty,
                  arguments.keys.allSatisfy({ allowedKeys.contains($0) }),
                  let rawPerm = arguments["permission"]?.stringValue,
                  let target = SpeakSetupTarget(rawValue: rawPerm)
            else {
                throw OwoCtlError.invalidParams("Expected valid 'permission' target (microphone, speech, camera, accessibility, camera_extension)")
            }
            let mode: SpeakPermissionMode
            if let rawModeVal = arguments["mode"], rawModeVal != .null {
                guard let rawMode = rawModeVal.stringValue, let parsedMode = SpeakPermissionMode(rawValue: rawMode) else {
                    throw OwoCtlError.invalidParams("Unsupported permission mode (expected auto, prompt, open_settings, or recheck)")
                }
                mode = parsedMode
            } else {
                mode = .auto
            }
            guard let permissions, permissions.guiCapable else {
                throw OwoCtlError.invalidParams("Open the Speak app to request permissions")
            }
            let reply = try permissions.requestPermission(target, mode: mode)
            publishPermissionsSnapshot()
            return reply

        case "speak.setup_request":
            guard arguments.count == 1, let raw = arguments["target"]?.stringValue,
                  let target = SpeakSetupTarget(rawValue: raw) else {
                throw OwoCtlError.invalidParams("Expected one valid setup target")
            }
            guard let permissions, permissions.guiCapable else {
                throw OwoCtlError.invalidParams("Open the Speak app to request permissions")
            }
            try permissions.requestSetup(target)
            publishPermissionsSnapshot()
            return ["requested": .string(target.rawValue)]

        case "speak.camera_overlay_set", "camera.overlay_set":
            guard let enabled = arguments["enabled"]?.boolValue else {
                throw OwoCtlError.invalidParams("speak.camera_overlay_set requires boolean 'enabled'")
            }
            if enabled {
                try permissions?.preflightCameraForRPC(action: "speak.camera_overlay_set")
            }
            _ = try applyLocalUserSetting(key: "speak.camera_overlay", value: .bool(enabled))
            let camCallback = callbackLock.withLock { _onCameraOverlayChanged }
            camCallback?(enabled)
            return try currentCameraStatusPayload()

        case "speak.dictation_start", "dictation.start":
            try permissions?.preflightAudioForRPC(action: "speak.dictation_start")
            return try controller.handleServiceCall(command: commandName, arguments: arguments, context: callContext)

        case "speak.dictation_toggle", "dictation.toggle":
            let guardRef = permissions
            let outcome = try controller.toggleDictationWithOutcome(
                activeTarget: arguments["active_target"]?.stringValue,
                language: arguments["language"]?.stringValue ?? "en",
                overrideText: arguments["override_text"]?.stringValue,
                context: callContext,
                preflightStart: {
                    try guardRef?.preflightAudioForRPC(action: "speak.dictation_toggle")
                }
            )
            switch outcome {
            case .started(let lease):
                return [
                    "toggled_to": .string("listening"),
                    "state": .string(controller.currentState.kindName),
                    "lease_id": .string(lease.leaseId),
                    "ttl_ms": JSONValue.fromUInt64(lease.ttlMs),
                    "audio_policy": .string(lease.audioPolicy),
                ]
            case .stopped(let rec):
                var payload = try JSONValue.fromEncodable(rec)
                payload["toggled_to"] = .string("done")
                payload["state"] = .string(controller.currentState.kindName)
                return payload
            }

        case "speak.meeting_start", "meeting.start":
            try permissions?.preflightAudioForRPC(action: "speak.meeting_start")
            return try controller.handleServiceCall(command: commandName, arguments: arguments, context: callContext)

        default:
            return try controller.handleServiceCall(command: commandName, arguments: arguments, context: callContext)
        }
    }

    private func currentCameraStatusPayload() throws -> [String: JSONValue] {
        let cfg = latestConfig
        let appearance = skinRegistry.overlayAppearanceSnapshot()
        let overlayState = CameraOverlayState.from(
            speakState: controller.currentState,
            activeMeeting: controller.currentMeeting,
            enabled: cfg.cameraOverlay,
            skin: appearance.skinID.rawValue,
            biome: appearance.displayBiome,
            palette: appearance.palette.rawValue,
            reduceMotion: appearance.reduceMotion,
            nativeMinimalOnly: appearance.isNativeMinimalOnlyEnforced
        )
        var payload = try JSONValue.fromEncodable(overlayState)
        payload["native_minimal_only"] = .bool(appearance.isNativeMinimalOnlyEnforced)
        payload["setup"] = permissions.map { .object($0.cameraStatusPayload()) } ?? .null
        return payload
    }

    /// Runs the `owod.sock` serve loop cleanly across poll/idle intervals until EOF or `maxRequests`.
    /// Defaults to infinite blocking (`-1`) when `onIdleTick == nil` so idle daemons wake at 0 Hz.
    public func serve(
        on session: OwoSpeakCtlSession<UnixSocketStream>,
        maxRequests: Int? = nil,
        pollIntervalMs: Int32? = nil,
        onIdleTick: (@Sendable () -> Void)? = nil
    ) throws {
        let effectivePollIntervalMs: Int32 = pollIntervalMs ?? (onIdleTick == nil ? -1 : 50)
        inboundPublishQueue?.enterServeThread(Thread.current)
        defer {
            inboundPublishQueue?.leaveServeThread(Thread.current)
        }
        var handled = 0
        while maxRequests.map({ handled < $0 }) ?? true {
            inboundPublishQueue?.drain(on: session)
            let incoming: WireFrame?
            do {
                incoming = try session.waitForNextFrameOrWake(
                    timeoutMs: effectivePollIntervalMs,
                    wakePipe: inboundPublishQueue?.wakePipe
                )
            } catch OwoCtlError.timeout {
                inboundPublishQueue?.drain(on: session)
                onIdleTick?()
                continue
            } catch OwoCtlError.ioError(_, let code, _) where code == ECONNRESET || code == EPIPE || code == EBADF {
                break
            } catch OwoCtlError.invalidFrame(let msg) where msg.contains("unexpected EOF") {
                break
            }

            inboundPublishQueue?.drain(on: session)
            guard let incoming else {
                onIdleTick?()
                continue
            }

            switch incoming {
            case .inband:
                onIdleTick?()
            case .control(let envelope):
                if case .notify(let method, _, _, let params) = envelope, method == "stream.open" {
                    handleIncomingStreamOpenNotify(params: params, on: session)
                    onIdleTick?()
                    continue
                }
                let outcome = handleEnvelopeWithSideEffect(envelope)
                if let reply = outcome.reply {
                    try session.sendEnvelope(reply)
                    if let pending = outcome.pendingStreamFD {
                        try session.sendStreamFD(streamID: pending.streamID, fd: pending.fd.fd)
                    }
                    handled += 1
                }
                inboundPublishQueue?.drain(on: session)
                onIdleTick?()
            }
        }
    }

    /// Receives a hub-brokered `stream.open` `SCM_RIGHTS` FD from `owod` (matching `owo-buddyd/src/service.rs`).
    private func handleIncomingStreamOpenNotify(
        params: [String: JSONValue],
        on session: OwoSpeakCtlSession<UnixSocketStream>
    ) {
        guard let rawStreamID = params["stream_id"]?.uint64Value,
              let expectedStreamID = UInt32(exactly: rawStreamID)
        else {
            return
        }
        let expectedKind = SpeakStreamFdKind(rawValue: params["fd_kind"]?.stringValue ?? "shm") ?? .shm
        do {
            let (tagStreamID, ownedFD) = try session.recvStreamFD(expectedKind: expectedKind)
            guard tagStreamID == expectedStreamID, expectedKind == .shm else { return }
            let slot = try RmsShmSlot.mapFromFD(ownedFD.fd, writable: true)
            _ = controller.attachRmsShmStream(streamID: expectedStreamID, slot: slot)
        } catch {
            let errHandler = callbackLock.withLock { _onConfigRefreshError }
            errHandler?(error)
        }
    }
}

/// Serializes `state.publish` calls onto the single `serve` thread owning `inbound` (required by `owod` `is_live_owner`
/// session verification) while waking the poll loop via `OwoKit.WakePipe` so zero concurrent thread sharing occurs.
fileprivate final class InboundPublishQueue: @unchecked Sendable {
    private struct Item {
        let id: UInt64
        let params: StatePublishParams
        let isAsync: Bool
        let completion: (@Sendable (Result<Void, Error>) -> Void)?
    }

    private let lock = NSLock()
    private var nextID: UInt64 = 1
    private var items: [Item] = []
    private var serveThread: Thread?
    let wakePipe: WakePipe

    init() throws {
        self.wakePipe = try WakePipe()
    }

    func enterServeThread(_ thread: Thread) {
        lock.withLock { serveThread = thread }
    }

    func leaveServeThread(_ thread: Thread) {
        let leftover: [Item] = lock.withLock {
            if serveThread === thread {
                serveThread = nil
            }
            let out = items
            items.removeAll(keepingCapacity: false)
            return out
        }
        let err = OwoCtlError.ioError(context: "state.publish", code: ENOTCONN, message: "inbound serve loop stopped")
        for item in leftover {
            item.completion?(.failure(err))
        }
    }

    func failAllPending(_ error: Error) {
        let leftover: [Item] = lock.withLock {
            let out = items
            items.removeAll(keepingCapacity: false)
            return out
        }
        for item in leftover {
            item.completion?(.failure(error))
        }
    }

    func enqueueAsync(
        params: StatePublishParams,
        sessionProvider: () -> OwoSpeakCtlSession<UnixSocketStream>?,
        onError: (@Sendable (any Error) -> Void)?
    ) {
        guard let session = sessionProvider() else { return }
        let shouldRunDirect: Bool = lock.withLock {
            if let active = serveThread, active === Thread.current {
                return true
            }
            // Keep only the latest async snapshot per key so offline/pre-serve queues stay bounded.
            items.removeAll { $0.isAsync && $0.params.key == params.key }
            let id = nextID
            nextID &+= 1
            items.append(Item(id: id, params: params, isAsync: true, completion: { result in
                if case .failure(let err) = result {
                    onError?(err)
                }
            }))
            if items.count > 64, let oldestAsync = items.firstIndex(where: \.isAsync) {
                items.remove(at: oldestAsync)
            }
            return false
        }
        if shouldRunDirect {
            do {
                try session.publishState(params)
            } catch {
                onError?(error)
            }
            return
        }
        wakePipe.signal()
    }

    func executeSync(
        params: StatePublishParams,
        sessionProvider: () -> OwoSpeakCtlSession<UnixSocketStream>?
    ) throws {
        let sem = DispatchSemaphore(value: 0)
        let box = SyncResultBox()

        enum SyncPlan {
            case runDirect
            case waitQueued(id: UInt64)
        }

        // Atomically check `serveThread` and enqueue under a single lock so `leaveServeThread` cannot race.
        let plan: SyncPlan = lock.withLock {
            guard let active = serveThread else { return .runDirect }
            if active === Thread.current { return .runDirect }
            let id = nextID
            nextID &+= 1
            items.append(Item(id: id, params: params, isAsync: false, completion: { result in
                box.set(result)
                sem.signal()
            }))
            return .waitQueued(id: id)
        }

        switch plan {
        case .runDirect:
            guard let session = sessionProvider() else {
                throw OwoCtlError.ioError(context: "state.publish", code: ENOTCONN, message: "owod disconnected")
            }
            try session.publishState(params)
        case .waitQueued(let itemID):
            wakePipe.signal()
            if sem.wait(timeout: .now() + .seconds(5)) == .timedOut {
                lock.withLock {
                    items.removeAll { $0.id == itemID }
                }
                throw OwoCtlError.timeout("state.publish timed out waiting for inbound serve loop")
            }
            if let outcome = box.get() {
                try outcome.get()
            }
        }
    }

    func drain(on session: OwoSpeakCtlSession<UnixSocketStream>) {
        let batch: [Item] = lock.withLock {
            guard !items.isEmpty else { return [] }
            let out = items
            items.removeAll(keepingCapacity: true)
            return out
        }
        for item in batch {
            do {
                try session.publishState(item.params)
                item.completion?(.success(()))
            } catch {
                item.completion?(.failure(error))
            }
        }
    }
}

private final class SyncResultBox: @unchecked Sendable {
    private let lock = NSLock()
    private var result: Result<Void, Error>?
    func set(_ value: Result<Void, Error>) { lock.withLock { result = value } }
    func get() -> Result<Void, Error>? { lock.withLock { result } }
}

/// RPC transport adapter routing `state.publish` through `InboundPublishQueue` so no background thread
/// ever shares `inbound` concurrently with the `serve` loop.
private final class InboundQueuedStateTransport: OwoSpeakRPCTransport, @unchecked Sendable {
    private let bridge: SpeakSessionBridge
    private let queue: InboundPublishQueue

    init(bridge: SpeakSessionBridge, queue: InboundPublishQueue) {
        self.bridge = bridge
        self.queue = queue
    }

    func sendRequest(method: String, params: [String: JSONValue]) throws -> [String: JSONValue] {
        if method == "state.publish" {
            let parsed = try JSONValue.object(params).decode(StatePublishParams.self)
            try queue.executeSync(params: parsed) { bridge.inbound }
            return ["ok": .bool(true)]
        }
        guard let session = bridge.inbound ?? bridge.outbound else {
            throw OwoCtlError.ioError(context: method, code: ENOTCONN, message: "owod session disconnected")
        }
        return try session.sendRequest(method: method, params: params)
    }
}

/// Thread-safe holder enabling atomic live swap of `owod` sessions across `ReconnectMachine` reconnects.
private final class SpeakSessionBridge: @unchecked Sendable {
    private let lock = NSLock()
    private var _inbound: OwoSpeakCtlSession<UnixSocketStream>?
    private var _outbound: OwoSpeakCtlSession<UnixSocketStream>?
    private var _hello: HelloResult?
    private var _registration: RegisterResult?

    init(
        inbound: OwoSpeakCtlSession<UnixSocketStream>?,
        outbound: OwoSpeakCtlSession<UnixSocketStream>?,
        hello: HelloResult?,
        registration: RegisterResult?
    ) {
        self._inbound = inbound
        self._outbound = outbound
        self._hello = hello
        self._registration = registration
    }

    var inbound: OwoSpeakCtlSession<UnixSocketStream>? { lock.withLock { _inbound } }
    var outbound: OwoSpeakCtlSession<UnixSocketStream>? { lock.withLock { _outbound } }
    var hello: HelloResult? { lock.withLock { _hello } }
    var registration: RegisterResult? { lock.withLock { _registration } }

    func replace(
        inbound: OwoSpeakCtlSession<UnixSocketStream>?,
        outbound: OwoSpeakCtlSession<UnixSocketStream>?,
        hello: HelloResult?,
        registration: RegisterResult?
    ) {
        let old = lock.withLock { () -> (OwoSpeakCtlSession<UnixSocketStream>?, OwoSpeakCtlSession<UnixSocketStream>?) in
            let prev = (_inbound, _outbound)
            _inbound = inbound
            _outbound = outbound
            _hello = hello
            _registration = registration
            return prev
        }
        old.0?.close()
        if old.1 !== old.0 {
            old.1?.close()
        }
    }
}

/// Live or standalone assembled OwO Speak daemon stack with live `ReconnectMachine` session reattachment.
public final class SpeakDaemonStack: @unchecked Sendable {
    private let sessionBridge: SpeakSessionBridge
    private let inboundPublishQueue: InboundPublishQueue
    private let dynamicBroker: DynamicHardwareOverlayBroker
    private let lkgConfigURL: URL
    private let onStartupWarning: (@Sendable (String) -> Void)?
    private let uiClientLock = NSLock()
    private var uiClient: OwoSpeakCtlSession<UnixSocketStream>?

    public let resolvedSocketPath: String
    public let initialConfig: SpeakRuntimeConfig
    public let rmsShmSlot: RmsShmSlot
    public let controller: SpeakController
    public let coordinator: SpeakInteractionCoordinator
    public let skinRegistry: SpeakSkinRegistry
    public let dispatcher: SpeakServiceDispatcher

    fileprivate init(
        sessionBridge: SpeakSessionBridge,
        inboundPublishQueue: InboundPublishQueue,
        dynamicBroker: DynamicHardwareOverlayBroker,
        resolvedSocketPath: String,
        lkgConfigURL: URL,
        onStartupWarning: (@Sendable (String) -> Void)?,
        initialConfig: SpeakRuntimeConfig,
        rmsShmSlot: RmsShmSlot,
        controller: SpeakController,
        coordinator: SpeakInteractionCoordinator,
        skinRegistry: SpeakSkinRegistry,
        dispatcher: SpeakServiceDispatcher
    ) {
        self.sessionBridge = sessionBridge
        self.inboundPublishQueue = inboundPublishQueue
        self.dynamicBroker = dynamicBroker
        self.resolvedSocketPath = resolvedSocketPath
        self.lkgConfigURL = lkgConfigURL
        self.onStartupWarning = onStartupWarning
        self.initialConfig = initialConfig
        self.rmsShmSlot = rmsShmSlot
        self.controller = controller
        self.coordinator = coordinator
        self.skinRegistry = skinRegistry
        self.dispatcher = dispatcher
    }

    public var inboundSession: OwoSpeakCtlSession<UnixSocketStream>? { sessionBridge.inbound }
    public var outboundSession: OwoSpeakCtlSession<UnixSocketStream>? { sessionBridge.outbound }
    public var hello: HelloResult? { sessionBridge.hello }
    public var registration: RegisterResult? { sessionBridge.registration }
    public var isStandalone: Bool { inboundSession == nil }

    /// Closes active `owod` sessions, clears attached RMS streams, and falls back to standalone local overlay leases until reconnected.
    public func detachSessions() {
        controller.detachAllRmsShmStreams()
        inboundPublishQueue.failAllPending(
            OwoCtlError.ioError(context: "state.publish", code: ENOTCONN, message: "owod disconnected")
        )
        dynamicBroker.setLiveBroker(nil)
        sessionBridge.replace(inbound: nil, outbound: nil, hello: nil, registration: nil)
        closeUIClient()
        dispatcher.resetStaleSkinHealGuard()
        dispatcher.resetAuthPermReportGuard()
    }

    /// Issues a Tier 5 UI `service.call` through one persistent `role=client` session.
    public func callAsUIClient(_ request: ServiceCallParams) throws -> [String: JSONValue] {
        let session = try uiClientLock.withLock { () throws -> OwoSpeakCtlSession<UnixSocketStream> in
            if let uiClient, !uiClient.isPoisoned {
                return uiClient
            }
            uiClient?.close()
            let connected = try OwoSpeakCtlSession<UnixSocketStream>.connect(
                path: resolvedSocketPath,
                timeoutMs: request.timeoutMs ?? 5_000
            )
            let identity = ClientIdentity(
                serviceId: nil,
                version: OwoCtlConstants.runtimeVersion,
                pid: UInt32(ProcessInfo.processInfo.processIdentifier),
                instanceId: "speak-ui-\(UUID().uuidString.prefix(8).lowercased())"
            )
            _ = try connected.handshake(HelloParams(role: .client, client: identity))
            uiClient = connected
            return connected
        }
        return try session.callService(request)
    }

    private func closeUIClient() {
        uiClientLock.withLock {
            uiClient?.close()
            uiClient = nil
        }
    }

    /// Attempts a full `owod` reconnect on one product session (`hello` -> `config.get` -> `events.subscribe` -> `service.register`),
    /// advancing `ReconnectMachine` and halting fail-closed on host-security violations.
    public func reconnectToOwod(
        socketPath: String? = nil,
        machine: inout ReconnectMachine
    ) throws -> (inbound: OwoSpeakCtlSession<UnixSocketStream>, hello: HelloResult, registration: RegisterResult) {
        guard !machine.isSecurityHalted else {
            throw OwoCtlError.peerAuth("reconnect halted due to prior security violation")
        }
        let targetPath = socketPath ?? resolvedSocketPath
        machine.onConnectStart()
        do {
            let connected = try SpeakDaemonBootstrap.connectSessions(
                socketPath: targetPath,
                lkgConfigURL: lkgConfigURL,
                onTransportConnected: { machine.onTransportConnected() },
                onStartupWarning: onStartupWarning
            )
            machine.onHandshakeComplete()
            sessionBridge.replace(
                inbound: connected.inbound,
                outbound: connected.outbound,
                hello: connected.hello,
                registration: connected.registration
            )
            let stateTransport = InboundQueuedStateTransport(bridge: sessionBridge, queue: inboundPublishQueue)
            let liveBroker = OwoCtlHardwareOverlayBroker(
                transport: connected.inbound,
                stateTransport: stateTransport,
                onFallbackWarning: onStartupWarning
            )
            dynamicBroker.setLiveBroker(liveBroker)
            dispatcher.resetStaleSkinHealGuard()
            dispatcher.resetAuthPermReportGuard()
            dispatcher.applyRuntimeConfig(connected.config)
            controller.republishCurrentState()
            dispatcher.publishPermissionsSnapshot()
            return (connected.inbound, connected.hello, connected.registration)
        } catch let ctlErr as OwoCtlError {
            _ = machine.onError(ctlErr)
            throw ctlErr
        } catch {
            _ = machine.onFailure()
            throw error
        }
    }

    public func close() {
        coordinator.stop()
        detachSessions()
    }
}

/// Bootstraps `OwO Speak` against `owod.sock` (hydrating `config.get`, persisting `0600` LKG, subscribing to
/// `config.changed`, and registering `AbilityManifest` v2 via `OwoCtlSwift`) or falls back cleanly to standalone
/// LKG mode when `owod.sock` is absent (`ENOENT`/`ECONNREFUSED`), while staying strictly fail-closed on
/// symlink/mode tampering.
///
/// Defaults `--window` to live on-device audio (`AVAudioEngineCaptureSource` + `AppleOnDeviceASREngine`) unless
/// `--fixture-audio` or `--xpc-asr` is passed, while keeping `--headless` deterministic on fixture audio + XPC.
public enum SpeakDaemonBootstrap {
    /// Outbound socket timeout strictly above all `owod` RPC timeouts (`auth.perm_report`: 2s, `hw.*`: 3s).
    public static let outboundSocketTimeoutMs: UInt64 = 10_000

    fileprivate struct ConnectedSessions {
        let inbound: OwoSpeakCtlSession<UnixSocketStream>
        let outbound: OwoSpeakCtlSession<UnixSocketStream>
        let hello: HelloResult
        let registration: RegisterResult
        let config: SpeakRuntimeConfig
    }

    fileprivate static func connectSessions(
        socketPath: String,
        lkgConfigURL: URL,
        onTransportConnected: () -> Void = {},
        onStartupWarning: (@Sendable (String) -> Void)?
    ) throws -> ConnectedSessions {
        let inbound = try OwoSpeakCtlSession<UnixSocketStream>.connect(path: socketPath)
        onTransportConnected()
        do {
            let helloRes = try inbound.handshake(.speakDefault())

            // Hydrate config and subscribe BEFORE `service.register` so inbound `service.call` never races startup RPCs.
            let localLKG = try SpeakRuntimeConfig.loadLKG(from: lkgConfigURL)
            let rawRemoteConfig: [String: JSONValue]?
            let fetchedConfig: SpeakRuntimeConfig
            do {
                let raw = try inbound.fetchRawConfig(file: "config")
                rawRemoteConfig = raw
                fetchedConfig = SpeakRuntimeConfig.parse(fromConfigResult: raw)
            } catch OwoCtlError.remoteError {
                rawRemoteConfig = nil
                fetchedConfig = localLKG ?? .defaultConfig
            }
            do {
                _ = try inbound.subscribeEvents(EventSubscribeParams(topics: ["config.changed"]))
            } catch {
                onStartupWarning?("Warning: owo-speak failed to subscribe to config.changed: \(error)")
            }

            let manifest = SpeakController.buildAbilityManifest()
            let reg = try inbound.register(.speakDefault(abilities: manifest))

            // First-connect reconciliation & stale `speak.skin` self-heal run AFTER `service.register`
            // (owod requires registered role=product for config.set). They execute as separate RPCs so
            // rejecting a legacy `speak.skin` key never blocks seeding user standalone settings, and
            // transport/framing errors propagate fail-closed to abort the broken session.
            var hydratedConfig: SpeakRuntimeConfig
            if let rawRemoteConfig {
                if let localLKG, !localLKG.standaloneDirtyKeys.isEmpty {
                    let plan = SpeakRuntimeConfig.reconcileStandalone(localLKG: localLKG, remoteConfigResult: rawRemoteConfig)
                    if !plan.entriesToSeed.isEmpty {
                        do {
                            _ = try inbound.setConfigEntries(plan.entriesToSeed)
                            hydratedConfig = plan.mergedConfig
                        } catch OwoCtlError.remoteError(let errObj) {
                            onStartupWarning?("Warning: owo-speak failed to seed standalone settings to owod: \(errObj.message)")
                            hydratedConfig = plan.mergedConfig.withStandaloneDirtyKeys(plan.entriesToSeed.map(\.key))
                        }
                    } else {
                        hydratedConfig = plan.mergedConfig
                    }
                } else {
                    hydratedConfig = fetchedConfig
                }
                if hydratedConfig.skinOverride != nil {
                    do {
                        _ = try inbound.setConfigEntries([SpeakConfigEntry(key: "speak.skin", value: .string("auto"))])
                        hydratedConfig = hydratedConfig.clearingSkinOverride()
                    } catch OwoCtlError.remoteError(let errObj) {
                        onStartupWarning?("Warning: owo-speak failed to clear stale speak.skin in owod: \(errObj.message)")
                    }
                }
                try SpeakRuntimeConfig.saveLKG(hydratedConfig, to: lkgConfigURL)
            } else {
                hydratedConfig = fetchedConfig
            }

            // One full-duplex product session owns inbound `service.call` and outbound RPCs.
            return ConnectedSessions(
                inbound: inbound,
                outbound: inbound,
                hello: helloRes,
                registration: reg,
                config: hydratedConfig
            )
        } catch {
            inbound.close()
            throw error
        }
    }

    public static func build(
        options: SpeakCLIOptions,
        socketPath: String? = nil,
        vaultRoot: URL? = nil,
        lkgConfigURL: URL? = nil,
        keyStore: any KeyStore = DataProtectionKeychainKeyStore(),
        environment: [String: String] = ProcessInfo.processInfo.environment,
        xpcServiceName: String = SpeakXPCClient.defaultServiceName,
        onStatePublishError: (@Sendable (any Error) -> Void)? = nil,
        onStartupWarning: (@Sendable (String) -> Void)? = nil,
        asrEngineFactory: ((SpeakRuntimeConfig) throws -> any ASREngine)? = nil
    ) throws -> SpeakDaemonStack {
        let resolvedSockPath = try socketPath ?? SpeakPathPolicy.resolveSocketPath(environment: environment)
        let resolvedLKGURL = lkgConfigURL
            ?? vaultRoot?.appendingPathComponent("lkg-config.json", isDirectory: false)
            ?? SpeakRuntimeConfig.defaultLKGURL(environment: environment)

        var connected: ConnectedSessions?
        let runtimeConfig: SpeakRuntimeConfig

        do {
            let sessions = try connectSessions(
                socketPath: resolvedSockPath,
                lkgConfigURL: resolvedLKGURL,
                onStartupWarning: onStartupWarning
            )
            connected = sessions
            runtimeConfig = sessions.config
        } catch OwoCtlError.ioError(_, let code, _) where code == ENOENT || code == ECONNREFUSED {
            // Standalone LKG fallback when `owod.sock` does not exist or no listener is active.
            // Symlink and permission violations from `verifySocketFile` are NEVER caught here (fail closed).
            runtimeConfig = try SpeakRuntimeConfig.loadLKG(from: resolvedLKGURL) ?? .defaultConfig
        }

        do {
            let clock = SystemUptimeClock()
            let useLiveCapture = options.useLiveAudio && !options.useFixtureAudio
            let useAppleOnDeviceASR = options.useLiveAudio && !options.useXpcAsr
            let fixtureAudio = useLiveCapture ? nil : FixtureAudioCaptureSource()
            let audioSource: any AudioCaptureSource = useLiveCapture
                ? AVAudioEngineCaptureSource()
                : (fixtureAudio ?? FixtureAudioCaptureSource())

            let vault = try SpeakVault(
                rootDirectory: vaultRoot,
                encrypt: runtimeConfig.encrypt,
                keyStore: keyStore
            )
            let shmDir = vault.rootDirectory.appendingPathComponent("shm", isDirectory: true)
            let (rmsSlot, _) = try RmsShmSlot.createUnlinked(in: shmDir)

            let sessionBridge = SpeakSessionBridge(
                inbound: connected?.inbound,
                outbound: connected?.outbound,
                hello: connected?.hello,
                registration: connected?.registration
            )
            let inboundPublishQueue = try InboundPublishQueue()
            let stateTransport = InboundQueuedStateTransport(bridge: sessionBridge, queue: inboundPublishQueue)
            let initialLiveBroker = connected.map {
                OwoCtlHardwareOverlayBroker(
                    transport: $0.inbound,
                    stateTransport: stateTransport,
                    onFallbackWarning: onStartupWarning
                )
            }
            let dynamicBroker = DynamicHardwareOverlayBroker(live: initialLiveBroker)
            let leaseCfg = try OverlayLeaseConfig(ttlMs: runtimeConfig.overlayTTLMs)
            let hardMute = HardMuteCoordinator(broker: dynamicBroker, clock: clock, config: leaseCfg)

            let asrEngine: any ASREngine
            if let asrEngineFactory {
                asrEngine = try asrEngineFactory(runtimeConfig)
            } else if useAppleOnDeviceASR {
                asrEngine = AppleOnDeviceASREngine()
            } else {
                asrEngine = SpeakXPCClient(
                    mode: .liveXPC(serviceName: xpcServiceName),
                    computeUnitsName: runtimeConfig.computeUnits,
                    timeoutSeconds: 15.0
                )
            }

            let statePublisher: @Sendable (StatePublishParams) -> Void = { params in
                inboundPublishQueue.enqueueAsync(
                    params: params,
                    sessionProvider: { sessionBridge.inbound },
                    onError: onStatePublishError
                )
            }

            let controller = SpeakController(
                vault: vault,
                hardMute: hardMute,
                audioSource: audioSource,
                asrEngine: asrEngine,
                clock: clock,
                rmsShmSlot: rmsSlot,
                statePublisher: statePublisher
            )

            let skinGuard = SpeakSkinGuard(runtimeNativeMinimalOnly: options.nativeMinimalOnly, environment: environment)
            let explicitOverride = options.skinWasExplicit ? options.skin : nil
            let skinRegistry = SpeakSkinRegistry(
                initialSkin: explicitOverride,
                initialBiome: options.biome ?? runtimeConfig.displayBiome,
                initialPalette: options.palette ?? runtimeConfig.displayPalette,
                reduceMotion: runtimeConfig.reduceMotion,
                skinGuard: skinGuard
            )
            _ = skinRegistry.setConfigNativeMinimalOnly(runtimeConfig.nativeMinimalOnly)
            controller.setActiveSkinID(skinRegistry.currentSkin.id.rawValue)

            let coordinator = SpeakInteractionCoordinator(controller: controller)
            let injector = SpeakInputInjector(
                coordinator: coordinator,
                skinRegistry: skinRegistry,
                fixtureAudio: fixtureAudio
            )
            let refresher: @Sendable () throws -> SpeakRuntimeConfig = {
                guard let session = sessionBridge.inbound else {
                    throw OwoCtlError.ioError(context: "config.get", code: ENOTCONN, message: "owod disconnected")
                }
                return try session.fetchConfig(file: "config")
            }
            let configWriter: @Sendable ([SpeakConfigEntry]) throws -> Void = { entries in
                guard let session = sessionBridge.inbound else {
                    throw OwoCtlError.ioError(context: "config.set", code: ENOTCONN, message: "owod disconnected")
                }
                _ = try session.setConfigEntries(entries)
            }
            let globalConfigWriter: @Sendable ([SpeakConfigEntry]) throws -> Void = { entries in
                guard let session = sessionBridge.inbound else {
                    throw OwoCtlError.ioError(context: "config.set", code: ENOTCONN, message: "owod disconnected")
                }
                _ = try session.setGlobalConfigEntries(entries)
            }
            let authPermReporter: @Sendable ([String: JSONValue]) throws -> Void = { arguments in
                guard let session = sessionBridge.inbound else {
                    throw OwoCtlError.ioError(context: "auth.perm_report", code: ENOTCONN, message: "owod disconnected")
                }
                let params = ServiceCallParams(
                    serviceId: AuthPermReport.serviceId,
                    action: AuthPermReport.action,
                    arguments: arguments,
                    timeoutMs: 2_000,
                    callStack: [OwoCtlConstants.speakServiceID]
                )
                _ = try session.callService(params)
            }
            let authReportQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.auth-perm-report", qos: .utility)
            let dispatcher = SpeakServiceDispatcher(
                controller: controller,
                skinRegistry: skinRegistry,
                injector: injector,
                lkgConfigURL: resolvedLKGURL,
                shmDirectory: shmDir,
                configRefresher: refresher,
                configWriter: configWriter,
                globalConfigWriter: globalConfigWriter,
                authPermReporter: authPermReporter,
                authReportQueue: authReportQueue,
                onStatePublishError: onStatePublishError,
                isStandaloneProvider: { sessionBridge.inbound == nil },
                initialConfig: runtimeConfig
            )
            dispatcher.inboundPublishQueue = inboundPublishQueue
            coordinator.setConfigProvider { [weak dispatcher] in
                dispatcher?.latestConfig ?? .defaultConfig
            }

            return SpeakDaemonStack(
                sessionBridge: sessionBridge,
                inboundPublishQueue: inboundPublishQueue,
                dynamicBroker: dynamicBroker,
                resolvedSocketPath: resolvedSockPath,
                lkgConfigURL: resolvedLKGURL,
                onStartupWarning: onStartupWarning,
                initialConfig: runtimeConfig,
                rmsShmSlot: rmsSlot,
                controller: controller,
                coordinator: coordinator,
                skinRegistry: skinRegistry,
                dispatcher: dispatcher
            )
        } catch {
            connected?.inbound.close()
            throw error
        }
    }
}
