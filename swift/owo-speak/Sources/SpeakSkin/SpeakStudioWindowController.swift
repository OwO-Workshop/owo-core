import AppKit
import CoreGraphics
import Foundation
import OwoKit
import OwoSpeakCore
import SpeakCameraContract

extension CameraExtensionStatus {
    func label(permissions: SpeakPermissionsSnapshot) -> String {
        switch self {
        case .active: return permissions.cameraGranted ? "Available" : "Camera access needed"
        case .needsApproval: return "Approval needed"
        case .notInstalled: return permissions.cameraGranted ? "Not Installed" : "Allow camera first"
        case .unsupportedLocation: return "Move app to /Applications"
        case .devBuildNoExtension: return "Install full app in /Applications"
        case .activating: return "Waiting for camera"
        case .activationFailed: return "Could not activate"
        case .restartRequired: return "Restart Mac"
        }
    }
}

/// Immutable snapshot of Studio Window state used by offscreen `surface: "speak-panel"` PNG capture.
public struct SpeakStudioCaptureSnapshot: Sendable, Equatable {
    public let selectedTab: SpeakPanelTab
    public let isPinned: Bool
    public let state: SpeakState
    public let activeMeeting: MeetingSession?
    public let dictations: [SpeakRecord]
    public let meetings: [SpeakRecord]
    public let snippets: [SpeakSnippetRecord]
    public let config: SpeakRuntimeConfig
    public let isNativeMinimalOnlyEnforced: Bool
    public let permissions: SpeakPermissionsSnapshot
    public let cameraExtensionStatus: CameraExtensionStatus
    public let vaultDisplayPath: String

    public init(
        selectedTab: SpeakPanelTab = .dictations,
        isPinned: Bool = false,
        state: SpeakState = .idle,
        activeMeeting: MeetingSession? = nil,
        dictations: [SpeakRecord] = [],
        meetings: [SpeakRecord] = [],
        snippets: [SpeakSnippetRecord] = [],
        config: SpeakRuntimeConfig = .defaultConfig,
        isNativeMinimalOnlyEnforced: Bool = false,
        permissions: SpeakPermissionsSnapshot = SpeakPermissionsSnapshot(
            micGranted: true,
            speechGranted: true,
            accessibilityTrusted: true,
            cameraGranted: true
        ),
        cameraExtensionStatus: CameraExtensionStatus = .devBuildNoExtension,
        vaultDisplayPath: String = "~/.owo/products/speak"
    ) {
        self.selectedTab = selectedTab
        self.isPinned = isPinned
        self.state = state
        self.activeMeeting = activeMeeting
        self.dictations = dictations
        self.meetings = meetings
        self.snippets = snippets
        self.config = config
        self.isNativeMinimalOnlyEnforced = isNativeMinimalOnlyEnforced
        self.permissions = permissions
        self.cameraExtensionStatus = cameraExtensionStatus
        self.vaultDisplayPath = vaultDisplayPath
    }
}

/// Pure, testable `@MainActor` view-model backing Variant C — Minimal Pinnable Studio Window.
@MainActor
public final class SpeakStudioViewModel {
    public static let navigationOrder: [SpeakPanelTab] = SpeakStudioLayout.navigationOrder

    private let actions: SpeakUIActions
    private var refreshRevision = 0
    public private(set) var selectedTab: SpeakPanelTab = .dictations
    public private(set) var isPinned: Bool = false
    public private(set) var isVisible: Bool = false
    public private(set) var speakState: SpeakState = .idle
    public private(set) var activeMeeting: MeetingSession?
    public private(set) var dictations: [SpeakRecord] = []
    public private(set) var meetings: [SpeakRecord] = []
    public private(set) var snippets: [SpeakSnippetRecord] = []
    public private(set) var selectedRecordID: String?
    public private(set) var config: SpeakRuntimeConfig
    public private(set) var skin: any SpeakSkin
    public private(set) var isNativeMinimalOnlyEnforced: Bool
    public private(set) var permissions: SpeakPermissionsSnapshot
    public private(set) var cameraExtensionStatus: CameraExtensionStatus
    public private(set) var lastCopiedText: String?
    public private(set) var lastErrorMessage: String?

    private let permissionsProvider: @MainActor () -> SpeakPermissionsSnapshot
    private let cameraExtensionStatusProvider: @MainActor () -> CameraExtensionStatus
    private let copyToClipboard: @MainActor (String) -> Bool
    private let onVaultMutated: @MainActor () -> Void
    private let onUIEvent: (@MainActor (SpeakInteractionEvent) -> Void)?
    private let onToggleDictationAction: @MainActor () -> Void
    private let onToggleMeetingAction: @MainActor () -> Void
    private let onUpdateSettingAction: @MainActor (String, JSONValue) throws -> SpeakRuntimeConfig
    private let onUpdateDisplayBiomeAction: (@MainActor (String) throws -> SpeakRuntimeConfig)?
    private let onSetCameraOverlayAction: (@MainActor (Bool) async throws -> Void)?
    private let onRevealVaultAction: @MainActor (URL) -> Void
    private var showingStateError = false

    public var onDidChange: (@MainActor () -> Void)?

    public init(
        actions: SpeakUIActions,
        skin: any SpeakSkin,
        config: SpeakRuntimeConfig,
        isNativeMinimalOnlyEnforced: Bool = false,
        permissionsProvider: @escaping @MainActor () -> SpeakPermissionsSnapshot = { SpeakPermissionsSnapshot.from(adapter: LiveMacTccOsAdapter()) },
        cameraExtensionStatusProvider: @escaping @MainActor () -> CameraExtensionStatus = { CameraExtensionActivationGuard.evaluateCurrentBundle() },
        copyToClipboard: @escaping @MainActor (String) -> Bool = SpeakStudioViewModel.defaultCopyToClipboard,
        onVaultMutated: @escaping @MainActor () -> Void = {},
        onUIEvent: (@MainActor (SpeakInteractionEvent) -> Void)? = nil,
        onToggleDictation: @escaping @MainActor () -> Void = {},
        onToggleMeeting: @escaping @MainActor () -> Void = {},
        onUpdateSetting: @escaping @MainActor (String, JSONValue) throws -> SpeakRuntimeConfig,
        onUpdateDisplayBiome: (@MainActor (String) throws -> SpeakRuntimeConfig)? = nil,
        onSetCameraOverlay: (@MainActor (Bool) async throws -> Void)? = nil,
        onRevealVault: @escaping @MainActor (URL) -> Void = SpeakStudioViewModel.defaultRevealVault
    ) {
        self.actions = actions
        self.skin = skin
        self.config = config
        self.isNativeMinimalOnlyEnforced = isNativeMinimalOnlyEnforced
        self.permissionsProvider = permissionsProvider
        self.cameraExtensionStatusProvider = cameraExtensionStatusProvider
        self.permissions = permissionsProvider()
        self.cameraExtensionStatus = cameraExtensionStatusProvider()
        self.copyToClipboard = copyToClipboard
        self.onVaultMutated = onVaultMutated
        self.onUIEvent = onUIEvent
        self.onToggleDictationAction = onToggleDictation
        self.onToggleMeetingAction = onToggleMeeting
        self.onUpdateSettingAction = onUpdateSetting
        self.onUpdateDisplayBiomeAction = onUpdateDisplayBiome
        self.onSetCameraOverlayAction = onSetCameraOverlay
        self.onRevealVaultAction = onRevealVault
    }

    public var windowLevel: NSWindow.Level {
        isPinned ? .floating : .normal
    }

    public var isDictating: Bool {
        speakState.isListening && activeMeeting == nil
    }

    public var isRecordingMeeting: Bool {
        activeMeeting != nil && speakState.isListening
    }

    public var dictationButtonTitle: String {
        isDictating ? "End Dictation" : "Start Dictation (⌘⇧D)"
    }

    public var meetingButtonTitle: String {
        isRecordingMeeting ? "End Meeting" : "Start Meeting"
    }

    public var canToggleDictation: Bool {
        if case .transcribing = speakState { return false }
        return !isRecordingMeeting
    }

    public var canToggleMeeting: Bool {
        if case .transcribing = speakState { return false }
        return !isDictating
    }

    /// Canonical + installed custom Biome #1 color schemes and pixel biomes selectable in Studio Settings
    /// (restricted to Biome #1 color schemes when `NATIVE_MINIMAL_ONLY` is enforced).
    public var availableDisplayBiomes: [String] {
        let catalog = BiomeCatalog.load()
        return isNativeMinimalOnlyEnforced
            ? catalog.colorSchemeIDs
            : (catalog.colorSchemeIDs + catalog.allDescriptors.filter(\.isPixel).map(\.id))
    }

    public var cameraExtensionStatusLabel: String {
        cameraExtensionStatus.label(permissions: permissions)
    }

    public var cameraExtensionActionTitle: String? {
        guard permissions.cameraGranted else { return nil }
        switch cameraExtensionStatus {
        case .notInstalled: return "Enable"
        case .needsApproval: return "Approve"
        case .activationFailed: return "Retry"
        default: return nil
        }
    }

