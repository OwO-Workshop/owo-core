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

/// Action kinds available in the inline Add Macro row.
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

/// System Settings privacy panes linked from the Keypad tab.
public enum MacrosSystemSettingsPane: String, Sendable, Equatable {
    case accessibility
    case inputMonitoring
    case automation

    public var urlString: String {
        switch self {
        case .accessibility:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        case .inputMonitoring:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"
        case .automation:
            return "x-apple.systempreferences:com.apple.preference.security?Privacy_Automation"
        }
    }
}

/// Exact Variant C Pinnable Studio Window layout matching `OwO Speak` (`660x462`, `172px` left rail).
public struct MacrosStudioLayout: Sendable, Equatable {
    public let width: CGFloat = 660
    public let height: CGFloat = 462
    public let leftRailWidth: CGFloat = 172
    public let topHeaderHeight: CGFloat = 42

    public init() {}

    public var leftRail: CGRect { CGRect(x: 0, y: 0, width: leftRailWidth, height: height) }
    public var topHeader: CGRect { CGRect(x: leftRailWidth, y: 0, width: width - leftRailWidth, height: topHeaderHeight) }
    public var contentPane: CGRect {
        CGRect(x: leftRailWidth, y: topHeaderHeight, width: width - leftRailWidth, height: height - topHeaderHeight)
    }
    public var brandHeader: CGRect { CGRect(x: 14, y: 14, width: leftRailWidth - 28, height: 38) }

    public var navItems: [CGRect] {
        (0..<MacrosPanelTab.allCases.count).map { idx in
            CGRect(x: 10, y: 68 + CGFloat(idx) * 34, width: leftRailWidth - 20, height: 30)
        }
    }

    public var dockRecordButton: CGRect { CGRect(x: 12, y: height - 76, width: leftRailWidth - 24, height: 30) }
    public var dockPauseButton: CGRect { CGRect(x: 12, y: height - 40, width: leftRailWidth - 24, height: 30) }

    public var pinButton: CGRect { CGRect(x: width - 92, y: 8, width: 54, height: 26) }
    public var closeButton: CGRect { CGRect(x: width - 32, y: 8, width: 24, height: 26) }
}

private final class BindingsObserverRegistration: @unchecked Sendable {
    private let dispatcher: MacroDispatcher
    private let token: UUID

    init(dispatcher: MacroDispatcher, handler: @escaping MacroDispatcher.BindingsChangedHandler) {
        self.dispatcher = dispatcher
        self.token = dispatcher.addBindingsObserver(handler)
    }

    deinit {
        dispatcher.removeBindingsObserver(token)
    }
}

/// Pure, testable `@MainActor` view-model backing Variant C — Minimal Pinnable Studio Window.
@MainActor
public final class MacrosStudioViewModel {
    public static let navigationOrder: [MacrosPanelTab] = [.macros, .keypad, .settings]

    public let dispatcher: MacroDispatcher
    public let vault: MacroVault

    public private(set) var selectedTab: MacrosPanelTab = .macros
    public private(set) var isPinned: Bool = false
    public private(set) var isVisible: Bool = false
    public private(set) var isPaused: Bool
    public private(set) var isRecording: Bool = false
    public private(set) var recordingTargetBindingId: String?
    public private(set) var editingBindingId: String?
    public private(set) var draftTrigger: KeybindTrigger?
    public var draftName: String = ""
    public var draftGesture: GestureKind = .singleTap
    public private(set) var draftActionKind: MacroDraftActionKind = .owoAction
    public var draftActionTarget: String = ""
    public var draftShellCwd: String = ""
    public private(set) var editorRevision: UInt64 = 0
    public private(set) var bindings: [MacroBinding] = []
    public private(set) var connectedDevices: [HidDeviceInfo] = []
    public private(set) var config: MacroLKGConfig
    public private(set) var theme: MacrosBiomePalette
    public private(set) var isSyncedToOwod: Bool
    public private(set) var accessibilityTrusted: Bool = false
    public private(set) var inputMonitoringTrusted: Bool = false
    public private(set) var permissionsSnapshot: MacroPermissionsSnapshot = MacroPermissionsSnapshot.make(
        accessibilityTrusted: false,
        inputMonitoringStatus: .denied,
        guiCapable: true
    )
    public private(set) var lastKeyEventText: String = "Press any keypad or keyboard key…"
    public private(set) var lastFeedbackMessage: String?
    public private(set) var lastErrorMessage: String?

    public typealias ControlCall = @MainActor (ServiceCallParams) async throws -> [String: JSONValue]
    private let controlCall: ControlCall
    private(set) var pendingCommand: Task<Void, Never>?
    private let copyToClipboard: @MainActor (String) -> Bool
    private let onUpdateSettingAction: @MainActor (String, JSONValue) throws -> MacroLKGConfig
    private let onOpenSystemSettingsAction: @MainActor (MacrosSystemSettingsPane) -> Void
    private let onRevealVaultAction: @MainActor (URL) -> Void
    private var bindingsObserver: BindingsObserverRegistration?

    public var onDidChange: (@MainActor () -> Void)?
    public var onBindingsReloaded: (@MainActor ([MacroBinding]) -> Void)?
    public var onStatusSummaryChanged: (@MainActor (_ isPaused: Bool, _ isRecording: Bool, _ wootingConnected: Bool) -> Void)?

    public init(
        dispatcher: MacroDispatcher,
        vault: MacroVault = MacroVault(),
        initialConfig: MacroLKGConfig = .default,
        isSyncedToOwod: Bool = false,
        controlCall: @escaping ControlCall = { try await callMacrosControl($0) },
        copyToClipboard: @escaping @MainActor (String) -> Bool = MacrosStudioViewModel.defaultCopyToClipboard,
        onUpdateSetting: @escaping @MainActor (String, JSONValue) throws -> MacroLKGConfig = { key, val in
            try MacroLKGConfig.default.updating(key: key, value: val, markStandaloneDirty: true)
        },
        onOpenSystemSettings: @escaping @MainActor (MacrosSystemSettingsPane) -> Void = MacrosStudioViewModel.defaultOpenSystemSettings,
        onRevealVault: @escaping @MainActor (URL) -> Void = MacrosStudioViewModel.defaultRevealVault
    ) {
        self.dispatcher = dispatcher
        self.vault = vault
        self.config = initialConfig
        self.theme = MacrosBiomePalette.resolve(from: initialConfig)
        self.isSyncedToOwod = isSyncedToOwod
        self.controlCall = controlCall
        self.isPaused = dispatcher.isPaused
        self.copyToClipboard = copyToClipboard
        self.onUpdateSettingAction = onUpdateSetting
        self.onOpenSystemSettingsAction = onOpenSystemSettings
        self.onRevealVaultAction = onRevealVault
        refreshFromDispatcher()
        self.bindingsObserver = BindingsObserverRegistration(dispatcher: dispatcher) { [weak self] updated in
            Task { @MainActor [weak self] in
                self?.applyBindings(updated)
            }
        }
    }

    public var isEditing: Bool {
        editingBindingId != nil
    }

    public var windowLevel: NSWindow.Level {
        isPinned ? .floating : .normal
    }

    public var wootingDevice: HidDeviceInfo? {
        connectedDevices.first(where: \.isWootingUwU)
    }

    public var isWootingConnected: Bool {
        wootingDevice != nil
    }

    public var syncBadgeText: String {
        if isPaused {
            return "Paused"
        }
        return isSyncedToOwod ? "Synced · owod" : "Standalone"
    }

    public var dockRecordTitle: String {
        isRecording ? "Listening… (Cancel)" : "Record Keybind"
    }

    public var dockPauseTitle: String {
        isPaused ? "Resume Macros" : "Pause Macros"
    }

    public var missingPermissions: [MacroPermissionItem] {
        permissionsSnapshot.missingItems
    }

    public var showMissingPermissionBanner: Bool {
        !missingPermissions.isEmpty
    }

    public var primaryMissingPermission: MacroPermissionItem? {
        missingPermissions.first(where: { $0.id == MacroPermissionId.accessibility.rawValue })
            ?? missingPermissions.first
    }

    public var accessibilityPermissionItem: MacroPermissionItem? {
        permissionsSnapshot.item(for: .accessibility)
    }

    public var inputMonitoringPermissionItem: MacroPermissionItem? {
        permissionsSnapshot.item(for: .inputMonitoring)
    }

    public var inputMonitoringRequiresRestart: Bool {
        inputMonitoringPermissionItem?.requiresRestart ?? false
    }

    public var missingPermissionBannerSummary: String {
        guard let primary = primaryMissingPermission else { return "" }
        if primary.requiresRestart {
            return "\(primary.label) granted — restart OwO Macros to activate USB keypads."
        }
        let labels = missingPermissions.map(\.label)
        return "Permissions needed: \(labels.joined(separator: " & "))"
    }

    public var vaultDisplayPath: String {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let path = vault.directoryURL.path
        if path == home { return "~" }
        if path.hasPrefix(home + "/") { return "~" + String(path.dropFirst(home.count)) }
        return path
    }

    public func setVisible(_ visible: Bool) {
        isVisible = visible
        if visible {
            refreshFromDispatcher()
        }
        onDidChange?()
    }

    public func selectTab(_ tab: MacrosPanelTab) {
        selectedTab = tab
        lastErrorMessage = nil
        refreshFromDispatcher()
        onDidChange?()
    }

    @discardableResult
    public func togglePin() -> NSWindow.Level {
        isPinned.toggle()
        onDidChange?()
        return windowLevel
    }

    public func refreshFromDispatcher() {
        bindings = dispatcher.currentBindings()
        isPaused = dispatcher.isPaused
        if let devices = dispatcher.devicesProvider?() {
            connectedDevices = devices
        }
        if let snapshot = dispatcher.permissionsSnapshotProvider?() {
            applyPermissionsSnapshotOnly(snapshot)
        } else if let trust = dispatcher.trustStatusProvider?() {
            let hasDevice = bindings.contains { $0.enabled && $0.trigger?.scope == .device }
            let existingAuto = permissionsSnapshot.item(for: .automation)
            let snapshot = MacroPermissionsSnapshot.make(
                accessibilityTrusted: trust.accessibility,
                inputMonitoringStatus: trust.inputMonitoring ? .granted : .denied,
                automationStatus: existingAuto?.status ?? .notDetermined,
                guiCapable: true,
                inputMonitoringRequired: hasDevice,
                canPromptAccessibility: accessibilityPermissionItem?.canPrompt ?? true,
                watchingAutomation: existingAuto?.watching ?? false
            )
            applyPermissionsSnapshotOnly(snapshot)
        }
        syncCaptureCompletionIfNeeded(notify: false)
    }

    private func applyPermissionsSnapshotOnly(_ snapshot: MacroPermissionsSnapshot) {
        permissionsSnapshot = snapshot
        accessibilityTrusted = snapshot.item(for: .accessibility)?.status == .granted
        inputMonitoringTrusted = snapshot.item(for: .inputMonitoring)?.status == .granted
    }

    public func applyPermissions(_ snapshot: MacroPermissionsSnapshot) {
        applyPermissionsSnapshotOnly(snapshot)
        onDidChange?()
    }

    public func applyBindings(_ updated: [MacroBinding]) {
        bindings = updated
        if let editId = editingBindingId, !updated.contains(where: { $0.id == editId }) {
            editingBindingId = nil
            editorRevision &+= 1
        }
        onBindingsReloaded?(updated)
        onDidChange?()
    }

    public func applyDevices(_ devices: [HidDeviceInfo]) {
        connectedDevices = devices
        notifyStatusSummary()
        onDidChange?()
    }

    public func applyConfig(_ updated: MacroLKGConfig) {
        config = updated
        theme = MacrosBiomePalette.resolve(from: updated)
        onDidChange?()
    }

    /// Directly switches the active `display.biome` pack (e.g. live `owo.theme.changed`).
    public func applyTheme(biome: String?) {
        let trimmed = biome?.trimmingCharacters(in: .whitespacesAndNewlines)
        let targetBiome = (trimmed?.isEmpty == false ? trimmed : nil) ?? MacroLKGConfig.defaultDisplayBiome
        applyConfig(config.withDisplayTheme(biome: targetBiome))
    }

