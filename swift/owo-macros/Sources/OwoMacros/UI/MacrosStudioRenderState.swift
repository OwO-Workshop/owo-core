import AppKit
import Foundation
import OwoCtlSwift
import OwoMacros

/// Navigation tabs for the minimal Variant C Pinnable Studio Window (strictly 3 tabs).
public enum MacrosPanelTab: String, CaseIterable, Sendable, Equatable, Hashable {
    case macros
    case keypad
    case settings

    public var title: String {
        switch self {
        case .macros: return "Macros"
        case .keypad: return "Keypad"
        case .settings: return "Settings"
        }
    }

    public static func parse(_ raw: String?) -> MacrosPanelTab? {
        guard let raw else { return nil }
        return MacrosPanelTab(rawValue: raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased())
    }
}

/// Action kinds available in the inline Add / Edit Macro form.
public enum MacroDraftActionKind: Int, CaseIterable, Sendable, Equatable {
    case owoAction = 0
    case keystroke = 1
    case shell = 2
    case text = 3

    public var title: String {
        switch self {
        case .owoAction: return "OwO Action"
        case .keystroke: return "Keystroke"
        case .shell: return "Shell"
        case .text: return "Text"
        }
    }

    public var placeholder: String {
        switch self {
        case .owoAction: return "speak.dictation_toggle"
        case .keystroke: return "return or cmd+tab"
        case .shell: return "echo \"hello\" | pbcopy"
        case .text: return "Snippet text"
        }
    }
}

public enum MacrosStudioFeedbackTone: Sendable, Equatable {
    case none
    case ok
    case error
}

public enum MacrosStudioSyncTone: Sendable, Equatable {
    case paused
    case synced
    case standalone
}

public struct MacrosStudioNavItemState: Sendable, Equatable {
    public let tab: MacrosPanelTab
    public let title: String
    public let isActive: Bool

    public init(tab: MacrosPanelTab, title: String, isActive: Bool) {
        self.tab = tab
        self.title = title
        self.isActive = isActive
    }
}

public struct MacrosStudioChromeState: Sendable, Equatable {
    public let isVisible: Bool
    public let isPinned: Bool
    public let theme: MacrosBiomePalette
    public let brandTitle: String
    public let syncBadgeText: String
    public let syncBadgeTone: MacrosStudioSyncTone
    public let selectedTab: MacrosPanelTab
    public let navItems: [MacrosStudioNavItemState]
    public let dockRecordTitle: String
    public let isDockRecordActive: Bool
    public let dockPauseTitle: String
    public let isDockPauseActive: Bool
    public let headerTitle: String
    public let feedbackText: String
    public let feedbackTone: MacrosStudioFeedbackTone
    public let pinButtonTitle: String

    public var windowLevel: NSWindow.Level {
        isPinned ? .floating : .normal
    }

    public var isLightAppearance: Bool {
        theme.isLight
    }
}

public struct MacrosPermissionBannerState: Sendable, Equatable {
    public let primaryPermissionId: MacroPermissionId
    public let summaryText: String
    public let showRelaunchButton: Bool
    public let showAllowButton: Bool

    public init(
        primaryPermissionId: MacroPermissionId,
        summaryText: String,
        showRelaunchButton: Bool,
        showAllowButton: Bool
    ) {
        self.primaryPermissionId = primaryPermissionId
        self.summaryText = summaryText
        self.showRelaunchButton = showRelaunchButton
        self.showAllowButton = showAllowButton
    }
}

public struct MacroRowRenderState: Sendable, Equatable {
    public let id: String
    public let name: String
    public let enabled: Bool
    public let badgeText: String
    public let actionSummary: String
    public let isRecordingTarget: Bool
    public let isEditingTarget: Bool
    public let recordButtonTitle: String
}

public enum MacroEditorMode: Sendable, Equatable {
    case add
    case edit(id: String)

    public var editingBindingId: String? {
        if case .edit(let id) = self { return id }
        return nil
    }
}

public struct MacroEditorRenderState: Sendable, Equatable {
    public let mode: MacroEditorMode
    public let draftName: String
    public let draftTrigger: KeybindTrigger?
    public let draftGesture: GestureKind
    public let draftActionKind: MacroDraftActionKind
    public let draftActionTarget: String
    public let draftShellCwd: String
    public let recordButtonTitle: String
    public let isRecordButtonActive: Bool
    public let hasRecordedTrigger: Bool
    public let showsShellScriptEditor: Bool
    public let actionTargetPlaceholder: String
    public let submitButtonTitle: String
    public let showsCancelButton: Bool

    public var isEditing: Bool { mode.editingBindingId != nil }
    public var editingBindingId: String? { mode.editingBindingId }
}

public struct MacrosTabRenderState: Sendable, Equatable {
    public let permissionBanner: MacrosPermissionBannerState?
    public let rows: [MacroRowRenderState]
    public let emptyMessage: String?
    public let editor: MacroEditorRenderState
}

public struct WootingCardRenderState: Sendable, Equatable {
    public let title: String
    public let isConnected: Bool
    public let statusBadgeText: String
    public let detailText: String
    public let seizeEnabled: Bool
}

public struct KeypadPermissionRowRenderState: Sendable, Equatable {
    public let permissionId: MacroPermissionId
    public let title: String
    public let isGranted: Bool
    public let requiresRestart: Bool
    public let canPrompt: Bool
    public let singleButtonTitle: String?

    public var showRelaunchButton: Bool { requiresRestart }
    public var showAllowButton: Bool { !requiresRestart && canPrompt }
}

public struct KeypadTabRenderState: Sendable, Equatable {
    public let wootingCard: WootingCardRenderState
    public let presetSummaryText: String
    public let accessibilityRow: KeypadPermissionRowRenderState
    public let inputMonitoringRow: KeypadPermissionRowRenderState
    public let lastKeyEventText: String
}