    public var meetingElapsedMMSS: String? {
        guard isRecordingMeeting else { return nil }
        if case .listening(_, let elapsedMs, _) = speakState {
            return SpeakStatusBarPresentation.formatMMSS(elapsedMs: elapsedMs)
        }
        return "00:00"
    }

    /// Boring mode strictly omits OwO/Buddy jargon; Fun mode displays the studio brand in mono uppercase.
    public var brandTitle: String {
        skin.usesPixelAssets ? "OWO SPEAK" : "Speak"
    }

    public var statusBadgeText: String {
        if let mmss = meetingElapsedMMSS {
            return skin.usesPixelAssets ? "MEETING \(mmss)" : "Meeting \(mmss)"
        }
        switch speakState {
        case .idle:
            return skin.usesPixelAssets ? "READY" : "Ready"
        case .listening:
            return skin.usesPixelAssets ? "LISTENING" : "Listening"
        case .transcribing:
            return skin.usesPixelAssets ? "LOCAL ANE" : "Transcribing"
        case .done(_, let inserted):
            if skin.usesPixelAssets {
                return inserted ? "DONE" : "COPIED"
            }
            return inserted ? "Done" : "Copied"
        case .error:
            return skin.usesPixelAssets ? "ERROR" : "Error"
        }
    }

    public var vaultDisplayPath: String {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let path = actions.vaultDirectory.path
        if path == home {
            return "~"
        }
        if path.hasPrefix(home + "/") {
            return "~" + String(path.dropFirst(home.count))
        }
        return path
    }

    public static func title(for tab: SpeakPanelTab) -> String {
        switch tab {
        case .dictations: return "Dictations"
        case .meetings: return "Meetings"
        case .snippets: return "Snippets"
        case .settings: return "Settings"
        }
    }

    public func setVisible(_ visible: Bool) {
        isVisible = visible
        if visible {
            permissions = permissionsProvider()
            cameraExtensionStatus = cameraExtensionStatusProvider()
            requestVaultRefresh()
        }
        onDidChange?()
    }

    public func selectTab(_ tab: SpeakPanelTab) {
        selectedTab = tab
        if !showingStateError {
            lastErrorMessage = nil
        }
        if tab == .settings {
            permissions = permissionsProvider()
            cameraExtensionStatus = cameraExtensionStatusProvider()
        } else {
            requestVaultRefresh()
        }
        onDidChange?()
    }

    @discardableResult
    public func togglePin() -> NSWindow.Level {
        isPinned.toggle()
        onDidChange?()
        return windowLevel
    }

    public func toggleRecordSelection(id: String) {
        selectedRecordID = (selectedRecordID == id) ? nil : id
        onDidChange?()
    }

    public func apply(state: SpeakState, activeMeeting: MeetingSession?) {
        let previousKind = speakState.kindName
        self.speakState = state
        self.activeMeeting = activeMeeting
        switch state {
        case .error(_, let plainMessage):
            lastErrorMessage = plainMessage
            showingStateError = true
        case .idle, .listening, .done:
            if showingStateError {
                lastErrorMessage = nil
                showingStateError = false
            }
        case .transcribing:
            break
        }
        if case .done = state, previousKind != "done" {
            requestVaultRefresh()
        }
        onDidChange?()
    }

    public func apply(skin: any SpeakSkin) {
        self.skin = skin
        onDidChange?()
    }

    public func apply(config: SpeakRuntimeConfig, isNativeMinimalOnlyEnforced: Bool) {
        self.config = config
        self.isNativeMinimalOnlyEnforced = isNativeMinimalOnlyEnforced
        onDidChange?()
    }

    private func requestVaultRefresh() {
        Task { [weak self] in await self?.refreshVault() }
    }

    public func refreshVault() async {
        refreshRevision += 1
        let revision = refreshRevision
        let dictationResult: Result<[SpeakRecord], Error> = await actions.list("dictation_list", key: "records")
        let meetingResult: Result<[SpeakRecord], Error> = await actions.list("meeting_list", key: "records")
        let snippetResult: Result<[SpeakSnippetRecord], Error> = await actions.list("snippet_list", key: "snippets")
        guard revision == refreshRevision else { return }
        var errors: [String] = []
        do {
            dictations = try dictationResult.get().sorted { ($0.createdAtMs, $0.id) > ($1.createdAtMs, $1.id) }
        } catch { errors.append("Dictations: \(error)") }
        do {
            meetings = try meetingResult.get().sorted { ($0.createdAtMs, $0.id) > ($1.createdAtMs, $1.id) }
        } catch { errors.append("Meetings: \(error)") }
        do {
            snippets = try snippetResult.get().sorted { ($0.updated_at_ms, $0.id) > ($1.updated_at_ms, $1.id) }
        } catch { errors.append("Snippets: \(error)") }
        if let sel = selectedRecordID,
           !dictations.contains(where: { $0.id == sel }),
           !meetings.contains(where: { $0.id == sel }) {
            selectedRecordID = nil
        }
        if !errors.isEmpty {
            lastErrorMessage = errors.joined(separator: " · ")
            showingStateError = false
        } else if !showingStateError {
            lastErrorMessage = nil
        }
        onDidChange?()
    }

    @discardableResult
    public func copyDictation(id: String) -> Bool {
        guard let rec = dictations.first(where: { $0.id == id }) else { return false }
        return performCopy(rec.text)
    }

    private func delete(_ action: String, id: String) async -> Bool {
        do {
            let deleted = try await actions.delete(action, id: id)
            if deleted { onVaultMutated() }
            await refreshVault()
            return deleted
        } catch {
            lastErrorMessage = "Delete failed: \(error)"
            onDidChange?()
            return false
        }
    }

    @discardableResult
    public func deleteDictation(id: String) async -> Bool {
        await delete("dictation_delete", id: id)
    }

    @discardableResult
    public func copyMeeting(id: String) -> Bool {
        guard let rec = meetings.first(where: { $0.id == id }) else { return false }
        return performCopy(rec.text)
    }

    @discardableResult
    public func deleteMeeting(id: String) async -> Bool {
        await delete("meeting_delete", id: id)
    }

    @discardableResult
    public func addSnippet(trigger: String, expansion: String) async -> SpeakSnippetRecord? {
        let trimmedTrigger = trigger.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedTrigger.isEmpty else {
            lastErrorMessage = "Trigger cannot be empty."
            onDidChange?()
            return nil
        }
        do {
            let snippet = try await actions.addSnippet(trigger: trimmedTrigger, expansion: expansion)
            onVaultMutated()
            await refreshVault()
            return snippet
        } catch {
            lastErrorMessage = "Save snippet failed: \(error)"
            onDidChange?()
            return nil
        }
    }

    @discardableResult
    public func copySnippet(id: String) -> Bool {
        guard let snippet = snippets.first(where: { $0.id == id }) else { return false }
        return performCopy(snippet.expansion)
    }

    @discardableResult
    public func deleteSnippet(id: String) async -> Bool {
        await delete("snippet_delete", id: id)
    }

    public func toggleDictation() {
        guard canToggleDictation else { return }
        if let onUIEvent {
            onUIEvent(isDictating ? .uiStopDictation : .uiStartDictation(target: "studio:dock_dictation"))
            return
        }
        onToggleDictationAction()
    }

    public func toggleMeeting() {
        guard canToggleMeeting else { return }
        if let onUIEvent {
            onUIEvent(isRecordingMeeting ? .uiStopMeeting : .uiStartMeeting(title: "Local Meeting"))
            return
        }
        onToggleMeetingAction()
    }

    @discardableResult
    public func updateSetting(key: String, value: JSONValue) -> Bool {
        do {
            let updated = try onUpdateSettingAction(key, value)
            config = updated
            lastErrorMessage = nil
            showingStateError = false
            onDidChange?()
            return true
        } catch {
            lastErrorMessage = "Setting update failed: \(error)"
            showingStateError = false
            onDidChange?()
            return false
        }
    }

    /// Updates global Theme (`display.biome` across canonical `BiomePack`s), keeping `speak.skin = "auto"`.
    @discardableResult
    public func updateDisplayBiome(_ biome: String) -> Bool {
        let lower = biome.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let activeCatalog = BiomeCatalog.load()
        if activeCatalog.isPixel(lower) && isNativeMinimalOnlyEnforced {
            return false
        }
        do {
            let updated: SpeakRuntimeConfig
            if let handler = onUpdateDisplayBiomeAction {
                updated = try handler(lower)
            } else {
                updated = try config.updatingDisplayBiome(lower)
            }
            config = updated
            lastErrorMessage = nil
            showingStateError = false
            onDidChange?()
            return true
        } catch {
            lastErrorMessage = "Theme update failed: \(error)"
            showingStateError = false
            onDidChange?()
            return false
        }
    }

    public func revealVault() {
        onRevealVaultAction(actions.vaultDirectory)
    }