    public func applyConnection(isSynced: Bool) {
        isSyncedToOwod = isSynced
        onDidChange?()
    }

    public func recordObservedInput(_ event: UnifiedInputEvent) {
        let badge = KeyCodeMap.displayLabel(
            key: event.key,
            modifiers: event.modifiers,
            deviceName: event.deviceName,
            isDeviceScoped: event.source == .hidKeypad || event.deviceVid != nil
        )
        let phaseLabel = event.phase == .down ? "down" : "up"
        lastKeyEventText = "\(badge) (\(phaseLabel))"
        syncCaptureCompletionIfNeeded(notify: false)
        onDidChange?()
    }

    /// Standalone and connected requests enter the same owner handler. A failed RPC is never replayed.
    @discardableResult
    private func submit(
        _ action: String,
        arguments: [String: JSONValue] = [:],
        success: @escaping @MainActor ([String: JSONValue]) -> Void
    ) -> Bool {
        guard pendingCommand == nil else {
            lastErrorMessage = "Wait for the current macro action to finish."
            onDidChange?()
            return false
        }
        func failed(_ error: Error) {
            lastErrorMessage = "Macro \(action) failed: \(error)"
            onDidChange?()
        }
        func finish(_ result: [String: JSONValue]) {
            bindings = dispatcher.currentBindings()
            lastErrorMessage = nil
            success(result)
            onDidChange?()
        }
        if !isSyncedToOwod {
            do {
                let result = try dispatcher.handleServiceCall(action: action, arguments: arguments)
                finish(result)
                return result["deleted"]?.boolValue ?? true
            } catch {
                failed(error)
                return false
            }
        }
        let call = ServiceCallParams(serviceId: MacroDispatcher.canonicalServiceId, action: action, arguments: arguments)
        pendingCommand = Task {
            do {
                let result = try await controlCall(call)
                pendingCommand = nil
                finish(result)
            } catch {
                pendingCommand = nil
                failed(error)
            }
        }
        return true
    }

    private func upsert(_ binding: MacroBinding, success: @escaping @MainActor () -> Void) -> Bool {
        do {
            return submit("upsert", arguments: try encodeToJSONObject(binding)) { _ in success() }
        } catch {
            lastErrorMessage = "Save failed: \(error)"
            onDidChange?()
            return false
        }
    }

    public func beginRecording(forBindingId bindingId: String?) {
        submit("capture_start") { [self] _ in
            recordingTargetBindingId = bindingId
            isRecording = true
            lastFeedbackMessage = bindingId == nil ? "Press keybind…" : "Press new key…"
            notifyStatusSummary()
            syncCaptureCompletionIfNeeded(notify: false)
        }
    }

    public func stopRecording() {
        submit("capture_stop") { [self] _ in
            isRecording = false
            recordingTargetBindingId = nil
            lastFeedbackMessage = nil
            notifyStatusSummary()
        }
    }

    public func toggleDockRecording() {
        if isRecording {
            stopRecording()
        } else {
            selectedTab = .macros
            beginRecording(forBindingId: nil)
        }
    }

    /// Consumes a completed press-to-record trigger from `dispatcher.captureController`.
    public func syncCaptureCompletionIfNeeded(notify: Bool = true) {
        let status = dispatcher.captureController.status()
        guard isRecording else { return }

        if let captured = status.captured {
            let targetId = recordingTargetBindingId
            isRecording = false
            recordingTargetBindingId = nil

            if let targetId, let existing = bindings.first(where: { $0.id == targetId }) {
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
                _ = upsert(updatedBinding) { [self] in
                    lastFeedbackMessage = "Bound \(updatedTrigger.displayLabel)"
                }
            } else {
                draftTrigger = captured
                lastFeedbackMessage = "Captured \(captured.displayLabel)"
                lastErrorMessage = nil
            }
            notifyStatusSummary()
            if notify { onDidChange?() }
        } else if !status.active {
            isRecording = false
            recordingTargetBindingId = nil
            notifyStatusSummary()
            if notify { onDidChange?() }
        }
    }

    @discardableResult
    public func toggleEnabled(id: String) -> Bool {
        guard let existing = bindings.first(where: { $0.id == id }) else { return false }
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
        return upsert(updated) {}
    }

    @discardableResult
    public func runMacro(id: String) -> Bool {
        let name = bindings.first(where: { $0.id == id })?.name ?? id
        return submit("trigger", arguments: ["id": .string(id)]) { [self] _ in
            lastFeedbackMessage = "Ran \(name)"
        }
    }

    @discardableResult
    public func copyMacro(id: String) -> Bool {
        guard let binding = bindings.first(where: { $0.id == id }) else { return false }
        let badge = Self.triggerDisplayLabel(for: binding)
        let summary = "\(binding.name) [\(badge) · \(Self.gestureShortLabel(for: binding.gesture))] -> \(Self.actionSummary(for: binding.action))"
        let ok = copyToClipboard(summary)
        if ok {
            lastFeedbackMessage = "Copied"
            lastErrorMessage = nil
        } else {
            lastErrorMessage = "Copy failed"
        }
        onDidChange?()
        return ok
    }

    @discardableResult
    public func deleteMacro(id: String) -> Bool {
        submit("delete", arguments: ["id": .string(id)]) { [self] result in
            if result["deleted"]?.boolValue == true { lastFeedbackMessage = "Deleted" }
        }
    }

    /// Loads an existing macro binding into the editor form for in-place editing (preserving its `id`).
    @discardableResult
    public func beginEditing(id: String) -> Bool {
        guard let existing = bindings.first(where: { $0.id == id }) else {
            return false
        }
        selectedTab = .macros
        editingBindingId = existing.id
        draftName = existing.name
        draftGesture = existing.gesture
        draftTrigger = existing.trigger ?? KeybindTrigger(
            scope: .global,
            key: existing.key,
            modifiers: existing.modifiers,
            gesture: existing.gesture
        )

        switch existing.action {
        case .serviceCall(let serviceId, let action, _):
            draftActionKind = .owoAction
            draftActionTarget = "\(serviceId).\(action)"
            draftShellCwd = ""
        case .sendKeystroke(let key, let modifiers):
            draftActionKind = .keystroke
            draftActionTarget = modifiers.isEmpty ? key : (modifiers + [key]).joined(separator: "+")
            draftShellCwd = ""
        case .shellCommand:
            draftActionKind = .shell
            draftActionTarget = existing.action.editableShellText ?? ""
            draftShellCwd = existing.action.shellWorkingDirectory ?? ""
        case .clipboardText(let text, _):
            draftActionKind = .text
            draftActionTarget = text
            draftShellCwd = ""
        case .observeOnly:
            draftActionKind = .shell
            draftActionTarget = ""
            draftShellCwd = ""
        }

        lastErrorMessage = nil
        lastFeedbackMessage = "Editing \(existing.name)"
        editorRevision &+= 1
        onDidChange?()
        return true
    }

    /// Cancels in-place editing and resets draft fields.
    public func cancelEditing() {
        editingBindingId = nil
        draftName = ""
        draftTrigger = nil
        draftGesture = .singleTap
        draftActionTarget = ""
        draftShellCwd = ""
        lastErrorMessage = nil
        lastFeedbackMessage = nil
        editorRevision &+= 1
        onDidChange?()
    }

    /// Switches the editor action kind (expanding into the multi-line shell editor when `.shell`).
    public func setDraftActionKind(_ kind: MacroDraftActionKind) {
        guard draftActionKind != kind else { return }
        draftActionKind = kind
        editorRevision &+= 1
        onDidChange?()
    }