public struct SettingsConfigSyncStatus: Sendable, Equatable {
    public let titleText: String
    public let isSynced: Bool
    public let appliedConfigRev: UInt64
    public let savedConfigRev: UInt64?
    public let hasPendingApply: Bool
    public let pendingErrorText: String?
}

public struct SettingsTabRenderState: Sendable, Equatable {
    public let chordWindowMs: UInt64
    public let doubleTapWindowMs: UInt64
    public let holdThresholdMs: UInt64
    public let configSync: SettingsConfigSyncStatus
    public let themeLabelText: String
    public let vaultDisplayPath: String
}

/// Local UI interaction state kept inside `MacrosStudioStore` and combined with
/// `MacrosStudioDaemonSnapshot` to project `MacrosStudioRenderState`.
public struct MacrosStudioUIState: Sendable, Equatable {
    public var selectedTab: MacrosPanelTab = .macros
    public var isPinned: Bool = false
    public var isVisible: Bool = false
    public var isRecording: Bool = false
    public var recordingTargetBindingId: String?
    public var editorMode: MacroEditorMode = .add
    public var draftName: String = ""
    public var draftTrigger: KeybindTrigger?
    public var draftGesture: GestureKind = .singleTap
    public var draftActionKind: MacroDraftActionKind = .owoAction
    public var draftActionTarget: String = ""
    public var draftShellCwd: String = ""
    public var themeOverrideBiome: String?
    public var savedConfigRev: UInt64?
    public var lastFeedbackMessage: String?
    public var lastErrorMessage: String?
    public var lastSettingErrorMessage: String?

    public init() {}

    public mutating func resetEditorToAdd() {
        editorMode = .add
        draftName = ""
        draftTrigger = nil
        draftGesture = .singleTap
        draftActionKind = .owoAction
        draftActionTarget = ""
        draftShellCwd = ""
    }
}

public struct MacrosStudioRenderState: Sendable, Equatable {
    public static let navigationOrder: [MacrosPanelTab] = MacrosPanelTab.allCases

    public let chrome: MacrosStudioChromeState
    public let macrosTab: MacrosTabRenderState
    public let keypadTab: KeypadTabRenderState
    public let settingsTab: SettingsTabRenderState