    public func requestSetup(_ target: SpeakSetupTarget) async {
        do {
            _ = try await actions.requestPermission(target, mode: .auto)
            if !showingStateError {
                lastErrorMessage = nil
            }
        } catch {
            lastErrorMessage = "Setup failed: \(error)"
            showingStateError = false
        }
        refreshCameraExtensionStatus()
    }

    public func setOverlay(_ enabled: Bool) async {
        do {
            if let handler = onSetCameraOverlayAction {
                try await handler(enabled)
            } else {
                try await actions.setOverlay(enabled)
            }
            lastErrorMessage = nil
        } catch {
            lastErrorMessage = "Camera overlay failed: \(error)"
        }
        onDidChange?()
    }

    public func refreshCameraExtensionStatus() {
        permissions = permissionsProvider()
        cameraExtensionStatus = cameraExtensionStatusProvider()
        onDidChange?()
    }

    public func makeCaptureSnapshot() -> SpeakStudioCaptureSnapshot {
        SpeakStudioCaptureSnapshot(
            selectedTab: selectedTab,
            isPinned: isPinned,
            state: speakState,
            activeMeeting: activeMeeting,
            dictations: dictations,
            meetings: meetings,
            snippets: snippets,
            config: config,
            isNativeMinimalOnlyEnforced: isNativeMinimalOnlyEnforced,
            permissions: permissions,
            cameraExtensionStatus: cameraExtensionStatus,
            vaultDisplayPath: vaultDisplayPath
        )
    }

    private func performCopy(_ text: String) -> Bool {
        let ok = copyToClipboard(text)
        if ok {
            lastCopiedText = text
            lastErrorMessage = nil
        } else {
            lastErrorMessage = "Clipboard copy failed."
        }
        onDidChange?()
        return ok
    }

    public static func defaultCopyToClipboard(_ text: String) -> Bool {
        let pb = NSPasteboard.general
        pb.clearContents()
        return pb.setString(text, forType: .string)
    }

    public static func defaultRevealVault(_ url: URL) {
        NSWorkspace.shared.activateFileViewerSelecting([url])
    }
}

/// Borderless `NSPanel` subclass that accepts key/main focus for Snippets text fields while keeping `660x462` geometry exact.
@MainActor
private final class SpeakStudioPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
}

@MainActor
private final class FlippedStudioView: NSView {
    override var isFlipped: Bool { true }
}

/// Native AppKit Variant C — Minimal Pinnable Studio Window (`660x462`, `172px` left rail).
///
/// Zero WebViews, zero external UI dependencies, zero network calls.
@MainActor
public final class SpeakStudioWindowController: NSObject, NSTextFieldDelegate, NSWindowDelegate {
    public let layout: SpeakStudioLayout
    public let viewModel: SpeakStudioViewModel

    private let panel: SpeakStudioPanel
    private let isPanelVisibleOverride: (@MainActor () -> Bool)?
    private let isAppActiveProvider: @MainActor () -> Bool
    private let rootView: FlippedStudioView
    private let leftRailView: FlippedStudioView
    private let dividerView: NSView
    private let topHeaderView: FlippedStudioView
    private let headerDividerView: NSView
    private let contentHostView: FlippedStudioView

    private let brandTitleLabel: NSTextField
    private let statusBadgeLabel: NSTextField
    private var navButtons: [SpeakPanelTab: NSButton] = [:]
    private let dockDictationButton: NSButton
    private let dockMeetingButton: NSButton

    private let headerTitleLabel: NSTextField
    private let headerFeedbackLabel: NSTextField
    private let pinButton: NSButton
    private let closeButton: NSButton

    private var snippetTriggerField: NSTextField?
    private var snippetExpansionField: NSTextField?
    private var copiedResetGeneration: UInt64 = 0
    private var showingCopiedBadge = false
    private var lastRenderedTab: SpeakPanelTab?
    private var lastRenderedRecordSignature: Int = 0

    public var windowFrame: NSRect { panel.frame }
    public var windowLevel: NSWindow.Level { panel.level }
    public var hidesOnDeactivate: Bool { panel.hidesOnDeactivate }
    public var isPanelVisible: Bool { panel.isVisible }
    public var isVisible: Bool { viewModel.isVisible }
    public var windowContentView: NSView? { panel.contentView }

    public init(
        viewModel: SpeakStudioViewModel,
        layout: SpeakStudioLayout = SpeakStudioLayout(),
        isPanelVisible: (@MainActor () -> Bool)? = nil,
        isAppActive: @escaping @MainActor () -> Bool = { NSApp?.isActive == true }
    ) {
        self.viewModel = viewModel
        self.layout = layout
        self.isPanelVisibleOverride = isPanelVisible
        self.isAppActiveProvider = isAppActive

        let contentRect = NSRect(x: 0, y: 0, width: layout.width, height: layout.height)
        let panel = SpeakStudioPanel(
            contentRect: contentRect,
            styleMask: [.borderless],
            backing: .buffered,
            defer: true
        )
        panel.level = viewModel.windowLevel
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = true
        panel.isMovableByWindowBackground = true
        panel.isReleasedWhenClosed = false
        panel.hidesOnDeactivate = false
        panel.collectionBehavior = [.moveToActiveSpace, .fullScreenAuxiliary]

        let rootView = FlippedStudioView(frame: contentRect)
        rootView.wantsLayer = true
        rootView.layer?.masksToBounds = true

        let leftRailView = FlippedStudioView(frame: Self.nsRect(layout.leftRail))
        leftRailView.wantsLayer = true

        let dividerView = NSView(frame: NSRect(x: layout.leftRail.width, y: 0, width: 1, height: layout.height))
        dividerView.wantsLayer = true

        let topHeaderView = FlippedStudioView(frame: Self.nsRect(layout.topHeader))
        topHeaderView.wantsLayer = true

        let headerDividerView = NSView(
            frame: NSRect(
                x: layout.topHeader.x,
                y: layout.topHeader.height - 1,
                width: layout.topHeader.width,
                height: 1
            )
        )
        headerDividerView.wantsLayer = true

        let contentHostView = FlippedStudioView(frame: Self.nsRect(layout.contentPane))
        contentHostView.wantsLayer = true

        let brandTitleLabel = Self.makeLabel(frame: NSRect(
            x: layout.brandHeader.x,
            y: layout.brandHeader.y,
            width: layout.brandHeader.width,
            height: 20
        ))
        let statusBadgeLabel = Self.makeLabel(frame: NSRect(
            x: layout.brandHeader.x,
            y: layout.brandHeader.y + 21,
            width: layout.brandHeader.width,
            height: 16
        ))

        let dockDictationButton = Self.makeActionButton(
            title: viewModel.dictationButtonTitle,
            frame: Self.nsRect(layout.dockDictationButton)
        )
        let dockMeetingButton = Self.makeActionButton(
            title: viewModel.meetingButtonTitle,
            frame: Self.nsRect(layout.dockMeetingButton)
        )

        let headerTitleLabel = Self.makeLabel(frame: NSRect(
            x: 16,
            y: 10,
            width: 180,
            height: 20
        ))
        let headerFeedbackLabel = Self.makeLabel(frame: NSRect(
            x: 196,
            y: 11,
            width: max(40, layout.pinButton.x - layout.topHeader.x - 204),
            height: 18
        ))
        headerFeedbackLabel.alignment = .right

        let pinFrame = NSRect(
            x: layout.pinButton.x - layout.topHeader.x,
            y: layout.pinButton.y,
            width: layout.pinButton.width,
            height: layout.pinButton.height
        )
        let closeFrame = NSRect(
            x: layout.closeButton.x - layout.topHeader.x,
            y: layout.closeButton.y,
            width: layout.closeButton.width,
            height: layout.closeButton.height
        )
        let pinButton = Self.makeActionButton(title: "Pin", frame: pinFrame)
        let closeButton = Self.makeActionButton(title: "×", frame: closeFrame)

        self.panel = panel
        self.rootView = rootView
        self.leftRailView = leftRailView
        self.dividerView = dividerView
        self.topHeaderView = topHeaderView
        self.headerDividerView = headerDividerView
        self.contentHostView = contentHostView
        self.brandTitleLabel = brandTitleLabel
        self.statusBadgeLabel = statusBadgeLabel
        self.dockDictationButton = dockDictationButton
        self.dockMeetingButton = dockMeetingButton
        self.headerTitleLabel = headerTitleLabel
        self.headerFeedbackLabel = headerFeedbackLabel
        self.pinButton = pinButton
        self.closeButton = closeButton

        super.init()

        leftRailView.addSubview(brandTitleLabel)
        leftRailView.addSubview(statusBadgeLabel)

        for (idx, tab) in SpeakStudioLayout.navigationOrder.enumerated() {
            let rect = layout.navItems[idx]
            let btn = Self.makeActionButton(title: SpeakStudioViewModel.title(for: tab), frame: Self.nsRect(rect))
            btn.alignment = .left
            btn.tag = idx
            btn.target = self
            btn.action = #selector(handleNavTap(_:))
            leftRailView.addSubview(btn)
            navButtons[tab] = btn
        }

        dockDictationButton.target = self
        dockDictationButton.action = #selector(handleDockDictationTap(_:))
        dockMeetingButton.target = self
        dockMeetingButton.action = #selector(handleDockMeetingTap(_:))
        leftRailView.addSubview(dockDictationButton)
        leftRailView.addSubview(dockMeetingButton)

        pinButton.target = self
        pinButton.action = #selector(handlePinTap(_:))
        closeButton.target = self
        closeButton.action = #selector(handleCloseTap(_:))
        topHeaderView.addSubview(headerTitleLabel)
        topHeaderView.addSubview(headerFeedbackLabel)
        topHeaderView.addSubview(pinButton)
        topHeaderView.addSubview(closeButton)

        rootView.addSubview(leftRailView)
        rootView.addSubview(topHeaderView)
        rootView.addSubview(contentHostView)
        rootView.addSubview(dividerView)
        rootView.addSubview(headerDividerView)
        panel.contentView = rootView
        panel.delegate = self
        NotificationCenter.default.addObserver(
            self, selector: #selector(recheckPermissions), name: NSWindow.didBecomeKeyNotification, object: panel
        )

        if let visible = (NSScreen.main ?? NSScreen.screens.first)?.visibleFrame {
            let x = (visible.midX - layout.width / 2.0).rounded()
            let y = (visible.midY - layout.height / 2.0).rounded()
            panel.setFrameOrigin(NSPoint(x: x, y: y))
        }

        viewModel.onDidChange = { [weak self] in
            self?.renderAll()
        }
        renderAll()
    }

