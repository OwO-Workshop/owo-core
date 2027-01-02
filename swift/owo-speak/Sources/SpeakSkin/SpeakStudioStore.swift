import AppKit
import Darwin
import Foundation
import OwoCtlSwift
import OwoKit
import OwoSpeakCore
import SpeakCameraContract

// MARK: - Pure Equatable Studio Theme, Snapshot & Render-State Types

/// Pure, `Equatable` visual tokens and appearance flags projected from a `SpeakSkin` into Studio UI
/// and offscreen capture (`SpeakOffscreenRenderer`), eliminating existential `any SpeakSkin` state bags.
public struct SpeakStudioThemeState: Sendable, Equatable {
    /// Default Boring-mode minimal theme state (`slate-dark`).
    public static let defaultMinimal = SpeakStudioThemeState(from: NativeMinimalSkin())

    /// Active skin family identifier (`native-minimal` vs `pixel-biome`).
    public let skinID: SpeakSkinID
    /// Canonical visual spec slug disambiguating `Equatable` skins whose token tables may match.
    public let visualSlug: String
    /// Resolved palette color and border tokens.
    public let tokens: SpeakThemeTokens
    /// `true` for pixel biomes (sharp corners, monospace chrome, uppercase headings).
    public let usesPixelAssets: Bool
    /// `true` for light palettes (drives AppKit `.aqua` vs `.darkAqua` window appearance).
    public let isLightAppearance: Bool

    /// Creates an explicit Studio theme state.
    public init(
        skinID: SpeakSkinID,
        visualSlug: String,
        tokens: SpeakThemeTokens,
        usesPixelAssets: Bool,
        isLightAppearance: Bool
    ) {
        self.skinID = skinID
        self.visualSlug = visualSlug
        self.tokens = tokens
        self.usesPixelAssets = usesPixelAssets
        self.isLightAppearance = isLightAppearance
    }

    /// Extracts pure `Equatable` theme tokens from any `SpeakSkin`.
    public init(from skin: any SpeakSkin) {
        self.init(
            skinID: skin.id,
            visualSlug: skin.visualSpec.slug,
            tokens: skin.themeTokens,
            usesPixelAssets: skin.usesPixelAssets,
            isLightAppearance: skin.isLightAppearance
        )
    }
}

/// Authoritative daemon/control-plane snapshot projected onto `@MainActor` for deterministic Studio rendering.
public struct SpeakStudioDaemonSnapshot: Sendable, Equatable {
    internal static let defaultVaultDisplayPath = "~/.owo/products/speak"

    /// Current live dictation/meeting FSM state.
    public var speakState: SpeakState
    /// Active meeting session when recording a meeting, or `nil`.
    public var activeMeeting: MeetingSession?
    /// Persisted dictation history sorted newest-first.
    public var dictations: [SpeakRecord]
    /// Persisted meeting transcripts sorted newest-first.
    public var meetings: [SpeakRecord]
    /// Persisted voice snippets sorted newest-first.
    public var snippets: [SpeakSnippetRecord]
    /// Authoritative runtime configuration (`speak.*` + `display.*`).
    public var config: SpeakRuntimeConfig
    /// Active visual theme tokens and appearance metadata.
    public var theme: SpeakStudioThemeState
    /// Whether compile-time, env, CLI, or config `NATIVE_MINIMAL_ONLY` policy is enforced.
    public var isNativeMinimalOnlyEnforced: Bool
    /// `true` when connected to `owod`; `false` in standalone LKG mode.
    public var isSyncedToOwod: Bool
    /// Latest `owod` config revision applied locally.
    public var appliedConfigRev: UInt64
    /// Latest macOS TCC permissions snapshot.
    public var permissions: SpeakPermissionsSnapshot
    /// Latest virtual camera system-extension status.
    public var cameraExtensionStatus: CameraExtensionStatus
    /// Home-contracted vault path displayed in Settings (`~/.owo/products/speak`).
    public var vaultDisplayPath: String

    /// Creates an authoritative Studio daemon snapshot.
    public init(
        speakState: SpeakState = .idle,
        activeMeeting: MeetingSession? = nil,
        dictations: [SpeakRecord] = [],
        meetings: [SpeakRecord] = [],
        snippets: [SpeakSnippetRecord] = [],
        config: SpeakRuntimeConfig = .defaultConfig,
        theme: SpeakStudioThemeState = .defaultMinimal,
        isNativeMinimalOnlyEnforced: Bool = SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly,
        isSyncedToOwod: Bool = false,
        appliedConfigRev: UInt64 = 0,
        permissions: SpeakPermissionsSnapshot = SpeakPermissionsSnapshot(
            micGranted: true,
            speechGranted: true,
            accessibilityTrusted: true,
            cameraGranted: true
        ),
        cameraExtensionStatus: CameraExtensionStatus = .devBuildNoExtension,
        vaultDisplayPath: String = "~/.owo/products/speak"
    ) {
        self.speakState = speakState
        self.activeMeeting = activeMeeting
        self.dictations = dictations
        self.meetings = meetings
        self.snippets = snippets
        self.config = config
        self.theme = theme
        self.isNativeMinimalOnlyEnforced = isNativeMinimalOnlyEnforced
        self.isSyncedToOwod = isSyncedToOwod
        self.appliedConfigRev = appliedConfigRev
        self.permissions = permissions
        self.cameraExtensionStatus = cameraExtensionStatus
        self.vaultDisplayPath = vaultDisplayPath
    }

    /// Contracts `homeDirectory` prefix to `~` so personal usernames never leak into UI or offscreen PNGs.
    public static func formatDisplayPath(
        _ path: String,
        homeDirectory: String = FileManager.default.homeDirectoryForCurrentUser.path
    ) -> String {
        if path == homeDirectory {
            return "~"
        }
        if !homeDirectory.isEmpty, path.hasPrefix(homeDirectory + "/") {
            return "~" + String(path.dropFirst(homeDirectory.count))
        }
        return path
    }
}

/// Local Studio UI interaction state combined with `SpeakStudioDaemonSnapshot` to project `SpeakStudioRenderState`.
///
/// Tracks error provenance across three disjoint channels (`actionErrorMessage`, `vaultRefreshErrorMessage`,
/// and `stateErrorMessage`) so background vault refreshes never erase active command or FSM errors.
public struct SpeakStudioUIState: Sendable, Equatable {
    /// Currently active left-rail navigation tab.
    public var selectedTab: SpeakPanelTab
    /// Whether the Studio window floats above regular windows (`.floating` vs `.normal`).
    public var isPinned: Bool
    /// Whether the Studio window is currently shown.
    public var isVisible: Bool
    /// Record ID currently expanded to show full multi-line text, or `nil`.
    public var selectedRecordID: String?
    /// Whether the transient `"Copied"` / `"COPIED"` header badge is currently active.
    public var showingCopiedFeedback: Bool
    /// Error banner raised by an explicit user mutation, validation failure, or clipboard error.
    public var actionErrorMessage: String?
    /// Error banner raised by `refreshVault()`; cleared exclusively by a clean `refreshVault()` pass.
    public var vaultRefreshErrorMessage: String?
    /// Error banner derived from `SpeakState.error`; persists across tab switches until FSM recovers.
    public var stateErrorMessage: String?
    /// Connected `owod` config revision returned by `config.set` while awaiting `config.changed` confirmation.
    public var savedConfigRev: UInt64?