    /// Pure deterministic projection from authoritative daemon snapshot + local UI interaction state.
    public static func project(
        snapshot: MacrosStudioDaemonSnapshot,
        ui: MacrosStudioUIState
    ) -> MacrosStudioRenderState {
        let effectiveBiome = ui.themeOverrideBiome ?? snapshot.appliedConfig.displayBiome
        let theme = MacrosBiomePalette.resolve(biome: effectiveBiome)
        let pixelChrome = theme.usesPixelChrome

        let syncBadgeText: String
        let syncBadgeTone: MacrosStudioSyncTone
        if snapshot.isPaused {
            syncBadgeText = "Paused"
            syncBadgeTone = .paused
        } else if snapshot.isSyncedToOwod {
            syncBadgeText = "Synced · owod"
            syncBadgeTone = .synced
        } else {
            syncBadgeText = "Standalone"
            syncBadgeTone = .standalone
        }

        let feedbackText: String
        let feedbackTone: MacrosStudioFeedbackTone
        if let err = ui.lastErrorMessage {
            feedbackText = err
            feedbackTone = .error
        } else if let msg = ui.lastFeedbackMessage {
            feedbackText = msg
            feedbackTone = .ok
        } else {
            feedbackText = ""
            feedbackTone = .none
        }

        let navItems = navigationOrder.map { tab in
            MacrosStudioNavItemState(tab: tab, title: tab.title, isActive: tab == ui.selectedTab)
        }

        let chrome = MacrosStudioChromeState(
            isVisible: ui.isVisible,
            isPinned: ui.isPinned,
            theme: theme,
            brandTitle: pixelChrome ? "OWO MACROS" : "OwO Macros",
            syncBadgeText: syncBadgeText,
            syncBadgeTone: syncBadgeTone,
            selectedTab: ui.selectedTab,
            navItems: navItems,
            dockRecordTitle: ui.isRecording ? "Listening… (Cancel)" : "Record Keybind",
            isDockRecordActive: ui.isRecording,
            dockPauseTitle: snapshot.isPaused ? "Resume Macros" : "Pause Macros",
            isDockPauseActive: snapshot.isPaused,
            headerTitle: pixelChrome ? ui.selectedTab.title.uppercased() : ui.selectedTab.title,
            feedbackText: feedbackText,
            feedbackTone: feedbackTone,
            pinButtonTitle: ui.isPinned ? "Pinned" : "Pin"
        )

        // Macros tab: permission banner
        let missingPermissions = snapshot.permissions.missingItems
        let primaryMissing = missingPermissions.first(where: { $0.id == MacroPermissionId.accessibility.rawValue })
            ?? missingPermissions.first
        let permissionBanner: MacrosPermissionBannerState?
        if let primary = primaryMissing, let permId = MacroPermissionId(rawValue: primary.id) {
            let summary: String
            if primary.requiresRestart {
                summary = "\(primary.label) granted — restart OwO Macros to activate USB keypads."
            } else {
                let labels = missingPermissions.map(\.label)
                summary = "Permissions needed: \(labels.joined(separator: " & "))"
            }
            let showRelaunch = primary.requiresRestart
            let showAllow = primary.canPrompt && !showRelaunch
            permissionBanner = MacrosPermissionBannerState(
                primaryPermissionId: permId,
                summaryText: summary,
                showRelaunchButton: showRelaunch,
                showAllowButton: showAllow
            )
        } else {
            permissionBanner = nil
        }

        // Macros tab: ordered rows
        let editingId = ui.editorMode.editingBindingId

        let rows = snapshot.bindings.map { binding in
            let isRecTarget = ui.isRecording && ui.recordingTargetBindingId == binding.id
            let isEditTarget = editingId == binding.id
            return MacroRowRenderState(
                id: binding.id,
                name: binding.name,
                enabled: binding.enabled,
                badgeText: "\(triggerDisplayLabel(for: binding)) · \(gestureShortLabel(for: binding.gesture))",
                actionSummary: actionSummary(for: binding.action),
                isRecordingTarget: isRecTarget,
                isEditingTarget: isEditTarget,
                recordButtonTitle: isRecTarget ? "…" : "Key"
            )
        }

        let isAddRowRecording = ui.isRecording && ui.recordingTargetBindingId == nil
        let editorRecordTitle: String
        if isAddRowRecording {
            editorRecordTitle = "Press Key…"
        } else if let draft = ui.draftTrigger {
            editorRecordTitle = draft.displayLabel
        } else {
            editorRecordTitle = "Record Key"
        }

        let isEditing = (editingId != nil)
        let editor = MacroEditorRenderState(
            mode: ui.editorMode,
            draftName: ui.draftName,
            draftTrigger: ui.draftTrigger,
            draftGesture: ui.draftGesture,
            draftActionKind: ui.draftActionKind,
            draftActionTarget: ui.draftActionTarget,
            draftShellCwd: ui.draftShellCwd,
            recordButtonTitle: editorRecordTitle,
            isRecordButtonActive: isAddRowRecording,
            hasRecordedTrigger: ui.draftTrigger != nil,
            showsShellScriptEditor: ui.draftActionKind == .shell,
            actionTargetPlaceholder: ui.draftActionKind.placeholder,
            submitButtonTitle: isEditing ? "Save Changes" : "Add",
            showsCancelButton: isEditing
        )

        let macrosTab = MacrosTabRenderState(
            permissionBanner: permissionBanner,
            rows: rows,
            emptyMessage: rows.isEmpty ? "Add a macro below or restore UwU defaults in Keypad." : nil,
            editor: editor
        )

        // Keypad tab
        let wootingDevice = snapshot.connectedDevices.first(where: \.isWootingUwU)
        let wootingDetail: String
        if let uwu = wootingDevice {
            let pidHex = String(format: "0x%04X", uwu.productId)
            wootingDetail = "\(uwu.productName) (PID \(pidHex)) · \(uwu.seized ? "Exclusively seized" : "Shared HID input")"
        } else {
            wootingDetail = "Connect a Wooting UwU via USB to use keypad bindings."
        }
        let wootingCard = WootingCardRenderState(
            title: "Wooting UwU (VID 0x31E3)",
            isConnected: wootingDevice != nil,
            statusBadgeText: wootingDevice != nil ? "Connected" : "Disconnected",
            detailText: wootingDetail,
            seizeEnabled: snapshot.appliedConfig.seizeWootingUwU
        )

        let axItem = snapshot.permissions.item(for: .accessibility)
        let hidItem = snapshot.permissions.item(for: .inputMonitoring)
        let axGranted = axItem?.status == .granted
        let hidRequiresRestart = hidItem?.requiresRestart ?? false
        let hidGranted = (hidItem?.status == .granted) && !hidRequiresRestart

        let accessibilityRow = projectPermissionRow(
            permissionId: .accessibility,
            title: "Accessibility (Global Hotkeys & Keystrokes)",
            item: axItem,
            granted: axGranted
        )
        let inputMonitoringRow = projectPermissionRow(
            permissionId: .inputMonitoring,
            title: hidRequiresRestart
                ? "Input Monitoring (Restart OwO Macros to apply)"
                : "Input Monitoring (USB HID / Wooting UwU)",
            item: hidItem,
            granted: hidGranted
        )

        let keypadTab = KeypadTabRenderState(
            wootingCard: wootingCard,
            presetSummaryText: "Speak · Tab · Enter",
            accessibilityRow: accessibilityRow,
            inputMonitoringRow: inputMonitoringRow,
            lastKeyEventText: snapshot.lastKeyEventText
        )

        // Settings tab (saved vs applied revision visibility)
        let appliedRev = snapshot.appliedConfig.configRev
        let savedRev = snapshot.isSyncedToOwod ? ui.savedConfigRev : nil
        let hasPendingApply = snapshot.isSyncedToOwod && (savedRev.map { $0 > appliedRev } ?? false)
        let syncTitleText: String
        if !snapshot.isSyncedToOwod {
            syncTitleText = "Config Sync: Standalone LKG mode"
        } else if hasPendingApply, let savedRev {
            syncTitleText = "Config Sync: Saved rev \(savedRev) · applying (applied rev \(appliedRev))"
        } else if appliedRev > 0 {
            syncTitleText = "Config Sync: Connected to owod (live sync · rev \(appliedRev))"
        } else {
            syncTitleText = "Config Sync: Connected to owod (live sync)"
        }

        let configSync = SettingsConfigSyncStatus(
            titleText: syncTitleText,
            isSynced: snapshot.isSyncedToOwod,
            appliedConfigRev: appliedRev,
            savedConfigRev: savedRev,
            hasPendingApply: hasPendingApply,
            pendingErrorText: ui.lastSettingErrorMessage
        )

        let settingsTab = SettingsTabRenderState(
            chordWindowMs: snapshot.appliedConfig.chordWindowMs,
            doubleTapWindowMs: snapshot.appliedConfig.doubleTapWindowMs,
            holdThresholdMs: snapshot.appliedConfig.holdThresholdMs,
            configSync: configSync,
            themeLabelText: "Theme: \(theme.label) (\(theme.id))",
            vaultDisplayPath: snapshot.vaultDisplayPath
        )

        return MacrosStudioRenderState(
            chrome: chrome,
            macrosTab: macrosTab,
            keypadTab: keypadTab,
            settingsTab: settingsTab
        )
    }

    private static func projectPermissionRow(
        permissionId: MacroPermissionId,
        title: String,
        item: MacroPermissionItem?,
        granted: Bool
    ) -> KeypadPermissionRowRenderState {
        let requiresRestart = item?.requiresRestart ?? false
        let canPrompt = !granted && !requiresRestart && (item?.canPrompt ?? (permissionId == .accessibility))
        let singleButtonTitle: String? = (requiresRestart || canPrompt) ? nil : (granted ? "Granted" : "Settings")
        return KeypadPermissionRowRenderState(
            permissionId: permissionId,
            title: title,
            isGranted: granted,
            requiresRestart: requiresRestart,
            canPrompt: canPrompt,
            singleButtonTitle: singleButtonTitle
        )
    }