    /// Saves either an in-place edit (preserving `editingBindingId` & `enabled`) or adds a new macro.
    @discardableResult
    public func saveEditedBinding(
        name: String? = nil,
        trigger: KeybindTrigger? = nil,
        gesture: GestureKind? = nil,
        actionKind: MacroDraftActionKind? = nil,
        actionTarget: String? = nil,
        shellCwd: String? = nil
    ) -> MacroBinding? {
        let effectiveName = name ?? draftName
        let effectiveTrigger = trigger ?? draftTrigger
        let effectiveGesture = gesture ?? draftGesture
        let effectiveActionKind = actionKind ?? draftActionKind
        let effectiveTarget = actionTarget ?? draftActionTarget
        let effectiveCwd = shellCwd ?? draftShellCwd

        let trimmedName = effectiveName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedName.isEmpty else {
            lastErrorMessage = "Enter a macro name."
            onDidChange?()
            return nil
        }
        guard let baseTrigger = effectiveTrigger else {
            lastErrorMessage = "Click Record Key first."
            onDidChange?()
            return nil
        }
        let finalTrigger = KeybindTrigger(
            scope: baseTrigger.scope,
            deviceVid: baseTrigger.deviceVid,
            devicePid: baseTrigger.devicePid,
            deviceName: baseTrigger.deviceName,
            key: baseTrigger.key,
            modifiers: baseTrigger.modifiers,
            gesture: effectiveGesture
        )

        guard let action = buildMacroAction(
            kind: effectiveActionKind,
            target: effectiveTarget,
            shellCwd: effectiveCwd
        ) else {
            onDidChange?()
            return nil
        }

        let existingEdit = editingBindingId.flatMap { editId in
            bindings.first(where: { $0.id == editId })
        }
        let id = existingEdit?.id ?? MacroDispatcher.generateBindingId(fromName: trimmedName)
        let enabled = existingEdit?.enabled ?? true
        let binding = MacroBinding(
            id: id,
            name: trimmedName,
            enabled: enabled,
            trigger: finalTrigger,
            action: action
        )

        let revision = editorRevision
        let accepted = upsert(binding) { [self] in
            guard revision == editorRevision else { return }
            let wasEditing = existingEdit != nil
            editingBindingId = nil
            draftName = ""
            draftTrigger = nil
            draftGesture = .singleTap
            draftActionTarget = ""
            draftShellCwd = ""
            lastFeedbackMessage = wasEditing ? "Saved \(trimmedName)" : "Added \(trimmedName)"
            lastErrorMessage = nil
            editorRevision &+= 1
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
        editingBindingId = nil
        return saveEditedBinding(
            name: name,
            trigger: trigger,
            gesture: gesture,
            actionKind: actionKind,
            actionTarget: actionTarget,
            shellCwd: shellCwd ?? ""
        )
    }

    private func buildMacroAction(
        kind: MacroDraftActionKind,
        target rawTarget: String,
        shellCwd: String
    ) -> MacroAction? {
        let trimmed = rawTarget.trimmingCharacters(in: .whitespacesAndNewlines)
        switch kind {
        case .owoAction:
            let parts = trimmed.split(separator: ".", maxSplits: 1).map(String.init)
            guard parts.count == 2, !parts[0].isEmpty, !parts[1].isEmpty else {
                lastErrorMessage = "Use service.action (e.g. speak.dictation_toggle)."
                return nil
            }
            return .serviceCall(serviceId: parts[0], action: parts[1], arguments: [:])
        case .keystroke:
            let parsed = Self.parseKeystrokeSpec(trimmed)
            guard !parsed.key.isEmpty else {
                lastErrorMessage = "Enter a key (e.g. return or cmd+tab)."
                return nil
            }
            return .sendKeystroke(key: parsed.key, modifiers: parsed.modifiers)
        case .shell:
            guard !trimmed.isEmpty else {
                lastErrorMessage = "Enter a shell script or command."
                return nil
            }
            let cleanedCwd = shellCwd.trimmingCharacters(in: .whitespacesAndNewlines)
            return .shellScript(rawTarget, cwd: cleanedCwd.isEmpty ? nil : cleanedCwd)
        case .text:
            guard !trimmed.isEmpty else {
                lastErrorMessage = "Enter text to paste or copy."
                return nil
            }
            return .clipboardText(text: trimmed, autoPaste: true)
        }
    }

    public func applyPause(_ paused: Bool) {
        isPaused = paused
        notifyStatusSummary()
        onDidChange?()
    }

    public func togglePaused() {
        submit("set_paused", arguments: ["paused": .bool(!dispatcher.isPaused)]) { [self] result in
            if let paused = result["paused"]?.boolValue {
                applyPause(paused)
                lastFeedbackMessage = paused ? "Macros Paused" : "Macros Active"
            }
        }
    }

    @discardableResult
    public func resetWootingUwUDefaults() -> Bool {
        submit("reset_wooting") { [self] _ in
            lastFeedbackMessage = "Reset Wooting UwU defaults"
        }
    }

    @discardableResult
    public func updateSetting(key: String, value: JSONValue) -> Bool {
        do {
            config = try onUpdateSettingAction(key, value)
            lastErrorMessage = nil
            onDidChange?()
            return true
        } catch {
            lastErrorMessage = "Setting update failed: \(error)"
            onDidChange?()
            return false
        }
    }

    /// Requests, opens System Settings for, or rechecks a macOS TCC permission through the single
    /// Tier 5 `macros.request_permission` owner action (`owod` when connected, local dispatcher when standalone).
    @discardableResult
    public func requestPermission(
        _ permission: MacroPermissionId,
        mode: MacroPermissionRequestMode = .auto
    ) -> Bool {
        submit(
            "request_permission",
            arguments: [
                "permission": .string(permission.rawValue),
                "mode": .string(mode.rawValue),
            ]
        ) { [self] result in
            if let snapshot = dispatcher.permissionsSnapshotProvider?() {
                applyPermissionsSnapshotOnly(snapshot)
            } else if let statusRaw = result["status"]?.stringValue,
                let status = MacroPermissionStatus(rawValue: statusRaw)
            {
                let watching = result["watching"]?.boolValue ?? false
                let requiresRestart = result["requires_restart"]?.boolValue ?? false
                let axTrusted = (permission == .accessibility) ? (status == .granted) : accessibilityTrusted
                let hidStatus: MacroPermissionStatus = (permission == .inputMonitoring)
                    ? status
                    : (inputMonitoringPermissionItem?.status ?? (inputMonitoringTrusted ? .granted : .denied))
                let autoItem = permissionsSnapshot.item(for: .automation)
                let autoStatus: MacroPermissionStatus = (permission == .automation)
                    ? status
                    : (autoItem?.status ?? .notDetermined)
                let hidRestart = (permission == .inputMonitoring) ? requiresRestart : inputMonitoringRequiresRestart
                let snap = MacroPermissionsSnapshot.make(
                    accessibilityTrusted: axTrusted,
                    inputMonitoringStatus: hidStatus,
                    automationStatus: autoStatus,
                    guiCapable: true,
                    inputMonitoringRequired: inputMonitoringPermissionItem?.required ?? true,
                    inputMonitoringRequiresRestart: hidRestart,
                    canPromptAccessibility: accessibilityPermissionItem?.canPrompt ?? true,
                    watchingAccessibility: (permission == .accessibility) ? watching : (accessibilityPermissionItem?.watching ?? false),
                    watchingInputMonitoring: (permission == .inputMonitoring) ? watching : (inputMonitoringPermissionItem?.watching ?? false),
                    watchingAutomation: (permission == .automation) ? watching : (autoItem?.watching ?? false)
                )
                applyPermissionsSnapshotOnly(snap)
            }

            let actionTaken = result["action_taken"]?.stringValue ?? ""
            if actionTaken == "settings_url_returned" {
                let pane: MacrosSystemSettingsPane
                switch permission {
                case .accessibility: pane = .accessibility
                case .inputMonitoring: pane = .inputMonitoring
                case .automation: pane = .automation
                }
                onOpenSystemSettingsAction(pane)
            }
            if result["requires_restart"]?.boolValue == true {
                lastFeedbackMessage = "Restart OwO Macros for \(permission.label)"
            } else if actionTaken == "already_granted" || actionTaken == "rearmed" {
                lastFeedbackMessage = "\(permission.label) active"
            } else if actionTaken == "opened_settings" || actionTaken == "settings_url_returned" {
                lastFeedbackMessage = "Opened \(permission.label) Settings"
            } else {
                lastFeedbackMessage = "Requested \(permission.label)"
            }
        }
    }

    /// Requests a clean process relaunch through the single Tier 5 `macros.relaunch` owner action
    /// (used when macOS 15 caches Input Monitoring denial and requires restarting OwO Macros).
    @discardableResult
    public func relaunchApp() -> Bool {
        submit("relaunch") { [self] result in
            if result["relaunching"]?.boolValue == true {
                lastFeedbackMessage = "Relaunching OwO Macros…"
            } else {
                lastErrorMessage = "Quit and reopen OwO Macros to apply Input Monitoring."
            }
        }
    }

    public func revealVault() {
        onRevealVaultAction(vault.directoryURL)
    }

    private func notifyStatusSummary() {
        onStatusSummaryChanged?(isPaused, isRecording, isWootingConnected)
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
        case .shellCommand(let command, let args, _, let script):
            let rawText: String
            if let script, !script.isEmpty {
                rawText = script
            } else if (command == "/bin/zsh" || command == "/bin/sh" || command == "/bin/bash"),
                      args.count == 2,
                      (args[0] == "-lc" || args[0] == "-c")
            {
                rawText = args[1]
            } else {
                let tail = args.isEmpty ? "" : " " + args.joined(separator: " ")
                rawText = "\(command)\(tail)"
            }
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

    public static func defaultCopyToClipboard(_ text: String) -> Bool {
        let pb = NSPasteboard.general
        pb.clearContents()
        return pb.setString(text, forType: .string)
    }

    public static func defaultOpenSystemSettings(_ pane: MacrosSystemSettingsPane) {
        if let url = URL(string: pane.urlString) {
            NSWorkspace.shared.open(url)
        }
    }

    public static func defaultRevealVault(_ url: URL) {
        try? FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
        NSWorkspace.shared.activateFileViewerSelecting([url])
    }
}

@MainActor
private final class MacrosStudioPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { true }
}

@MainActor
private final class FlippedMacrosView: NSView {
    override var isFlipped: Bool { true }
}

private final class StudioFieldCell: NSTextFieldCell {
    override func drawingRect(forBounds rect: NSRect) -> NSRect {
        super.drawingRect(forBounds: rect.insetBy(dx: 5, dy: 4))
    }
}

/// Native AppKit Variant C — Minimal Pinnable Studio Window (`660x462`, `172px` left rail).
///
/// Pure AppKit, zero SwiftUI, zero WebViews, zero network calls.
@MainActor
public final class MacrosStudioWindowController: NSObject, NSWindowDelegate {
    public let layout: MacrosStudioLayout
    public let viewModel: MacrosStudioViewModel

    private let panel: MacrosStudioPanel
    private let panelVisibleOverride: (@MainActor () -> Bool)?
    private let appActiveOverride: (@MainActor () -> Bool)?
    private let rootView: FlippedMacrosView
    private let leftRailView: FlippedMacrosView
    private let dividerView: NSView
    private let topHeaderView: FlippedMacrosView
    private let headerDividerView: NSView
    private let contentHostView: FlippedMacrosView

    private let brandTitleLabel: NSTextField
    private let syncBadgeLabel: NSTextField
    private var navButtons: [MacrosPanelTab: NSButton] = [:]
    private let dockRecordButton: NSButton
    private let dockPauseButton: NSButton

    private let headerTitleLabel: NSTextField
    private let headerFeedbackLabel: NSTextField
    private let pinButton: NSButton
    private let closeButton: NSButton

    // Inline Add / Edit Macro controls preserved across lightweight header/feedback updates.
    private var addNameField: NSTextField?
    private var addRecordButton: NSButton?
    private var addGesturePopup: NSPopUpButton?
    private var addActionKindPopup: NSPopUpButton?
    private var addActionTargetField: NSTextField?
    private var addShellCwdField: NSTextField?
    private var addShellScriptView: NSTextView?
    private var addSubmitButton: NSButton?
    private var addCancelButton: NSButton?
    private var lastKeyReadoutLabel: NSTextField?
    private var permissionBannerView: NSView?
    private var permissionBannerLabel: NSTextField?
    private var permissionBannerRelaunchButton: NSButton?
    private var keypadInputMonitoringRelaunchButton: NSButton?

    private var lastRenderedTab: MacrosPanelTab?
    private var lastContentSignature: Int = 0
    private var lastSyncedEditorRevision: UInt64 = 0

    public var windowFrame: NSRect { panel.frame }
    var contentView: NSView { rootView }
    var windowDelegate: NSWindowDelegate? { panel.delegate }
    public var windowLevel: NSWindow.Level { panel.level }
    public var isVisible: Bool { viewModel.isVisible }
    public var hidesOnDeactivate: Bool { panel.hidesOnDeactivate }
    public var currentTheme: MacrosBiomePalette { viewModel.theme }
    public var effectiveAppearanceName: NSAppearance.Name? { panel.appearance?.name }
    public var hasShellScriptEditor: Bool { addShellScriptView != nil }
    public var shellScriptEditorText: String { addShellScriptView?.string ?? "" }
    public var shellCwdFieldText: String { addShellCwdField?.stringValue ?? "" }
    public var primarySubmitButtonTitle: String { addSubmitButton?.title ?? "" }
    public var hasCancelEditButton: Bool { addCancelButton != nil }
    public var hasMissingPermissionBanner: Bool { permissionBannerView != nil }
    public var missingPermissionBannerText: String { permissionBannerLabel?.stringValue ?? "" }
    public var hasBannerRelaunchButton: Bool { permissionBannerRelaunchButton != nil }
    public var hasKeypadRelaunchButton: Bool { keypadInputMonitoringRelaunchButton != nil }

    public func triggerBannerRelaunch() {
        permissionBannerRelaunchButton?.performClick(nil)
    }

    public func triggerKeypadRelaunch() {
        keypadInputMonitoringRelaunchButton?.performClick(nil)
    }