    /// Creates local Studio UI interaction state.
    public init(
        selectedTab: SpeakPanelTab = .dictations,
        isPinned: Bool = false,
        isVisible: Bool = false,
        selectedRecordID: String? = nil,
        showingCopiedFeedback: Bool = false,
        actionErrorMessage: String? = nil,
        vaultRefreshErrorMessage: String? = nil,
        stateErrorMessage: String? = nil,
        savedConfigRev: UInt64? = nil
    ) {
        self.selectedTab = selectedTab
        self.isPinned = isPinned
        self.isVisible = isVisible
        self.selectedRecordID = selectedRecordID
        self.showingCopiedFeedback = showingCopiedFeedback
        self.actionErrorMessage = actionErrorMessage
        self.vaultRefreshErrorMessage = vaultRefreshErrorMessage
        self.stateErrorMessage = stateErrorMessage
        self.savedConfigRev = savedConfigRev
    }
}

/// Visual tone for the Studio top-header feedback banner.
public enum SpeakStudioFeedbackTone: Sendable, Equatable {
    /// No active banner.
    case none
    /// Positive confirmation (e.g. `"Copied"` / `"COPIED"`).
    case ok
    /// Error banner (validation, Control plane rejection/timeout, vault error, or FSM error).
    case error
}

/// Visual tone for the left-rail Studio status badge.
public enum SpeakStudioStatusTone: Sendable, Equatable {
    /// Idle / ready.
    case idle
    /// Active dictation listening.
    case listening
    /// Active meeting recording (renders bold error-red accent with `MM:SS`).
    case meeting
    /// On-device transcription in progress.
    case transcribing
    /// Dictation completed/copied.
    case done
    /// FSM error active.
    case error
}

/// Projected left-rail navigation tab row.
public struct SpeakStudioNavItemState: Sendable, Equatable {
    /// Target panel tab.
    public let tab: SpeakPanelTab
    /// Display label rendered in the left rail.
    public let title: String
    /// Whether this tab is currently selected.
    public let isActive: Bool

    /// Creates a navigation item render state.
    public init(tab: SpeakPanelTab, title: String, isActive: Bool) {
        self.tab = tab
        self.title = title
        self.isActive = isActive
    }
}

/// Projected chrome state shared by window frame, left rail, dock buttons, and top header.
public struct SpeakStudioChromeState: Sendable, Equatable {
    /// Whether the window should be visible.
    public let isVisible: Bool
    /// Whether the window is pinned floating.
    public let isPinned: Bool
    /// Active visual tokens and appearance flags.
    public let theme: SpeakStudioThemeState
    /// Brand title (`"Speak"` in Boring mode, `"OWO SPEAK"` in Fun pixel mode).
    public let brandTitle: String
    /// Left-rail live status text.
    public let statusBadgeText: String
    /// Left-rail live status tone.
    public let statusBadgeTone: SpeakStudioStatusTone
    /// Whether the status badge renders bold (active meeting recording).
    public let isStatusBadgeBold: Bool
    /// Active navigation tab.
    public let selectedTab: SpeakPanelTab
    /// Ordered navigation items (`Dictations`, `Meetings`, `Snippets`, `Settings`).
    public let navItems: [SpeakStudioNavItemState]
    /// Dock dictation button title.
    public let dictationButtonTitle: String
    /// `true` while dictation is actively listening.
    public let isDictating: Bool
    /// `false` while transcribing or recording a meeting.
    public let canToggleDictation: Bool
    /// Dock meeting button title.
    public let meetingButtonTitle: String
    /// `true` while a meeting is actively recording.
    public let isRecordingMeeting: Bool
    /// `false` while transcribing or actively dictating.
    public let canToggleMeeting: Bool
    /// Top-header active section title (uppercased in pixel biomes).
    public let headerTitle: String
    /// Top-header error or copied feedback message (`""` when `.none`).
    public let headerFeedbackText: String
    /// Top-header feedback severity tone.
    public let headerFeedbackTone: SpeakStudioFeedbackTone
    /// Top-header pin toggle title (`"Pinned"` vs `"Pin"`).
    public let pinButtonTitle: String

    /// Effective AppKit window level derived from `isPinned`.
    public var windowLevel: NSWindow.Level {
        isPinned ? .floating : .normal
    }

    /// Convenience forwarding flag for light vs dark AppKit appearance.
    public var isLightAppearance: Bool {
        theme.isLightAppearance
    }
}

/// Projected dictation or meeting transcript row.
public struct SpeakStudioRecordRowState: Sendable, Equatable {
    /// Stable record identifier.
    public let id: String
    /// Transcript text (or `"(Empty transcript)"` when blank).
    public let displayText: String
    /// Formatted timestamp and duration metadata.
    public let metadataText: String
    /// Whether the row is expanded for full multi-line reading.
    public let isExpanded: Bool

    /// Creates a transcript row render state.
    public init(id: String, displayText: String, metadataText: String, isExpanded: Bool) {
        self.id = id
        self.displayText = displayText
        self.metadataText = metadataText
        self.isExpanded = isExpanded
    }
}

/// Projected content state for either the Dictations or Meetings tab.
public struct SpeakStudioRecordsTabState: Sendable, Equatable {
    /// Live meeting recording banner (`"Recording MM:SS"` / `"RECORDING MM:SS"`), or `nil`.
    public let recordingBannerText: String?
    /// Ordered newest-first transcript rows.
    public let rows: [SpeakStudioRecordRowState]
    /// Placeholder message shown when `rows` is empty, or `nil`.
    public let emptyMessage: String?

    /// Creates a records tab render state.
    public init(recordingBannerText: String?, rows: [SpeakStudioRecordRowState], emptyMessage: String?) {
        self.recordingBannerText = recordingBannerText
        self.rows = rows
        self.emptyMessage = emptyMessage
    }
}

/// Projected voice-snippet row.
public struct SpeakStudioSnippetRowState: Sendable, Equatable {
    /// Stable snippet identifier.
    public let id: String
    /// Spoken trigger phrase.
    public let trigger: String
    /// Replacement expansion text.
    public let expansion: String

    /// Creates a snippet row render state.
    public init(id: String, trigger: String, expansion: String) {
        self.id = id
        self.trigger = trigger
        self.expansion = expansion
    }
}

/// Projected content state for the Snippets tab.
public struct SpeakStudioSnippetsTabState: Sendable, Equatable {
    /// Ordered newest-first snippet rows.
    public let rows: [SpeakStudioSnippetRowState]
    /// Placeholder message shown when `rows` is empty, or `nil`.
    public let emptyMessage: String?

    /// Creates a snippets tab render state.
    public init(rows: [SpeakStudioSnippetRowState], emptyMessage: String?) {
        self.rows = rows
        self.emptyMessage = emptyMessage
    }
}

/// Projected entry in the Settings Theme picker popup.
public struct SpeakStudioThemeOption: Sendable, Equatable {
    /// Canonical or custom BiomePack / color-scheme slug.
    public let slug: String
    /// Human-readable display name resolved from `BiomeCatalog`.
    public let displayName: String
    /// Whether this option matches the active effective theme.
    public let isSelected: Bool
    /// `false` for read-only synthetic entries (e.g. `"Custom Scheme"`).
    public let isSelectable: Bool

    /// Creates a theme picker option.
    public init(slug: String, displayName: String, isSelected: Bool, isSelectable: Bool = true) {
        self.slug = slug
        self.displayName = displayName
        self.isSelected = isSelected
        self.isSelectable = isSelectable
    }
}

/// Projected label/value summary for one Settings row rendered by `SpeakOffscreenRenderer`.
public struct SpeakStudioSettingValueRow: Sendable, Equatable {
    /// Setting label matching AppKit `SpeakStudioWindowController`.
    public let title: String
    /// Formatted active value label (`"Top"`, `"On"`, `"Apple ANE"`, clamped theme display name, etc.).
    public let valueLabel: String

    /// Creates a setting summary row.
    public init(title: String, valueLabel: String) {
        self.title = title
        self.valueLabel = valueLabel
    }
}