    public func open(tab: SpeakPanelTab? = nil, activateApp: Bool = true) {
        if let tab {
            viewModel.selectTab(tab)
        }
        viewModel.setVisible(true)
        panel.level = viewModel.windowLevel
        if activateApp {
            NSApp?.activate(ignoringOtherApps: true)
        }
        panel.makeKeyAndOrderFront(nil)
        renderAll(forceContentRebuild: true)
    }

    public func close() {
        viewModel.setVisible(false)
        panel.orderOut(nil)
    }

    public func toggle(activateApp: Bool = true) {
        let panelVisible = isPanelVisibleOverride?() ?? panel.isVisible
        if panelVisible && (isAppActiveProvider() || viewModel.isPinned) {
            close()
        } else {
            open(tab: nil, activateApp: activateApp)
        }
    }

    public func windowWillClose(_ notification: Notification) {
        if viewModel.isVisible {
            viewModel.setVisible(false)
        }
    }

    @discardableResult
    public func togglePin() -> NSWindow.Level {
        let nextLevel = viewModel.togglePin()
        panel.level = nextLevel
        return nextLevel
    }

    public func apply(state: SpeakState, activeMeeting: MeetingSession?) {
        viewModel.apply(state: state, activeMeeting: activeMeeting)
    }

    public func apply(skin: any SpeakSkin) {
        viewModel.apply(skin: skin)
        renderAll(forceContentRebuild: true)
    }

    public func apply(config: SpeakRuntimeConfig, isNativeMinimalOnlyEnforced: Bool) {
        viewModel.apply(config: config, isNativeMinimalOnlyEnforced: isNativeMinimalOnlyEnforced)
        renderAll(forceContentRebuild: true)
    }

    public func refreshCameraExtensionStatus() {
        viewModel.refreshCameraExtensionStatus()
    }

    // MARK: - Rendering

    private func renderAll(forceContentRebuild: Bool = false) {
        let skin = viewModel.skin
        let tokens = skin.themeTokens
        let isFun = skin.usesPixelAssets
        let cornerRadius: CGFloat = isFun ? 0.0 : 10.0
        let controlRadius: CGFloat = isFun ? 0.0 : 6.0

        panel.level = viewModel.windowLevel
        panel.appearance = NSAppearance(named: skin.isLightAppearance ? .aqua : .darkAqua)

        rootView.layer?.backgroundColor = Self.cgColor(tokens.bg)
        rootView.layer?.cornerRadius = cornerRadius
        rootView.layer?.borderWidth = CGFloat(tokens.borderPx)
        rootView.layer?.borderColor = Self.cgColor(tokens.border)

        leftRailView.layer?.backgroundColor = Self.cgColor(tokens.panel)
        topHeaderView.layer?.backgroundColor = Self.cgColor(tokens.panel)
        contentHostView.layer?.backgroundColor = Self.cgColor(tokens.bg)
        dividerView.layer?.backgroundColor = Self.cgColor(tokens.border)
        headerDividerView.layer?.backgroundColor = Self.cgColor(tokens.border)

        brandTitleLabel.stringValue = viewModel.brandTitle
        brandTitleLabel.font = Self.headerFont(size: 14, monospace: isFun)
        brandTitleLabel.textColor = Self.nsColor(tokens.text)

        statusBadgeLabel.stringValue = viewModel.statusBadgeText
        statusBadgeLabel.font = Self.bodyFont(size: 11, monospace: isFun, bold: viewModel.isRecordingMeeting)
        let badgeColor: RGBA8Color = viewModel.isRecordingMeeting
            ? tokens.err
            : (viewModel.isDictating ? tokens.accent : tokens.muted)
        statusBadgeLabel.textColor = Self.nsColor(badgeColor)

        for tab in SpeakStudioLayout.navigationOrder {
            guard let btn = navButtons[tab] else { continue }
            let active = (tab == viewModel.selectedTab)
            btn.title = "  \(SpeakStudioViewModel.title(for: tab))"
            Self.styleButton(
                btn,
                fill: active ? tokens.panel2 : RGBA8Color(r: 0, g: 0, b: 0, a: 0),
                border: active ? tokens.borderHi : RGBA8Color(r: 0, g: 0, b: 0, a: 0),
                borderWidth: active ? CGFloat(tokens.borderPx) : 0,
                textColor: active ? tokens.text : tokens.muted,
                font: Self.bodyFont(size: 12.5, monospace: isFun, bold: active),
                cornerRadius: controlRadius
            )
        }

        dockDictationButton.title = viewModel.dictationButtonTitle
        dockDictationButton.isEnabled = viewModel.canToggleDictation
        Self.styleButton(
            dockDictationButton,
            fill: viewModel.isDictating ? tokens.accent : tokens.panel2,
            border: viewModel.isDictating ? tokens.accent : tokens.border,
            borderWidth: CGFloat(tokens.borderPx),
            textColor: viewModel.isDictating ? RGBA8Color(r: 0x0F, g: 0x11, b: 0x17) : tokens.text,
            font: Self.bodyFont(size: 11.5, monospace: isFun, bold: true),
            cornerRadius: controlRadius
        )

        dockMeetingButton.title = viewModel.meetingButtonTitle
        dockMeetingButton.isEnabled = viewModel.canToggleMeeting
        Self.styleButton(
            dockMeetingButton,
            fill: viewModel.isRecordingMeeting ? tokens.err : tokens.panel2,
            border: viewModel.isRecordingMeeting ? tokens.err : tokens.border,
            borderWidth: CGFloat(tokens.borderPx),
            textColor: viewModel.isRecordingMeeting ? RGBA8Color(r: 255, g: 255, b: 255) : tokens.text,
            font: Self.bodyFont(size: 11.5, monospace: isFun, bold: true),
            cornerRadius: controlRadius
        )

        headerTitleLabel.stringValue = isFun
            ? SpeakStudioViewModel.title(for: viewModel.selectedTab).uppercased()
            : SpeakStudioViewModel.title(for: viewModel.selectedTab)
        headerTitleLabel.font = Self.headerFont(size: 13.5, monospace: isFun)
        headerTitleLabel.textColor = Self.nsColor(tokens.text)

        if let err = viewModel.lastErrorMessage {
            headerFeedbackLabel.stringValue = err
            headerFeedbackLabel.textColor = Self.nsColor(tokens.err)
        } else if showingCopiedBadge {
            headerFeedbackLabel.stringValue = isFun ? "COPIED" : "Copied"
            headerFeedbackLabel.textColor = Self.nsColor(tokens.ok)
        } else {
            headerFeedbackLabel.stringValue = ""
        }
        headerFeedbackLabel.font = Self.bodyFont(size: 11, monospace: isFun, bold: false)

        pinButton.title = viewModel.isPinned ? "Pinned" : "Pin"
        Self.styleButton(
            pinButton,
            fill: viewModel.isPinned ? tokens.accent : tokens.panel2,
            border: viewModel.isPinned ? tokens.accent : tokens.border,
            borderWidth: CGFloat(tokens.borderPx),
            textColor: viewModel.isPinned ? RGBA8Color(r: 0x0F, g: 0x11, b: 0x17) : tokens.text,
            font: Self.bodyFont(size: 11, monospace: isFun, bold: viewModel.isPinned),
            cornerRadius: controlRadius
        )
        Self.styleButton(
            closeButton,
            fill: tokens.panel2,
            border: tokens.border,
            borderWidth: CGFloat(tokens.borderPx),
            textColor: tokens.muted,
            font: Self.bodyFont(size: 13, monospace: isFun, bold: true),
            cornerRadius: controlRadius
        )

        let nextSignature = computeContentSignature()
        if forceContentRebuild || lastRenderedTab != viewModel.selectedTab || lastRenderedRecordSignature != nextSignature {
            lastRenderedTab = viewModel.selectedTab
            lastRenderedRecordSignature = nextSignature
            rebuildContentPane(tokens: tokens, isFun: isFun, controlRadius: controlRadius)
        }
    }