    public init(
        viewModel: MacrosStudioViewModel,
        layout: MacrosStudioLayout = MacrosStudioLayout(),
        isPanelVisible: (@MainActor () -> Bool)? = nil,
        isAppActive: (@MainActor () -> Bool)? = nil
    ) {
        self.viewModel = viewModel
        self.layout = layout
        self.panelVisibleOverride = isPanelVisible
        self.appActiveOverride = isAppActive

        let initialTheme = viewModel.theme
        let contentRect = NSRect(x: 0, y: 0, width: layout.width, height: layout.height)
        let panel = MacrosStudioPanel(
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
        panel.appearance = NSAppearance(named: initialTheme.isLight ? .aqua : .darkAqua)
        panel.collectionBehavior = [.moveToActiveSpace, .fullScreenAuxiliary]

        let rootView = FlippedMacrosView(frame: contentRect)
        rootView.wantsLayer = true
        rootView.layer?.masksToBounds = true

        let leftRailView = FlippedMacrosView(frame: layout.leftRail)
        leftRailView.wantsLayer = true

        let dividerView = NSView(frame: NSRect(x: layout.leftRailWidth, y: 0, width: 1, height: layout.height))
        dividerView.wantsLayer = true

        let topHeaderView = FlippedMacrosView(frame: layout.topHeader)
        topHeaderView.wantsLayer = true

        let headerDividerView = NSView(
            frame: NSRect(x: layout.topHeader.minX, y: layout.topHeaderHeight - 1, width: layout.topHeader.width, height: 1)
        )
        headerDividerView.wantsLayer = true

        let contentHostView = FlippedMacrosView(frame: layout.contentPane)
        contentHostView.wantsLayer = true

        let brandTitleLabel = Self.makeLabel(frame: NSRect(x: 14, y: 14, width: layout.leftRailWidth - 28, height: 19))
        brandTitleLabel.stringValue = "OwO Macros"

        let syncBadgeLabel = Self.makeLabel(frame: NSRect(x: 14, y: 35, width: layout.leftRailWidth - 28, height: 15))
        syncBadgeLabel.font = NSFont.systemFont(ofSize: 11, weight: .medium)

        let dockRecordButton = Self.makeButton(title: viewModel.dockRecordTitle, frame: layout.dockRecordButton)
        let dockPauseButton = Self.makeButton(title: viewModel.dockPauseTitle, frame: layout.dockPauseButton)

        let headerTitleLabel = Self.makeLabel(frame: NSRect(x: 16, y: 11, width: 150, height: 20))

        let headerFeedbackLabel = Self.makeLabel(
            frame: NSRect(x: 170, y: 12, width: max(40, layout.pinButton.minX - layout.topHeader.minX - 178), height: 18)
        )
        headerFeedbackLabel.alignment = .right

        let pinButton = Self.makeButton(
            title: "Pin",
            frame: NSRect(
                x: layout.pinButton.minX - layout.topHeader.minX,
                y: layout.pinButton.minY,
                width: layout.pinButton.width,
                height: layout.pinButton.height
            )
        )
        let closeButton = Self.makeButton(
            title: "×",
            frame: NSRect(
                x: layout.closeButton.minX - layout.topHeader.minX,
                y: layout.closeButton.minY,
                width: layout.closeButton.width,
                height: layout.closeButton.height
            )
        )

        self.panel = panel
        self.rootView = rootView
        self.leftRailView = leftRailView
        self.dividerView = dividerView
        self.topHeaderView = topHeaderView
        self.headerDividerView = headerDividerView
        self.contentHostView = contentHostView
        self.brandTitleLabel = brandTitleLabel
        self.syncBadgeLabel = syncBadgeLabel
        self.dockRecordButton = dockRecordButton
        self.dockPauseButton = dockPauseButton
        self.headerTitleLabel = headerTitleLabel
        self.headerFeedbackLabel = headerFeedbackLabel
        self.pinButton = pinButton
        self.closeButton = closeButton

        super.init()

        panel.delegate = self

        leftRailView.addSubview(brandTitleLabel)
        leftRailView.addSubview(syncBadgeLabel)

        for (idx, tab) in MacrosStudioViewModel.navigationOrder.enumerated() {
            let btn = Self.makeButton(title: "  \(tab.title)", frame: layout.navItems[idx])
            btn.alignment = .left
            btn.tag = idx
            btn.target = self
            btn.action = #selector(handleNavTap(_:))
            leftRailView.addSubview(btn)
            navButtons[tab] = btn
        }

        dockRecordButton.target = self
        dockRecordButton.action = #selector(handleDockRecordTap(_:))
        dockPauseButton.target = self
        dockPauseButton.action = #selector(handleDockPauseTap(_:))
        leftRailView.addSubview(dockRecordButton)
        leftRailView.addSubview(dockPauseButton)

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

        if let visible = (NSScreen.main ?? NSScreen.screens.first)?.visibleFrame {
            let x = (visible.midX - layout.width / 2.0).rounded()
            let y = (visible.midY - layout.height / 2.0).rounded()
            panel.setFrameOrigin(NSPoint(x: x, y: y))
        }

        viewModel.onDidChange = { [weak self] in
            self?.renderAll()
        }
        renderAll(forceRebuild: true)
    }

    public func open(tab: MacrosPanelTab? = nil, activateApp: Bool = true) {
        if let tab {
            viewModel.selectTab(tab)
        }
        viewModel.setVisible(true)
        panel.level = viewModel.windowLevel
        if activateApp {
            NSApp?.activate(ignoringOtherApps: true)
        }
        panel.makeKeyAndOrderFront(nil)
        renderAll(forceRebuild: true)
    }

    public func close() {
        viewModel.setVisible(false)
        panel.orderOut(nil)
    }

    public func windowWillClose(_ notification: Notification) {
        if viewModel.isVisible {
            viewModel.setVisible(false)
        }
    }

    public func toggle(activateApp: Bool = true) {
        let panelVisible = panelVisibleOverride?() ?? panel.isVisible
        let appActive = appActiveOverride?() ?? (NSApp?.isActive ?? false)
        if panelVisible && (appActive || viewModel.isPinned) {
            close()
        } else {
            open(tab: nil, activateApp: activateApp)
        }
    }

    @discardableResult
    public func togglePin() -> NSWindow.Level {
        let level = viewModel.togglePin()
        panel.level = level
        return level
    }

    /// Programmatically applies a live theme transition to the open Studio window.
    public func applyTheme(biome: String?) {
        viewModel.applyTheme(biome: biome)
    }

    // MARK: - Rendering

    private func renderAll(forceRebuild: Bool = false) {
        let theme = viewModel.theme
        let pixelChrome = theme.usesPixelChrome
        let borderW = CGFloat(theme.borderPx)
        let controlRadius = theme.controlCornerRadius

        panel.level = viewModel.windowLevel
        panel.appearance = NSAppearance(named: theme.isLight ? .aqua : .darkAqua)

        rootView.layer?.backgroundColor = theme.bg.cgColor
        rootView.layer?.cornerRadius = theme.windowCornerRadius
        rootView.layer?.borderWidth = borderW
        rootView.layer?.borderColor = theme.border.cgColor

        leftRailView.layer?.backgroundColor = theme.panel.cgColor
        topHeaderView.layer?.backgroundColor = theme.panel.cgColor
        contentHostView.layer?.backgroundColor = theme.bg.cgColor
        dividerView.layer?.backgroundColor = theme.border.cgColor
        headerDividerView.layer?.backgroundColor = theme.border.cgColor

        brandTitleLabel.stringValue = pixelChrome ? "OWO MACROS" : "OwO Macros"
        brandTitleLabel.font = Self.uiFont(size: 14, monospace: pixelChrome, weight: .semibold)
        brandTitleLabel.textColor = theme.text.nsColor

        syncBadgeLabel.stringValue = viewModel.syncBadgeText
        syncBadgeLabel.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium)
        syncBadgeLabel.textColor = viewModel.isPaused
            ? theme.warn.nsColor
            : (viewModel.isSyncedToOwod ? theme.ok.nsColor : theme.muted.nsColor)

        for tab in MacrosStudioViewModel.navigationOrder {
            guard let btn = navButtons[tab] else { continue }
            let active = (tab == viewModel.selectedTab)
            Self.styleButton(
                btn,
                fill: active ? theme.panel2.nsColor : .clear,
                border: active ? theme.borderHi.nsColor : .clear,
                borderWidth: active ? borderW : 0,
                textColor: active ? theme.text.nsColor : theme.muted.nsColor,
                font: Self.uiFont(size: 12.5, monospace: pixelChrome, weight: active ? .semibold : .regular),
                cornerRadius: controlRadius
            )
        }

        dockRecordButton.title = viewModel.dockRecordTitle
        Self.styleButton(
            dockRecordButton,
            fill: viewModel.isRecording ? theme.accent.nsColor : theme.panel2.nsColor,
            border: viewModel.isRecording ? theme.accent.nsColor : theme.border.nsColor,
            borderWidth: borderW,
            textColor: viewModel.isRecording ? theme.accentInk.nsColor : theme.text.nsColor,
            font: Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .semibold),
            cornerRadius: controlRadius
        )

        dockPauseButton.title = viewModel.dockPauseTitle
        Self.styleButton(
            dockPauseButton,
            fill: viewModel.isPaused ? theme.err.nsColor : theme.panel2.nsColor,
            border: viewModel.isPaused ? theme.err.nsColor : theme.border.nsColor,
            borderWidth: borderW,
            textColor: viewModel.isPaused ? theme.err.contrastingInk.nsColor : theme.text.nsColor,
            font: Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .semibold),
            cornerRadius: controlRadius
        )

        headerTitleLabel.stringValue = pixelChrome ? viewModel.selectedTab.title.uppercased() : viewModel.selectedTab.title
        headerTitleLabel.font = Self.uiFont(size: 13.5, monospace: pixelChrome, weight: .semibold)
        headerTitleLabel.textColor = theme.text.nsColor