/// Projected setup/permission row shared identically by AppKit and `SpeakOffscreenRenderer`.
public struct SpeakStudioPermissionRowState: Sendable, Equatable {
    /// Target permission or virtual camera extension handled by `speak.request_permission`.
    public let target: SpeakSetupTarget
    /// Row label (`"Virtual Camera"`, `"Camera"`, `"Microphone"`, `"Speech Recognition"`, `"Accessibility"`).
    public let title: String
    /// Human-readable status text.
    public let status: String
    /// Action button label (`"Allow"`, `"Settings"`, `"Enable"`, `"Approve"`, `"Retry"`), or `nil` when granted/restricted.
    public let actionTitle: String?

    /// Creates a permission/setup row render state.
    public init(
        target: SpeakSetupTarget,
        title: String,
        status: String,
        actionTitle: String?
    ) {
        self.target = target
        self.title = title
        self.status = status
        self.actionTitle = actionTitle
    }
}

/// Projected Vault path + Reveal action row rendered identically by AppKit and `SpeakOffscreenRenderer`.
public struct SpeakStudioVaultRowState: Sendable, Equatable {
    /// Home-contracted vault path (`~/.owo/products/speak`).
    public let displayPath: String
    /// Reveal button label (`"Reveal"`).
    public let actionTitle: String

    /// Creates a Vault reveal row render state.
    public init(displayPath: String, actionTitle: String = "Reveal") {
        self.displayPath = displayPath
        self.actionTitle = actionTitle
    }
}

/// Projected content state for the Settings tab containing only rendered UI data so non-rendered
/// config-revision metadata never triggers spurious AppKit `NSScrollView` rebuilds.
public struct SpeakStudioSettingsTabState: Sendable, Equatable {
    /// Docked pill vertical position (`top` vs `bottom`).
    public let panelPosition: SpeakPanelPosition
    /// Whether transcripts auto-paste into the focused app.
    public let autoPaste: Bool
    /// Whether vault records are encrypted at rest (`.owoe`).
    public let encrypt: Bool
    /// On-device CoreML compute target (`cpuAndNeuralEngine` vs `cpuAndGPU`).
    public let computeMode: CoreMLANEASREngine.ComputeMode
    /// Selectable (and optional read-only custom) themes clamped by `NATIVE_MINIMAL_ONLY`.
    public let availableThemeOptions: [SpeakStudioThemeOption]
    /// Active clamped theme slug selected in the Theme popup.
    public let activeThemeSlug: String
    /// Active clamped theme display name.
    public let activeThemeLabel: String
    /// Whether virtual camera overlay is enabled.
    public let cameraOverlay: Bool
    /// Canonical 6 setting label/value summaries matching AppKit Settings order.
    public let settingValueRows: [SpeakStudioSettingValueRow]
    /// Canonical 5 setup/permission rows (`Virtual Camera`, `Camera`, `Microphone`, `Speech Recognition`, `Accessibility`).
    public let permissionRows: [SpeakStudioPermissionRowState]
    /// Vault path display and Reveal button row.
    public let vaultRow: SpeakStudioVaultRowState
    /// Whether opening Settings scrolls directly to the permissions section (missing required audio TCC).
    public let scrollToPermissionsOnOpen: Bool
}

/// Pure, deterministic `Equatable` projection consumed identically by both AppKit
/// `SpeakStudioWindowController` and `SpeakOffscreenRenderer`.
public struct SpeakStudioRenderState: Sendable, Equatable {
    /// Canonical 4-tab navigation order.
    public static let navigationOrder: [SpeakPanelTab] = SpeakStudioLayout.navigationOrder

    /// Window chrome, rail, dock, and header state.
    public let chrome: SpeakStudioChromeState
    /// Dictations history tab state.
    public let dictationsTab: SpeakStudioRecordsTabState
    /// Meetings history tab state.
    public let meetingsTab: SpeakStudioRecordsTabState
    /// Snippets management tab state.
    public let snippetsTab: SpeakStudioSnippetsTabState
    /// Settings, permissions, and Vault reveal tab state.
    public let settingsTab: SpeakStudioSettingsTabState

    /// Canonical display title for each navigation tab.
    public static func title(for tab: SpeakPanelTab) -> String {
        switch tab {
        case .dictations: return "Dictations"
        case .meetings: return "Meetings"
        case .snippets: return "Snippets"
        case .settings: return "Settings"
        }
    }