    private func computeContentSignature() -> Int {
        var hasher = Hasher()
        hasher.combine(viewModel.selectedTab)
        hasher.combine(viewModel.selectedRecordID)
        if viewModel.selectedTab == .meetings {
            hasher.combine(viewModel.isRecordingMeeting)
            hasher.combine(viewModel.meetingElapsedMMSS)
        }
        hasher.combine(viewModel.dictations.count)
        for rec in viewModel.dictations {
            hasher.combine(rec.id)
            hasher.combine(rec.text)
            hasher.combine(rec.createdAtMs)
        }
        hasher.combine(viewModel.meetings.count)
        for rec in viewModel.meetings {
            hasher.combine(rec.id)
            hasher.combine(rec.text)
            hasher.combine(rec.createdAtMs)
        }
        hasher.combine(viewModel.snippets.count)
        for snip in viewModel.snippets {
            hasher.combine(snip.id)
            hasher.combine(snip.trigger)
            hasher.combine(snip.expansion)
            hasher.combine(snip.updated_at_ms)
        }
        hasher.combine(viewModel.config.panelPosition)
        hasher.combine(viewModel.config.autoPaste)
        hasher.combine(viewModel.config.encrypt)
        hasher.combine(viewModel.config.computeUnits)
        hasher.combine(viewModel.config.displayBiome)
        hasher.combine(viewModel.config.displayPalette)
        hasher.combine(viewModel.config.cameraOverlay)
        hasher.combine(viewModel.isNativeMinimalOnlyEnforced)
        hasher.combine(viewModel.permissions)
        hasher.combine(viewModel.cameraExtensionStatus)
        hasher.combine(viewModel.skin.id)
        hasher.combine(viewModel.skin.visualSpec.slug)
        return hasher.finalize()
    }

    private func rebuildContentPane(tokens: SpeakThemeTokens, isFun: Bool, controlRadius: CGFloat) {
        let settingsOffset = (contentHostView.subviews.first as? NSScrollView)
            .flatMap { $0.identifier?.rawValue == "settings" ? $0.contentView.bounds.origin : nil }
        for subview in contentHostView.subviews {
            subview.removeFromSuperview()
        }
        snippetTriggerField = nil
        snippetExpansionField = nil

        switch viewModel.selectedTab {
        case .dictations:
            buildRecordsList(
                records: viewModel.dictations,
                isMeetingTab: false,
                emptyMessage: "No saved dictations yet. Press ⌘⇧D or Start Dictation.",
                tokens: tokens,
                isFun: isFun,
                controlRadius: controlRadius
            )
        case .meetings:
            buildRecordsList(
                records: viewModel.meetings,
                isMeetingTab: true,
                emptyMessage: "No saved meetings yet. Click Start Meeting below.",
                tokens: tokens,
                isFun: isFun,
                controlRadius: controlRadius
            )
        case .snippets:
            buildSnippetsView(tokens: tokens, isFun: isFun, controlRadius: controlRadius)
        case .settings:
            buildSettingsView(tokens: tokens, isFun: isFun, controlRadius: controlRadius)
            if let scroll = contentHostView.subviews.first as? NSScrollView {
                let permissions = viewModel.permissions
                let needsAudio = !permissions.micGranted || !permissions.speechGranted
                let initialY = needsAudio ? max(0, scroll.documentView?.bounds.height ?? 0) - scroll.bounds.height : 0
                scroll.contentView.scroll(to: settingsOffset ?? NSPoint(x: 0, y: max(0, initialY)))
                scroll.reflectScrolledClipView(scroll.contentView)
            }
        }
    }

    private func buildRecordsList(
        records: [SpeakRecord],
        isMeetingTab: Bool,
        emptyMessage: String,
        tokens: SpeakThemeTokens,
        isFun: Bool,
        controlRadius: CGFloat
    ) {
        let paneW = contentHostView.bounds.width
        let paneH = contentHostView.bounds.height
        var topOffset: CGFloat = 12

        if isMeetingTab, let mmss = viewModel.meetingElapsedMMSS {
            let banner = FlippedStudioView(frame: NSRect(x: 14, y: topOffset, width: paneW - 28, height: 34))
            banner.wantsLayer = true
            banner.layer?.backgroundColor = Self.cgColor(tokens.panel)
            banner.layer?.cornerRadius = controlRadius
            banner.layer?.borderWidth = CGFloat(tokens.borderPx)
            banner.layer?.borderColor = Self.cgColor(tokens.err)

            let dot = NSView(frame: NSRect(x: 12, y: 12, width: 10, height: 10))
            dot.wantsLayer = true
            dot.layer?.backgroundColor = Self.cgColor(tokens.err)
            dot.layer?.cornerRadius = isFun ? 0 : 5
            banner.addSubview(dot)

            let label = Self.makeLabel(frame: NSRect(x: 30, y: 8, width: banner.bounds.width - 44, height: 18))
            label.stringValue = isFun ? "RECORDING \(mmss)" : "Recording \(mmss)"
            label.font = Self.bodyFont(size: 12.5, monospace: true, bold: true)
            label.textColor = Self.nsColor(tokens.err)
            banner.addSubview(label)

            contentHostView.addSubview(banner)
            topOffset += 44
        }

        if records.isEmpty {
            let emptyLabel = Self.makeLabel(frame: NSRect(x: 18, y: topOffset + 20, width: paneW - 36, height: 40))
            emptyLabel.stringValue = emptyMessage
            emptyLabel.font = Self.bodyFont(size: 12.5, monospace: isFun, bold: false)
            emptyLabel.textColor = Self.nsColor(tokens.muted)
            emptyLabel.maximumNumberOfLines = 2
            contentHostView.addSubview(emptyLabel)
            return
        }

        let scroll = NSScrollView(frame: NSRect(x: 0, y: topOffset, width: paneW, height: max(40, paneH - topOffset)))
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.borderType = .noBorder

        let docView = FlippedStudioView(frame: NSRect(x: 0, y: 0, width: paneW, height: 10))
        let rowW = paneW - 28
        var y: CGFloat = 0

        for record in records {
            let expanded = (viewModel.selectedRecordID == record.id)
            let textW = rowW - 134
            let displayText = record.text.isEmpty ? "(Empty transcript)" : record.text
            let bodyFont = Self.bodyFont(size: 12.5, monospace: isFun, bold: false)
            let rowH: CGFloat
            if expanded {
                let measured = (displayText as NSString).boundingRect(
                    with: NSSize(width: textW, height: 220),
                    options: [.usesLineFragmentOrigin, .usesFontLeading],
                    attributes: [.font: bodyFont]
                ).height
                rowH = max(CGFloat(SpeakStudioLayout.recordRowHeight), min(240, ceil(measured) + 34))
            } else {
                rowH = CGFloat(SpeakStudioLayout.recordRowHeight)
            }

            let row = FlippedStudioView(frame: NSRect(x: 14, y: y, width: rowW, height: rowH))
            row.wantsLayer = true
            row.layer?.backgroundColor = Self.cgColor(expanded ? tokens.panel2 : tokens.panel)
            row.layer?.cornerRadius = controlRadius
            row.layer?.borderWidth = CGFloat(tokens.borderPx)
            row.layer?.borderColor = Self.cgColor(expanded ? tokens.borderHi : tokens.border)

            // Clicking the text region toggles full-text expansion.
            let selectBtn = NSButton(frame: NSRect(x: 0, y: 0, width: rowW - 124, height: rowH))
            selectBtn.isBordered = false
            selectBtn.title = ""
            selectBtn.identifier = NSUserInterfaceItemIdentifier(record.id)
            selectBtn.target = self
            selectBtn.action = #selector(handleSelectRecordTap(_:))
            row.addSubview(selectBtn)

            let textLabel = Self.makeLabel(frame: NSRect(x: 10, y: 8, width: textW, height: rowH - 28))
            textLabel.stringValue = displayText
            textLabel.font = bodyFont
            textLabel.textColor = Self.nsColor(tokens.text)
            textLabel.lineBreakMode = expanded ? .byWordWrapping : .byTruncatingTail
            textLabel.maximumNumberOfLines = expanded ? 0 : 1
            row.addSubview(textLabel)

            let metaLabel = Self.makeLabel(frame: NSRect(x: 10, y: rowH - 20, width: textW, height: 15))
            metaLabel.stringValue = Self.formatMetadata(record)
            metaLabel.font = Self.bodyFont(size: 10.5, monospace: isFun, bold: false)
            metaLabel.textColor = Self.nsColor(tokens.muted)
            row.addSubview(metaLabel)

            let copyBtn = Self.makeActionButton(title: "Copy", frame: NSRect(x: rowW - 116, y: 14, width: 50, height: 26))
            copyBtn.identifier = NSUserInterfaceItemIdentifier(record.id)
            copyBtn.target = self
            copyBtn.action = isMeetingTab ? #selector(handleCopyMeetingTap(_:)) : #selector(handleCopyDictationTap(_:))
            Self.styleButton(
                copyBtn,
                fill: tokens.panel2,
                border: tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: tokens.text,
                font: Self.bodyFont(size: 11, monospace: isFun, bold: false),
                cornerRadius: controlRadius
            )
            row.addSubview(copyBtn)

            let deleteBtn = Self.makeActionButton(title: "Delete", frame: NSRect(x: rowW - 60, y: 14, width: 52, height: 26))
            deleteBtn.identifier = NSUserInterfaceItemIdentifier(record.id)
            deleteBtn.target = self
            deleteBtn.action = isMeetingTab ? #selector(handleDeleteMeetingTap(_:)) : #selector(handleDeleteDictationTap(_:))
            Self.styleButton(
                deleteBtn,
                fill: tokens.panel2,
                border: tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: tokens.err,
                font: Self.bodyFont(size: 11, monospace: isFun, bold: false),
                cornerRadius: controlRadius
            )
            row.addSubview(deleteBtn)

            docView.addSubview(row)
            y += rowH + 8
        }

        docView.frame = NSRect(x: 0, y: 0, width: paneW, height: max(scroll.bounds.height, y + 8))
        scroll.documentView = docView
        contentHostView.addSubview(scroll)
    }