        headerFeedbackLabel.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .regular)
        if let err = viewModel.lastErrorMessage {
            headerFeedbackLabel.stringValue = err
            headerFeedbackLabel.textColor = theme.labelInk(theme.err, on: theme.panel).nsColor
        } else if let msg = viewModel.lastFeedbackMessage {
            headerFeedbackLabel.stringValue = msg
            headerFeedbackLabel.textColor = theme.ok.nsColor
        } else {
            headerFeedbackLabel.stringValue = ""
        }

        pinButton.title = viewModel.isPinned ? "Pinned" : "Pin"
        Self.styleButton(
            pinButton,
            fill: viewModel.isPinned ? theme.accent.nsColor : theme.panel2.nsColor,
            border: viewModel.isPinned ? theme.accent.nsColor : theme.border.nsColor,
            borderWidth: borderW,
            textColor: viewModel.isPinned ? theme.accentInk.nsColor : theme.text.nsColor,
            font: Self.uiFont(size: 11, monospace: pixelChrome, weight: viewModel.isPinned ? .semibold : .regular),
            cornerRadius: controlRadius
        )
        Self.styleButton(
            closeButton,
            fill: theme.panel2.nsColor,
            border: theme.border.nsColor,
            borderWidth: borderW,
            textColor: theme.labelInk(theme.muted, on: theme.panel2).nsColor,
            font: Self.uiFont(size: 13, monospace: pixelChrome, weight: .semibold),
            cornerRadius: controlRadius
        )

        // Live updates that don't require rebuilding text fields or scroll views.
        lastKeyReadoutLabel?.stringValue = viewModel.lastKeyEventText
        if let addRecBtn = addRecordButton {
            if viewModel.isRecording && viewModel.recordingTargetBindingId == nil {
                addRecBtn.title = "Press Key…"
            } else if let draft = viewModel.draftTrigger {
                addRecBtn.title = draft.displayLabel
            } else {
                addRecBtn.title = "Record Key"
            }
            Self.styleButton(
                addRecBtn,
                fill: (viewModel.isRecording && viewModel.recordingTargetBindingId == nil) ? theme.accent.nsColor : theme.panel2.nsColor,
                border: (viewModel.draftTrigger != nil) ? theme.ok.nsColor : theme.border.nsColor,
                borderWidth: borderW,
                textColor: (viewModel.isRecording && viewModel.recordingTargetBindingId == nil) ? theme.accentInk.nsColor : theme.text.nsColor,
                font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium),
                cornerRadius: controlRadius
            )
        }

        let sig = computeContentSignature()
        if forceRebuild || lastRenderedTab != viewModel.selectedTab || lastContentSignature != sig {
            lastRenderedTab = viewModel.selectedTab
            lastContentSignature = sig
            rebuildContentPane(theme: theme)
        }
    }

    private func computeContentSignature() -> Int {
        var h = Hasher()
        h.combine(viewModel.selectedTab)
        h.combine(viewModel.theme)
        h.combine(viewModel.isRecording)
        h.combine(viewModel.recordingTargetBindingId)
        h.combine(viewModel.editingBindingId)
        h.combine(viewModel.draftActionKind)
        h.combine(viewModel.draftTrigger)
        h.combine(viewModel.editorRevision)
        h.combine(viewModel.bindings.count)
        for b in viewModel.bindings {
            h.combine(b.id)
            h.combine(b.name)
            h.combine(b.enabled)
            h.combine(b.key)
            h.combine(b.gesture)
            h.combine(b.trigger)
            h.combine(MacrosStudioViewModel.actionSummary(for: b.action))
        }
        h.combine(viewModel.connectedDevices)
        h.combine(viewModel.config.chordWindowMs)
        h.combine(viewModel.config.doubleTapWindowMs)
        h.combine(viewModel.config.holdThresholdMs)
        h.combine(viewModel.config.seizeWootingUwU)
        h.combine(viewModel.accessibilityTrusted)
        h.combine(viewModel.inputMonitoringTrusted)
        h.combine(viewModel.inputMonitoringRequiresRestart)
        h.combine(viewModel.permissionsSnapshot.items.map { "\($0.id):\($0.status.rawValue):\($0.canPrompt):\($0.watching):\($0.requiresRestart)" })
        h.combine(viewModel.isSyncedToOwod)
        return h.finalize()
    }

    private func rebuildContentPane(theme: MacrosBiomePalette) {
        let shouldLoadFromViewModel = (lastSyncedEditorRevision != viewModel.editorRevision)
        let savedName: String
        let savedTarget: String
        let savedCwd: String
        let savedGestureIdx: Int

        if shouldLoadFromViewModel {
            lastSyncedEditorRevision = viewModel.editorRevision
            savedName = viewModel.draftName
            savedTarget = viewModel.draftActionTarget
            savedCwd = viewModel.draftShellCwd
            savedGestureIdx = Self.gesturePopupIndex(for: viewModel.draftGesture)
        } else {
            savedName = addNameField?.stringValue ?? viewModel.draftName
            savedTarget = addShellScriptView?.string ?? addActionTargetField?.stringValue ?? viewModel.draftActionTarget
            savedCwd = addShellCwdField?.stringValue ?? viewModel.draftShellCwd
            savedGestureIdx = addGesturePopup?.indexOfSelectedItem ?? Self.gesturePopupIndex(for: viewModel.draftGesture)
        }

        for subview in contentHostView.subviews {
            subview.removeFromSuperview()
        }
        addNameField = nil
        addRecordButton = nil
        addGesturePopup = nil
        addActionKindPopup = nil
        addActionTargetField = nil
        addShellCwdField = nil
        addShellScriptView = nil
        addSubmitButton = nil
        addCancelButton = nil
        lastKeyReadoutLabel = nil
        permissionBannerView = nil
        permissionBannerLabel = nil
        permissionBannerRelaunchButton = nil
        keypadInputMonitoringRelaunchButton = nil

        switch viewModel.selectedTab {
        case .macros:
            buildMacrosTab(
                theme: theme,
                savedName: savedName,
                savedTarget: savedTarget,
                savedCwd: savedCwd,
                savedGestureIdx: savedGestureIdx,
                selectedKind: viewModel.draftActionKind
            )
        case .keypad:
            buildKeypadTab(theme: theme)
        case .settings:
            buildSettingsTab(theme: theme)
        }
    }

    // MARK: - Tab 1: Macros

    private func buildMacrosTab(
        theme: MacrosBiomePalette,
        savedName: String,
        savedTarget: String,
        savedCwd: String,
        savedGestureIdx: Int,
        selectedKind: MacroDraftActionKind
    ) {
        let paneW = contentHostView.bounds.width
        let paneH = contentHostView.bounds.height
        let pixelChrome = theme.usesPixelChrome
        let borderW = CGFloat(theme.borderPx)
        let radius = theme.controlCornerRadius

        let isShellKind = (selectedKind == .shell)
        let addBarHeight: CGFloat = isShellKind ? 168 : 80
        let rowW = paneW - 28
        var listTopY: CGFloat = 10

        if viewModel.showMissingPermissionBanner, let primaryMissing = viewModel.primaryMissingPermission {
            let bannerH: CGFloat = 42
            let banner = FlippedMacrosView(frame: NSRect(x: 14, y: 10, width: rowW, height: bannerH))
            banner.wantsLayer = true
            banner.layer?.backgroundColor = theme.panel2.cgColor
            banner.layer?.cornerRadius = radius
            banner.layer?.borderWidth = borderW
            banner.layer?.borderColor = theme.warn.cgColor

            let dot = NSView(frame: NSRect(x: 10, y: 16, width: 9, height: 9))
            dot.wantsLayer = true
            dot.layer?.cornerRadius = pixelChrome ? 0 : 4.5
            dot.layer?.backgroundColor = theme.warn.cgColor
            banner.addSubview(dot)

            let showRelaunch = primaryMissing.requiresRestart
            let showAllow = primaryMissing.canPrompt && !showRelaunch
            let buttonsWidth: CGFloat = showRelaunch ? 154 : (showAllow ? 140 : 80)
            let bannerText = Self.makeLabel(frame: NSRect(x: 24, y: 12, width: max(80, rowW - buttonsWidth - 32), height: 18))
            bannerText.stringValue = viewModel.missingPermissionBannerSummary
            bannerText.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .semibold)
            bannerText.textColor = theme.text.nsColor
            bannerText.lineBreakMode = .byTruncatingTail
            banner.addSubview(bannerText)

            if showRelaunch {
                let relaunchBtn = Self.makeButton(title: "Relaunch", frame: NSRect(x: rowW - 148, y: 8, width: 68, height: 26))
                relaunchBtn.target = self
                relaunchBtn.action = #selector(handleRelaunchAppTap(_:))
                Self.styleButton(
                    relaunchBtn,
                    fill: theme.accent.nsColor,
                    border: theme.accent.nsColor,
                    borderWidth: borderW,
                    textColor: theme.accentInk.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .semibold),
                    cornerRadius: radius
                )
                banner.addSubview(relaunchBtn)
                self.permissionBannerRelaunchButton = relaunchBtn
            } else if showAllow {
                let allowBtn = Self.makeButton(title: "Allow", frame: NSRect(x: rowW - 134, y: 8, width: 54, height: 26))
                allowBtn.identifier = NSUserInterfaceItemIdentifier(primaryMissing.id)
                allowBtn.target = self
                allowBtn.action = #selector(handleBannerAllowTap(_:))
                Self.styleButton(
                    allowBtn,
                    fill: theme.accent.nsColor,
                    border: theme.accent.nsColor,
                    borderWidth: borderW,
                    textColor: theme.accentInk.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .semibold),
                    cornerRadius: radius
                )
                banner.addSubview(allowBtn)
            }

            let settingsBtn = Self.makeButton(title: "Settings", frame: NSRect(x: rowW - 74, y: 8, width: 66, height: 26))
            settingsBtn.identifier = NSUserInterfaceItemIdentifier(primaryMissing.id)
            settingsBtn.target = self
            settingsBtn.action = #selector(handleBannerSettingsTap(_:))
            Self.styleButton(
                settingsBtn,
                fill: theme.panel.nsColor,
                border: theme.borderHi.nsColor,
                borderWidth: borderW,
                textColor: theme.text.nsColor,
                font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .medium),
                cornerRadius: radius
            )
            banner.addSubview(settingsBtn)

            contentHostView.addSubview(banner)
            self.permissionBannerView = banner
            self.permissionBannerLabel = bannerText
            listTopY = 10 + bannerH + 8
        }

        let listHeight = max(60, paneH - addBarHeight - listTopY - 8)

        let scroll = NSScrollView(frame: NSRect(x: 0, y: listTopY, width: paneW, height: listHeight))
        scroll.drawsBackground = false
        scroll.hasVerticalScroller = true
        scroll.autohidesScrollers = true
        scroll.borderType = .noBorder

        let docView = FlippedMacrosView(frame: NSRect(x: 0, y: 0, width: paneW, height: 10))
        var y: CGFloat = 0

        if viewModel.bindings.isEmpty {
            let empty = Self.makeLabel(frame: NSRect(x: 16, y: 14, width: rowW, height: 34))
            empty.stringValue = "Add a macro below or restore UwU defaults in Keypad."
            empty.font = Self.uiFont(size: 12, monospace: pixelChrome, weight: .regular)
            empty.textColor = theme.muted.nsColor
            empty.maximumNumberOfLines = 2
            docView.addSubview(empty)
            y = 54
        } else {
            for binding in viewModel.bindings {
                let rowH: CGFloat = 54
                let row = FlippedMacrosView(frame: NSRect(x: 14, y: y, width: rowW, height: rowH))
                row.wantsLayer = true
                let isTargetRecording = viewModel.isRecording && viewModel.recordingTargetBindingId == binding.id
                let isTargetEditing = viewModel.editingBindingId == binding.id
                row.layer?.backgroundColor = (isTargetEditing ? theme.panel2 : theme.panel).cgColor
                row.layer?.cornerRadius = radius
                row.layer?.borderWidth = borderW
                row.layer?.borderColor = ((isTargetRecording || isTargetEditing) ? theme.accent : theme.border).cgColor

                let check = NSButton(checkboxWithTitle: "", target: self, action: #selector(handleToggleMacroEnabled(_:)))
                check.frame = NSRect(x: 8, y: 18, width: 18, height: 18)
                check.state = binding.enabled ? .on : .off
                check.contentTintColor = theme.accent.nsColor
                check.identifier = NSUserInterfaceItemIdentifier(binding.id)
                row.addSubview(check)

                let nameLabel = Self.makeLabel(frame: NSRect(x: 28, y: 7, width: 124, height: 18))
                nameLabel.stringValue = binding.name
                nameLabel.font = Self.uiFont(size: 12.5, monospace: pixelChrome, weight: .semibold)
                nameLabel.textColor = binding.enabled ? theme.text.nsColor : theme.labelInk(theme.muted, on: theme.panel2).nsColor
                nameLabel.lineBreakMode = .byTruncatingTail
                row.addSubview(nameLabel)

                // Keycap / trigger badge pill
                let badgePill = FlippedMacrosView(frame: NSRect(x: 156, y: 6, width: 102, height: 19))
                badgePill.wantsLayer = true
                badgePill.layer?.backgroundColor = theme.panel2.cgColor
                badgePill.layer?.cornerRadius = pixelChrome ? 0 : 4
                badgePill.layer?.borderWidth = 1
                badgePill.layer?.borderColor = theme.borderHi.cgColor

                let badgeText = "\(MacrosStudioViewModel.triggerDisplayLabel(for: binding)) · \(MacrosStudioViewModel.gestureShortLabel(for: binding.gesture))"
                let badgeLabel = Self.makeLabel(frame: NSRect(x: 4, y: 2, width: 94, height: 15))
                badgeLabel.stringValue = badgeText
                badgeLabel.font = NSFont.monospacedSystemFont(ofSize: 10, weight: .medium)
                badgeLabel.textColor = theme.labelInk(theme.accent, on: theme.panel2).nsColor
                badgeLabel.lineBreakMode = .byTruncatingTail
                badgePill.addSubview(badgeLabel)
                row.addSubview(badgePill)

                let actionLabel = Self.makeLabel(frame: NSRect(x: 28, y: 29, width: 230, height: 16))
                actionLabel.stringValue = MacrosStudioViewModel.actionSummary(for: binding.action)
                actionLabel.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .regular)
                actionLabel.textColor = theme.labelInk(theme.muted, on: theme.panel2).nsColor
                actionLabel.lineBreakMode = .byTruncatingTail
                row.addSubview(actionLabel)

                let editBtn = Self.makeButton(title: "Edit", frame: NSRect(x: rowW - 196, y: 14, width: 38, height: 24))
                editBtn.identifier = NSUserInterfaceItemIdentifier(binding.id)
                editBtn.target = self
                editBtn.action = #selector(handleEditMacroTap(_:))
                Self.styleButton(
                    editBtn,
                    fill: isTargetEditing ? theme.accent.nsColor : theme.panel2.nsColor,
                    border: isTargetEditing ? theme.accent.nsColor : theme.border.nsColor,
                    borderWidth: borderW,
                    textColor: isTargetEditing ? theme.accentInk.nsColor : theme.text.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .medium),
                    cornerRadius: radius
                )
                row.addSubview(editBtn)

                let recBtn = Self.makeButton(
                    title: isTargetRecording ? "…" : "Key",
                    frame: NSRect(x: rowW - 154, y: 14, width: 42, height: 24)
                )
                recBtn.identifier = NSUserInterfaceItemIdentifier(binding.id)
                recBtn.target = self
                recBtn.action = #selector(handleRecordForMacroTap(_:))
                Self.styleButton(
                    recBtn,
                    fill: isTargetRecording ? theme.accent.nsColor : theme.panel2.nsColor,
                    border: isTargetRecording ? theme.accent.nsColor : theme.border.nsColor,
                    borderWidth: borderW,
                    textColor: isTargetRecording ? theme.accentInk.nsColor : theme.text.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .medium),
                    cornerRadius: radius
                )
                row.addSubview(recBtn)

                let runBtn = Self.makeButton(title: "Run", frame: NSRect(x: rowW - 108, y: 14, width: 36, height: 24))
                runBtn.identifier = NSUserInterfaceItemIdentifier(binding.id)
                runBtn.target = self
                runBtn.action = #selector(handleRunMacroTap(_:))
                Self.styleButton(
                    runBtn,
                    fill: theme.panel2.nsColor,
                    border: theme.border.nsColor,
                    borderWidth: borderW,
                    textColor: theme.text.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .medium),
                    cornerRadius: radius
                )
                row.addSubview(runBtn)

                let copyBtn = Self.makeButton(title: "Copy", frame: NSRect(x: rowW - 68, y: 14, width: 38, height: 24))
                copyBtn.identifier = NSUserInterfaceItemIdentifier(binding.id)
                copyBtn.target = self
                copyBtn.action = #selector(handleCopyMacroTap(_:))
                Self.styleButton(
                    copyBtn,
                    fill: theme.panel2.nsColor,
                    border: theme.border.nsColor,
                    borderWidth: borderW,
                    textColor: theme.text.nsColor,
                    font: Self.uiFont(size: 10.5, monospace: pixelChrome, weight: .medium),
                    cornerRadius: radius
                )
                row.addSubview(copyBtn)

                let delBtn = Self.makeButton(title: "×", frame: NSRect(x: rowW - 26, y: 14, width: 20, height: 24))
                delBtn.identifier = NSUserInterfaceItemIdentifier(binding.id)
                delBtn.target = self
                delBtn.action = #selector(handleDeleteMacroTap(_:))
                Self.styleButton(
                    delBtn,
                    fill: theme.panel2.nsColor,
                    border: theme.border.nsColor,
                    borderWidth: borderW,
                    textColor: theme.labelInk(theme.err, on: theme.panel2).nsColor,
                    font: Self.uiFont(size: 12, monospace: pixelChrome, weight: .bold),
                    cornerRadius: radius
                )
                row.addSubview(delBtn)

                docView.addSubview(row)
                y += rowH + 6
            }
        }

        docView.frame = NSRect(x: 0, y: 0, width: paneW, height: max(listHeight, y + 6))
        scroll.documentView = docView
        contentHostView.addSubview(scroll)

        // Inline Add / Edit Macro editor panel pinned at bottom.
        let addBox = FlippedMacrosView(frame: NSRect(x: 14, y: paneH - addBarHeight - 8, width: rowW, height: addBarHeight))
        addBox.wantsLayer = true
        addBox.layer?.backgroundColor = theme.panel.cgColor
        addBox.layer?.cornerRadius = radius
        addBox.layer?.borderWidth = borderW
        addBox.layer?.borderColor = (viewModel.isEditing ? theme.accent : theme.border).cgColor

        let isEditing = viewModel.isEditing
        let nameW: CGFloat = isEditing ? 116 : 152
        let recX: CGFloat = 8 + nameW + 6
        let recW: CGFloat = isEditing ? 88 : 110
        let gestX: CGFloat = recX + recW + 6
        let gestW: CGFloat = isEditing ? 72 : 84

        let nameField = Self.makeTextField(
            placeholder: "Macro name",
            value: savedName,
            frame: NSRect(x: 8, y: 8, width: nameW, height: 24),
            theme: theme
        )
        let recTitle: String
        if viewModel.isRecording && viewModel.recordingTargetBindingId == nil {
            recTitle = "Press Key…"
        } else if let draft = viewModel.draftTrigger {
            recTitle = draft.displayLabel
        } else {
            recTitle = "Record Key"
        }
        let recKeyBtn = Self.makeButton(title: recTitle, frame: NSRect(x: recX, y: 8, width: recW, height: 24))
        recKeyBtn.target = self
        recKeyBtn.action = #selector(handleAddRowRecordTap(_:))
        Self.styleButton(
            recKeyBtn,
            fill: (viewModel.isRecording && viewModel.recordingTargetBindingId == nil) ? theme.accent.nsColor : theme.panel2.nsColor,
            border: (viewModel.draftTrigger != nil) ? theme.ok.nsColor : theme.border.nsColor,
            borderWidth: borderW,
            textColor: (viewModel.isRecording && viewModel.recordingTargetBindingId == nil) ? theme.accentInk.nsColor : theme.text.nsColor,
            font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium),
            cornerRadius: radius
        )

        let gesturePopup = NSPopUpButton(frame: NSRect(x: gestX, y: 7, width: gestW, height: 26), pullsDown: false)
        gesturePopup.addItems(withTitles: ["Tap", "Double", "Hold"])
        gesturePopup.selectItem(at: min(max(0, savedGestureIdx), 2))
        Self.stylePopup(gesturePopup, theme: theme)

        if isEditing {
            let cancelBtn = Self.makeButton(title: "Cancel", frame: NSRect(x: rowW - 150, y: 8, width: 52, height: 24))
            cancelBtn.target = self
            cancelBtn.action = #selector(handleCancelEditTap(_:))
            Self.styleButton(
                cancelBtn,
                fill: theme.panel2.nsColor,
                border: theme.border.nsColor,
                borderWidth: borderW,
                textColor: theme.labelInk(theme.muted, on: theme.panel2).nsColor,
                font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium),
                cornerRadius: radius
            )
            addBox.addSubview(cancelBtn)
            self.addCancelButton = cancelBtn
        }

        let submitFrame = isEditing
            ? NSRect(x: rowW - 94, y: 8, width: 86, height: 24)
            : NSRect(x: rowW - 76, y: 8, width: 68, height: 24)
        let submitBtn = Self.makeButton(title: isEditing ? "Save Changes" : "Add", frame: submitFrame)
        submitBtn.target = self
        submitBtn.action = #selector(handleAddMacroTap(_:))
        Self.styleButton(
            submitBtn,
            fill: theme.accent.nsColor,
            border: theme.accent.nsColor,
            borderWidth: borderW,
            textColor: theme.accentInk.nsColor,
            font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .semibold),
            cornerRadius: radius
        )

        let actionPopup = NSPopUpButton(frame: NSRect(x: 8, y: 40, width: 114, height: 26), pullsDown: false)
        actionPopup.addItems(withTitles: MacroDraftActionKind.allCases.map(\.title))
        actionPopup.selectItem(at: selectedKind.rawValue)
        Self.stylePopup(actionPopup, theme: theme)
        actionPopup.target = self
        actionPopup.action = #selector(handleActionKindChanged(_:))

        addBox.addSubview(nameField)
        addBox.addSubview(recKeyBtn)
        addBox.addSubview(gesturePopup)
        addBox.addSubview(submitBtn)
        addBox.addSubview(actionPopup)

        if isShellKind {
            let cwdField = Self.makeTextField(
                placeholder: "Working directory (optional)",
                value: savedCwd,
                frame: NSRect(x: 128, y: 41, width: rowW - 136, height: 24),
                theme: theme
            )
            addBox.addSubview(cwdField)
            self.addShellCwdField = cwdField

            let scriptFrame = NSRect(x: 8, y: 72, width: rowW - 16, height: 88)
            let scriptScroll = NSScrollView(frame: scriptFrame)
            scriptScroll.hasVerticalScroller = true
            scriptScroll.hasHorizontalScroller = false
            scriptScroll.autohidesScrollers = true
            scriptScroll.borderType = .noBorder
            scriptScroll.drawsBackground = true
            scriptScroll.backgroundColor = theme.panel2.nsColor
            scriptScroll.wantsLayer = true
            scriptScroll.layer?.cornerRadius = radius
            scriptScroll.layer?.borderWidth = borderW
            scriptScroll.layer?.borderColor = theme.border.cgColor

            let contentSize = scriptScroll.contentSize
            let textView = NSTextView(frame: NSRect(x: 0, y: 0, width: contentSize.width, height: contentSize.height))
            textView.minSize = NSSize(width: 0, height: contentSize.height)
            textView.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
            textView.isVerticallyResizable = true
            textView.isHorizontallyResizable = false
            textView.autoresizingMask = [.width]
            textView.textContainer?.containerSize = NSSize(width: contentSize.width, height: CGFloat.greatestFiniteMagnitude)
            textView.textContainer?.widthTracksTextView = true
            textView.textContainerInset = NSSize(width: 5, height: 5)
            textView.isEditable = true
            textView.isSelectable = true
            textView.isRichText = false
            textView.importsGraphics = false
            textView.allowsUndo = true
            textView.isAutomaticQuoteSubstitutionEnabled = false
            textView.isAutomaticDashSubstitutionEnabled = false
            textView.isAutomaticTextReplacementEnabled = false
            textView.isAutomaticSpellingCorrectionEnabled = false
            textView.font = NSFont.monospacedSystemFont(ofSize: 11.5, weight: .regular)
            textView.textColor = theme.text.nsColor
            textView.backgroundColor = theme.panel2.nsColor
            textView.insertionPointColor = theme.accent.nsColor
            textView.string = savedTarget

            scriptScroll.documentView = textView
            addBox.addSubview(scriptScroll)
            self.addShellScriptView = textView
        } else {
            let targetField = Self.makeTextField(
                placeholder: selectedKind.placeholder,
                value: savedTarget,
                frame: NSRect(x: 128, y: 41, width: rowW - 136, height: 24),
                theme: theme
            )
            addBox.addSubview(targetField)
            self.addActionTargetField = targetField
        }

        contentHostView.addSubview(addBox)

        self.addNameField = nameField
        self.addRecordButton = recKeyBtn
        self.addGesturePopup = gesturePopup
        self.addActionKindPopup = actionPopup
        self.addSubmitButton = submitBtn
    }

    // MARK: - Tab 2: Keypad

    private func buildKeypadTab(theme: MacrosBiomePalette) {
        let paneW = contentHostView.bounds.width
        let cardW = paneW - 28
        let pixelChrome = theme.usesPixelChrome
        let borderW = CGFloat(theme.borderPx)
        let radius = theme.controlCornerRadius
        var y: CGFloat = 14

        // Wooting UwU card
        let deviceCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: 92), theme: theme)
        let statusDot = NSView(frame: NSRect(x: 12, y: 16, width: 10, height: 10))
        statusDot.wantsLayer = true
        statusDot.layer?.cornerRadius = pixelChrome ? 0 : 5
        statusDot.layer?.backgroundColor = (viewModel.isWootingConnected ? theme.ok : theme.muted).cgColor
        deviceCard.addSubview(statusDot)

        let title = Self.makeLabel(frame: NSRect(x: 28, y: 12, width: 240, height: 18))
        title.stringValue = "Wooting UwU (VID 0x31E3)"
        title.font = Self.uiFont(size: 13, monospace: pixelChrome, weight: .semibold)
        title.textColor = theme.text.nsColor
        deviceCard.addSubview(title)

        let statusBadge = Self.makeLabel(frame: NSRect(x: cardW - 120, y: 12, width: 108, height: 18))
        statusBadge.alignment = .right
        statusBadge.stringValue = viewModel.isWootingConnected ? "Connected" : "Disconnected"
        statusBadge.font = Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .semibold)
        statusBadge.textColor = (viewModel.isWootingConnected ? theme.ok : theme.muted).nsColor
        deviceCard.addSubview(statusBadge)

        let detail = Self.makeLabel(frame: NSRect(x: 12, y: 36, width: cardW - 24, height: 16))
        if let uwu = viewModel.wootingDevice {
            let pidHex = String(format: "0x%04X", uwu.productId)
            detail.stringValue = "\(uwu.productName) (PID \(pidHex)) · \(uwu.seized ? "Exclusively seized" : "Shared HID input")"
        } else {
            detail.stringValue = "Connect a Wooting UwU via USB to use keypad bindings."
        }
        detail.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .regular)
        detail.textColor = theme.muted.nsColor
        deviceCard.addSubview(detail)

        let seizeCheck = NSButton(
            checkboxWithTitle: "Exclusive Seize (prevent UwU keys typing into apps)",
            target: self,
            action: #selector(handleSeizeToggle(_:))
        )
        seizeCheck.frame = NSRect(x: 12, y: 60, width: cardW - 24, height: 20)
        seizeCheck.state = viewModel.config.seizeWootingUwU ? .on : .off
        seizeCheck.font = Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .regular)
        seizeCheck.contentTintColor = theme.accent.nsColor
        seizeCheck.attributedTitle = NSAttributedString(
            string: seizeCheck.title, attributes: [.foregroundColor: theme.text.nsColor]
        )
        deviceCard.addSubview(seizeCheck)

        contentHostView.addSubview(deviceCard)
        y += 104

        // Reset Wooting UwU Defaults card
        let presetCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: 52), theme: theme)
        let presetLabel = Self.makeLabel(frame: NSRect(x: 12, y: 17, width: cardW - 210, height: 18))
        presetLabel.stringValue = "Speak · Tab · Enter"
        presetLabel.font = Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .regular)
        presetLabel.textColor = theme.text.nsColor
        presetCard.addSubview(presetLabel)

        let resetBtn = Self.makeButton(
            title: "Reset UwU Defaults",
            frame: NSRect(x: cardW - 192, y: 12, width: 180, height: 28)
        )
        resetBtn.target = self
        resetBtn.action = #selector(handleResetWootingDefaultsTap(_:))
        Self.styleButton(
            resetBtn,
            fill: theme.panel2.nsColor,
            border: theme.borderHi.nsColor,
            borderWidth: borderW,
            textColor: theme.text.nsColor,
            font: Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .semibold),
            cornerRadius: radius
        )
        presetCard.addSubview(resetBtn)
        contentHostView.addSubview(presetCard)
        y += 64

        // TCC Permissions card
        let tccCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: 92), theme: theme)
        addPermissionRow(
            in: tccCard,
            y: 12,
            width: cardW,
            title: "Accessibility (Global Hotkeys & Keystrokes)",
            permissionId: .accessibility,
            item: viewModel.accessibilityPermissionItem,
            granted: viewModel.accessibilityTrusted,
            allowAction: #selector(handleAllowAccessibility(_:)),
            settingsAction: #selector(handleOpenAccessibilitySettings(_:)),
            theme: theme
        )
        addPermissionRow(
            in: tccCard,
            y: 50,
            width: cardW,
            title: viewModel.inputMonitoringRequiresRestart
                ? "Input Monitoring (Restart OwO Macros to apply)"
                : "Input Monitoring (USB HID / Wooting UwU)",
            permissionId: .inputMonitoring,
            item: viewModel.inputMonitoringPermissionItem,
            granted: viewModel.inputMonitoringTrusted && !viewModel.inputMonitoringRequiresRestart,
            allowAction: #selector(handleAllowInputMonitoring(_:)),
            settingsAction: #selector(handleOpenInputMonitoringSettings(_:)),
            theme: theme
        )
        contentHostView.addSubview(tccCard)
        y += 104

        // Compact live last-key readout
        let liveCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: 54), theme: theme)
        let liveTitle = Self.makeLabel(frame: NSRect(x: 12, y: 8, width: 160, height: 15))
        liveTitle.stringValue = "LAST KEY EVENT"
        liveTitle.font = Self.uiFont(size: 10, monospace: pixelChrome, weight: .semibold)
        liveTitle.textColor = theme.muted.nsColor
        liveCard.addSubview(liveTitle)

        let readout = Self.makeLabel(frame: NSRect(x: 12, y: 26, width: cardW - 24, height: 20))
        readout.stringValue = viewModel.lastKeyEventText
        readout.font = NSFont.monospacedSystemFont(ofSize: 12.5, weight: .medium)
        readout.textColor = theme.text.nsColor
        liveCard.addSubview(readout)
        self.lastKeyReadoutLabel = readout
        contentHostView.addSubview(liveCard)
    }

    private func addPermissionRow(
        in card: NSView,
        y: CGFloat,
        width: CGFloat,
        title: String,
        permissionId: MacroPermissionId,
        item: MacroPermissionItem?,
        granted: Bool,
        allowAction: Selector,
        settingsAction: Selector,
        theme: MacrosBiomePalette
    ) {
        let pixelChrome = theme.usesPixelChrome
        let requiresRestart = item?.requiresRestart ?? false
        let canPrompt = !granted && !requiresRestart && (item?.canPrompt ?? (permissionId == .accessibility))
        let dot = NSView(frame: NSRect(x: 12, y: y + 9, width: 9, height: 9))
        dot.wantsLayer = true
        dot.layer?.cornerRadius = pixelChrome ? 0 : 4.5
        dot.layer?.backgroundColor = (granted ? theme.ok : theme.warn).cgColor
        card.addSubview(dot)

        let controlsWidth: CGFloat = requiresRestart ? 158 : (canPrompt ? 148 : 112)
        let label = Self.makeLabel(frame: NSRect(x: 28, y: y + 5, width: max(80, width - controlsWidth - 36), height: 18))
        label.stringValue = title
        label.font = Self.uiFont(size: 11.5, monospace: pixelChrome, weight: .medium)
        label.textColor = theme.text.nsColor
        label.lineBreakMode = .byTruncatingTail
        card.addSubview(label)

        if requiresRestart || canPrompt {
            let primaryBtn: NSButton
            if requiresRestart {
                primaryBtn = Self.makeButton(title: "Relaunch", frame: NSRect(x: width - 156, y: y + 1, width: 68, height: 26))
                primaryBtn.action = #selector(handleRelaunchAppTap(_:))
                if permissionId == .inputMonitoring {
                    self.keypadInputMonitoringRelaunchButton = primaryBtn
                }
            } else {
                primaryBtn = Self.makeButton(title: "Allow", frame: NSRect(x: width - 144, y: y + 1, width: 56, height: 26))
                primaryBtn.action = allowAction
            }
            primaryBtn.target = self
            Self.styleButton(
                primaryBtn,
                fill: theme.accent.nsColor,
                border: theme.accent.nsColor,
                borderWidth: CGFloat(theme.borderPx),
                textColor: theme.accentInk.nsColor,
                font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .semibold),
                cornerRadius: theme.controlCornerRadius
            )
            card.addSubview(primaryBtn)

            let settingsBtn = Self.makeButton(title: "Settings", frame: NSRect(x: width - 82, y: y + 1, width: 70, height: 26))
            settingsBtn.target = self
            settingsBtn.action = settingsAction
            Self.styleButton(
                settingsBtn,
                fill: theme.panel2.nsColor,
                border: theme.borderHi.nsColor,
                borderWidth: CGFloat(theme.borderPx),
                textColor: theme.text.nsColor,
                font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium),
                cornerRadius: theme.controlCornerRadius
            )
            card.addSubview(settingsBtn)
        } else {
            let titleText = granted ? "Granted" : "Settings"
            let btn = Self.makeButton(title: titleText, frame: NSRect(x: width - 104, y: y + 1, width: 92, height: 26))
            btn.target = self
            btn.action = settingsAction
            Self.styleButton(
                btn,
                fill: theme.panel2.nsColor,
                border: (granted ? theme.ok : theme.borderHi).nsColor,
                borderWidth: CGFloat(theme.borderPx),
                textColor: (granted ? theme.ok : theme.text).nsColor,
                font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium),
                cornerRadius: theme.controlCornerRadius
            )
            card.addSubview(btn)
        }
    }

    // MARK: - Tab 3: Settings

    private func buildSettingsTab(theme: MacrosBiomePalette) {
        let paneW = contentHostView.bounds.width
        let cardW = paneW - 28
        let pixelChrome = theme.usesPixelChrome
        var y: CGFloat = 14

        let timingCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: 176), theme: theme)
        addTimingSliderRow(
            in: timingCard,
            y: 14,
            width: cardW,
            title: "Chord Window",
            valueMs: viewModel.config.chordWindowMs,
            minMs: 10,
            maxMs: 200,
            tag: 1,
            theme: theme
        )
        addTimingSliderRow(
            in: timingCard,
            y: 68,
            width: cardW,
            title: "Double-Tap Window",
            valueMs: viewModel.config.doubleTapWindowMs,
            minMs: 100,
            maxMs: 600,
            tag: 2,
            theme: theme
        )
        addTimingSliderRow(
            in: timingCard,
            y: 122,
            width: cardW,
            title: "Hold Threshold",
            valueMs: viewModel.config.holdThresholdMs,
            minMs: 200,
            maxMs: 2_000,
            tag: 3,
            theme: theme
        )
        contentHostView.addSubview(timingCard)
        y += 190

        let vaultCard = Self.makeCard(frame: NSRect(x: 14, y: y, width: cardW, height: 114), theme: theme)
        let syncTitle = Self.makeLabel(frame: NSRect(x: 12, y: 12, width: cardW - 24, height: 18))
        syncTitle.stringValue = "Config Sync: \(viewModel.isSyncedToOwod ? "Connected to owod (live sync)" : "Standalone LKG mode")"
        syncTitle.font = Self.uiFont(size: 12, monospace: pixelChrome, weight: .semibold)
        syncTitle.textColor = (viewModel.isSyncedToOwod ? theme.ok : theme.text).nsColor
        vaultCard.addSubview(syncTitle)

        let themeTitle = Self.makeLabel(frame: NSRect(x: 12, y: 36, width: cardW - 24, height: 16))
        themeTitle.stringValue = "Theme: \(theme.label) (\(theme.id))"
        themeTitle.font = Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium)
        themeTitle.textColor = theme.accent.nsColor
        vaultCard.addSubview(themeTitle)

        let pathLabel = Self.makeLabel(frame: NSRect(x: 12, y: 66, width: cardW - 140, height: 18))
        pathLabel.stringValue = viewModel.vaultDisplayPath
        pathLabel.font = NSFont.monospacedSystemFont(ofSize: 11.5, weight: .regular)
        pathLabel.textColor = theme.muted.nsColor
        pathLabel.lineBreakMode = .byTruncatingMiddle
        vaultCard.addSubview(pathLabel)

        let revealBtn = Self.makeButton(title: "Reveal Folder", frame: NSRect(x: cardW - 118, y: 62, width: 106, height: 26))
        revealBtn.target = self
        revealBtn.action = #selector(handleRevealVaultTap(_:))
        Self.styleButton(
            revealBtn,
            fill: theme.panel2.nsColor,
            border: theme.borderHi.nsColor,
            borderWidth: CGFloat(theme.borderPx),
            textColor: theme.text.nsColor,
            font: Self.uiFont(size: 11, monospace: pixelChrome, weight: .medium),
            cornerRadius: theme.controlCornerRadius
        )
        vaultCard.addSubview(revealBtn)
        contentHostView.addSubview(vaultCard)
    }

    private func addTimingSliderRow(
        in card: NSView,
        y: CGFloat,
        width: CGFloat,
        title: String,
        valueMs: UInt64,
        minMs: Double,
        maxMs: Double,
        tag: Int,
        theme: MacrosBiomePalette
    ) {
        let label = Self.makeLabel(frame: NSRect(x: 12, y: y, width: 200, height: 18))
        label.stringValue = title
        label.font = Self.uiFont(size: 12, monospace: theme.usesPixelChrome, weight: .medium)
        label.textColor = theme.text.nsColor
        card.addSubview(label)

        let valueLabel = Self.makeLabel(frame: NSRect(x: width - 90, y: y, width: 78, height: 18))
        valueLabel.alignment = .right
        valueLabel.stringValue = "\(valueMs) ms"
        valueLabel.font = NSFont.monospacedDigitSystemFont(ofSize: 11.5, weight: .semibold)
        valueLabel.textColor = theme.accent.nsColor
        card.addSubview(valueLabel)

        let slider = NSSlider(
            value: Double(valueMs),
            minValue: minMs,
            maxValue: maxMs,
            target: self,
            action: #selector(handleTimingSliderChanged(_:))
        )
        slider.frame = NSRect(x: 12, y: y + 22, width: width - 24, height: 20)
        slider.trackFillColor = theme.accent.nsColor
        slider.isContinuous = false
        slider.tag = tag
        card.addSubview(slider)
    }

    // MARK: - Actions

    @objc private func handleNavTap(_ sender: NSButton) {
        let order = MacrosStudioViewModel.navigationOrder
        guard sender.tag >= 0, sender.tag < order.count else { return }
        viewModel.selectTab(order[sender.tag])
    }

    @objc private func handlePinTap(_ sender: Any?) {
        _ = togglePin()
    }

    @objc private func handleCloseTap(_ sender: Any?) {
        close()
    }

    @objc private func handleDockRecordTap(_ sender: Any?) {
        viewModel.toggleDockRecording()
    }

    @objc private func handleDockPauseTap(_ sender: Any?) {
        viewModel.togglePaused()
    }

    @objc private func handleToggleMacroEnabled(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        _ = viewModel.toggleEnabled(id: id)
    }

    @objc private func handleEditMacroTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        if viewModel.editingBindingId == id {
            viewModel.cancelEditing()
        } else {
            _ = viewModel.beginEditing(id: id)
        }
    }

    @objc private func handleCancelEditTap(_ sender: Any?) {
        viewModel.cancelEditing()
    }

    @objc private func handleRecordForMacroTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        if viewModel.isRecording && viewModel.recordingTargetBindingId == id {
            viewModel.stopRecording()
        } else {
            viewModel.beginRecording(forBindingId: id)
        }
    }

    @objc private func handleRunMacroTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        _ = viewModel.runMacro(id: id)
    }

    @objc private func handleCopyMacroTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        _ = viewModel.copyMacro(id: id)
    }

    @objc private func handleDeleteMacroTap(_ sender: NSButton) {
        guard let id = sender.identifier?.rawValue else { return }
        _ = viewModel.deleteMacro(id: id)
    }

    @objc private func handleAddRowRecordTap(_ sender: Any?) {
        if viewModel.isRecording && viewModel.recordingTargetBindingId == nil {
            viewModel.stopRecording()
        } else {
            viewModel.beginRecording(forBindingId: nil)
        }
    }

    @objc private func handleActionKindChanged(_ sender: NSPopUpButton) {
        let kind = MacroDraftActionKind(rawValue: sender.indexOfSelectedItem) ?? .owoAction
        // Preserve in-progress form fields before swapping between single-line and multi-line shell editor.
        viewModel.draftName = addNameField?.stringValue ?? viewModel.draftName
        viewModel.draftActionTarget = addShellScriptView?.string ?? addActionTargetField?.stringValue ?? viewModel.draftActionTarget
        viewModel.draftShellCwd = addShellCwdField?.stringValue ?? viewModel.draftShellCwd
        viewModel.draftGesture = Self.gesture(forPopupIndex: addGesturePopup?.indexOfSelectedItem ?? 0)
        viewModel.setDraftActionKind(kind)
    }

    @objc private func handleAddMacroTap(_ sender: Any?) {
        let name = addNameField?.stringValue ?? ""
        let gesture = Self.gesture(forPopupIndex: addGesturePopup?.indexOfSelectedItem ?? 0)
        let actionKind = MacroDraftActionKind(rawValue: addActionKindPopup?.indexOfSelectedItem ?? 0) ?? .owoAction
        let target: String
        if actionKind == .shell {
            target = addShellScriptView?.string ?? ""
        } else {
            target = addActionTargetField?.stringValue ?? ""
        }
        let cwd = addShellCwdField?.stringValue ?? ""

        viewModel.draftName = name
        viewModel.draftGesture = gesture
        viewModel.draftActionTarget = target
        viewModel.draftShellCwd = cwd
        _ = viewModel.saveEditedBinding(
            name: name,
            trigger: viewModel.draftTrigger,
            gesture: gesture,
            actionKind: actionKind,
            actionTarget: target,
            shellCwd: cwd
        )
    }

    @objc private func handleSeizeToggle(_ sender: NSButton) {
        _ = viewModel.updateSetting(key: MacroLKGConfig.seizeWootingUwUKey, value: .bool(sender.state == .on))
    }

    @objc private func handleResetWootingDefaultsTap(_ sender: Any?) {
        _ = viewModel.resetWootingUwUDefaults()
    }

    @objc private func handleBannerAllowTap(_ sender: NSButton) {
        let perm = sender.identifier.flatMap { MacroPermissionId(rawValue: $0.rawValue) } ?? .accessibility
        _ = viewModel.requestPermission(perm, mode: .auto)
    }

    @objc private func handleBannerSettingsTap(_ sender: NSButton) {
        let perm = sender.identifier.flatMap { MacroPermissionId(rawValue: $0.rawValue) } ?? .accessibility
        _ = viewModel.requestPermission(perm, mode: .openSettings)
    }

    @objc private func handleAllowAccessibility(_ sender: Any?) {
        _ = viewModel.requestPermission(.accessibility, mode: .auto)
    }

    @objc private func handleOpenAccessibilitySettings(_ sender: Any?) {
        _ = viewModel.requestPermission(.accessibility, mode: .openSettings)
    }

    @objc private func handleAllowInputMonitoring(_ sender: Any?) {
        _ = viewModel.requestPermission(.inputMonitoring, mode: .auto)
    }

    @objc private func handleOpenInputMonitoringSettings(_ sender: Any?) {
        _ = viewModel.requestPermission(.inputMonitoring, mode: .openSettings)
    }

    @objc private func handleRelaunchAppTap(_ sender: Any?) {
        _ = viewModel.relaunchApp()
    }

    @objc private func handleTimingSliderChanged(_ sender: NSSlider) {
        let value = Int64(sender.doubleValue.rounded())
        let key: String
        switch sender.tag {
        case 1: key = MacroLKGConfig.chordWindowKey
        case 2: key = MacroLKGConfig.doubleTapWindowKey
        case 3: key = MacroLKGConfig.holdThresholdKey
        default: return
        }
        _ = viewModel.updateSetting(key: key, value: .int(value))
    }

    @objc private func handleRevealVaultTap(_ sender: Any?) {
        viewModel.revealVault()
    }

    // MARK: - AppKit Helpers

    private static func gesturePopupIndex(for gesture: GestureKind) -> Int {
        switch gesture {
        case .doubleTap: return 1
        case .hold: return 2
        default: return 0
        }
    }

    private static func gesture(forPopupIndex idx: Int) -> GestureKind {
        switch idx {
        case 1: return .doubleTap
        case 2: return .hold
        default: return .singleTap
        }
    }

    private static func uiFont(size: CGFloat, monospace: Bool, weight: NSFont.Weight) -> NSFont {
        monospace
            ? NSFont.monospacedSystemFont(ofSize: size, weight: weight)
            : NSFont.systemFont(ofSize: size, weight: weight)
    }

    private static func makeCard(frame: NSRect, theme: MacrosBiomePalette) -> FlippedMacrosView {
        let view = FlippedMacrosView(frame: frame)
        view.wantsLayer = true
        view.layer?.backgroundColor = theme.panel.cgColor
        view.layer?.cornerRadius = theme.controlCornerRadius
        view.layer?.borderWidth = CGFloat(theme.borderPx)
        view.layer?.borderColor = theme.border.cgColor
        return view
    }

    private static func makeLabel(frame: NSRect) -> NSTextField {
        let field = NSTextField(frame: frame)
        field.isEditable = false
        field.isSelectable = false
        field.isBezeled = false
        field.drawsBackground = false
        field.usesSingleLineMode = false
        field.cell?.wraps = false
        field.cell?.isScrollable = false
        return field
    }

    private static func styleEditorSurface(_ view: NSView, theme: MacrosBiomePalette) {
        view.wantsLayer = true
        view.layer?.backgroundColor = theme.panel2.cgColor
        view.layer?.cornerRadius = theme.controlCornerRadius
        view.layer?.borderColor = theme.border.cgColor
        view.layer?.borderWidth = CGFloat(theme.borderPx)
    }

    private static func stylePopup(_ popup: NSPopUpButton, theme: MacrosBiomePalette) {
        popup.isBordered = false
        popup.font = uiFont(size: 11, monospace: theme.usesPixelChrome, weight: .medium)
        popup.contentTintColor = theme.text.nsColor
        styleEditorSurface(popup, theme: theme)
    }

    private static func makeTextField(
        placeholder: String,
        value: String,
        frame: NSRect,
        theme: MacrosBiomePalette
    ) -> NSTextField {
        let field = NSTextField(frame: frame)
        field.cell = StudioFieldCell(textCell: "")
        field.isEditable = true
        field.isSelectable = true
        field.usesSingleLineMode = true
        field.placeholderAttributedString = NSAttributedString(
            string: placeholder, attributes: [.foregroundColor: theme.labelInk(theme.muted, on: theme.panel2).nsColor]
        )
        field.stringValue = value
        field.font = uiFont(size: 11.5, monospace: theme.usesPixelChrome, weight: .regular)
        field.textColor = theme.text.nsColor
        field.isBezeled = false
        field.drawsBackground = false
        styleEditorSurface(field, theme: theme)
        return field
    }

    private static func makeButton(title: String, frame: NSRect) -> NSButton {
        let btn = NSButton(frame: frame)
        btn.title = title
        btn.isBordered = false
        btn.wantsLayer = true
        btn.setButtonType(.momentaryPushIn)
        return btn
    }

    private static func styleButton(
        _ button: NSButton,
        fill: NSColor,
        border: NSColor,
        borderWidth: CGFloat = 1,
        textColor: NSColor,
        font: NSFont,
        cornerRadius: CGFloat = 6
    ) {
        button.wantsLayer = true
        button.layer?.backgroundColor = fill.cgColor
        button.layer?.cornerRadius = cornerRadius
        button.layer?.borderWidth = (border == .clear) ? 0 : borderWidth
        button.layer?.borderColor = border.cgColor
        let paragraph = NSMutableParagraphStyle()
        paragraph.alignment = button.alignment
        button.attributedTitle = NSAttributedString(
            string: button.title,
            attributes: [
                .font: font,
                .foregroundColor: textColor,
                .paragraphStyle: paragraph,
            ]
        )
    }
}