    public static func triggerDisplayLabel(for binding: MacroBinding) -> String {
        if let trigger = binding.trigger {
            return trigger.displayLabel
        }
        return KeyCodeMap.displayLabel(key: binding.key, modifiers: binding.modifiers)
    }

    public static func gestureShortLabel(for gesture: GestureKind) -> String {
        switch gesture {
        case .singleTap: return "Tap"
        case .doubleTap: return "Double"
        case .hold: return "Hold"
        case .keyDown: return "Down"
        case .chord: return "Chord"
        }
    }

    public static func actionSummary(for action: MacroAction) -> String {
        switch action {
        case .serviceCall(let serviceId, let action, _):
            return "\(serviceId).\(action)"
        case .sendKeystroke(let key, let modifiers):
            let badge = KeyCodeMap.displayLabel(key: key, modifiers: Set(modifiers))
            return "Key \(badge)"
        case .shellCommand:
            let rawText = action.editableShellText ?? ""
            let lines = rawText
                .components(separatedBy: .newlines)
                .map { $0.trimmingCharacters(in: .whitespaces) }
                .filter { !$0.isEmpty }
            let firstLine = lines.first ?? rawText.trimmingCharacters(in: .whitespacesAndNewlines)
            let preview = firstLine.count > 36 ? String(firstLine.prefix(36)) + "…" : firstLine
            if lines.count > 1 {
                return "Shell: \(preview) (+\(lines.count - 1)L)"
            }
            return "Shell: \(preview)"
        case .clipboardText(let text, let autoPaste):
            let preview = text.count > 24 ? String(text.prefix(24)) + "…" : text
            return autoPaste ? "Paste: \(preview)" : "Copy: \(preview)"
        case .observeOnly(let label):
            return "Placeholder: \(label)"
        }
    }

    public static func parseKeystrokeSpec(_ spec: String) -> (key: String, modifiers: [String]) {
        let parts = spec
            .split(separator: "+")
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() }
            .filter { !$0.isEmpty }
        guard let last = parts.last else { return ("", []) }
        let mods = parts.dropLast().filter { KeyCodeMap.isModifierKey($0) }
        return (KeyCodeMap.normalizeKey(last), mods)
    }
}

/// `@MainActor` state store driving OwO Macros Studio exclusively through `MacrosStudioBackend`
/// and projecting pure `Equatable` `MacrosStudioRenderState`.
@MainActor
public final class MacrosStudioStore {
    public static let navigationOrder: [MacrosPanelTab] = MacrosStudioRenderState.navigationOrder

    private struct DraftSnapshot: Equatable {
        let mode: MacroEditorMode
        let name: String
        let trigger: KeybindTrigger?
        let gesture: GestureKind
        let actionKind: MacroDraftActionKind
        let target: String
        let cwd: String
    }

    private struct StatusSummary: Equatable {
        let isPaused: Bool
        let isRecording: Bool
        let wootingConnected: Bool
    }

    private let backend: any MacrosStudioBackend
    private var snapshot: MacrosStudioDaemonSnapshot
    private var ui: MacrosStudioUIState
    private var lastStatusSummary: StatusSummary?

    public private(set) var renderState: MacrosStudioRenderState
    private(set) var pendingCommand: Task<Void, Never>?

    public var onRenderStateChanged: (@MainActor (MacrosStudioRenderState) -> Void)?
    public var onBindingsReloaded: (@MainActor ([MacroBinding]) -> Void)?
    public var onStatusSummaryChanged: (@MainActor (_ isPaused: Bool, _ isRecording: Bool, _ wootingConnected: Bool) -> Void)?

    public init(backend: any MacrosStudioBackend) {
        self.backend = backend
        self.snapshot = backend.currentSnapshot
        self.ui = MacrosStudioUIState()
        self.renderState = MacrosStudioRenderState.project(snapshot: self.snapshot, ui: self.ui)
        self.lastStatusSummary = StatusSummary(
            isPaused: self.snapshot.isPaused,
            isRecording: self.ui.isRecording,
            wootingConnected: self.snapshot.connectedDevices.contains(where: \.isWootingUwU)
        )
        self.backend.onSnapshot = { [weak self] next in
            self?.receiveSnapshot(next)
        }
    }

    /// Awaits any currently running async backend command.
    public func waitForPendingCommand() async {
        await pendingCommand?.value
    }

    /// Current authoritative snapshot last received from the backend.
    public var currentSnapshot: MacrosStudioDaemonSnapshot {
        snapshot
    }

    // MARK: - Pure UI & Draft Intents

    public func setVisible(_ visible: Bool) {
        ui.isVisible = visible
        if visible {
            backend.refreshSnapshot()
        }
        reprojectAndNotify()
    }

    public func selectTab(_ tab: MacrosPanelTab) {
        ui.selectedTab = tab
        ui.lastErrorMessage = nil
        ui.lastSettingErrorMessage = nil
        backend.refreshSnapshot()
        reprojectAndNotify()
    }

    @discardableResult
    public func togglePin() -> NSWindow.Level {
        ui.isPinned.toggle()
        reprojectAndNotify()
        return renderState.chrome.windowLevel
    }

    /// Programmatically previews or applies a theme biome override (clears on next authoritative daemon config change).
    public func applyTheme(biome: String?) {
        let trimmed = biome?.trimmingCharacters(in: .whitespacesAndNewlines)
        ui.themeOverrideBiome = (trimmed?.isEmpty == false ? trimmed : nil) ?? MacroLKGConfig.defaultDisplayBiome
        reprojectAndNotify()
    }

    public func updateDraftName(_ name: String) {
        guard ui.draftName != name else { return }
        ui.draftName = name
        reprojectAndNotify()
    }