    private func buildSnippetsView(tokens: SpeakThemeTokens, isFun: Bool, controlRadius: CGFloat) {
        let paneW = contentHostView.bounds.width
        let paneH = contentHostView.bounds.height

        let addBar = FlippedStudioView(frame: NSRect(x: 14, y: 12, width: paneW - 28, height: 40))
        addBar.wantsLayer = true
        addBar.layer?.backgroundColor = Self.cgColor(tokens.panel)
        addBar.layer?.cornerRadius = controlRadius
        addBar.layer?.borderWidth = CGFloat(tokens.borderPx)
        addBar.layer?.borderColor = Self.cgColor(tokens.border)

        let triggerField = NSTextField(frame: NSRect(x: 8, y: 8, width: 124, height: 24))
        triggerField.placeholderString = "Trigger"
        triggerField.font = Self.bodyFont(size: 12, monospace: isFun, bold: false)
        triggerField.focusRingType = .none
        triggerField.delegate = self

        let expansionField = NSTextField(frame: NSRect(x: 140, y: 8, width: addBar.bounds.width - 210, height: 24))
        expansionField.placeholderString = "Expansion"
        expansionField.font = Self.bodyFont(size: 12, monospace: isFun, bold: false)
        expansionField.focusRingType = .none
        expansionField.delegate = self

        let addBtn = Self.makeActionButton(
            title: "Add",
            frame: NSRect(x: addBar.bounds.width - 62, y: 7, width: 54, height: 26)
        )
        addBtn.target = self
        addBtn.action = #selector(handleAddSnippetTap(_:))
        Self.styleButton(
            addBtn,
            fill: tokens.accent,
            border: tokens.accent,
            borderWidth: CGFloat(tokens.borderPx),
            textColor: RGBA8Color(r: 0x0F, g: 0x11, b: 0x17),
            font: Self.bodyFont(size: 11.5, monospace: isFun, bold: true),
            cornerRadius: controlRadius
        )

        addBar.addSubview(triggerField)
        addBar.addSubview(expansionField)
        addBar.addSubview(addBtn)
        contentHostView.addSubview(addBar)
        snippetTriggerField = triggerField
        snippetExpansionField = expansionField

        let listTop: CGFloat = 62
        if viewModel.snippets.isEmpty {
            let emptyLabel = Self.makeLabel(frame: NSRect(x: 18, y: listTop + 16, width: paneW - 36, height: 36))
            emptyLabel.stringValue = "No snippets yet. Add a trigger and expansion above."
            emptyLabel.font = Self.bodyFont(size: 12.5, monospace: isFun, bold: false)
            emptyLabel.textColor = Self.nsColor(tokens.muted)
            contentHostView.addSubview(emptyLabel)
            return
        }

        let scroll = NSScrollView(frame: NSRect(x: 0, y: listTop, width: paneW, height: max(40, paneH - listTop)))
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.borderType = .noBorder

        let docView = FlippedStudioView(frame: NSRect(x: 0, y: 0, width: paneW, height: 10))
        let rowW = paneW - 28
        let rowH: CGFloat = CGFloat(SpeakStudioLayout.recordRowHeight)
        var y: CGFloat = 0

        for snippet in viewModel.snippets {
            let row = FlippedStudioView(frame: NSRect(x: 14, y: y, width: rowW, height: rowH))
            row.wantsLayer = true
            row.layer?.backgroundColor = Self.cgColor(tokens.panel)
            row.layer?.cornerRadius = controlRadius
            row.layer?.borderWidth = CGFloat(tokens.borderPx)
            row.layer?.borderColor = Self.cgColor(tokens.border)

            let textW = rowW - 134
            let trigLabel = Self.makeLabel(frame: NSRect(x: 10, y: 8, width: textW, height: 18))
            trigLabel.stringValue = snippet.trigger
            trigLabel.font = Self.bodyFont(size: 12.5, monospace: true, bold: true)
            trigLabel.textColor = Self.nsColor(tokens.accent)
            trigLabel.lineBreakMode = .byTruncatingTail
            row.addSubview(trigLabel)

            let expLabel = Self.makeLabel(frame: NSRect(x: 10, y: 28, width: textW, height: 18))
            expLabel.stringValue = snippet.expansion
            expLabel.font = Self.bodyFont(size: 12, monospace: isFun, bold: false)
            expLabel.textColor = Self.nsColor(tokens.text)
            expLabel.lineBreakMode = .byTruncatingTail
            row.addSubview(expLabel)

            let copyBtn = Self.makeActionButton(title: "Copy", frame: NSRect(x: rowW - 116, y: 14, width: 50, height: 26))
            copyBtn.identifier = NSUserInterfaceItemIdentifier(snippet.id)
            copyBtn.target = self
            copyBtn.action = #selector(handleCopySnippetTap(_:))
            Self.styleButton(
                copyBtn,
                fill: tokens.panel2,
                border: tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: tokens.text,
                font: Self.bodyFont(size: 11, monospace: isFun, bold: false),
                cornerRadius: controlRadius
            )
            row.addSubview(copyBtn)

            let deleteBtn = Self.makeActionButton(title: "Delete", frame: NSRect(x: rowW - 60, y: 14, width: 52, height: 26))
            deleteBtn.identifier = NSUserInterfaceItemIdentifier(snippet.id)
            deleteBtn.target = self
            deleteBtn.action = #selector(handleDeleteSnippetTap(_:))
            Self.styleButton(
                deleteBtn,
                fill: tokens.panel2,
                border: tokens.border,
                borderWidth: CGFloat(tokens.borderPx),
                textColor: tokens.err,
                font: Self.bodyFont(size: 11, monospace: isFun, bold: false),
                cornerRadius: controlRadius
            )
            row.addSubview(deleteBtn)

            docView.addSubview(row)
            y += rowH + 8
        }

        docView.frame = NSRect(x: 0, y: 0, width: paneW, height: max(scroll.bounds.height, y + 8))
        scroll.documentView = docView
        contentHostView.addSubview(scroll)
    }