    internal static func cameraExtensionLabel(
        status: CameraExtensionStatus,
        permissions: SpeakPermissionsSnapshot
    ) -> String {
        switch status {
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

    internal static func cameraExtensionActionTitle(
        status: CameraExtensionStatus,
        permissions: SpeakPermissionsSnapshot
    ) -> String? {
        guard permissions.cameraGranted else { return nil }
        switch status {
        case .notInstalled: return "Enable"
        case .needsApproval: return "Approve"
        case .activationFailed: return "Retry"
        default: return nil
        }
    }

    private static let dateFormatterLock = NSLock()
    private static let dateFormatter: DateFormatter = {
        let df = DateFormatter()
        df.dateStyle = .short
        df.timeStyle = .short
        return df
    }()

    internal static func formatMetadata(_ record: SpeakRecord) -> String {
        let ts: String
        if record.createdAtMs >= 1_000_000_000_000 {
            let date = Date(timeIntervalSince1970: Double(record.createdAtMs) / 1_000.0)
            ts = dateFormatterLock.withLock { dateFormatter.string(from: date) }
        } else {
            ts = "\(record.createdAtMs)ms"
        }
        let secs = String(format: "%.1fs", Double(record.durationMs) / 1_000.0)
        return "\(ts) · \(secs)"
    }

    /// Projects authoritative daemon state and local UI interaction state into a pure `SpeakStudioRenderState`.
    /// Clamps pixel themes under `NATIVE_MINIMAL_ONLY` using `catalog` in one single place.
    public static func project(
        snapshot: SpeakStudioDaemonSnapshot,
        ui: SpeakStudioUIState = SpeakStudioUIState(),
        catalog: BiomeCatalog = BiomeCatalog.load()
    ) -> SpeakStudioRenderState {
        let isFun = snapshot.theme.usesPixelAssets
        let isRecordingMeeting = (snapshot.activeMeeting != nil) && snapshot.speakState.isListening
        let isDictating = (snapshot.activeMeeting == nil) && snapshot.speakState.isListening

        let isTranscribing: Bool
        if case .transcribing = snapshot.speakState {
            isTranscribing = true
        } else {
            isTranscribing = false
        }

        let meetingElapsedMMSS: String?
        if isRecordingMeeting {
            if case .listening(_, let elapsedMs, _) = snapshot.speakState {
                meetingElapsedMMSS = SpeakStatusBarPresentation.formatMMSS(elapsedMs: elapsedMs)
            } else {
                meetingElapsedMMSS = "00:00"
            }
        } else {
            meetingElapsedMMSS = nil
        }

        let statusBadgeText: String
        let statusBadgeTone: SpeakStudioStatusTone
        if let mmss = meetingElapsedMMSS {
            statusBadgeText = isFun ? "MEETING \(mmss)" : "Meeting \(mmss)"
            statusBadgeTone = .meeting
        } else {
            switch snapshot.speakState {
            case .idle:
                statusBadgeText = isFun ? "READY" : "Ready"
                statusBadgeTone = .idle
            case .listening:
                statusBadgeText = isFun ? "LISTENING" : "Listening"
                statusBadgeTone = .listening
            case .transcribing:
                statusBadgeText = isFun ? "LOCAL ANE" : "Transcribing"
                statusBadgeTone = .transcribing
            case .done(_, let inserted):
                if isFun {
                    statusBadgeText = inserted ? "DONE" : "COPIED"
                } else {
                    statusBadgeText = inserted ? "Done" : "Copied"
                }
                statusBadgeTone = .done
            case .error:
                statusBadgeText = isFun ? "ERROR" : "Error"
                statusBadgeTone = .error
            }
        }

        let snapshotStateError: String?
        if case .error(_, let plainMessage) = snapshot.speakState {
            snapshotStateError = plainMessage
        } else {
            snapshotStateError = nil
        }
        let effectiveErrorMessage = ui.actionErrorMessage
            ?? ui.vaultRefreshErrorMessage
            ?? ui.stateErrorMessage
            ?? snapshotStateError

        let headerFeedbackText: String
        let headerFeedbackTone: SpeakStudioFeedbackTone
        if let err = effectiveErrorMessage, !err.isEmpty {
            headerFeedbackText = err
            headerFeedbackTone = .error
        } else if ui.showingCopiedFeedback {
            headerFeedbackText = isFun ? "COPIED" : "Copied"
            headerFeedbackTone = .ok
        } else {
            headerFeedbackText = ""
            headerFeedbackTone = .none
        }

        let navItems = navigationOrder.map { tab in
            SpeakStudioNavItemState(tab: tab, title: title(for: tab), isActive: tab == ui.selectedTab)
        }
        let selectedTitle = title(for: ui.selectedTab)

        let chrome = SpeakStudioChromeState(
            isVisible: ui.isVisible,
            isPinned: ui.isPinned,
            theme: snapshot.theme,
            brandTitle: isFun ? "OWO SPEAK" : "Speak",
            statusBadgeText: statusBadgeText,
            statusBadgeTone: statusBadgeTone,
            isStatusBadgeBold: isRecordingMeeting,
            selectedTab: ui.selectedTab,
            navItems: navItems,
            dictationButtonTitle: isDictating ? "End Dictation" : "Start Dictation (⌘⇧D)",
            isDictating: isDictating,
            canToggleDictation: !isTranscribing && !isRecordingMeeting,
            meetingButtonTitle: isRecordingMeeting ? "End Meeting" : "Start Meeting",
            isRecordingMeeting: isRecordingMeeting,
            canToggleMeeting: !isTranscribing && !isDictating,
            headerTitle: isFun ? selectedTitle.uppercased() : selectedTitle,
            headerFeedbackText: headerFeedbackText,
            headerFeedbackTone: headerFeedbackTone,
            pinButtonTitle: ui.isPinned ? "Pinned" : "Pin"
        )

        let dictationRows = snapshot.dictations.map { record in
            SpeakStudioRecordRowState(
                id: record.id,
                displayText: record.text.isEmpty ? "(Empty transcript)" : record.text,
                metadataText: formatMetadata(record),
                isExpanded: ui.selectedRecordID == record.id
            )
        }
        let dictationsTab = SpeakStudioRecordsTabState(
            recordingBannerText: nil,
            rows: dictationRows,
            emptyMessage: dictationRows.isEmpty
                ? "No saved dictations yet. Press ⌘⇧D or Start Dictation."
                : nil
        )

        let meetingRows = snapshot.meetings.map { record in
            SpeakStudioRecordRowState(
                id: record.id,
                displayText: record.text.isEmpty ? "(Empty transcript)" : record.text,
                metadataText: formatMetadata(record),
                isExpanded: ui.selectedRecordID == record.id
            )
        }
        let meetingBanner = meetingElapsedMMSS.map { isFun ? "RECORDING \($0)" : "Recording \($0)" }
        let meetingsTab = SpeakStudioRecordsTabState(
            recordingBannerText: meetingBanner,
            rows: meetingRows,
            emptyMessage: meetingRows.isEmpty
                ? "No saved meetings yet. Click Start Meeting below."
                : nil
        )

        let snippetRows = snapshot.snippets.map { snippet in
            SpeakStudioSnippetRowState(
                id: snippet.id,
                trigger: snippet.trigger,
                expansion: snippet.expansion
            )
        }
        let snippetsTab = SpeakStudioSnippetsTabState(
            rows: snippetRows,
            emptyMessage: snippetRows.isEmpty
                ? "No snippets yet. Add a trigger and expansion above."
                : nil
        )

        let minimalOnly = snapshot.isNativeMinimalOnlyEnforced
            || snapshot.config.nativeMinimalOnly
            || SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly
        let resolvedAppearance = SpeakDisplayPolicy.normalizeAndClampAppearance(
            skin: snapshot.config.skin,
            biome: snapshot.config.displayBiome,
            palette: snapshot.config.displayColorScheme,
            nativeMinimalOnly: minimalOnly,
            catalog: catalog
        )
        let activeThemeSlug = (resolvedAppearance.biome == BiomeCatalog.defaultBiomeID)
            ? resolvedAppearance.palette
            : resolvedAppearance.biome

        let availableSlugs = minimalOnly
            ? catalog.colorSchemeIDs
            : (catalog.colorSchemeIDs + catalog.allDescriptors.filter(\.isPixel).map(\.id))

        var themeOptions = availableSlugs.map { slug in
            SpeakStudioThemeOption(
                slug: slug,
                displayName: catalog.displayName(for: slug),
                isSelected: slug == activeThemeSlug,
                isSelectable: true
            )
        }
        if activeThemeSlug == BiomeCatalog.customColorSchemeID, !availableSlugs.contains(activeThemeSlug) {
            themeOptions.append(SpeakStudioThemeOption(
                slug: BiomeCatalog.customColorSchemeID,
                displayName: "Custom Scheme",
                isSelected: true,
                isSelectable: false
            ))
        }
        let activeThemeLabel = themeOptions.first(where: \.isSelected)?.displayName
            ?? catalog.displayName(for: activeThemeSlug)

        let panelPosition = SpeakPanelPosition.resolve(snapshot.config.panelPosition)
        let computeMode = snapshot.config.computeMode
        let settingValueRows: [SpeakStudioSettingValueRow] = [
            SpeakStudioSettingValueRow(
                title: "Pill Position",
                valueLabel: panelPosition == .top ? "Top" : "Bottom"
            ),
            SpeakStudioSettingValueRow(
                title: "Auto-Paste",
                valueLabel: snapshot.config.autoPaste ? "On" : "Off"
            ),
            SpeakStudioSettingValueRow(
                title: "Encrypt Vault (.owoe)",
                valueLabel: snapshot.config.encrypt ? "On" : "Off"
            ),
            SpeakStudioSettingValueRow(
                title: "Compute Engine",
                valueLabel: computeMode == .cpuAndGPU ? "GPU" : "Apple ANE"
            ),
            SpeakStudioSettingValueRow(
                title: "Theme",
                valueLabel: activeThemeLabel
            ),
            SpeakStudioSettingValueRow(
                title: "Camera Overlay",
                valueLabel: snapshot.config.cameraOverlay ? "On" : "Off"
            ),
        ]

        let perms = snapshot.permissions
        let permissionRows: [SpeakStudioPermissionRowState] = [
            SpeakStudioPermissionRowState(
                target: .cameraExtension,
                title: "Virtual Camera",
                status: cameraExtensionLabel(status: snapshot.cameraExtensionStatus, permissions: perms),
                actionTitle: cameraExtensionActionTitle(status: snapshot.cameraExtensionStatus, permissions: perms)
            ),
            SpeakStudioPermissionRowState(
                target: .camera,
                title: "Camera",
                status: perms.camera.label,
                actionTitle: perms.camera.actionTitle
            ),
            SpeakStudioPermissionRowState(
                target: .microphone,
                title: "Microphone",
                status: perms.microphone.label,
                actionTitle: perms.microphone.actionTitle
            ),
            SpeakStudioPermissionRowState(
                target: .speech,
                title: "Speech Recognition",
                status: perms.speech.label,
                actionTitle: perms.speech.actionTitle
            ),
            SpeakStudioPermissionRowState(
                target: .accessibility,
                title: "Accessibility",
                status: perms.accessibility.label,
                actionTitle: perms.accessibility.actionTitle
            ),
        ]

        let settingsTab = SpeakStudioSettingsTabState(
            panelPosition: panelPosition,
            autoPaste: snapshot.config.autoPaste,
            encrypt: snapshot.config.encrypt,
            computeMode: computeMode,
            availableThemeOptions: themeOptions,
            activeThemeSlug: activeThemeSlug,
            activeThemeLabel: activeThemeLabel,
            cameraOverlay: snapshot.config.cameraOverlay,
            settingValueRows: settingValueRows,
            permissionRows: permissionRows,
            vaultRow: SpeakStudioVaultRowState(displayPath: snapshot.vaultDisplayPath),
            scrollToPermissionsOnOpen: !perms.micGranted || !perms.speechGranted
        )

        return SpeakStudioRenderState(
            chrome: chrome,
            dictationsTab: dictationsTab,
            meetingsTab: meetingsTab,
            snippetsTab: snippetsTab,
            settingsTab: settingsTab
        )
    }
}

// MARK: - Deep SpeakStudioStore

/// `@MainActor` store consolidating OwO Speak Studio state, validation, `BiomeCatalog` / `NATIVE_MINIMAL_ONLY`
/// clamping, copied/error header banners, and Control plane mutations behind one pure `Equatable`
/// `SpeakStudioRenderState` interface.
///
/// Enforces single-flight command serialization (`pendingCommand`), fail-closed connected disconnect checks,
/// and non-optimistic connected writes (preserving LKG until authoritative `config.changed` arrives).
@MainActor
public final class SpeakStudioStore {
    /// Canonical 4-tab navigation order.
    public static let navigationOrder: [SpeakPanelTab] = SpeakStudioRenderState.navigationOrder

    private let backend: any SpeakStudioBackend
    private let catalogProvider: @MainActor () -> BiomeCatalog
    private let copiedFeedbackDurationNs: UInt64?

    private var snapshot: SpeakStudioDaemonSnapshot
    private var ui: SpeakStudioUIState
    private var refreshRevision: UInt64 = 0
    private var copiedResetGeneration: UInt64 = 0
    private var copiedResetTask: Task<Void, Never>?

    /// Current pure `Equatable` render state consumed by AppKit and offscreen capture.
    public private(set) var renderState: SpeakStudioRenderState
    private(set) var pendingCommand: Task<Void, Never>?

    /// Fired on `@MainActor` whenever `renderState` changes.
    public var onRenderStateChanged: (@MainActor (SpeakStudioRenderState) -> Void)?

    /// Initializes the store from `backend.currentSnapshot` and subscribes to `backend.onSnapshot`.
    public init(
        backend: any SpeakStudioBackend,
        catalogProvider: @escaping @MainActor () -> BiomeCatalog = { BiomeCatalog.load() },
        copiedFeedbackDurationNs: UInt64? = 1_200_000_000
    ) {
        self.backend = backend
        self.catalogProvider = catalogProvider
        self.copiedFeedbackDurationNs = copiedFeedbackDurationNs
        let initial = backend.currentSnapshot
        self.snapshot = initial
        self.ui = SpeakStudioUIState()
        self.renderState = SpeakStudioRenderState.project(
            snapshot: initial,
            ui: self.ui,
            catalog: catalogProvider()
        )
        self.backend.onSnapshot = { [weak self] next in
            self?.receiveSnapshot(next)
        }
    }

    deinit {
        copiedResetTask?.cancel()
        pendingCommand?.cancel()
    }

    /// Authoritative daemon snapshot currently held by the store.
    public var currentSnapshot: SpeakStudioDaemonSnapshot { snapshot }
    /// Local UI interaction state currently held by the store.
    public var currentUIState: SpeakStudioUIState { ui }
    /// Whether the product daemon is currently connected to `owod`.
    public var isSyncedToOwod: Bool { snapshot.isSyncedToOwod }
    /// Latest `owod` config revision confirmed locally.
    public var appliedConfigRev: UInt64 { snapshot.appliedConfigRev }
    /// Committed `owod` config revision awaiting `config.changed` confirmation, or `nil`.
    public var savedConfigRev: UInt64? { snapshot.isSyncedToOwod ? ui.savedConfigRev : nil }
    /// `true` when a connected `config.set` committed a newer revision not yet confirmed by `config.changed`.
    public var hasPendingConfigApply: Bool {
        guard snapshot.isSyncedToOwod, let savedRev = ui.savedConfigRev else { return false }
        return savedRev > snapshot.appliedConfigRev
    }

    /// Suspends until any currently in-flight Studio mutation (including its post-mutation vault refresh) completes.
    public func waitForPendingCommand() async {
        await pendingCommand?.value
    }

    // MARK: - Pure UI Intents

    /// Opens the Studio window on `tab` (when provided) with a single live-status/vault refresh and projection.
    public func open(tab: SpeakPanelTab? = nil) {
        if let tab {
            ui.selectedTab = tab
            ui.actionErrorMessage = nil
            ui.vaultRefreshErrorMessage = nil
        }
        ui.isVisible = true
        applyLiveStatusFromBackend()
        requestVaultRefresh()
        reprojectAndNotify()
    }

    /// Updates Studio visibility; becoming visible refreshes live status and triggers one vault refresh.
    public func setVisible(_ visible: Bool) {
        ui.isVisible = visible
        if visible {
            applyLiveStatusFromBackend()
            requestVaultRefresh()
        }
        reprojectAndNotify()
    }

    /// Switches the active tab, clearing transient action/vault errors while preserving active FSM state errors.
    public func selectTab(_ tab: SpeakPanelTab) {
        ui.selectedTab = tab
        ui.actionErrorMessage = nil
        ui.vaultRefreshErrorMessage = nil
        if tab == .settings {
            applyLiveStatusFromBackend()
        } else {
            requestVaultRefresh()
        }
        reprojectAndNotify()
    }

    /// Toggles floating pin state and returns the resulting AppKit `NSWindow.Level`.
    @discardableResult
    public func togglePin() -> NSWindow.Level {
        ui.isPinned.toggle()
        reprojectAndNotify()
        return renderState.chrome.windowLevel
    }

    /// Expands or collapses a dictation/meeting transcript row by ID.
    public func toggleRecordSelection(id: String) {
        ui.selectedRecordID = (ui.selectedRecordID == id) ? nil : id
        reprojectAndNotify()
    }

    /// Immediately clears any active transient `"Copied"` / `"COPIED"` header badge and cancels its timer.
    public func clearCopiedFeedback() {
        copiedResetTask?.cancel()
        copiedResetTask = nil
        guard ui.showingCopiedFeedback else { return }
        ui.showingCopiedFeedback = false
        reprojectAndNotify()
    }

    // MARK: - Authoritative Daemon Push Ingress

    /// Ingests an authoritative `SpeakState` and active meeting transition, refreshing the vault upon entering `.done`.
    public func apply(state: SpeakState, activeMeeting: MeetingSession?) {
        let previousState = snapshot.speakState
        let previousMeeting = snapshot.activeMeeting
        snapshot.speakState = state
        snapshot.activeMeeting = activeMeeting
        backend.syncSnapshot(snapshot)
        // Skip BiomeCatalog/DateFormatter reprojection on high-frequency `.listening` RMS ticks
        // whose Studio render output cannot change (dictation RMS ticks or sub-second meeting ticks).
        if ui.stateErrorMessage == nil,
           Self.isListeningRenderEquivalent(
               previousState: previousState,
               previousMeeting: previousMeeting,
               nextState: state,
               nextMeeting: activeMeeting
           )
        {
            return
        }
        applyStateErrorLifecycle(for: state)
        if case .done = state, previousState.kindName != "done" {
            requestVaultRefresh()
        }
        reprojectAndNotify()
    }

    private static func isListeningRenderEquivalent(
        previousState: SpeakState,
        previousMeeting: MeetingSession?,
        nextState: SpeakState,
        nextMeeting: MeetingSession?
    ) -> Bool {
        guard case .listening(_, let prevElapsedMs, _) = previousState,
              case .listening(_, let nextElapsedMs, _) = nextState
        else {
            return false
        }
        let prevMeetingActive = (previousMeeting != nil)
        let nextMeetingActive = (nextMeeting != nil)
        guard prevMeetingActive == nextMeetingActive else {
            return false
        }
        if nextMeetingActive {
            return (prevElapsedMs / 1_000) == (nextElapsedMs / 1_000)
        }
        return true
    }

    /// Ingests an authoritative `SpeakSkin` update into pure `SpeakStudioThemeState`.
    public func apply(skin: any SpeakSkin) {
        snapshot.theme = SpeakStudioThemeState(from: skin)
        backend.syncSnapshot(snapshot)
        reprojectAndNotify()
    }

    /// Ingests an authoritative config snapshot, enforcement flag, optional connection state, and applied revision
    /// atomically before emitting a single `onRenderStateChanged` notification.
    public func apply(
        config: SpeakRuntimeConfig,
        isNativeMinimalOnlyEnforced: Bool,
        isSyncedToOwod: Bool? = nil,
        appliedConfigRev: UInt64? = nil
    ) {
        let previousRev = snapshot.appliedConfigRev
        snapshot.config = config
        snapshot.isNativeMinimalOnlyEnforced = isNativeMinimalOnlyEnforced
        if let isSyncedToOwod {
            snapshot.isSyncedToOwod = isSyncedToOwod
        }
        if let appliedConfigRev {
            snapshot.appliedConfigRev = appliedConfigRev
        }
        backend.syncSnapshot(snapshot)
        reconcileSavedConfigRev(previousRev: previousRev)
        reprojectAndNotify()
    }

    /// Ingests an `owod` connection state transition, clearing pending connected revision tracking when offline.
    public func applyConnection(isSyncedToOwod: Bool) {
        snapshot.isSyncedToOwod = isSyncedToOwod
        if !isSyncedToOwod {
            ui.savedConfigRev = nil
        }
        backend.syncSnapshot(snapshot)
        reprojectAndNotify()
    }

    /// Polls `backend.currentLiveStatus()` for permissions, virtual camera extension, connection, and applied rev.
    public func refreshLiveStatus() {
        applyLiveStatusFromBackend()
        reprojectAndNotify()
    }

    // MARK: - Vault & Host Shell Intents

    private func requestVaultRefresh() {
        Task { @MainActor [weak self] in
            await self?.refreshVault()
        }
    }

    /// Refreshes dictations, meetings, and snippets via `backend.fetchVaultLists()`.
    /// Drops out-of-order stale replies (`refreshRevision`) and isolates per-category failures in
    /// `vaultRefreshErrorMessage` without clobbering active command or FSM errors.
    public func refreshVault() async {
        refreshRevision &+= 1
        let revision = refreshRevision
        let result = await backend.fetchVaultLists()
        guard revision == refreshRevision else { return }

        var errors: [String] = []
        do {
            snapshot.dictations = try result.dictations.get().sorted { ($0.createdAtMs, $0.id) > ($1.createdAtMs, $1.id) }
        } catch {
            errors.append("Dictations: \(error)")
        }
        do {
            snapshot.meetings = try result.meetings.get().sorted { ($0.createdAtMs, $0.id) > ($1.createdAtMs, $1.id) }
        } catch {
            errors.append("Meetings: \(error)")
        }
        do {
            snapshot.snippets = try result.snippets.get().sorted { ($0.updated_at_ms, $0.id) > ($1.updated_at_ms, $1.id) }
        } catch {
            errors.append("Snippets: \(error)")
        }
        backend.syncSnapshot(snapshot)
        if let sel = ui.selectedRecordID,
           !snapshot.dictations.contains(where: { $0.id == sel }),
           !snapshot.meetings.contains(where: { $0.id == sel })
        {
            ui.selectedRecordID = nil
        }
        if !errors.isEmpty {
            ui.vaultRefreshErrorMessage = errors.joined(separator: " · ")
            ui.showingCopiedFeedback = false
        } else {
            ui.vaultRefreshErrorMessage = nil
        }
        reprojectAndNotify()
    }

    /// Copies the dictation record with `id` to the clipboard and flashes `"Copied"` / `"COPIED"` feedback on success.
    @discardableResult
    public func copyDictation(id: String) -> Bool {
        guard let rec = snapshot.dictations.first(where: { $0.id == id }) else { return false }
        return performCopy(rec.text)
    }

    /// Copies the meeting record with `id` to the clipboard and flashes `"Copied"` / `"COPIED"` feedback on success.
    @discardableResult
    public func copyMeeting(id: String) -> Bool {
        guard let rec = snapshot.meetings.first(where: { $0.id == id }) else { return false }
        return performCopy(rec.text)
    }

    /// Copies the snippet expansion with `id` to the clipboard and flashes `"Copied"` / `"COPIED"` feedback on success.
    @discardableResult
    public func copySnippet(id: String) -> Bool {
        guard let snip = snapshot.snippets.first(where: { $0.id == id }) else { return false }
        return performCopy(snip.expansion)
    }

    /// Reveals the vault folder in Finder via `backend.revealVault()`.
    public func revealVault() {
        backend.revealVault()
    }

    /// Routes dock Start/End Dictation through `backend.sendUIEvent` when `canToggleDictation` holds.
    public func toggleDictation() {
        guard renderState.chrome.canToggleDictation else { return }
        backend.sendUIEvent(
            renderState.chrome.isDictating
                ? .uiStopDictation
                : .uiStartDictation(target: "studio:dock_dictation")
        )
    }

    /// Routes dock Start/End Meeting through `backend.sendUIEvent` when `canToggleMeeting` holds.
    public func toggleMeeting() {
        guard renderState.chrome.canToggleMeeting else { return }
        backend.sendUIEvent(
            renderState.chrome.isRecordingMeeting
                ? .uiStopMeeting
                : .uiStartMeeting(title: "Local Meeting")
        )
    }

    // MARK: - Control-Plane Mutating Intents (Single-Flight, Lost-Reply Preserving)

    /// Deletes a dictation record via `speak.dictation_delete` and refreshes the vault before releasing `pendingCommand`.
    @discardableResult
    public func deleteDictation(id: String) async -> Bool {
        await runVaultDelete(action: "dictation_delete", id: id)
    }

    /// Deletes a meeting record via `speak.meeting_delete` and refreshes the vault before releasing `pendingCommand`.
    @discardableResult
    public func deleteMeeting(id: String) async -> Bool {
        await runVaultDelete(action: "meeting_delete", id: id)
    }

    /// Deletes a snippet via `speak.snippet_delete` and refreshes the vault before releasing `pendingCommand`.
    @discardableResult
    public func deleteSnippet(id: String) async -> Bool {
        await runVaultDelete(action: "snippet_delete", id: id)
    }

    /// Fire-and-forget AppKit entrypoint for `deleteDictation(id:)`; rejects concurrent commands while busy.
    public func submitDeleteDictation(id: String) {
        _ = enqueueVaultDelete(action: "dictation_delete", id: id, onComplete: nil)
    }

    /// Fire-and-forget AppKit entrypoint for `deleteMeeting(id:)`; rejects concurrent commands while busy.
    public func submitDeleteMeeting(id: String) {
        _ = enqueueVaultDelete(action: "meeting_delete", id: id, onComplete: nil)
    }

    /// Fire-and-forget AppKit entrypoint for `deleteSnippet(id:)`; rejects concurrent commands while busy.
    public func submitDeleteSnippet(id: String) {
        _ = enqueueVaultDelete(action: "snippet_delete", id: id, onComplete: nil)
    }

    /// Validates non-empty `trigger`, saves the snippet via `speak.snippet_upsert`, and refreshes the vault.
    /// Returns `nil` and surfaces an error banner on blank trigger, concurrent busy command, or backend failure.
    @discardableResult
    public func addSnippet(trigger: String, expansion: String) async -> SpeakSnippetRecord? {
        let trimmedTrigger = trigger.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedTrigger.isEmpty else {
            ui.actionErrorMessage = "Trigger cannot be empty."
            ui.showingCopiedFeedback = false
            reprojectAndNotify()
            return nil
        }
        var created: SpeakSnippetRecord?
        let started = submitCommand(actionLabel: "snippet_upsert", errorPrefix: "Save snippet failed") { [backend] in
            try await backend.addSnippet(trigger: trimmedTrigger, expansion: expansion)
        } onSuccess: { [weak self] record in
            created = record
            await self?.refreshVault()
        }
        guard started else { return nil }
        await waitForPendingCommand()
        return created
    }

    /// Validates `key`/`value` against `speak.*` rules and writes through `SpeakStudioBackend`.
    /// Connected mode preserves LKG until authoritative `config.changed` arrives and never retries on error/timeout.
    @discardableResult
    public func updateSetting(
        key: String,
        value: JSONValue,
        expectedRev: UInt64? = nil
    ) async -> Bool {
        var succeeded = false
        guard enqueueSettingUpdate(key: key, value: value, expectedRev: expectedRev, onComplete: { succeeded = $0 }) else {
            return false
        }
        await waitForPendingCommand()
        return succeeded
    }

    /// Fire-and-forget AppKit entrypoint for `updateSetting(key:value:expectedRev: nil)`.
    public func submitSettingUpdate(key: String, value: JSONValue) {
        _ = enqueueSettingUpdate(key: key, value: value, expectedRev: nil, onComplete: nil)
    }

    /// Validates `rawBiome` against `BiomeCatalog` and `NATIVE_MINIMAL_ONLY`, then writes `display.biome`
    /// (plus `display.color_scheme` for Biome #1 presets and `speak.skin = "auto"` if a stale override exists).
    /// Returns `false` silently when refusing a pixel biome under `NATIVE_MINIMAL_ONLY`; surfaces an error banner
    /// on unknown slugs or Control plane rejection/timeout while preserving LKG.
    @discardableResult
    public func updateDisplayBiome(
        _ rawBiome: String,
        expectedRev: UInt64? = nil
    ) async -> Bool {
        var succeeded = false
        guard enqueueDisplayBiomeUpdate(rawBiome, expectedRev: expectedRev, onComplete: { succeeded = $0 }) else {
            return false
        }
        await waitForPendingCommand()
        return succeeded
    }

    /// Fire-and-forget AppKit entrypoint for `updateDisplayBiome(_:expectedRev: nil)`.
    public func submitDisplayBiomeUpdate(_ rawBiome: String) {
        _ = enqueueDisplayBiomeUpdate(rawBiome, expectedRev: nil, onComplete: nil)
    }

    /// Toggles the virtual camera overlay via `speak.camera_overlay_set`, preserving LKG on failure.
    @discardableResult
    public func setOverlay(_ enabled: Bool) async -> Bool {
        var succeeded = false
        guard enqueueSetOverlay(enabled, onComplete: { succeeded = $0 }) else {
            return false
        }
        await waitForPendingCommand()
        return succeeded
    }

    /// Fire-and-forget AppKit entrypoint for `setOverlay(_:)`.
    public func submitSetOverlay(_ enabled: Bool) {
        _ = enqueueSetOverlay(enabled, onComplete: nil)
    }

    /// Requests macOS TCC or virtual camera extension setup via `speak.request_permission`, then refreshes live status.
    @discardableResult
    public func requestSetup(
        _ target: SpeakSetupTarget,
        mode: SpeakPermissionMode = .auto
    ) async -> Bool {
        var succeeded = false
        guard enqueueRequestSetup(target, mode: mode, onComplete: { succeeded = $0 }) else {
            return false
        }
        await waitForPendingCommand()
        return succeeded
    }

    /// Fire-and-forget AppKit entrypoint for `requestSetup(_:mode: .auto)`.
    public func submitRequestSetup(_ target: SpeakSetupTarget) {
        _ = enqueueRequestSetup(target, mode: .auto, onComplete: nil)
    }

    // MARK: - Private Command & Snapshot Helpers

    private func runVaultDelete(action: String, id: String) async -> Bool {
        var deleted = false
        guard enqueueVaultDelete(action: action, id: id, onComplete: { deleted = $0 }) else {
            return false
        }
        await waitForPendingCommand()
        return deleted
    }

    private func enqueueVaultDelete(
        action: String,
        id: String,
        onComplete: (@MainActor (Bool) -> Void)?
    ) -> Bool {
        submitCommand(actionLabel: action, errorPrefix: "Delete failed") { [backend] in
            try await backend.deleteVaultItem(action: action, id: id)
        } onSuccess: { [weak self] deleted in
            onComplete?(deleted)
            await self?.refreshVault()
        } onFailure: { _ in
            onComplete?(false)
        }
    }

    private func enqueueSettingUpdate(
        key: String,
        value: JSONValue,
        expectedRev: UInt64?,
        onComplete: (@MainActor (Bool) -> Void)?
    ) -> Bool {
        let validated: SpeakRuntimeConfig
        do {
            validated = try snapshot.config.updatingSpeakSetting(
                key: key,
                value: value,
                markStandaloneDirty: !snapshot.isSyncedToOwod
            )
        } catch {
            ui.actionErrorMessage = "Setting update failed: \(error)"
            ui.showingCopiedFeedback = false
            reprojectAndNotify()
            onComplete?(false)
            return false
        }
        let wireValue = validated.jsonValue(forSpeakKey: key) ?? value
        let effectiveExpectedRev: UInt64? = snapshot.isSyncedToOwod ? expectedRev : nil

        return submitCommand(actionLabel: "config.set", errorPrefix: "Setting update failed") { [backend] in
            try await backend.updateSetting(
                key: key,
                value: wireValue,
                expectedRev: effectiveExpectedRev
            )
        } onSuccess: { [weak self] result in
            self?.applySettingUpdateResult(result)
            onComplete?(true)
        } onFailure: { _ in
            onComplete?(false)
        }
    }

    private func enqueueDisplayBiomeUpdate(
        _ rawBiome: String,
        expectedRev: UInt64?,
        onComplete: (@MainActor (Bool) -> Void)?
    ) -> Bool {
        let lower = rawBiome.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let catalog = catalogProvider()
        let minimalOnly = snapshot.isNativeMinimalOnlyEnforced
            || snapshot.config.nativeMinimalOnly
            || SpeakDisplayPolicy.isCompileTimeNativeMinimalOnly
        if catalog.isPixel(lower) && minimalOnly {
            onComplete?(false)
            return false
        }

        let nextConfig: SpeakRuntimeConfig
        do {
            nextConfig = try snapshot.config.updatingDisplayBiome(lower, catalog: catalog)
        } catch {
            ui.actionErrorMessage = "Theme update failed: \(error)"
            ui.showingCopiedFeedback = false
            reprojectAndNotify()
            onComplete?(false)
            return false
        }

        var entries = [ConfigSetEntry(key: "display.biome", value: .string(nextConfig.displayBiome))]
        if nextConfig.displayBiome == BiomeCatalog.defaultBiomeID && lower != BiomeCatalog.defaultBiomeID {
            entries.append(ConfigSetEntry(key: "display.color_scheme", value: .string(nextConfig.displayColorScheme)))
        }
        if snapshot.config.skinOverride != nil {
            entries.append(ConfigSetEntry(key: "speak.skin", value: .string("auto")))
        }

        let effectiveExpectedRev: UInt64? = snapshot.isSyncedToOwod ? expectedRev : nil
        return submitCommand(actionLabel: "config.set", errorPrefix: "Theme update failed") { [backend] in
            try await backend.updateDisplayBiome(
                lower,
                entries: entries,
                expectedRev: effectiveExpectedRev
            )
        } onSuccess: { [weak self] result in
            self?.applySettingUpdateResult(result)
            onComplete?(true)
        } onFailure: { _ in
            onComplete?(false)
        }
    }

    private func enqueueSetOverlay(
        _ enabled: Bool,
        onComplete: (@MainActor (Bool) -> Void)?
    ) -> Bool {
        submitCommand(actionLabel: "camera_overlay_set", errorPrefix: "Camera overlay failed") { [backend] in
            try await backend.setCameraOverlay(enabled)
        } onSuccess: { _ in
            onComplete?(true)
        } onFailure: { _ in
            onComplete?(false)
        }
    }

    private func enqueueRequestSetup(
        _ target: SpeakSetupTarget,
        mode: SpeakPermissionMode,
        onComplete: (@MainActor (Bool) -> Void)?
    ) -> Bool {
        submitCommand(actionLabel: "request_permission", errorPrefix: "Setup failed") { [backend] in
            try await backend.requestPermission(target, mode: mode)
        } onSuccess: { [weak self] _ in
            self?.applyLiveStatusFromBackend()
            onComplete?(true)
        } onFailure: { [weak self] _ in
            self?.applyLiveStatusFromBackend()
            onComplete?(false)
        }
    }

    private func applySettingUpdateResult(_ result: SpeakStudioSettingUpdateResult) {
        if let applied = result.appliedConfig {
            snapshot.config = applied
        }
        if let theme = result.appliedTheme {
            snapshot.theme = theme
        }
        if let enforced = result.appliedNativeMinimalOnlyEnforced {
            snapshot.isNativeMinimalOnlyEnforced = enforced
        }
        backend.syncSnapshot(snapshot)
        if snapshot.isSyncedToOwod, let savedRev = result.savedConfigRev, savedRev > snapshot.appliedConfigRev {
            ui.savedConfigRev = savedRev
        } else {
            ui.savedConfigRev = nil
        }
    }

    @discardableResult
    private func submitCommand<T>(
        actionLabel: String,
        errorPrefix: String,
        operation: @escaping @MainActor () async throws -> T,
        onSuccess: @escaping @MainActor (T) async -> Void,
        onFailure: (@MainActor (Error) -> Void)? = nil
    ) -> Bool {
        guard pendingCommand == nil else {
            ui.actionErrorMessage = "Wait for the current Studio action to finish."
            ui.showingCopiedFeedback = false
            reprojectAndNotify()
            return false
        }
        let submittedWhileSynced = snapshot.isSyncedToOwod
        pendingCommand = Task { @MainActor [weak self] in
            defer { self?.pendingCommand = nil }
            guard let self else { return }
            do {
                if submittedWhileSynced && !self.snapshot.isSyncedToOwod {
                    throw OwoCtlError.ioError(
                        context: actionLabel,
                        code: ENOTCONN,
                        message: "disconnected from owod before \(actionLabel) started"
                    )
                }
                let result = try await operation()
                self.ui.actionErrorMessage = nil
                await onSuccess(result)
                self.reprojectAndNotify()
            } catch {
                self.ui.actionErrorMessage = "\(errorPrefix): \(error)"
                self.ui.showingCopiedFeedback = false
                onFailure?(error)
                self.reprojectAndNotify()
            }
        }
        return true
    }

    private func applyLiveStatusFromBackend() {
        let previousRev = snapshot.appliedConfigRev
        let status = backend.currentLiveStatus()
        snapshot.permissions = status.permissions
        snapshot.cameraExtensionStatus = status.cameraExtensionStatus
        snapshot.isSyncedToOwod = status.isSyncedToOwod
        snapshot.appliedConfigRev = status.appliedConfigRev
        backend.syncSnapshot(snapshot)
        reconcileSavedConfigRev(previousRev: previousRev)
    }

    private func receiveSnapshot(_ next: SpeakStudioDaemonSnapshot) {
        let previousStateKind = snapshot.speakState.kindName
        let previousRev = snapshot.appliedConfigRev
        let stateChanged = (next.speakState != snapshot.speakState || next.activeMeeting != snapshot.activeMeeting)
        snapshot = next

        if stateChanged {
            applyStateErrorLifecycle(for: next.speakState)
            if case .done = next.speakState, previousStateKind != "done" {
                requestVaultRefresh()
            }
        }
        if let sel = ui.selectedRecordID,
           !snapshot.dictations.contains(where: { $0.id == sel }),
           !snapshot.meetings.contains(where: { $0.id == sel })
        {
            ui.selectedRecordID = nil
        }
        reconcileSavedConfigRev(previousRev: previousRev)
        reprojectAndNotify()
    }

    private func applyStateErrorLifecycle(for state: SpeakState) {
        switch state {
        case .error(_, let plainMessage):
            ui.stateErrorMessage = plainMessage
            ui.showingCopiedFeedback = false
        case .idle, .listening, .done:
            ui.stateErrorMessage = nil
        case .transcribing:
            break
        }
    }

    private func reconcileSavedConfigRev(previousRev: UInt64) {
        if !snapshot.isSyncedToOwod {
            ui.savedConfigRev = nil
        } else if let savedRev = ui.savedConfigRev, snapshot.appliedConfigRev >= savedRev {
            ui.savedConfigRev = nil
            ui.actionErrorMessage = nil
        } else if snapshot.appliedConfigRev > previousRev {
            ui.actionErrorMessage = nil
        }
    }

    private func performCopy(_ text: String) -> Bool {
        let ok = backend.copyToClipboard(text)
        if ok {
            ui.actionErrorMessage = nil
            ui.vaultRefreshErrorMessage = nil
            ui.showingCopiedFeedback = true
            scheduleCopiedFeedbackClear()
        } else {
            copiedResetTask?.cancel()
            copiedResetTask = nil
            ui.showingCopiedFeedback = false
            ui.actionErrorMessage = "Clipboard copy failed."
        }
        reprojectAndNotify()
        return ok
    }

    private func scheduleCopiedFeedbackClear() {
        copiedResetTask?.cancel()
        copiedResetTask = nil
        guard let durationNs = copiedFeedbackDurationNs else { return }
        copiedResetGeneration &+= 1
        let gen = copiedResetGeneration
        copiedResetTask = Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: durationNs)
            guard let self, !Task.isCancelled, self.copiedResetGeneration == gen else { return }
            self.clearCopiedFeedback()
        }
    }

    private func reprojectAndNotify() {
        let next = SpeakStudioRenderState.project(
            snapshot: snapshot,
            ui: ui,
            catalog: catalogProvider()
        )
        let changed = (next != renderState)
        renderState = next
        if changed {
            onRenderStateChanged?(next)
        }
    }
}