    public func updateDraftTarget(_ target: String) {
        guard ui.draftActionTarget != target else { return }
        ui.draftActionTarget = target
        reprojectAndNotify()
    }

    public func updateDraftShellCwd(_ cwd: String) {
        guard ui.draftShellCwd != cwd else { return }
        ui.draftShellCwd = cwd
        reprojectAndNotify()
    }

    public func selectDraftGesture(_ gesture: GestureKind) {
        guard ui.draftGesture != gesture else { return }
        ui.draftGesture = gesture
        reprojectAndNotify()
    }

    public func selectDraftActionKind(_ kind: MacroDraftActionKind) {
        guard ui.draftActionKind != kind else { return }
        ui.draftActionKind = kind
        reprojectAndNotify()
    }

    @discardableResult
    public func beginEditing(id: String) -> Bool {
        guard let existing = snapshot.bindings.first(where: { $0.id == id }) else {
            return false
        }
        ui.selectedTab = .macros
        ui.editorMode = .edit(id: existing.id)
        ui.draftName = existing.name
        ui.draftGesture = existing.gesture
        ui.draftTrigger = existing.trigger ?? KeybindTrigger(
            scope: .global,
            key: existing.key,
            modifiers: existing.modifiers,
            gesture: existing.gesture
        )

        switch existing.action {
        case .serviceCall(let serviceId, let action, _):
            ui.draftActionKind = .owoAction
            ui.draftActionTarget = "\(serviceId).\(action)"
            ui.draftShellCwd = ""
        case .sendKeystroke(let key, let modifiers):
            ui.draftActionKind = .keystroke
            ui.draftActionTarget = modifiers.isEmpty ? key : (modifiers + [key]).joined(separator: "+")
            ui.draftShellCwd = ""
        case .shellCommand:
            ui.draftActionKind = .shell
            ui.draftActionTarget = existing.action.editableShellText ?? ""
            ui.draftShellCwd = existing.action.shellWorkingDirectory ?? ""
        case .clipboardText(let text, _):
            ui.draftActionKind = .text
            ui.draftActionTarget = text
            ui.draftShellCwd = ""
        case .observeOnly:
            ui.draftActionKind = .shell
            ui.draftActionTarget = ""
            ui.draftShellCwd = ""
        }

        ui.lastErrorMessage = nil
        ui.lastFeedbackMessage = "Editing \(existing.name)"
        reprojectAndNotify()
        return true
    }

    public func cancelEditing() {
        ui.resetEditorToAdd()
        ui.lastErrorMessage = nil
        ui.lastFeedbackMessage = nil
        reprojectAndNotify()
    }

    // MARK: - Backend Command Intents

    @discardableResult
    public func beginRecording(forBindingId bindingId: String?) -> Bool {
        let prevRecording = ui.isRecording
        let prevTarget = ui.recordingTargetBindingId
        let prevFeedback = ui.lastFeedbackMessage

        // Arm recording before awaiting `capture_start` so a fast keypress delivered over the
        // daemon bridge while the RPC reply is in flight is never dropped.
        let started = submitCommand(actionLabel: "capture_start") { [backend] in
            try await backend.startCapture()
        } onSuccess: { _ in
        } onFailure: { [self] _ in
            ui.isRecording = prevRecording
            ui.recordingTargetBindingId = prevTarget
            ui.lastFeedbackMessage = prevFeedback
        }
        if started {
            ui.recordingTargetBindingId = bindingId
            ui.isRecording = true
            ui.lastFeedbackMessage = bindingId == nil ? "Press keybind…" : "Press new key…"
            reprojectAndNotify()
        }
        return started
    }

    @discardableResult
    public func stopRecording() -> Bool {
        submitCommand(actionLabel: "capture_stop") { [backend] in
            try await backend.stopCapture()
        } onSuccess: { [self] _ in
            ui.isRecording = false
            ui.recordingTargetBindingId = nil
            ui.lastFeedbackMessage = nil
        }
    }

    public func toggleDockRecording() {
        if ui.isRecording {
            stopRecording()
        } else {
            ui.selectedTab = .macros
            reprojectAndNotify()
            beginRecording(forBindingId: nil)
        }
    }

    @discardableResult
    public func toggleEnabled(id: String) -> Bool {
        guard let existing = snapshot.bindings.first(where: { $0.id == id }) else { return false }
        let updated = MacroBinding(
            id: existing.id,
            name: existing.name,
            enabled: !existing.enabled,
            key: existing.key,
            modifiers: existing.modifiers,
            gesture: existing.gesture,
            trigger: existing.trigger,
            action: existing.action
        )
        return submitCommand(actionLabel: "upsert") { [backend] in
            try await backend.upsertBinding(updated)
        } onSuccess: { _ in }
    }

    @discardableResult
    public func runMacro(id: String) -> Bool {
        let name = snapshot.bindings.first(where: { $0.id == id })?.name ?? id
        return submitCommand(actionLabel: "trigger") { [backend] in
            try await backend.triggerBinding(id: id)
        } onSuccess: { [self] _ in
            ui.lastFeedbackMessage = "Ran \(name)"
        }
    }

    @discardableResult
    public func copyMacro(id: String) -> Bool {
        guard let binding = snapshot.bindings.first(where: { $0.id == id }) else { return false }
        let badge = MacrosStudioRenderState.triggerDisplayLabel(for: binding)
        let summary = "\(binding.name) [\(badge) · \(MacrosStudioRenderState.gestureShortLabel(for: binding.gesture))] -> \(MacrosStudioRenderState.actionSummary(for: binding.action))"
        let ok = backend.copyToClipboard(summary)
        if ok {
            ui.lastFeedbackMessage = "Copied"
            ui.lastErrorMessage = nil
        } else {
            ui.lastErrorMessage = "Copy failed"
        }
        reprojectAndNotify()
        return ok
    }