    private func buildSettingsView(tokens: SpeakThemeTokens, isFun: Bool, controlRadius: CGFloat) {
        let paneW = contentHostView.bounds.width
        let paneH = contentHostView.bounds.height
        let scroll = NSScrollView(frame: NSRect(x: 0, y: 0, width: paneW, height: paneH))
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.borderType = .noBorder

        let docView = FlippedStudioView(frame: NSRect(x: 0, y: 0, width: paneW, height: paneH))
        let rowW = paneW - 28
        var y: CGFloat = 14
        let rowH: CGFloat = 38

        func addRow(title: String, control: NSView) {
            let row = FlippedStudioView(frame: NSRect(x: 14, y: y, width: rowW, height: rowH))
            row.wantsLayer = true
            row.layer?.backgroundColor = Self.cgColor(tokens.panel)
            row.layer?.cornerRadius = controlRadius
            row.layer?.borderWidth = CGFloat(tokens.borderPx)
            row.layer?.borderColor = Self.cgColor(tokens.border)

            let label = Self.makeLabel(frame: NSRect(x: 12, y: 10, width: 200, height: 18))
            label.stringValue = title
            label.font = Self.bodyFont(size: 12.5, monospace: isFun, bold: false)
            label.textColor = Self.nsColor(tokens.text)
            row.addSubview(label)
            row.addSubview(control)
            docView.addSubview(row)
            y += rowH + 8
        }

        // 1. Pill Position (Top / Bottom -> speak.position)
        let posSeg = NSSegmentedControl(labels: ["Top", "Bottom"], trackingMode: .selectOne, target: self, action: #selector(handlePositionChanged(_:)))
        posSeg.frame = NSRect(x: rowW - 156, y: 7, width: 144, height: 24)
        posSeg.selectedSegment = (viewModel.config.panelPosition == "top") ? 0 : 1
        addRow(title: "Pill Position", control: posSeg)

        // 2. Auto-Paste (speak.auto_paste)
        let autoPasteToggle = NSButton(checkboxWithTitle: "", target: self, action: #selector(handleAutoPasteChanged(_:)))
        autoPasteToggle.frame = NSRect(x: rowW - 34, y: 9, width: 22, height: 20)
        autoPasteToggle.state = viewModel.config.autoPaste ? .on : .off
        addRow(title: "Auto-Paste", control: autoPasteToggle)

        // 3. Encrypt Vault (.owoe) (speak.encrypt)
        let encryptToggle = NSButton(checkboxWithTitle: "", target: self, action: #selector(handleEncryptChanged(_:)))
        encryptToggle.frame = NSRect(x: rowW - 34, y: 9, width: 22, height: 20)
        encryptToggle.state = viewModel.config.encrypt ? .on : .off
        addRow(title: "Encrypt Vault (.owoe)", control: encryptToggle)

        // 4. Compute Engine (Apple ANE / GPU -> speak.compute_units)
        let computeSeg = NSSegmentedControl(labels: ["Apple ANE", "GPU"], trackingMode: .selectOne, target: self, action: #selector(handleComputeUnitsChanged(_:)))
        computeSeg.frame = NSRect(x: rowW - 176, y: 7, width: 164, height: 24)
        computeSeg.selectedSegment = (viewModel.config.computeMode == .cpuAndGPU) ? 1 : 0
        addRow(title: "Compute Engine", control: computeSeg)

        // 5. Theme (canonical + custom BiomePacks -> global display.biome; restricted to minimal packs under NATIVE_MINIMAL_ONLY)
        let biomePopup = NSPopUpButton(frame: NSRect(x: rowW - 186, y: 6, width: 174, height: 26), pullsDown: false)
        biomePopup.target = self
        biomePopup.action = #selector(handleDisplayBiomeChanged(_:))
        let catalog = BiomeCatalog.load()
        let available = viewModel.availableDisplayBiomes
        for slug in available {
            let item = NSMenuItem(title: catalog.displayName(for: slug), action: nil, keyEquivalent: "")
            item.representedObject = slug
            biomePopup.menu?.addItem(item)
        }
        let activeSlug = Self.activeThemePopupSlug(for: viewModel, catalog: catalog)
        if activeSlug == BiomeCatalog.customColorSchemeID, !available.contains(activeSlug) {
            let customItem = NSMenuItem(title: "Custom Scheme", action: nil, keyEquivalent: "")
            customItem.representedObject = BiomeCatalog.customColorSchemeID
            biomePopup.menu?.addItem(customItem)
        }
        if let idx = biomePopup.itemArray.firstIndex(where: { ($0.representedObject as? String) == activeSlug }) {
            biomePopup.selectItem(at: idx)
        }
        addRow(title: "Theme", control: biomePopup)

        scroll.identifier = NSUserInterfaceItemIdentifier("settings")
        let camToggle = NSButton(checkboxWithTitle: "", target: self, action: #selector(handleCameraOverlayChanged(_:)))
        camToggle.frame = NSRect(x: rowW - 34, y: 9, width: 22, height: 20)
        camToggle.state = viewModel.config.cameraOverlay ? .on : .off
        camToggle.setAccessibilityLabel("Camera Overlay")
        addRow(title: "Camera Overlay", control: camToggle)

        func setupRow(_ title: String, status: String, target: SpeakSetupTarget, action: String?) {
            let area = FlippedStudioView(frame: NSRect(x: 153, y: 0, width: rowW - 165, height: rowH))
            let width = area.bounds.width
            let label = Self.makeLabel(frame: NSRect(x: 0, y: 10, width: width - (action == nil ? 0 : 92), height: 18))
            label.stringValue = status
            label.alignment = .right
            label.font = Self.bodyFont(size: 11, monospace: isFun, bold: false)
            label.textColor = Self.nsColor(tokens.text)
            area.addSubview(label)
            if let action {
                let button = Self.makeActionButton(title: action, frame: NSRect(x: width - 84, y: 6, width: 84, height: 26))
                button.identifier = NSUserInterfaceItemIdentifier(target.rawValue)
                button.setAccessibilityLabel("\(title) · \(action)")
                button.target = self
                button.action = #selector(handleSetup(_:))
                Self.styleButton(button, fill: tokens.panel2, border: tokens.borderHi,
                                 borderWidth: CGFloat(tokens.borderPx), textColor: tokens.text,
                                 font: Self.bodyFont(size: 11, monospace: isFun, bold: false), cornerRadius: controlRadius)
                area.addSubview(button)
            }
            addRow(title: title, control: area)
        }
        setupRow("Virtual Camera", status: viewModel.cameraExtensionStatusLabel, target: .cameraExtension,
                 action: viewModel.cameraExtensionActionTitle)
        let permissions = viewModel.permissions
        let rows: [(String, SpeakSetupTarget, SpeakPermission)] = [
            ("Camera", .camera, permissions.camera),
            ("Microphone", .microphone, permissions.microphone),
            ("Speech Recognition", .speech, permissions.speech),
            ("Accessibility", .accessibility, permissions.accessibility),
        ]
        for (title, target, permission) in rows {
            setupRow(title, status: permission.label, target: target, action: permission.actionTitle)
        }

        // 8. Vault path row (`~/.owo/products/speak`) + Reveal button
        let vaultRow = FlippedStudioView(frame: NSRect(x: 14, y: y, width: rowW, height: 38))
        vaultRow.wantsLayer = true
        vaultRow.layer?.backgroundColor = Self.cgColor(tokens.panel)
        vaultRow.layer?.cornerRadius = controlRadius
        vaultRow.layer?.borderWidth = CGFloat(tokens.borderPx)
        vaultRow.layer?.borderColor = Self.cgColor(tokens.border)

        let pathLbl = Self.makeLabel(frame: NSRect(x: 12, y: 10, width: rowW - 96, height: 18))
        pathLbl.stringValue = viewModel.vaultDisplayPath
        pathLbl.font = Self.bodyFont(size: 11.5, monospace: true, bold: false)
        pathLbl.textColor = Self.nsColor(tokens.muted)
        pathLbl.lineBreakMode = .byTruncatingMiddle
        vaultRow.addSubview(pathLbl)

        let revealBtn = Self.makeActionButton(title: "Reveal", frame: NSRect(x: rowW - 72, y: 6, width: 62, height: 26))
        revealBtn.target = self
        revealBtn.action = #selector(handleRevealVaultTap(_:))
        Self.styleButton(
            revealBtn,
            fill: tokens.panel2,
            border: tokens.border,
            borderWidth: CGFloat(tokens.borderPx),
            textColor: tokens.text,
            font: Self.bodyFont(size: 11, monospace: isFun, bold: false),
            cornerRadius: controlRadius
        )
        vaultRow.addSubview(revealBtn)
        docView.addSubview(vaultRow)
        y += 52

        docView.frame = NSRect(x: 0, y: 0, width: paneW, height: max(scroll.bounds.height, y))
        scroll.documentView = docView
        contentHostView.addSubview(scroll)
    }

    private func flashCopiedFeedback() {
        copiedResetGeneration &+= 1
        let gen = copiedResetGeneration
        showingCopiedBadge = true
        renderAll()
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.2) { [weak self] in
            MainActor.assumeIsolated {
                guard let self, self.copiedResetGeneration == gen else { return }
                self.showingCopiedBadge = false
                self.renderAll()
            }
        }
    }

    // MARK: - Actions

    @objc private func handleNavTap(_ sender: NSButton) {
        let order = SpeakStudioLayout.navigationOrder
        guard sender.tag >= 0, sender.tag < order.count else { return }
        viewModel.selectTab(order[sender.tag])
    }

    @objc private func handleDockDictationTap(_ sender: Any?) {
        viewModel.toggleDictation()
    }

    @objc private func handleDockMeetingTap(_ sender: Any?) {
        viewModel.toggleMeeting()
    }

    @objc private func handlePinTap(_ sender: Any?) {
        _ = togglePin()
    }

    @objc private func handleCloseTap(_ sender: Any?) {
        close()
    }

    @objc private func handleSelectRecordTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        viewModel.toggleRecordSelection(id: id)
    }

    @objc private func handleCopyDictationTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        if viewModel.copyDictation(id: id) {
            flashCopiedFeedback()
        }
    }

    @objc private func handleDeleteDictationTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        Task { await viewModel.deleteDictation(id: id) }
    }

    @objc private func handleCopyMeetingTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        if viewModel.copyMeeting(id: id) {
            flashCopiedFeedback()
        }
    }