/// Lazy `@MainActor` host for `MacrosStudioWindowController` that defers AppKit panel/view
/// construction until the user first opens or toggles the Studio window.
@MainActor
public final class MacrosStudioWindowHost {
    public typealias ControllerFactory = @MainActor (MacrosStudioViewModel) -> MacrosStudioWindowController

    private let makeController: ControllerFactory
    private var viewModel: MacrosStudioViewModel?
    private var controller: MacrosStudioWindowController?
    private var pendingOpen = false
    private var pendingTab: MacrosPanelTab?

    public init(
        makeController: @escaping ControllerFactory = { MacrosStudioWindowController(viewModel: $0) }
    ) {
        self.makeController = makeController
    }

    public var isWindowInstantiated: Bool {
        controller != nil
    }

    public func attach(viewModel: MacrosStudioViewModel, activatePendingOpen: Bool = true) {
        if let existing = self.viewModel, existing !== viewModel {
            controller?.close()
            controller = nil
        }
        self.viewModel = viewModel
        if pendingOpen {
            pendingOpen = false
            let tab = pendingTab
            pendingTab = nil
            ensureController(for: viewModel).open(tab: tab, activateApp: activatePendingOpen)
        }
    }

    public func openWindow(tab: MacrosPanelTab?, activateApp: Bool = true) {
        guard let viewModel else {
            pendingOpen = true
            pendingTab = tab
            return
        }
        ensureController(for: viewModel).open(tab: tab, activateApp: activateApp)
    }

    public func toggleWindow(activateApp: Bool = true) {
        if let controller {
            controller.toggle(activateApp: activateApp)
            return
        }
        guard let viewModel else {
            pendingOpen.toggle()
            if !pendingOpen {
                pendingTab = nil
            }
            return
        }
        ensureController(for: viewModel).toggle(activateApp: activateApp)
    }

    public func closeWindow() {
        pendingOpen = false
        pendingTab = nil
        controller?.close()
    }

    private func ensureController(for viewModel: MacrosStudioViewModel) -> MacrosStudioWindowController {
        if let controller {
            return controller
        }
        let created = makeController(viewModel)
        self.controller = created
        return created
    }
}