    @discardableResult
    public func deleteMacro(id: String) -> Bool {
        submitCommand(actionLabel: "delete") { [backend] in
            try await backend.deleteBinding(id: id)
        } onSuccess: { [self] deleted in
            if deleted {
                ui.lastFeedbackMessage = "Deleted"
            }
        }
    }

    @discardableResult
    public func saveEditedBinding(
        name: String? = nil,
        trigger: KeybindTrigger? = nil,
        gesture: GestureKind? = nil,
        actionKind: MacroDraftActionKind? = nil,
        actionTarget: String? = nil,
        shellCwd: String? = nil
    ) -> MacroBinding? {
        if let name { ui.draftName = name }
        if let trigger { ui.draftTrigger = trigger }
        if let gesture { ui.draftGesture = gesture }
        if let actionKind { ui.draftActionKind = actionKind }
        if let actionTarget { ui.draftActionTarget = actionTarget }
        if let shellCwd { ui.draftShellCwd = shellCwd }

        let trimmedName = ui.draftName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedName.isEmpty else {
            ui.lastErrorMessage = "Enter a macro name."
            reprojectAndNotify()
            return nil
        }
        guard let baseTrigger = ui.draftTrigger else {
            ui.lastErrorMessage = "Click Record Key first."
            reprojectAndNotify()
            return nil
        }

        let finalTrigger = KeybindTrigger(
            scope: baseTrigger.scope,
            deviceVid: baseTrigger.deviceVid,
            devicePid: baseTrigger.devicePid,
            deviceName: baseTrigger.deviceName,
            key: baseTrigger.key,
            modifiers: baseTrigger.modifiers,
            gesture: ui.draftGesture
        )

        let existingEdit = ui.editorMode.editingBindingId.flatMap { editId in
            snapshot.bindings.first(where: { $0.id == editId })
        }

        guard let action = buildMacroAction(
            kind: ui.draftActionKind,
            target: ui.draftActionTarget,
            shellCwd: ui.draftShellCwd,
            existingAction: existingEdit?.action
        ) else {
            reprojectAndNotify()
            return nil
        }

        let id = existingEdit?.id ?? Self.generateBindingId(fromName: trimmedName)
        let enabled = existingEdit?.enabled ?? true
        let binding = MacroBinding(
            id: id,
            name: trimmedName,
            enabled: enabled,
            trigger: finalTrigger,
            action: action
        )

        let submittedDraft = currentDraftSnapshot()
        let wasEditing = existingEdit != nil
        let accepted = submitCommand(actionLabel: "upsert") { [backend] in
            try await backend.upsertBinding(binding)
        } onSuccess: { [self] _ in
            if currentDraftSnapshot() == submittedDraft {
                ui.resetEditorToAdd()
            }
            ui.lastFeedbackMessage = wasEditing ? "Saved \(trimmedName)" : "Added \(trimmedName)"
            ui.lastErrorMessage = nil
        }
        return accepted ? binding : nil
    }

    @discardableResult
    public func addMacro(
        name: String,
        trigger: KeybindTrigger?,
        gesture: GestureKind,
        actionKind: MacroDraftActionKind,
        actionTarget: String,
        shellCwd: String? = nil
    ) -> MacroBinding? {
        ui.editorMode = .add
        return saveEditedBinding(
            name: name,
            trigger: trigger,
            gesture: gesture,
            actionKind: actionKind,
            actionTarget: actionTarget,
            shellCwd: shellCwd ?? ""
        )
    }

    @discardableResult
    public func togglePaused() -> Bool {
        let nextPaused = !snapshot.isPaused
        return submitCommand(actionLabel: "set_paused") { [backend] in
            try await backend.setPaused(nextPaused)
        } onSuccess: { [self] confirmedPaused in
            ui.lastFeedbackMessage = confirmedPaused ? "Macros Paused" : "Macros Active"
        }
    }

    @discardableResult
    public func resetWootingUwUDefaults() -> Bool {
        submitCommand(actionLabel: "reset_wooting") { [backend] in
            try await backend.resetWootingDefaults()
        } onSuccess: { [self] _ in
            ui.lastFeedbackMessage = "Reset Wooting UwU defaults"
        }
    }

    /// Executes a setting mutation through `MacrosStudioBackend` (`owod` `config.set` when connected,
    /// local owner when standalone). Returns `true` only after backend confirmation; on rejection
    /// retains authoritative applied config and surfaces `lastErrorMessage`.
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

    /// Non-blocking trigger for AppKit controls (`NSSlider`, `NSButton`) dispatching a setting mutation.
    @discardableResult
    public func submitSettingUpdate(
        key: String,
        value: JSONValue,
        expectedRev: UInt64? = nil
    ) -> Bool {
        enqueueSettingUpdate(key: key, value: value, expectedRev: expectedRev, onComplete: nil)
    }

    private func enqueueSettingUpdate(
        key: String,
        value: JSONValue,
        expectedRev: UInt64?,
        onComplete: (@MainActor (Bool) -> Void)?
    ) -> Bool {
        // Pass explicit `expectedRev` through verbatim when connected; omitting it avoids deadlocking
        // on unrelated products advancing owod's global `config_rev`.
        let effectiveExpectedRev: UInt64? = snapshot.isSyncedToOwod ? expectedRev : nil
        return submitCommand(actionLabel: "config.set", errorPrefix: "Setting update failed") { [backend] in
            try await backend.updateSetting(
                key: key,
                value: value,
                expectedRev: effectiveExpectedRev
            )
        } onSuccess: { [self] result in
            ui.lastSettingErrorMessage = nil
            if let applied = result.appliedConfig {
                snapshot.appliedConfig = applied
            }
            if snapshot.isSyncedToOwod && result.savedConfigRev > snapshot.appliedConfig.configRev {
                ui.savedConfigRev = result.savedConfigRev
            } else {
                ui.savedConfigRev = nil
            }
            onComplete?(true)
        } onFailure: { [self] error in
            ui.lastSettingErrorMessage = "Setting update failed: \(error)"
            onComplete?(false)
        }
    }