    @objc private func handleDeleteMeetingTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        Task { await viewModel.deleteMeeting(id: id) }
    }

    @objc private func handleAddSnippetTap(_ sender: Any?) {
        let trigger = snippetTriggerField?.stringValue ?? ""
        let expansion = snippetExpansionField?.stringValue ?? ""
        Task {
            guard await viewModel.addSnippet(trigger: trigger, expansion: expansion) != nil,
                  snippetTriggerField?.stringValue == trigger,
                  snippetExpansionField?.stringValue == expansion else { return }
            snippetTriggerField?.stringValue = ""
            snippetExpansionField?.stringValue = ""
        }
    }

    @objc private func handleCopySnippetTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        if viewModel.copySnippet(id: id) {
            flashCopiedFeedback()
        }
    }

    @objc private func handleDeleteSnippetTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        Task { await viewModel.deleteSnippet(id: id) }
    }

    @objc private func handlePositionChanged(_ sender: NSSegmentedControl) {
        let value = (sender.selectedSegment == 0) ? "top" : "bottom"
        _ = viewModel.updateSetting(key: "speak.position", value: .string(value))
    }

    @objc private func handleAutoPasteChanged(_ sender: NSButton) {
        _ = viewModel.updateSetting(key: "speak.auto_paste", value: .bool(sender.state == .on))
    }

    @objc private func handleEncryptChanged(_ sender: NSButton) {
        _ = viewModel.updateSetting(key: "speak.encrypt", value: .bool(sender.state == .on))
    }

    @objc private func handleComputeUnitsChanged(_ sender: NSSegmentedControl) {
        let raw = (sender.selectedSegment == 1)
            ? CoreMLANEASREngine.ComputeMode.cpuAndGPU.rawValue
            : CoreMLANEASREngine.ComputeMode.cpuAndNeuralEngine.rawValue
        _ = viewModel.updateSetting(key: "speak.compute_units", value: .string(raw))
    }

    private static func activeThemePopupSlug(
        for viewModel: SpeakStudioViewModel,
        catalog: BiomeCatalog = BiomeCatalog.load()
    ) -> String {
        let resolved = SpeakDisplayPolicy.normalizeAndClampAppearance(
            skin: viewModel.config.skin,
            biome: viewModel.config.displayBiome,
            palette: viewModel.config.displayColorScheme,
            nativeMinimalOnly: viewModel.isNativeMinimalOnlyEnforced,
            catalog: catalog
        )
        return (resolved.biome == BiomeCatalog.defaultBiomeID)
            ? resolved.palette
            : resolved.biome
    }

    @objc private func handleDisplayBiomeChanged(_ sender: NSPopUpButton) {
        guard let slug = sender.selectedItem?.representedObject as? String else { return }
        if slug == BiomeCatalog.customColorSchemeID { return }
        if !viewModel.updateDisplayBiome(slug) {
            let activeSlug = Self.activeThemePopupSlug(for: viewModel)
            if let idx = sender.itemArray.firstIndex(where: { ($0.representedObject as? String) == activeSlug }) {
                sender.selectItem(at: idx)
            }
        }
    }

    @objc private func handleCameraOverlayChanged(_ sender: NSButton) {
        let enabled = sender.state == .on
        sender.state = viewModel.config.cameraOverlay ? .on : .off
        Task { await viewModel.setOverlay(enabled) }
    }

    @objc private func recheckPermissions() {
        if viewModel.selectedTab == .settings { viewModel.refreshCameraExtensionStatus() }
    }

    @objc private func handleSetup(_ sender: NSButton) {
        guard let raw = sender.identifier?.rawValue, let target = SpeakSetupTarget(rawValue: raw) else { return }
        Task { await viewModel.requestSetup(target) }
    }

    @objc private func handleRevealVaultTap(_ sender: Any?) {
        viewModel.revealVault()
    }

    public func control(_ control: NSControl, textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
        if commandSelector == #selector(NSResponder.insertNewline(_:)), control === snippetExpansionField {
            handleAddSnippetTap(nil)
            return true
        }
        return false
    }

    // MARK: - Formatting & Styling Helpers

    private static let dateFormatter: DateFormatter = {
        let df = DateFormatter()
        df.dateStyle = .short
        df.timeStyle = .short
        return df
    }()

    public static func formatMetadata(_ record: SpeakRecord) -> String {
        let ts: String
        if record.createdAtMs >= 1_000_000_000_000 {
            ts = dateFormatter.string(from: Date(timeIntervalSince1970: Double(record.createdAtMs) / 1_000.0))
        } else {
            ts = "\(record.createdAtMs)ms"
        }
        let secs = String(format: "%.1fs", Double(record.durationMs) / 1_000.0)
        return "\(ts) · \(secs)"
    }

    private static func nsRect(_ rect: LayoutRect) -> NSRect {
        NSRect(x: rect.x, y: rect.y, width: rect.width, height: rect.height)
    }

    private static func nsColor(_ c: RGBA8Color) -> NSColor {
        NSColor(
            srgbRed: CGFloat(c.r) / 255.0,
            green: CGFloat(c.g) / 255.0,
            blue: CGFloat(c.b) / 255.0,
            alpha: CGFloat(c.a) / 255.0
        )
    }

    private static func cgColor(_ c: RGBA8Color) -> CGColor {
        nsColor(c).cgColor
    }

    private static func makeLabel(frame: NSRect) -> NSTextField {
        let lbl = NSTextField(labelWithString: "")
        lbl.frame = frame
        lbl.isBezeled = false
        lbl.drawsBackground = false
        lbl.isEditable = false
        lbl.isSelectable = false
        return lbl
    }

    private static func makeActionButton(title: String, frame: NSRect) -> NSButton {
        let btn = NSButton(frame: frame)
        btn.title = title
        btn.isBordered = false
        btn.wantsLayer = true
        return btn
    }

    private static func styleButton(
        _ btn: NSButton,
        fill: RGBA8Color,
        border: RGBA8Color,
        borderWidth: CGFloat,
        textColor: RGBA8Color,
        font: NSFont,
        cornerRadius: CGFloat
    ) {
        btn.wantsLayer = true
        btn.layer?.backgroundColor = cgColor(fill)
        btn.layer?.borderColor = cgColor(border)
        btn.layer?.borderWidth = borderWidth
        btn.layer?.cornerRadius = cornerRadius
        let style = NSMutableParagraphStyle()
        style.alignment = btn.alignment
        btn.attributedTitle = NSAttributedString(
            string: btn.title,
            attributes: [
                .font: font,
                .foregroundColor: nsColor(textColor),
                .paragraphStyle: style,
            ]
        )
    }

    private static func headerFont(size: CGFloat, monospace: Bool) -> NSFont {
        bodyFont(size: size, monospace: monospace, bold: true)
    }

    private static func bodyFont(size: CGFloat, monospace: Bool, bold: Bool) -> NSFont {
        if monospace {
            if let proto = NSFont(name: bold ? "0xProto-Bold" : "0xProto-Regular", size: size) {
                return proto
            }
            return NSFont.monospacedSystemFont(ofSize: size, weight: bold ? .bold : .regular)
        }
        return NSFont.systemFont(ofSize: size, weight: bold ? .semibold : .regular)
    }
}

/// Defers `SpeakStudioWindowController` (and `NSPanel`/AppKit layer) allocation until the first `open` or `toggle`.
/// Factories are expected to read live state/skin/config on instantiation, so updates before instantiation are no-ops.
@MainActor
public final class LazySpeakStudioWindowHost {
    private var factory: (@MainActor () -> SpeakStudioWindowController)?
    private var controller: SpeakStudioWindowController?

    public init(factory: (@MainActor () -> SpeakStudioWindowController)? = nil) {
        self.factory = factory
    }

    public var isInstantiated: Bool {
        controller != nil
    }

    public var isVisible: Bool {
        controller?.isVisible ?? false
    }

    public var currentController: SpeakStudioWindowController? {
        controller
    }

    public func setFactory(_ factory: @escaping @MainActor () -> SpeakStudioWindowController) {
        self.factory = factory
    }

    public func open(tab: SpeakPanelTab? = nil, activateApp: Bool = true) {
        guard let controller = getOrCreateController() else { return }
        controller.open(tab: tab, activateApp: activateApp)
    }

    public func toggle(activateApp: Bool = true) {
        guard let controller = getOrCreateController() else { return }
        controller.toggle(activateApp: activateApp)
    }

    public func close() {
        controller?.close()
    }

    public func apply(state: SpeakState, activeMeeting: MeetingSession?) {
        controller?.apply(state: state, activeMeeting: activeMeeting)
    }

    public func apply(skin: any SpeakSkin) {
        controller?.apply(skin: skin)
    }

    public func apply(config: SpeakRuntimeConfig, isNativeMinimalOnlyEnforced: Bool) {
        controller?.apply(config: config, isNativeMinimalOnlyEnforced: isNativeMinimalOnlyEnforced)
    }

    public func refreshCameraExtensionStatus() {
        controller?.refreshCameraExtensionStatus()
    }

    public func reset() {
        controller?.close()
        controller = nil
        factory = nil
    }

    private func getOrCreateController() -> SpeakStudioWindowController? {
        if let controller {
            return controller
        }
        guard let factory else { return nil }
        let created = factory()
        controller = created
        return created
    }
}