    @discardableResult
    public func requestPermission(
        _ permission: MacroPermissionId,
        mode: MacroPermissionRequestMode = .auto
    ) -> Bool {
        submitCommand(actionLabel: "request_permission") { [backend] in
            try await backend.requestPermission(permission, mode: mode)
        } onSuccess: { [self] result in
            if result.actionTaken == "settings_url_returned" {
                let pane: MacrosSystemSettingsPane
                switch permission {
                case .accessibility: pane = .accessibility
                case .inputMonitoring: pane = .inputMonitoring
                case .automation: pane = .automation
                }
                backend.openSystemSettings(pane)
            }
            if result.requiresRestart {
                ui.lastFeedbackMessage = "Restart OwO Macros for \(permission.label)"
            } else if result.actionTaken == "already_granted" || result.actionTaken == "rearmed" {
                ui.lastFeedbackMessage = "\(permission.label) active"
            } else if result.actionTaken == "opened_settings" || result.actionTaken == "settings_url_returned" {
                ui.lastFeedbackMessage = "Opened \(permission.label) Settings"
            } else {
                ui.lastFeedbackMessage = "Requested \(permission.label)"
            }
            backend.refreshSnapshot()
            reconcilePermissionResultIfNeeded(result)
        }
    }

    @discardableResult
    public func relaunchApp() -> Bool {
        submitCommand(actionLabel: "relaunch") { [backend] in
            try await backend.relaunchApp()
        } onSuccess: { [self] relaunching in
            if relaunching {
                ui.lastFeedbackMessage = "Relaunching OwO Macros…"
            } else {
                ui.lastErrorMessage = "Quit and reopen OwO Macros to apply Input Monitoring."
            }
        }
    }

    public func revealVault() {
        backend.revealVault()
    }

    // MARK: - Snapshot Ingestion

    private func receiveSnapshot(_ next: MacrosStudioDaemonSnapshot) {
        let previous = snapshot
        snapshot = next

        if next.appliedConfig.displayBiome != previous.appliedConfig.displayBiome
            || next.appliedConfig.configRev != previous.appliedConfig.configRev
        {
            ui.themeOverrideBiome = nil
        }

        if next.appliedConfig.configRev > previous.appliedConfig.configRev {
            ui.lastSettingErrorMessage = nil
        }

        if !next.isSyncedToOwod {
            ui.savedConfigRev = nil
        } else if let savedRev = ui.savedConfigRev, next.appliedConfig.configRev >= savedRev {
            ui.savedConfigRev = nil
            ui.lastSettingErrorMessage = nil
        }

        // If the binding currently being edited was externally deleted, reset edit mode cleanly.
        if let editId = ui.editorMode.editingBindingId,
           !next.bindings.contains(where: { $0.id == editId })
        {
            ui.resetEditorToAdd()
            ui.lastFeedbackMessage = nil
            ui.lastErrorMessage = nil
        }

        // Consume capture completion or external stop pushed by the daemon snapshot.
        var pendingRebind: (MacroBinding, KeybindTrigger)?
        if ui.isRecording {
            if let captured = next.capture.captured {
                let targetId = ui.recordingTargetBindingId
                ui.isRecording = false
                ui.recordingTargetBindingId = nil

                if let targetId {
                    if let existing = next.bindings.first(where: { $0.id == targetId }) {
                        let updatedTrigger = KeybindTrigger(
                            scope: captured.scope,
                            deviceVid: captured.deviceVid,
                            devicePid: captured.devicePid,
                            deviceName: captured.deviceName,
                            key: captured.key,
                            modifiers: captured.modifiers,
                            gesture: existing.gesture
                        )
                        let updatedBinding = MacroBinding(
                            id: existing.id,
                            name: existing.name,
                            enabled: existing.enabled,
                            trigger: updatedTrigger,
                            action: existing.action
                        )
                        pendingRebind = (updatedBinding, updatedTrigger)
                    } else {
                        ui.lastErrorMessage = "Binding was deleted while recording."
                    }
                } else {
                    ui.draftTrigger = captured
                    ui.lastFeedbackMessage = "Captured \(captured.displayLabel)"
                    ui.lastErrorMessage = nil
                }
            } else if previous.capture.isActive && !next.capture.isActive {
                ui.isRecording = false
                ui.recordingTargetBindingId = nil
            }
        }

        if next.bindings != previous.bindings {
            onBindingsReloaded?(next.bindings)
        }

        reprojectAndNotify()

        if let (updatedBinding, updatedTrigger) = pendingRebind {
            if let inFlight = pendingCommand {
                Task { @MainActor [weak self] in
                    await inFlight.value
                    guard let self else { return }
                    _ = self.submitCommand(actionLabel: "upsert") { [backend = self.backend] in
                        try await backend.upsertBinding(updatedBinding)
                    } onSuccess: { [self] _ in
                        self.ui.lastFeedbackMessage = "Bound \(updatedTrigger.displayLabel)"
                    }
                }
            } else {
                _ = submitCommand(actionLabel: "upsert") { [backend] in
                    try await backend.upsertBinding(updatedBinding)
                } onSuccess: { [self] _ in
                    ui.lastFeedbackMessage = "Bound \(updatedTrigger.displayLabel)"
                }
            }
        }
    }

    private func reconcilePermissionResultIfNeeded(_ result: MacrosPermissionActionResult) {
        guard let status = result.status else { return }
        let currentItem = snapshot.permissions.item(for: result.permission)
        let alreadyMatches = currentItem?.status == status
            && currentItem?.requiresRestart == result.requiresRestart
            && currentItem?.watching == result.watching
        guard !alreadyMatches else { return }

        let axItem = snapshot.permissions.item(for: .accessibility)
        let hidItem = snapshot.permissions.item(for: .inputMonitoring)
        let autoItem = snapshot.permissions.item(for: .automation)

        let axTrusted = (result.permission == .accessibility) ? (status == .granted) : (axItem?.status == .granted)
        let hidStatus = (result.permission == .inputMonitoring) ? status : (hidItem?.status ?? .denied)
        let autoStatus = (result.permission == .automation) ? status : (autoItem?.status ?? .notDetermined)
        let hidRestart = (result.permission == .inputMonitoring) ? result.requiresRestart : (hidItem?.requiresRestart ?? false)

        snapshot.permissions = MacroPermissionsSnapshot.make(
            accessibilityTrusted: axTrusted,
            inputMonitoringStatus: hidStatus,
            automationStatus: autoStatus,
            guiCapable: snapshot.permissions.guiCapable,
            inputMonitoringRequired: hidItem?.required ?? true,
            inputMonitoringRequiresRestart: hidRestart,
            canPromptAccessibility: axItem?.canPrompt ?? true,
            watchingAccessibility: (result.permission == .accessibility) ? result.watching : (axItem?.watching ?? false),
            watchingInputMonitoring: (result.permission == .inputMonitoring) ? result.watching : (hidItem?.watching ?? false),
            watchingAutomation: (result.permission == .automation) ? result.watching : (autoItem?.watching ?? false)
        )
    }

    // MARK: - Private Helpers

    @discardableResult
    private func submitCommand<T>(
        actionLabel: String,
        errorPrefix: String? = nil,
        operation: @escaping @MainActor () async throws -> T,
        onSuccess: @escaping @MainActor (T) -> Void,
        onFailure: (@MainActor (Error) -> Void)? = nil
    ) -> Bool {
        guard pendingCommand == nil else {
            ui.lastErrorMessage = "Wait for the current macro action to finish."
            reprojectAndNotify()
            return false
        }
        let submittedWhileSynced = snapshot.isSyncedToOwod
        pendingCommand = Task { @MainActor [self] in
            do {
                if submittedWhileSynced && !snapshot.isSyncedToOwod {
                    throw OwoCtlError.remoteError(ErrorObject(
                        code: .unavailable,
                        message: "disconnected from owod before \(actionLabel) started"
                    ))
                }
                let result = try await operation()
                pendingCommand = nil
                ui.lastErrorMessage = nil
                onSuccess(result)
                reprojectAndNotify()
            } catch {
                pendingCommand = nil
                let prefix = errorPrefix ?? "Macro \(actionLabel) failed"
                ui.lastErrorMessage = "\(prefix): \(error)"
                onFailure?(error)
                reprojectAndNotify()
            }
        }
        return true
    }

    private func reprojectAndNotify() {
        let next = MacrosStudioRenderState.project(snapshot: snapshot, ui: ui)
        let changed = (next != renderState)
        renderState = next

        let summary = StatusSummary(
            isPaused: snapshot.isPaused,
            isRecording: ui.isRecording,
            wootingConnected: snapshot.connectedDevices.contains(where: \.isWootingUwU)
        )
        if summary != lastStatusSummary {
            lastStatusSummary = summary
            onStatusSummaryChanged?(summary.isPaused, summary.isRecording, summary.wootingConnected)
        }

        if changed {
            onRenderStateChanged?(next)
        }
    }

    private func currentDraftSnapshot() -> DraftSnapshot {
        DraftSnapshot(
            mode: ui.editorMode,
            name: ui.draftName,
            trigger: ui.draftTrigger,
            gesture: ui.draftGesture,
            actionKind: ui.draftActionKind,
            target: ui.draftActionTarget,
            cwd: ui.draftShellCwd
        )
    }

    private func buildMacroAction(
        kind: MacroDraftActionKind,
        target rawTarget: String,
        shellCwd: String,
        existingAction: MacroAction?
    ) -> MacroAction? {
        let trimmed = rawTarget.trimmingCharacters(in: .whitespacesAndNewlines)
        switch kind {
        case .owoAction:
            let parts = trimmed.split(separator: ".", maxSplits: 1).map(String.init)
            guard parts.count == 2, !parts[0].isEmpty, !parts[1].isEmpty else {
                ui.lastErrorMessage = "Use service.action (e.g. speak.dictation_toggle)."
                return nil
            }
            let preservedArgs: [String: JSONValue]
            if case .serviceCall(let oldService, let oldAction, let oldArgs) = existingAction,
               oldService == parts[0], oldAction == parts[1]
            {
                preservedArgs = oldArgs
            } else {
                preservedArgs = [:]
            }
            return .serviceCall(serviceId: parts[0], action: parts[1], arguments: preservedArgs)
        case .keystroke:
            let parsed = MacrosStudioRenderState.parseKeystrokeSpec(trimmed)
            guard !parsed.key.isEmpty else {
                ui.lastErrorMessage = "Enter a key (e.g. return or cmd+tab)."
                return nil
            }
            return .sendKeystroke(key: parsed.key, modifiers: parsed.modifiers)
        case .shell:
            guard !trimmed.isEmpty else {
                ui.lastErrorMessage = "Enter a shell script or command."
                return nil
            }
            let cleanedCwd = shellCwd.trimmingCharacters(in: .whitespacesAndNewlines)
            return .shellScript(rawTarget, cwd: cleanedCwd.isEmpty ? nil : cleanedCwd)
        case .text:
            guard !trimmed.isEmpty else {
                ui.lastErrorMessage = "Enter text to paste or copy."
                return nil
            }
            let autoPaste: Bool
            if case .clipboardText(_, let existingAutoPaste) = existingAction {
                autoPaste = existingAutoPaste
            } else {
                autoPaste = true
            }
            return .clipboardText(text: trimmed, autoPaste: autoPaste)
        }
    }

    public static func generateBindingId(fromName name: String?) -> String {
        let raw = (name ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let slug = raw
            .lowercased()
            .map { $0.isLetter || $0.isNumber ? $0 : "_" }
        let cleanSlug = String(slug).trimmingCharacters(in: CharacterSet(charactersIn: "_"))
        let base = cleanSlug.isEmpty ? "item" : cleanSlug
        return "macro_\(base)_\(UUID().uuidString.prefix(6).lowercased())"
    }
}
